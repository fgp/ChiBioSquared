//! The state publisher (proposal-data-collector 3.4): one thread that
//! sends the reactor's current state to the datalogger with `publish`, latest
//! value wins, never a queue.
//!
//! | Part | When |
//! |---|---|
//! | variables | the changed `Store` entries, at most every [`PUBLISH_INTERVAL`] |
//! | status | when it changed, compared without its fast-moving fields (`t_exp`, timers, last run, last checkpoint), and at least every [`STATUS_REFRESH`] |
//! | script states | a script's committed `state` when it changed (by hash) |
//!
//! The whole state goes after the first contact, after a send failed (the
//! connection may have dropped: the datalogger marked the state stale), when
//! the datalogger's instance changed (it restarted and lost it), and when a
//! variable went away (a delta cannot remove one). Real time, not the
//! coordinator's clock: the publisher only reads.

use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use chibio_api::control::ReactorStatus;
use chibio_api::vars::VarEntry;
use chibio_cq::services::datalogger::SendFailure;
use chibio_store_read::StatePublish;

use super::Inner;
use super::datalink::DataloggerLink;

/// Variables are collected and sent at most this often.
pub const PUBLISH_INTERVAL: Duration = Duration::from_millis(250);
/// The status goes at least this often (its fast fields move).
pub const STATUS_REFRESH: Duration = Duration::from_secs(10);

/// The running publisher; dropping it does not stop it, [`stop`](Self::stop)
/// does.
pub(crate) struct Publisher {
    stop: mpsc::Sender<()>,
    thread: JoinHandle<()>,
}

impl Publisher {
    pub(crate) fn spawn(inner: Weak<Inner>, link: Arc<dyn DataloggerLink>) -> std::io::Result<Publisher> {
        let (tx, rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("ds-publish".into())
            .spawn(move || run(inner, link, rx))?;
        Ok(Publisher { stop: tx, thread })
    }

    pub(crate) fn stop(self) {
        let _ = self.stop.send(());
        let _ = self.thread.join();
    }
}

/// The status without the fields that move all the time.
fn slow_part(s: &ReactorStatus) -> ReactorStatus {
    let mut s = s.clone();
    s.t_exp = None;
    s.last_checkpoint = None;
    s.last_flushed_seq = 0;
    for sc in &mut s.scripts {
        sc.timers.clear();
        sc.last_run = None;
    }
    s
}

fn hash_of(v: &serde_json::Map<String, serde_json::Value>) -> u64 {
    let mut h = DefaultHasher::new();
    serde_json::to_string(v).unwrap_or_default().hash(&mut h);
    h.finish()
}

/// What was last sent.
#[derive(Default)]
struct Sent {
    vars: BTreeMap<String, VarEntry>,
    status: Option<ReactorStatus>,
    status_at: Option<Instant>,
    states: BTreeMap<String, u64>,
    instance: Option<u64>,
    /// The next send is the whole state.
    full: bool,
}

fn run(inner: Weak<Inner>, link: Arc<dyn DataloggerLink>, stop: mpsc::Receiver<()>) {
    let mut sent = Sent { full: true, ..Sent::default() };
    let mut warned_large = false;
    loop {
        match stop.recv_timeout(PUBLISH_INTERVAL) {
            Err(RecvTimeoutError::Timeout) => {}
            _ => return,
        }
        let Some(inner) = inner.upgrade() else { return };
        let snap = inner.store.snapshot();
        let status = inner.status_now();
        let states = inner.host.script_states();
        drop(inner);

        // A variable that went away is removed only by a whole send.
        let set_changed = snap.vars.len() != sent.vars.len()
            || snap.vars.iter().any(|e| !sent.vars.contains_key(e.meta.name.as_str()));
        let full = sent.full || link.instance_id() != sent.instance || set_changed;
        let variables: Vec<VarEntry> = if full {
            snap.vars.clone()
        } else {
            snap.vars.iter().filter(|e| sent.vars.get(e.meta.name.as_str()) != Some(e)).cloned().collect()
        };
        let slow = slow_part(&status);
        let status_due = full
            || sent.status.as_ref() != Some(&slow)
            || sent.status_at.is_none_or(|t| t.elapsed() >= STATUS_REFRESH);
        let hashes: BTreeMap<String, u64> = states.iter().map(|(n, m)| (n.clone(), hash_of(m))).collect();
        let script_states: Vec<_> = if full {
            states
        } else {
            states.into_iter().filter(|(n, _)| sent.states.get(n) != hashes.get(n)).collect()
        };
        if !full && variables.is_empty() && !status_due && script_states.is_empty() {
            continue;
        }
        let p = StatePublish {
            device: status.device_id.clone(),
            version: snap.version,
            full,
            variables,
            status: status_due.then(|| status.clone()),
            script_states,
        };
        match send(link.as_ref(), p) {
            Ok(()) => {
                sent.vars = snap.vars.into_iter().map(|e| (e.meta.name.as_str().to_string(), e)).collect();
                if status_due {
                    sent.status = Some(slow);
                    sent.status_at = Some(Instant::now());
                }
                sent.states = hashes;
                // The send drained the hello's answer: an instance learned
                // only now (a datalogger that restarted between two sends)
                // still got a delta, so the next send is whole.
                let now = link.instance_id();
                sent.full = !full && now != sent.instance;
                sent.instance = now;
                warned_large = false;
            }
            Err(SendFailure::TooLarge) => {
                if !warned_large {
                    tracing::warn!("the reactor's state is larger than the largest message: not published");
                    warned_large = true;
                }
                sent.full = true;
            }
            Err(e) => {
                tracing::debug!("publishing the state: {e}");
                sent.full = true;
            }
        }
    }
}

/// Sends `p`; a whole state that is too large for one message goes in
/// three parts (variables, status, script states), the first one `full`.
fn send(link: &dyn DataloggerLink, p: StatePublish) -> Result<(), SendFailure> {
    match link.publish(&p) {
        Err(SendFailure::TooLarge) if p.full => {
            let StatePublish { device, version, variables, status, script_states, .. } = p;
            let part = |full, variables, status, script_states| StatePublish {
                device: device.clone(),
                version,
                full,
                variables,
                status,
                script_states,
            };
            link.publish(&part(true, variables, None, Vec::new()))?;
            link.publish(&part(false, Vec::new(), status, Vec::new()))?;
            link.publish(&part(false, Vec::new(), None, script_states))
        }
        r => r,
    }
}
