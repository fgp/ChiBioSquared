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
    let e = Entry { key: max_key(), value: Some(PlainValue::String(max_string())), meta: Some(max_meta()), version: u64::MAX };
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
        transactional: true,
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
        Entry { key: "var/a.b".into(), value: Some(PlainValue::Float(2.0)), meta: Some(m), version: 1 },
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
            EventRecord::immediate("x", "y", serde_json::Value::Null),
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

// ---------------------------------------------------------------------------
// HAL (WP3)
// ---------------------------------------------------------------------------

fn reply_size<T: Serialize>(v: &T) -> usize {
    REPLY_HEADER + encode(v).unwrap().len()
}

fn text(n: usize) -> String {
    "t".repeat(n)
}

fn max_fault() -> chibio_api::hal::FaultReason {
    chibio_api::hal::FaultReason::OperationFailures { consecutive: u32::MAX, last_error: text(MAX_EVENT_TEXT) }
}

/// A Ready reactor with every resource in its own lease with the longest
/// holder, every output on with a TTL, every pump running, a pulse on
/// every output and the heater locked: more than a real reactor can have
/// at once. (A faulted reactor has no leases, outputs or runs: entering
/// the fault drops them; see `faulted_reactor_info`.)
fn max_reactor_info() -> chibio_api::hal::ReactorInfo {
    use chibio_api::hal::*;
    use chibio_api::ids::{Direction, LeaseId, Output, PumpId, Resource};
    use chibio_api::limits::MAX_HOLDER_NAME;
    use chibio_api::safety::{HeaterLock, HeaterLockReason};
    let d = std::time::Duration::from_secs(u32::MAX as u64);
    ReactorInfo {
        device_id: device(1),
        slot: Some(Slot::M7),
        state: ReactorState::Ready,
        led_version: Some(LedVersion::V2),
        boot_epoch: u64::MAX,
        leases: Resource::all()
            .enumerate()
            .map(|(i, r)| LeaseInfo {
                id: LeaseId(u64::MAX - i as u64),
                holder: "h".repeat(MAX_HOLDER_NAME),
                resources: vec![r],
                expires_in: d,
            })
            .collect(),
        outputs: Output::ALL
            .iter()
            .map(|&output| OutputState { output, level: 0.123456789, ttl_remaining: Some(d), spinning_up: true })
            .collect(),
        pumps: PumpId::ALL
            .iter()
            .map(|&pump| PumpRun { pump, direction: Direction::Reverse, remaining: d })
            .collect(),
        pulses: Output::ALL.iter().map(|&output| PulseRun { output, level: 0.123456789, remaining: d }).collect(),
        heater_lock: Some(HeaterLock {
            reason: HeaterLockReason::OverTemperature { ir_c: f64::MAX, cutoff_c: f64::MAX },
            since: EpochMs(i64::MAX),
        }),
        consecutive_failures: u32::MAX,
        last_ok: Some(EpochMs(i64::MAX)),
    }
}

/// The largest faulted reactor: the longest fault, the heater locked.
fn faulted_reactor_info() -> chibio_api::hal::ReactorInfo {
    use chibio_api::hal::ReactorState;
    chibio_api::hal::ReactorInfo {
        state: ReactorState::Faulted { reason: max_fault() },
        leases: Vec::new(),
        outputs: Vec::new(),
        pumps: Vec::new(),
        pulses: Vec::new(),
        ..max_reactor_info()
    }
}

#[test]
fn largest_hal_messages_fit() {
    use chibio_api::fault::{ActiveFault, FaultId, FaultKind, FaultPhase, FaultSpec, FaultTarget};
    use chibio_api::hal::*;
    use chibio_api::ids::{Direction, LeaseId, Output, PumpId, Resource};
    use chibio_api::limits::{MAX_ACTIVE_FAULTS, MAX_EVENTS_PER_WAIT, MAX_HOLDER_NAME};
    use chibio_api::safety::SafetyConfig;
    let mut sizes = Vec::new();
    let mut check = |name: &str, n: usize| {
        sizes.push(format!("{name}: {n} B"));
        assert!(n <= MAX_MESSAGE, "{name}: {n} B");
    };

    // Replies.
    let info = max_reactor_info();
    round_trip(&info);
    check("ReactorInfo (info, reset_fault), Ready", reply_size(&info));
    check("ReactorInfo, Faulted", reply_size(&faulted_reactor_info()));
    let summaries: Vec<DeviceSummary> = Slot::ALL
        .iter()
        .enumerate()
        .map(|(i, &slot)| DeviceSummary {
            device_id: device(i),
            slot,
            state: DeviceState::Faulted,
            led_version: Some(LedVersion::V2),
        })
        .collect();
    round_trip(&summaries);
    check("devices/scan (8 x DeviceSummary)", reply_size(&summaries));
    let hal_info = HalInfo {
        backend: BackendKind::Real,
        version: text(32),
        started_at: EpochMs(i64::MAX),
        safety: SafetyConfig::default(),
    };
    round_trip(&hal_info);
    check("hal_info", reply_size(&hal_info));

    // health: every slot with the longest content and a stuck executor,
    // the longest bus and watchdog texts; paged.
    let slots: Vec<SlotHealth> = Slot::ALL
        .iter()
        .map(|&slot| SlotHealth {
            slot,
            content: SlotContent::Unidentified { detail: text(MAX_EVENT_TEXT) },
            stuck: Some(StuckExecutor {
                current_op: Some(text(32)),
                busy_for: std::time::Duration::from_secs(u32::MAX as u64),
                queue_len: u32::MAX,
            }),
        })
        .collect();
    let bus = BusHealth {
        state: BusState::Fault,
        mux_resets: u64::MAX,
        transient_errors: u64::MAX,
        failed_bursts: u64::MAX,
        unusable_for: Some(std::time::Duration::from_secs(u32::MAX as u64)),
        last_error: Some(text(MAX_EVENT_TEXT)),
    };
    let watchdog = WatchdogStatus { enabled: true, kicking: false, kicks: u64::MAX, stopped_reason: Some(text(MAX_EVENT_TEXT)) };
    let mut from = None;
    let mut pages = 0;
    let mut seen = 0;
    loop {
        let page = HalHealth::page(false, bus.clone(), watchdog.clone(), slots.clone(), from);
        round_trip(&page);
        assert!(!page.slots.is_empty());
        seen += page.slots.len();
        pages += 1;
        check(&format!("health page {pages} ({} slots)", page.slots.len()), reply_size(&page));
        match page.next {
            Some(s) => from = Some(s),
            None => break,
        }
    }
    assert_eq!(seen, 8, "every slot on exactly one page");

    let events = ActionEvents {
        instance_id: u64::MAX,
        events: (0..MAX_EVENTS_PER_WAIT)
            .map(|i| ActionCompletion {
                seq: u64::MAX - i as u64,
                tag: u64::MAX,
                action: TimedAction::Pulse { output: Output::Laser650, level: 0.123456789 },
                requested: std::time::Duration::from_secs(u32::MAX as u64),
                ran: std::time::Duration::from_secs(u32::MAX as u64),
                age: std::time::Duration::from_secs(u32::MAX as u64),
                reason: CompletionReason::LeaseLost,
            })
            .collect(),
        truncated: true,
    };
    round_trip(&events);
    check("wait_events (16 completions)", reply_size(&events));

    let faults: Vec<ActiveFault> = (0..MAX_ACTIVE_FAULTS)
        .map(|i| ActiveFault {
            id: FaultId(u64::MAX - i as u64),
            spec: FaultSpec::new(
                FaultTarget::Device { device: device(i) },
                FaultKind::Hang { timeout: Some(std::time::Duration::from_secs(u32::MAX as u64)) },
            ),
            phase: FaultPhase::Pending,
            hits: u32::MAX,
        })
        .collect();
    check("fault_list (16 faults)", reply_size(&faults));

    let grant = LeaseGrant {
        lease: LeaseId(u64::MAX),
        duration: std::time::Duration::from_secs(u32::MAX as u64),
        boot_epoch: u64::MAX,
    };
    check("acquire/renew reply", reply_size(&grant));
    check(
        "reprobe_slot reply",
        reply_size(&SlotStatus { slot: Slot::M7, content: SlotContent::Unidentified { detail: text(MAX_EVENT_TEXT) } }),
    );

    // Error replies: the longest of each kind of text.
    let errors = [
        HalError::Faulted { device_id: device(1), reason: max_fault() },
        HalError::LeaseConflict { resource: Resource::Pump(PumpId::P4), holder: "h".repeat(MAX_HOLDER_NAME) },
        HalError::Internal { message: text(5000) }.cut_texts(),
        HalError::InvalidArgument { message: text(5000) }.cut_texts(),
    ];
    for e in &errors {
        round_trip(e);
        check(&format!("error {:?}", std::mem::discriminant(e)), reply_size(e));
    }

    // Requests (the largest arguments).
    let levels: Vec<OutputLevel> = Output::ALL.iter().map(|&o| OutputLevel::new(o, 0.123456789)).collect();
    check(
        "set_outputs",
        REQUEST_HEADER
            + encode(&(device(1), LeaseId(u64::MAX), levels, Some(std::time::Duration::from_secs(u32::MAX as u64)), u64::MAX))
                .unwrap()
                .len(),
    );
    let resources: Vec<Resource> = Resource::all().collect();
    check(
        "acquire",
        REQUEST_HEADER
            + encode(&(device(1), "h".repeat(MAX_HOLDER_NAME), resources, std::time::Duration::from_secs(u32::MAX as u64)))
                .unwrap()
                .len(),
    );
    check(
        "run_pump",
        REQUEST_HEADER
            + encode(&(
                device(1),
                LeaseId(u64::MAX),
                PumpId::P4,
                Direction::Reverse,
                std::time::Duration::from_secs(u32::MAX as u64),
                Some(u64::MAX),
                u64::MAX,
            ))
            .unwrap()
            .len(),
    );
    println!("{}", sizes.join("\n"));
}

/// WP13b3: the lifecycle's messages (proposal 6.4, 8) and the manager's
/// calls of the supervisor and the datalogger.
#[test]
fn largest_lifecycle_messages_fit() {
    use chibio_api::control::*;
    use chibio_api::limits::MAX_SCRIPTS_PER_REACTOR;
    use chibio_api::time::{ClockTrust, TimeSource, TimeStatus};
    use chibio_cq::services::{datalogger as dl, manager as mgr, reactor, supervisor as sup};
    let mut sizes = Vec::new();
    let mut check = |name: &str, n: usize| {
        sizes.push(format!("{name}: {n} B"));
        assert!(n <= MAX_MESSAGE, "{name}: {n} B");
    };
    let req = |body: Vec<u8>| REQUEST_HEADER + body.len();
    // A folder name: timestamp and a sanitised name of 64 characters.
    let folder = format!("2026-12-16T08-00-00_{}-99", "n".repeat(64));
    let experiment = ExperimentRef {
        folder: folder.clone(),
        path: format!("/var/lib/chibiosq/experiments/{folder}"),
        name: "n".repeat(200),
    };

    // join: a realistic set of 16 scripts (names 16 B, paths 40 B) fits;
    // the manager's check refuses what doesn't (`batch::join_fits`).
    let realistic = JoinRequest {
        experiment: experiment.clone(),
        generation: u64::MAX,
        scripts: (0..MAX_SCRIPTS_PER_REACTOR)
            .map(|i| ScriptRow {
                name: format!("script_{i:0>9}"),
                path: format!("std/{}{i:0>2}.rhai", "p".repeat(29)),
                sha256: "f".repeat(64),
            })
            .collect(),
        activate: (0..MAX_SCRIPTS_PER_REACTOR).map(|i| format!("script_{i:0>9}")).collect(),
    };
    assert!(batch::join_fits(&realistic));
    check("join (16 scripts, all activated)", req(encode(&reactor::join::Request { request: realistic.clone() }).unwrap()));
    let n = batch::join_size(&realistic).unwrap();
    assert!(n <= REQUEST_BUDGET);
    check("join as the manager measures it (one-argument wrapper)", REQUEST_HEADER + n);
    let mut too_long = realistic.clone();
    too_long.scripts[0].path = "p".repeat(2000);
    assert!(!batch::join_fits(&too_long));

    // resume chunks of the largest entries, and run with them.
    let entries: Vec<Entry> = (0..10).map(|_| max_entry()).collect();
    let chunks = batch::resume_chunks(&folder, u64::MAX, entries, usize::MAX).unwrap();
    assert_eq!(chunks.len(), 10, "one maximal entry per chunk");
    let largest = chunks
        .iter()
        .map(|c| req(encode(&reactor::resume::Request { chunk: c.clone() }).unwrap()))
        .max()
        .unwrap();
    check("resume chunk (one maximal entry)", largest);
    let run = RunRequest { experiment: folder.clone(), generation: u64::MAX, chunks: u32::MAX };
    check("run", req(encode(&reactor::run::Request { request: run }).unwrap()));
    check(
        "stop",
        req(encode(&reactor::stop::Request { experiment: folder.clone(), generation: u64::MAX }).unwrap()),
    );
    // The reactor's `joined` event: the scripts' names and hashes only
    // (their declarations are in the experiment's `scripts` table).
    let scripts: BTreeMap<String, String> =
        (0..MAX_SCRIPTS_PER_REACTOR).map(|i| (format!("{i:x>32}"), "f".repeat(64))).collect();
    let joined = EventBatch {
        records: vec![EventRecord {
            source: "runtime".into(),
            event: "joined".into(),
            data: serde_json::json!({ "scripts": scripts }),
            transactional: false,
        }],
    };
    check("joined event (16 scripts)", request_size(&joined));
    let st = LifecycleState { phase: LifecyclePhase::Running, experiment: Some(folder.clone()), generation: Some(u64::MAX) };
    round_trip(&st);
    check("lifecycle_state reply", reply_size(&st));

    // The supervisor's and the manager's.
    let notice = PresenceNotice { device: device(1), presence: Presence::Present };
    check("reactor_presence (one-way)", req(encode(&mgr::reactor_presence::Request { notice }).unwrap()));
    check("restart_reactor", req(encode(&sup::restart_reactor::Request { device: device(1) }).unwrap()));
    let ts = TimeStatus {
        trust: ClockTrust::UserConfirmed,
        now: EpochMs(i64::MAX),
        unconfirmed_since: Some(EpochMs(i64::MAX)),
        newest_commit_wall: Some(EpochMs(i64::MAX)),
        ntp_synchronized: true,
        last_confirmation: Some((EpochMs(i64::MAX), TimeSource::User)),
    };
    check("time_status reply", reply_size(&ts));

    // The datalogger's.
    check("open_experiment", req(encode(&dl::open_experiment::Request { folder: folder.clone() }).unwrap()));
    check("close_experiment", req(encode(&dl::close_experiment::Request { folder: folder.clone() }).unwrap()));
    println!("{}", sizes.join("\n"));
}
