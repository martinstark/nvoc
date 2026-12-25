//! GPU overclocking operations

use crate::cli::OverclockParams;
use crate::gpu::control::Gpu;
use crate::gpu::guard::{self, Curve};
use crate::gpu::outcome::{Event, Outcome, Report, Setting, Status};
use crate::AppError;

/// The requested settings in the order to write them. A core offset may only be stable with
/// its clock lock, so a lower offset goes before the clocks and any other after them.
/// If the current offset `active_khz` is not known, clocks go first. The memory offset follows
/// the core offset, because setting it puts that one back in every curve point.
pub fn ordered(params: &OverclockParams, active_khz: Option<i64>) -> Vec<Setting> {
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
        if active_khz.is_some_and(|active| i64::from(new) * 1000 < active) {
            settings.swap(0, 1);
        }
    }
    settings.into_iter().flatten().collect()
}

pub fn apply<D: Gpu>(
    device: D,
    params: &OverclockParams,
    report: Report<'_>,
) -> Result<(), AppError> {
    let curve = Curve::for_apply(params, |always| Curve::of(device, always));
    let settings = ordered(params, curve.graphics_khz());
    match guard::check(params, &curve) {
        Ok(warning) => warning.into_iter().for_each(|w| report(Event::Warning(w))),
        Err(refusal) => {
            let outcomes = settings.into_iter().map(|s| refusal.outcome(s));
            outcomes.for_each(|o| report(o.into()));
            return Err(refusal.error());
        }
    }
    let result = write_all(device, settings, params.dry_run, report);
    if !params.dry_run {
        let left = guard::read_back(&curve, || Curve::of(device, false));
        left.into_iter().for_each(|w| report(Event::Warning(w)));
    }
    result
}

/// Stops at the first failure and reports the settings after it as skipped.
pub fn write_all<D: Gpu>(
    device: D,
    settings: Vec<Setting>,
    dry_run: bool,
    report: Report<'_>,
) -> Result<(), AppError> {
    let mut result = Ok(());
    for setting in settings {
        if result.is_err() {
            let status = Status::Skipped;
            report(Outcome { setting, status }.into());
            continue;
        }
        let outcome = Outcome::run(device, setting, dry_run);
        if let Status::Failed(e) = &outcome.status {
            result = Err(AppError::msg(setting.label(), e.clone()));
        }
        report(outcome.into());
    }
    result
}
