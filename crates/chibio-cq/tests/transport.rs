//! The transport over real sockets (proposal section 11, WP1 tests).

mod common;

use std::os::fd::AsFd;
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use chibio_cq::sock;
use chibio_cq::wire::{MsgKind, Status};
use chibio_cq::{
    ClientOptions, CqClient, CqError, MAX_REPLY_BODY, MAX_REQUEST_BODY, MonoNs, NotDelivered, RefuseReason, Server,
};
use common::*;

fn soon() -> MonoNs {
    MonoNs::after(Duration::from_secs(5))
}

fn refused(r: Result<Vec<u8>, CqError>) -> RefuseReason {
    match r {
        Err(CqError::Refused(f)) => f.reason,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn round_trips() {
    let h = Harness::new();
    let c = h.client();
    assert_eq!(c.call(cmd::ECHO, b"hello", soon()).unwrap(), b"hello");
    assert_eq!(c.call(cmd::ECHO, b"", soon()).unwrap(), b"");
    assert!(matches!(c.call(cmd::DOMAIN_ERR, b"bad", soon()), Err(CqError::Domain(b)) if b == b"bad"));
    assert_eq!(c.call(cmd::DEFERRED, b"later", soon()).unwrap(), b"later");
    assert_eq!(c.call(cmd::LANE_SLOW, &ms(0), soon()).unwrap(), b"slept");
    assert_eq!(refused(c.call(999, b"", soon())), RefuseReason::UnknownCommand);
    assert_eq!(refused(c.call(cmd::DROP, b"", soon())), RefuseReason::Dropped);
    assert_eq!(refused(c.call(cmd::PANIC, b"", soon())), RefuseReason::Dropped);
    // A call for a one-way method.
    assert_eq!(refused(c.call(cmd::RECORD, b"", soon())), RefuseReason::ProtocolError);
    // The connection survived all of it.
    assert_eq!(c.call(cmd::ECHO, b"again", soon()).unwrap(), b"again");
    assert_eq!(h.server().stats().accepted, 1);
    assert_eq!(c.instance_id(), Some(h.server().instance_id()));
}

#[test]
fn socket_files_have_restricted_modes_and_are_removed() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sub/test.sock");
    let s = Server::builder(SERVICE, VERSION).listener(&path).start(TestService::new()).unwrap();
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&path), 0o600);
    assert_eq!(mode(path.parent().unwrap()), 0o700);
    // Another instance is refused while the first serves.
    let e = Server::builder(SERVICE, VERSION).listener(&path).start(TestService::new()).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::AddrInUse);
    s.shutdown();
    assert!(!path.exists());
}

#[test]
fn stale_socket_file_is_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.sock");
    // A socket file nobody serves.
    drop(sock::bind(&path).unwrap());
    assert!(path.exists());
    let s = Server::builder(SERVICE, VERSION).listener(&path).start(TestService::new()).unwrap();
    let c = CqClient::new(&path, opts("c"));
    assert_eq!(c.call(cmd::ECHO, b"x", soon()).unwrap(), b"x");
    drop(s);
    // Never removes what isn't a socket.
    std::fs::write(&path, b"data").unwrap();
    let e = Server::builder(SERVICE, VERSION).listener(&path).start(TestService::new()).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists);
}

#[test]
fn maximum_size_messages_and_too_large() {
    let h = Harness::new();
    let c = h.client();
    let big = vec![0x5a; MAX_REQUEST_BODY];
    assert_eq!(c.call(cmd::ECHO, &big, soon()).unwrap(), big);
    assert_eq!(c.call(cmd::BIG_REPLY, &ms(MAX_REPLY_BODY as u32), soon()).unwrap().len(), MAX_REPLY_BODY);
    // One byte more: the request isn't sent; the reply drops the
    // connection (the next call reconnects).
    let too_big = vec![0; MAX_REQUEST_BODY + 1];
    assert!(matches!(c.call(cmd::ECHO, &too_big, soon()), Err(CqError::NotDelivered(NotDelivered::TooLarge))));
    assert!(matches!(c.send_oneway(cmd::RECORD, &too_big), Err(CqError::NotDelivered(NotDelivered::TooLarge))));
    assert_eq!(h.server().stats().accepted, 1);
    assert!(matches!(c.call(cmd::BIG_REPLY, &ms(MAX_REPLY_BODY as u32 + 1), soon()), Err(CqError::Unavailable(_))));
    assert_eq!(c.call(cmd::ECHO, b"ok", soon()).unwrap(), b"ok");
    assert_eq!(h.server().stats().accepted, 2);
}

#[test]
fn full_buffer_on_request_is_not_delivered_and_keeps_the_connection() {
    let h = Harness::new();
    let mut o = opts("small");
    o.send_buffer = 4096; // the kernel's minimum is about this
    let c = CqClient::new(h.path(), o);
    assert_eq!(c.call(cmd::ECHO, b"x", soon()).unwrap(), b"x");
    let stall = h.stall();
    let body = vec![1u8; 1024];
    let mut sent = 0;
    let busy = loop {
        match c.send_oneway(cmd::RECORD, &body) {
            Ok(()) => sent += 1,
            Err(e) => break e,
        }
        assert!(sent < 10_000, "the send buffer never filled");
    };
    assert!(matches!(busy, CqError::NotDelivered(NotDelivered::Busy)), "{busy:?}");
    assert!(matches!(c.call(cmd::ECHO, b"y", soon()), Err(CqError::NotDelivered(NotDelivered::Busy))));
    h.svc.release();
    stall.join().unwrap();
    h.svc.wait_records(sent, Duration::from_secs(5));
    assert_eq!(c.call(cmd::ECHO, b"z", soon()).unwrap(), b"z");
    // Same connection all along (plus the stall helper's).
    assert_eq!(h.server().stats().accepted, 2);
}

#[test]
fn full_buffer_on_reply_closes_the_connection() {
    let h = Harness::with(|b, _| b.reply_buffer(4096));
    let mut raw = Raw::connect(&h.path(), sock::CALL_BUFFER);
    // Replies of MAX_MESSAGE (4 KiB) that nobody reads: the server's small send buffer
    // fills after a few, and it closes the connection. The server is held
    // until all requests are queued, and we read only after it closed:
    // reading earlier would make room.
    let stall = h.stall();
    for id in 1..=20 {
        raw.send(MsgKind::Request, cmd::BIG_REPLY, id, 0, &ms(chibio_cq::MAX_REPLY_BODY as u32)).unwrap();
    }
    h.svc.release();
    stall.join().unwrap();
    h.wait_connections(0);
    let mut replies = 0;
    loop {
        match raw.recv_reply(Duration::from_secs(5)) {
            RawRecv::Msg(h, _) => {
                assert_eq!(h.status, Status::Ok);
                replies += 1;
            }
            RawRecv::Eof => break,
            RawRecv::Timeout => panic!("the server didn't close the connection after {replies} replies"),
        }
    }
    assert!((1..20).contains(&replies), "{replies} replies");
    h.wait_connections(0);
}

#[test]
fn expired_mutate_is_not_dispatched() {
    let h = Harness::new();
    let c = Arc::new(h.client());
    c.call(cmd::ECHO, b"", soon()).unwrap();
    let stall = h.stall();
    let c2 = c.clone();
    let t = std::thread::spawn(move || c2.call(cmd::MUTATE, b"on", MonoNs::after(Duration::from_millis(50))));
    std::thread::sleep(Duration::from_millis(100));
    h.svc.release();
    stall.join().unwrap();
    assert_eq!(refused(t.join().unwrap()), RefuseReason::Expired);
    assert!(h.svc.records().is_empty());
    // Already expired when sent.
    assert_eq!(refused(c.call(cmd::MUTATE, b"on", MonoNs::now().saturating_sub(Duration::from_millis(1)))), RefuseReason::Expired);
    assert!(h.svc.records().is_empty());
}

#[test]
fn safety_is_never_dropped() {
    let h = Harness::new();
    let c = Arc::new(h.client());
    c.call(cmd::ECHO, b"", soon()).unwrap();
    let stall = h.stall();
    let c2 = c.clone();
    let t = std::thread::spawn(move || c2.call(cmd::SAFETY_OFF, b"off", MonoNs::after(Duration::from_millis(20))));
    // The caller gives up (deadline + grace) while the server is stalled.
    assert!(matches!(t.join().unwrap(), Err(CqError::Timeout)));
    h.svc.release();
    stall.join().unwrap();
    let r = h.svc.wait_records(1, Duration::from_secs(5));
    assert_eq!(r, vec![(cmd::SAFETY_OFF, b"off".to_vec())]);
    // A late reply is discarded: the next call gets its own answer.
    assert_eq!(c.call(cmd::ECHO, b"next", soon()).unwrap(), b"next");
}

#[test]
fn order_per_connection() {
    let h = Harness::new();
    let c = h.client();
    for i in 0u32..300 {
        if i % 10 == 9 {
            c.call(cmd::MUTATE, &i.to_le_bytes(), soon()).unwrap();
        } else {
            loop {
                match c.send_oneway(cmd::RECORD, &i.to_le_bytes()) {
                    Ok(()) => break,
                    Err(CqError::NotDelivered(NotDelivered::Busy)) => std::thread::yield_now(),
                    Err(e) => panic!("{e}"),
                }
            }
        }
    }
    let r = h.svc.wait_records(300, Duration::from_secs(5));
    let seq: Vec<u32> = r.iter().map(|(_, b)| u32::from_le_bytes(b[..4].try_into().unwrap())).collect();
    assert_eq!(seq, (0..300).collect::<Vec<_>>());
}

#[test]
fn one_flooding_client_does_not_starve_another() {
    let h = Harness::new();
    let mut o = opts("flood");
    o.send_buffer = sock::STREAM_BUFFER;
    let flood = CqClient::new(h.path(), o);
    let other = Arc::new(h.client());
    flood.call(cmd::ECHO, b"", soon()).unwrap();
    other.call(cmd::ECHO, b"", soon()).unwrap();
    let stall = h.stall();
    let mut sent = 0u32;
    while sent < 400 && flood.send_oneway(cmd::RECORD, &sent.to_le_bytes()).is_ok() {
        sent += 1;
    }
    assert!(sent >= 100, "only {sent} queued");
    let o2 = other.clone();
    let t = std::thread::spawn(move || o2.call(cmd::COUNT_RECORDS, b"", soon()));
    std::thread::sleep(Duration::from_millis(50));
    h.svc.release();
    stall.join().unwrap();
    t.join().unwrap().unwrap();
    let r = h.svc.wait_records(sent as usize + 1, Duration::from_secs(5));
    let seen = r.iter().find(|(c, _)| *c == cmd::COUNT_RECORDS).map(|(_, b)| u32::from_le_bytes(b[..4].try_into().unwrap())).unwrap();
    // Round-robin with 16 per round: the other client is served within a
    // few rounds, long before the flood is through.
    assert!(seen <= 64, "the other client waited for {seen} of {sent} flood messages");
}

#[test]
fn hello_mismatch_is_refused_and_closed() {
    let h = Harness::new();
    let wrong_version = CqClient::new(h.path(), ClientOptions::new(SERVICE, "old", "v0"));
    match wrong_version.call(cmd::ECHO, b"", soon()) {
        Err(CqError::Refused(f)) => {
            assert_eq!(f.reason, RefuseReason::ProtocolError);
            assert!(f.detail.contains("v0"), "{}", f.detail);
        }
        other => panic!("{other:?}"),
    }
    let wrong_service = CqClient::new(h.path(), ClientOptions::new("hal", "lost", VERSION));
    assert_eq!(refused(wrong_service.call(cmd::ECHO, b"", soon())), RefuseReason::ProtocolError);
    h.wait_connections(0);
    // A first message that isn't a hello: closed without dispatching.
    let fd = sock::connect(&h.path(), Duration::from_secs(1), 65536).unwrap();
    let mut raw = Raw::from_fd(fd);
    raw.send(MsgKind::Request, cmd::MUTATE, 1, 0, b"x").unwrap();
    assert!(matches!(raw.recv(Duration::from_secs(5)), RawRecv::Eof));
    assert!(h.svc.records().is_empty());
}

#[test]
fn server_death_is_seen_at_once() {
    let mut h = Harness::new();
    let c = Arc::new(h.client());
    c.call(cmd::ECHO, b"", soon()).unwrap();
    let c2 = c.clone();
    let t = std::thread::spawn(move || {
        let start = Instant::now();
        (c2.call(cmd::LANE_SLOW, &ms(1000), MonoNs::after(Duration::from_secs(10))), start.elapsed())
    });
    std::thread::sleep(Duration::from_millis(100));
    // Shutting down closes the connections first, then waits for the lane.
    h.server.take().unwrap().shutdown();
    let (r, took) = t.join().unwrap();
    assert!(matches!(r, Err(CqError::Unavailable(_))), "{r:?}");
    assert!(took < Duration::from_millis(900), "took {took:?}");
}

#[test]
fn client_death_closes_the_connection() {
    let h = Harness::new();
    let path = h.path();
    std::thread::spawn(move || {
        let c = CqClient::new(path, opts("short-lived"));
        c.call(cmd::ECHO, b"", soon()).unwrap();
        // the client lives on; the thread ends
        std::mem::forget(c);
    })
    .join()
    .unwrap();
    h.wait_connections(0);
}

#[test]
fn thread_exit_closes_its_connection_and_others_keep_theirs() {
    let h = Harness::new();
    let c = Arc::new(h.client());
    c.call(cmd::ECHO, b"main", soon()).unwrap();
    let c2 = c.clone();
    std::thread::spawn(move || {
        c2.call(cmd::ECHO, b"thread", soon()).unwrap();
    })
    .join()
    .unwrap();
    h.wait_connections(1);
    assert_eq!(c.call(cmd::ECHO, b"still", soon()).unwrap(), b"still");
    assert_eq!(h.server().stats().accepted, 2);
    // A new thread gets a new connection, and no stale reply.
    let c3 = c.clone();
    std::thread::spawn(move || assert_eq!(c3.call(cmd::ECHO, b"new", soon()).unwrap(), b"new")).join().unwrap();
    assert_eq!(h.server().stats().accepted, 3);
}

#[test]
fn reconnect_after_server_restart_with_new_instance_id() {
    let mut h = Harness::new();
    let c = h.client();
    c.call(cmd::ECHO, b"", soon()).unwrap();
    let first = c.instance_id().unwrap();
    h.restart();
    // The dead connection failed the send: nothing was delivered, so the
    // client reconnected and sent again.
    assert_eq!(c.call(cmd::ECHO, b"after", soon()).unwrap(), b"after");
    let second = c.instance_id().unwrap();
    assert_ne!(first, second);
    assert_eq!(second, h.server().instance_id());
}

#[test]
fn unavailable_while_the_server_is_down() {
    let mut h = Harness::new();
    let c = h.client();
    c.call(cmd::ECHO, b"", soon()).unwrap();
    h.server.take().unwrap().shutdown();
    assert!(matches!(c.call(cmd::ECHO, b"", soon()), Err(CqError::Unavailable(_))));
    assert!(matches!(c.send_oneway(cmd::RECORD, b""), Err(CqError::Unavailable(_))));
}

#[test]
fn draining_requests_of_a_client_that_went_away() {
    let h = Harness::new();
    // The server is busy; a client sends and exits before it is read.
    let stall = h.stall();
    let path = h.path();
    std::thread::spawn(move || {
        let c = CqClient::new(path, opts("fire-and-forget"));
        for i in 0u8..5 {
            c.send_oneway(cmd::RECORD, &[i]).unwrap();
        }
    })
    .join()
    .unwrap();
    // And a raw client that sends and closes at once.
    let raw = Raw::connect(&h.path(), sock::CALL_BUFFER);
    raw.send(MsgKind::Request, cmd::MUTATE, 1, 0, b"last").unwrap();
    drop(raw);
    h.svc.release();
    stall.join().unwrap();
    let r = h.svc.wait_records(6, Duration::from_secs(5));
    let bodies: Vec<Vec<u8>> = r.into_iter().map(|(_, b)| b).collect();
    for i in 0u8..5 {
        assert!(bodies.contains(&vec![i]));
    }
    assert!(bodies.contains(&b"last".to_vec()));
    h.wait_connections(0);
}

#[test]
fn switch_off_from_a_new_thread_to_a_stalled_server() {
    let h = Harness::new();
    let stall = h.stall();
    let c = Arc::new(h.client());
    let c2 = c.clone();
    let r = std::thread::spawn(move || c2.call_safety(cmd::SAFETY_OFF, b"all off", MonoNs::after(Duration::from_millis(50))))
        .join()
        .unwrap();
    // The caller timed out and its thread ended: the request still waits in
    // the socket buffer.
    assert!(matches!(r, Err(CqError::Timeout)), "{r:?}");
    assert!(h.svc.records().is_empty());
    h.svc.release();
    stall.join().unwrap();
    assert_eq!(h.svc.wait_records(1, Duration::from_secs(5)), vec![(cmd::SAFETY_OFF, b"all off".to_vec())]);
    h.wait_connections(0);
}

#[test]
fn late_reply_is_discarded_by_id() {
    let h = Harness::new();
    let c = h.client();
    let r = c.call(cmd::LANE_SLOW, &ms(400), MonoNs::after(Duration::from_millis(10)));
    assert!(matches!(r, Err(CqError::Timeout)), "{r:?}");
    // The late "slept" arrives while this call waits; it is skipped.
    assert_eq!(c.call(cmd::DEFERRED, b"mine", soon()).unwrap(), b"mine");
    assert_eq!(h.server().stats().accepted, 1);
}

#[test]
fn hundred_connections() {
    let h = Harness::new();
    let c = Arc::new(h.client());
    let barrier = Arc::new(Barrier::new(101));
    let threads: Vec<_> = (0..100u32)
        .map(|i| {
            let c = c.clone();
            let b = barrier.clone();
            std::thread::spawn(move || {
                for j in 0..20u32 {
                    let body = [i.to_le_bytes(), j.to_le_bytes()].concat();
                    assert_eq!(c.call(cmd::ECHO, &body, soon()).unwrap(), body);
                }
                b.wait(); // all connections open at once
                b.wait();
            })
        })
        .collect();
    barrier.wait();
    assert_eq!(h.server().stats().connections, 100);
    barrier.wait();
    for t in threads {
        t.join().unwrap();
    }
    h.wait_connections(0);
}

#[test]
fn slow_inline_handler_is_reported_and_the_other_listener_keeps_working() {
    let h = Harness::with(|b, dir| b.ext_listener(dir.join("test.ext.sock")));
    let c = h.client();
    assert_eq!(c.call(cmd::SLOW_INLINE, b"s", soon()).unwrap(), b"s");
    // Counted after the handler returns, i.e. after its reply was sent.
    wait_until(Duration::from_secs(5), || h.server().stats().slow_handlers == 1, || format!("{:?}", h.server().stats()));
    // The stack's dispatcher is blocked; the external one still answers.
    let stall = h.stall();
    let ext = CqClient::new(h.ext_path(), opts("ext"));
    let start = Instant::now();
    assert_eq!(ext.call(cmd::ECHO, b"ext", soon()).unwrap(), b"ext");
    assert!(start.elapsed() < Duration::from_secs(1));
    let blocked = c.call(cmd::ECHO, b"", MonoNs::after(Duration::from_millis(10)));
    assert!(matches!(blocked, Err(CqError::Timeout)), "{blocked:?}");
    h.svc.release();
    stall.join().unwrap();
    wait_until(Duration::from_secs(5), || h.server().stats().slow_handlers == 2, || format!("{:?}", h.server().stats()));
}

#[test]
fn more_than_ten_messages_queue_on_a_connected_pair() {
    let h = Harness::new();
    let c = h.client();
    c.call(cmd::ECHO, b"", soon()).unwrap();
    let stall = h.stall();
    // net.unix.max_dgram_qlen (10) doesn't apply to a connected pair.
    for i in 0u8..50 {
        c.send_oneway(cmd::RECORD, &[i]).unwrap();
    }
    h.svc.release();
    stall.join().unwrap();
    h.svc.wait_records(50, Duration::from_secs(5));
}

#[test]
fn send_buffer_force_falls_back_without_root() {
    // SAFETY: geteuid has no preconditions.
    let root = unsafe { libc::geteuid() } == 0;
    let h = Harness::new();
    let fd = sock::connect(&h.path(), Duration::from_secs(1), 4096).unwrap();
    let forced = sock::set_send_buffer(fd.as_fd(), 1 << 20).unwrap();
    assert_eq!(forced, root);
    // The kernel doubles the value; without force it caps at wmem_max.
    let got = sock::send_buffer(fd.as_fd()).unwrap();
    assert!(got >= 4096, "{got}");
    if root {
        assert_eq!(got, 2 << 20);
    }
}

#[test]
fn lanes_are_fifo_and_drop_expired_mutates_at_their_turn() {
    let h = Harness::new();
    let mut raw = Raw::connect(&h.path(), sock::CALL_BUFFER);
    let far = MonoNs::after(Duration::from_secs(10)).as_nanos();
    let near = MonoNs::after(Duration::from_millis(50)).as_nanos();
    // The lane is busy for 200 ms; the second request expires meanwhile.
    raw.send(MsgKind::Request, cmd::LANE_SLOW, 1, far, &ms(200)).unwrap();
    raw.send(MsgKind::Request, cmd::LANE_RECORD, 2, near, b"expired").unwrap();
    for id in 3..=8u64 {
        raw.send(MsgKind::Request, cmd::LANE_RECORD, id, far, &id.to_le_bytes()).unwrap();
    }
    let mut got = Vec::new();
    for _ in 1..=8 {
        match raw.recv_reply(Duration::from_secs(5)) {
            RawRecv::Msg(h, _) => got.push((h.request_id, h.status)),
            other => panic!("{other:?}"),
        }
    }
    let ids: Vec<u64> = got.iter().map(|g| g.0).collect();
    assert_eq!(ids, (1..=8).collect::<Vec<_>>());
    assert_eq!(got[1].1, Status::Refused);
    assert!(got.iter().enumerate().all(|(i, g)| i == 1 || g.1 == Status::Ok));
    let rec: Vec<Vec<u8>> = h.svc.records().into_iter().map(|(_, b)| b).collect();
    assert_eq!(rec, (3..=8u64).map(|i| i.to_le_bytes().to_vec()).collect::<Vec<_>>());
}

#[test]
fn deferred_replies_come_from_another_thread() {
    let h = Harness::new();
    let c = h.client();
    for i in 0u32..100 {
        assert_eq!(c.call(cmd::DEFERRED, &i.to_le_bytes(), soon()).unwrap(), i.to_le_bytes());
    }
}
