//! The owner threads (docs/datasink.md 2, 3): who sends which key, wakes
//! by writes of other threads, inactive scripts' keys, the monitor's stall
//! key, `in_handler` of long runs, the adapters thread's HAL poll that
//! never blocks it.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chibio_api::hal::{Controller, Reactor as HalReactor};
use chibio_api::ids::{ManualSession, Output};
use chibio_api::stream::{ListenRequest, PlainValue, StreamItem};
use chibio_api::vars::VarName;
use chibio_clock::MonoTime;
use chibio_cq::services::datalogger::{DataloggerListen, ext_socket_path};

use super::*;
use crate::reactor::{HalPoll, PollResult};

/// An inactive script with an input, and one that writes another's.
const QUIET: &str = r#"declare_variable("x", #{ direction: "input", defaultvalue: 4 });"#;

/// Every value the datalogger relays for `key` (also null as `None`)
/// while `f` runs, then for `tail` more.
fn values_while(rig: &Rig, key: &str, tail: Duration, f: impl FnOnce()) -> Vec<Option<PlainValue>> {
    let stop = std::sync::atomic::AtomicBool::new(false);
    let seen: Mutex<Vec<Option<PlainValue>>> = Mutex::default();
    std::thread::scope(|s| {
        let mut l = DataloggerListen::connect(ext_socket_path(&rig.sock_dir), "test", ListenRequest::default()).unwrap();
        let (stop, seen) = (&stop, &seen);
        s.spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                if let Some(StreamItem::Values { entries, .. }) = l.next(Duration::from_millis(20)).unwrap() {
                    for e in entries.into_iter().filter(|e| e.key == key) {
                        seen.lock().unwrap().push(e.value);
                    }
                }
            }
        });
        f();
        std::thread::sleep(tail);
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    seen.into_inner().unwrap()
}

/// A write by a thread that does not own the key (the API lane) only
/// writes the store; the owner, woken by the store hook, sends it: a
/// script's variable (active or not) by the script's thread.
#[test]
fn non_owner_writes_reach_the_datalogger_through_the_owner() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.join_and_run(&c, rig.scripts(&[("probe", PROBE), ("quiet", QUIET)]), &["probe"]);
    rig.run_for(5.0);
    // An inactive script's input.
    assert_eq!(live_state(&rig).get("var/quiet.x"), Some(&PlainValue::Int(4)));
    c.set_value("var/quiet.x", PlainValue::Int(7)).unwrap();
    rig.settle();
    assert_eq!(live_state(&rig).get("var/quiet.x"), Some(&PlainValue::Int(7)));
    // An active script's variable, between two of its runs.
    c.set_value("var/probe.n", PlainValue::Int(40)).unwrap();
    rig.settle();
    assert_eq!(live_state(&rig).get("var/probe.n"), Some(&PlainValue::Int(40)));
    // A committed field.
    c.set_value("script/probe/n", PlainValue::Int(41)).unwrap();
    rig.settle();
    assert_eq!(live_state(&rig).get("script/probe/n"), Some(&PlainValue::Int(41)));
    let st = db_state(&rig);
    assert_eq!(st.get("var/quiet.x"), Some(&PlainValue::Int(7)), "stored too");
    rig.crash(c);
}

/// An inactive script's thread sends its keys at `run` (`run/active =
/// false`, its inputs); a deactivation makes its thread send `run/active
/// = false` and the values its outputs go back to.
#[test]
fn inactive_scripts_send_their_keys_and_deactivation_sends_run_active_false() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.join_and_run(&c, rig.scripts(&[("probe", PROBE), ("quiet", QUIET)]), &[]);
    let live = live_state(&rig);
    assert_eq!(live.get("run/active/quiet"), Some(&PlainValue::Bool(false)), "{live:?}");
    assert_eq!(live.get("run/active/probe"), Some(&PlainValue::Bool(false)));
    assert!(live.contains_key("status/script/quiet"));
    c.activate_script("probe").unwrap();
    rig.run_for(65.0);
    assert_eq!(live_state(&rig).get("run/active/probe"), Some(&PlainValue::Bool(true)));
    assert!(live_state(&rig).contains_key("run/timer/probe/tick"));
    rig.drive(|| c.deactivate_script("probe").unwrap());
    rig.settle();
    let live = live_state(&rig);
    assert_eq!(live.get("run/active/probe"), Some(&PlainValue::Bool(false)), "{live:?}");
    assert!(!live.contains_key("run/timer/probe/tick"));
    assert_eq!(db_state(&rig).get("run/active/probe"), Some(&PlainValue::Int(0)));
    rig.crash(c);
}

/// A resume uses `run/timer/…` only of the scripts whose `run/active` is
/// true (docs/datasink.md 6): a stale timer of an inactive script is
/// ignored; switched on, it runs on the activation's schedule.
#[test]
fn a_resume_ignores_the_timers_of_inactive_scripts() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.start(&c, &[("probe", PROBE)]);
    rig.run_for(65.0);
    rig.crash(c);
    let c = rig.coordinator();
    rig.resume_with(&c, usize::MAX, |st| {
        st.insert("run/active/probe".into(), PlainValue::Bool(false));
        let mut m = BTreeMap::new();
        m.insert("next_due_exp_s".to_string(), PlainValue::Float(1e9));
        m.insert("period_s".to_string(), PlainValue::Float(60.0));
        st.insert("run/timer/probe/tick".into(), PlainValue::Map(m));
    });
    assert!(c.host().active_scripts().is_empty());
    rig.run_for(120.0);
    assert_eq!(c.store().get("probe.n").unwrap(), Value::Int(2), "nothing ran");
    c.activate_script("probe").unwrap();
    rig.settle();
    assert_eq!(c.store().get("probe.n").unwrap(), Value::Int(3), "it runs at its activation");
    rig.run_for(61.0);
    assert_eq!(c.store().get("probe.n").unwrap(), Value::Int(4));
    rig.crash(c);
}

/// The script monitor owns `status/stalled/<s>`: null while the script
/// makes progress, why it is wedged when it is (sent before the wedge
/// hook, which restarts the process in production), null again once it
/// recovers.
#[test]
fn the_monitor_sends_the_stall_key() {
    let rig = Rig::new();
    let wedged: Arc<Mutex<Vec<String>>> = Arc::default();
    let mut cfg = rig.config();
    cfg.limits.stall = Duration::from_secs(2);
    let w = wedged.clone();
    cfg.on_wedged = Some(Arc::new(move |what| w.lock().unwrap().push(what.to_string())));
    let c = Reactor::new(cfg, rig.clock.clone(), rig.hal.clone(), rig.link()).unwrap();
    rig.settle();
    rig.join_and_run(&c, rig.scripts(&[("w", r#"on(every(1000.0), "run"); fn run(info) { test_block(3.0); }"#)]), &[]);
    let key = "status/stalled/w";
    rig.run_for(1.0);
    assert!(!live_state(&rig).contains_key(key), "null while it makes progress");
    // The block is real time: the monitor's stall limit runs on the virtual
    // clock, advanced meanwhile.
    let seen = values_while(&rig, key, Duration::from_millis(300), || {
        rig.drive(|| c.activate_script("w").unwrap());
        let t0 = Instant::now();
        while wedged.lock().unwrap().is_empty() && t0.elapsed() < Duration::from_secs(20) {
            rig.run_for(0.5);
            std::thread::sleep(Duration::from_millis(20));
        }
        while t0.elapsed() < Duration::from_secs(5) {
            rig.run_for(0.5);
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    let w = wedged.lock().unwrap().clone();
    assert_eq!(w.len(), 1, "{w:?}");
    let stalled: Vec<&PlainValue> = seen.iter().flatten().collect();
    assert!(stalled.iter().any(|v| matches!(v, PlainValue::String(s) if s.contains("no progress"))), "{seen:?}");
    assert_eq!(seen.last(), Some(&None), "null once it recovered: {seen:?}");
    rig.crash(c);
}

/// No temperature sampling (docs/datasink.md 3): an idle reactor reads no
/// temperature; its sensors stay null until measured.
#[test]
fn no_temperature_is_sampled() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.run_for(60.0);
    let live = live_state(&rig);
    assert!(!live.keys().any(|k| k.starts_with("var/hw.temp.")), "{:?}", live.keys().collect::<Vec<_>>());
    // A manual measurement sets them.
    c.measure(chibio_api::control::MeasureRequest::Temperatures).unwrap();
    rig.run_for(1.5);
    assert!(live_state(&rig).keys().any(|k| k.starts_with("var/hw.temp.")));
    drop(c);
}

/// `status/script/<s>` shows `in_handler` only for a run that takes more
/// than 100 ms (review G9), sent while it runs.
#[test]
fn a_long_run_shows_in_handler() {
    const LONG: &str = r#"
declare_variable("s", #{ defaultvalue: 0 });
on(every(1000.0), "run");
fn run(info) { let s = 0; for i in 0..400000 { s += i; } long.s = s; }
"#;
    const SHORT: &str = r#"declare_variable("s", #{ defaultvalue: 0 }); on(every(1000.0), "run"); fn run(info) { short.s = 1; }"#;
    let rig = Rig::new();
    let mut cfg = rig.config();
    cfg.limits.max_operations = 50_000_000;
    let c = Reactor::new(cfg, rig.clock.clone(), rig.hal.clone(), rig.link()).unwrap();
    rig.settle();
    rig.join_and_run(&c, rig.scripts(&[("long", LONG), ("short", SHORT)]), &[]);
    let in_handler = |vs: &[Option<PlainValue>]| vs.iter().flatten().filter(|v| v.to_json().to_string().contains("in_handler")).count();
    let t0 = Instant::now();
    let seen = values_while(&rig, "status/script/long", Duration::from_millis(500), || {
        rig.drive(|| c.activate_script("long").unwrap());
    });
    let took = t0.elapsed();
    assert_eq!(in_handler(&seen), 1, "took {took:?}: {seen:?}");
    let seen = values_while(&rig, "status/script/short", Duration::from_millis(300), || {
        rig.drive(|| c.activate_script("short").unwrap());
    });
    assert_eq!(in_handler(&seen), 0, "{seen:?}");
    assert!(!seen.is_empty());
    rig.crash(c);
}

/// A HAL poll whose replies take `delay` (a slow HAL; forever: a hung one).
struct SlowPoll {
    hal: Arc<dyn Controller>,
    reactor: Arc<dyn HalReactor>,
    clock: Arc<dyn Clock>,
    delay: Option<Duration>,
    started: Option<MonoTime>,
    polls: Arc<Mutex<u32>>,
}

impl HalPoll for SlowPoll {
    fn start(&mut self) {
        self.started = Some(self.clock.now());
        *self.polls.lock().unwrap() += 1;
    }
    fn poll(&mut self) -> Option<PollResult> {
        let d = self.delay?;
        if self.clock.now() < self.started? + d {
            return None;
        }
        self.started = None;
        Some((self.hal.hal_info(), self.reactor.info()))
    }
    fn fd(&self) -> Option<std::os::fd::RawFd> {
        None
    }
}

/// The adapters thread never waits for the HAL poll (docs/datasink.md 3,
/// review M1): with a poll that takes 10 s, or never answers (it is given
/// up after its deadline and the next one starts), a manual
/// output is applied at once and kept on (its lease renewed), and the
/// device's keys still go out.
#[test]
fn the_hal_poll_never_blocks_the_adapters_thread() {
    for delay in [Some(Duration::from_secs(10)), None] {
        let rig = Rig::new();
        let polls: Arc<Mutex<u32>> = Arc::default();
        let mut cfg = rig.config();
        let (hal, clock, p) = (rig.hal.clone() as Arc<dyn Controller>, rig.clock.clone() as Arc<dyn Clock>, polls.clone());
        let id = rig.id.clone();
        cfg.hal_poll = Some(Arc::new(move || {
            Box::new(SlowPoll { reactor: hal.reactor(&id), hal: hal.clone(), clock: clock.clone(), delay, started: None, polls: p.clone() }) as Box<dyn HalPoll>
        }));
        let c = Reactor::new(cfg, rig.clock.clone(), rig.hal.clone(), rig.link()).unwrap();
        rig.settle();
        rig.run_for(1.0);
        assert_eq!(*polls.lock().unwrap(), 1, "one poll out");
        let s = ManualSession::new("m").unwrap();
        c.manual_set(&s, &VarName::new("hw.stir.level").unwrap(), Value::Float(0.5)).unwrap();
        rig.settle();
        assert!(rig.sim.output_level(Slot::M0, Output::Stir).unwrap() > 0.0, "applied at once ({delay:?})");
        for _ in 0..12 {
            rig.run_for(2.5);
            c.manual_keepalive(&s).unwrap();
            assert!(rig.sim.output_level(Slot::M0, Output::Stir).unwrap() > 0.0, "kept on ({delay:?})");
        }
        assert_eq!(live_state(&rig).get("var/hw.stir.level"), Some(&PlainValue::Float(0.5)), "{delay:?}");
        match delay {
            Some(_) => assert!(*polls.lock().unwrap() >= 3, "polls go on: {}", polls.lock().unwrap()),
            // (Each counts as failed once its deadline passed.)
            None => assert!(*polls.lock().unwrap() >= 3, "never answered, polls go on: {}", polls.lock().unwrap()),
        }
        c.release_manual(&s, "stir").unwrap();
        drop(c);
    }
}

/// A datalogger that accepts connections and never reads them (a stopped
/// one: the kernel queues what is sent until the socket buffers are full).
struct Stalled {
    stop: Arc<std::sync::atomic::AtomicBool>,
    accepted: Arc<Mutex<Vec<std::os::fd::OwnedFd>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Stalled {
    fn start(path: &std::path::Path) -> Stalled {
        use std::os::fd::AsFd;
        let listener = chibio_cq::sock::bind(path).unwrap();
        let stop: Arc<std::sync::atomic::AtomicBool> = Arc::default();
        let accepted: Arc<Mutex<Vec<std::os::fd::OwnedFd>>> = Arc::default();
        let (s, a) = (stop.clone(), accepted.clone());
        let thread = std::thread::spawn(move || {
            while !s.load(std::sync::atomic::Ordering::SeqCst) {
                while let Ok(Some(fd)) = chibio_cq::sock::accept(listener.as_fd()) {
                    a.lock().unwrap().push(fd);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        Stalled { stop, accepted, thread: Some(thread) }
    }
}

impl Drop for Stalled {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        self.accepted.lock().unwrap().clear();
    }
}

/// A script that writes a recorded variable and a field every second.
const LOUD: &str = r#"
declare_variable("n", #{ defaultvalue: 0, record: true });
declare_variable("m", #{ defaultvalue: 0.0, record: true });
on(every(1.0), "tick");
state.n = 0;
fn tick(info) { state.n += 1; loud.n = state.n; loud.m = state.n * 0.5; }
"#;

/// A datalogger that stops reading (docs/datasink.md 4, 5.3: the reactor
/// never waits for it): for 3 virtual minutes every owner's socket is full
/// and its sends back off; meanwhile the scripts keep their schedule, the
/// adapters thread polls the HAL every 2 s and renews a manual output's
/// lease, virtual time never waits for an owner, and each owner keeps its
/// one connection (no reconnect loop). A datalogger reading again gets
/// every owner's current state, and the updates lost meanwhile are counted.
#[test]
fn a_stalled_datalogger_blocks_no_owner() {
    let mut rig = Rig::new();
    let polls: Arc<Mutex<u32>> = Arc::default();
    let mut cfg = rig.config();
    let (hal, clock, p) = (rig.hal.clone() as Arc<dyn Controller>, rig.clock.clone() as Arc<dyn Clock>, polls.clone());
    let id = rig.id.clone();
    cfg.hal_poll = Some(Arc::new(move || {
        Box::new(SlowPoll { reactor: hal.reactor(&id), hal: hal.clone(), clock: clock.clone(), delay: Some(Duration::ZERO), started: None, polls: p.clone() }) as Box<dyn HalPoll>
    }));
    let c = Reactor::new(cfg, rig.clock.clone(), rig.hal.clone(), rig.link()).unwrap();
    rig.settle();
    rig.join_and_run(&c, rig.scripts(&[("loud", LOUD), ("probe", PROBE), ("quiet", QUIET)]), &["loud", "probe"]);
    rig.run_for(5.0);
    assert!(live_state(&rig).contains_key("var/loud.n"));
    // The datalogger stops reading.
    rig.server.take().unwrap().shutdown();
    rig.ds.shutdown_committer();
    let stalled = Stalled::start(&rig.link());
    let s = ManualSession::new("m").unwrap();
    c.manual_set(&s, &VarName::new("hw.stir.level").unwrap(), Value::Float(0.5)).unwrap();
    let (polls0, n0) = (*polls.lock().unwrap(), c.store().get("loud.n").unwrap());
    let mut slowest = Duration::ZERO;
    for _ in 0..72 {
        let t = Instant::now();
        rig.run_for(2.5);
        slowest = slowest.max(t.elapsed());
        c.manual_keepalive(&s).unwrap();
        assert!(rig.sim.output_level(Slot::M0, Output::Stir).unwrap() > 0.0, "the manual output's lease renewed");
    }
    let polls_n = *polls.lock().unwrap() - polls0;
    assert!((85..=95).contains(&polls_n), "the HAL polled every 2 s: {polls_n} in 180 s");
    let Value::Int(n0) = n0 else { panic!() };
    assert_eq!(c.store().get("loud.n").unwrap(), Value::Int(n0 + 180), "the script kept its schedule");
    assert!(slowest < Duration::from_secs(2), "2.5 s of virtual time took {slowest:?}: an owner waited");
    let conns = stalled.accepted.lock().unwrap().len();
    assert!(conns <= 8, "every owner keeps its connection: {conns} accepted");
    // It reads again (a new one, as after SIGCONT the old one would).
    drop(stalled);
    let (ds, server) = serve_datalogger(&rig.clock, rig.dir.path(), &rig.sock_dir, &rig.exp.folder);
    rig.ds = ds;
    rig.server = Some(server);
    for _ in 0..4 {
        rig.run_for(2.5);
        c.manual_keepalive(&s).unwrap();
    }
    let Value::Int(n) = c.store().get("loud.n").unwrap() else { panic!() };
    let live = live_state(&rig);
    assert_eq!(live.get("var/loud.n"), Some(&PlainValue::Int(n)), "the current state back");
    assert_eq!(live.get("var/hw.stir.level"), Some(&PlainValue::Float(0.5)));
    let dropped = rig.ds.inspect(|b| b.state_of(&None)).get(chibio_api::stream::keys::DATALOGGER_DROPPED_UPDATES).cloned().flatten();
    assert!(matches!(dropped, Some(PlainValue::Int(d)) if d > 0), "the lost updates counted: {dropped:?}");
    c.release_manual(&s, "stir").unwrap();
    rig.crash(c);
}
