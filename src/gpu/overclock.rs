//! GPU overclocking operations

use crate::cli::OverclockParams;
use crate::gpu::control::Gpu;
use crate::gpu::outcome::{Outcome, Report, Setting, Status};
use crate::AppError;

/// The requested settings in the order to write them. A core offset may only be stable with
/// its clock lock, so a lower offset goes before the clocks and any other after them.
/// `current_offset` is only called if both are requested. If it is `None`, clocks go first.
pub fn ordered(
    params: &OverclockParams,
    current_offset: impl FnOnce() -> Option<i32>,
) -> Vec<Setting> {
    let mut settings = [
        params
            .clocks
            .map(|(min, max)| Setting::LockGpuClocks { min, max }),
        params.graphics_offset.map(Setting::GpuOffset),
        params.memory_offset.map(Setting::MemOffset),
        params.power_limit.map(|percent| Setting::PowerLimit {
            percent,
            watts: None,
        }),
    ];
    if let (Some(_), Some(new)) = (params.clocks, params.graphics_offset) {
        if current_offset().is_some_and(|current| new < current) {
            settings.swap(0, 1);
        }
    }
    settings.into_iter().flatten().collect()
}

/// Stops at the first failure and reports the settings after it as skipped.
pub fn apply<D: Gpu>(
    device: D,
    params: &OverclockParams,
    report: Report<'_>,
) -> Result<(), AppError> {
    let mut result = Ok(());
    for setting in ordered(params, || device.gpu_offset().ok()) {
        if result.is_err() {
            report(Outcome {
                setting,
                status: Status::Skipped,
            });
            continue;
        }
        let outcome = Outcome::run(device, setting, params.dry_run);
        if let Status::Failed(e) = &outcome.status {
            result = Err(AppError::msg(setting.label(), e.clone()));
        }
        report(outcome);
    }
    result
}
