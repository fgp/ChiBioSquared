//! The step with split calls: replies come later, in any order, or not at
//! all (a hung HAL). [`ManualOps`] lets the test answer each call.

use super::*;
use crate::adapters::ops::{Done, HalOps, Op};

#[derive(Default)]
struct Shared {
    next: u64,
    started: Vec<(u64, Op)>,
    replies: Vec<(u64, HalResult<Done>)>,
}

/// Split calls the test answers by hand.
#[derive(Clone, Default)]
struct ManualOps(Arc<Mutex<Shared>>);

impl HalOps for ManualOps {
    fn start(&mut self, op: Op) -> u64 {
        let mut s = self.0.lock().unwrap();
        s.next += 1;
        let t = s.next;
        s.started.push((t, op));
        t
    }
    fn collect(&mut self) -> Vec<(u64, HalResult<Done>)> {
        std::mem::take(&mut self.0.lock().unwrap().replies)
    }
    fn fd(&self) -> Option<std::os::fd::RawFd> {
        None
    }
    fn is_split(&self) -> bool {
        true
    }
}

impl ManualOps {
    /// The calls started since the last look.
    fn take(&self) -> Vec<(u64, Op)> {
        std::mem::take(&mut self.0.lock().unwrap().started)
    }
    fn reply(&self, t: u64, r: HalResult<Done>) {
        self.0.lock().unwrap().replies.push((t, r));
    }
    fn ok(&self, t: u64) {
        self.reply(t, Ok(Done::Unit));
    }
    fn grant(&self, t: u64, lease: u64) {
        self.reply(t, Ok(Done::Grant(LeaseGrant { lease: LeaseId(lease), duration: 30 * SEC, boot_epoch: 1 })));
    }
}

use chibio_api::hal::LeaseGrant;
use chibio_api::ids::LeaseId;
use std::sync::Mutex;

fn split(h: &H) -> ManualOps {
    let ops = ManualOps::default();
    h.ad.set_ops(Box::new(ops.clone()));
    ops
}

fn timeout() -> HalError {
    HalError::Timeout { message: "test".into() }
}

fn levels(op: &Op) -> Vec<(Output, f64)> {
    match op {
        Op::SetOutputs { levels, .. } => levels.iter().map(|l| (l.output, l.level)).collect(),
        _ => vec![],
    }
}

/// The ticket of the only call started, which must match `f`.
fn one(ops: &ManualOps, f: impl Fn(&Op) -> bool) -> u64 {
    let s = ops.take();
    assert_eq!(s.len(), 1, "{s:?}");
    assert!(f(&s[0].1), "{s:?}");
    s[0].0
}

/// A HAL that does not answer: the step returns at once, starts no second
/// call for what is out (acquire, renewal, an output), and sends the newest
/// value after the reply.
#[test]
fn a_hung_hal_blocks_nothing_and_the_newest_value_follows_the_reply() {
    let h = harness();
    let ops = split(&h);
    let o = h.script("a", &["stir"]);
    h.set("hw.stir.level", 0.5, &o);
    h.step();
    let acq = one(&ops, |op| matches!(op, Op::Acquire { .. }));
    // Still out: no second acquire, nothing applied.
    for _ in 0..3 {
        h.advance(1.0);
        h.step();
        assert!(ops.take().is_empty());
    }
    ops.grant(acq, 7);
    h.step();
    let set = one(&ops, |op| levels(op) == vec![(Output::Stir, 0.5)]);
    // Due for renewal while the apply is out.
    h.advance(11.0);
    h.step();
    let renew = one(&ops, |op| matches!(op, Op::Renew { lease: LeaseId(7), .. }));
    // Neither answers; the value changes twice.
    h.set("hw.stir.level", 0.6, &o);
    h.step();
    h.set("hw.stir.level", 0.7, &o);
    h.advance(11.0);
    h.step();
    assert!(ops.take().is_empty(), "nothing new while the calls are out");
    // While calls are out the step looks again soon.
    assert!(h.ad.step().is_some_and(|t| t <= h.clock.now() + Duration::from_millis(500)));
    ops.ok(set);
    h.step();
    assert_eq!(one(&ops, |op| levels(op) == vec![(Output::Stir, 0.7)]), set + 2, "only the newest value");
    ops.grant(renew, 7);
    h.step();
    assert!(ops.take().is_empty());
}

/// Replies in another order than the calls: each changes its own lease.
#[test]
fn replies_out_of_order_go_to_their_own_leases() {
    let h = harness();
    let ops = split(&h);
    let a = h.script("a", &["stir"]);
    let b = h.script("b", &["laser"]);
    h.set("hw.stir.level", 0.5, &a);
    h.set("hw.laser.level", 1.0, &b);
    h.step();
    let s = ops.take();
    assert_eq!(s.len(), 2, "{s:?}");
    let of = |name: &str| {
        s.iter()
            .find(|(_, op)| matches!(op, Op::Acquire { holder, .. } if holder.ends_with(name)))
            .unwrap()
            .0
    };
    let (ta, tb) = (of("/a"), of("/b"));
    ops.grant(tb, 2);
    ops.grant(ta, 1);
    h.step();
    let s = ops.take();
    let lease_of = |o: Output| {
        s.iter()
            .find_map(|(t, op)| match op {
                Op::SetOutputs { lease, levels, .. } if levels[0].output == o => Some((*t, *lease)),
                _ => None,
            })
            .unwrap()
    };
    let (ts, ls) = lease_of(Output::Stir);
    let (tl, ll) = lease_of(Output::Laser650);
    assert_eq!((ls, ll), (LeaseId(1), LeaseId(2)));
    ops.ok(tl);
    ops.ok(ts);
    h.step();
    assert!(ops.take().is_empty(), "both applied");
}

/// A reply about a lease given up meanwhile changes nothing: the next
/// owner's lease gets the value sent.
#[test]
fn a_late_reply_for_a_released_lease_changes_nothing() {
    let h = harness();
    let ops = split(&h);
    let a = h.script("a", &["stir"]);
    h.set("hw.stir.level", 0.5, &a);
    h.step();
    ops.grant(one(&ops, |op| matches!(op, Op::Acquire { .. })), 1);
    h.step();
    let set = one(&ops, |op| matches!(op, Op::SetOutputs { .. }));
    // `a` lets go; `b` takes the stirrer and wants the same level.
    h.store.release("stir", &a);
    h.step();
    let rel = one(&ops, |op| matches!(op, Op::Release { lease: LeaseId(1) }));
    let b = h.script("b", &["stir"]);
    h.set("hw.stir.level", 0.5, &b);
    h.step();
    let acq = one(&ops, |op| matches!(op, Op::Acquire { holder, .. } if holder.ends_with("/b")));
    ops.ok(set);
    ops.ok(rel);
    ops.grant(acq, 2);
    h.step();
    let s = ops.take();
    assert!(
        s.iter().any(|(_, op)| matches!(op, Op::SetOutputs { lease: LeaseId(2), .. }) && levels(op) == vec![(Output::Stir, 0.5)]),
        "the old lease's reply did not count for the new one: {s:?}"
    );
}

/// No reply by the deadline (the split call's `Timeout`): an unknown
/// outcome, sent again.
#[test]
fn a_timeout_is_an_unknown_outcome_and_sent_again() {
    let h = harness();
    let ops = split(&h);
    let a = h.script("a", &["stir"]);
    h.set("hw.stir.level", 0.5, &a);
    h.step();
    ops.grant(one(&ops, |op| matches!(op, Op::Acquire { .. })), 1);
    h.step();
    let set = one(&ops, |op| matches!(op, Op::SetOutputs { .. }));
    ops.reply(set, Err(timeout()));
    let next = h.ad.step();
    assert!(h.ad.status().errors.contains_key("STIR"));
    assert!(next.is_some_and(|t| t <= h.clock.now() + 2 * SEC), "retried");
    assert_eq!(levels(&ops.take()[0].1), vec![(Output::Stir, 0.5)]);
}

/// A renewal that comes back while a heater set is out: the set's reply
/// does not hide the refresh (the heater goes out again with a fresh TTL).
#[test]
fn a_ttl_refresh_is_not_lost_to_a_reply_in_flight() {
    let h = harness();
    let ops = split(&h);
    let o = h.script("thermostat", &["heater"]);
    h.set("hw.heater.duty", 0.3, &o);
    h.step();
    ops.grant(one(&ops, |op| matches!(op, Op::Acquire { .. })), 1);
    h.step();
    let set = one(&ops, |op| matches!(op, Op::SetOutputs { ttl: Some(_), .. }));
    h.advance(10.0);
    h.step();
    let renew = one(&ops, |op| matches!(op, Op::Renew { .. }));
    ops.grant(renew, 1);
    h.step();
    assert!(ops.take().is_empty(), "the heater's set is still out");
    ops.ok(set);
    h.step();
    let refresh = one(&ops, |op| levels(op) == vec![(Output::Heat, 0.3)] && matches!(op, Op::SetOutputs { ttl: Some(_), .. }));
    // Again with the refresh itself out at the next renewal.
    h.advance(10.0);
    h.step();
    let renew = one(&ops, |op| matches!(op, Op::Renew { .. }));
    ops.grant(renew, 1);
    h.step();
    ops.ok(refresh);
    h.step();
    one(&ops, |op| levels(op) == vec![(Output::Heat, 0.3)]);
}

/// A HAL re-initialisation while a set is out: its reply does not count,
/// the output is sent again.
#[test]
fn a_reapply_overtakes_a_reply_in_flight() {
    let h = harness();
    let ops = split(&h);
    let a = h.script("a", &["stir"]);
    h.set("hw.stir.level", 0.5, &a);
    h.step();
    ops.grant(one(&ops, |op| matches!(op, Op::Acquire { .. })), 1);
    h.step();
    let set = one(&ops, |op| matches!(op, Op::SetOutputs { .. }));
    h.ad.observe_boot_epoch(2);
    h.step();
    ops.ok(set);
    h.step();
    one(&ops, |op| levels(op) == vec![(Output::Stir, 0.5)]);
}

/// A grant that arrives after a shutdown is released at once.
#[test]
fn a_grant_after_a_shutdown_is_released() {
    let h = harness();
    let ops = split(&h);
    let a = h.script("a", &["stir"]);
    h.set("hw.stir.level", 0.5, &a);
    h.step();
    let acq = one(&ops, |op| matches!(op, Op::Acquire { .. }));
    h.ad.shutdown();
    ops.grant(acq, 9);
    h.ad.collect_ops();
    h.step();
    let s = ops.take();
    assert!(matches!(s[0].1, Op::Release { lease: LeaseId(9) }), "{s:?}");
}

/// A HAL that does not answer is noticed by the poll, which runs on the
/// same thread: the step itself never waits, however many calls are out.
#[test]
fn many_calls_out_the_step_still_returns_at_once() {
    let h = harness();
    let ops = split(&h);
    for (n, ns) in [("a", "stir"), ("b", "laser"), ("c", "heater"), ("d", "pump1")] {
        h.script(n, &[ns]);
    }
    let t0 = std::time::Instant::now();
    for _ in 0..50 {
        h.advance(1.0);
        h.step();
    }
    assert!(t0.elapsed() < Duration::from_secs(1));
    assert_eq!(ops.take().len(), 4, "one acquire each, never repeated");
}

// ---- requests of other threads, through the adapters thread ---------------

struct T {
    store: Arc<Store>,
    ad: Arc<RawAdapters>,
    ops: ManualOps,
    _t: AdapterThread,
}

/// Adapters on the system clock with their thread running.
fn threaded() -> T {
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let safety = SafetyConfig::default();
    let store = Store::new();
    declare_standard(
        &store,
        &safety,
        &DeviceFacts { id: "dev1".into(), slot: "M0".into(), led_version: 1, boot_epoch: 1 },
    )
    .unwrap();
    let ad = RawAdapters::new(store.clone(), MockReactor::new(), clock, HealthRegistry::new(), AdapterConfig::from_safety(&safety));
    let ops = ManualOps::default();
    ad.set_ops(Box::new(ops.clone()));
    let t = ad.spawn();
    T { store, ad, ops, _t: t }
}

/// Waits (real time) until a call matching `f` was started.
fn started(ops: &ManualOps, f: impl Fn(&Op) -> bool) -> u64 {
    for _ in 0..400 {
        if let Some((t, _)) = ops.take().into_iter().find(|(_, op)| f(op)) {
            return t;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("not started");
}

/// `apply_now` waits until the adapters thread's calls for the outputs
/// came back.
#[test]
fn apply_now_waits_for_the_adapters_thread() {
    let t = threaded();
    let o = Owner::Script("a".into());
    t.store.claim(&["stir"], &o).unwrap();
    t.store.write("hw.stir.level", Value::Float(0.5), Writer::Script("a")).unwrap();
    let ad = t.ad.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        ad.apply_now();
        let _ = tx.send(());
    });
    let acq = started(&t.ops, |op| matches!(op, Op::Acquire { .. }));
    assert!(rx.recv_timeout(Duration::from_millis(300)).is_err(), "waits for the acquire");
    t.ops.grant(acq, 1);
    let set = started(&t.ops, |op| matches!(op, Op::SetOutputs { .. }));
    assert!(rx.recv_timeout(Duration::from_millis(300)).is_err(), "waits for the set");
    t.ops.ok(set);
    rx.recv_timeout(Duration::from_secs(3)).expect("returns once applied");
}

/// A timed action goes out on the adapters thread, after the lease it
/// waits for; the HAL's answer comes back to the caller.
#[test]
fn start_action_goes_through_the_adapters_thread() {
    use chibio_api::hal::TimedAction;
    let t = threaded();
    let o = Owner::Script("a".into());
    t.store.claim(&["pump1"], &o).unwrap();
    let ad = t.ad.clone();
    let o2 = o.clone();
    let h = std::thread::spawn(move || {
        ad.start_action(&o2, &TimedAction::Pump { pump: PumpId::P1, direction: Direction::Forward }, 5 * SEC, None, in_secs(10.0))
    });
    let acq = started(&t.ops, |op| matches!(op, Op::Acquire { .. }));
    t.ops.grant(acq, 1);
    let run = started(&t.ops, |op| matches!(op, Op::RunPump { duration, .. } if *duration == 5 * SEC));
    t.ops.reply(run, Err(HalError::InvalidArgument { message: "no".into() }));
    let r = h.join().unwrap();
    assert!(matches!(r, Err(HalError::InvalidArgument { .. })), "{r:?}");
}

/// An absolute deadline `secs` from now (the threaded rig's system clock).
fn in_secs(secs: f64) -> MonoTime {
    SystemClock.now() + Duration::from_secs_f64(secs)
}

/// A pump run of 5 s for script `a` with `deadline`, started on a helper
/// thread (the script's): its result.
fn pump_run(t: &T, deadline: MonoTime) -> std::thread::JoinHandle<HalResult<()>> {
    use chibio_api::hal::TimedAction;
    let o = Owner::Script("a".into());
    t.store.claim(&["pump1"], &o).unwrap();
    let ad = t.ad.clone();
    std::thread::spawn(move || ad.start_action(&o, &TimedAction::Pump { pump: PumpId::P1, direction: Direction::Forward }, 5 * SEC, None, deadline))
}

/// A request whose deadline passes while it waits (here for the acquire of
/// its lease) is still sent once the lease is there, with no time left:
/// the HAL refuses it (`Timeout`), and that is the script's answer. The
/// adapters do not check the deadline themselves (review 3, B3).
#[test]
fn a_timed_action_late_for_its_deadline_is_sent_and_the_hal_refuses_it() {
    let t = threaded();
    let h = pump_run(&t, in_secs(0.3));
    let acq = started(&t.ops, |op| matches!(op, Op::Acquire { .. }));
    std::thread::sleep(Duration::from_millis(600));
    assert!(!h.is_finished(), "waits for the lease, then for the HAL");
    t.ops.grant(acq, 1);
    let run = started(&t.ops, |op| matches!(op, Op::RunPump { deadline: Some(d), .. } if d.is_zero()));
    assert!(!h.is_finished(), "waits for the HAL's answer");
    t.ops.reply(run, Err(timeout()));
    let r = h.join().unwrap();
    assert!(matches!(r, Err(HalError::Timeout { .. })), "{r:?}");
}

/// The HAL call carries the request's own deadline (the time left until
/// it), and the script waits for the call's end without a timeout of its
/// own, past the deadline too: here the `Timeout` that the HAL answers
/// for a start it refused.
#[test]
fn a_timed_action_goes_to_the_hal_with_its_deadline() {
    let t = threaded();
    let t0 = std::time::Instant::now();
    let h = pump_run(&t, in_secs(2.0));
    let acq = started(&t.ops, |op| matches!(op, Op::Acquire { .. }));
    t.ops.grant(acq, 1);
    let calls = {
        let mut c = Vec::new();
        for _ in 0..200 {
            c.extend(t.ops.take());
            if c.iter().any(|(_, op)| matches!(op, Op::RunPump { .. })) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        c
    };
    let (run, d) = calls
        .iter()
        .find_map(|(n, op)| match op {
            Op::RunPump { deadline, .. } => Some((*n, *deadline)),
            _ => None,
        })
        .expect("started");
    let d = d.expect("the request's deadline");
    let left = Duration::from_secs(2).saturating_sub(t0.elapsed());
    assert!(d <= Duration::from_secs(2) && d + Duration::from_millis(100) >= left, "{d:?}, {left:?} left");
    std::thread::sleep(Duration::from_millis(2500).saturating_sub(t0.elapsed()));
    assert!(!h.is_finished(), "waits for the call's end, past the deadline");
    t.ops.reply(run, Err(HalError::Timeout { message: "past its deadline".into() }));
    let r = h.join().unwrap();
    assert!(matches!(r, Err(HalError::Timeout { .. })), "{r:?}");
}

/// A start well before the deadline: the HAL's answer.
#[test]
fn a_timed_action_started_in_time_succeeds() {
    let t = threaded();
    let h = pump_run(&t, in_secs(10.0));
    let acq = started(&t.ops, |op| matches!(op, Op::Acquire { .. }));
    t.ops.grant(acq, 1);
    let run = started(&t.ops, |op| matches!(op, Op::RunPump { deadline: Some(d), .. } if *d > Duration::from_secs(8)));
    t.ops.ok(run);
    let r = h.join().unwrap();
    assert!(r.is_ok(), "{r:?}");
}
