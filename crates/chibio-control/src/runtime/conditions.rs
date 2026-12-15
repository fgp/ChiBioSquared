//! Conditions (docs/controlscripts.md, "Conditions"): events that other
//! scripts can hold, and whose owner is told when nobody does any more.
//!
//! Everything lives in the scripts' [`Timers`](super::timers::Timers): the
//! owner's has the emitted conditions, a subscriber's its queued events, the
//! event being handled and its holds. [`check`] looks at all of them, with
//! all locked (in slot order, like every other place that takes several).

use std::sync::{Arc, MutexGuard};

use super::host::{Slot, deliver_into, lock};
use super::timers::{EPS, Timers};
use super::Env;

pub(super) use chibio_script::engine::{expired_event, released_event};

/// Whether the event with this full name is a condition of one of the scripts.
pub(super) fn is_condition(all: &[Arc<Slot>], full: &str) -> bool {
    let Some((script, name)) = full.split_once('.') else { return false };
    all.iter()
        .any(|s| s.info.name == script && s.info.decl.conditions.iter().any(|c| c == name))
}

/// Drops the holds that have expired, and releases the conditions that nobody
/// holds and no subscriber still has to handle. Called whenever that may have
/// changed: after every run and deactivation, and when a hold expires (by the
/// thread of the condition's owner). Takes every `timers` lock.
pub(super) fn check(env: &Env, all: &[Arc<Slot>]) {
    if all.iter().all(|s| s.info.decl.conditions.is_empty()) {
        return;
    }
    let mut wake = Vec::new();
    {
        let mut ts: Vec<MutexGuard<'_, Timers>> = all.iter().map(|s| lock(&s.timers)).collect();
        let now = env.timeline.exp_now();
        for o in 0..all.len() {
            let emitted: Vec<(String, f64)> =
                ts[o].emitted.iter().map(|(n, e)| (n.clone(), e.time)).collect();
            for (name, time) in emitted {
                // (A condition emitted with a delay has not happened yet.)
                let mut waiting = time > now + EPS;
                let mut next = waiting.then_some(time);
                for (k, (t, s)) in ts.iter_mut().zip(all).enumerate() {
                    if let Some(&deadline) = t.holds.get(&name) {
                        if deadline > now + EPS {
                            waiting = true;
                            next = Some(next.map_or(deadline, |n: f64| n.min(deadline)));
                        } else {
                            t.holds.remove(&name);
                            if deliver_into(t, s, &expired_event(&name), deadline, &[]) {
                                wake.push(k);
                            } else {
                                s.ctx.log_warn_now(&format!(
                                    "hold(\"{name}\") has expired: the script did not release it in time"
                                ));
                            }
                        }
                    }
                    waiting |= t.handling.as_ref() == Some(&name)
                        || t.timers.iter().any(|x| x.event.as_ref() == Some(&name));
                }
                if waiting {
                    if let Some(e) = ts[o].emitted.get_mut(&name) {
                        if e.check_at != next {
                            e.check_at = next;
                            wake.push(o);
                        }
                    }
                } else if let Some(e) = ts[o].emitted.remove(&name) {
                    let event = released_event(&name);
                    for h in &e.handlers {
                        ts[o].add_event(h, &event, now, Vec::new());
                    }
                    wake.push(o);
                }
            }
        }
    }
    for o in wake {
        all[o].ctx.wake.raise();
    }
}
