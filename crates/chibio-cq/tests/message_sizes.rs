//! Phase B's wire types (`chibio_api::stream`): MessagePack round trips,
//! the splitting of lists into messages, and a check that normal messages
//! fit `MAX_MESSAGE` (4 KiB, header included). There are no worst-case
//! bounds per message: a message that doesn't fit fails at the sender.

use std::collections::BTreeMap;

use chibio_api::clock::EpochMs;
use chibio_api::ids::{DeviceId, ExperimentId, Slot};
use chibio_api::limits::{MAX_EVENT_TEXT, MAX_MESSAGE};
use chibio_api::stream::{
    CheckpointArgs, CheckpointItem, ClearPattern, DataloggerLiveness, DeviceStart, Entry, EventBatch, EventRecord, HistoryItem, KeyKind,
    ListenRequest, Meta, PlainValue, Record, StreamItem, ValueBatch,
};
use chibio_api::vars::{Owner, Value, VarKind, VarName, VarRole, VarType};
use chibio_cq::batch::{self, ITEM_BUDGET, ONE_ARG_WRAPPER, REQUEST_BUDGET};
use chibio_cq::wire::{REPLY_HEADER, REQUEST_HEADER};
use chibio_cq::{decode, encode};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

fn round_trip<T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug>(v: &T) {
    let b = encode(v).unwrap();
    assert_eq!(&decode::<T>(&b).unwrap(), v);
}

/// A one-way request with one argument whose name has the longest length
/// [`ONE_ARG_WRAPPER`] allows (31 bytes).
#[derive(Serialize)]
struct OneArg<T> {
    an_argument_named_31_bytes_long: T,
}

fn request_size<T: Serialize>(arg: T) -> usize {
    REQUEST_HEADER + encode(&OneArg { an_argument_named_31_bytes_long: arg }).unwrap().len()
}

fn item_size(item: &StreamItem) -> usize {
    REPLY_HEADER + encode(item).unwrap().len()
}

fn device(n: usize) -> DeviceId {
    DeviceId::new(format!("{n:0>20}")).unwrap()
}

/// A large entry: a long key, a 1 KB value and full metadata.
fn big_entry() -> Entry {
    let m = Meta {
        kind: KeyKind::Output { persist: false },
        ty: Some(VarType::String),
        direction: Some(VarKind::Bidirectional),
        owner: Some(Owner::Script("o".repeat(32))),
        controlled_by: Some("c".repeat(32)),
        role: Some(VarRole::TemperatureSetpoint),
        record: true,
        unit: Some("u".repeat(16)),
        description: Some("d".repeat(200)),
        label: Some("l".repeat(32)),
        group: Some("g".repeat(32)),
        plot: Some("p".repeat(32)),
        range: Some([f64::MIN, f64::MAX]),
        min: Some(f64::MIN),
        max: Some(f64::MAX),
        step: Some(0.1),
        precision: Some(u32::MAX),
        choices: Vec::new(),
        advanced: true,
        overview: true,
    };
    Entry { key: format!("var/{}", "k".repeat(60)), value: Some(PlainValue::String("v".repeat(1000))), meta: Some(m), stamp: u64::MAX, experiment: Some(ExperimentId::from_bits(u64::MAX)) }
}

/// A script error with a text cut to `MAX_EVENT_TEXT`.
fn big_event() -> EventRecord {
    EventRecord {
        source: "s".repeat(32),
        event: "device_unavailable".to_string(),
        data: serde_json::json!({
            "script": "a".repeat(32),
            "handler": "h".repeat(32),
            "error": "e".repeat(MAX_EVENT_TEXT),
        }),
        transactional: true,
        stamp: u64::MAX,
        experiment: Some(ExperimentId::from_bits(u64::MAX)),
    }
}

fn big_record() -> Record {
    let e = big_event();
    Record {
        seq: Some(u64::MAX),
        source: e.source,
        event: e.event,
        data: e.data,
        t_exp: Some(f64::MAX),
        t_real: Some(EpochMs(i64::MAX)),
        slot: Some(Slot::M7),
        experiment: e.experiment,
    }
}

fn var() -> VarName {
    VarName::new(format!("hw.{}.{}", "a".repeat(32), "b".repeat(32))).unwrap()
}

#[test]
fn encoded_len_matches_the_codec() {
    let mut values = vec![PlainValue::Bool(true), PlainValue::Float(0.1), PlainValue::Float(f64::NAN)];
    for i in [
        0,
        -1,
        -32,
        -33,
        -128,
        -129,
        -32768,
        -32769,
        i64::from(i32::MIN),
        i64::from(i32::MIN) - 1,
        i64::MIN,
        127,
        128,
        255,
        256,
        65535,
        65536,
        u32::MAX as i64,
        u32::MAX as i64 + 1,
        i64::MAX,
    ] {
        values.push(PlainValue::Int(i));
    }
    for n in [0, 31, 32, 255, 256, 65535, 65536] {
        values.push(PlainValue::String("x".repeat(n)));
    }
    for n in [0, 15, 16, 65536] {
        values.push(PlainValue::Array(vec![PlainValue::Int(1); n]));
        values.push(PlainValue::Map((0..n).map(|i| (i.to_string(), PlainValue::Bool(false))).collect()));
    }
    values
        .push(PlainValue::Map([("a".to_string(), PlainValue::Array(vec![PlainValue::String("é".into()), PlainValue::Float(1.0)]))].into()));
    for v in values {
        assert_eq!(v.encoded_len(), encode(&v).unwrap().len(), "{v}");
    }
}

#[test]
fn round_trips() {
    let mut m = Meta::new(KeyKind::Input { persist: true });
    m.choices = vec![Value::String("a".into()), Value::Int(2)];
    m.owner = Some(Owner::None);
    for kind in [
        KeyKind::Input { persist: false },
        KeyKind::Output { persist: true },
        KeyKind::Persist,
        KeyKind::State,
        KeyKind::Run,
        KeyKind::Status,
    ] {
        round_trip(&Meta::new(kind));
    }
    let entries = vec![
        big_entry(),
        Entry { key: "var/a.b".into(), value: Some(PlainValue::Float(2.0)), meta: Some(m), stamp: 1, experiment: None },
        Entry::set("var/a.i", 3i64),
        Entry::set("var/a.f", f64::INFINITY),
        Entry::set("script/a/hist", PlainValue::Array(vec![PlainValue::Map([("t".to_string(), PlainValue::Float(-0.5))].into())])),
        Entry::null("status/paused"),
    ];
    round_trip(&ValueBatch { entries: entries.clone() });
    round_trip(&EventBatch { records: vec![big_event(), EventRecord::immediate("x", "y", serde_json::Value::Null)] });
    round_trip(&CheckpointArgs { stamp: 5, dropped: 1 });
    // An experiment id is a plain u64 on the command queue (text in JSON).
    let id = ExperimentId::from_bits(u64::MAX);
    round_trip(&id);
    assert_eq!(encode(&id).unwrap().len(), 9);
    round_trip(&ClearPattern::script_keys());
    round_trip(&ClearPattern { prefixes: vec!["a/".into()], except: Vec::new() });
    round_trip(&big_record());
    round_trip(&ListenRequest { devices: Some(vec![device(1)]), after: [(device(1), 7)].into() });
    round_trip(&ListenRequest::default());
    round_trip(&DataloggerLiveness { incarnation: u64::MAX, healthy: true });
    let items = vec![
        StreamItem::Reset,
        StreamItem::Start { incarnation: 9 },
        StreamItem::DeviceStart(DeviceStart {
            device: device(1),
            first_seq_held: 1,
            last_seq: 2,
            committed_seq: 0,
            connected: true,
            covered: false,
        }),
        StreamItem::Values { device: Some(device(1)), entries },
        StreamItem::Values { device: None, entries: vec![Entry::set("hal/healthy", true)] },
        StreamItem::Events { device: Some(device(1)), records: vec![big_record()] },
        StreamItem::Checkpoint(CheckpointItem { device: device(1), seq: 4, t_exp: Some(2.5) }),
        StreamItem::Cleared { device: device(1), keys: vec!["var/od.x".into(), "run/active/od".into()] },
        StreamItem::History(HistoryItem {
            device: device(1),
            seq: Some(5),
            t_exp: Some(3.5),
            t_real: Some(EpochMs(1)),
            slot: None,
            var: var(),
            value: Some(Value::Float(0.25)),
            experiment: Some(ExperimentId::from_bits(u64::MAX)),
        }),
        StreamItem::History(HistoryItem {
            device: device(1),
            seq: None,
            t_exp: None,
            t_real: None,
            slot: Some(Slot::M0),
            var: var(),
            value: None,
            experiment: None,
        }),
        StreamItem::Committed { device: device(1), committed_seq: 5 },
        StreamItem::Connection { device: device(1), connected: false },
    ];
    for i in &items {
        round_trip(i);
    }

    // Non-finite floats survive MessagePack.
    let b = encode(&Entry::set("var/a.n", f64::NAN)).unwrap();
    let e: Entry = decode(&b).unwrap();
    assert!(matches!(e.value, Some(PlainValue::Float(x)) if x.is_nan()));
}

#[test]
fn checkpoint_args_travel_as_the_methods_arguments() {
    #[derive(Serialize, Deserialize)]
    struct Args {
        stamp: u64,
        dropped: u64,
    }
    let a = CheckpointArgs { stamp: u64::MAX, dropped: u64::MAX };
    let args = Args { stamp: u64::MAX, dropped: u64::MAX };
    assert_eq!(encode(&a).unwrap(), encode(&args).unwrap());
    // The method's request struct is exactly these fields (checked in
    // `services::datalogger`'s tests).
    assert!(REQUEST_HEADER + encode(&a).unwrap().len() < 128);
}

#[test]
fn splitting_with_large_items() {
    // Entries: large ones and small ones, mixed.
    let mut entries = Vec::new();
    for i in 0..20 {
        entries.push(big_entry());
        for j in 0..30 {
            entries.push(Entry::set(format!("var/s.v{i}_{j}"), (i * j) as i64));
        }
    }
    let batches = batch::value_batches(entries.clone()).unwrap();
    assert_eq!(batches.iter().map(|b| b.entries.len()).sum::<usize>(), entries.len());
    for b in &batches {
        assert!(!b.entries.is_empty());
        assert!(encode(b).unwrap().len() + ONE_ARG_WRAPPER <= REQUEST_BUDGET);
        assert!(request_size(b.clone()) <= MAX_MESSAGE);
    }
    assert_eq!(batches.into_iter().flat_map(|b| b.entries).collect::<Vec<_>>(), entries);

    let items = batch::values_items(Some(device(1)), entries.clone()).unwrap();
    for i in &items {
        assert!(item_size(i) <= MAX_MESSAGE);
        assert!(encode(i).unwrap().len() <= ITEM_BUDGET);
    }

    // Events and records: every message holds at least one.
    let events: Vec<EventRecord> = (0..50).map(|_| big_event()).collect();
    let eb = batch::event_batches(events.clone()).unwrap();
    assert!(eb.len() > 1);
    for b in &eb {
        assert!(!b.records.is_empty());
        assert!(request_size(b.clone()) <= MAX_MESSAGE);
    }
    assert_eq!(eb.into_iter().flat_map(|b| b.records).collect::<Vec<_>>(), events);

    let records: Vec<Record> = (0..50).map(|_| big_record()).collect();
    let items = batch::events_items(None, records.clone()).unwrap();
    let mut back = Vec::new();
    for i in items {
        assert!(item_size(&i) <= MAX_MESSAGE);
        match i {
            StreamItem::Events { device: None, records } => {
                assert!(!records.is_empty());
                back.extend(records);
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(back, records);
}

// ---------------------------------------------------------------------------
// Normal messages fit
// ---------------------------------------------------------------------------

fn reply_size<T: Serialize>(v: &T) -> usize {
    REPLY_HEADER + encode(v).unwrap().len()
}

/// A full `wait_events` reply as the HAL fills it: the completions'
/// [`size_bound`](chibio_api::hal::ActionCompletion::size_bound)s are
/// upper bounds of their encodings, and the reply fits.
#[test]
fn completion_size_bounds_and_a_full_wait_events_reply() {
    use chibio_api::hal::*;
    use chibio_api::ids::{Direction, Output, PumpId};
    let long = std::time::Duration::from_secs_f64(123_456_789.123_457);
    let mut all = Vec::new();
    for action in Output::ALL
        .iter()
        .map(|&output| TimedAction::Pulse { output, level: 0.123_456_789 })
        .chain(PumpId::ALL.iter().map(|&pump| TimedAction::Pump { pump, direction: Direction::Reverse }))
    {
        for reason in [CompletionReason::Completed, CompletionReason::LeaseLost, CompletionReason::Replaced] {
            for (seq, d) in [(1, std::time::Duration::ZERO), (u64::MAX, long)] {
                let c = ActionCompletion { seq, tag: seq, action, requested: d, ran: d, age: d, reason };
                let n = encode(&c).unwrap().len();
                assert!(n <= c.size_bound(), "{c:?}: {n} > {}", c.size_bound());
                all.push(c);
            }
        }
    }
    let mut used = 0;
    let events: Vec<ActionCompletion> = all
        .into_iter()
        .cycle()
        .take_while(|c| {
            used += c.size_bound();
            used <= ActionEvents::EVENTS_BUDGET
        })
        .collect();
    let reply = ActionEvents { instance_id: u64::MAX, events, truncated: true };
    round_trip(&reply);
    let n = reply_size(&reply);
    println!("wait_events ({} completions): {n} B", reply.events.len());
    assert!(n <= MAX_MESSAGE);
}

/// The usual messages, with realistic contents, are well below 4 KiB.
#[test]
fn normal_messages_fit() {
    use chibio_api::control::*;
    use chibio_api::hal::*;
    use chibio_cq::services::reactor;
    let mut sizes = Vec::new();
    let mut check = |name: &str, n: usize| {
        sizes.push(format!("{name}: {n} B"));
        assert!(n <= MAX_MESSAGE, "{name}: {n} B");
    };
    // HAL health: 8 slots, nothing stuck.
    let health = HalHealth {
        healthy: true,
        bus: Some(BusHealth {
            state: BusState::Ok,
            mux_resets: 3,
            transient_errors: 17,
            failed_bursts: 1,
            unusable_for: None,
            last_error: Some("ETIMEDOUT".into()),
        }),
        watchdog: Some(WatchdogStatus { enabled: true, kicking: true, kicks: 123_456, stopped_reason: None }),
        slots: Slot::ALL
            .iter()
            .enumerate()
            .map(|(i, &slot)| SlotHealth { slot, content: SlotContent::Device { device_id: device(i) }, stuck: None })
            .collect(),
    };
    round_trip(&health);
    check("HAL health", reply_size(&health));
    // join: 8 scripts with ordinary names and paths.
    let folder = format!("2026-12-16T08-00-00_{}", "n".repeat(30));
    let join = JoinRequest {
        experiment: ExperimentRef { folder: folder.clone(), path: format!("/var/lib/chibiosq/experiments/{folder}"), name: "n".repeat(30) },
        generation: 7,
        scripts: (0..8)
            .map(|i| ScriptRow { name: format!("script{i}"), path: format!("std/script{i}.rhai"), sha256: "f".repeat(64) })
            .collect(),
        time_offset_s: -1.0e9,
        segment: u32::MAX,
    };
    check("join (8 scripts)", REQUEST_HEADER + encode(&reactor::join::Request { request: join }).unwrap().len());
    // A resume chunk of large entries.
    let chunks = batch::resume_chunks(&folder, 7, (0..10).map(|_| big_entry()).collect(), usize::MAX).unwrap();
    for c in &chunks {
        check("resume chunk", REQUEST_HEADER + encode(&reactor::resume::Request { chunk: c.clone() }).unwrap().len());
    }
    // The reactor's `joined` event: the scripts' names and hashes.
    let scripts: BTreeMap<String, String> = (0..8).map(|i| (format!("script{i}"), "f".repeat(64))).collect();
    let joined = EventBatch { records: vec![EventRecord::immediate("runtime", "joined", serde_json::json!({ "scripts": scripts }))] };
    check("joined event (8 scripts)", request_size(&joined));
    let st = LifecycleState { phase: LifecyclePhase::Running, experiment: Some(folder.clone()), generation: Some(u64::MAX) };
    round_trip(&st);
    check("lifecycle_state reply", reply_size(&st));
    // A listen request for 8 devices.
    let after: BTreeMap<DeviceId, u64> = (0..8).map(|i| (device(i), u64::MAX)).collect();
    check("listen (8 devices)", request_size(ListenRequest { devices: Some(after.keys().cloned().collect()), after }));
    // An error reply with a text cut where it was made.
    check("error reply", reply_size(&HalError::Internal { message: "t".repeat(5000) }.cut_texts()));
    println!("{}", sizes.join("\n"));
}
