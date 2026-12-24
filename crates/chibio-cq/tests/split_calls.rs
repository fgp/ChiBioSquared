//! Split calls (docs/datasink.md, review M1): several calls outstanding on
//! one thread's connection, replies in any order, picked up later by id.

mod common;

use std::os::fd::BorrowedFd;
use std::time::{Duration, Instant};

use chibio_cq::{CqError, MonoNs, SplitCall, sock};
use common::*;

fn soon() -> MonoNs {
    MonoNs::after(Duration::from_secs(5))
}

/// Collects the reply of `id`, waiting on the connection's fd.
fn wait_split(c: &chibio_cq::CqClient, id: &SplitCall, timeout: Duration) -> Result<Vec<u8>, CqError> {
    let until = Instant::now() + timeout;
    loop {
        if let Some(r) = c.try_reply(id) {
            return r;
        }
        let left = until.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "no reply to {}", id.id());
        let fd = c.conn_fd().expect("a connection");
        // SAFETY: the client keeps the connection open while we wait.
        sock::poll_readable(unsafe { BorrowedFd::borrow_raw(fd) }, left).unwrap();
    }
}

#[test]
fn split_calls_overlap_with_each_other_and_with_blocking_ones() {
    let h = Harness::new();
    let c = h.client();
    assert_eq!(c.conn_fd(), None);
    // A slow call on the lane, then a quick inline one: replies out of
    // order.
    let slow = c.start(cmd::LANE_SLOW, &ms(300), soon()).unwrap();
    let quick = c.start(cmd::ECHO, b"quick", soon()).unwrap();
    assert!(c.conn_fd().is_some());
    assert!(c.try_reply(&slow).is_none());
    assert_eq!(wait_split(&c, &quick, Duration::from_secs(5)).unwrap(), b"quick");
    // A blocking call while the slow one is out.
    assert_eq!(c.call(cmd::ECHO, b"blocking", soon()).unwrap(), b"blocking");
    assert!(c.try_reply(&slow).is_none());
    // A blocking call on the lane comes after the slow one (FIFO): the
    // slow one's reply arrives while it waits, and is kept.
    let quick2 = c.start(cmd::ECHO, b"quick2", soon()).unwrap();
    assert_eq!(c.call(cmd::LANE_SLOW, &ms(1), soon()).unwrap(), b"slept");
    assert_eq!(c.try_reply(&slow).unwrap().unwrap(), b"slept");
    assert_eq!(c.try_reply(&quick2).unwrap().unwrap(), b"quick2");
    // Each outcome once.
    assert!(matches!(c.try_reply(&slow), Some(Err(CqError::Unavailable(_)))));
    // One connection throughout.
    assert_eq!(h.server().stats().accepted, 1);
}

#[test]
fn many_split_calls_in_flight() {
    let h = Harness::new();
    let c = h.client();
    let ids: Vec<(SplitCall, Vec<u8>)> = (0..200u32)
        .map(|i| {
            let body = i.to_le_bytes().to_vec();
            let cmd = if i % 3 == 0 { cmd::DEFERRED } else { cmd::ECHO };
            (c.start(cmd, &body, soon()).unwrap(), body)
        })
        .collect();
    // Collected in reverse order, with a blocking call in between.
    assert_eq!(c.call(cmd::ECHO, b"x", soon()).unwrap(), b"x");
    for (id, body) in ids.iter().rev() {
        assert_eq!(&wait_split(&c, id, Duration::from_secs(5)).unwrap(), body);
    }
}

#[test]
fn a_split_call_times_out_and_its_late_reply_is_dropped() {
    let h = Harness::new();
    let c = h.client();
    let id = c.start(cmd::LANE_SLOW, &ms(700), MonoNs::after(Duration::from_millis(50))).unwrap();
    // Not before the deadline plus the grace.
    std::thread::sleep(Duration::from_millis(200));
    assert!(c.try_reply(&id).is_none());
    std::thread::sleep(Duration::from_millis(150));
    assert!(matches!(c.try_reply(&id), Some(Err(CqError::Timeout))));
    // The late reply arrives while a blocking call waits: skipped.
    assert_eq!(c.call(cmd::LANE_SLOW, &ms(1), soon()).unwrap(), b"slept");
    let other = c.start(cmd::ECHO, b"other", soon()).unwrap();
    assert_eq!(wait_split(&c, &other, Duration::from_secs(5)).unwrap(), b"other");
}

/// `start_awaiting`: the server has the deadline, the caller no timeout of
/// its own: a reply long after the deadline is the call's outcome; a
/// lost connection still ends it.
#[test]
fn an_awaiting_split_call_takes_its_late_reply() {
    let mut h = Harness::new();
    let c = h.client();
    let id = c.start_awaiting(cmd::LANE_SLOW, &ms(700), MonoNs::after(Duration::from_millis(50))).unwrap();
    std::thread::sleep(Duration::from_millis(400));
    assert!(c.try_reply(&id).is_none(), "no timeout of its own");
    assert_eq!(wait_split(&c, &id, Duration::from_secs(5)).unwrap(), b"slept");
    let id = c.start_awaiting(cmd::LANE_SLOW, &ms(2000), MonoNs::after(Duration::from_millis(50))).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    h.restart();
    let r = wait_split(&c, &id, Duration::from_secs(5));
    assert!(matches!(r, Err(CqError::Unavailable(_))), "{r:?}");
}

#[test]
fn a_lost_connection_fails_the_split_calls_on_it() {
    let mut h = Harness::new();
    let c = h.client();
    let id = c.start(cmd::LANE_SLOW, &ms(2000), soon()).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    h.restart();
    let r = wait_split(&c, &id, Duration::from_secs(5));
    assert!(matches!(r, Err(CqError::Unavailable(_))), "{r:?}");
    // The next call reconnects; its id is new, so nothing old is taken
    // for its reply.
    let id2 = c.start(cmd::ECHO, b"again", soon()).unwrap();
    assert!(id2.id() > id.id());
    assert_eq!(wait_split(&c, &id2, Duration::from_secs(5)).unwrap(), b"again");
}

#[test]
fn a_domain_error_and_a_refusal_come_back_by_id() {
    let h = Harness::new();
    let c = h.client();
    let d = c.start(cmd::DOMAIN_ERR, b"bad", soon()).unwrap();
    let r = c.start(cmd::DROP, b"", soon()).unwrap();
    let u = c.start(999, b"", soon()).unwrap();
    assert!(matches!(wait_split(&c, &u, Duration::from_secs(5)), Err(CqError::Refused(_))));
    assert!(matches!(wait_split(&c, &r, Duration::from_secs(5)), Err(CqError::Refused(_))));
    assert!(matches!(wait_split(&c, &d, Duration::from_secs(5)), Err(CqError::Domain(b)) if b == b"bad"));
}

/// Split calls abandoned in every way leave nothing behind in the
/// client: dropped while out, timed out and never collected, answered
/// and never collected, ended by a dropped or lost connection and never
/// collected. Their late replies are discarded; the connection's other
/// calls are not disturbed. The client keeps one entry per live handle,
/// however many calls were given up.
#[test]
fn abandoned_split_calls_are_forgotten() {
    let mut h = Harness::new();
    let c = h.client();
    let short = || MonoNs::after(Duration::from_millis(20));
    for round in 0..6u32 {
        // Out, then abandoned: their replies come later.
        for _ in 0..20 {
            drop(c.start(cmd::LANE_SLOW, &ms(0), soon()).unwrap());
            drop(c.start(cmd::ECHO, b"gone", soon()).unwrap());
        }
        // Timed out on the client's side (the lane is busy for 600 ms,
        // they give up at 270 ms): half collected as `Timeout`, half
        // never collected.
        let busy = c.start(cmd::LANE_SLOW, &ms(600), soon()).unwrap();
        let timed: Vec<SplitCall> = (0..20).map(|_| c.start(cmd::LANE_SLOW, &ms(0), short()).unwrap()).collect();
        // Answered, never collected.
        let answered: Vec<SplitCall> = (0..20).map(|_| c.start(cmd::ECHO, b"never read", soon()).unwrap()).collect();
        assert_eq!(c.split_calls_out(), 41, "one entry per live handle");
        std::thread::sleep(Duration::from_millis(350));
        for t in timed.iter().step_by(2) {
            assert!(matches!(c.try_reply(t), Some(Err(CqError::Timeout))));
        }
        assert_eq!(c.split_calls_out(), 31);
        drop(timed);
        drop(answered);
        assert_eq!(c.split_calls_out(), 1);
        assert_eq!(wait_split(&c, &busy, Duration::from_secs(5)).unwrap(), b"slept");
        assert_eq!(c.split_calls_out(), 0);
        // Ended by the connection's end, never collected: by a drop, or
        // by a lost connection (a server restart).
        let ended: Vec<SplitCall> =
            (0..20).map(|i| c.start(cmd::LANE_SLOW, &ms(if i == 0 { 1000 } else { 0 }), soon()).unwrap()).collect();
        if round % 2 == 0 {
            c.drop_connection("test");
        } else {
            h.restart();
            // The next call reconnects (and finds the old one gone).
            let _ = c.call(cmd::ECHO, b"x", soon());
        }
        assert_eq!(c.split_calls_out(), 20);
        assert!(matches!(c.try_reply(&ended[0]), Some(Err(CqError::Unavailable(_)))));
        drop(ended);
        assert_eq!(c.split_calls_out(), 0);
        // Late replies are discarded; the connection works on.
        assert_eq!(c.call(cmd::LANE_SLOW, &ms(1), soon()).unwrap(), b"slept");
        let next = c.start(cmd::ECHO, b"next", soon()).unwrap();
        assert_eq!(wait_split(&c, &next, Duration::from_secs(5)).unwrap(), b"next");
        assert_eq!(c.split_calls_out(), 0);
    }
}

/// A handle is collected only by its own client on its own thread; a
/// handle dropped on another thread changes nothing there.
#[test]
fn a_split_call_belongs_to_its_client_and_thread() {
    let h = Harness::new();
    let (c, other) = (h.client(), h.client());
    let id = c.start(cmd::ECHO, b"mine", soon()).unwrap();
    assert!(matches!(other.try_reply(&id), Some(Err(CqError::Unavailable(_)))));
    let cr = &c;
    let id = std::thread::scope(|s| {
        s.spawn(move || {
            assert!(matches!(cr.try_reply(&id), Some(Err(CqError::Unavailable(_)))));
            id
        })
        .join()
        .unwrap()
    });
    assert_eq!(wait_split(&c, &id, Duration::from_secs(5)).unwrap(), b"mine");
    let id = c.start(cmd::ECHO, b"x", soon()).unwrap();
    std::thread::scope(|s| {
        s.spawn(move || drop(id));
    });
    assert_eq!(c.split_calls_out(), 1, "dropped elsewhere: still this thread's");
}

/// Many split calls and blocking calls mixed on one connection, against
/// a server restarted now and then: every outcome belongs to its call (a
/// reply carries the call's own body), none is lost or given twice.
#[test]
#[ignore = "stress run, by hand"]
fn mixed_calls_with_restarts() {
    let mut h = Harness::new();
    let c = h.client();
    let mut seed = 0x2545_F491_4F6C_DD1Du64;
    let mut rnd = |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    let mut out: std::collections::HashMap<u64, (SplitCall, Vec<u8>)> = std::collections::HashMap::new();
    let (mut ok, mut unavailable, mut timeouts, mut restarts) = (0u64, 0u64, 0u64, 0u64);
    let end = Instant::now() + Duration::from_secs(20);
    let mut n = 0u32;
    while Instant::now() < end {
        n += 1;
        let body = n.to_le_bytes().to_vec();
        match rnd(10) {
            0..=5 => {
                let cmd = [cmd::ECHO, cmd::DEFERRED][rnd(2) as usize];
                if let Ok(id) = c.start(cmd, &body, MonoNs::after(Duration::from_millis(500))) {
                    out.insert(id.id(), (id, body));
                }
            }
            6 => {
                if let Ok(id) = c.start(cmd::LANE_SLOW, &ms(rnd(5) as u32), MonoNs::after(Duration::from_millis(500))) {
                    out.insert(id.id(), (id, b"slept".to_vec()));
                }
            }
            7 | 8 => match c.call(cmd::ECHO, &body, MonoNs::after(Duration::from_millis(500))) {
                Ok(b) => assert_eq!(b, body),
                Err(CqError::Unavailable(_)) => {}
                Err(e) => panic!("{e}"),
            },
            _ => {
                if rnd(200) == 0 {
                    h.restart();
                    restarts += 1;
                }
            }
        }
        let ids: Vec<u64> = out.keys().copied().collect();
        for id in ids {
            match c.try_reply(&out[&id].0) {
                None => {}
                Some(Ok(b)) => {
                    assert_eq!(b, out.remove(&id).unwrap().1, "reply to {id}");
                    ok += 1;
                }
                Some(Err(CqError::Unavailable(_))) => {
                    out.remove(&id);
                    unavailable += 1;
                }
                Some(Err(CqError::Timeout)) => {
                    out.remove(&id);
                    timeouts += 1;
                }
                Some(Err(e)) => panic!("{id}: {e}"),
            }
        }
    }
    // Everything still out resolves.
    let until = Instant::now() + Duration::from_secs(3);
    while !out.is_empty() && Instant::now() < until {
        out.retain(|_, (id, b)| match c.try_reply(id) {
            None => true,
            Some(Ok(x)) => {
                assert_eq!(&x, b);
                false
            }
            Some(Err(_)) => false,
        });
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(out.is_empty(), "{} calls never resolved", out.len());
    assert_eq!(c.split_calls_out(), 0);
    println!("{n} calls: {ok} split replies, {unavailable} unavailable, {timeouts} timeouts, {restarts} restarts");
}
