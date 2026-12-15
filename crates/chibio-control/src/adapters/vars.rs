//! The standard variables of a reactor (docs/controlscripts.md, "Raw
//! variables" and "Sensors, calibration, device information"), defined in
//! [`chibio_script::stdvars`]: [`declare_standard`] registers them in a
//! [`Store`].

use chibio_api::control::ControlResult;
use chibio_api::safety::SafetyConfig;

pub use chibio_script::stdvars::{DEFAULT_LEDV_SCALE, DeviceFacts, standard_vars};

use crate::store::Store;

/// Declares the standard variables in `store`.
pub fn declare_standard(
    store: &Store,
    safety: &SafetyConfig,
    dev: &DeviceFacts,
) -> ControlResult<()> {
    store.declare_many(standard_vars(safety, dev))
}
