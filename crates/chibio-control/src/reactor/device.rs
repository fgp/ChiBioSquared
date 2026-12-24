//! The adapters thread (docs/datasink.md 2, 3): the adapters' step (lease
//! renewals, applies, timed actions; split calls it never waits for), the
//! HAL poll as split calls too,
//! pause and resume, manual-session expiry, and the device's keys and
//! events on its own sink, checkpointed at most once a second
//! ([`CHECKPOINT_DELAY`]).
//!
//! Its wait covers its timers (the step's, the poll's, the sink's), its
//! wake (writes of `hw.*`, the lifecycle, the reconnect counter, the
//! requests of script threads), the HAL connection while a poll or a call
//! of the step is out and its sink's connection (a hang-up
//! there means the datalogger went: it reconnects with its full state,
//! review B6). On a virtual clock the fds are not waited for: replies
//! and hang-ups are then seen at the next wake (the poll's at the latest).

use std::sync::{Arc, Weak};
use std::time::Duration;

use chibio_api::stream::ClearPattern;
use chibio_clock::MonoTime;
use chibio_cq::services::datalogger::HangupWatch;

use super::poll::{HAL_POLL_DEADLINE, HalPollFactory};
use super::{CHECKPOINT_DELAY, Inner, lock};
use crate::adapters::RawAdapters;
use crate::runtime::{LoopTimers, stamp_of, take_thread_events};

/// How soon a busy lifecycle lock is tried again (pause/resume).
const LIFE_RETRY: Duration = Duration::from_millis(50);
/// While a poll is out, it is looked at at least this often (a reply read
/// by another call of the thread leaves no readable fd behind).
const POLL_RECHECK: Duration = Duration::from_millis(500);

fn earliest(a: MonoTime, b: Option<MonoTime>) -> MonoTime {
    b.map_or(a, |b| a.min(b))
}

/// The thread's loop; ends when the adapters are stopped (or the reactor
/// is gone).
pub(super) fn adapters_thread(inner: Weak<Inner>, ad: &Arc<RawAdapters>, new_poll: HalPollFactory) {
    let Some(i) = inner.upgrade() else { return };
    let clock = i.clock.clone();
    let wake = i.wake.clone();
    let interval = i.cfg.poll_interval;
    let timers = LoopTimers::new(clock.clone());
    let watch = HangupWatch::new();
    let sink = {
        let w = wake.clone();
        i.data.open("adapters", Some(Arc::new(move || w.raise())), Box::new(timers.schedule()), Some(Box::new(watch.on_connect())))
    };
    let mut poll = new_poll();
    // A restarted reactor no longer shows the dead process's scripts
    // (docs/datasink.md 3). Stamped just before now: the dead process's
    // values are older, and what this process's threads send from now on,
    // even within the same µs (or instant of a virtual clock), is not
    // hidden by it.
    sink.clear(ClearPattern::script_keys(), stamp_of(&*clock).saturating_sub(1));
    drop(i);
    let mut next_poll = clock.now();
    let mut poll_out: Option<MonoTime> = None;
    let mut last_checkpoint: Option<MonoTime> = None;
    loop {
        wake.clear();
        if ad.is_stopped() {
            break;
        }
        let Some(i) = inner.upgrade() else { break };
        timers.run_due();
        if watch.check() {
            sink.hung_up();
        }
        let mut deadline = clock.now() + Duration::from_secs(3600);
        if let Some(t) = ad.step() {
            deadline = deadline.min(t);
        }
        // The HAL poll: started every `interval`, collected without
        // waiting (also right after the step, whose calls may have read
        // the replies).
        let now = clock.now();
        if poll_out.is_none() && now >= next_poll {
            poll.start();
            poll_out = Some(now);
            next_poll = now + interval;
        }
        if let Some(at) = poll_out {
            if let Some(r) = poll.poll() {
                poll_out = None;
                i.apply_poll(r);
            } else if now >= at + HAL_POLL_DEADLINE + POLL_RECHECK {
                // Never answered (not even with a timeout): a failed poll.
                // The next one is a new poll: the old one is dropped with its
                // calls (the client forgets them; a late reply is discarded).
                poll_out = None;
                poll = new_poll();
                let lost = || chibio_api::hal::HalError::Timeout { message: "the HAL poll got no reply".into() };
                i.apply_poll((Err(lost()), Err(lost())));
            }
        }
        // The poll may have read replies to the step's calls off the
        // connection: then the step runs again at once.
        if ad.collect_ops() {
            deadline = now;
        }
        deadline = match poll_out {
            Some(at) => deadline.min(now + POLL_RECHECK).min((at + HAL_POLL_DEADLINE + POLL_RECHECK).max(now)),
            None => deadline.min(next_poll),
        };
        if !i.housekeeping() {
            deadline = deadline.min(now + LIFE_RETRY);
        }
        if let Some(d) = i.expire_manual(now) {
            deadline = deadline.min(d);
        }
        // The keys and events: a report at every wake (only what changed
        // goes out), a checkpoint at most once a second.
        let stamp = stamp_of(&*clock);
        let entries = i.device_entries(stamp);
        let mut events = take_thread_events();
        events.append(&mut lock(&i.device_events));
        events.sort_by_key(|e| e.stamp);
        let now = clock.now();
        let unchecked = if last_checkpoint.is_none_or(|t| now >= t + CHECKPOINT_DELAY) {
            sink.report_changes(entries, events, stamp);
            last_checkpoint = Some(now);
            false
        } else {
            sink.report(entries, events, None);
            true
        };
        if let (true, Some(t)) = (unchecked, last_checkpoint) {
            deadline = deadline.min(t + CHECKPOINT_DELAY);
        }
        let mut fds: Vec<(std::os::fd::RawFd, i16)> = Vec::new();
        if let Some(fd) = watch.fd() {
            fds.push((fd, libc::POLLRDHUP));
        }
        if poll_out.is_some() {
            if let Some(fd) = poll.fd() {
                fds.push((fd, libc::POLLIN));
            }
        }
        if let Some(fd) = ad.ops_fd() {
            if !fds.iter().any(|(f, _)| *f == fd) {
                fds.push((fd, libc::POLLIN));
            }
        }
        drop(i);
        if ad.is_stopped() {
            break;
        }
        let deadline = earliest(deadline, timers.next_due());
        clock.wait_fds(Some(deadline.max(clock.now())), Some(&wake), &fds);
    }
    sink.close();
}
