//! The real-time budget of a script thread (proposal 10; WP14's tests).
//! The host runs unprivileged, so the kernel never sends `SIGXCPU`: the
//! test sends it to the script thread as the kernel would at the soft
//! limit, and checks the demotion in the status and the re-promotion only
//! after the delay, at the end of a handler run. The kernel's own part is
//! `chibio_cq::rt::tests::kernel_demotes_a_spinning_fifo_thread`
//! (ignored: needs root).

use std::time::{Duration, Instant};

use chibio_cq::rt::{self, BudgetConfig};

use super::*;

const SPIN: &str = r#"
export("go", #{ direction: "input", default: true });
on(every(1.0), "run");
fn run(info) { while rtspin.go { } }
"#;

fn wait(what: &str, mut f: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !f() {
        assert!(t0.elapsed() < Duration::from_secs(10), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_spinning_script_is_demoted_shown_and_promoted_only_after_the_delay_at_the_end_of_a_run() {
    // The budget is per process; no other test of this binary installs one.
    let delay = Duration::from_millis(1000);
    rt::install_budget(BudgetConfig { repromote_after: delay, ..BudgetConfig::default() }).unwrap();
    let h = harness_with(Limits { max_operations: u64::MAX, ..Limits::default() });
    h.load(&[("rtspin", SPIN)]).unwrap();
    h.host.start(StartOptions::default()).unwrap();
    h.host.activate("rtspin").unwrap();
    wait("the run", || matches!(h.status("rtspin").state, ScriptState::InHandler { .. }));
    let b = rt::threads().into_iter().find(|b| b.name() == "script:rtspin").expect("the script thread's budget");
    assert_eq!((h.status("rtspin").rt_demotions, h.status("rtspin").rt_demoted), (0, false));

    // Stuck in its loop past the budget: demoted, and the status shows it.
    rt::signal_soft_limit(b.tid()).unwrap();
    wait("the demotion", || h.status("rtspin").rt_demotions == 1);
    assert!(h.status("rtspin").rt_demoted);
    assert!(matches!(h.status("rtspin").state, ScriptState::InHandler { .. }), "the loop goes on (demoted)");

    // Past the delay, but still in the run: not promoted.
    std::thread::sleep(delay + Duration::from_millis(300));
    assert!(h.status("rtspin").rt_demoted, "promoted while it runs");
    assert_eq!(b.promotions(), 0);

    // The run ends: promoted just before the thread waits.
    h.set_api("rtspin.go", false);
    wait("the promotion", || !h.status("rtspin").rt_demoted);
    assert_eq!((b.promotions(), h.status("rtspin").rt_demotions), (1, 1));

    // Demoted again; a run that ends before the delay keeps it demoted, the
    // first one after it promotes.
    rt::signal_soft_limit(b.tid()).unwrap();
    wait("the second demotion", || h.status("rtspin").rt_demotions == 2);
    h.adv(1.0);
    assert!(h.status("rtspin").last_run.is_some());
    assert!(h.status("rtspin").rt_demoted, "promoted before the delay");
    std::thread::sleep(delay + Duration::from_millis(100));
    assert!(h.status("rtspin").rt_demoted, "promoted without a run");
    h.adv(1.0);
    assert!(!h.status("rtspin").rt_demoted);
    assert_eq!(b.promotions(), 2);
    assert!(h.wedged.lock().unwrap().is_empty());
    h.host.stop();
}
