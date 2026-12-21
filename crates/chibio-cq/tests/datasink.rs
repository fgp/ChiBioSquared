//! The per-owner data sink (docs/datasink.md 4, 9): against a fake
//! datalogger (a raw `SOCK_SEQPACKET` listener that decodes the messages
//! and can stop reading, die and come back), with its timers driven by a
//! fake loop on virtual time.
#![cfg(feature = "datalogger")]

mod sinkkit;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use chibio_api::stream::{Entry, EventRecord, KeyKind, Meta, PlainValue};
use chibio_cq::services::datalogger::{DataSink, DataSinkOptions, Reconnects};
use sinkkit::*;

fn meta() -> Meta {
    Meta::new(KeyKind::Status)
}

fn e(key: &str, v: i64, stamp: u64) -> Entry {
    let mut e = Entry::set(key, v).stamped(stamp);
    e.meta = Some(meta());
    e
}

fn ev(n: u64, stamp: u64) -> EventRecord {
    EventRecord::immediate("s", "e", serde_json::json!({ "n": n })).stamped(stamp)
}

fn opts(logger: &FakeLogger, owner: &str, rc: &Arc<Reconnects>) -> DataSinkOptions {
    let mut o = DataSinkOptions::new(logger.path(), "reactor-x", owner);
    o.reconnects = rc.clone();
    o
}

#[test]
fn sends_entries_events_and_the_checkpoint_in_order_with_stamps() {
    let lg = FakeLogger::new();
    let lp = FakeLoop::new();
    let rc = Reconnects::new();
    let s = DataSink::new(opts(&lg, "script:od", &rc), lp.schedule());
    let tx = EventRecord::transactional("od", "script_deactivated", serde_json::json!({})).stamped(15);
    s.report(vec![e("var/a", 1, 10), e("var/b", 2, 11)], vec![ev(1, 12), tx.clone()], Some(20));
    let c = lg.accept_one();
    assert_eq!(lg.name(c).as_deref(), Some("reactor-x/script:od"));
    let msgs = lg.read(c);
    assert_eq!(kinds(&msgs), "VEC", "{msgs:?}");
    let Msg::Values(vs) = &msgs[0] else { unreachable!() };
    assert_eq!(vs.iter().map(|e| (e.key.as_str(), e.stamp, e.meta.is_some())).collect::<Vec<_>>(), [
        ("var/a", 10, true),
        ("var/b", 11, true)
    ]);
    let Msg::Events(es) = &msgs[1] else { unreachable!() };
    assert_eq!(es[0].stamp, 12);
    assert_eq!(es[1], tx);
    assert!(es[1].transactional && !es[0].transactional);
    assert_eq!(msgs[2], Msg::Checkpoint { stamp: 20, dropped: 0 });

    // A change: the value only (its metadata is known); an unchanged key
    // is not sent again; a metadata change goes with the value.
    let mut b = e("var/b", 2, 30);
    b.meta.as_mut().unwrap().unit = Some("mL".into());
    s.report(vec![e("var/a", 3, 30), e("var/c", 4, 30), b], Vec::new(), Some(31));
    let msgs = lg.read(c);
    assert_eq!(kinds(&msgs), "VC");
    let Msg::Values(vs) = &msgs[0] else { unreachable!() };
    let got: Vec<_> = vs.iter().map(|e| (e.key.as_str(), e.meta.is_some())).collect();
    assert_eq!(got, [("var/a", false), ("var/b", true), ("var/c", true)]);
    s.report(vec![e("var/a", 3, 40)], Vec::new(), None);
    assert!(lg.read(c).is_empty(), "an unchanged value went out");
    assert_eq!(s.stats().connects, 1);
    assert!(lp.pending() == 0, "no timer while all is sent");
}

#[test]
fn a_full_buffer_keeps_the_rest_and_retries_after_a_second() {
    let lg = FakeLogger::new();
    let lp = FakeLoop::new();
    let rc = Reconnects::new();
    let s = DataSink::new(opts(&lg, "adapters", &rc), lp.schedule());
    // The datalogger does not read: far more than the socket takes.
    let big = |k: usize, stamp: u64| {
        let mut e = Entry::set(format!("hw.k{k}"), PlainValue::String(format!("{stamp}:{}", "x".repeat(900))));
        e.stamp = stamp;
        e
    };
    let entries: Vec<Entry> = (0..400).map(|k| big(k, 1)).collect();
    let t = Instant::now();
    s.report(entries, vec![ev(1, 1)], Some(1));
    assert!(t.elapsed() < Duration::from_millis(100));
    let st = s.stats();
    assert!(st.blocked && st.pending > 0 && st.pending < 400, "{st:?}");
    assert_eq!(lp.pending(), 1);
    // Blocked: updates wait. Overwriting a pending value is a loss, a new
    // key or a value already sent is not.
    // The last key in the send order is still pending, the first was sent.
    let last = 99;
    s.report(vec![big(last, 2), big(last, 3), big(0, 2)], vec![ev(2, 2)], Some(3));
    let st = s.stats();
    assert_eq!(st.dropped, 2, "{st:?}");
    assert_eq!(lp.pending(), 1, "one retry timer");
    let c = lg.accept_one();
    // The datalogger reads everything queued; the sink sends nothing more
    // before its timer.
    let mut all = lg.read(c);
    assert!(kinds(&all).chars().all(|k| k == 'V'), "{}", kinds(&all));
    s.pump();
    assert!(lg.read(c).is_empty(), "sent before the retry timer");
    lp.advance(Duration::from_millis(999));
    assert!(lg.read(c).is_empty());
    lp.advance(Duration::from_millis(1));
    let mut rounds = 1;
    loop {
        all.extend(lg.read(c));
        assert!(lp.pending() <= 1);
        if !s.stats().blocked {
            break;
        }
        lp.advance(Duration::from_secs(1));
        rounds += 1;
        assert!(rounds < 30);
    }
    assert!(rounds > 1, "the rest took more than one retry");
    // Values first, then both events in order, then one checkpoint with
    // the dropped count; the state is the owner's last.
    let k = kinds(&all);
    assert!(k.ends_with("EC") && k[..k.len() - 2].chars().all(|x| x == 'V'), "{k}");
    let model = Model::from(&all);
    assert_eq!(model.events.iter().map(|e| e.data["n"].as_u64().unwrap()).collect::<Vec<_>>(), [1, 2]);
    assert_eq!(model.checkpoints, [(3, 2)]);
    assert_eq!(model.committed["hw.k99"].value, Some(PlainValue::String(format!("3:{}", "x".repeat(900)))));
    assert_eq!(model.committed["hw.k99"].stamp, 3);
    assert_eq!(model.committed["hw.k0"].stamp, 2);
    assert_eq!(model.committed.len(), 400);
    assert!(!s.stats().blocked && lp.pending() == 0);
}

#[test]
fn a_reconnect_sends_the_shadow_overlaid_with_the_pending_changes() {
    let lg = FakeLogger::new();
    let lp = FakeLoop::new();
    let rc = Reconnects::new();
    let s = DataSink::new(opts(&lg, "script:od", &rc), lp.schedule());
    s.report(vec![e("var/a", 1, 1), e("var/b", 1, 1), e("var/c", 1, 1)], vec![], Some(1));
    let c = lg.accept_one();
    lg.read(c);
    lg.kill();
    // The next send finds the connection dead.
    s.report(vec![e("var/a", 2, 2)], vec![ev(1, 2)], Some(2));
    let st = s.stats();
    assert!(!st.connected && st.raised == 1 && rc.current() == 1, "{st:?}");
    // While disconnected: a pending value overwritten is a loss.
    s.report(vec![e("var/b", 2, 3)], vec![], Some(3));
    s.report(vec![e("var/b", 3, 4)], vec![ev(2, 4)], Some(4));
    assert_eq!(s.stats().dropped, 1);
    // Down: a try per second, never more than one timer.
    for _ in 0..3 {
        lp.advance(Duration::from_secs(1));
        assert!(!s.connected());
        assert_eq!(lp.pending(), 1);
    }
    lg.restart();
    lp.advance(Duration::from_secs(1));
    assert!(s.connected());
    let c = lg.accept_one();
    let msgs = lg.read(c);
    assert_eq!(kinds(&msgs), "VEC", "{msgs:?}");
    let Msg::Values(vs) = &msgs[0] else { unreachable!() };
    let got: Vec<_> = vs.iter().map(|e| (e.key.as_str(), e.value.clone(), e.meta.is_some())).collect();
    assert_eq!(got, [
        ("var/a", Some(PlainValue::Int(2)), true),
        ("var/b", Some(PlainValue::Int(3)), true),
        ("var/c", Some(PlainValue::Int(1)), true)
    ]);
    let Msg::Events(es) = &msgs[1] else { unreachable!() };
    // The event of the failed send's batch had been queued, not sent.
    assert_eq!(es.iter().map(|e| e.data["n"].as_u64().unwrap()).collect::<Vec<_>>(), [1, 2]);
    assert_eq!(msgs[2], Msg::Checkpoint { stamp: 4, dropped: 1 });
    assert_eq!(s.stats().connects, 2);
    assert_eq!(lp.pending(), 0);
}

#[test]
fn a_full_state_larger_than_the_buffer_goes_out_over_several_retries() {
    let lg = FakeLogger::new();
    let lp = FakeLoop::new();
    let rc = Reconnects::new();
    let s = DataSink::new(opts(&lg, "adapters", &rc), lp.schedule());
    let entries: Vec<Entry> =
        (0..300).map(|k| Entry::set(format!("hw.k{k}"), PlainValue::String("y".repeat(500))).stamped(5)).collect();
    s.report(entries, vec![], Some(5));
    let c = lg.accept_one();
    // Read as it comes.
    let mut all = lg.read(c);
    for _ in 0..10 {
        lp.advance(Duration::from_secs(1));
        all.extend(lg.read(c));
    }
    assert_eq!(Model::from(&all).committed.len(), 300);
    // The datalogger restarts; the reconnect's full state does not fit.
    lg.kill();
    lg.restart();
    s.hung_up();
    assert!(!s.connected());
    lp.advance(Duration::from_secs(1));
    assert!(s.connected() && s.stats().blocked, "{:?}", s.stats());
    let c = lg.accept_one();
    let mut all = lg.read(c);
    let mut rounds = 0;
    while s.stats().pending > 0 || s.stats().checkpoint_owed {
        lp.advance(Duration::from_secs(1));
        all.extend(lg.read(c));
        rounds += 1;
        assert!(rounds < 20);
    }
    assert!(rounds >= 1);
    let m = Model::from(&all);
    assert_eq!(m.committed.len(), 300);
    assert_eq!(m.checkpoints, [(5, 0)]);
}

#[test]
fn events_beyond_the_cap_are_dropped_and_counted() {
    let lg = FakeLogger::new();
    let lp = FakeLoop::new();
    let rc = Reconnects::new();
    let mut o = opts(&lg, "script:od", &rc);
    o.path = lg.path().with_file_name("nobody.sock");
    let s = DataSink::new(o, lp.schedule());
    for n in 0..1000 {
        s.event(ev(n, n));
    }
    let st = s.stats();
    assert!(st.unsent_event_bytes <= chibio_api::limits::MAX_UNSENT_EVENT_BYTES);
    assert_eq!(st.unsent_events as u64 + st.dropped_events_total, 1000);
    assert!(st.dropped_events_total > 0);
    assert_eq!(st.dropped, st.dropped_events_total);
    assert_eq!(chibio_api::limits::MAX_UNSENT_EVENT_BYTES, 32 * 1024);
}

#[test]
fn events_of_a_disconnected_sink_go_after_the_reconnect_with_the_count() {
    let lg = FakeLogger::new();
    lg.kill();
    let lp = FakeLoop::new();
    let rc = Reconnects::new();
    let s = DataSink::new(opts(&lg, "script:od", &rc), lp.schedule());
    for n in 0..1000 {
        s.event(ev(n, n));
    }
    let kept = s.stats().unsent_events;
    let dropped = s.stats().dropped;
    lg.restart();
    lp.advance(Duration::from_secs(1));
    let c = lg.accept_one();
    let mut all = lg.read(c);
    while s.stats().checkpoint_owed {
        lp.advance(Duration::from_secs(1));
        all.extend(lg.read(c));
    }
    let m = Model::from(&all);
    // The oldest are kept, in order; the count goes with the checkpoint.
    assert_eq!(m.events.iter().map(|e| e.data["n"].as_u64().unwrap()).collect::<Vec<_>>(), (0..kept as u64).collect::<Vec<_>>());
    assert_eq!(m.checkpoints, [(999, dropped)]);
    assert_eq!(s.stats().dropped, 0);
}

#[test]
fn coalescing_while_connected_is_no_loss() {
    let lg = FakeLogger::new();
    let lp = FakeLoop::new();
    let rc = Reconnects::new();
    let s = DataSink::new(opts(&lg, "script:od", &rc), lp.schedule());
    s.report(vec![e("var/a", 1, 1)], vec![], Some(1));
    s.report(vec![e("var/a", 2, 2), e("var/a", 3, 3)], vec![], Some(3));
    let c = lg.accept_one();
    let m = Model::from(&lg.read(c));
    assert_eq!(m.committed["var/a"].value, Some(PlainValue::Int(3)));
    assert_eq!(m.checkpoints, [(1, 0), (3, 0)]);
}

#[test]
fn a_call_from_inside_a_send_queues_and_goes_after_it() {
    let lg = FakeLogger::new();
    let lp = FakeLoop::new();
    let rc = Reconnects::new();
    let cell: Rc<RefCell<Option<Rc<DataSink>>>> = Rc::default();
    let fds = Rc::new(RefCell::new(Vec::new()));
    let (c2, f2) = (cell.clone(), fds.clone());
    let s = Rc::new(DataSink::with_on_connect(opts(&lg, "script:od", &rc), lp.schedule(), move |fd| {
        use std::os::fd::AsRawFd;
        f2.borrow_mut().push(fd.as_raw_fd());
        let s = c2.borrow().clone().unwrap();
        // From inside the sink: queued, not sent; stats don't panic.
        let before = s.stats();
        s.report(vec![e("var/r", 1, 50)], vec![ev(99, 50)], Some(50));
        assert_eq!(s.stats(), before);
    }));
    *cell.borrow_mut() = Some(s.clone());
    s.report(vec![e("var/a", 1, 1)], vec![ev(1, 1)], Some(1));
    let c = lg.accept_one();
    let msgs = lg.read(c);
    // The outer send first (with the hello's full state and its
    // checkpoint), then the re-entrant report.
    assert_eq!(kinds(&msgs), "VECVEC", "{msgs:?}");
    assert_eq!(msgs[2], Msg::Checkpoint { stamp: 1, dropped: 0 });
    assert_eq!(msgs[5], Msg::Checkpoint { stamp: 50, dropped: 0 });
    assert_eq!(fds.borrow().len(), 1);
    *cell.borrow_mut() = None;
}

#[test]
fn timers_are_one_shot_at_most_one_and_ignored_after_close() {
    let lg = FakeLogger::new();
    lg.kill();
    let lp = FakeLoop::new();
    let rc = Reconnects::new();
    let s = DataSink::new(opts(&lg, "script:od", &rc), lp.schedule());
    for i in 0..10 {
        s.report(vec![e("var/a", i, i as u64)], vec![], Some(i as u64));
        s.pump();
    }
    assert_eq!(lp.pending(), 1);
    lp.advance(Duration::from_secs(1));
    assert_eq!(lp.pending(), 1, "still down: the next try");
    lg.restart();
    lp.advance(Duration::from_secs(1));
    assert!(s.connected());
    assert_eq!(lp.pending(), 0, "nothing left to do: no timer");
    // A timer still pending when the sink closes does nothing.
    let c = lg.accept_one();
    lg.read(c);
    lg.kill();
    s.report(vec![e("var/a", 100, 100)], vec![], Some(100));
    assert_eq!(lp.pending(), 1);
    drop(s);
    lg.restart();
    lp.advance(Duration::from_secs(5));
    assert_eq!(lp.pending(), 0);
    assert!(lg.try_accept().is_none(), "a closed sink connected");
}

#[test]
fn one_reconnect_generation_per_datalogger_restart() {
    let lg = FakeLogger::new();
    let lp = FakeLoop::new();
    let rc = Reconnects::new();
    let wakes: Vec<Arc<AtomicUsize>> = (0..3).map(|_| Arc::default()).collect();
    let sinks: Vec<DataSink> = (0..3)
        .map(|i| {
            let mut o = opts(&lg, &format!("script:s{i}"), &rc);
            let w = wakes[i].clone();
            o.waker = Some(Arc::new(move || {
                w.fetch_add(1, Ordering::SeqCst);
            }));
            DataSink::new(o, lp.schedule())
        })
        .collect();
    for (i, s) in sinks.iter().enumerate() {
        s.report(vec![e(&format!("var/s{i}.x"), 1, 1)], vec![], Some(1));
    }
    lg.drain_all();
    assert!(sinks.iter().all(|s| s.connected()));
    lg.kill();
    lg.restart();
    // Sink 0 sends first and finds its connection dead: it raises the
    // counter and wakes the others (not itself).
    sinks[0].report(vec![e("var/s0.x", 2, 2)], vec![], Some(2));
    assert_eq!(rc.current(), 1);
    assert_eq!(wakes.iter().map(|w| w.load(Ordering::SeqCst)).collect::<Vec<_>>(), [0, 1, 1]);
    // Sink 1 is woken and pumps: its connection predates the counter, so
    // it just reconnects (after the retry wait).
    sinks[1].pump();
    // Sink 2's owner saw the hang-up first: still no second raise.
    sinks[2].hung_up();
    sinks[2].pump();
    assert_eq!(rc.current(), 1);
    assert!(sinks.iter().all(|s| !s.connected()));
    lp.advance(Duration::from_secs(1));
    assert!(sinks.iter().all(|s| s.connected()));
    // Each sends its full state, sink 1 and 2 with nothing new.
    let m = lg.drain_all();
    assert_eq!(m.len(), 3);
    for (name, model) in &m {
        let i: usize = name.trim_start_matches("reactor-x/script:s").parse().unwrap();
        assert_eq!(model.committed.len(), 1, "{name}");
        let want = if i == 0 { 2 } else { 1 };
        assert_eq!(model.committed[&format!("var/s{i}.x")].value, Some(PlainValue::Int(want)));
    }
    assert_eq!(sinks.iter().map(|s| s.stats().connects).collect::<Vec<_>>(), [2, 2, 2]);
    assert_eq!(sinks.iter().map(|s| s.stats().raised).sum::<u64>(), 1);
    // And it stays quiet.
    lp.advance(Duration::from_secs(5));
    for s in &sinks {
        s.pump();
    }
    assert_eq!(rc.current(), 1);
    assert!(lg.drain_all().values().all(|m| m.msgs == 0));
}

#[test]
fn the_connection_callback_and_hung_up() {
    use std::os::fd::AsRawFd;
    let lg = FakeLogger::new();
    let lp = FakeLoop::new();
    let rc = Reconnects::new();
    let fds = Rc::new(RefCell::new(Vec::new()));
    let f2 = fds.clone();
    let s = DataSink::with_on_connect(opts(&lg, "adapters", &rc), lp.schedule(), move |fd| {
        f2.borrow_mut().push(fd.as_raw_fd());
    });
    s.pump();
    assert!(s.connected());
    assert_eq!(fds.borrow().len(), 1);
    lg.accept_one();
    // A stale or wrong hang-up report: the connection is fine, ignored.
    s.hung_up();
    assert!(s.connected());
    assert_eq!(rc.current(), 0);
    // The datalogger goes: the owner's poll sees POLLRDHUP.
    let fd = fds.borrow()[0];
    let mut p = libc::pollfd { fd, events: libc::POLLRDHUP, revents: 0 };
    lg.kill();
    assert_eq!(unsafe { libc::poll(&mut p, 1, 1000) }, 1);
    assert!(p.revents & libc::POLLRDHUP != 0);
    s.hung_up();
    assert!(!s.connected());
    assert_eq!(rc.current(), 1);
    lg.restart();
    lp.advance(Duration::from_secs(1));
    assert!(s.connected());
    assert_eq!(fds.borrow().len(), 2);
    lg.accept_one();
}

#[test]
fn shutdown_makes_one_last_try_and_drops_what_does_not_fit() {
    let lg = FakeLogger::new();
    let lp = FakeLoop::new();
    let rc = Reconnects::new();
    let s = DataSink::new(opts(&lg, "script:od", &rc), lp.schedule());
    let entries: Vec<Entry> =
        (0..200).map(|k| Entry::set(format!("var/k{k}"), PlainValue::String("z".repeat(900))).stamped(1)).collect();
    s.report(entries, vec![ev(1, 1)], Some(1));
    assert!(s.stats().blocked);
    let c = lg.accept_one();
    let mut all = lg.read(c);
    // Closing tries once more (without waiting), then the connection ends.
    let t = Instant::now();
    s.close();
    assert!(t.elapsed() < Duration::from_millis(100));
    assert!(!s.connected());
    all.extend(lg.read_to_end(c));
    let m = Model::from(&all);
    assert!(m.values > 0);
    // Nothing more after close, and no timer use.
    s.report(vec![e("var/z", 1, 1)], vec![], Some(2));
    lp.advance(Duration::from_secs(3));
    assert!(lg.try_accept().is_none());

    // A sink with nothing blocked sends all of it on close.
    let s = DataSink::new(opts(&lg, "script:p", &rc), lp.schedule());
    s.report(vec![e("var/p", 1, 1)], vec![], Some(1));
    let c = lg.accept_one();
    lg.read(c);
    drop(s);
    let rest = lg.read_to_end(c);
    assert!(rest.is_empty());
}

#[test]
fn a_full_backlog_does_not_block_the_owner() {
    let lg = FakeLogger::with_backlog(0);
    // Fill the backlog with connections nobody accepts.
    let mut held = Vec::new();
    loop {
        match chibio_cq::sock::try_connect(&lg.path(), 4096) {
            Ok(fd) => held.push(fd),
            Err(e) => {
                assert_eq!(e.kind(), std::io::ErrorKind::WouldBlock);
                break;
            }
        }
        assert!(held.len() < 100);
    }
    let lp = FakeLoop::new();
    let rc = Reconnects::new();
    let s = DataSink::new(opts(&lg, "script:od", &rc), lp.schedule());
    let t = Instant::now();
    s.report(vec![e("var/a", 1, 1)], vec![], Some(1));
    assert!(t.elapsed() < Duration::from_millis(50));
    assert!(!s.connected());
    assert_eq!(lp.pending(), 1);
    drop(held);
    lg.drain_backlog();
    lp.advance(Duration::from_secs(1));
    assert!(s.connected());
}
