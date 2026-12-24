//! The HAL server on the simulator, through the command queue's
//! `HalClient`: the `chibio-hal` binary (`--backend sim`) on a temp socket
//! directory, and the in-process server (`server::start_sim`) where fault
//! injection is needed.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use chibio_api::hal::{
    DEFAULT_START_DEADLINE, Controller, DeviceState, DeviceSummary, FaultReason, HalAdmin, HalError, OutputLevel, Reactor, ReactorState,
    SpectrumRequest,
};
use chibio_api::ids::{Band, Direction, Led, Output, PumpId, Resource, Slot};
use chibio_cq::services::hal::{HalClient, ext_socket_path, socket_path as hal_socket};
use chibio_hal::server::{self, SimOptions};

/// A spawned `chibio-hal --backend sim`.
struct Hal {
    child: Child,
    dir: tempfile::TempDir,
}

impl Hal {
    fn spawn(extra: &[&str]) -> Hal {
        let dir = tempfile::tempdir().unwrap();
        let child = Hal::spawn_in(dir.path(), extra);
        Hal { child, dir }
    }

    fn spawn_in(dir: &Path, extra: &[&str]) -> Child {
        Command::new(env!("CARGO_BIN_EXE_chibio-hal"))
            .args(["--backend", "sim", "--socket-dir"])
            .arg(dir)
            .args(extra)
            .stderr(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    }

    fn socket(&self) -> PathBuf {
        hal_socket(self.dir.path())
    }

    fn wait_ready(&self) -> HalClient {
        let t = Instant::now();
        while !self.socket().exists() {
            assert!(t.elapsed() < Duration::from_secs(15), "socket did not appear");
            std::thread::sleep(Duration::from_millis(50));
        }
        HalClient::new(self.socket(), "test")
    }

    fn signal(&self, sig: i32) {
        // SAFETY: plain kill(2) on our own child.
        unsafe { libc::kill(self.child.id() as i32, sig) };
    }

    /// Stops the HAL and waits until every one of its threads is stopped
    /// (state `T` in /proc): kill(2) returns before the stop has reached
    /// all threads, and a request sent meanwhile may still be answered.
    fn stop(&self) {
        self.signal(libc::SIGSTOP);
        let tasks = format!("/proc/{}/task", self.child.id());
        let t = Instant::now();
        loop {
            let all = std::fs::read_dir(&tasks).unwrap().all(|e| {
                let stat = std::fs::read_to_string(e.unwrap().path().join("stat")).unwrap_or_default();
                // The state follows the ")" that ends the command name.
                stat.rsplit_once(')').is_some_and(|(_, rest)| rest.trim_start().starts_with('T'))
            });
            if all {
                return;
            }
            assert!(t.elapsed() < Duration::from_secs(5), "the HAL did not stop");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn term(&mut self) -> std::process::ExitStatus {
        self.signal(libc::SIGTERM);
        self.child.wait().unwrap()
    }
}

impl Drop for Hal {
    fn drop(&mut self) {
        self.signal(libc::SIGCONT);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn ready(client: &HalClient, slot: Slot) -> DeviceSummary {
    client.devices().unwrap().into_iter().find(|d| d.slot == slot).expect("device in slot")
}

#[test]
fn devices_scan_health_and_reads() {
    let hal = Hal::spawn(&[
        "--sim-reactors",
        "M0=49163623021729157794,M2=12296622731729157794",
        "--sim-seed",
        "7",
    ]);
    let client = hal.wait_ready();
    let devs = client.devices().unwrap();
    assert_eq!(devs.len(), 2);
    assert!(devs.iter().all(|d| d.state == DeviceState::Ready));
    let m0 = ready(&client, Slot::M0);
    assert_eq!(m0.device_id.as_str(), "49163623021729157794");
    assert_eq!(ready(&client, Slot::M2).device_id.as_str(), "12296622731729157794");

    let health = client.health().unwrap();
    assert!(health.healthy);
    assert!(health.bus.is_some() && health.watchdog.is_some());
    assert_eq!(health.slots.len(), 8);
    let info = client.hal_info().unwrap();
    assert_eq!(info.backend, chibio_api::hal::BackendKind::Sim);
    assert_eq!(info.version, env!("CARGO_PKG_VERSION"));

    let scan = client.scan().unwrap();
    assert_eq!(scan, devs);

    let r = client.device(&m0.device_id);
    let t = r.read_temperatures().unwrap();
    assert!((t.ir.unwrap() - 25.0).abs() < 1.0);
    let sp = r
        .measure_spectrum(&SpectrumRequest {
            bands: vec![Band::Clear, Band::Nm670],
            gain: 1,
            steps: 50,
            illumination: vec![OutputLevel::new(Output::Laser650, 0.5)],
            exclusive_optics: true,
        })
        .unwrap();
    assert_eq!(sp.readings.len(), 2);
    assert_eq!(sp.slot, Slot::M0);
    assert!(matches!(client.reactor(&m0.device_id).info().unwrap().state, ReactorState::Ready));
}

#[test]
fn leases_ttl_and_pumps() {
    let hal = Hal::spawn(&[]);
    let client = hal.wait_ready();
    let id = ready(&client, Slot::M0).device_id;
    let r = client.device(&id);
    let led = Output::Led(Led::A);

    let a = r.acquire("a", &[Resource::Output(led)], Duration::from_secs(10)).unwrap();
    // The same resource for another holder conflicts.
    assert!(matches!(
        r.acquire("b", &[Resource::Output(led)], Duration::from_secs(10)),
        Err(HalError::LeaseConflict { .. })
    ));
    // Without a lease nothing can be set.
    r.release(a.lease).unwrap();
    assert!(r.set_outputs(a.lease, &[OutputLevel::new(led, 0.1)], None).is_err());

    // TTL: the LED goes off by itself.
    let a = r.acquire("a", &[Resource::Output(led)], Duration::from_secs(10)).unwrap();
    r.set_outputs(a.lease, &[OutputLevel::new(led, 0.1)], Some(Duration::from_secs(1))).unwrap();
    assert_eq!(r.info().unwrap().outputs.len(), 1);
    std::thread::sleep(Duration::from_millis(1700));
    assert!(r.info().unwrap().outputs.is_empty(), "TTL expired");

    // Lease expiry: after 1 s the resource is free again.
    let b = r.acquire("short", &[Resource::Output(Output::Stir)], Duration::from_secs(1)).unwrap();
    assert!(r.acquire("other", &[Resource::Output(Output::Stir)], Duration::from_secs(1)).is_err());
    std::thread::sleep(Duration::from_millis(1700));
    assert!(r.renew(b.lease, Duration::from_secs(1)).is_err(), "expired lease");
    r.acquire("other", &[Resource::Output(Output::Stir)], Duration::from_secs(1)).unwrap();

    // A pump stops by itself.
    let p = r.acquire("pump", &[Resource::Pump(PumpId::P1)], Duration::from_secs(10)).unwrap();
    r.run_pump(p.lease, PumpId::P1, Direction::Forward, Duration::from_secs(1), None, DEFAULT_START_DEADLINE).unwrap();
    assert_eq!(r.info().unwrap().pumps.len(), 1);
    std::thread::sleep(Duration::from_millis(1500));
    assert!(r.info().unwrap().pumps.is_empty());

    // The envelope: HEAT needs a TTL.
    let h = r.acquire("heat", &[Resource::Output(Output::Heat)], Duration::from_secs(10)).unwrap();
    assert!(r.set_outputs(h.lease, &[OutputLevel::new(Output::Heat, 0.3)], None).is_err());
    assert!(r.info().unwrap().outputs.iter().all(|o| o.output != Output::Heat));
}

#[test]
fn heater_interlock_cuts_off() {
    // Starts above the cut-off of 70 °C, and cools only slowly.
    let hal = Hal::spawn(&["--sim-initial-temp", "74"]);
    let client = hal.wait_ready();
    let id = ready(&client, Slot::M0).device_id;
    let r = client.device(&id);
    let h = r.acquire("heat", &[Resource::Output(Output::Heat)], Duration::from_secs(60)).unwrap();
    r.set_outputs(h.lease, &[OutputLevel::new(Output::Heat, 1.0)], Some(Duration::from_secs(30))).unwrap();
    let t0 = Instant::now();
    let lock = loop {
        let info = r.info().unwrap();
        if let Some(l) = info.heater_lock {
            assert!(info.outputs.iter().all(|o| o.output != Output::Heat), "heater is off");
            break l;
        }
        assert!(t0.elapsed() < Duration::from_secs(25), "no cut-off");
        std::thread::sleep(Duration::from_millis(250));
    };
    println!("cut-off after {:?}: {lock:?}", t0.elapsed());
    let ir = r.read_temperatures().unwrap().ir.unwrap();
    assert!((70.0..75.0).contains(&ir), "IR {ir}");
    // Heating is refused while locked.
    assert!(r.set_outputs(h.lease, &[OutputLevel::new(Output::Heat, 0.1)], Some(Duration::from_secs(1))).is_err());
}

#[test]
fn sigterm_exits_zero_and_removes_the_sockets() {
    let mut hal = Hal::spawn(&[]);
    let client = hal.wait_ready();
    let id = ready(&client, Slot::M0).device_id;
    let r = client.device(&id);
    let l = r.acquire("t", &[Resource::Output(Output::Led(Led::A)), Resource::Output(Output::Stir)], Duration::from_secs(30)).unwrap();
    r.set_outputs(l.lease, &[OutputLevel::new(Output::Led(Led::A), 0.1), OutputLevel::new(Output::Stir, 0.5)], None).unwrap();
    let sock = hal.socket();
    let ext = ext_socket_path(hal.dir.path());
    assert!(ext.exists());
    let status = hal.term();
    assert_eq!(status.code(), Some(0));
    assert!(!sock.exists() && !ext.exists(), "sockets removed");
    assert!(client.devices().is_err(), "nobody serves any more");
}

#[test]
fn shutdown_leaves_every_output_off_and_the_watchdog_low() {
    let dir = tempfile::tempdir().unwrap();
    let mut hal = server::start_sim(Default::default(), &SimOptions::default(), dir.path()).unwrap();
    let client = HalClient::new(hal.socket().to_path_buf(), "test");
    let sim = hal.core().backend().clone();
    for slot in [Slot::M0, Slot::M2] {
        let id = ready(&client, slot).device_id;
        let r = client.device(&id);
        let l = r
            .acquire("t", &[Resource::Output(Output::Led(Led::A)), Resource::Output(Output::Stir), Resource::Output(Output::Heat)], Duration::from_secs(30))
            .unwrap();
        r.set_outputs(l.lease, &[OutputLevel::new(Output::Led(Led::A), 0.2), OutputLevel::new(Output::Stir, 0.5)], None).unwrap();
        r.set_outputs(l.lease, &[OutputLevel::new(Output::Heat, 0.3)], Some(Duration::from_secs(20))).unwrap();
        assert!(sim.output_level(slot, Output::Heat).unwrap() > 0.2);
    }
    let sock = hal.socket().to_path_buf();
    hal.stop();
    for slot in [Slot::M0, Slot::M2] {
        for o in [Output::Led(Led::A), Output::Stir, Output::Heat, Output::Uv, Output::Laser650] {
            assert_eq!(sim.output_level(slot, o).unwrap(), 0.0, "{slot} {o}");
        }
    }
    assert!(!sim.watchdog_stats().level, "watchdog pin low");
    let calls = sim.watchdog_stats().calls;
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(sim.watchdog_stats().calls, calls, "nothing toggles the watchdog any more");
    assert!(!sock.exists());
    hal.stop(); // idempotent
}

#[test]
fn a_jammed_slot_is_quarantined_and_reprobed() {
    let dir = tempfile::tempdir().unwrap();
    let hal = server::start_sim(Default::default(), &SimOptions::default(), dir.path()).unwrap();
    let client = HalClient::new(hal.socket().to_path_buf(), "test");
    let sim = hal.core().backend().clone();
    let m0 = ready(&client, Slot::M0).device_id;
    let m2 = ready(&client, Slot::M2).device_id;
    sim.set_bus_jam(Slot::M2, true);
    assert!(client.device(&m2).read_temperatures().is_err());
    let info = client.device(&m2).info().unwrap();
    assert!(matches!(info.state, ReactorState::Faulted { reason: FaultReason::BusJam { .. } }), "{:?}", info.state);
    // M0 is not affected and the watchdog keeps running.
    assert!(client.device(&m0).read_temperatures().is_ok());
    assert!(client.health().unwrap().watchdog.unwrap().kicking);
    // Unjam, re-probe by hand.
    sim.set_bus_jam(Slot::M2, false);
    let st = client.reprobe_slot(Slot::M2).unwrap();
    println!("{st:?}");
    assert!(matches!(client.device(&m2).info().unwrap().state, ReactorState::Ready));
}

#[test]
fn fault_injection_and_snapshot_over_rpc() {
    use chibio_api::backend::TempSensor;
    use chibio_api::fault::{FailKind, FaultKind, FaultSpec, FaultTarget, Schedule, SensorFault};
    let dir = tempfile::tempdir().unwrap();
    let hal = server::start_sim(Default::default(), &SimOptions::default(), dir.path()).unwrap();
    let client = HalClient::new(hal.socket().to_path_buf(), "test");
    let m0 = ready(&client, Slot::M0).device_id;
    let m2 = ready(&client, Slot::M2).device_id;

    // Ground truth.
    let snap = client.sim_snapshot(&m0).unwrap();
    assert_eq!((snap.device.clone(), snap.slot, snap.powered), (m0.clone(), Slot::M0, true));
    assert_eq!(snap.outputs.len(), 13);
    assert_eq!(snap.pumps.len(), 4);
    client.sim_set_od(&m0, 0.7).unwrap();
    assert!((client.sim_snapshot(&m0).unwrap().od - 0.7).abs() < 0.01);

    // A fixed IR reading, by device: the HAL flags 1000 as a glitch.
    let spec = FaultSpec::new(
        FaultTarget::Device { device: m2.clone() },
        FaultKind::Sensor { sensor: TempSensor::Ir, fault: SensorFault::Fixed { value: 1000.0 } },
    );
    let id = client.fault_inject(spec.clone()).unwrap();
    let list = client.fault_list().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!((list[0].id, &list[0].spec), (id, &spec));
    assert!(client.device(&m2).read_temperatures().unwrap().ir_glitch);
    assert!(!client.device(&m0).read_temperatures().unwrap().ir_glitch);

    // Slot jam by slot, count-limited failure on the bus, bad spec refused.
    let jam = client.fault_inject(FaultSpec::new(FaultTarget::Slot { slot: Slot::M0 }, FaultKind::Jam)).unwrap();
    assert!(jam > id);
    let bad = FaultSpec::new(FaultTarget::Bus, FaultKind::Jam).with_schedule(Schedule::with_probability(2.0));
    assert!(matches!(client.fault_inject(bad), Err(HalError::InvalidArgument { .. })));
    // Schedules are supported by the sim's fault engine (FAULT-TEST-PLAN.md §4.1).
    let scheduled = FaultSpec::new(FaultTarget::Bus, FaultKind::Jam).with_schedule(Schedule::for_duration(Duration::from_secs(1)));
    client.fault_inject(scheduled).unwrap();
    let unknown = FaultSpec::new(
        FaultTarget::Device { device: chibio_api::DeviceId::new("999").unwrap() },
        FaultKind::Fail { failure: FailKind::Bus, only: None },
    );
    assert!(matches!(client.fault_inject(unknown), Err(HalError::InvalidArgument { .. })));
    assert_eq!(client.fault_list().unwrap().len(), 3);

    // Clear one, then the rest.
    assert_eq!(client.fault_clear(Some(jam)).unwrap(), 1);
    assert_eq!(client.fault_clear(Some(jam)).unwrap(), 0);
    assert_eq!(client.fault_clear(None).unwrap(), 2);
    assert!(client.fault_list().unwrap().is_empty());
    assert!(!client.device(&m2).read_temperatures().unwrap().ir_glitch);
}

#[test]
fn invalid_configs_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, text: &str| {
        let p = dir.path().join(name);
        std::fs::write(&p, text).unwrap();
        p
    };
    let run = |cfg: &Path| {
        let sock = tempfile::tempdir().unwrap();
        let mut child = Hal::spawn_in(sock.path(), &["--config", cfg.to_str().unwrap()]);
        let status = child.wait().unwrap();
        assert!(!hal_socket(sock.path()).exists());
        status
    };
    // The set-point cap cannot be configured.
    let bad = write("bad.toml", "[safety]\nmax_setpoint_c = 40.0\n");
    assert_eq!(run(&bad).code(), Some(1));
    // Unknown key, syntax error, missing file.
    assert_eq!(run(&write("unknown.toml", "bogus = 1\n")).code(), Some(1));
    assert_eq!(run(&write("syntax.toml", "[safety\n")).code(), Some(1));
    assert_eq!(run(&dir.path().join("missing.toml")).code(), Some(1));
}

#[test]
fn safety_limits_from_a_config_file() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("hal.toml");
    std::fs::write(&cfg, "[safety]\nmax_stir = 0.5\n").unwrap();
    let hal = Hal::spawn(&["--config", cfg.to_str().unwrap()]);
    let h = hal.wait_ready().hal_info().unwrap();
    assert_eq!(h.safety.max_stir, 0.5);
}

#[test]
fn a_second_instance_on_the_same_socket_is_refused() {
    let hal = Hal::spawn(&[]);
    let _client = hal.wait_ready();
    let mut second = Hal::spawn_in(hal.dir.path(), &[]);
    let status = second.wait().unwrap();
    assert_eq!(status.code(), Some(1));
    // The first one is unharmed.
    assert!(HalClient::new(hal.socket(), "test").devices().is_ok());
}

/// The levels of `outputs` on `r` (0 if off).
fn levels(r: &dyn Reactor, outputs: &[Output]) -> Vec<f64> {
    let info = r.info().unwrap();
    outputs.iter().map(|o| info.outputs.iter().find(|s| s.output == *o).map_or(0.0, |s| s.level)).collect()
}

#[test]
fn a_stopped_hal_drops_an_expired_switch_on_and_applies_a_switch_off() {
    let hal = Hal::spawn(&[]);
    let client = hal.wait_ready();
    let id = ready(&client, Slot::M0).device_id;
    let r = client.device(&id);
    let (led, stir) = (Output::Led(Led::A), Output::Stir);
    let l = r
        .acquire("t", &[Resource::Output(led), Resource::Output(stir), Resource::Pump(PumpId::P1)], Duration::from_secs(60))
        .unwrap();
    r.set_outputs(l.lease, &[OutputLevel::new(stir, 0.5)], None).unwrap();
    r.run_pump(l.lease, PumpId::P1, Direction::Forward, Duration::from_secs(8), None, DEFAULT_START_DEADLINE).unwrap();
    assert_eq!(levels(&r, &[led, stir]), [0.0, 0.5]);

    // The HAL stops; on this thread's connection an "on" (mutate) and an
    // "off" (safety) wait in the socket buffer, the "on" past its deadline
    // by the time the HAL reads it.
    hal.stop();
    let short = r.with_deadline(Duration::from_millis(300));
    let on = short.set_outputs(l.lease, &[OutputLevel::new(led, 0.3)], None);
    assert!(matches!(on, Err(HalError::Timeout { .. })), "{on:?}");
    let off = short.set_outputs(l.lease, &[OutputLevel::new(stir, 0.0)], None);
    assert!(matches!(off, Err(HalError::Timeout { .. })), "{off:?}");
    // A pump stop on a fresh connection (another client: its own sequence
    // numbers) to the stopped HAL.
    let fresh = HalClient::new(hal.socket(), "fresh");
    let stop = std::thread::spawn(move || fresh.device(&id).with_deadline(Duration::from_millis(300)).stop_pumps(l.lease))
        .join()
        .unwrap();
    assert!(matches!(stop, Err(HalError::Timeout { .. })), "{stop:?}");
    hal.signal(libc::SIGCONT);

    let t = Instant::now();
    loop {
        let info = r.info().unwrap();
        let stir_off = info.outputs.iter().all(|o| o.output != stir);
        if stir_off && info.pumps.is_empty() {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(3), "the offs were not applied: {info:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(levels(&r, &[led, stir]), [0.0, 0.0], "the expired on was dropped");
}

#[test]
fn switch_offs_are_never_refused_as_stale() {
    let hal = Hal::spawn(&[]);
    let a = hal.wait_ready();
    let id = ready(&a, Slot::M0).device_id;
    let ra = a.device(&id);
    let led = Output::Led(Led::A);
    let res = [Resource::Output(led), Resource::Pump(PumpId::P1)];
    let l = ra.acquire("t", &res, Duration::from_secs(60)).unwrap();
    // Client a's numbers run ahead of client b's (both from 1).
    for _ in 0..5 {
        ra.set_outputs(l.lease, &[OutputLevel::new(led, 0.2)], None).unwrap();
    }
    ra.run_pump(l.lease, PumpId::P1, Direction::Forward, Duration::from_secs(8), None, DEFAULT_START_DEADLINE).unwrap();
    let b = HalClient::new(hal.socket(), "b");
    let rb = b.device(&id);
    // A switch-on with an older number: refused (stale, a timeout to the
    // caller) and not applied.
    let on = rb.set_outputs(l.lease, &[OutputLevel::new(led, 0.4)], None);
    assert!(matches!(on, Err(HalError::Timeout { .. })), "{on:?}");
    assert_eq!(levels(&ra, &[led]), [0.2]);
    // Switch-offs with older numbers: applied.
    rb.set_outputs(l.lease, &[OutputLevel::new(led, 0.0)], None).unwrap();
    assert_eq!(levels(&ra, &[led]), [0.0]);
    rb.run_pump(l.lease, PumpId::P1, Direction::Forward, Duration::ZERO, None, DEFAULT_START_DEADLINE).unwrap();
    assert!(ra.info().unwrap().pumps.is_empty());
    ra.run_pump(l.lease, PumpId::P1, Direction::Forward, Duration::from_secs(8), None, DEFAULT_START_DEADLINE).unwrap();
    rb.stop_pumps(l.lease).unwrap();
    assert!(ra.info().unwrap().pumps.is_empty());
    rb.release(l.lease).unwrap();
    assert!(ra.info().unwrap().leases.is_empty());
}

