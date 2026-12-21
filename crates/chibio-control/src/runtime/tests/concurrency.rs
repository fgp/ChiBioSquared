//! Concurrency regressions of the script host (including the
//! script-liveness check). They use the virtual clock and
//! ordering assertions, not wall-clock bounds.

use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use chibio_api::control::HandlerRun;

use super::*;

/// Real-time bound for "eventually" polls (generous: it only matters when the
/// code under test is broken).
const POLL: Duration = Duration::from_secs(10);

/// Runs a closure when dropped (also on a failing assertion), so that helper
/// threads end and a failing test does not hang in `thread::scope`.
struct OnDrop<F: FnMut()>(F);

impl<F: FnMut()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        (self.0)()
    }
}

fn until(what: &str, mut f: impl FnMut() -> bool) {
    let t0 = std::time::Instant::now();
    while !f() {
        assert!(t0.elapsed() < POLL, "timed out waiting for: {what}");
        thread::sleep(Duration::from_millis(2));
    }
}

// ---- lock order status -> timers ----------------------------------

/// A commit with `emit` (which takes every script's `timers` lock and must
/// read the `failed` flags, i.e. `status`, only before that) against
/// concurrent `status()` calls (`status` then `timers`). The old order was an
/// AB-BA deadlock. A watchdog turns a hang into a failure: no step for
/// 20 s (real time); the whole run may take much longer on a busy machine
/// (1.4 s alone, over 60 s with 12 test processes on 6 cores). The workload
/// runs on its own thread so that the hung threads do not block the test.
#[test]
fn commit_with_emit_does_not_deadlock_against_status() {
    use std::sync::atomic::AtomicU64;
    let (tx, rx) = std::sync::mpsc::channel();
    let steps = std::sync::Arc::new(AtomicU64::new(0));
    let progress = steps.clone();
    thread::spawn(move || {
        let h = harness();
        h.run(&[
            (
                "src",
                r#"declare_event("a"); declare_event("b"); declare_event("c"); on(every(1.0), "run"); state.n = 0;
                   fn run(info) { state.n += 1; emit("a"); emit("b"); emit("c"); }"#,
            ),
            ("sub", r#"on(event("src.a"), "h"); state.n = 0; fn h(info) { state.n += 1; }"#),
            ("idle", r#"on(every(1000.0), "h"); fn h(info) {}"#),
        ]);
        let stop = AtomicBool::new(false);
        thread::scope(|sc| {
            for _ in 0..3 {
                sc.spawn(|| {
                    while !stop.load(Ordering::SeqCst) {
                        let _ = h.host.status();
                    }
                });
            }
            let _end = OnDrop(|| stop.store(true, Ordering::SeqCst));
            for _ in 0..3000 {
                h.adv(1.0);
                progress.fetch_add(1, Ordering::SeqCst);
            }
        });
        assert_eq!(h.state("src")["n"], 3001);
        let _ = tx.send(());
    });
    let mut last = 0;
    loop {
        match rx.recv_timeout(Duration::from_secs(20)) {
            Ok(()) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                let now = steps.load(Ordering::SeqCst);
                assert!(now > last, "deadlock: commits with emit against status() hung at step {now} of 3000");
                last = now;
            }
            Err(e) => panic!("the run failed (at step {} of 3000): {e}", steps.load(Ordering::SeqCst)),
        }
    }
}

const SLOW: &str = r#"on(every(1.0), "run"); fn run(info) { measure(#{ od: 16 }, "done"); } fn done(info, result) {}"#;
const HEATER: &str = r#"own(["heater"]); on(every(1.0), "run"); fn run(info) { hw.heater.duty = 0.3; }"#;

/// `stop()` does not wait for a measurement (which would need virtual time to
/// finish), and the measurement's thread ends.
#[test]
fn stop_does_not_wait_for_a_measurement() {
    let h = harness();
    let base = h.clock.participant_count();
    h.run(&[("a", SLOW), ("b", HEATER)]);
    assert_eq!(h.f("hw.heater.duty"), 0.3);
    h.host.stop(); // time has not advanced
    assert_eq!(h.f("hw.heater.duty"), 0.0);
    assert_eq!(h.store.owner_of("heater"), Some(Owner::None));
    // (What is left is the completion thread, in its long poll.)
    until("the measurement's thread has ended", || h.clock.participant_count() <= base + 1);
}

/// An activation right after a deactivation, while another script measures,
/// must not have its ownership released by that deactivation.
#[test]
fn activation_during_deactivation_keeps_its_ownership() {
    let h = harness();
    h.run(&[("a", SLOW), ("b", HEATER)]);
    thread::scope(|sc| {
        let _end = OnDrop(|| h.clock.set_auto_advance(true));
        let off = sc.spawn(|| h.host.deactivate("b", "user").unwrap());
        off.join().unwrap();
        // `a` measures meanwhile; `b` is off at once.
        assert_eq!(h.store.owner_of("heater"), Some(Owner::None));
        h.host.activate("b").unwrap();
        assert_eq!(h.store.owner_of("heater"), Some(Owner::Script("b".into())));
    });
    assert_eq!(h.store.owner_of("heater"), Some(Owner::Script("b".into())));
}

#[test]
fn spawn_failure_leaves_no_threads_and_no_ownership() {
    let h = harness();
    h.load(&[
        ("a", HEATER),
        ("b", r#"own(["stir"]); on(every(1.0), "run"); fn run(info) { hw.stir.level = 0.5; }"#),
    ])
    .unwrap();
    let base = h.clock.participant_count();
    // `start` spawns the monitor (0), then a thread per script (1, 2).
    {
        *h.host.fail_spawn.lock().unwrap() = Some(0);
        let e = h.host.start(StartOptions::default()).unwrap_err();
        assert!(format!("{e:?}").contains("injected"), "{e:?}");
        assert!(!h.host.is_running());
        h.settle();
        assert_eq!(h.clock.participant_count(), base, "{}", h.clock.describe());
    }
    // A failing script thread (spawned by `start`, after the monitor): no
    // thread is left, nothing is owned.
    *h.host.fail_spawn.lock().unwrap() = Some(2);
    let e = h.host.start(StartOptions::default()).unwrap_err();
    assert!(format!("{e:?}").contains("injected"), "{e:?}");
    assert!(!h.host.is_running());
    // (The detached completion poller ends after its long poll.)
    h.adv(3.0);
    assert_eq!(h.clock.participant_count(), base, "{}", h.clock.describe());
    assert_eq!(h.store.owner_of("heater"), Some(Owner::None));
    h.host.start(StartOptions::default()).unwrap();
    h.settle();
    // The host is still usable.
    h.activate("a");
    assert_eq!(h.f("hw.heater.duty"), 0.3);
}

// ---- script liveness ---------------------------------------------------------

/// A recorder that runs `on_finish` (on the script thread) at the end of the
/// first handler run of script `w`.
struct Hooked {
    inner: Arc<MemoryRecorder>,
    first: AtomicBool,
    on_finish: Box<dyn Fn() + Send + Sync>,
}

impl Recorder for Hooked {
    fn event(&self, kind: crate::runtime::EventKind, source: &str, event: &str, data: serde_json::Value) {
        self.inner.event(kind, source, event, data)
    }
    fn run_finished(&self, script: &str, run: &HandlerRun) {
        if script == "w" && self.first.swap(false, Ordering::SeqCst) {
            (self.on_finish)();
        }
        self.inner.run_finished(script, run)
    }
}

fn hooked(on_finish: impl Fn(&Arc<dyn Clock>) + Send + Sync + 'static) -> H {
    harness_rec(Limits::default(), move |inner, clock| {
        Arc::new(Hooked {
            inner,
            first: AtomicBool::new(true),
            on_finish: Box::new(move || on_finish(&clock)),
        })
    })
}

#[test]
fn panic_in_a_run_is_contained_and_the_script_stays_active() {
    // The panic (here: in the recorder, on the script thread) ends the run,
    // not the thread: the script is marked "last run failed" and carries on.
    let h = hooked(|_| panic!("injected script thread panic"));
    h.run(&[
        ("w", HEATER),
        ("good", r#"on(every(10.0), "run"); state.n = 0; fn run(info) { state.n += 1; }"#),
    ]);
    h.settle();
    assert!(h.errors("w")[0].contains("injected script thread panic"), "{:?}", h.errors("w"));
    assert!(h.failed("w"));
    assert!(h.active("w"));
    assert!(h.healthy("w"));
    assert_eq!(h.store.owner_of("heater"), Some(Owner::Script("w".into())));
    h.adv(5.0);
    assert!(!h.failed("w"), "the next successful run clears the diagnostic");
    assert!(h.wedged.lock().unwrap().is_empty());
    assert!(!h.failed("good"));
}

#[test]
fn script_thread_stalled_outside_a_handler_is_wedged() {
    // The thread sleeps (on the virtual clock) after its handler, outside
    // any handler deadline: nothing can cancel it, so the runtime calls its
    // wedge hook (the process restarts). The script is not deactivated and
    // its ownership is not released; its outputs stop being renewed.
    let h = hooked(|clock| clock.sleep(Duration::from_secs(3600)));
    h.run(&[("w", HEATER)]);
    h.adv(25.0);
    assert!(h.wedged.lock().unwrap().is_empty());
    assert!(h.healthy("w"));
    h.adv(10.0);
    let w = h.wedged.lock().unwrap().clone();
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(w[0].contains("script w") && w[0].contains("no progress"), "{w:?}");
    assert!(!h.healthy("w"));
    assert!(h.active("w"));
    assert!(h.status("w").last_error.unwrap().message.contains("wedged"));
    assert_eq!(h.store.owner_of("heater"), Some(Owner::Script("w".into())));
    h.adv(100.0);
    assert_eq!(h.wedged.lock().unwrap().len(), 1, "once per wedge");
}
