//! The HAL server `HalCore` over the real or the simulated
//! backend, served on the HAL socket (docs/design.md, "Communication").
//!
//! [`start_real`] / [`start_sim`] return a [`RunningHal`]; [`RunningHal::stop`]
//! (also run on drop) performs the shutdown sequence:
//!
//! 1. stop serving (close the socket and every connection);
//! 2. all-off on every reactor, then stop the safety/maintenance threads and
//!    the watchdog (`HalCore::shutdown`);
//! 3. drive the watchdog pin low;
//! 4. remove the socket file;
//! 5. release the hardware lock.
//!
//! After step 2 nothing toggles the watchdog pin any more, so the reactors
//! lose power: the documented safe state.
//!
//! **Start-up order (real backend):** refuse if the legacy `app.py` runs →
//! take the hardware lock (non-blocking; refuse if held) → open `/dev/i2c-2`
//! and set up the GPIOs → refuse if a HAL already answers on the socket →
//! start the core (watchdog, boot wait, executors, initial scan) → bind the socket →
//! serve. The socket therefore exists only once the HAL is ready.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chibio_api::backend::Backend;
use chibio_api::hal::{Controller, HalAdmin, HalConfig};
use chibio_api::ids::{DeviceId, Slot};
use chibio_clock::SystemClock;
use chibio_hal_core::{HalCore, HalCoreOptions};
use chibio_rpc::runtime::RpcRuntime;
use chibio_rpc::server::{ServerHandle, serve_hal};
use chibio_rpc::{hal_socket, sock};
use chibio_sim::{ReactorConfig, SimBackend, SimBuilder};

#[cfg(target_os = "linux")]
use crate::backend::{LinuxConfig, RealBackend};
#[cfg(target_os = "linux")]
use crate::bus::BusConfig;
use crate::hwlock::HwLock;
#[cfg(target_os = "linux")]
use crate::hwlock::{HW_LOCK_PATH, legacy_running};

/// Reads and validates the HAL configuration. `None` → the defaults. An unreadable, unparsable (unknown keys are
/// errors) or invalid file is an error: the HAL refuses to start.
pub fn load_config(path: Option<&Path>) -> Result<HalConfig> {
    let cfg = match path {
        None => HalConfig::default(),
        Some(p) => {
            let text = std::fs::read_to_string(p).with_context(|| format!("cannot read config {}", p.display()))?;
            toml::from_str::<HalConfig>(&text).with_context(|| format!("invalid config {}", p.display()))?
        }
    };
    if let Err(errs) = cfg.safety.validate() {
        bail!("invalid safety configuration: {}", errs.join("; "));
    }
    Ok(cfg)
}

/// The bus timing derived from the HAL config (`i2c_retries`,
/// `i2c_backoff` × 2^(n-1), `bus_fault_after`).
#[cfg(target_os = "linux")]
pub fn bus_config(cfg: &HalConfig) -> BusConfig {
    BusConfig {
        backoff: (0..cfg.i2c_retries).map(|n| cfg.i2c_backoff * 2u32.pow(n.min(16))).collect(),
        fault_after: cfg.bus_fault_after,
        ..BusConfig::default()
    }
}

/// Options of the simulated backend.
#[derive(Clone, Debug)]
pub struct SimOptions {
    /// Occupied slots, with an optional fixed device ID.
    pub reactors: Vec<(Slot, Option<DeviceId>)>,
    pub seed: u64,
    /// Model the hardware watchdog: reactors lose power when the pin stops
    /// toggling (trip ≈ 1.7 s, as measured on the device).
    pub watchdog_powers_reactors: bool,
    /// Operations take their real-hardware durations.
    pub nominal_latency: bool,
    /// Initial reactor temperature (°C); default ambient.
    pub initial_temp_c: Option<f64>,
    /// Initial culture density (OD); default 0 (blank, no growth).
    pub initial_od: f64,
    /// Doubling time (min) of a thin culture at 37 °C; default: the simulator's.
    pub doubling_time_min: Option<f64>,
}

impl Default for SimOptions {
    fn default() -> Self {
        SimOptions {
            reactors: vec![(Slot::M0, None), (Slot::M2, None)],
            seed: 0,
            watchdog_powers_reactors: false,
            nominal_latency: false,
            initial_temp_c: None,
            initial_od: 0.0,
            doubling_time_min: None,
        }
    }
}

/// Parses `M0,M2` or `M0=<device-id>,M2`.
pub fn parse_sim_reactors(s: &str) -> Result<Vec<(Slot, Option<DeviceId>)>> {
    let mut out: Vec<(Slot, Option<DeviceId>)> = Vec::new();
    for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (slot, id) = match part.split_once('=') {
            Some((s, id)) => (s, Some(id.parse::<DeviceId>().map_err(|e| anyhow::anyhow!("{e}"))?)),
            None => (part, None),
        };
        let slot: Slot = slot.parse().map_err(|e| anyhow::anyhow!("{e}"))?;
        if out.iter().any(|(s, _)| *s == slot) {
            bail!("slot {slot} given twice");
        }
        out.push((slot, id));
    }
    Ok(out)
}

/// A running HAL server. See the module docs for the shutdown sequence.
pub struct RunningHal<B: Backend> {
    core: Arc<HalCore<B>>,
    server: Option<ServerHandle>,
    rt: Option<RpcRuntime>,
    socket: PathBuf,
    bound: bool,
    lock: Option<HwLock>,
}

impl<B: Backend> RunningHal<B> {
    /// The HAL core (in-process access, e.g. fault injection through
    /// `core().backend()` for the simulator).
    pub fn core(&self) -> &Arc<HalCore<B>> {
        &self.core
    }

    /// The socket the HAL is served on.
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// The shutdown sequence; idempotent.
    pub fn stop(&mut self) {
        if let Some(server) = self.server.take() {
            tracing::info!("stopping the RPC server");
            server.shutdown();
        }
        self.core.shutdown();
        if let Err(e) = self.core.backend().set_watchdog_pin(false) {
            tracing::warn!(error = %e, "cannot drive the watchdog pin low");
        }
        self.rt.take();
        if std::mem::take(&mut self.bound) {
            let _ = std::fs::remove_file(&self.socket);
        }
        if self.lock.take().is_some() {
            tracing::info!("hardware lock released");
        }
    }
}

impl<B: Backend> Drop for RunningHal<B> {
    fn drop(&mut self) {
        self.stop();
    }
}

fn refuse_if_served(socket: &Path) -> Result<()> {
    if std::os::unix::net::UnixStream::connect(socket).is_ok() {
        bail!("another HAL is already serving {}", socket.display());
    }
    Ok(())
}

/// Starts the core on `backend`, then binds and serves the socket.
fn start_core<B: Backend>(
    backend: Arc<B>,
    cfg: HalConfig,
    socket_dir: &Path,
    lock: Option<HwLock>,
) -> Result<RunningHal<B>> {
    let socket = hal_socket(socket_dir);
    refuse_if_served(&socket)?;
    let version = env!("CARGO_PKG_VERSION");
    tracing::info!(
        version,
        backend = ?backend.kind(),
        socket = %socket.display(),
        "chibio-hal starting"
    );
    tracing::info!(safety = ?cfg.safety, watchdog = ?cfg.watchdog, "active configuration");
    let core = Arc::new(
        HalCore::start(backend, SystemClock::shared(), cfg, HalCoreOptions::default())
            .map_err(|e| anyhow::anyhow!("HAL core did not start: {e}"))?,
    );
    // From here on, dropping `running` performs the shutdown sequence.
    let mut running = RunningHal { core: core.clone(), server: None, rt: None, socket: socket.clone(), bound: false, lock };
    let rt = RpcRuntime::new().context("RPC runtime")?;
    let listener = sock::bind(&socket).with_context(|| format!("cannot bind {}", socket.display()))?;
    running.bound = true;
    let controller: Arc<dyn Controller> = core.clone();
    let admin: Arc<dyn HalAdmin> = core;
    running.server = Some(serve_hal(&rt.handle(), listener, controller, admin).context("cannot serve the HAL")?);
    running.rt = Some(rt);
    tracing::info!(socket = %socket.display(), "HAL ready");
    Ok(running)
}

/// Starts the HAL on the real hardware. Needs the device: refuses while the
/// legacy `app.py` runs, and takes the hardware lock for the whole lifetime.
#[cfg(target_os = "linux")]
pub fn start_real(cfg: HalConfig, socket_dir: &Path) -> Result<RunningHal<RealBackend>> {
    if legacy_running() {
        bail!("the legacy app.py is running: stop it first (systemctl stop chibio-legacy)");
    }
    let lock = HwLock::try_acquire(Path::new(HW_LOCK_PATH)).map_err(|e| {
        if e.kind() == std::io::ErrorKind::WouldBlock {
            anyhow::anyhow!("the hardware lock {HW_LOCK_PATH} is held by another process")
        } else {
            anyhow::anyhow!("cannot take the hardware lock {HW_LOCK_PATH}: {e}")
        }
    })?;
    tracing::info!(lock = HW_LOCK_PATH, "hardware lock taken");
    let linux = LinuxConfig { bus: bus_config(&cfg), ..LinuxConfig::default() };
    let backend = Arc::new(RealBackend::open_linux(linux).context("cannot open the hardware (I2C, GPIO)")?);
    start_core(backend, cfg, socket_dir, Some(lock))
}

/// Starts the HAL on the simulator and the system clock.
pub fn start_sim(mut cfg: HalConfig, sim: &SimOptions, socket_dir: &Path) -> Result<RunningHal<SimBackend>> {
    if !sim.watchdog_powers_reactors && cfg.watchdog.boot_wait == HalConfig::default().watchdog.boot_wait {
        // Nothing needs the watchdog to boot: don't make every start wait 2 s.
        cfg.watchdog.boot_wait = Duration::from_millis(100);
    }
    let mut b = SimBuilder::new(SystemClock::shared()).seed(sim.seed).nominal_latency(sim.nominal_latency);
    for (slot, id) in &sim.reactors {
        let mut rc = ReactorConfig { id: id.clone(), initial_temp_c: sim.initial_temp_c, initial_od: sim.initial_od, ..ReactorConfig::default() };
        if let Some(t) = sim.doubling_time_min {
            rc.physics.mu_max_per_h = 60.0 * std::f64::consts::LN_2 / t;
        }
        b = b.reactor(*slot, rc);
    }
    if sim.watchdog_powers_reactors {
        b = b.watchdog_powers_reactors(Duration::from_millis(1700));
    }
    start_core(Arc::new(b.build()), cfg, socket_dir, None)
}
