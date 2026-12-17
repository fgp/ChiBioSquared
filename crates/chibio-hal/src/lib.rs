//! `chibio-hal`: the real hardware backend — Linux I2C and GPIO,
//! the multiplexed bus with jam detection, the chip drivers, and `FakeBus`
//! for host tests. The HAL server (core + RPC) is in `server`.
//!
//! | Module | Contents |
//! |---|---|
//! | [`i2c`] | raw SMBus transfers, `/dev/i2c-N`, error classes |
//! | [`gpio`] | sysfs outputs (watchdog, mux RESET, D-latch), sleeping |
//! | [`bus`] | multiplexer bursts, retries, jam detection, mux reset |
//! | [`drivers`] | PCA9685, AS7341, MCP9808, MLX90614, DAC, LED detection |
//! | [`backend`] | `RealBackend` / `RealSlot`: `chibio_api::backend` |
//! | [`fake`] | `FakeBus` chip models, trace, fault injection |
//! | [`panic`] | the panic hook: a HAL thread's panic aborts the process |
//!
//! Elsewhere than on Linux only the simulator is built: the server without the
//! real backend.

#[cfg(target_os = "linux")]
pub mod backend;
#[cfg(target_os = "linux")]
pub mod bus;
#[cfg(target_os = "linux")]
pub mod drivers;
#[cfg(target_os = "linux")]
pub mod fake;
#[cfg(target_os = "linux")]
pub mod gpio;
pub mod hwlock;
#[cfg(target_os = "linux")]
pub mod i2c;
pub mod ops;
pub mod panic;
pub mod server;

#[cfg(target_os = "linux")]
pub use backend::{LinuxConfig, RealBackend, RealSlot};
#[cfg(target_os = "linux")]
pub use bus::{Bus, BusConfig, BusStats};
