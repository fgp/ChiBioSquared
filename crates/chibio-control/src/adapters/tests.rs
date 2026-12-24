use crate::adapters::testutil::sess;
use std::sync::Arc;
use std::time::Duration;

use chibio_api::hal::{HalError, OutputLevel, Temperatures};
use chibio_api::ids::{Band, Direction, Led, Output, PumpId, Resource};
use chibio_api::safety::SafetyConfig;
use chibio_api::vars::{Owner, Value};
use chibio_clock::SystemClock;

use super::measure::Measure;
use super::testutil::{Call, MockReactor, TestClock};
use super::vars::{DeviceFacts, declare_standard};
use super::*;

struct H {
    clock: Arc<TestClock>,
    store: Arc<Store>,
    reactor: Arc<MockReactor>,
    health: Arc<HealthRegistry>,
    ad: Arc<RawAdapters>,
}

fn harness() -> H {
    let clock = TestClock::new();
    let safety = SafetyConfig::default();
    let store = Store::new();
    declare_standard(
        &store,
        &safety,
        &DeviceFacts {
            id: "dev1".into(),
            slot: "M0".into(),
            led_version: 1,
            boot_epoch: 1,
        },
    )
    .unwrap();
    let reactor = MockReactor::new();
    let health = HealthRegistry::new();
    let ad = RawAdapters::new(
        store.clone(),
        reactor.clone(),
        clock.clone(),
        health.clone(),
        AdapterConfig::from_safety(&safety),
    );
    H {
        clock,
        store,
        reactor,
        health,
        ad,
    }
}

impl H {
    fn script(&self, name: &str, namespaces: &[&str]) -> Owner {
        let o = Owner::Script(name.into());
        self.store.claim(namespaces, &o).unwrap();
        o
    }
    fn set(&self, name: &str, v: f64, who: &Owner) {
        let w = match who {
            Owner::Script(s) => Writer::Script(s.as_str()),
            _ => Writer::Api,
        };
        self.store.write(name, Value::Float(v), w).unwrap();
    }
    /// Steps and returns the HAL calls made, without the temperature reads.
    fn step(&self) -> Vec<Call> {
        self.ad.step();
        self.calls()
    }
    fn calls(&self) -> Vec<Call> {
        self.reactor
            .take_calls()
            .into_iter()
            .filter(|c| *c != Call::ReadTemperatures)
            .collect()
    }
    fn advance(&self, secs: f64) {
        self.clock.advance(Duration::from_secs_f64(secs));
    }
}

type OutCall = (Vec<(Output, f64)>, Option<Duration>);

fn outs(calls: &[Call]) -> Vec<OutCall> {
    calls
        .iter()
        .filter_map(|c| match c {
            Call::SetOutputs { levels, ttl, .. } => Some((levels.clone(), *ttl)),
            _ => None,
        })
        .collect()
}

fn pumps(calls: &[Call]) -> Vec<(PumpId, Direction, f64)> {
    calls
        .iter()
        .filter_map(|c| match c {
            Call::RunPump {
                pump,
                direction,
                duration,
                ..
            } => Some((*pump, *direction, duration.as_secs_f64())),
            _ => None,
        })
        .collect()
}

fn count(calls: &[Call], f: impl Fn(&Call) -> bool) -> usize {
    calls.iter().filter(|c| f(c)).count()
}

const SEC: Duration = Duration::from_secs(1);

#[test]
fn heater_lease_ttl_and_renewal() {
    let h = harness();
    let o = h.script("thermostat", &["heater"]);
    // Nothing to do until a value is written (but the lease is taken at once).
    let c = h.step();
    assert_eq!(
        c,
        vec![Call::Acquire {
            holder: format!("{}thermostat", h.ad.holder_prefix()),
            resources: vec![Resource::Output(Output::Heat)],
            duration: 30 * SEC
        }]
    );
    h.set("hw.heater.duty", 0.3, &o);
    let c = h.step();
    let lease = h.reactor.take_calls();
    assert!(lease.is_empty());
    assert_eq!(
        outs(&c),
        vec![(vec![(Output::Heat, 0.3)], Some(30 * SEC))],
        "heater always carries a TTL"
    );
    // Unchanged: nothing is sent.
    assert!(h.step().is_empty());
    // Renewal every 10 s: renew the lease and re-set the heater with a fresh TTL.
    for _ in 0..3 {
        h.advance(10.0);
        let c = h.step();
        assert_eq!(count(&c, |c| matches!(c, Call::Renew { .. })), 1, "{c:?}");
        assert_eq!(outs(&c), vec![(vec![(Output::Heat, 0.3)], Some(30 * SEC))]);
    }
    // Duty 0 clears without a TTL.
    h.set("hw.heater.duty", 0.0, &o);
    let c = h.step();
    assert_eq!(outs(&c), vec![(vec![(Output::Heat, 0.0)], None)]);
    // At zero the TTL refresh stops.
    h.advance(10.0);
    let c = h.step();
    assert!(outs(&c).is_empty(), "{c:?}");
}

#[test]
fn heater_renewal_stops_when_owner_unhealthy() {
    let h = harness();
    let o = h.script("thermostat", &["heater"]);
    h.set("hw.heater.duty", 0.5, &o);
    h.step();
    h.reactor.take_calls();
    h.health.set_healthy(&o, false);
    // Unhealthy: no renewals, no TTL refresh, for as long as it lasts.
    for _ in 0..8 {
        h.advance(10.0);
        let c = h.step();
        assert!(c.is_empty(), "{c:?}");
    }
    // New non-zero values are not applied either.
    h.set("hw.heater.duty", 0.9, &o);
    assert!(h.step().is_empty());
    // But writing zero is always applied (the safe direction).
    h.set("hw.heater.duty", 0.0, &o);
    let c = h.step();
    assert_eq!(outs(&c), vec![(vec![(Output::Heat, 0.0)], None)]);
    // Healthy again after the HAL lease expired: renewal fails, the adapter
    // takes a new lease and re-applies the desired value.
    h.set("hw.heater.duty", 0.4, &o);
    h.reactor.expire_leases();
    h.health.set_healthy(&o, true);
    let c = h.step();
    assert_eq!(count(&c, |c| matches!(c, Call::Acquire { .. })), 1, "{c:?}");
    assert_eq!(outs(&c), vec![(vec![(Output::Heat, 0.4)], Some(30 * SEC))]);
}

#[test]
fn unhealthy_owner_gets_no_new_lease() {
    let h = harness();
    let o = Owner::Script("s".into());
    h.health.set_healthy(&o, false);
    h.store.claim(&["stir"], &o).unwrap();
    assert!(h.step().is_empty());
    h.health.set_healthy(&o, true);
    assert_eq!(count(&h.step(), |c| matches!(c, Call::Acquire { .. })), 1);
}

#[test]
fn step_returns_the_next_wakeup() {
    let h = harness();
    let o = h.script("thermostat", &["heater"]);
    h.set("hw.heater.duty", 0.3, &o);
    let t0 = h.clock.now();
    let next = h.ad.step();
    // Lease renewal in 10 s.
    assert_eq!(next, Some(t0 + 10 * SEC));
    // Unhealthy: nothing is due (no periodic temperature read, docs/datasink.md 3).
    h.health.set_healthy(&o, false);
    h.advance(1.0);
    assert_eq!(h.ad.step(), None);
}

#[test]
fn stir_is_applied_directly() {
    let h = harness();
    let o = h.script("cycle", &["stir"]);
    h.step();
    h.set("hw.stir.level", 0.5, &o);
    assert_eq!(outs(&h.step()), vec![(vec![(Output::Stir, 0.5)], None)]);
    h.set("hw.stir.level", 0.7, &o);
    assert_eq!(outs(&h.step()), vec![(vec![(Output::Stir, 0.7)], None)]);
    h.set("hw.stir.level", 0.0, &o);
    assert_eq!(outs(&h.step()), vec![(vec![(Output::Stir, 0.0)], None)]);
    // The 10 s lease renewals do not re-send non-TTL outputs.
    h.set("hw.stir.level", 0.5, &o);
    h.step();
    h.advance(10.0);
    let c = h.step();
    assert!(outs(&c).is_empty());
    assert_eq!(count(&c, |c| matches!(c, Call::Renew { .. })), 1);
}

#[test]
fn uv_has_ttl_and_leds_are_direct() {
    let h = harness();
    let o = h.script("x", &["uv", "led_d", "laser"]);
    h.set("hw.uv.level", 0.5, &o);
    h.set("hw.led_d.level", 0.25, &o);
    h.set("hw.laser.level", 0.5, &o);
    let c = h.step();
    let mut v = outs(&c);
    v.sort_by(|a, b| format!("{:?}", a.0).cmp(&format!("{:?}", b.0)));
    assert_eq!(v.len(), 2);
    assert!(v.contains(&(vec![(Output::Uv, 0.5)], Some(30 * SEC))));
    assert!(
        v.contains(&(
            vec![(Output::Led(Led::D), 0.25), (Output::Laser650, 0.5)],
            None
        )) || v.contains(&(
            vec![(Output::Laser650, 0.5), (Output::Led(Led::D), 0.25)],
            None
        ))
    );
    // UV refresh while on.
    h.advance(10.0);
    assert_eq!(
        outs(&h.step()),
        vec![(vec![(Output::Uv, 0.5)], Some(30 * SEC))]
    );
}

/// A switch-off never shares a call with a switch-on: an all-zero call is
/// a `safety` request in the HAL (no deadline, never stale), a mixed one
/// is not.
#[test]
fn switch_offs_go_in_a_call_of_their_own() {
    let h = harness();
    let o = h.script("all", &["heater", "stir", "led_a"]);
    h.set("hw.heater.duty", 0.3, &o);
    h.set("hw.led_a.level", 0.1, &o);
    assert_eq!(outs(&h.step()).len(), 2);
    h.set("hw.heater.duty", 0.0, &o);
    h.set("hw.led_a.level", 0.0, &o);
    h.set("hw.stir.level", 0.5, &o);
    let v = outs(&h.step());
    assert_eq!(v.len(), 2, "{v:?}");
    let mut offs = v[0].0.clone();
    offs.sort_by_key(|(o, _)| format!("{o:?}"));
    assert_eq!(
        offs,
        vec![(Output::Heat, 0.0), (Output::Led(Led::A), 0.0)],
        "the switch-offs first, together"
    );
    assert_eq!(v[0].1, None);
    assert_eq!(v[1], (vec![(Output::Stir, 0.5)], None));
}

#[test]
fn a_pump_runs_until_it_is_stopped() {
    let h = harness();
    let o = h.script("a", &["pump1"]);
    h.step();
    h.reactor.take_calls();
    h.set("hw.pump1.dir", 1.0, &o);
    let mut runs: Vec<(f64, Direction, f64)> = Vec::new();
    for t in 0..120 {
        match t {
            70 => h.set("hw.pump1.dir", -1.0, &o),
            110 => h.set("hw.pump1.dir", 0.0, &o),
            _ => {}
        }
        // The adapter never asks to sleep past a due run.
        assert!(h.ad.step().is_none_or(|t| t >= h.clock.now()));
        runs.extend(pumps(&h.calls()).into_iter().map(|(_, d, s)| (f64::from(t), d, s)));
        h.advance(1.0);
    }
    use Direction::*;
    assert_eq!(
        runs,
        vec![
            (0.0, Forward, 60.0),
            (30.0, Forward, 60.0), // re-issued before the last run ends
            (60.0, Forward, 60.0),
            (70.0, Reverse, 60.0), // at once
            (100.0, Reverse, 60.0),
            (110.0, Forward, 0.0), // stopped
        ]
    );
}

/// A timed action's deadline goes to the HAL as the time left when the
/// call is sent, not at the step's start: here the first of two actions
/// served in one step takes 2 s (a slow bus), and the second, due within
/// 1 s of the step's start, is late by then: sent all the same, the HAL
/// refuses it, `Timeout` (review 3, B3, B4: the deadline is the HAL's
/// alone).
#[test]
fn a_timed_action_late_after_the_steps_earlier_calls_is_refused_by_the_hal() {
    use chibio_api::hal::TimedAction;
    let h = harness();
    let o = h.script("a", &["pump1", "pump2"]);
    h.step();
    h.reactor.take_calls();
    h.reactor.set_clock(h.clock.clone());
    h.reactor.set_pump_delay(2 * SEC);
    let now = h.clock.now();
    let req = |pump, deadline| ActionReq {
        owner: o.clone(),
        action: TimedAction::Pump { pump, direction: Direction::Forward },
        duration: 5 * SEC,
        tag: None,
        reply: Reply::new(),
        wait_for: None,
        deadline,
    };
    let (first, second) = (req(PumpId::P1, now + 10 * SEC), req(PumpId::P2, now + SEC));
    let (r1, r2) = (first.reply.clone(), second.reply.clone());
    lock(&h.ad.requests).extend([first, second]);
    let calls = h.step();
    assert!(matches!(r1.take(), Some(Ok(()))));
    let r2 = r2.take();
    assert!(matches!(r2, Some(Err(HalError::Timeout { .. }))), "{r2:?}");
    assert_eq!(pumps(&calls).iter().filter(|p| p.2 == 5.0).map(|p| p.0).collect::<Vec<_>>(), vec![PumpId::P1], "{calls:?}");
    assert_eq!(h.reactor.late_starts(), vec![Resource::Pump(PumpId::P2)], "sent, refused by the HAL");
}

#[test]
fn pump_stops_on_unhealthy_owner_only_by_not_repeating() {
    let h = harness();
    let o = h.script("cycle", &["pump1"]);
    h.set("hw.pump1.dir", 1.0, &o);
    assert_eq!(pumps(&h.step()).len(), 1);
    h.health.set_healthy(&o, false);
    for _ in 0..10 {
        h.advance(30.0);
        let c = h.step();
        assert!(
            pumps(&c).is_empty() && count(&c, |c| matches!(c, Call::Renew { .. })) == 0,
            "{c:?}"
        );
    }
    // Stopping it is still sent.
    h.set("hw.pump1.dir", 0.0, &o);
    assert_eq!(
        pumps(&h.step()),
        vec![(PumpId::P1, Direction::Forward, 0.0)]
    );
}

#[test]
fn ledv_mixes_into_b_and_i() {
    let h = harness();
    let o = h.script("lights", &["led_b", "led_i", "led_v"]);
    h.step();
    h.set("hw.led_b.level", 0.5, &o);
    h.set("hw.led_i.level", 0.2, &o);
    h.set("hw.led_v.level", 0.5, &o);
    let c = outs(&h.step());
    assert_eq!(c.len(), 1);
    let m: std::collections::HashMap<_, _> = c[0].0.iter().copied().collect();
    // B = 0.5 + 0.5 × 0.4, I = 0.2 + 0.5 (legacy mixing).
    assert!((m[&Output::Led(Led::B)] - 0.7).abs() < 1e-12, "{m:?}");
    assert!((m[&Output::Led(Led::I)] - 0.7).abs() < 1e-12, "{m:?}");
    // Saturates at 1.
    h.set("hw.led_v.level", 1.0, &o);
    let m: std::collections::HashMap<_, _> = outs(&h.step())[0].0.iter().copied().collect();
    assert!((m[&Output::Led(Led::B)] - 0.9).abs() < 1e-12);
    assert_eq!(m[&Output::Led(Led::I)], 1.0);
    // The scale is configurable.
    h.set("hw.led_v.scale", 1.0, &o);
    let m: std::collections::HashMap<_, _> = outs(&h.step())[0].0.iter().copied().collect();
    assert_eq!(m[&Output::Led(Led::B)], 1.0);
    // Only LEDV on, others 0: B = v × scale.
    h.set("hw.led_b.level", 0.0, &o);
    h.set("hw.led_i.level", 0.0, &o);
    h.set("hw.led_v.scale", 0.4, &o);
    h.set("hw.led_v.level", 0.25, &o);
    let m: std::collections::HashMap<_, _> = outs(&h.step())[0].0.iter().copied().collect();
    assert!((m[&Output::Led(Led::B)] - 0.1).abs() < 1e-12);
    assert!((m[&Output::Led(Led::I)] - 0.25).abs() < 1e-12);
    // Releasing the namespaces resets everything to 0 and drops the lease.
    h.store.release_all(&o);
    let c = h.step();
    assert_eq!(count(&c, |c| matches!(c, Call::Release { .. })), 1);
    assert_eq!(h.reactor.live_leases(), 0);
}

#[test]
fn boot_epoch_change_reapplies_everything() {
    let h = harness();
    let o = h.script("all", &["heater", "stir", "pump1", "led_a"]);
    h.set("hw.heater.duty", 0.3, &o);
    h.set("hw.stir.level", 0.5, &o);
    h.set("hw.pump1.dir", 1.0, &o);
    h.set("hw.led_a.level", 0.1, &o);
    let first = h.step();
    assert_eq!(outs(&first).len(), 2); // heater (TTL) + one plain batch (stir, led_a)
    assert_eq!(pumps(&first).len(), 1);
    assert!(h.step().is_empty());
    // The HAL re-initialises the chips: the next lease renewal reports it.
    h.reactor.set_boot_epoch(2);
    h.advance(10.0);
    let c = h.step();
    assert_eq!(count(&c, |c| matches!(c, Call::Renew { .. })), 1, "{c:?}");
    let v = outs(&c);
    let all: Vec<(Output, f64)> = v.iter().flat_map(|(l, _)| l.clone()).collect();
    for want in [
        (Output::Heat, 0.3),
        (Output::Stir, 0.5),
        (Output::Led(Led::A), 0.1),
    ] {
        assert!(all.contains(&want), "{want:?} missing in {c:?}");
    }
    assert_eq!(
        pumps(&c),
        vec![(PumpId::P1, Direction::Forward, 60.0)],
        "pump restarted"
    );
    assert_eq!(h.store.get("hw.boot_epoch").unwrap(), Value::Int(2));
    assert_eq!(h.ad.status().boot_epoch, Some(2));
    // And not again.
    h.advance(1.0);
    assert!(outs(&h.step()).is_empty());
}

#[test]
fn boot_epoch_seen_by_info_or_spectrum_also_reapplies() {
    let h = harness();
    let o = h.script("a", &["stir"]);
    h.set("hw.stir.level", 0.5, &o);
    h.step();
    // Spectrum observer path.
    let m =
        Measure::new(h.reactor.clone(), h.clock.clone()).with_epoch_observer({
            let ad = h.ad.clone();
            Arc::new(move |e| ad.observe_boot_epoch(e))
        });
    h.reactor.set_boot_epoch(5);
    m.measure_spectrum(&[Band::Clear], 1, 10, &[]).unwrap();
    h.reactor.take_calls();
    assert_eq!(outs(&h.step()), vec![(vec![(Output::Stir, 0.5)], None)]);
    // info() path (the reactor's HAL poll).
    h.reactor.set_boot_epoch(6);
    h.ad.apply_info(&h.reactor.info().unwrap());
    let c = h.step();
    assert!(
        outs(&c).contains(&(vec![(Output::Stir, 0.5)], None)),
        "{c:?}"
    );
}

#[test]
fn hal_errors_are_retried() {
    let h = harness();
    let o = h.script("thermostat", &["heater"]);
    h.step();
    // Heater locked: rejected, nothing believed applied, retried after 2 s.
    h.reactor.fail_next(
        "set_outputs",
        HalError::HeaterLocked {
            reason: chibio_api::safety::HeaterLockReason::OverTemperature {
                ir_c: 36.5,
                cutoff_c: 36.0,
            },
        },
    );
    h.set("hw.heater.duty", 0.3, &o);
    let t0 = h.clock.now();
    let next = h.ad.step();
    assert_eq!(next, Some(t0 + 2 * SEC));
    assert!(h.ad.status().errors.contains_key("HEAT"));
    assert_eq!(
        count(&h.calls(), |c| matches!(c, Call::SetOutputs { .. })),
        1
    );
    h.advance(2.0);
    assert_eq!(
        outs(&h.step()),
        vec![(vec![(Output::Heat, 0.3)], Some(30 * SEC))]
    );
    assert!(h.ad.status().errors.is_empty());
}

#[test]
fn lease_conflict_and_device_gone() {
    let h = harness();
    h.reactor.fail_next(
        "acquire",
        HalError::LeaseConflict {
            resource: Resource::Output(Output::Stir),
            holder: "old".into(),
        },
    );
    let o = h.script("a", &["stir"]);
    h.set("hw.stir.level", 0.5, &o);
    let c = h.step();
    assert!(outs(&c).is_empty());
    assert!(h.ad.status().errors.contains_key("acquire"));
    h.advance(2.0);
    let c = h.step();
    assert_eq!(outs(&c), vec![(vec![(Output::Stir, 0.5)], None)]);
    // The device faults: leases are gone; recovery re-acquires and re-applies.
    h.reactor.fail_next(
        "renew",
        HalError::Faulted {
            device_id: h.reactor.device_id().clone(),
            reason: chibio_api::hal::FaultReason::InitFailed { detail: "x".into() },
        },
    );
    h.reactor.expire_leases();
    h.advance(10.0);
    h.step();
    assert_eq!(h.ad.status().leases, 0);
    h.advance(2.0);
    let c = h.step();
    assert_eq!(count(&c, |c| matches!(c, Call::Acquire { .. })), 1, "{c:?}");
    assert_eq!(outs(&c), vec![(vec![(Output::Stir, 0.5)], None)]);
}

/// A lease of ours that we never heard of (the HAL granted an acquire
/// whose answer was lost: a timeout, a dropped connection) blocks our own
/// re-acquire with `LeaseConflict`. Once an `info` lists it, the next
/// step releases it and the acquire goes through: the outputs are back at
/// once, not when the orphan expires. A lease of another adapters
/// instance (another process: another tag) with the same owner name is
/// left alone.
#[test]
fn an_orphan_lease_of_ours_is_released() {
    let h = harness();
    let o = h.script("a", &["stir"]);
    let orphan = h.reactor.grant(&format!("{}a", h.ad.holder_prefix()), &[Resource::Output(Output::Stir)]);
    let foreign = h.reactor.grant("dev1@zzzzzzzz/a", &[Resource::Output(Output::Uv)]);
    h.set("hw.stir.level", 0.5, &o);
    let c = h.step();
    assert_eq!(count(&c, |c| matches!(c, Call::Acquire { .. })), 1, "{c:?}");
    assert!(outs(&c).is_empty(), "{c:?}");
    assert!(h.ad.status().errors.contains_key("acquire"));
    // The HAL poll's `info`.
    h.ad.apply_info(&h.reactor.info().unwrap());
    h.advance(2.0);
    let c = h.step();
    assert!(c.contains(&Call::Release { lease: orphan }), "{c:?}");
    assert!(!c.contains(&Call::Release { lease: foreign }), "{c:?}");
    assert_eq!(outs(&c), vec![(vec![(Output::Stir, 0.5)], None)]);
    // Our own leases are never taken for orphans.
    h.ad.apply_info(&h.reactor.info().unwrap());
    h.advance(2.0);
    let c = h.step();
    assert_eq!(count(&c, |c| matches!(c, Call::Release { .. })), 0, "{c:?}");
    assert_eq!(h.ad.status().leases, 1);
}

#[test]
fn ambiguous_error_resends() {
    let h = harness();
    let o = h.script("a", &["stir"]);
    h.step();
    h.reactor.fail_next(
        "set_outputs",
        HalError::Timeout {
            message: "slow".into(),
        },
    );
    h.set("hw.stir.level", 0.5, &o);
    h.step();
    h.advance(2.0);
    assert_eq!(outs(&h.step()), vec![(vec![(Output::Stir, 0.5)], None)]);
}

#[test]
fn manual_owner_is_always_healthy_and_leased() {
    let h = harness();
    h.store
        .write("hw.heater.duty", Value::Float(0.2), Writer::Manual(&sess()))
        .unwrap();
    let c = h.step();
    assert!(matches!(&c[0], Call::Acquire { holder, .. } if *holder == format!("{}manual-t1", h.ad.holder_prefix())));
    assert_eq!(outs(&c), vec![(vec![(Output::Heat, 0.2)], Some(30 * SEC))]);
    // Giving the namespace back releases the lease and the output is safe.
    h.store.release("heater", &Owner::Manual(sess()));
    let c = h.step();
    assert_eq!(count(&c, |c| matches!(c, Call::Release { .. })), 1);
}

/// No periodic sampling (docs/datasink.md 3, review G10): the adapters read
/// the temperatures only on demand; a sensor never read keeps its default
/// in the store (it is sent as null).
#[test]
fn temperatures_are_read_only_on_demand() {
    let h = harness();
    let reads = |h: &H| count(&h.reactor.take_calls(), |c| *c == Call::ReadTemperatures);
    for _ in 0..5 {
        h.ad.step();
        h.advance(10.0);
    }
    assert_eq!(reads(&h), 0);
    assert!(!h.store.get_entry("hw.temp.ir").unwrap().1, "never written");
    h.reactor.set_temps(Temperatures {
        internal: Some(30.0),
        external: None,
        ir: Some(31.0),
        ir_glitch: false,
    });
    h.ad.read_temperatures().unwrap();
    assert_eq!(h.store.get("hw.temp.ir").unwrap(), Value::Float(31.0));
    assert!(!h.store.get_entry("hw.temp.external").unwrap().1, "a failed sensor is not written");
    // On demand.
    h.reactor.set_temps(Temperatures {
        internal: Some(30.0),
        external: Some(29.0),
        ir: Some(32.5),
        ir_glitch: false,
    });
    let t = h.ad.read_temperatures().unwrap();
    assert_eq!(t.ir, Some(32.5));
    assert_eq!(h.store.get("hw.temp.ir").unwrap(), Value::Float(32.5));
    assert_eq!(h.store.get("hw.temp.external").unwrap(), Value::Float(29.0));
    // A failed read keeps values and is reported.
    h.reactor.fail_next(
        "read_temperatures",
        HalError::Bus {
            message: "x".into(),
        },
    );
    assert!(h.ad.read_temperatures().is_err());
    assert!(h.ad.status().errors.contains_key("read_temperatures"));
    assert_eq!(h.store.get("hw.temp.ir").unwrap(), Value::Float(32.5));
    // Sensors are read-only for everyone but the runtime.
    assert!(
        h.store
            .write("hw.temp.ir", Value::Float(1.0), Writer::Api)
            .is_err()
    );
}

#[test]
fn adapter_thread_applies_and_releases_on_stop() {
    // Real clock, real thread.
    let clock = SystemClock::shared();
    let safety = SafetyConfig::default();
    let store = Store::new();
    declare_standard(
        &store,
        &safety,
        &DeviceFacts {
            id: "dev1".into(),
            slot: "M0".into(),
            led_version: 1,
            boot_epoch: 1,
        },
    )
    .unwrap();
    let reactor = MockReactor::new();
    let ad = RawAdapters::new(
        store.clone(),
        reactor.clone(),
        clock,
        Arc::new(AlwaysHealthy),
        AdapterConfig::from_safety(&safety),
    );
    let th = ad.spawn();
    store
        .write("hw.stir.level", Value::Float(0.5), Writer::Manual(&sess()))
        .unwrap();
    let wait = |f: &dyn Fn(&[Call]) -> bool| {
        for _ in 0..300 {
            if f(&reactor.calls()) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    };
    assert!(
        wait(&|c| c.iter().any(
            |c| matches!(c, Call::SetOutputs { levels, .. } if levels == &[(Output::Stir, 0.5)])
        )),
        "{:?}",
        reactor.calls()
    );
    // A later change wakes the thread without waiting for any timer.
    store
        .write("hw.led_a.level", Value::Float(0.2), Writer::Manual(&sess()))
        .unwrap();
    assert!(wait(&|c| c.iter().any(
        |c| matches!(c, Call::SetOutputs { levels, .. } if levels == &[(Output::Led(Led::A), 0.2)])
    )));
    th.stop();
    assert_eq!(reactor.live_leases(), 0, "stop releases leases");
}

// ---- measurement functions --------------------------------------------------------

fn measure(h: &H) -> Measure {
    Measure::new(h.reactor.clone(), h.clock.clone())
}

#[test]
fn measure_spectrum_requests() {
    let h = harness();
    let m = measure(&h);
    let s = m
        .measure_spectrum(&[Band::Nm510, Band::Clear], 10, 255, &[])
        .unwrap();
    assert_eq!(s.readings.len(), 2);
    let ill = [OutputLevel::new(Output::Led(Led::D), 0.1)];
    m.measure_spectrum(&[Band::Clear], 1, 100, &ill).unwrap();
    let c = h.reactor.take_calls();
    match (&c[0], &c[1]) {
        (Call::Spectrum(a), Call::Spectrum(b)) => {
            assert!(!a.exclusive_optics && a.illumination.is_empty());
            assert!(b.exclusive_optics, "illumination => exclusive optics");
            assert_eq!(b.illumination, ill);
            assert_eq!((a.gain, a.steps), (10, 255));
        }
        x => panic!("{x:?}"),
    }
}

#[test]
fn measure_od_readings_protocol() {
    let h = harness();
    let m = measure(&h);
    h.reactor.set_spectrum_fn(|_| vec![32500]);
    assert_eq!(m.measure_od_readings(4, None).unwrap(), vec![32500.0; 4]);
    let calls = h.reactor.take_calls();
    assert_eq!(calls.len(), 4);
    match &calls[0] {
        Call::Spectrum(q) => {
            assert_eq!(q.bands, vec![Band::Clear]);
            assert_eq!((q.gain, q.steps), (1, 255));
            assert!(q.exclusive_optics);
            assert_eq!(
                q.illumination,
                vec![OutputLevel::new(Output::Laser650, 0.5)]
            );
        }
        c => panic!("{c:?}"),
    }
    // 0.25 s between readings, measured on the clock: 3 pauses.
    assert!((h.clock.secs() - 0.75).abs() < 1e-9);
    // HAL errors propagate.
    h.reactor.fail_next(
        "measure_spectrum",
        HalError::Bus {
            message: "x".into(),
        },
    );
    assert!(matches!(m.measure_od_readings(1, None), Err(HalError::Bus { .. })));
}

#[test]
fn measure_fp() {
    let h = harness();
    let m = measure(&h);
    h.reactor.set_spectrum_fn(|_| vec![1000, 500, 250]);
    let r = m
        .measure_fp(
            Output::Led(Led::D),
            &[Band::Clear, Band::Nm510, Band::Nm583],
            5,
            None,
        )
        .unwrap();
    assert_eq!(r, vec![1000.0, 500.0, 250.0]);
    match &h.reactor.take_calls()[0] {
        Call::Spectrum(q) => {
            assert_eq!(
                q.illumination,
                vec![OutputLevel::new(Output::Led(Led::D), 0.1)]
            );
            assert_eq!((q.gain, q.steps, q.exclusive_optics), (5, 255, true));
        }
        c => panic!("{c:?}"),
    }
    // Explicit level.
    h.reactor.set_spectrum_fn(|_| vec![0, 7, 9]);
    let r = m
        .measure_fp(
            Output::Led(Led::E),
            &[Band::Clear, Band::Nm510, Band::Nm583],
            5,
            Some(0.3),
        )
        .unwrap();
    assert_eq!(r, vec![0.0, 7.0, 9.0]);
    // Validation.
    assert!(m.measure_fp(Output::Heat, &[Band::Clear], 1, None).is_err());
    assert!(m.measure_fp(Output::Uv, &[Band::Clear], 1, None).is_err());
    assert!(m.measure_fp(Output::Led(Led::A), &[], 1, None).is_err());
    assert!(
        m.measure_fp(Output::Led(Led::A), &[Band::Clear; 4], 1, None)
            .is_err()
    );
    assert!(
        m.measure_fp(Output::Led(Led::A), &[Band::Clear], 1, Some(1.5))
            .is_err()
    );
}

/// A manual session's outputs stop being kept alive at the session's own
/// deadline, with nobody expiring the session (the adapters thread
/// expires it): no lease renewal, no TTL refresh, no pump repeat.
#[test]
fn an_expired_manual_session_is_not_kept_alive_without_a_reaper() {
    let clock = TestClock::new();
    let safety = SafetyConfig::default();
    let store = Store::new();
    declare_standard(
        &store,
        &safety,
        &DeviceFacts {
            id: "dev1".into(),
            slot: "M0".into(),
            led_version: 1,
            boot_epoch: 1,
        },
    )
    .unwrap();
    let reactor = MockReactor::new();
    let table: ManualTable = Arc::new(Mutex::new(BTreeMap::new()));
    let ad = RawAdapters::new(
        store.clone(),
        reactor.clone(),
        clock.clone(),
        Arc::new(SessionLiveness::new(
            HealthRegistry::new(),
            table.clone(),
            clock.clone(),
        )),
        AdapterConfig::from_safety(&safety),
    );
    let calls = || {
        reactor
            .take_calls()
            .into_iter()
            .filter(|c| *c != Call::ReadTemperatures)
            .collect::<Vec<_>>()
    };
    // A session with a 25 s deadline holds the heater and pump 1.
    table
        .lock()
        .unwrap()
        .insert(sess(), clock.now() + Duration::from_secs(25));
    let w = Writer::Manual(&sess());
    store.write("hw.heater.duty", Value::Float(0.2), w).unwrap();
    store.write("hw.pump1.dir", Value::Int(1), w).unwrap();
    ad.step();
    let c = calls();
    assert!(c.iter().any(|c| matches!(c, Call::SetOutputs { .. })), "{c:?}");
    assert!(c.iter().any(|c| matches!(c, Call::RunPump { .. })), "{c:?}");
    // Alive: kept alive while the deadline is in the future.
    let mut kept = 0;
    for _ in 0..11 {
        clock.advance(Duration::from_secs(2));
        ad.step();
        kept += count(&calls(), |c| {
            matches!(c, Call::Renew { .. } | Call::SetOutputs { .. } | Call::RunPump { .. })
        });
    }
    assert!(kept > 0, "a live session is kept alive");
    // Past the deadline (t = 22 s so far; deadline 25 s) plus a margin, with
    // the session still in the store (nobody released it): nothing more.
    clock.advance(Duration::from_secs(4));
    ad.step();
    let _ = calls();
    assert_eq!(store.owner_of("heater"), Some(Owner::Manual(sess())));
    for _ in 0..30 {
        clock.advance(Duration::from_secs(2));
        ad.step();
        let c = calls();
        assert!(
            !c.iter().any(|c| matches!(
                c,
                Call::Renew { .. } | Call::SetOutputs { .. } | Call::RunPump { .. }
            )),
            "an expired session's outputs were renewed at t={}: {c:?}",
            clock.secs()
        );
    }
}

mod conc;
mod cq;
mod split;

#[test]
fn measure_od_readings_returns_the_single_readings() {
    let h = harness();
    let m = measure(&h);
    let n = std::sync::atomic::AtomicU16::new(0);
    h.reactor.set_spectrum_fn(move |_| {
        vec![1000 + 100 * n.fetch_add(1, std::sync::atomic::Ordering::SeqCst)]
    });
    assert_eq!(m.measure_od_readings(3, None).unwrap(), vec![1000.0, 1100.0, 1200.0]);
    assert!(m.measure_od_readings(0, None).is_err() && m.measure_od_readings(17, None).is_err());
}

#[test]
fn a_short_ttl_shortens_the_refresh() {
    let d = AdapterConfig::from_safety(&SafetyConfig::default());
    assert_eq!(d.renew_every(), d.lease_duration.min(Duration::from_secs(30)) / 3);
    let s = SafetyConfig { max_heat_ttl: Duration::from_secs(6), ..SafetyConfig::default() };
    let c = AdapterConfig::from_safety(&s);
    assert_eq!(c.heat_ttl, Duration::from_secs(6));
    assert_eq!(c.renew_every(), Duration::from_secs(2));
}
