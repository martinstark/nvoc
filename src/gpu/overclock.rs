//! GPU overclocking operations

use crate::cli::OverclockParams;
use crate::gpu::control::Gpu;
use crate::gpu::outcome::{Outcome, Report, Setting, Status};
use crate::AppError;

/// Stops at the first failure and reports the settings after it as skipped.
pub fn apply<D: Gpu>(
    device: D,
    params: &OverclockParams,
    report: Report<'_>,
) -> Result<(), AppError> {
    let settings = [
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
    let mut result = Ok(());
    for setting in settings.into_iter().flatten() {
        if result.is_err() {
            report(Outcome {
                setting,
                status: Status::Skipped,
            });
            continue;
        }
        let outcome = Outcome::run(device, setting, params.dry_run);
        if let Status::Failed(e) = &outcome.status {
            result = Err(AppError::new(setting.label(), e.clone()));
        }
        report(outcome);
    }
    result
}
