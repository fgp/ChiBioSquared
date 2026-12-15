//! Phase B's wire types (`chibio_api::stream`): MessagePack round trips,
//! and the largest encoding each type can have under the bounds of
//! `chibio_api::limits`, against phase B's `MAX_MESSAGE` (4 KiB, header
//! included). Later packages add their message types here (proposal 4.2,
//! "Message sizes").

use std::collections::BTreeMap;

use chibio_api::clock::EpochMs;
use chibio_api::ids::{DeviceId, Slot};
use chibio_api::limits::{
    MAX_BOARD_DEVICES, MAX_EVENT_TEXT, MAX_KEY_BYTES, MAX_MESSAGE, MAX_META_TEXT, MAX_VALUE_BYTES,
};
use chibio_api::stream::{
    CheckpointArgs, CheckpointItem, DataloggerLiveness, DeviceStart, Entry, EventBatch, EventRecord, FlushReport,
    FlushState, HistoryItem, KeyKind, ListenRequest, Meta, PlainValue, Record, StreamItem, ValueBatch,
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
    let s = format!("{n:0>64}");
    DeviceId::new(s).unwrap()
}

fn max_key() -> String {
    format!("var/{}", "k".repeat(MAX_KEY_BYTES - 4))
}

/// A string value encoding to exactly `MAX_VALUE_BYTES` (str16 header: 3).
fn max_string() -> String {
    "v".repeat(MAX_VALUE_BYTES - 3)
}

fn max_meta() -> Meta {
    let owner = Owner::Script("o".repeat(32));
    let controlled_by = "c".repeat(32);
    let rest = MAX_META_TEXT - owner.to_string().len() - controlled_by.len();
    let each = rest / 5;
    let m = Meta {
        kind: KeyKind::Output { persist: false },
        ty: Some(VarType::String),
        direction: Some(VarKind::Bidirectional),
        owner: Some(owner),
        controlled_by: Some(controlled_by),
        role: Some(VarRole::TemperatureSetpoint),
        record: true,
        unit: Some("u".repeat(each)),
        description: Some("d".repeat(rest - 4 * each)),
        label: Some("l".repeat(each)),
        group: Some("g".repeat(each)),
        plot: Some("p".repeat(each)),
        min: Some(f64::MIN),
        max: Some(f64::MAX),
        step: Some(0.1),
        precision: Some(u32::MAX),
        choices: Vec::new(),
        advanced: true,
        overview: true,
    };
    assert_eq!(m.text_bytes(), MAX_META_TEXT);
    m
}

fn max_entry() -> Entry {
    let e = Entry { key: max_key(), value: Some(PlainValue::String(max_string())), meta: Some(max_meta()) };
    e.check().unwrap();
    assert_eq!(e.value.as_ref().unwrap().encoded_len(), MAX_VALUE_BYTES);
    e
}

fn max_event() -> EventRecord {
    let source = "s".repeat(32);
    let event = "script_error".to_string();
    let fixed = source.len() + event.len() + "script".len() + 32 + "handler".len() + 32 + "error".len();
    let e = EventRecord {
        source,
        event,
        data: serde_json::json!({
            "script": "a".repeat(32),
            "handler": "h".repeat(32),
            "error": "e".repeat(MAX_EVENT_TEXT - fixed),
        }),
    };
    assert_eq!(e.text_bytes(), MAX_EVENT_TEXT);
    e
}

fn max_record() -> Record {
    let e = max_event();
    Record {
        seq: u64::MAX,
        source: e.source,
        event: e.event,
        data: e.data,
        t_wall: EpochMs(i64::MAX),
        t_mono: i64::MIN,
        boot_id: "0f3c9b2e-6a1d-4f8e-9b7a-2c5d8e1f4a6b".into(),
        t_exp: Some(f64::MAX),
        t_tentative: true,
        segment: Some(u32::MAX),
        slot: Some(Slot::M7),
    }
}

fn max_var() -> VarName {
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
    values.push(PlainValue::Map(
        [("a".to_string(), PlainValue::Array(vec![PlainValue::String("é".into()), PlainValue::Float(1.0)]))].into(),
    ));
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
        max_entry(),
        Entry { key: "var/a.b".into(), value: Some(PlainValue::Float(2.0)), meta: Some(m) },
        Entry::set("var/a.i", 3i64),
        Entry::set("var/a.f", f64::INFINITY),
        Entry::set(
            "script/a/hist",
            PlainValue::Array(vec![PlainValue::Map([("t".to_string(), PlainValue::Float(-0.5))].into())]),
        ),
        Entry::remove("run/pending/3"),
    ];
    round_trip(&ValueBatch { entries: entries.clone() });
    round_trip(&EventBatch {
        records: vec![
            max_event(),
            EventRecord { source: "x".into(), event: "y".into(), data: serde_json::Value::Null },
        ],
    });
    round_trip(&CheckpointArgs { commit: true, sync: false });
    round_trip(&max_record());
    round_trip(&ListenRequest { devices: Some(vec![device(1)]), after: [(device(1), 7)].into() });
    round_trip(&ListenRequest::default());
    round_trip(&FlushReport {
        devices: [(device(1), FlushState::Committed), (device(2), FlushState::NoState)].into(),
        more: 3,
    });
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
        StreamItem::Events { device: Some(device(1)), records: vec![max_record()] },
        StreamItem::Checkpoint(CheckpointItem {
            device: device(1),
            seq: 4,
            t_wall: EpochMs(1),
            t_mono: 2,
            commit: true,
            sync: true,
        }),
        StreamItem::History(HistoryItem {
            device: device(1),
            seq: 5,
            t_wall: EpochMs(1),
            t_exp: Some(3.5),
            t_tentative: false,
            segment: Some(0),
            slot: None,
            var: max_var(),
            value: Some(Value::Float(0.25)),
        }),
        StreamItem::History(HistoryItem {
            device: device(1),
            seq: 6,
            t_wall: EpochMs(1),
            t_exp: None,
            t_tentative: false,
            segment: None,
            slot: Some(Slot::M0),
            var: max_var(),
            value: None,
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
fn checkpoint_args_travel_as_two_flags() {
    #[derive(Serialize, Deserialize)]
    struct Args {
        commit: bool,
        sync: bool,
    }
    let a = CheckpointArgs { commit: true, sync: true };
    assert_eq!(encode(&a).unwrap(), encode(&Args { commit: true, sync: true }).unwrap());
    // The method's request struct is exactly these two fields.
    assert!(REQUEST_HEADER + encode(&a).unwrap().len() < 64);
}

#[test]
fn largest_sender_messages_fit() {
    let e = max_entry();
    let entry_len = encode(&e).unwrap().len();
    println!("max entry: {entry_len} B");
    assert!(request_size(ValueBatch { entries: vec![e.clone()] }) <= MAX_MESSAGE);
    assert!(request_size((max_key(), PlainValue::String(max_string()))) <= MAX_MESSAGE, "set_value");

    let ev = max_event();
    println!("max event: {} B", encode(&ev).unwrap().len());
    assert!(request_size(EventBatch { records: vec![ev] }) <= MAX_MESSAGE);
}

#[test]
fn largest_stream_items_fit() {
    let mut sizes = Vec::new();
    let mut check = |name: &str, item: StreamItem| {
        let n = item_size(&item);
        sizes.push(format!("{name}: {n} B"));
        assert!(n <= MAX_MESSAGE, "{name}: {n} B");
    };
    check("Reset", StreamItem::Reset);
    check("Start", StreamItem::Start { incarnation: u64::MAX });
    check(
        "DeviceStart",
        StreamItem::DeviceStart(DeviceStart {
            device: device(1),
            first_seq_held: u64::MAX,
            last_seq: u64::MAX,
            committed_seq: u64::MAX,
            connected: true,
            covered: true,
        }),
    );
    check("Values", StreamItem::Values { device: Some(device(1)), entries: vec![max_entry()] });
    check("Events", StreamItem::Events { device: Some(device(1)), records: vec![max_record()] });
    check(
        "Checkpoint",
        StreamItem::Checkpoint(CheckpointItem {
            device: device(1),
            seq: u64::MAX,
            t_wall: EpochMs(i64::MAX),
            t_mono: i64::MIN,
            commit: true,
            sync: true,
        }),
    );
    check(
        "History",
        StreamItem::History(HistoryItem {
            device: device(1),
            seq: u64::MAX,
            t_wall: EpochMs(i64::MAX),
            t_exp: Some(f64::MAX),
            t_tentative: true,
            segment: Some(u32::MAX),
            slot: Some(Slot::M7),
            var: max_var(),
            value: Some(Value::String(max_string())),
        }),
    );
    check("Committed", StreamItem::Committed { device: device(1), committed_seq: u64::MAX });
    check("Connection", StreamItem::Connection { device: device(1), connected: true });
    println!("{}", sizes.join("\n"));
}

#[test]
fn largest_datalogger_calls_fit() {
    let devices: Vec<DeviceId> = (0..MAX_BOARD_DEVICES).map(device).collect();
    let flush =
        FlushReport { devices: devices.iter().map(|d| (d.clone(), FlushState::NoState)).collect(), more: u32::MAX };
    let n = REPLY_HEADER + encode(&flush).unwrap().len();
    println!("FlushReport: {n} B");
    assert!(n <= MAX_MESSAGE);
    assert!(REPLY_HEADER + encode(&DataloggerLiveness { incarnation: u64::MAX, healthy: true }).unwrap().len() < 64);

    // All devices with the longest ids, without a device list.
    let after: BTreeMap<DeviceId, u64> = devices.iter().map(|d| (d.clone(), u64::MAX)).collect();
    let n = request_size(ListenRequest { devices: None, after: after.clone() });
    println!("ListenRequest (all, 32 x 64 B ids): {n} B");
    assert!(n <= MAX_MESSAGE);
    // With an explicit list as well, 32 devices fit with real ids (20
    // decimal digits), not with 64-byte ones.
    let real: Vec<DeviceId> = (0..MAX_BOARD_DEVICES).map(|i| DeviceId::new(format!("{i:0>20}")).unwrap()).collect();
    let n = request_size(ListenRequest {
        devices: Some(real.clone()),
        after: real.iter().map(|d| (d.clone(), u64::MAX)).collect(),
    });
    println!("ListenRequest (list, 32 x 20 B ids): {n} B");
    assert!(n <= MAX_MESSAGE);
}

#[test]
fn splitting_with_maximal_items() {
    // Entries: maximal ones and small ones, mixed.
    let mut entries = Vec::new();
    for i in 0..20 {
        entries.push(max_entry());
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
    let events: Vec<EventRecord> = (0..50).map(|_| max_event()).collect();
    let eb = batch::event_batches(events.clone()).unwrap();
    assert!(eb.len() >= 13);
    for b in &eb {
        assert!(!b.records.is_empty());
        assert!(request_size(b.clone()) <= MAX_MESSAGE);
    }
    assert_eq!(eb.into_iter().flat_map(|b| b.records).collect::<Vec<_>>(), events);

    let records: Vec<Record> = (0..50).map(|_| max_record()).collect();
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
