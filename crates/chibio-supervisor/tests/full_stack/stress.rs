//! Stress on the whole stack (stage 5 of docs/datasink.md): whole
//! experiments (create, a member added later, scripts on and off, a script
//! added, manual overrides that expire, pauses by a HAL restart, the end)
//! with faults in every phase: the datalogger stopped (`SIGSTOP`, its
//! senders' sockets fill up), killed, its database locked by another
//! writer; reactors killed before, during and after their join, mid-run,
//! during a resume and during the end; the manager killed. After each
//! step, once healed, and after each end, the data are checked against the
//! design:
//!
//! * the run converges: every member running in the experiment, its join
//!   confirmed, its scripts running, the value the user set last in the live
//!   view (also after a resume: it was durable before the fault);
//! * the manager's live view agrees with the datalogger's, the stored state
//!   with both (the user's value, every live variable stored);
//! * while the datalogger is stopped no owner blocks: the reactors answer
//!   RPCs at once, their HAL leases are renewed (the adapters thread runs),
//!   the scripts go on (the probe's count jumps by the stall);
//! * history: a probe that counts once a second has no gap outside a fault
//!   that may lose data, and the steps lost to a stopped datalogger are at
//!   most what the senders counted (`datalogger/dropped_updates`); the
//!   records' `seq` has no gap (V9); the user's value's history holds only
//!   values the user set; the CSV export is in `t_exp` order (G7);
//! * the end leaves nothing recorded or running: no current experiment,
//!   every reactor idle without script threads, no script key in either
//!   live view, the `recorded` table empty;
//! * memory: the processes' resident memory, reported (and bounded).
//!
//! `#[ignore]`d: real time, minutes per experiment. `STRESS_SECS` (default
//! 600: experiments are started until then), `STRESS_STEPS` (faults per
//! experiment, default 6), `STRESS_SEED` (default: the time).

use std::collections::{BTreeMap, BTreeSet};
use std::time::{SystemTime, UNIX_EPOCH};

use chibio_api::control::{ExperimentCondition, ScriptState};
use chibio_api::hal::Reactor as _;
use chibio_api::ids::ManualSession;
use chibio_api::stream::{ClearPattern, ListenRequest, StreamItem, keys};
use chibio_api::vars::VarName;
use chibio_cq::services::datalogger as dl;

use super::*;

/// Four recorded variables, written once a second (load on the sinks).
const NOISY: &str = r#"
declare_variable("a", #{ defaultvalue: 0.0, record: true });
declare_variable("b", #{ defaultvalue: 0.0, record: true });
declare_variable("c", #{ defaultvalue: 0.0, record: true });
declare_variable("d", #{ defaultvalue: 0.0, record: true });
on(every(1.0), "tick");
state.i = 0;
fn tick(info) { state.i += 1; noisy.a = state.i * 1.0; noisy.b = state.i * 2.0; noisy.c = state.i * 3.0; noisy.d = state.i * 0.5; }
"#;

/// The user's inputs, never switched on (its thread sends them).
const WRITER: &str = r#"
declare_variable("x", #{ direction: "input", defaultvalue: 0, record: true });
declare_variable("y", #{ direction: "input", defaultvalue: 0 });
"#;

/// A second probe, added to a running member.
const PROBE2: &str = r#"
declare_variable("n", #{ defaultvalue: 0, record: true });
on(every(1.0), "tick");
state.n = 0;
fn tick(info) { state.n += 1; probe2.n = state.n; }
"#;

fn scripts() -> Vec<ScriptSpec> {
    let spec = |n: &str, path: &str| ScriptSpec { name: n.into(), path: path.into() };
    vec![
        spec("thermostat", "test/thermostat.rhai"),
        spec("probe", "test/probe.rhai"),
        spec("noisy", "test/noisy.rhai"),
        spec("writer", "test/writer.rhai"),
    ]
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|s| s.parse().ok()).unwrap_or(default)
}

fn wall_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64
}

/// A small deterministic generator.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n.max(1)
    }
    fn secs(&mut self, from: f64, to: f64) -> Duration {
        Duration::from_millis((from * 1000.0) as u64 + self.below(((to - from) * 1000.0) as u64 + 1))
    }
    fn pick<'a, T>(&mut self, v: &'a [T]) -> &'a T {
        &v[self.below(v.len() as u64) as usize]
    }
}

fn sigstop(pid: u32) {
    // SAFETY: kill(2) on a pid of this test's stack.
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGSTOP) };
}

fn sigcont(pid: u32) {
    // SAFETY: as above.
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGCONT) };
}

fn rss_kb(pid: u32) -> Option<u64> {
    let st = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    st.lines().find_map(|l| l.strip_prefix("VmRSS:")).and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
}

/// A fault and when it may have lost data (wall ms).
#[derive(Clone, Debug)]
struct Window {
    what: String,
    /// The device it hit (`None`: every device).
    device: Option<DeviceId>,
    from: i64,
    to: i64,
    /// History steps may be missing in it (marked or counted).
    loses: bool,
    /// The datalogger stopped (its senders' drops are counted).
    stall: bool,
    /// A reactor process restarted: a counter may go back.
    restart: bool,
}

/// What a run of the stress keeps.
#[derive(Default)]
struct Log {
    windows: Vec<Window>,
    /// `datalogger/dropped_updates` gained during the stalls.
    dropped_in_stalls: u64,
    /// Reactor RPC latencies while the datalogger was stopped (ms).
    rpc_ms: Vec<u64>,
    /// The smallest time left on a reactor's HAL lease while the
    /// datalogger was stopped (ms), and the largest seen.
    lease_min_ms: Option<u64>,
    lease_max_ms: u64,
    /// Per stall: its length (s), the probe's advance over it, and how
    /// long after it the live view showed that (s).
    stall_advance: Vec<(f64, i64, f64)>,
    rss_max: BTreeMap<String, u64>,
    counts: BTreeMap<String, u32>,
    /// Missing probe steps per kind.
    gaps: BTreeMap<String, i64>,
    experiments: u32,
}

impl Log {
    fn count(&mut self, what: &str) {
        *self.counts.entry(what.to_string()).or_default() += 1;
    }
    fn window(&mut self, what: &str, device: Option<&DeviceId>, from: i64, to: i64, loses: bool) {
        let stall = what.starts_with("datalogger stop");
        let restart = what.contains("reactor kill");
        self.windows.push(Window { what: what.into(), device: device.cloned(), from, to, loses, stall, restart });
        self.count(what.split(' ').take(2).collect::<Vec<_>>().join(" ").as_str());
    }
    fn list(&self) -> String {
        self.windows.iter().map(|w| format!("\n  {} {:?} {}..{}", w.what, w.device, w.from, w.to)).collect()
    }
    /// Extends the windows still open (to = 0) to now: the run converged.
    fn healed(&mut self) {
        let now = wall_ms();
        for w in self.windows.iter_mut().filter(|w| w.to == 0) {
            w.to = now;
        }
    }
}

/// The live views of a subscription's snapshot: per device (`None`: the
/// system), key → value; nulls left out.
fn dl_view(st: &Stack) -> Option<BTreeMap<Option<DeviceId>, BTreeMap<String, PlainValue>>> {
    let mut l = dl::DataloggerListen::connect(dl::ext_socket_path(st.sock.path()), "stress", ListenRequest::default()).ok()?;
    let mut m: BTreeMap<Option<DeviceId>, BTreeMap<String, PlainValue>> = BTreeMap::new();
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until {
        match l.next(Duration::from_millis(300)).ok()? {
            Some(StreamItem::Values { device, entries }) => {
                let d = m.entry(device).or_default();
                for e in entries {
                    match e.value {
                        Some(v) => d.insert(e.key, v),
                        None => d.remove(&e.key),
                    };
                }
            }
            Some(StreamItem::Cleared { device, keys }) => {
                let d = m.entry(Some(device)).or_default();
                for k in keys {
                    d.remove(&k);
                }
            }
            Some(_) => {}
            None => break,
        }
    }
    Some(m)
}

fn dropped_updates(st: &Stack) -> Option<u64> {
    match dl_view(st)?.get(&None)?.get(keys::DATALOGGER_DROPPED_UPDATES)? {
        PlainValue::Int(i) => Some(*i as u64),
        _ => None,
    }
}

/// The manager's live view of `device`, nulls left out.
fn manager_view_of(st: &Stack, device: &DeviceId) -> Option<BTreeMap<String, PlainValue>> {
    let e = st.control().state(Some(device.clone()), String::new()).ok()?;
    Some(e.into_iter().filter_map(|e| Some((e.key, e.value?))).collect())
}

/// Equal values, floats within an ulp or so: the manager's API is JSON,
/// and `serde_json` (without its `float_roundtrip` feature) may read a
/// float one ulp off.
fn same(a: Option<&PlainValue>, b: Option<&PlainValue>) -> bool {
    fn close(a: &serde_json::Value, b: &serde_json::Value) -> bool {
        use serde_json::Value as J;
        match (a, b) {
            (J::Number(x), J::Number(y)) if x.is_f64() || y.is_f64() => {
                let (x, y) = (x.as_f64().unwrap_or(f64::NAN), y.as_f64().unwrap_or(f64::NAN));
                (x - y).abs() <= 1e-12 * x.abs().max(y.abs())
            }
            (J::Object(x), J::Object(y)) => x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| close(v, w))),
            (J::Array(x), J::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(v, w)| close(v, w)),
            _ => a == b,
        }
    }
    match (a, b) {
        (Some(a), Some(b)) => close(&a.to_json(), &b.to_json()),
        (a, b) => a == b,
    }
}

/// The manager's join status of `device`: the folder of its confirmed run.
fn joined_to(st: &Stack, device: &DeviceId) -> Option<String> {
    let e = st.control().state(None, format!("manager/join/{device}")).ok()?;
    let j = e.into_iter().next()?.value?.to_json();
    j.get("experiment")?.as_str().map(String::from)
}

fn int_of(v: Option<&PlainValue>) -> Option<i64> {
    match v? {
        PlainValue::Int(i) => Some(*i),
        PlainValue::Float(f) => Some(*f as i64),
        _ => None,
    }
}

fn reactor_pid(st: &Stack, d: &DeviceId) -> Option<u32> {
    chibio_cq::pidlock::holder(&reactor_wire::lock_path(st.sock.path(), d))
}

/// Script threads of process `pid`.
fn script_threads(pid: u32) -> Vec<String> {
    std::fs::read_dir(format!("/proc/{pid}/task"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| std::fs::read_to_string(e.path().join("comm")).ok())
        .map(|c| c.trim_end().to_string())
        .filter(|c| c.starts_with("script:"))
        .collect()
}

/// One experiment's state in the test.
struct Exp {
    folder: String,
    db: PathBuf,
    members: Vec<DeviceId>,
    /// The user's last value of `writer.x` per member (durable: seen in the
    /// live view), and every value set.
    x: BTreeMap<DeviceId, i64>,
    x_set: BTreeSet<i64>,
    next_x: i64,
    probe2: BTreeSet<DeviceId>,
}

struct Stress {
    st: Stack,
    rng: Rng,
    log: Log,
    devices: Vec<DeviceId>,
}

impl Stress {
    fn rx(&self, d: &DeviceId) -> Rx {
        self.st.reactor(d)
    }

    fn sample_rss(&mut self) {
        let mut procs: Vec<(String, Option<u32>)> =
            vec![("datalogger".into(), self.st.datalogger_pid()), ("manager".into(), self.st.manager_pid()), ("hal".into(), self.st.hal_pid())];
        for d in &self.devices {
            procs.push((format!("reactor {d}"), reactor_pid(&self.st, d)));
        }
        for (n, p) in procs {
            if let Some(kb) = p.and_then(rss_kb) {
                let e = self.log.rss_max.entry(n).or_default();
                *e = (*e).max(kb);
            }
        }
    }

    /// Sets `writer.x` of `d` to a new value and waits until the live view
    /// shows it (the datalogger read it: it is durable within a commit).
    fn set_x(&mut self, e: &mut Exp, d: &DeviceId) {
        e.next_x += 1;
        let v = e.next_x;
        e.x_set.insert(v);
        let r = self.rx(d);
        wait_for("writer.x set", Duration::from_secs(60), || r.set_value("var/writer.x", PlainValue::Int(v)).ok());
        wait_for("writer.x in the live view", Duration::from_secs(60), || (var(&r, "writer.x") == Some(PlainValue::Int(v))).then_some(()));
        // Committed (the datalogger commits every second).
        std::thread::sleep(Duration::from_millis(1500));
        e.x.insert(d.clone(), v);
    }

    /// Waits until every member runs the experiment with its join
    /// confirmed, its probe advancing and the user's value restored; the
    /// open fault windows end here. Then the views are compared.
    fn converge(&mut self, e: &mut Exp, what: &str) {
        let t0 = Instant::now();
        for d in e.members.clone() {
            let r = self.rx(&d);
            wait_for(&format!("{what}: {d} running and confirmed"), Duration::from_secs(240), || {
                let l = r.lifecycle_state().ok()?;
                (l.phase == LifecyclePhase::Running && l.experiment.as_deref() == Some(e.folder.as_str())).then_some(())?;
                (joined_to(&self.st, &d).as_deref() == Some(e.folder.as_str())).then_some(())
            });
            // The scripts the test switched on, on again (a resume after a
            // kill restores the active set as last committed).
            for n in ["thermostat", "probe", "noisy"] {
                if script_status(&r, n).is_some_and(|s| matches!(s.state, ScriptState::Inactive)) {
                    let _ = r.activate_script(n);
                }
            }
            if e.probe2.contains(&d) && script_status(&r, "probe2").is_some_and(|s| matches!(s.state, ScriptState::Inactive)) {
                let _ = r.activate_script("probe2");
            }
            probe_advances(&r, 2, &format!("{what}: {d}'s probe"));
            let want = e.x.get(&d).copied().unwrap_or(0);
            let got = wait_for(&format!("{what}: {d}'s writer.x"), Duration::from_secs(30), || {
                let v = int_of(var(&r, "writer.x").as_ref())?;
                (v == want).then_some(v)
            });
            assert_eq!(got, want);
        }
        // The supervisor's own sink: its system keys show every reactor's
        // current process (after a datalogger restart too).
        wait_for(&format!("{what}: the supervisor's system keys"), Duration::from_secs(60), || {
            let v = manager_view(&self.st)?;
            self.devices.iter().all(|d| reactor_pid(&self.st, d).is_some_and(|p| v.get(d) == Some(&p))).then_some(())
        });
        self.log.healed();
        eprintln!("[stress] {what}: converged in {:.1} s", t0.elapsed().as_secs_f64());
        self.check_views(e, what);
        self.sample_rss();
    }

    /// The manager's live view agrees with the datalogger's (keys that did
    /// not change between two snapshots of the datalogger); the stored
    /// state holds the user's value and every live variable.
    fn check_views(&mut self, e: &Exp, what: &str) {
        for d in &e.members {
            let mut last = String::new();
            let ok = (0..8).any(|_| {
                let (Some(a), Some(m), Some(b)) = (dl_view(&self.st), manager_view_of(&self.st, d), dl_view(&self.st)) else {
                    last = "a view unavailable".into();
                    return false;
                };
                let (a, b) = (a.get(&Some(d.clone())).cloned().unwrap_or_default(), b.get(&Some(d.clone())).cloned().unwrap_or_default());
                let mut bad = Vec::new();
                for k in a.keys().chain(b.keys()).chain(m.keys()).collect::<BTreeSet<_>>() {
                    if a.get(k) == b.get(k) && !same(m.get(k), a.get(k)) {
                        bad.push(format!("{k}: datalogger {:?}, manager {:?}", a.get(k), m.get(k)));
                    }
                }
                last = bad.join("\n");
                bad.is_empty()
            });
            assert!(ok, "{what}: the manager's live view of {d} differs from the datalogger's:\n{last}");
        }
        dl::DataloggerClient::new(dl::ext_socket_path(self.st.sock.path()), "stress").flush(true).unwrap();
        let reader = chibio_store_read::DbReader::open(&e.db).unwrap();
        let view = dl_view(&self.st).unwrap();
        for d in &e.members {
            let stored: BTreeMap<String, Option<PlainValue>> =
                reader.state(d).unwrap().into_iter().map(|s| (s.key, s.value)).collect();
            let want = e.x.get(d).copied().unwrap_or(0);
            assert_eq!(int_of(stored.get("var/writer.x").and_then(|v| v.as_ref())), Some(want), "{what}: {d}'s stored writer.x");
            let live = view.get(&Some(d.clone())).cloned().unwrap_or_default();
            let missing: Vec<&String> = live.keys().filter(|k| k.starts_with("var/") && !stored.contains_key(*k)).collect();
            assert!(missing.is_empty(), "{what}: {d}: live variables not stored: {missing:?}");
        }
    }

    /// Runs `f` while the datalogger is stopped for `d`: probes the reactors'
    /// RPCs and HAL leases meanwhile; the probe's advance over the stall.
    fn stall(&mut self, e: &Exp, d: Duration, mut during: impl FnMut(&mut Stress, Duration)) {
        let Some(pid) = self.st.datalogger_pid() else { return };
        let before = dropped_updates(&self.st).unwrap_or(0);
        let n0: BTreeMap<DeviceId, i64> = e.members.iter().map(|m| (m.clone(), probe_n(&self.rx(m)))).collect();
        let from = wall_ms();
        sigstop(pid);
        let t0 = Instant::now();
        let hal = self.st.hal();
        while t0.elapsed() < d {
            during(self, t0.elapsed());
            for m in &e.members {
                let r = self.rx(m);
                let t = Instant::now();
                let ok = r.set_value("var/writer.y", PlainValue::Int(t0.elapsed().as_millis() as i64)).is_ok();
                let ok = ok && r.lifecycle_state().is_ok();
                if ok {
                    self.log.rpc_ms.push(t.elapsed().as_millis() as u64);
                }
                if let Ok(i) = hal.device(m).info() {
                    for l in i.leases.iter().filter(|l| l.holder.starts_with(&m.to_string())) {
                        let ms = l.expires_in.as_millis() as u64;
                        self.log.lease_min_ms = Some(self.log.lease_min_ms.map_or(ms, |x| x.min(ms)));
                        self.log.lease_max_ms = self.log.lease_max_ms.max(ms);
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let stalled = t0.elapsed();
        sigcont(pid);
        self.log.window(&format!("datalogger stop {:.1}s", stalled.as_secs_f64()), None, from, 0, true);
        // The probes went on meanwhile (unless their process was killed):
        // how long until the live view shows it (the senders' back-off
        // after a long stall, docs/datasink.md 4).
        let t1 = Instant::now();
        let until = t1 + Duration::from_secs(30);
        let want = (stalled.as_secs_f64() - 2.0) as i64;
        for m in &e.members {
            let r = self.rx(m);
            while Instant::now() < until && n0[m] >= 0 {
                let n = probe_n(&r);
                if n >= n0[m] + want {
                    self.log.stall_advance.push((stalled.as_secs_f64(), n - n0[m], t1.elapsed().as_secs_f64()));
                    break;
                }
            }
        }
        // The senders' counts come with their next checkpoints, after their
        // back-off (at most 4 s).
        std::thread::sleep(Duration::from_secs(6));
        if let Some(after) = dropped_updates(&self.st) {
            self.log.dropped_in_stalls += after.saturating_sub(before);
        }
    }

    fn kill_reactor(&mut self, d: &DeviceId, what: &str) {
        if let Some(p) = reactor_pid(&self.st, d) {
            sigkill(p);
            let now = wall_ms();
            self.log.window(&format!("reactor kill {what}"), Some(d), now - 2000, 0, true);
        }
    }

    fn kill_datalogger(&mut self) {
        if let Some(p) = self.st.datalogger_pid() {
            sigkill(p);
            self.log.window("datalogger kill", None, wall_ms() - 2000, 0, true);
            wait_for("a new datalogger", Duration::from_secs(60), || self.st.datalogger_pid().filter(|&q| q != p));
        }
    }

    fn lock_db(&mut self, db: &Path, d: Duration) {
        let c = rusqlite::Connection::open(db).unwrap();
        c.busy_timeout(Duration::from_secs(10)).unwrap();
        let from = wall_ms();
        c.execute_batch("BEGIN IMMEDIATE").unwrap();
        std::thread::sleep(d);
        c.execute_batch("ROLLBACK").unwrap();
        self.log.window(&format!("db lock {:.1}s", d.as_secs_f64()), None, from - 1000, wall_ms() + 2000, true);
    }

    /// A fault on a helper thread at `at` from now, while the caller makes
    /// a call (create, add, end). Returns the thread; its window is logged
    /// by the caller.
    fn fault_soon(&mut self, at: Duration, kind: u64, target: Option<&DeviceId>, db: Option<&Path>) -> (String, std::thread::JoinHandle<(i64, i64)>) {
        let dlp = self.st.datalogger_pid();
        let mp = self.st.manager_pid();
        let rp = target.and_then(|d| reactor_pid(&self.st, d));
        let len = self.rng.secs(1.0, 12.0);
        let db = db.map(Path::to_path_buf);
        let what = match kind {
            0 => format!("datalogger stop {:.1}s", len.as_secs_f64()),
            1 => "datalogger kill".into(),
            2 => "reactor kill".into(),
            3 => "manager kill".into(),
            _ => format!("db lock {:.1}s", len.as_secs_f64()),
        };
        let h = std::thread::spawn(move || {
            std::thread::sleep(at);
            let from = wall_ms();
            match kind {
                0 => {
                    if let Some(p) = dlp {
                        sigstop(p);
                        std::thread::sleep(len);
                        sigcont(p);
                    }
                }
                1 => dlp.into_iter().for_each(sigkill),
                2 => rp.into_iter().for_each(sigkill),
                3 => mp.into_iter().for_each(sigkill),
                _ => {
                    if let Some(db) = db {
                        let c = rusqlite::Connection::open(db).unwrap();
                        c.busy_timeout(Duration::from_secs(10)).unwrap();
                        c.execute_batch("BEGIN IMMEDIATE").unwrap();
                        std::thread::sleep(len);
                        c.execute_batch("ROLLBACK").unwrap();
                    }
                }
            }
            (from, wall_ms())
        });
        (what, h)
    }

    fn note_fault(&mut self, what: &str, device: Option<&DeviceId>, from: i64, to: i64) {
        if what.starts_with("manager kill") {
            self.log.count("manager kill");
            return;
        }
        // A datalogger's fault hits every device.
        let device = if what.starts_with("reactor") { device } else { None };
        let to = if what.contains("kill") { 0 } else { to + 2000 };
        self.log.window(what, device, from - 2000, to, true);
    }

    /// Creates the experiment, a fault on the way; the half-created ones a
    /// killed manager leaves are deleted and the create repeated.
    fn create(&mut self, i: u32) -> Exp {
        let m0 = self.devices[0].clone();
        let kind = self.rng.below(6);
        let fault = (kind < 4).then(|| {
            let at = self.rng.secs(0.0, 3.0);
            self.fault_soon(at, kind, Some(&m0), None)
        });
        let name = format!("stress {i}");
        let created = self.st.control_long().create_experiment(CreateExperiment {
            name: name.clone(),
            confirm_time: None,
            default_config: None,
            members: vec![MemberSpec { device: m0.clone(), scripts: scripts() }],
        });
        if let Some((what, h)) = fault {
            let (from, to) = h.join().unwrap();
            eprintln!("[stress] create with {what}: {:?}", created.as_ref().map(|_| ()));
            self.note_fault(&format!("{what} at create"), Some(&m0), from, to);
            if what.contains("datalogger kill") {
                wait_for("a new datalogger", Duration::from_secs(60), || self.st.datalogger_pid());
            }
        }
        let info = match created {
            Ok(info) => info,
            Err(err) => {
                let ctl = wait_for("the manager", Duration::from_secs(60), || {
                    let c = self.st.control_long();
                    c.current_experiment().ok().map(|_| c)
                });
                match ctl.current_experiment().unwrap() {
                    Some(info) => info,
                    None => {
                        eprintln!("[stress] create failed ({err:?}); cleaning up and again");
                        // (Until the datalogger serves again.)
                        wait_for("the create", Duration::from_secs(120), || {
                            for x in ctl.experiments().ok()? {
                                if x.condition == ExperimentCondition::HalfCreated {
                                    ctl.delete_experiment(x.info.file.folder).ok()?;
                                }
                            }
                            let r = ctl.create_experiment(CreateExperiment {
                                name: name.clone(),
                                confirm_time: None,
                                default_config: None,
                                members: vec![MemberSpec { device: m0.clone(), scripts: scripts() }],
                            });
                            if r.is_err() {
                                std::thread::sleep(Duration::from_secs(1));
                            }
                            r.ok()
                        })
                    }
                }
            }
        };
        let mut e = Exp {
            folder: info.file.folder.clone(),
            db: PathBuf::from(&info.db_path),
            members: vec![m0.clone()],
            x: BTreeMap::new(),
            x_set: [0].into(),
            next_x: 1000 * i as i64,
            probe2: BTreeSet::new(),
        };
        // The join switches nothing on: the test does.
        let r = self.rx(&m0);
        wait_for("M0 runs", Duration::from_secs(240), || {
            let l = r.lifecycle_state().ok()?;
            (l.phase == LifecyclePhase::Running && l.experiment.as_deref() == Some(e.folder.as_str())).then_some(())
        });
        self.converge_first(&mut e, &m0);
        e
    }

    /// A member's first activation and value.
    fn converge_first(&mut self, e: &mut Exp, d: &DeviceId) {
        let r = self.rx(d);
        for n in ["thermostat", "probe", "noisy"] {
            wait_for("activated", Duration::from_secs(60), || r.activate_script(n).ok().or_else(|| {
                // Already on (a resume after a fault).
                script_status(&r, n).filter(|s| !matches!(s.state, ScriptState::Inactive)).map(|_| ())
            }));
        }
        self.set_x(e, d);
        self.converge(e, "the join");
    }

    /// M2 joins, a fault on the way.
    fn add_member(&mut self, e: &mut Exp) {
        let m2 = self.devices[1].clone();
        let kind = self.rng.below(7);
        let fault = (kind < 5).then(|| {
            let at = self.rng.secs(0.0, 4.0);
            self.fault_soon(at, kind, Some(&m2), Some(&e.db.clone()))
        });
        let r = wait_for("add_device", Duration::from_secs(120), || {
            match self.st.control().add_device(MemberSpec { device: m2.clone(), scripts: scripts() }) {
                Ok(()) => Some(Ok(())),
                Err(ControlError::InvalidState { message }) => Some(Err(message)),
                Err(_) => None,
            }
        });
        if let Some((what, h)) = fault {
            let (from, to) = h.join().unwrap();
            eprintln!("[stress] add M2 with {what}: {r:?}");
            self.note_fault(&format!("{what} at add"), Some(&m2), from, to);
        }
        e.members.push(m2.clone());
        let rx = self.rx(&m2);
        wait_for("M2 runs", Duration::from_secs(240), || {
            let l = rx.lifecycle_state().ok()?;
            (l.phase == LifecyclePhase::Running && l.experiment.as_deref() == Some(e.folder.as_str())).then_some(())
        });
        self.converge_first(e, &m2);
    }

    /// One fault mid-run, then healed and checked.
    fn step(&mut self, e: &mut Exp, k: u32) {
        let d = self.rng.pick(&e.members).clone();
        for m in e.members.clone() {
            self.set_x(e, &m);
        }
        let action = self.rng.below(10);
        let what = match action {
            0 | 1 => {
                let len = self.rng.secs(3.0, 25.0);
                // Now and then a reactor or the HAL dies during the stall.
                let extra = self.rng.below(5);
                let at = self.rng.secs(0.5, len.as_secs_f64() - 0.5);
                let mut done = false;
                let dd = d.clone();
                self.stall(e, len, |s, t| {
                    if !done && t >= at {
                        done = true;
                        match extra {
                            0 => s.kill_reactor(&dd, "in a datalogger stop"),
                            1 => {
                                if let Some(p) = s.st.hal_pid() {
                                    sigkill(p);
                                    s.log.count("hal kill in a datalogger stop");
                                }
                            }
                            _ => {}
                        }
                    }
                });
                format!("datalogger stop {len:?} (+{extra})")
            }
            2 => {
                self.kill_datalogger();
                "datalogger kill".into()
            }
            3 => {
                let len = self.rng.secs(2.0, 9.0);
                let db = e.db.clone();
                self.lock_db(&db, len);
                format!("db lock {len:?}")
            }
            4 => {
                self.kill_reactor(&d, "mid-run");
                // Again during its resume, now and then.
                if self.rng.below(2) == 0 {
                    let old = reactor_pid(&self.st, &d);
                    let new = wait_for("the reactor respawned", Duration::from_secs(60), || reactor_pid(&self.st, &d).filter(|p| Some(*p) != old));
                    std::thread::sleep(self.rng.secs(0.0, 2.5));
                    if reactor_pid(&self.st, &d) == Some(new) {
                        self.kill_reactor(&d, "during its resume");
                    }
                }
                format!("reactor kill {d}")
            }
            5 => {
                // The manager dies; a reactor dies while it is down, now
                // and then.
                let mp = self.st.manager_pid();
                if let Some(p) = mp {
                    sigkill(p);
                    self.log.count("manager kill");
                }
                if self.rng.below(2) == 0 {
                    self.kill_reactor(&d, "while the manager is down");
                }
                wait_for("a new manager", Duration::from_secs(60), || {
                    self.st.manager_pid().filter(|q| Some(*q) != mp)?;
                    self.st.control().current_experiment().ok()
                });
                "manager kill".into()
            }
            6 if !e.probe2.contains(&d) => {
                wait_for("add_script", Duration::from_secs(60), || {
                    self.st.control().add_script(d.clone(), ScriptSpec { name: "probe2".into(), path: "test/probe2.rhai".into() }).ok()
                });
                let r = self.rx(&d);
                wait_for("probe2 on", Duration::from_secs(60), || r.activate_script("probe2").ok());
                e.probe2.insert(d.clone());
                self.log.count("add_script");
                "add_script probe2".into()
            }
            7 => {
                // A manual override, left to expire.
                let r = self.rx(&d);
                let s = ManualSession::new(format!("stress-{k}")).unwrap();
                let name = VarName::new("hw.led_a.level").unwrap();
                r.manual_set(&s, &name, chibio_api::vars::Value::Float(0.2)).unwrap();
                wait_for("the manual value in the live view", Duration::from_secs(10), || {
                    (var(&r, "hw.led_a.level") == Some(PlainValue::Float(0.2))).then_some(())
                });
                let t0 = Instant::now();
                wait_for("the manual session expired", Duration::from_secs(40), || {
                    (var(&r, "hw.led_a.level") != Some(PlainValue::Float(0.2))).then_some(())
                });
                let took = t0.elapsed();
                assert!(took >= Duration::from_secs(5), "expired after {took:?}");
                self.log.count("manual expiry");
                "manual expiry".into()
            }
            8 => {
                if let Some(p) = self.st.hal_pid() {
                    sigkill(p);
                    self.log.window("hal kill", None, wall_ms() - 1000, 0, false);
                }
                "hal kill".into()
            }
            _ => {
                let r = self.rx(&d);
                let _ = r.deactivate_script("noisy");
                std::thread::sleep(self.rng.secs(0.5, 3.0));
                let _ = r.activate_script("noisy");
                self.log.count("noisy off/on");
                "noisy off/on".into()
            }
        };
        self.converge(e, &format!("step {k}: {what}"));
    }

    /// The end, a fault on the way, repeated until done; then the checks.
    fn end(&mut self, e: &Exp) {
        let d = self.rng.pick(&e.members).clone();
        let kind = self.rng.below(7);
        let fault = (kind < 5).then(|| {
            let at = self.rng.secs(0.0, 3.0);
            self.fault_soon(at, kind, Some(&d), Some(&e.db.clone()))
        });
        let mut r = self.st.control_long().end_experiment();
        if let Some((what, h)) = fault {
            let (from, to) = h.join().unwrap();
            eprintln!("[stress] end with {what}: {:?}", r.as_ref().map(|_| ()));
            self.note_fault(&format!("{what} at the end"), Some(&d), from, to);
        }
        let mut tries = 0;
        while let Err(err) = &r {
            tries += 1;
            assert!(tries < 10, "the end failed: {err:?}");
            eprintln!("[stress] end: {err:?}; again");
            std::thread::sleep(Duration::from_secs(2));
            let ctl = wait_for("the manager", Duration::from_secs(60), || {
                let c = self.st.control_long();
                c.current_experiment().ok().map(|_| c)
            });
            r = match ctl.current_experiment().unwrap() {
                None => Ok(ctl.experiments().unwrap().into_iter().find(|x| x.info.file.folder == e.folder).unwrap().info),
                Some(_) => ctl.end_experiment(),
            };
        }
        self.log.healed();
        let ended = r.unwrap();
        assert!(ended.file.ended.is_some(), "ended: {ended:?}");
        self.check_end(e);
    }

    fn check_end(&mut self, e: &Exp) {
        let ctl = self.st.control();
        let cur = wait_for("the manager", Duration::from_secs(60), || ctl.current_experiment().ok());
        assert!(cur.is_none(), "{cur:?}");
        // Every reactor idle (one killed during the end comes back idle,
        // or is stopped by the manager), without script threads.
        for d in &self.devices {
            let r = self.rx(d);
            wait_for(&format!("{d} idle after the end"), Duration::from_secs(120), || {
                (r.lifecycle_state().ok()?.phase == LifecyclePhase::Idle).then_some(())
            });
            let pid = reactor_pid(&self.st, d).unwrap();
            wait_for("no script threads", Duration::from_secs(10), || script_threads(pid).is_empty().then_some(()));
        }
        // No script key in either live view.
        let script_key = |k: &str| ClearPattern::script_keys().matches(k);
        for d in &self.devices {
            let mut last = Vec::new();
            let ok = (0..30).any(|_| {
                let v = dl_view(&self.st).and_then(|v| v.get(&Some(d.clone())).cloned()).unwrap_or_default();
                let m = manager_view_of(&self.st, d).unwrap_or_default();
                last = v.keys().chain(m.keys()).filter(|k| script_key(k)).cloned().collect();
                last.is_empty() || {
                    std::thread::sleep(Duration::from_millis(500));
                    false
                }
            });
            assert!(ok, "{d}: script keys left in a live view after the end: {last:?}");
        }
        // Nothing recorded.
        let c = rusqlite::Connection::open(&e.db).unwrap();
        let n: i64 = c.query_row("SELECT count(*) FROM recorded", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "devices still recorded after the end");
        drop(c);
        self.check_history(e);
    }

    /// The ended experiment's records.
    fn check_history(&mut self, e: &Exp) {
        let reader = chibio_store_read::DbReader::open(&e.db).unwrap();
        for d in &e.members {
            let recs = reader.records(d, 0, None).unwrap();
            // V9: no unmarked gap in seq (rows of a failed commit are
            // marked by a `records_lost` with their seqs).
            let lost: Vec<(u64, u64)> = recs
                .iter()
                .filter_map(|r| match &r.body {
                    RecordBody::Event { event, data } if event == "records_lost" => {
                        let l: chibio_api::stream::RecordsLostData = serde_json::from_value(data.clone()).ok()?;
                        Some((l.first_seq?, l.last_seq?))
                    }
                    _ => None,
                })
                .collect();
            for w in recs.windows(2) {
                let explained = (w[0].seq + 1..w[1].seq).all(|s| lost.iter().any(|(a, b)| (*a..=*b).contains(&s)));
                assert!(explained, "{d}: seq gap {} -> {} not marked (lost ranges {lost:?})", w[0].seq, w[1].seq);
                if w[1].seq != w[0].seq + 1 {
                    *self.log.gaps.entry("seq marked".into()).or_default() += (w[1].seq - w[0].seq - 1) as i64;
                }
            }
            // The user's value: only values set. The thermometers, never
            // measured here, are gaps, never their declared default (review
            // G10, nulls).
            for r in &recs {
                if let RecordBody::Sample { values } = &r.body {
                    if let Some(Value::Int(x)) = values.get("writer.x") {
                        assert!(e.x_set.contains(x), "{d}: writer.x {x} was never set");
                    }
                    let temps: Vec<_> = values.iter().filter(|(k, _)| k.starts_with("hw.temp.")).collect();
                    assert!(temps.is_empty(), "{d}: a temperature recorded that was never measured: {temps:?} (seq {})", r.seq);
                }
            }
            // The clears were the live view's only: the stored state keeps
            // the scripts' keys.
            let stored: BTreeSet<String> = reader.state(d).unwrap().into_iter().map(|s| s.key).collect();
            for k in ["var/probe.n", "script/probe/n", "run/active/probe", "var/writer.x"] {
                assert!(stored.contains(k), "{d}: {k} not in the stored state after the end");
            }
            // The probe: steps of one, but in a fault that may lose data.
            for name in ["probe.n", "probe2.n"] {
                let pts: Vec<(i64, i64)> = recs
                    .iter()
                    .filter_map(|r| match &r.body {
                        RecordBody::Sample { values } => match values.get(name) {
                            Some(Value::Int(n)) => Some((*n, r.t_real.map_or(0, |t| t.0))),
                            _ => None,
                        },
                        _ => None,
                    })
                    .collect();
                for w in pts.windows(2) {
                    let ((n1, t1), (n2, t2)) = (w[0], w[1]);
                    if n2 == n1 + 1 || n2 == n1 {
                        continue;
                    }
                    let hit: Vec<&Window> = self
                        .log
                        .windows
                        .iter()
                        .filter(|x| x.device.as_ref().is_none_or(|x| x == d) && x.from <= t2 && t1 <= x.to.max(x.from) + 15_000)
                        .collect();
                    if n2 < n1 {
                        assert!(hit.iter().any(|x| x.restart), "{d}: {name} went back {n1} -> {n2} at {t1}..{t2} outside a reactor restart: {}", self.log.list());
                        continue;
                    }
                    assert!(
                        hit.iter().any(|x| x.loses),
                        "{d}: {name} skipped {} steps ({n1} -> {n2}, {t1}..{t2}) outside every fault: {}",
                        n2 - n1 - 1,
                        self.log.list()
                    );
                    let kind = if hit.iter().all(|x| x.stall) { "stall".to_string() } else {
                        let kinds: BTreeSet<String> = hit.iter().filter(|x| x.loses).map(|x| x.what.split(' ').take(2).collect::<Vec<_>>().join(" ")).collect();
                        kinds.into_iter().collect::<Vec<_>>().join("+")
                    };
                    eprintln!("[stress] {d}: {name} {n1} -> {n2} ({t1}..{t2}) in {kind}");
                    // Lost by the datalogger (a kill, a failed commit) and
                    // not by a sender: marked by a `records_lost` event.
                    if !hit.iter().any(|x| x.restart || x.stall) {
                        let marked = recs.iter().any(|r| {
                            matches!(&r.body, RecordBody::Event { event, .. } if event == "records_lost")
                                && r.t_real.is_some_and(|t| t.0 >= t1 - 15_000 && t.0 <= t2 + 15_000)
                        });
                        assert!(marked, "{d}: {name} lost {} steps ({t1}..{t2}) in {kind} without a records_lost mark", n2 - n1 - 1);
                    }
                    *self.log.gaps.entry(format!("{name} {kind}")).or_default() += n2 - n1 - 1;
                }
            }
        }
        drop(reader);
        // The CSV export in t_exp order (G7), as a download streams it
        // (pages of 2000 rows: the cursor follows the time order).
        let mut ctl = self.st.control_long();
        for d in &e.members {
            let mut out = Vec::new();
            let w = chibio_manager::download::csv(&mut ctl, &e.folder, d, &mut out).unwrap();
            let (f, text) = (w.file, String::from_utf8(out).unwrap());
            let mut lines = text.lines();
            let header: Vec<&str> = lines.next().unwrap().split(',').collect();
            let col = header.iter().position(|h| *h == "t_exp_s").expect("a t_exp_s column");
            let mut prev = f64::MIN;
            for l in lines {
                let t: f64 = l.split(',').nth(col).unwrap().parse().unwrap();
                assert!(t >= prev, "{f}: t_exp {t} after {prev}");
                prev = t;
            }
        }
    }
}

#[test]
#[ignore = "stress on the full stack, by hand (minutes)"]
fn stress_whole_experiments_with_faults_in_every_phase() {
    let secs = env_u64("STRESS_SECS", 600);
    let steps = env_u64("STRESS_STEPS", 6) as u32;
    let seed = env_u64("STRESS_SEED", SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_micros() as u64 | 1);
    eprintln!("[stress] seed {seed}, {secs} s, {steps} steps per experiment");
    let mut st = Stack::new();
    std::fs::write(st.library.join("test/noisy.rhai"), NOISY).unwrap();
    std::fs::write(st.library.join("test/writer.rhai"), WRITER).unwrap();
    std::fs::write(st.library.join("test/probe2.rhai"), PROBE2).unwrap();
    st.set_ntp(true);
    st.start();
    let l = st.reactors_up();
    let devices = vec![l[0].device_id.clone(), l[1].device_id.clone()];
    let mut s = Stress { st, rng: Rng(seed), log: Log::default(), devices };
    let t0 = Instant::now();
    let mut i = 0;
    while t0.elapsed() < Duration::from_secs(secs) {
        i += 1;
        let tx = Instant::now();
        let mut e = s.create(i);
        s.add_member(&mut e);
        for k in 0..steps {
            s.step(&mut e, k);
        }
        s.end(&e);
        s.log.experiments += 1;
        s.st.control().delete_experiment(e.folder.clone()).unwrap();
        s.log.windows.clear();
        eprintln!(
            "[stress] experiment {i} ok in {:.0} s; counts {:?}; gaps {:?}; dropped in stalls {}",
            tx.elapsed().as_secs_f64(),
            s.log.counts,
            s.log.gaps,
            s.log.dropped_in_stalls
        );
    }
    let log = &s.log;
    let mut rpc = log.rpc_ms.clone();
    rpc.sort();
    let pct = |p: f64| rpc.get(((rpc.len() as f64 - 1.0) * p) as usize).copied().unwrap_or(0);
    eprintln!(
        "[stress] done: {} experiments in {:.0} s (seed {seed}); faults {:?}; probe steps missing {:?}; \
         dropped_updates in stalls {}; reactor RPCs in stalls: {} calls, median {} ms, p99 {} ms, max {} ms; \
         HAL lease time left in stalls: min {:?} ms of max {} ms; stalls (s, probe steps, s until live): {:?}; RSS max kB {:?}",
        log.experiments,
        t0.elapsed().as_secs_f64(),
        log.counts,
        log.gaps,
        log.dropped_in_stalls,
        rpc.len(),
        pct(0.5),
        pct(0.99),
        rpc.last().copied().unwrap_or(0),
        log.lease_min_ms,
        log.lease_max_ms,
        log.stall_advance,
        log.rss_max
    );
    let stall_gaps: i64 = log.gaps.iter().filter(|(k, _)| k.ends_with("stall")).map(|(_, v)| v).sum();
    assert!(stall_gaps as u64 <= log.dropped_in_stalls, "{stall_gaps} probe steps lost in stalls, {} counted", log.dropped_in_stalls);
    assert!(pct(0.99) < 1000, "reactor RPCs blocked in a datalogger stall");
    for (n, kb) in &log.rss_max {
        assert!(*kb < 150_000, "{n}: {kb} kB");
    }
    s.st.stop();
}
