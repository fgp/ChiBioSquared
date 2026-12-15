//! Connections to the manager (docs/proposal-rpc-redesign.md 6): its
//! `control.json.sock` (the supervisor's calls and the manager's own) and
//! its `reactors.json.sock` (every reactor, the device as first argument).
//!
//! The web service is stateless: it asks the manager which reactors exist
//! (`reactors`, `health`) and keeps one reconnecting async client per
//! device, each on its own connection to `reactors.json.sock`
//! (docs/design.md, "Reconnect and retries").
//!
//! **In-flight limit.** The manager rejects the 33rd concurrent request on a
//! connection. Every HTTP handler therefore takes a *guard* ([`Sup`],
//! [`Reactor`]) before making calls. At most [`GUARDS`] guards exist per
//! connection and a handler makes at most [`MAX_FAN_OUT`] concurrent calls
//! under one guard, so `GUARDS * MAX_FAN_OUT <= 30 < 32`.
//!
//! **Waiting.** Waiting for a guard is bounded ([`ACQUIRE_TIMEOUT`]): a
//! request that cannot get one fails with `unavailable` instead of queueing
//! behind slow holders for good. Stop / release-all-outputs actions use the
//! separate *urgent* lane (one guard per connection, one call under it, so
//! at most `30 + 1 = 31` requests are in flight) and never wait behind
//! ordinary requests; the manager forwards them on its own urgent lane.

use std::collections::HashMap;
use std::ops::Deref;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chibio_api::control::{ControlError, ControlResult, ReactorEntry};
use chibio_api::ids::DeviceId;
use chibio_manager::api::{AsyncControlClient, AsyncReactorsClient};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, OwnedSemaphorePermit, Semaphore};

/// Guards (permits) per connection.
pub const GUARDS: usize = 10;
/// Most concurrent calls a handler may make under one guard.
pub const MAX_FAN_OUT: usize = 3;

/// Guards of the urgent lane per connection (one call under each).
pub const URGENT_GUARDS: usize = 1;
/// How long a request waits for a guard.
pub const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);

/// Which guards a request may take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lane {
    Normal,
    /// Stop, release outputs: at most one call under the guard.
    Urgent,
}

/// How long a `reactors` result is reused.
const ENTRY_TTL: Duration = Duration::from_secs(1);

/// A client plus the right to use the connection.
pub struct Guarded<C> {
    client: C,
    _permit: OwnedSemaphorePermit,
    serial: Arc<AsyncMutex<()>>,
}

impl<C> Guarded<C> {
    /// Serialises read-modify-write sequences on this connection's device
    /// (hold the returned guard across the whole sequence).
    pub async fn serialise(&self) -> OwnedMutexGuard<()> {
        self.serial.clone().lock_owned().await
    }
}

impl<C> Deref for Guarded<C> {
    type Target = C;
    fn deref(&self) -> &C {
        &self.client
    }
}

/// The manager's `control.json.sock`.
pub type Sup = Guarded<AsyncControlClient>;
/// A device's connection to the manager's `reactors.json.sock` (every call
/// names the device).
pub type Reactor = Guarded<AsyncReactorsClient>;

struct Conn<C> {
    client: C,
    sem: Arc<Semaphore>,
    urgent: Arc<Semaphore>,
    serial: Arc<AsyncMutex<()>>,
}

impl<C: Clone> Conn<C> {
    fn new(client: C) -> Self {
        Conn {
            client,
            sem: Arc::new(Semaphore::new(GUARDS)),
            urgent: Arc::new(Semaphore::new(URGENT_GUARDS)),
            serial: Arc::default(),
        }
    }

    async fn guard(&self, lane: Lane, wait: Duration, what: &str) -> ControlResult<Guarded<C>> {
        let sem = if lane == Lane::Urgent { &self.urgent } else { &self.sem };
        let permit = acquire(sem, wait, what).await?;
        Ok(Guarded { client: self.client.clone(), _permit: permit, serial: self.serial.clone() })
    }
}

async fn acquire(sem: &Arc<Semaphore>, wait: Duration, what: &str) -> ControlResult<OwnedSemaphorePermit> {
    match tokio::time::timeout(wait, sem.clone().acquire_owned()).await {
        Ok(p) => Ok(p.expect("semaphore is never closed")),
        Err(_) => Err(ControlError::Unavailable {
            message: format!("too many requests in flight to the {what}; try again"),
        }),
    }
}

/// Everything the web service talks to.
pub struct Backend {
    control: Conn<AsyncControlClient>,
    reactors_socket: PathBuf,
    acquire_timeout: Duration,
    reactors: Mutex<HashMap<DeviceId, Arc<Conn<AsyncReactorsClient>>>>,
    entries: Mutex<Option<(Instant, Vec<ReactorEntry>)>>,
}

impl Backend {
    /// A backend for the manager's `control_socket` and `reactors_socket`.
    pub fn new(control_socket: impl Into<PathBuf>, reactors_socket: impl Into<PathBuf>) -> Self {
        Backend {
            control: Conn::new(AsyncControlClient::new(control_socket)),
            reactors_socket: reactors_socket.into(),
            acquire_timeout: ACQUIRE_TIMEOUT,
            reactors: Mutex::new(HashMap::new()),
            entries: Mutex::new(None),
        }
    }

    /// Like [`new`](Self::new) with another wait for a guard (tests).
    pub fn with_acquire_timeout(mut self, t: Duration) -> Self {
        self.acquire_timeout = t;
        self
    }

    /// The manager's control client (waits for a free guard, at most
    /// [`ACQUIRE_TIMEOUT`]).
    pub async fn sup(&self) -> ControlResult<Sup> {
        self.sup_in(Lane::Normal).await
    }

    async fn sup_in(&self, lane: Lane) -> ControlResult<Sup> {
        self.control.guard(lane, self.acquire_timeout, "manager").await
    }

    /// The connection of `device` to the reactors' socket, without asking
    /// whether the device is known.
    pub async fn reactor_conn(&self, device: &DeviceId, lane: Lane) -> ControlResult<Reactor> {
        let conn = {
            let mut m = self.reactors.lock().unwrap();
            m.entry(device.clone())
                .or_insert_with(|| Arc::new(Conn::new(AsyncReactorsClient::new(&self.reactors_socket))))
                .clone()
        };
        conn.guard(lane, self.acquire_timeout, "reactor").await
    }

    /// Remembers a fresh reactor list (e.g. from `health`).
    pub fn remember_entries(&self, entries: &[ReactorEntry]) {
        *self.entries.lock().unwrap() = Some((Instant::now(), entries.to_vec()));
    }

    /// Forgets the cached reactor list.
    pub fn forget_entries(&self) {
        *self.entries.lock().unwrap() = None;
    }

    /// The reactors known to the manager (cached for a second).
    pub async fn entries(&self) -> ControlResult<Vec<ReactorEntry>> {
        self.entries_in(Lane::Normal).await
    }

    pub async fn entries_in(&self, lane: Lane) -> ControlResult<Vec<ReactorEntry>> {
        if let Some((at, v)) = &*self.entries.lock().unwrap()
            && at.elapsed() < ENTRY_TTL
        {
            return Ok(v.clone());
        }
        let v = self.sup_in(lane).await?.reactors().await?;
        self.remember_entries(&v);
        Ok(v)
    }

    /// The entry of `device`; `NotFound` if the manager does not know it.
    pub async fn entry(&self, device: &DeviceId) -> ControlResult<ReactorEntry> {
        self.entry_in(device, Lane::Normal).await
    }

    async fn entry_in(&self, device: &DeviceId, lane: Lane) -> ControlResult<ReactorEntry> {
        let entries = self.entries_in(lane).await?;
        entries
            .into_iter()
            .find(|e| &e.device_id == device)
            .ok_or_else(|| ControlError::NotFound { what: format!("reactor {device}") })
    }

    /// The (guarded) reactor connection of a known `device`.
    pub async fn reactor(&self, device: &DeviceId) -> ControlResult<Reactor> {
        self.entry(device).await?;
        self.reactor_conn(device, Lane::Normal).await
    }

    /// As [`reactor`](Self::reactor) on the urgent lane (stop, release).
    pub async fn reactor_urgent(&self, device: &DeviceId) -> ControlResult<Reactor> {
        self.entry_in(device, Lane::Urgent).await?;
        self.reactor_conn(device, Lane::Urgent).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn guards_time_out_and_the_urgent_lane_is_separate() {
        let b = Backend::new("/nonexistent/c.sock", "/nonexistent/r.sock").with_acquire_timeout(Duration::from_millis(50));
        let d = DeviceId::new("M0-test0000").unwrap();
        let mut held = vec![];
        for _ in 0..GUARDS {
            held.push(b.reactor_conn(&d, Lane::Normal).await.unwrap());
        }
        let e = b.reactor_conn(&d, Lane::Normal).await.err().expect("the 11th guard is refused");
        assert!(matches!(e, ControlError::Unavailable { .. }), "{e:?}");
        // The urgent lane is not behind the ordinary holders ...
        let u = b.reactor_conn(&d, Lane::Urgent).await.unwrap();
        // ... but has its own limit.
        assert!(b.reactor_conn(&d, Lane::Urgent).await.is_err());
        drop(u);
        assert!(b.reactor_conn(&d, Lane::Urgent).await.is_ok());
        // A freed ordinary guard is available again.
        held.pop();
        assert!(b.reactor_conn(&d, Lane::Normal).await.is_ok());
    }
}
