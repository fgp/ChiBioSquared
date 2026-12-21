//! A stress run of the data sinks (docs/datasink.md 4): many owners on
//! several threads against a datalogger that stops reading for random
//! periods, dies and comes back at random points (also in the middle of a
//! full state) and accepts slowly. Checks: no owner call blocks; after the
//! chaos the datalogger's live state equals every owner's last state;
//! events arrive in order without duplicates; the losses are counted.
//!
//! Run by hand: `cargo test -p chibio-cq --features datalogger --test
//! datasink_stress -- --ignored --nocapture` (`STRESS_SECS`, default 30;
//! `STRESS_THREADS` owner threads of three owners each, default 4).
#![cfg(feature = "datalogger")]

mod sinkkit;

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chibio_api::stream::{Entry, EventRecord, PlainValue};
use chibio_cq::services::datalogger::{DataSink, DataSinkOptions, Reconnects};
use chibio_cq::sock;
use chibio_cq::wire::MAX_MESSAGE;
use sinkkit::{Msg, decode, hello_reply, recv_one};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn chance(&mut self, p: f64) -> bool {
        (self.next() % 1_000_000) as f64 / 1e6 < p
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    Normal,
    Stalled,
    SlowAccept,
}

#[derive(Default)]
struct OwnerView {
    staged: BTreeMap<String, Entry>,
    live: BTreeMap<String, Entry>,
    events: Vec<u64>,
    dropped_reported: u64,
    checkpoints: u64,
    connections: u64,
}

#[derive(Default)]
struct Shared {
    views: HashMap<String, OwnerView>,
    kills: u64,
    kills_mid_full_state: u64,
    event_order_errors: Vec<String>,
}

struct Server {
    path: PathBuf,
    mode: Mutex<Mode>,
    kill: AtomicBool,
    stop: AtomicBool,
    shared: Mutex<Shared>,
}

struct SConn {
    fd: OwnedFd,
    name: Option<String>,
    /// Value messages since its hello without a checkpoint yet (a full
    /// state in progress).
    in_full_state: bool,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap()
}

impl Server {
    fn apply(&self, name: &str, m: Msg) {
        let mut sh = lock(&self.shared);
        let v = sh.views.entry(name.to_string()).or_default();
        let mut err = None;
        match m {
            Msg::Values(es) => {
                for e in es {
                    v.staged.insert(e.key.clone(), e);
                }
            }
            Msg::Events(es) => {
                for e in es {
                    let n = e.data["n"].as_u64().unwrap();
                    if v.events.last().is_some_and(|&l| n <= l) {
                        err = Some(format!("{name}: event {n} after {:?}", v.events.last()));
                    }
                    v.events.push(n);
                }
            }
            Msg::Checkpoint { dropped, .. } => {
                let staged = std::mem::take(&mut v.staged);
                v.live.extend(staged);
                v.dropped_reported += dropped;
                v.checkpoints += 1;
            }
            // The owners here send no clears.
            Msg::Clear { .. } => {}
        }
        if let Some(e) = err {
            sh.event_order_errors.push(e);
        }
    }

    /// Reads `c` to what is queued (at most `max` messages); false at its
    /// end.
    fn read_conn(&self, c: &mut SConn, max: usize, buf: &mut [u8]) -> bool {
        for _ in 0..max {
            match recv_one(c.fd.as_fd(), buf) {
                Ok(Some(n)) => match decode(&buf[..n]) {
                    Err(name) => {
                        let _ = sock::send(c.fd.as_fd(), &hello_reply());
                        lock(&self.shared).views.entry(name.clone()).or_default().connections += 1;
                        c.name = Some(name);
                        c.in_full_state = true;
                    }
                    Ok(m) => {
                        if matches!(m, Msg::Checkpoint { .. }) {
                            c.in_full_state = false;
                        }
                        self.apply(c.name.as_deref().unwrap(), m);
                    }
                },
                Ok(None) => return true,
                Err(()) => return false,
            }
        }
        true
    }

    fn run(self: Arc<Self>) {
        let mut buf = vec![0u8; MAX_MESSAGE + 1];
        let mut listener = Some(sock::bind(&self.path).unwrap());
        let mut conns: Vec<SConn> = Vec::new();
        let mut last_accept = Instant::now();
        while !self.stop.load(Ordering::SeqCst) {
            if self.kill.swap(false, Ordering::SeqCst) {
                // Dies: the live view and everything unread go.
                let mid = conns.iter().filter(|c| c.in_full_state).count() as u64;
                conns.clear();
                drop(listener.take());
                let _ = std::fs::remove_file(&self.path);
                {
                    let mut sh = lock(&self.shared);
                    sh.kills += 1;
                    sh.kills_mid_full_state += mid.min(1);
                    for v in sh.views.values_mut() {
                        v.live.clear();
                        v.staged.clear();
                    }
                }
                let r = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos() as u64;
                std::thread::sleep(Duration::from_millis(50 + r % 1500));
                listener = Some(sock::bind(&self.path).unwrap());
            }
            let mode = *lock(&self.mode);
            let l = listener.as_ref().unwrap();
            let accept_now = mode != Mode::SlowAccept || last_accept.elapsed() > Duration::from_millis(300);
            if accept_now {
                while let Some(fd) = sock::accept(l.as_fd()).unwrap() {
                    conns.push(SConn { fd, name: None, in_full_state: false });
                    last_accept = Instant::now();
                    if mode == Mode::SlowAccept {
                        break;
                    }
                }
            }
            if mode != Mode::Stalled {
                // Hellos first, to know the names.
                for c in conns.iter_mut().filter(|c| c.name.is_none()) {
                    self.read_conn(c, 1, &mut buf);
                }
                // A connection replaced by a newer one of its name is read
                // to its end first (as the datalogger does), then dropped.
                let mut gone = Vec::new();
                for i in 0..conns.len() {
                    let replaced =
                        conns[i].name.as_ref().is_some_and(|n| conns[i + 1..].iter().any(|c| c.name.as_ref() == Some(n)));
                    let max = if replaced { usize::MAX } else { 64 };
                    if !self.read_conn(&mut conns[i], max, &mut buf) || replaced {
                        gone.push(i);
                    }
                }
                for i in gone.into_iter().rev() {
                    conns.remove(i);
                }
            }
            // Wait a little (a busy datalogger is not instant either).
            let mut fds: Vec<libc::pollfd> =
                conns.iter().map(|c| libc::pollfd { fd: c.fd.as_raw_fd(), events: libc::POLLIN, revents: 0 }).collect();
            fds.push(libc::pollfd { fd: l.as_raw_fd(), events: libc::POLLIN, revents: 0 });
            let t = if mode == Mode::Stalled { 10 } else { 2 };
            unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, t) };
        }
    }
}

const KEYS: u64 = 12;

/// One owner's own record of what it sent.
struct Owner {
    sink: DataSink,
    name: String,
    state: BTreeMap<String, i64>,
    next_event: u64,
    quiet: bool,
}

#[derive(Default, Debug, Clone, Copy)]
struct ThreadResult {
    calls: u64,
    max_call: Duration,
    emitted_events: u64,
    dropped_events: u64,
    dropped_values: u64,
    raised: u64,
    connects: u64,
}

type Timers = Rc<RefCell<Vec<(Instant, Box<dyn FnOnce()>)>>>;
/// Per owner: its last state and the number of events it made.
type Finals = BTreeMap<String, (BTreeMap<String, i64>, u64)>;

fn owner_thread(
    t: usize,
    path: PathBuf,
    rc: Arc<Reconnects>,
    chaos: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    finals: Arc<Mutex<Finals>>,
) -> ThreadResult {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ ((t as u64 + 1) * 7919));
    let timers: Timers = Rc::default();
    let woken = Arc::new(AtomicBool::new(false));
    let watched: Rc<RefCell<Option<RawFd>>> = Rc::default();
    let stamp = AtomicU64::new(1);
    let mut owners: Vec<Owner> = (0..3)
        .map(|i| {
            let name = format!("t{t}.o{i}");
            let mut o = DataSinkOptions::new(&path, "reactor-stress", &name);
            o.reconnects = rc.clone();
            let w = woken.clone();
            o.waker = Some(Arc::new(move || w.store(true, Ordering::SeqCst)));
            let tm = timers.clone();
            let schedule = move |d: Duration, f: Box<dyn FnOnce()>| tm.borrow_mut().push((Instant::now() + d, f));
            let sink = if i == 0 {
                // The watcher (like the adapters thread): polls its
                // connection for a hang-up.
                let wf = watched.clone();
                DataSink::with_on_connect(o, schedule, move |fd: BorrowedFd<'_>| *wf.borrow_mut() = Some(fd.as_raw_fd()))
            } else {
                DataSink::new(o, schedule)
            };
            Owner {
                sink,
                name: format!("reactor-stress/{name}"),
                state: BTreeMap::new(),
                next_event: 0,
                quiet: i == 2,
            }
        })
        .collect();
    let mut r = ThreadResult::default();
    let timed = |r: &mut ThreadResult, f: &mut dyn FnMut()| {
        let t0 = Instant::now();
        f();
        let d = t0.elapsed();
        r.calls += 1;
        r.max_call = r.max_call.max(d);
    };
    let mut settled_at: Option<Instant> = None;
    loop {
        let in_chaos = chaos.load(Ordering::SeqCst);
        if stop.load(Ordering::SeqCst) {
            break;
        }
        // Timers due.
        let due: Vec<Box<dyn FnOnce()>> = {
            let mut tm = timers.borrow_mut();
            let now = Instant::now();
            let (d, keep): (Vec<_>, Vec<_>) = tm.drain(..).partition(|(at, _)| *at <= now);
            *tm = keep;
            d.into_iter().map(|(_, f)| f).collect()
        };
        for f in due {
            let mut f = Some(f);
            timed(&mut r, &mut || f.take().unwrap()());
        }
        // A wake by the reconnect counter.
        if woken.swap(false, Ordering::SeqCst) {
            for o in &owners {
                timed(&mut r, &mut || o.sink.pump());
            }
        }
        // The watcher's hang-up poll.
        if let Some(fd) = *watched.borrow() {
            let mut p = libc::pollfd { fd, events: libc::POLLRDHUP, revents: 0 };
            if unsafe { libc::poll(&mut p, 1, 0) } == 1 && p.revents & (libc::POLLRDHUP | libc::POLLHUP) != 0 {
                let s = &owners[0].sink;
                timed(&mut r, &mut || s.hung_up());
            }
        }
        if in_chaos {
            settled_at = None;
            for o in owners.iter_mut() {
                let p = if o.quiet { 0.002 } else { 0.3 };
                if !rng.chance(p) {
                    continue;
                }
                let st = stamp.fetch_add(1, Ordering::Relaxed);
                let n = 1 + rng.below(4);
                let mut entries = Vec::new();
                for _ in 0..n {
                    let k = format!("var/k{}", rng.below(KEYS));
                    let v = st as i64;
                    o.state.insert(k.clone(), v);
                    // Some values large, so the buffer fills.
                    let big = rng.chance(0.1);
                    let val = if big { PlainValue::String(format!("{v}:{}", "b".repeat(1500))) } else { PlainValue::Int(v) };
                    entries.push(Entry::set(k, val).stamped(st));
                }
                let mut events = Vec::new();
                for _ in 0..rng.below(3) {
                    events.push(
                        EventRecord::immediate("s", "e", serde_json::json!({ "n": o.next_event, "pad": "p".repeat(200) }))
                            .stamped(st),
                    );
                    o.next_event += 1;
                    r.emitted_events += 1;
                }
                let cp = rng.chance(0.8).then_some(st);
                let s = &o.sink;
                timed(&mut r, &mut || s.report(entries.clone(), events.clone(), cp));
            }
        } else if settled_at.is_none() {
            // The last step of each owner, with a checkpoint.
            for o in owners.iter_mut() {
                let st = stamp.fetch_add(1, Ordering::Relaxed);
                let k = "var/final".to_string();
                o.state.insert(k.clone(), st as i64);
                let s = &o.sink;
                timed(&mut r, &mut || s.report(vec![Entry::set(k.clone(), st as i64).stamped(st)], vec![], Some(st)));
            }
            settled_at = Some(Instant::now());
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    for o in &owners {
        let s = o.sink.stats();
        r.dropped_events += s.dropped_events_total;
        r.dropped_values += s.dropped_values_total;
        r.raised += s.raised;
        r.connects += s.connects;
        assert!(s.connected && s.pending == 0 && !s.checkpoint_owed && s.unsent_events == 0, "{}: not settled: {s:?}", o.name);
        lock(&finals).insert(o.name.clone(), (o.state.clone(), o.next_event));
    }
    owners.clear();
    r
}

fn value_of(e: &Entry) -> i64 {
    match e.value.as_ref().unwrap() {
        PlainValue::Int(i) => *i,
        PlainValue::String(s) => s.split(':').next().unwrap().parse().unwrap(),
        other => panic!("{other:?}"),
    }
}

#[test]
#[ignore = "stress run, by hand"]
fn stress_against_a_stalling_crashing_slow_datalogger() {
    let secs: u64 = std::env::var("STRESS_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(30);
    let dir = tempfile::tempdir().unwrap();
    let server = Arc::new(Server {
        path: dir.path().join("datalogger.sock"),
        mode: Mutex::new(Mode::Normal),
        kill: AtomicBool::new(false),
        stop: AtomicBool::new(false),
        shared: Mutex::default(),
    });
    let st = std::thread::spawn({
        let s = server.clone();
        move || s.run()
    });
    std::thread::sleep(Duration::from_millis(50));
    let rc = Reconnects::new();
    let chaos = Arc::new(AtomicBool::new(true));
    let stop = Arc::new(AtomicBool::new(false));
    let finals = Arc::new(Mutex::new(BTreeMap::new()));
    let n_threads: usize = std::env::var("STRESS_THREADS").ok().and_then(|s| s.parse().ok()).unwrap_or(4);
    let threads: Vec<_> = (0..n_threads)
        .map(|t| {
            let (p, rc, c, s, f) = (server.path.clone(), rc.clone(), chaos.clone(), stop.clone(), finals.clone());
            std::thread::spawn(move || owner_thread(t, p, rc, c, s, f))
        })
        .collect();
    // The chaos.
    let mut rng = Rng(42);
    let end = Instant::now() + Duration::from_secs(secs);
    let mut modes = BTreeMap::new();
    while Instant::now() < end {
        let m = match rng.below(10) {
            0..=4 => Mode::Normal,
            5..=7 => Mode::Stalled,
            _ => Mode::SlowAccept,
        };
        *modes.entry(format!("{m:?}")).or_insert(0) += 1;
        *lock(&server.mode) = m;
        std::thread::sleep(Duration::from_millis(100 + rng.below(2500)));
        if rng.chance(0.3) {
            server.kill.store(true, Ordering::SeqCst);
        }
    }
    // Settle: the datalogger reads again; a last kill so that only the
    // wake path brings the quiet owners back.
    *lock(&server.mode) = Mode::Normal;
    server.kill.store(true, Ordering::SeqCst);
    std::thread::sleep(Duration::from_secs(2));
    chaos.store(false, Ordering::SeqCst);
    std::thread::sleep(Duration::from_secs(6));
    stop.store(true, Ordering::SeqCst);
    let results: Vec<ThreadResult> = threads.into_iter().map(|t| t.join().unwrap()).collect();
    server.stop.store(true, Ordering::SeqCst);
    st.join().unwrap();

    let sh = lock(&server.shared);
    let finals = lock(&finals);
    let mut emitted = 0;
    let mut delivered = 0;
    let mut reported = 0;
    for (name, (state, events)) in finals.iter() {
        let v = &sh.views[name];
        let live: BTreeMap<String, i64> = v.live.iter().map(|(k, e)| (k.clone(), value_of(e))).collect();
        assert_eq!(&live, state, "{name}: the live state is not the owner's last");
        emitted += events;
        delivered += v.events.len() as u64;
        reported += v.dropped_reported;
    }
    assert!(sh.event_order_errors.is_empty(), "{:?}", &sh.event_order_errors[..sh.event_order_errors.len().min(10)]);
    let sum = |f: fn(&ThreadResult) -> u64| results.iter().map(f).sum::<u64>();
    let dropped_events = sum(|r| r.dropped_events);
    let dropped_values = sum(|r| r.dropped_values);
    let max_call = results.iter().map(|r| r.max_call).max().unwrap();
    println!(
        "{secs} s, modes {modes:?}, kills {} ({} mid full state); calls {}, longest {max_call:?}; \
         events emitted {emitted}, delivered {delivered}, dropped {dropped_events} (lost in kills {}); \
         values dropped {dropped_values}; dropped reported in checkpoints {reported} of {}; \
         connects {}, raises {}",
        sh.kills,
        sh.kills_mid_full_state,
        sum(|r| r.calls),
        emitted - delivered - dropped_events,
        dropped_events + dropped_values,
        sum(|r| r.connects),
        sum(|r| r.raised),
    );
    assert!(delivered + dropped_events <= emitted);
    assert!(reported <= dropped_events + dropped_values);
    assert!(max_call < Duration::from_millis(50), "an owner call took {max_call:?}");
    assert!(sum(|r| r.raised) <= sh.kills + 1, "more raises than datalogger deaths");
}

/// How many messages of a size the sink's socket takes before `EAGAIN`
/// (review M3 estimated "a few hundred" small ones): prints the counts.
#[test]
#[ignore = "measurement, by hand"]
fn messages_that_fit_the_sink_buffer() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.sock");
    let _l = sock::bind(&path).unwrap();
    for size in [100usize, 300, 500, 1000, 2000, 4096] {
        let fd = sock::try_connect(&path, sock::DATA_SINK_BUFFER).unwrap();
        let msg = vec![0u8; size];
        let mut n = 0;
        while sock::send(fd.as_fd(), &msg).is_ok() {
            n += 1;
        }
        println!(
            "SO_SNDBUF {} (set {}): {n} messages of {size} bytes ({} bytes of payload)",
            sock::send_buffer(fd.as_fd()).unwrap(),
            sock::DATA_SINK_BUFFER,
            n * size
        );
    }
}
