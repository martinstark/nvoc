//! GPU power management operations

use crate::gpu::control::Gpu;
use crate::gpu::domain::w_to_mw;
use crate::nvml::Result;

/// Returns the watts after clamping to the card's limits.
pub fn apply_power_limit<D: Gpu>(device: D, percentage: u32, dry_run: bool) -> Result<u32> {
    let target_watts = device
        .power_info()?
        .effective_watts_from_percentage(percentage);
    if !dry_run {
        device.set_power_limit(w_to_mw(target_watts))?;
    }
    Ok(target_watts)
}
