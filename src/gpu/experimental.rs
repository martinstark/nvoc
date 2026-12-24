//! Clock queries use the verified NVML owner. Legacy operations keep their own handles.
use super::{
    domain::{mw_to_w, PowerInfo},
    outcome::{apply_text, reset_text, Line},
    resolve_with,
};
use crate::{
    cli::{Devices, OverclockParams},
    rm::{self, Installed, Selected},
    AppError,
};

fn error(message: String) -> AppError {
    AppError::msg("experimental", message)
}

fn print(lines: Vec<Line>) {
    lines.into_iter().for_each(Line::print);
}

fn request(params: &OverclockParams) -> rm::Request {
    rm::Request::Set {
        xbar_mhz: params.xbar_offset,
        sys_mhz: params.sys_offset,
        xbar_mv: params.xbar_msvdd,
        sys_mv: params.sys_msvdd,
    }
}

pub(crate) fn preview(spec: &Devices, params: &OverclockParams) -> Result<(), AppError> {
    preview_with(
        Installed::open().map_err(error)?,
        spec,
        params,
        rm::preview::offsets,
    )
}

pub(crate) fn preview_with(
    owner: Installed,
    spec: &Devices,
    params: &OverclockParams,
    plan: impl Fn(Selected<'_>, rm::Request) -> Result<String, String>,
) -> Result<(), AppError> {
    let offset = request(params);
    each(owner, spec, |device| {
        plan(device, offset).and_then(|description| {
            println!("{description}");
            if let Some((min, max)) = params.clocks {
                println!("clocks: {min}-{max}MHz (dry run)");
            }
            if let Some(value) = params.graphics_offset {
                println!("gpu offset: {value:+}MHz (dry run)");
            }
            if let Some(value) = params.memory_offset {
                println!("mem offset: {value:+}MHz (dry run)");
            }
            if let Some(percent) = params.power_limit {
                let watts = target_power(device, percent)?;
                println!("power limit: {percent}% ({watts}W) (dry run)");
            }
            Ok(())
        })
    })
}

fn each(
    owner: Installed,
    spec: &Devices,
    mut operation: impl FnMut(Selected<'_>) -> Result<(), String>,
) -> Result<(), AppError> {
    let result = (|| {
        let devices = resolve_with(
            spec,
            owner.count().map_err(error)?,
            |index| owner.by_index(index).map_err(error),
            |uuid| owner.by_uuid(uuid).map_err(error),
            |device| device.name().map_err(error),
        )?;
        if devices.is_empty() {
            return Err(error("no devices selected".into()));
        }
        let mut failed = false;
        for (index, device) in devices {
            let name = device.name().unwrap_or_else(|_| "unknown".into());
            println!("gpu {index}: {name}");
            let result = operation(device);
            if let Err(message) = result {
                eprintln!("error[gpu {index}]: {message}");
                failed = true;
            }
        }
        if failed {
            return Err(AppError::printed("aggregate"));
        }
        Ok(())
    })();
    if let Err(cleanup) = owner.close() {
        if result.is_ok() {
            return Err(error(cleanup));
        }
        eprintln!("error[experimental cleanup]: {cleanup}");
    }
    result
}

pub(crate) fn apply(spec: &Devices, params: &OverclockParams) -> Result<(), AppError> {
    let owner = Installed::open().map_err(error)?;
    let mixed = params.clocks.is_some()
        || params.graphics_offset.is_some()
        || params.memory_offset.is_some()
        || params.power_limit.is_some();
    let _legacy = mixed.then(super::init_with_cleanup).transpose()?;
    each(owner, spec, |device| {
        let uuid = device.uuid()?;
        rm::with_gpu_lock(&uuid, |lock| {
            let offset = request(params);
            let power = params
                .power_limit
                .map(|pct| target_power(device, pct))
                .transpose()?
                .map(super::domain::w_to_mw);
            let offsets = [params.graphics_offset, params.memory_offset];
            let mut applied = false;
            let plan = rm::set_offset(device, lock, offset, offsets, power, || {
                if mixed {
                    let dev = crate::nvml::device_get_handle_by_uuid(&uuid)
                        .map_err(|e| e.user_message().to_string())?;
                    super::validation::validate_blackwell_architecture(dev)
                        .map_err(|e| e.user_message().to_string())?;
                    super::overclock::apply(dev, params, &mut |o| print(apply_text(&o)))
                        .map_err(|e| format!("{e}, skipping experimental offsets"))?;
                    applied = true;
                }
                Ok(())
            })
            .map_err(|e| {
                if applied {
                    format!("ordinary settings applied, {e}")
                } else {
                    e
                }
            })?;
            for line in plan.report {
                println!("{line}");
            }
            Ok(())
        })
        .map_err(|e| e.to_string())?
    })
}

pub(crate) fn reset(spec: &Devices, dry_run: bool) -> Result<(), AppError> {
    // Failure to open the private RM path must not short-circuit NVML reset.
    let owner = Installed::open();
    let result = (|| {
        let _cleanup = super::init_with_cleanup()?;
        let devices = super::resolve_devices(spec)?;
        if devices.is_empty() {
            return Err(error("no devices selected".into()));
        }
        let ok = crate::for_each_device(&devices, &Line::print, |idx, dev| {
            let name = crate::nvml::device_get_name(dev).unwrap_or_else(|_| "unknown".into());
            println!("gpu {idx}: {name}");
            let uuid = crate::nvml::device_get_uuid(dev).map_err(|e| AppError::new("device", e))?;
            let select = || {
                let (_, selected) = owner.as_ref().map_err(Clone::clone)?.by_uuid(&uuid)?;
                if !selected.uuid()?.eq_ignore_ascii_case(&uuid) {
                    return Err("GPU identity mismatch".to_owned());
                }
                Ok(selected)
            };
            let ordinary =
                || super::reset::reset_gpu_settings(dev, dry_run, &mut |o| print(reset_text(&o)));
            if dry_run {
                return reset_both(
                    idx,
                    || {
                        println!("{}", rm::preview::offsets(select()?, rm::Request::Reset)?);
                        Ok(())
                    },
                    ordinary,
                );
            }
            rm::with_gpu_lock(&uuid, |lock| {
                let mut expected = None;
                let result = reset_both(
                    idx,
                    || {
                        let plan = rm::set_offset(
                            select()?,
                            lock,
                            rm::Request::Reset,
                            [None; 2],
                            None,
                            || Ok(()),
                        )?;
                        expected = Some(plan);
                        Ok(())
                    },
                    ordinary,
                );
                if let Some(plan) = expected {
                    select()
                        .and_then(|gpu| rm::preview::verify_reset(gpu, &plan))
                        .map_err(error)?;
                    for line in plan.report {
                        println!("{line}");
                    }
                }
                result
            })
            .map_err(AppError::from)?
        });
        if ok {
            Ok(())
        } else {
            Err(AppError::printed("aggregate"))
        }
    })();
    if let Ok(owner) = owner {
        owner.close().map_err(error)?;
    }
    result
}

fn target_power(device: Selected<'_>, percent: u32) -> Result<u32, String> {
    let [limit_watts, default_watts, min_watts, max_watts] = device.power_mw()?.map(mw_to_w);
    let watts = PowerInfo {
        limit_watts,
        default_watts,
        min_watts,
        max_watts,
    }
    .effective_watts_from_percentage(percent);
    Ok(watts)
}

pub(crate) fn reset_both(
    idx: u32,
    experimental: impl FnOnce() -> Result<(), String>,
    ordinary: impl FnOnce() -> Result<(), AppError>,
) -> Result<(), AppError> {
    let experimental = experimental().map_err(|e| {
        eprintln!("error[gpu {idx} experimental]: {e}");
        AppError::printed("experimental")
    });
    let nvml = ordinary();
    experimental.and(nvml)
}

#[test]
fn experimental_reset_always_runs_ordinary_reset_after_experimental() {
    use std::cell::Cell;
    for (experimental_ok, nvml_ok) in [(false, true), (true, false), (false, false), (true, true)] {
        let calls = Cell::new(0);
        let result = reset_both(
            0,
            || {
                calls.set(1);
                experimental_ok
                    .then_some(())
                    .ok_or("experimental reset failed".to_owned())
            },
            || {
                assert_eq!(calls.get(), 1);
                calls.set(2);
                nvml_ok.then_some(()).ok_or(AppError::printed("reset"))
            },
        );
        assert_eq!(calls.get(), 2);
        assert_eq!(result.is_ok(), experimental_ok && nvml_ok);
    }
}
