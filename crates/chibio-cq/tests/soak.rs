//! fd-leak soak: connections opened and closed in every way for a while,
//! then the process must hold as many fds as before.
//!
//!   CQ_SOAK_SECS=3600 cargo test -p chibio-cq --release --test soak -- --ignored --nocapture

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use chibio_cq::wire::MsgKind;
use chibio_cq::{ClientOptions, CqClient, CqListen, MonoNs, sock};
use common::*;

fn open_fds() -> usize {
    std::fs::read_dir("/proc/self/fd").unwrap().count()
}

fn fd_list() -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| format!("{} -> {:?}", e.file_name().to_string_lossy(), std::fs::read_link(e.path()).ok()))
        .collect();
    v.sort();
    v
}

#[test]
#[ignore = "soak; CQ_SOAK_SECS (default 60)"]
fn no_fd_leak() {
    let secs: u64 = std::env::var("CQ_SOAK_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(60);
    let h = Harness::new();
    let soon = || MonoNs::after(Duration::from_secs(5));
    // Warm up: lazily created runtime state shouldn't count as a leak.
    h.client().call(cmd::ECHO, b"", soon()).unwrap();
    h.wait_connections(0);
    let before = open_fds();
    let before_list = fd_list();
    let shared = Arc::new(h.client());
    let end = Instant::now() + Duration::from_secs(secs);
    let mut rounds = 0u64;
    while Instant::now() < end {
        // Short-lived threads on a shared client (connection per thread).
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let c = shared.clone();
                std::thread::spawn(move || {
                    for _ in 0..5 {
                        c.call([cmd::ECHO, cmd::DEFERRED, cmd::LANE_SLOW][i % 3], &ms(0), soon()).unwrap();
                    }
                    let _ = c.send_oneway(cmd::RECORD, b"x");
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        // A client dropped on its own thread.
        let c = h.client();
        c.call(cmd::ECHO, b"", soon()).unwrap();
        drop(c);
        // A timed-out call with its late reply still on the way.
        let _ = shared.call(cmd::LANE_SLOW, &ms(5), MonoNs::now());
        // Hello mismatch.
        let bad = CqClient::new(h.path(), ClientOptions::new(SERVICE, "bad", "v0"));
        let _ = bad.call(cmd::ECHO, b"", soon());
        // A subscription, with and without items.
        let l = CqListen::connect(&h.path(), &opts("l"), cmd::LISTEN, b"").unwrap();
        drop(l);
        // A raw connection that sends and slams the door.
        let raw = Raw::connect(&h.path(), sock::CALL_BUFFER);
        let _ = raw.send(MsgKind::Request, cmd::MUTATE, 1, 0, b"r");
        drop(raw);
        h.svc.sinks.lock().unwrap().retain(|s| !s.is_closed());
        h.svc.clear_records();
        rounds += 1;
    }
    drop(shared);
    h.wait_connections(0);
    // A sink keeps its connection's fd open until it is dropped.
    h.svc.sinks.lock().unwrap().clear();
    // Late replies on the lane may still hold a connection briefly.
    wait_until(Duration::from_secs(5), || open_fds() <= before, || format!("{:?} now, {before_list:?} before", fd_list()));
    let st = h.server().stats();
    println!("{rounds} rounds, {} connections accepted, fds {before} -> {}", st.accepted, open_fds());
}
