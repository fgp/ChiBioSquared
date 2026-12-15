//! Manual-control sessions (docs/design.md, "Manual control").
//!
//! A session is an id chosen by the client; it exists in `Inner.manual` (id →
//! the time by which it must be renewed) from its first `manual_set`. What it
//! *holds* is not stored here: it is the raw namespaces whose store owner is
//! `Owner::Manual(session)` (so a script taking a resource over, which the
//! store allows, needs no bookkeeping here).
//!
//! The table is shared with the adapters (`SessionLiveness`): once a
//! session's deadline has passed they stop renewing its leases and TTLs and
//! repeating its pump runs, whatever the maintenance thread does. The
//! maintenance thread calls [`Inner::expire_manual`] for the bookkeeping: a
//! session not renewed by its deadline is dropped and every namespace it
//! holds released (the values reset to their defaults, the outputs driven
//! safe) and `manual_released` recorded. Nothing here is persisted: a
//! restart ends all sessions.

use chibio_api::RAW_RESOURCES;
use chibio_api::control::ControlResult;
use chibio_api::data::events;
use chibio_api::ids::ManualSession;
use chibio_api::vars::{Owner, Value, VarName};
use chibio_clock::MonoTime;
use serde_json::json;

use super::{Inner, lock};
use crate::store::Writer;

/// Why resources were released (`manual_released.by`).
#[derive(Clone, Copy)]
enum By {
    User,
    Expired,
    /// `join` or `stop` ended the session.
    Lifecycle,
}

impl Inner {
    /// The raw namespaces held by `session`.
    fn manual_held(&self, session: &ManualSession) -> Vec<String> {
        let me = Owner::Manual(session.clone());
        RAW_RESOURCES
            .iter()
            .map(|(n, _)| n.to_string())
            .filter(|n| self.store.owner_of(n).as_ref() == Some(&me))
            .collect()
    }

    fn record_manual_released(&self, session: &ManualSession, resources: &[String], by: By) {
        if resources.is_empty() {
            return;
        }
        self.sink.event(
            "manual",
            events::MANUAL_RELEASED,
            json!({
                "session": session,
                "resources": resources,
                "by": match by { By::User => "user", By::Expired => "expired", By::Lifecycle => "lifecycle" },
            }),
        );
        self.sink.send(super::keyed::Scope::default(), None, false);
    }

    pub(super) fn manual_set(
        &self,
        session: &ManualSession,
        name: &VarName,
        value: Value,
    ) -> ControlResult<Value> {
        // The heater is driven only by a script (the thermostat): a manual
        // duty has no regulation behind it. Legacy has no manual heater either.
        if name.as_str().starts_with("hw.heater.") {
            return Err(chibio_api::control::ControlError::InvalidArgument {
                message: "the heater cannot be controlled manually; use a thermostat script".into(),
            });
        }
        if self.is_loaded() {
            return Err(chibio_api::control::ControlError::InvalidState {
                message: "the reactor is loaded (joined, not running): no manual control".into(),
            });
        }
        chibio_api::stream::PlainValue::from(value.clone()).check().map_err(|e| {
            chibio_api::control::ControlError::InvalidArgument { message: format!("{name}: {e}") }
        })?;
        // Renew first, so the session is not about to expire when it claims.
        self.manual_renew(session);
        let old = self.store.get(name.as_str()).ok();
        let stored = self.store.write(name.as_str(), value, Writer::Manual(session))?;
        self.sink.event(
            "manual",
            events::VARIABLE_SET,
            json!({"name": name, "value": stored, "old": old, "session": session}),
        );
        self.sink.send(super::keyed::Scope::default(), None, false);
        Ok(stored)
    }

    fn manual_renew(&self, session: &ManualSession) {
        let deadline = self.clock.now() + self.cfg.manual_session_ttl;
        lock(&self.manual).insert(session.clone(), deadline);
        // The maintenance thread re-plans its wake-up for the new deadline.
        self.wake.raise();
    }

    pub(super) fn manual_keepalive(&self, session: &ManualSession) -> ControlResult<Vec<String>> {
        let deadline = self.clock.now() + self.cfg.manual_session_ttl;
        if let Some(d) = lock(&self.manual).get_mut(session) {
            *d = deadline;
        }
        Ok(self.manual_held(session))
    }

    pub(super) fn release_manual(&self, session: &ManualSession, resource: &str) -> ControlResult<()> {
        if !RAW_RESOURCES.iter().any(|(n, _)| *n == resource) {
            return Err(chibio_api::control::ControlError::InvalidArgument {
                message: format!("{resource:?} is not a raw resource"),
            });
        }
        if self.store.release(resource, &Owner::Manual(session.clone())) {
            self.record_manual_released(session, &[resource.to_string()], By::User);
        }
        Ok(())
    }

    /// Ends every manual session (`join`, `stop`): what they hold is
    /// released (outputs safe).
    pub(super) fn end_manual_sessions(&self) {
        let sessions: Vec<ManualSession> = std::mem::take(&mut *lock(&self.manual)).into_keys().collect();
        for s in sessions {
            let held = self.manual_held(&s);
            for ns in &held {
                self.store.release(ns, &Owner::Manual(s.clone()));
            }
            self.record_manual_released(&s, &held, By::Lifecycle);
        }
    }

    /// Releases every session that was not renewed by `now`. Returns the
    /// earliest deadline of the remaining sessions (for the maintenance
    /// thread's wake-up).
    pub(super) fn expire_manual(&self, now: MonoTime) -> Option<MonoTime> {
        let mut table = lock(&self.manual);
        let expired: Vec<ManualSession> = table
            .iter()
            .filter(|(_, d)| **d <= now)
            .map(|(s, _)| s.clone())
            .collect();
        for s in expired {
            table.remove(&s);
            let held = self.manual_held(&s);
            for ns in &held {
                self.store.release(ns, &Owner::Manual(s.clone()));
            }
            if !held.is_empty() {
                tracing::warn!(session = %s, resources = ?held, "manual session expired; resources released");
            }
            self.record_manual_released(&s, &held, By::Expired);
        }
        table.values().min().copied()
    }
}
