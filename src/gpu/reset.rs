//! GPU reset operations
//!
//! Unlike other operations that bail on first error, reset attempts all
//! operations and reports individual failures. The returned error is marked
//! as printed because the report already has each failure.

use crate::constants::clocks;
use crate::gpu::control::Gpu;
use crate::gpu::outcome::{Outcome, Report, Setting, Status};
use crate::AppError;

pub fn reset_gpu_settings<D: Gpu>(
    device: D,
    dry_run: bool,
    report: Report<'_>,
) -> Result<(), AppError> {
    let mut ok = true;
    for setting in [
        // First, because the offset may only be stable with the clock lock.
        Setting::GpuOffset(clocks::DEFAULT_GRAPHICS_OFFSET),
        Setting::UnlockGpuClocks,
        Setting::UnlockMemClocks,
        Setting::MemOffset(clocks::DEFAULT_MEMORY_OFFSET),
        Setting::DefaultPowerLimit { watts: None },
    ] {
        let outcome = Outcome::run(device, setting, dry_run);
        ok &= !matches!(outcome.status, Status::Failed(_));
        report(outcome);
    }

    if !ok {
        return Err(AppError::printed("reset"));
    }

    Ok(())
}
