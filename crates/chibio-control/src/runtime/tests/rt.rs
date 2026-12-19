//! The real-time throttle of a script thread (design.md 11.6). The host runs
//! unprivileged, so the kernel never sends `SIGXCPU`: the host tests send
//! it to the script thread as the kernel would at the soft limit, and
//! check that the thread pauses at its next Rhai operation (not inside a
//! native call), counts the pause in its status and runs on. The kernel's
//! own part runs on the device (ignored tests here and in `chibio_cq::rt`).

use std::time::{Duration, Instant};

use chibio_cq::rt;

use super::*;

/// The limit is per process; the host tests of this binary use this one.
fn install() {
    rt::install_budget(rt::Budget::THROTTLE).unwrap();
}

fn wait(what: &str, mut f: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !f() {
        assert!(t0.elapsed() < Duration::from_secs(10), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The thread of this process named `name` (`/proc/self/task/*/comm`).
fn thread_named(name: &str) -> i32 {
    let found = std::fs::read_dir("/proc/self/task").unwrap().flatten().find_map(|e| {
        let comm = std::fs::read_to_string(e.path().join("comm")).ok()?;
        (comm.trim_end() == name).then(|| e.file_name().to_string_lossy().parse().ok())?
    });
    found.unwrap_or_else(|| panic!("no thread named {name}"))
}

/// The CPU time of thread `tid` of this process.
fn thread_cpu(tid: i32) -> Duration {
    // MAKE_THREAD_CPUCLOCK(tid, CPUCLOCK_SCHED) of the kernel.
    let clock = ((!tid) << 3) | 6;
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: clock_gettime into a live timespec.
    assert_eq!(unsafe { libc::clock_gettime(clock, &mut ts) }, 0, "thread {tid}'s CPU clock");
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

const SPIN: &str = r#"
declare_variable("running", #{ direction: "input", defaultvalue: true });
on(every(100.0), "run");
fn run(info) { while rtspin.running { } }
"#;

#[test]
fn a_flagged_script_thread_pauses_counts_and_runs_on() {
    install();
    let h = harness_with(Limits { max_operations: u64::MAX, ..Limits::default() });
    h.load(&[("rtspin", SPIN)]).unwrap();
    h.host.start(StartOptions::default()).unwrap();
    h.host.activate("rtspin").unwrap();
    wait("the run", || matches!(h.status("rtspin").state, ScriptState::InHandler { .. }));
    assert_eq!(h.status("rtspin").rt_throttles, 0);
    let tid = thread_named("script:rtspin");

    // Stuck in its loop past the soft limit: paused for a second, counted,
    // still in its run.
    for n in 1..=2 {
        let t0 = Instant::now();
        rt::signal_soft_limit(tid).unwrap();
        wait("the pause", || h.status("rtspin").rt_throttles == n);
        assert!(t0.elapsed() >= rt::THROTTLE_PAUSE, "counted after {:?}", t0.elapsed());
        assert!(matches!(h.status("rtspin").state, ScriptState::InHandler { .. }), "the loop goes on");
    }

    // The run ends normally.
    h.set_api("rtspin.running", false);
    wait("the end of the run", || h.status("rtspin").last_run.is_some());
    assert_eq!(h.status("rtspin").rt_throttles, 2);
    assert!(h.errors("rtspin").is_empty(), "{:?}", h.errors("rtspin"));
    assert!(h.wedged.lock().unwrap().is_empty());
    h.host.stop();
}

/// The flag set while the thread is inside a native call: it pauses only
/// at its next Rhai operation, after the call returned.
#[test]
fn a_script_thread_flagged_in_a_native_call_pauses_at_its_next_operation() {
    install();
    let h = harness();
    h.load(&[(
        "rtnat",
        r#"on(every(100.0), "run"); state.after = false;
           fn run(info) { test_block(5.0); state.after = true; }"#,
    )])
    .unwrap();
    h.host.start(StartOptions::default()).unwrap();
    h.host.activate("rtnat").unwrap();
    h.settle();
    assert!(matches!(h.status("rtnat").state, ScriptState::InHandler { .. }));
    rt::signal_soft_limit(thread_named("script:rtnat")).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(h.status("rtnat").rt_throttles, 0, "paused inside the native call");

    let t0 = Instant::now();
    h.adv(5.0);
    assert_eq!(h.status("rtnat").rt_throttles, 1);
    assert!(t0.elapsed() >= rt::THROTTLE_PAUSE, "the run ended after {:?}", t0.elapsed());
    assert_eq!(h.state("rtnat")["after"], serde_json::json!(true));
    assert!(h.errors("rtnat").is_empty(), "{:?}", h.errors("rtnat"));
    h.host.stop();
}

/// On the device (root): a script spinning at `SCHED_FIFO` is throttled by
/// the kernel's soft limit: about 5 % of the CPU over 5 s, its process
/// alive, the pauses in its status. Run with
/// `chibio_control-<hash> --ignored --test-threads=1 --nocapture runtime::tests::rt::kernel`.
#[test]
#[ignore = "needs real-time priority (root): run on the device"]
fn kernel_throttles_a_script_spinning_at_real_time_priority() {
    rt::init(rt::Mode::On);
    install();
    let h = harness_with(Limits { max_operations: u64::MAX, ..Limits::default() });
    h.load(&[("rtspin", SPIN)]).unwrap();
    h.host.start(StartOptions::default()).unwrap();
    h.host.activate("rtspin").unwrap();
    wait("the run", || matches!(h.status("rtspin").state, ScriptState::InHandler { .. }));
    let tid = thread_named("script:rtspin");
    let policy = rt::current_policy(tid).unwrap();
    let (c0, t0) = (thread_cpu(tid), Instant::now());
    std::thread::sleep(Duration::from_secs(5));
    let (cpu, wall) = (thread_cpu(tid) - c0, t0.elapsed());
    let in_run = matches!(h.status("rtspin").state, ScriptState::InHandler { .. });
    h.set_api("rtspin.running", false);
    wait("the end of the run", || h.status("rtspin").last_run.is_some());
    let n = h.status("rtspin").rt_throttles;
    rt::init(rt::Mode::Off);
    let share = cpu.as_secs_f64() / wall.as_secs_f64();
    eprintln!(
        "script thread {policy:?}: CPU {cpu:?} in {wall:?} ({:.1} %), {n} pause(s), still in its run: {in_run}",
        share * 100.0
    );
    assert_eq!(policy, (libc::SCHED_FIFO, 30), "needs real-time priority (root)");
    assert!(in_run, "the loop goes on between the pauses");
    assert!(n >= 3, "{n} pauses");
    assert!(share < 0.15, "{:.1} % of the CPU", share * 100.0);
    assert!(h.errors("rtspin").is_empty(), "{:?}", h.errors("rtspin"));
    h.host.stop();
}

/// A measurement: the CPU time of loading (compiling and running the top
/// level of) the largest library script, `std/legacy_control.rhai`.
/// `chibio_control-<hash> --ignored --nocapture runtime::tests::rt::compile_time`.
#[test]
#[ignore = "a measurement"]
fn compile_time_of_the_largest_library_script() {
    const SRC: &str = include_str!("../../../../../scripts/std/legacy_control.rhai");
    let h = harness();
    let cpu = || thread_cpu(rt::gettid());
    let mut times = Vec::new();
    for _ in 0..5 {
        let c0 = cpu();
        h.host.validate(&[("legacy_control".to_string(), SRC.to_string())]).unwrap();
        times.push(cpu() - c0);
    }
    eprintln!("legacy_control.rhai ({} bytes): load CPU time {times:?}", SRC.len());
}
