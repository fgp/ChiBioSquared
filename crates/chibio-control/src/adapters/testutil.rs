//! Test doubles: a manually advanced [`TestClock`] and a recording
//! [`MockReactor`]. (Deliberately independent of `chibio-sim` and
//! `chibio-hal-core`.)

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chibio_api::hal::*;
use chibio_api::ids::*;
use chibio_clock::{Clock, ClockError, EpochMs, MonoTime, Signal, WaitOutcome};

/// A single-threaded test clock. `wait_until` jumps time to the deadline
/// (never blocks), so a thread loop on it runs "instantly"; tests that drive
/// adapters by hand use [`TestClock::advance`].
#[derive(Debug)]
pub struct TestClock {
    st: Mutex<(u64, i64)>,
}

impl TestClock {
    pub fn new() -> Arc<TestClock> {
        Arc::new(TestClock {
            st: Mutex::new((0, 1_800_000_000_000)),
        })
    }
    pub fn advance(&self, d: Duration) {
        self.st.lock().unwrap().0 += d.as_nanos() as u64;
    }
    pub fn secs(&self) -> f64 {
        self.st.lock().unwrap().0 as f64 / 1e9
    }
}

impl Clock for TestClock {
    fn now(&self) -> MonoTime {
        MonoTime::from_nanos(self.st.lock().unwrap().0)
    }
    fn wall(&self) -> EpochMs {
        let g = self.st.lock().unwrap();
        EpochMs(g.1 + (g.0 / 1_000_000) as i64)
    }
    fn wait_until(&self, deadline: Option<MonoTime>, signal: Option<&Signal>) -> WaitOutcome {
        if signal.is_some_and(|s| s.is_raised()) {
            return WaitOutcome::Signalled;
        }
        let d = deadline.expect("TestClock cannot wait forever");
        let mut g = self.st.lock().unwrap();
        g.0 = g.0.max(d.as_nanos());
        WaitOutcome::DeadlineReached
    }
    fn set_system_time(&self, _wall: EpochMs) -> Result<(), ClockError> {
        Ok(())
    }
    fn boot_id(&self) -> String {
        "test-boot".into()
    }
}

/// One recorded call.
#[derive(Clone, Debug, PartialEq)]
pub enum Call {
    Acquire {
        holder: String,
        resources: Vec<Resource>,
        duration: Duration,
    },
    Renew {
        lease: LeaseId,
    },
    Release {
        lease: LeaseId,
    },
    SetOutputs {
        lease: LeaseId,
        levels: Vec<(Output, f64)>,
        ttl: Option<Duration>,
    },
    RunPump {
        lease: LeaseId,
        pump: PumpId,
        direction: Direction,
        duration: Duration,
        tag: Option<ActionTag>,
    },
    Pulse {
        lease: LeaseId,
        output: Output,
        level: f64,
        duration: Duration,
        tag: Option<ActionTag>,
    },
    StopPumps {
        lease: LeaseId,
    },
    ReadTemperatures,
    Spectrum(SpectrumRequest),
}

type SpectrumFn = Box<dyn Fn(&SpectrumRequest) -> Vec<u16> + Send>;

struct State {
    calls: Vec<Call>,
    next_lease: u64,
    leases: HashMap<LeaseId, Vec<Resource>>,
    /// The holder of each lease (listed by `info`).
    holders: HashMap<LeaseId, String>,
    boot_epoch: u64,
    errors: HashMap<&'static str, VecDeque<HalError>>,
    temps: Temperatures,
    spectrum_fn: SpectrumFn,
    /// Completions `wait_events` hands out (see `push_completion`).
    events: Vec<ActionCompletion>,
    /// How long `run_pump` takes on the clock (a slow bus; see `set_pump_delay`).
    pump_delay: Duration,
    /// The timed-action starts refused because their deadline had passed.
    late: Vec<Resource>,
}

/// A recording `Reactor` with error injection.
pub struct MockReactor {
    id: DeviceId,
    st: Mutex<State>,
    /// `wait_events` waits on this clock, if set.
    clock: std::sync::OnceLock<Arc<dyn Clock>>,
    completed: Signal,
}

impl MockReactor {
    pub fn set_clock(&self, c: Arc<dyn Clock>) {
        let _ = self.clock.set(c);
    }

    pub fn new() -> Arc<MockReactor> {
        Arc::new(MockReactor {
            id: DeviceId::new("dev1").unwrap(),
            st: Mutex::new(State {
                calls: Vec::new(),
                next_lease: 100,
                leases: HashMap::new(),
                holders: HashMap::new(),
                boot_epoch: 1,
                errors: HashMap::new(),
                temps: Temperatures {
                    internal: Some(25.0),
                    external: Some(24.0),
                    ir: Some(26.0),
                    ir_glitch: false,
                },
                spectrum_fn: Box::new(|r| vec![1000; r.bands.len()]),
                events: Vec::new(),
                pump_delay: Duration::ZERO,
                late: Vec::new(),
            }),
            clock: Default::default(),
            completed: Signal::new(),
        })
    }

    pub fn calls(&self) -> Vec<Call> {
        self.st.lock().unwrap().calls.clone()
    }
    /// Returns and clears the recorded calls.
    pub fn take_calls(&self) -> Vec<Call> {
        std::mem::take(&mut self.st.lock().unwrap().calls)
    }
    /// The next call of operation `op` fails with `err` (queued).
    pub fn fail_next(&self, op: &'static str, err: HalError) {
        self.st
            .lock()
            .unwrap()
            .errors
            .entry(op)
            .or_default()
            .push_back(err);
    }
    /// Every later `run_pump` takes `d` on the clock set with `set_clock`
    /// before it returns (queued behind slow bus traffic).
    pub fn set_pump_delay(&self, d: Duration) {
        self.st.lock().unwrap().pump_delay = d;
    }
    /// The timed-action starts (`run_pump`, `pulse`) refused because
    /// their deadline had passed when they arrived, as the HAL refuses them.
    pub fn late_starts(&self) -> Vec<Resource> {
        self.st.lock().unwrap().late.clone()
    }
    fn refuse_late(&self, r: Resource, deadline: Duration) -> HalResult<()> {
        if !deadline.is_zero() {
            return Ok(());
        }
        self.st.lock().unwrap().late.push(r);
        Err(HalError::Timeout { message: format!("{r}: the request's deadline passed before the operation started") })
    }
    pub fn set_boot_epoch(&self, e: u64) {
        self.st.lock().unwrap().boot_epoch = e;
    }
    /// Forgets every lease (as after expiry).
    pub fn expire_leases(&self) {
        let mut g = self.st.lock().unwrap();
        g.leases.clear();
        g.holders.clear();
    }
    /// Grants a lease to `holder` without a call (an acquire whose answer
    /// was lost, or another client's).
    pub fn grant(&self, holder: &str, resources: &[Resource]) -> LeaseId {
        let mut g = self.st.lock().unwrap();
        g.next_lease += 1;
        let id = LeaseId(g.next_lease);
        g.leases.insert(id, resources.to_vec());
        g.holders.insert(id, holder.into());
        id
    }
    pub fn live_leases(&self) -> usize {
        self.st.lock().unwrap().leases.len()
    }
    pub fn set_temps(&self, t: Temperatures) {
        self.st.lock().unwrap().temps = t;
    }
    /// Queues a completion for `wait_events` (its `seq` is assigned here).
    pub fn push_completion(&self, mut c: ActionCompletion) {
        let mut g = self.st.lock().unwrap();
        c.seq = g.events.len() as u64 + 1;
        g.events.push(c);
        drop(g);
        self.completed.raise();
    }
    pub fn set_spectrum_fn(&self, f: impl Fn(&SpectrumRequest) -> Vec<u16> + Send + 'static) {
        self.st.lock().unwrap().spectrum_fn = Box::new(f);
    }

    fn enter(
        &self,
        op: &'static str,
        call: Call,
    ) -> Result<std::sync::MutexGuard<'_, State>, HalError> {
        let mut g = self.st.lock().unwrap();
        g.calls.push(call);
        if let Some(e) = g.errors.get_mut(op).and_then(|q| q.pop_front()) {
            return Err(e);
        }
        Ok(g)
    }
}

fn check(g: &State, lease: LeaseId, res: &[Resource]) -> HalResult<()> {
    let covered = g
        .leases
        .get(&lease)
        .ok_or(HalError::LeaseExpired { lease })?;
    for r in res {
        if !covered.contains(r) {
            return Err(HalError::NotLeased {
                lease,
                resource: *r,
            });
        }
    }
    Ok(())
}

impl Reactor for MockReactor {
    fn device_id(&self) -> &DeviceId {
        &self.id
    }

    fn info(&self) -> HalResult<ReactorInfo> {
        let g = self.st.lock().unwrap();
        Ok(ReactorInfo {
            device_id: self.id.clone(),
            slot: Some(Slot::M0),
            state: ReactorState::Ready,
            led_version: Some(LedVersion::V1),
            boot_epoch: g.boot_epoch,
            leases: g
                .leases
                .iter()
                .map(|(id, rs)| LeaseInfo {
                    id: *id,
                    holder: g.holders.get(id).cloned().unwrap_or_default(),
                    resources: rs.clone(),
                    expires_in: Duration::from_secs(30),
                })
                .collect(),
            outputs: vec![],
            pumps: vec![],
            pulses: vec![],
            heater_lock: None,
            consecutive_failures: 0,
            last_ok: None,
        })
    }

    fn acquire(
        &self,
        holder: &str,
        resources: &[Resource],
        duration: Duration,
    ) -> HalResult<LeaseGrant> {
        let mut g = self.enter(
            "acquire",
            Call::Acquire {
                holder: holder.into(),
                resources: resources.to_vec(),
                duration,
            },
        )?;
        for r in resources {
            if let Some((_, rs)) = g.leases.iter().find(|(_, rs)| rs.contains(r)) {
                let _ = rs;
                return Err(HalError::LeaseConflict {
                    resource: *r,
                    holder: "other".into(),
                });
            }
        }
        g.next_lease += 1;
        let id = LeaseId(g.next_lease);
        g.leases.insert(id, resources.to_vec());
        g.holders.insert(id, holder.into());
        Ok(LeaseGrant {
            lease: id,
            duration,
            boot_epoch: g.boot_epoch,
        })
    }

    fn renew(&self, lease: LeaseId, duration: Duration) -> HalResult<LeaseGrant> {
        let g = self.enter("renew", Call::Renew { lease })?;
        check(&g, lease, &[])?;
        Ok(LeaseGrant {
            lease,
            duration,
            boot_epoch: g.boot_epoch,
        })
    }

    fn release(&self, lease: LeaseId) -> HalResult<()> {
        let mut g = self.enter("release", Call::Release { lease })?;
        g.holders.remove(&lease);
        g.leases
            .remove(&lease)
            .map(|_| ())
            .ok_or(HalError::LeaseExpired { lease })
    }

    fn set_outputs(
        &self,
        lease: LeaseId,
        levels: &[OutputLevel],
        ttl: Option<Duration>,
    ) -> HalResult<()> {
        let call = Call::SetOutputs {
            lease,
            levels: levels.iter().map(|l| (l.output, l.level)).collect(),
            ttl,
        };
        let g = self.enter("set_outputs", call)?;
        let res: Vec<Resource> = levels.iter().map(|l| Resource::Output(l.output)).collect();
        check(&g, lease, &res)?;
        for l in levels {
            if !(0.0..=1.0).contains(&l.level) || !l.level.is_finite() {
                return Err(HalError::invalid("level"));
            }
            if matches!(l.output, Output::Heat | Output::Uv) && l.level > 0.0 && ttl.is_none() {
                return Err(HalError::invalid("TTL required"));
            }
        }
        Ok(())
    }

    fn run_pump(
        &self,
        lease: LeaseId,
        pump: PumpId,
        direction: Direction,
        duration: Duration,
        tag: Option<ActionTag>,
        deadline: Duration,
    ) -> HalResult<()> {
        if !duration.is_zero() {
            self.refuse_late(Resource::Pump(pump), deadline)?;
        }
        let delay = self.st.lock().unwrap().pump_delay;
        if let (false, Some(c)) = (delay.is_zero(), self.clock.get()) {
            c.sleep(delay);
        }
        let g = self.enter(
            "run_pump",
            Call::RunPump {
                lease,
                pump,
                direction,
                duration,
                tag,
            },
        )?;
        check(&g, lease, &[Resource::Pump(pump)])
    }

    fn pulse(
        &self,
        lease: LeaseId,
        output: Output,
        level: f64,
        duration: Duration,
        tag: Option<ActionTag>,
        deadline: Duration,
    ) -> HalResult<()> {
        self.refuse_late(Resource::Output(output), deadline)?;
        let g = self.enter(
            "pulse",
            Call::Pulse {
                lease,
                output,
                level,
                duration,
                tag,
            },
        )?;
        check(&g, lease, &[Resource::Output(output)])?;
        if matches!(output, Output::Stir | Output::Heat)
            || !(level > 0.0 && level <= 1.0)
            || duration.is_zero()
        {
            return Err(HalError::invalid("pulse"));
        }
        Ok(())
    }

    /// Hands out the queued completions after `after_seq` at once; with none,
    /// waits (in real time) at most 50 ms, so a polling thread does not spin.
    /// Calls are not recorded.
    fn wait_events(&self, after_seq: u64, max_wait: Duration) -> HalResult<ActionEvents> {
        if let Some(c) = self.clock.get() {
            self.completed.clear();
            if !self.st.lock().unwrap().events.iter().any(|e| e.seq > after_seq) {
                c.wait_until(Some(c.now() + max_wait), Some(&self.completed));
            }
        }
        let events: Vec<ActionCompletion> = self
            .st
            .lock()
            .unwrap()
            .events
            .iter()
            .filter(|e| e.seq > after_seq)
            .cloned()
            .collect();
        if events.is_empty() && self.clock.get().is_none() {
            std::thread::sleep(max_wait.min(Duration::from_millis(50)));
        }
        Ok(ActionEvents {
            instance_id: 1,
            events,
            truncated: false,
        })
    }

    fn stop_pumps(&self, lease: LeaseId) -> HalResult<()> {
        let g = self.enter("stop_pumps", Call::StopPumps { lease })?;
        check(&g, lease, &[])
    }

    fn read_temperatures(&self) -> HalResult<Temperatures> {
        let g = self.enter("read_temperatures", Call::ReadTemperatures)?;
        Ok(g.temps.clone())
    }

    fn measure_spectrum(&self, req: &SpectrumRequest) -> HalResult<Spectrum> {
        let g = self.enter("measure_spectrum", Call::Spectrum(req.clone()))?;
        let counts = (g.spectrum_fn)(req);
        Ok(Spectrum {
            readings: req
                .bands
                .iter()
                .zip(counts)
                .map(|(b, c)| BandReading {
                    band: *b,
                    counts: c,
                })
                .collect(),
            gain: req.gain,
            steps: req.steps,
            saturated: false,
            slot: Slot::M0,
            boot_epoch: g.boot_epoch,
        })
    }
}

/// The manual session most tests use.
pub fn sess() -> chibio_api::ids::ManualSession {
    chibio_api::ids::ManualSession::new("t1").expect("valid id")
}

/// Writes `name` as the API would: raw variables as manual control in
/// [`sess`], everything else through `set_variable`'s writer.
pub fn api_write(
    store: &crate::store::Store,
    name: &str,
    v: chibio_api::vars::Value,
) -> chibio_api::control::ControlResult<chibio_api::vars::Value> {
    let ns = name.split('.').nth(1).unwrap_or("");
    if name.starts_with("hw.") && chibio_api::RAW_RESOURCES.iter().any(|(n, _)| *n == ns) {
        store.write(name, v, crate::store::Writer::Manual(&sess()))
    } else {
        store.write(name, v, crate::store::Writer::Api)
    }
}
