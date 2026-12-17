//! Host tests of the device tooling (docs/FAULT-TEST-PLAN.md §4.2, §6.3): the `strace` driver against a
//! test process doing I2C-like ioctls on a regular file, the
//! campaign runner and the thread lookup against `chibio-hal --backend sim`.
//! Nothing here touches the device or any hardware.
//!
//! `strace` tests are skipped (with a message) when `strace` is missing or
//! may not attach on this host.

#![cfg(target_os = "linux")] // strace, /proc

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};

use chibio_testkit::device::{Abort, Campaign, Config, DeviceRig, Mode, RpcRig, Set, catalogue};
use chibio_testkit::report::Outcome;
use chibio_testkit::strace::{self, Errno, ExecThread, Injection, Pattern, Plan, Tools};

fn bins_dir() -> PathBuf {
    Path::new(env!("CARGO_BIN_EXE_chibio-fault-campaign")).parent().unwrap().to_path_buf()
}

fn build_hal() -> PathBuf {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let mut cmd = Command::new(env!("CARGO"));
        cmd.args(["build", "-q", "-p", "chibio-hal", "--bins"]);
        if bins_dir().ends_with("release") {
            cmd.arg("--release");
        }
        assert!(cmd.status().expect("cargo build").success(), "building chibio-hal failed");
    });
    bins_dir().join("chibio-hal")
}

fn wait_for<T>(what: &str, timeout: Duration, mut f: impl FnMut() -> Option<T>) -> T {
    let t0 = Instant::now();
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(t0.elapsed() < timeout, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

// ---------------------------------------------------------------------------
// The ioctl probe + strace
// ---------------------------------------------------------------------------

struct Probe {
    child: Child,
    threads: Vec<ExecThread>,
    watchdog_tid: u32,
    stats: Arc<Mutex<std::collections::BTreeMap<String, Vec<u64>>>>,
    _dir: tempfile::TempDir,
    file: PathBuf,
}

impl Probe {
    fn start(period_ms: u32) -> Probe {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("i2c-fake");
        std::fs::write(&file, b"x").unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_chibio-ioctl-probe"))
            .arg(&file)
            .args(["--secs", "120", "--period-ms", &period_ms.to_string()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap());
        let mut threads = Vec::new();
        let mut watchdog_tid = 0;
        for _ in 0..3 {
            let mut l = String::new();
            lines.read_line(&mut l).unwrap();
            let w: Vec<&str> = l.split_whitespace().collect();
            assert_eq!(w[0], "THREAD", "{l}");
            let tid: u32 = w[2].parse().unwrap();
            match strace::parse_exec_comm(w[1]) {
                Some(slot) => threads.push(ExecThread { tid, slot }),
                None => watchdog_tid = tid,
            }
        }
        threads.sort();
        let stats: Arc<Mutex<std::collections::BTreeMap<String, Vec<u64>>>> = Default::default();
        let s2 = stats.clone();
        std::thread::spawn(move || {
            for l in lines.lines().map_while(Result::ok) {
                let w: Vec<&str> = l.split_whitespace().collect();
                if w.first() == Some(&"STATS") {
                    s2.lock().unwrap().insert(w[1].to_string(), w[2..].iter().filter_map(|x| x.parse().ok()).collect());
                }
            }
        });
        Probe { child, threads, watchdog_tid, stats, _dir: dir, file }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn tools(&self) -> Tools {
        Tools { trace_path: self.file.clone(), ..Tools::default() }
    }

    /// `[total, ENOTTY, EREMOTEIO, ETIMEDOUT, other]` of a thread.
    fn stat(&self, name: &str) -> Vec<u64> {
        self.stats.lock().unwrap().get(name).cloned().unwrap_or_default()
    }

    fn wait_stats(&self) {
        wait_for("probe stats", Duration::from_secs(5), || (self.stats.lock().unwrap().len() == 3).then_some(()));
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn strace_usable() -> bool {
    match strace::check_strace_installed("strace") {
        Ok(_) => Command::new("timeout").arg("1").arg("true").status().is_ok(),
        Err(e) => {
            eprintln!("SKIP: {e}");
            false
        }
    }
}

fn attach(probe: &Probe, threads: Vec<ExecThread>, pattern: Pattern, secs: u64) -> Option<Injection> {
    let mut inj = Injection::start(&probe.tools(), probe.pid(), Plan { threads, pattern, secs }).expect("start");
    match inj.wait_attached(Duration::from_secs(5)) {
        Ok(()) => Some(inj),
        Err(e) => {
            eprintln!("SKIP: strace cannot attach here: {e}");
            inj.stop();
            None
        }
    }
}

#[test]
fn thread_lookup_by_name() {
    let p = Probe::start(20);
    let all = strace::select_threads(Path::new("/proc"), p.pid(), None).unwrap();
    assert_eq!(all, p.threads, "exactly the hal-exec-* threads");
    assert!(all.iter().all(|t| t.tid != p.watchdog_tid));
    let m1 = strace::select_threads(Path::new("/proc"), p.pid(), Some(&["M1".to_string()])).unwrap();
    assert_eq!(m1.len(), 1);
    assert_eq!(m1[0].slot, "M1");
    assert!(strace::select_threads(Path::new("/proc"), p.pid(), Some(&["M5".to_string()])).is_err());
    assert!(strace::select_threads(Path::new("/proc"), p.pid(), Some(&[])).is_err());
    // The name is verified right before attaching: the watchdog thread is refused even if named by tid.
    let wrong = ExecThread { tid: p.watchdog_tid, slot: "M0".into() };
    assert!(strace::verify_thread(Path::new("/proc"), p.pid(), &wrong).is_err());
    let r = Injection::start(&p.tools(), p.pid(), Plan { threads: vec![wrong], pattern: Pattern::Attach, secs: 5 });
    assert!(r.is_err(), "must not attach to hal-watchdog");
    // A swapped slot is refused too.
    let swapped = ExecThread { tid: p.threads[0].tid, slot: p.threads[1].slot.clone() };
    assert!(strace::verify_thread(Path::new("/proc"), p.pid(), &swapped).is_err());
    assert!(strace::leftover_strace(Path::new("/proc"), Some(&p.threads.iter().map(|t| t.tid).collect::<Vec<_>>())).is_empty());
}

#[test]
fn burst_hits_only_the_attached_executor_and_ends_cleanly() {
    if !strace_usable() {
        return;
    }
    let p = Probe::start(5);
    p.wait_stats();
    let m0 = p.threads.iter().find(|t| t.slot == "M0").unwrap().clone();
    let Some(inj) = attach(&p, vec![m0.clone()], Pattern::burst(Errno::Eremoteio), 2) else { return };
    assert_eq!(inj.argv[0][..3], ["timeout", "2", "strace"]);
    assert!(!inj.argv[0].iter().any(|a| a == "-f"));
    std::thread::sleep(Duration::from_millis(1200));
    let (m0s, m1s, wd) = (p.stat("hal-exec-M0"), p.stat("hal-exec-M1"), p.stat("hal-watchdog"));
    assert!(m0s[2] > 20, "M0 saw EREMOTEIO: {m0s:?}");
    assert_eq!(m1s[2] + wd[2], 0, "M1 and the watchdog thread untouched: {m1s:?} {wd:?}");
    // The natural end: `timeout` stops strace after 2 s (exit status 124 or 0 from the wrapper).
    let rep = inj.run_to_end(Duration::from_secs(3));
    assert!(rep.clean(), "{rep:?}");
    assert!(rep.secs_actual >= 1.9 && rep.secs_actual < 5.0, "{rep:?}");
    // After detaching, M0 gets plain results again (the stats lag by up to 0.5 s: compare two windows).
    std::thread::sleep(Duration::from_millis(1000));
    let a = p.stat("hal-exec-M0");
    std::thread::sleep(Duration::from_millis(1200));
    let b = p.stat("hal-exec-M0");
    assert_eq!(a[2], b[2], "no new injected errors after the detach: {a:?} -> {b:?}");
    assert!(b[1] > a[1] + 20, "plain ENOTTY results again: {a:?} -> {b:?}");
    assert!(strace::leftover_strace(Path::new("/proc"), Some(&[m0.tid])).is_empty());
}

#[test]
fn isolated_failures_and_early_stop() {
    if !strace_usable() {
        return;
    }
    let p = Probe::start(2);
    p.wait_stats();
    let all = p.threads.clone();
    let Some(mut inj) = attach(&p, all, Pattern::isolated(Errno::Etimedout, 5), 60) else { return };
    std::thread::sleep(Duration::from_millis(2000));
    for n in ["hal-exec-M0", "hal-exec-M1"] {
        let s = p.stat(n);
        assert!(s[3] > 10 && s[3] * 3 < s[0], "{n}: some, but a minority, of the calls time out: {s:?}");
    }
    assert_eq!(p.stat("hal-watchdog")[3], 0);
    // Stopping early ends the injection at once and leaves nothing.
    let t0 = Instant::now();
    let rep = inj.stop();
    assert!(t0.elapsed() < Duration::from_secs(4));
    assert!(rep.clean(), "{rep:?}");
    assert_eq!(rep.tids.len(), 2);
}

#[test]
fn delay_slows_the_executor_down() {
    if !strace_usable() {
        return;
    }
    let p = Probe::start(2);
    p.wait_stats();
    let m1 = p.threads.iter().find(|t| t.slot == "M1").unwrap().clone();
    let r0 = p.stat("hal-exec-M1")[0];
    std::thread::sleep(Duration::from_millis(1000));
    let free = p.stat("hal-exec-M1")[0] - r0;
    let Some(mut inj) = attach(&p, vec![m1], Pattern::delay(100_000), 30) else { return };
    let r1 = p.stat("hal-exec-M1")[0];
    std::thread::sleep(Duration::from_millis(1500));
    let slow = p.stat("hal-exec-M1")[0] - r1;
    assert!(slow * 4 < free, "free {free} calls/s, delayed {slow} per 1.5 s");
    assert!(inj.stop().clean());
}

#[test]
fn rules_in_front_of_a_live_target() {
    // check() on real threads: the watchdog thread cannot even be planned.
    let p = Probe::start(20);
    let cx = chibio_testkit::strace::Context {
        class: chibio_testkit::strace::HeaterClass::H0,
        backend_real: true,
        heat_off_asserted: true,
        h1: vec![],
        pump_busy_or_planned: false,
        hw0b_passed: false,
        empty_slots: Vec::new(),
    };
    let plan = Plan { threads: p.threads.clone(), pattern: Pattern::burst(Errno::Ebusy), secs: 61 };
    assert!(strace::check(&plan, &cx).is_err());
    let plan = Plan { threads: p.threads.clone(), pattern: Pattern::burst(Errno::Ebusy), secs: 60 };
    assert!(strace::check(&plan, &cx).is_ok());
}

// ---------------------------------------------------------------------------
// Against chibio-hal --backend sim
// ---------------------------------------------------------------------------

struct SimHal {
    child: Child,
    dir: tempfile::TempDir,
}

impl SimHal {
    fn start(extra: &[&str]) -> SimHal {
        let hal = build_hal();
        let dir = tempfile::tempdir().unwrap();
        let child = Command::new(hal)
            .args(["--backend", "sim", "--socket-dir"])
            .arg(dir.path())
            .args(extra)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        // The rig uses the external socket.
        let sock = dir.path().join("hal.ext.sock");
        wait_for("hal.ext.sock", Duration::from_secs(20), || sock.exists().then_some(()));
        SimHal { child, dir }
    }

    fn sock_dir(&self) -> &Path {
        self.dir.path()
    }
}

impl Drop for SimHal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn hal_threads_found_by_name_and_watchdog_excluded() {
    let hal = SimHal::start(&[]);
    let pid = hal.child.id();
    let threads = strace::exec_threads(Path::new("/proc"), pid).unwrap();
    assert!(threads.len() >= 2, "{threads:?}");
    assert!(threads.iter().any(|t| t.slot == "M0") && threads.iter().any(|t| t.slot == "M2"));
    for t in &threads {
        let comm = std::fs::read_to_string(format!("/proc/{pid}/task/{}/comm", t.tid)).unwrap();
        assert_eq!(comm.trim(), format!("hal-exec-{}", t.slot));
    }
    // The watchdog thread exists but is never selected.
    let names: Vec<String> = std::fs::read_dir(format!("/proc/{pid}/task")).unwrap().flatten().map(|e| std::fs::read_to_string(e.path().join("comm")).unwrap().trim().to_string()).collect();
    assert!(names.iter().any(|n| n == "hal-watchdog"), "{names:?}");
    let sel = strace::select_threads(Path::new("/proc"), pid, None).unwrap();
    assert!(sel.iter().all(|t| strace::parse_exec_comm(&t.comm()).is_some()));
    // The command for a sim executor, as the driver would build it.
    let m0 = sel.iter().find(|t| t.slot == "M0").unwrap();
    let c = strace::build_command(&Tools::default(), m0.tid, &Pattern::isolated(Errno::Eremoteio, 20), 120);
    assert_eq!(c.join(" "), format!("timeout 120 strace -p {} -P /dev/i2c-2 -e trace=ioctl -o /dev/null -e inject=ioctl:error=EREMOTEIO:when=20+20", m0.tid));
}

fn campaign_cfg(report: &Path, mode: Mode, only: &str) -> Config {
    Config { mode, tools: Tools::default(), only: Some(only.into()), report_dir: report.to_path_buf(), check_all_strace: false }
}

#[test]
fn campaign_refuses_the_wrong_backend() {
    let hal = SimHal::start(&[]);
    let rep = tempfile::tempdir().unwrap();
    let mut rig = RpcRig::new(hal.sock_dir());
    let mut c = Campaign::new(campaign_cfg(rep.path(), Mode::Execute, "x"), &mut rig);
    // Execute on a sim HAL for a real-backend set: refused (backend).
    let e = c.preflight(Set::DeviceH0).unwrap_err();
    assert!(matches!(e, Abort::Refused(_)), "{e}");
    // device-sim fits the backend.
    assert!(c.preflight(Set::DeviceSim).is_ok());
}

#[test]
fn dry_run_plans_strace_steps_against_the_sim_hal() {
    let hal = SimHal::start(&[]);
    let rep = tempfile::tempdir().unwrap();
    let mut rig = RpcRig::new(hal.sock_dir());
    assert!(rig.hal_info().unwrap().backend == chibio_api::hal::BackendKind::Sim);
    let mut c = Campaign::new(campaign_cfg(rep.path(), Mode::DryRun, "h0-delay-50ms"), &mut rig);
    c.run_sets(&[Set::DeviceH0]).expect("dry run");
    let r = &c.report.results[0];
    assert_eq!(r.name, "h0-delay-50ms");
    assert_eq!(r.result, Outcome::Pass, "{}", r.to_markdown());
    assert!(r.skipped_actions.iter().any(|s| s.contains("rules satisfied")), "{:?}", r.skipped_actions);
    // Hooks of the process rig are reported as unwired, not as passed.
    assert!(r.not_evaluated.iter().any(|s| s.contains("unwired")), "{:?}", r.not_evaluated);
    let line = c.log.iter().find(|l| l.contains("would run")).expect("printed command");
    assert!(line.contains("timeout 30 strace -p ") && line.contains("-e trace=ioctl") && line.contains("inject=ioctl:delay_enter=50000"), "{line}");
    // Nothing was attached.
    assert!(strace::leftover_strace(Path::new("/proc"), Some(&[])).is_empty());
    assert!(rep.path().join("fault-report.md").exists() && rep.path().join("fault-report.jsonl").exists());
}

#[test]
fn execute_without_prerequisites_is_refused_and_rules_are_enforced_in_the_run() {
    let hal = SimHal::start(&[]);
    let rep = tempfile::tempdir().unwrap();
    let mut rig = RpcRig::new(hal.sock_dir());
    let mut c = Campaign::new(campaign_cfg(rep.path(), Mode::Execute, "x"), &mut rig);
    // H1 scenario in Execute mode on the sim: its prerequisites have not passed.
    let s = catalogue(Set::DeviceH1).into_iter().find(|s| s.name == "h1-isolated-S5-one").unwrap();
    let r = c.run_scenario(&s);
    assert_eq!(r.result, Outcome::Error);
    assert!(r.first_failure.unwrap().contains("prerequisite"), "no strace was attached");
}
