//! Subscriptions: a `listen` command, then stream items (design.md 3.7).

mod common;

use std::time::Duration;

use chibio_cq::{CqError, CqListen, StreamError};
use common::*;

fn wait_sink(h: &Harness) -> chibio_cq::StreamSink {
    wait_until(Duration::from_secs(5), || !h.svc.sinks.lock().unwrap().is_empty(), || "no subscription".into());
    h.svc.sinks.lock().unwrap()[0].clone()
}

#[test]
fn listen_streams_items_in_order_until_closed() {
    let h = Harness::new();
    let mut l = CqListen::connect(&h.path(), &opts("web-live"), cmd::LISTEN, b"from 0").unwrap();
    let sink = wait_sink(&h);
    for i in 0u32..100 {
        sink.push(&i.to_le_bytes()).unwrap();
    }
    for i in 0u32..100 {
        assert_eq!(l.next(Duration::from_secs(5)).unwrap().unwrap(), i.to_le_bytes());
    }
    assert_eq!(l.instance_id(), Some(h.server().instance_id()));
    assert_eq!(l.next(Duration::from_millis(20)).unwrap(), None);
    assert_eq!(sink.push(&[0; chibio_cq::MAX_REPLY_BODY + 1]), Err(StreamError::TooLarge));
    sink.close();
    assert!(matches!(l.next(Duration::from_secs(5)), Err(CqError::Unavailable(_))));
    h.wait_connections(0);
}

#[test]
fn slow_listener_is_disconnected() {
    let h = Harness::with(|b, _| b.stream_buffer(16 * 1024));
    let mut l = CqListen::connect(&h.path(), &opts("slow-web"), cmd::LISTEN, b"").unwrap();
    let sink = wait_sink(&h);
    let item = vec![3u8; chibio_cq::MAX_REPLY_BODY];
    let mut pushed = 0;
    let err = loop {
        match sink.push(&item) {
            Ok(()) => pushed += 1,
            Err(e) => break e,
        }
        assert!(pushed < 1000, "the stream buffer never filled");
    };
    assert_eq!(err, StreamError::Closed);
    assert!(sink.is_closed());
    // The listener gets what was queued, then the end.
    let mut got = 0;
    loop {
        match l.next(Duration::from_secs(5)) {
            Ok(Some(b)) => {
                assert_eq!(b, item);
                got += 1;
            }
            Ok(None) => panic!("no end of stream"),
            Err(CqError::Unavailable(_)) => break,
            Err(e) => panic!("{e}"),
        }
    }
    assert_eq!(got, pushed);
    h.wait_connections(0);
}

#[test]
fn a_listener_that_goes_away_closes_the_sink() {
    let h = Harness::new();
    let l = CqListen::connect(&h.path(), &opts("gone"), cmd::LISTEN, b"").unwrap();
    let sink = wait_sink(&h);
    sink.push(b"one").unwrap();
    drop(l);
    h.wait_connections(0);
    assert!(sink.is_closed());
    assert_eq!(sink.push(b"two"), Err(StreamError::Closed));
}
