//! `CqMux`: many calls in flight on one connection (feature `tokio`).
//!
//!   cargo test -p chibio-cq --features tokio --test mux
#![cfg(feature = "tokio")]

mod common;

use std::sync::Arc;
use std::time::Duration;

use chibio_cq::{ClientOptions, CqError, CqMux, MonoNs, sock};
use common::*;

fn soon() -> MonoNs {
    MonoNs::after(Duration::from_secs(5))
}

fn mux_opts() -> ClientOptions {
    let mut o = opts("rpc-service");
    o.send_buffer = sock::STREAM_BUFFER;
    o
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
}

#[test]
fn many_calls_in_flight() {
    let h = Harness::new();
    rt().block_on(async {
        let m = Arc::new(CqMux::connect(&h.path(), &mux_opts()).await.unwrap());
        let tasks: Vec<_> = (0u32..300)
            .map(|i| {
                let m = m.clone();
                tokio::spawn(async move {
                    let body = i.to_le_bytes();
                    let command = [cmd::ECHO, cmd::DEFERRED, cmd::LANE_SLOW][i as usize % 3];
                    let body: &[u8] = if command == cmd::LANE_SLOW { &[0, 0, 0, 0] } else { &body };
                    (command, i, m.call(command, body, soon()).await)
                })
            })
            .collect();
        for t in tasks {
            let (command, i, r) = t.await.unwrap();
            let r = r.unwrap();
            if command == cmd::LANE_SLOW {
                assert_eq!(r, b"slept");
            } else {
                assert_eq!(r, i.to_le_bytes());
            }
        }
        assert_eq!(m.instance_id(), Some(h.server().instance_id()));
        assert!(matches!(m.call(cmd::DOMAIN_ERR, b"e", soon()).await, Err(CqError::Domain(_))));
        m.send_oneway(cmd::RECORD, b"one-way").unwrap();
    });
    h.svc.wait_records(1, Duration::from_secs(5));
    assert_eq!(h.server().stats().accepted, 1);
}

#[test]
fn full_reply_buffer_fails_every_waiter_as_unavailable() {
    let h = Harness::with(|b, _| b.reply_buffer(4096));
    rt().block_on(async {
        let m = Arc::new(CqMux::connect(&h.path(), &mux_opts()).await.unwrap());
        m.call(cmd::ECHO, b"", soon()).await.unwrap();
        let stall = h.stall();
        let tasks: Vec<_> = (0..20)
            .map(|_| {
                let m = m.clone();
                tokio::spawn(async move { m.call(cmd::BIG_REPLY, &ms(chibio_cq::wire::MAX_REPLY_BODY as u32), soon()).await })
            })
            .collect();
        // Let every task send; the server is held, so no reply comes yet.
        tokio::time::sleep(Duration::from_millis(50)).await;
        h.svc.release();
        stall.join().unwrap();
        // Block this (only) runtime thread, so the reader can't make room,
        // until the server has given up on the connection.
        h.wait_connections(0);
        let mut ok = 0;
        let mut unavailable = 0;
        for t in tasks {
            match t.await.unwrap() {
                Ok(_) => ok += 1,
                Err(CqError::Unavailable(_)) => unavailable += 1,
                Err(e) => panic!("{e}"),
            }
        }
        assert!(ok < 20 && unavailable > 0, "ok {ok}, unavailable {unavailable}");
        assert!(m.is_closed());
        assert!(matches!(m.call(cmd::ECHO, b"", soon()).await, Err(CqError::Unavailable(_))));
    });
}

#[test]
fn timeout_and_late_reply() {
    let h = Harness::new();
    rt().block_on(async {
        let m = CqMux::connect(&h.path(), &mux_opts()).await.unwrap();
        let r = m.call(cmd::LANE_SLOW, &ms(400), MonoNs::after(Duration::from_millis(10))).await;
        assert!(matches!(r, Err(CqError::Timeout)), "{r:?}");
        assert_eq!(m.call(cmd::LANE_SLOW, &ms(0), soon()).await.unwrap(), b"slept");
        assert!(!m.is_closed());
    });
}

#[test]
fn hello_mismatch_closes_the_mux() {
    let h = Harness::new();
    rt().block_on(async {
        let m = CqMux::connect(&h.path(), &ClientOptions::new(SERVICE, "old", "v0")).await.unwrap();
        match m.call(cmd::ECHO, b"", soon()).await {
            Err(CqError::Unavailable(why)) => assert!(why.contains("v0"), "{why}"),
            other => panic!("{other:?}"),
        }
        assert!(m.is_closed());
    });
}
