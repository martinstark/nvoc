//! GPU reset operations
//!
//! Unlike other operations that bail on first error, reset attempts all
//! operations and reports individual failures. The returned error is marked
//! as printed because the report already has each failure.

use crate::constants::clocks;
use crate::gpu::control::Gpu;
use crate::gpu::guard::{self, Curve, State};
use crate::gpu::outcome::{Outcome, Report, Setting, Status};
use crate::AppError;

/// `experimental` is stricter about a curve that cannot be read.
pub fn reset_gpu_settings<D: Gpu>(
    device: D,
    dry_run: bool,
    experimental: bool,
    report: Report<'_>,
) -> Result<(), AppError> {
    let offset = Setting::GpuOffset(clocks::DEFAULT_GRAPHICS_OFFSET);
    let mut ok = true;
    let mut offset_failed = false;
    for setting in [
        // Both offsets go first, because they may only be stable with the clock lock. Setting
        // the memory offset also puts the core offset back in every curve point.
        offset,
        Setting::MemOffset(clocks::DEFAULT_MEMORY_OFFSET),
        Setting::UnlockGpuClocks,
        Setting::UnlockMemClocks,
        Setting::DefaultPowerLimit { watts: None },
    ] {
        let kept = match setting {
            _ if dry_run => None,
            Setting::MemOffset(_) if offset_failed => {
                guard::memory_keeps_points(&Curve::of(device, false))
            }
            Setting::UnlockGpuClocks => {
                guard::lock_needed(&Curve::of(device, true), offset_failed, experimental)
            }
            _ => None,
        };
        let outcome = match kept {
            Some(reason) => Outcome {
                setting,
                status: Status::Failed(reason),
            },
            None => Outcome::run(device, setting, dry_run),
        };
        let failed = matches!(outcome.status, Status::Failed(_));
        offset_failed |= failed && setting == offset;
        ok &= !failed;
        report(outcome.into());
    }
    if !dry_run {
        ok &= guard::after_reset(&Curve::of(device, false), experimental, report);
    }

    if !ok {
        return Err(AppError::printed("reset"));
    }

    Ok(())
}

/// The part of `reset --experimental` after XBAR and SYS. `clear` sets every curve point to 0
/// and also returns its warnings. It only runs if point edits are in place.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub fn reset_with_curve<D: Gpu>(
    device: D,
    dry_run: bool,
    clear: impl FnOnce() -> (Vec<String>, Result<(), String>),
    report: Report<'_>,
) -> Result<(), AppError> {
    let mut cleared = true;
    if Curve::of(device, false).state == State::Edited {
        let (warnings, result) = clear();
        warnings
            .into_iter()
            .for_each(|w| report(crate::gpu::outcome::Event::Warning(w)));
        cleared = result.is_ok();
        let status = match result {
            Ok(()) if dry_run => Status::Preview,
            Ok(()) => Status::Applied,
            Err(e) => Status::Failed(e),
        };
        let setting = Setting::ClearCurve;
        report(Outcome { setting, status }.into());
    }
    reset_gpu_settings(device, dry_run, true, report)?;
    cleared.then_some(()).ok_or(AppError::printed("curve"))
}
