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

/// What an apply writes through NVML, and what that does to an edited curve.
pub struct Plan {
    pub settings: Vec<Setting>,
    /// Set the core offset to 0 before anything else. Some points have more than the new
    /// offset and some less, so no single write is safe with both clock locks.
    zero_first: bool,
    replaced_by: Option<&'static str>,
}

impl Plan {
    pub fn new(params: &OverclockParams, curve: &Curve) -> Self {
        let offset = params.graphics_offset.filter(|_| params.clocks.is_some());
        let zero_first = offset.is_some_and(|mhz| curve.mixed_around(mhz));
        let active_khz = curve.active_khz().filter(|_| !zero_first);
        Self {
            settings: ordered(params, active_khz),
            zero_first,
            replaced_by: guard::replaced_by(params, curve),
        }
    }

    /// What the results of a dry run do not show.
    pub fn preview_warnings(&self) -> Vec<String> {
        let replaced = self.replaced_by.map(|option| {
            format!("{option} would replace your curve edits, apply the curve again")
        });
        let zero = self.zero_first.then(|| {
            "the core offset would be 0 while the clocks are set, and get its new value after that"
                .to_owned()
        });
        replaced.into_iter().chain(zero).collect()
    }

    /// Stops at the first failure and reports the settings after it as skipped.
    pub fn write<D: Gpu>(
        &self,
        device: D,
        dry_run: bool,
        report: Report<'_>,
    ) -> Result<(), AppError> {
        let mut result = Ok(());
        let mut not_zeroed = None;
        let mut at_zero = false;
        if self.zero_first && !dry_run {
            match Outcome::run(device, Setting::GpuOffset(0), false).status {
                Status::Failed(e) => {
                    let e = format!("setting it to 0 first failed: {e}");
                    result = Err(AppError::msg(Setting::GpuOffset(0).label(), e.clone()));
                    not_zeroed = Some(e);
                }
                _ => at_zero = true,
            }
        }
        for &setting in &self.settings {
            let is_core = matches!(setting, Setting::GpuOffset(_));
            if result.is_err() {
                let error = not_zeroed.take_if(|_| is_core);
                let status = error.map_or(Status::Skipped, Status::Failed);
                report(Outcome { setting, status }.into());
                continue;
            }
            let mut outcome = Outcome::run(device, setting, dry_run);
            if let Status::Failed(e) = &mut outcome.status {
                if at_zero {
                    *e += ", after the core offset was set to 0";
                }
                result = Err(AppError::msg(setting.label(), e.clone()));
            }
            report(outcome.into());
            at_zero &= !is_core;
        }
        result
    }
}

pub fn apply<D: Gpu>(
    device: D,
    params: &OverclockParams,
    report: Report<'_>,
) -> Result<(), AppError> {
    let curve = Curve::for_apply(params, |always| Curve::of(device, always));
    let plan = Plan::new(params, &curve);
    let mut warn = |warning| report(Event::Warning(warning));
    match guard::check(params, &curve) {
        Ok(warning) => warning.into_iter().for_each(&mut warn),
        Err(refusal) => {
            let outcomes = plan.settings.into_iter().map(|s| refusal.outcome(s));
            outcomes.for_each(|o| report(o.into()));
            return Err(AppError::msg("mem offset", refusal.text));
        }
    }
    if params.dry_run {
        plan.preview_warnings().into_iter().for_each(warn);
        return plan.write(device, true, report);
    }
    let result = plan.write(device, false, report);
    let left = guard::read_back(params, &curve, || Curve::of(device, false));
    left.into_iter().for_each(|w| report(Event::Warning(w)));
    result
}
