//! Clock queries use the verified NVML owner. Legacy operations keep their own handles.
use super::{
    control::Gpu,
    domain::{mw_to_w, w_to_mw, PowerInfo},
    outcome::{apply_text, reset_text, Domain, GpuResult, Line, Outcome, Report, Setting, Status},
    overclock::ordered,
    resolve_with,
};
use crate::{
    cli::{Devices, OverclockParams},
    nvml::NvmlDevice,
    rm::{self, preview::Preview, GroupError, Installed, Selected, Written},
    AppError, ErrorKind,
};

fn error(message: String) -> AppError {
    AppError::msg("experimental", message)
}

fn request(params: &OverclockParams) -> rm::Request {
    rm::Request::Set {
        xbar_mhz: params.xbar_offset,
        sys_mhz: params.sys_offset,
        xbar_mv: params.xbar_msvdd,
        sys_mv: params.sys_msvdd,
    }
}

/// The XBAR and SYS settings of an apply.
fn group(params: &OverclockParams) -> Vec<Setting> {
    [
        (Domain::XbarOffset, params.xbar_offset),
        (Domain::XbarMsvdd, params.xbar_msvdd),
        (Domain::SysOffset, params.sys_offset),
        (Domain::SysMsvdd, params.sys_msvdd),
    ]
    .into_iter()
    .filter_map(|(domain, value)| Some(Setting::Domain(domain, value?)))
    .collect()
}

/// Text is emitted as it happens. JSON only keeps the outcomes.
pub(crate) enum Sink<'a> {
    Text(&'a dyn Fn(Line)),
    Json(&'a mut Vec<Outcome>),
}

impl Sink<'_> {
    fn emit(&self, line: Line) {
        if let Self::Text(emit) = self {
            emit(line);
        }
    }

    fn report(&mut self, outcome: Outcome, text: fn(&Outcome) -> Vec<Line>) {
        match self {
            Self::Text(emit) => text(&outcome).into_iter().for_each(emit),
            Self::Json(results) => results.push(outcome),
        }
    }

    /// Text shows the group in its own words.
    fn group(&mut self, settings: Vec<Setting>, status: Status) {
        if let Self::Json(results) = self {
            results.extend(outcomes(settings, status));
        }
    }

    /// A reset only knows the status of the group at the end, but starts with it.
    fn group_first(&mut self, settings: Vec<Setting>, status: Status) {
        if let Self::Json(results) = self {
            results.splice(0..0, outcomes(settings, status));
        }
    }

    fn skip(&mut self, settings: Vec<Setting>) {
        self.group(settings, Status::Skipped);
    }

    /// `error` is also in a failed outcome, which only JSON shows.
    fn in_outcome(&self, error: AppError) -> AppError {
        match self {
            Self::Text(_) => error,
            Self::Json(_) => error.reported(),
        }
    }
}

fn outcomes(settings: Vec<Setting>, status: Status) -> impl Iterator<Item = Outcome> {
    settings.into_iter().map(move |setting| Outcome {
        setting,
        status: status.clone(),
    })
}

/// Ends every error of a group that may have been written. Documented for programs.
const MAYBE_WRITTEN: &str = ", the offsets may have been written";

fn group_status(error: &GroupError) -> Status {
    match error.written {
        Written::No => Status::Failed(error.reason.clone()),
        Written::Unknown => Status::Failed(format!("{}{MAYBE_WRITTEN}", error.reason)),
        Written::Yes => Status::Applied,
    }
}

fn open() -> Result<Installed, AppError> {
    Installed::open().map_err(|e| error(e).or_kind(ErrorKind::Driver))
}

pub(crate) fn preview(
    spec: &Devices,
    params: &OverclockParams,
    json: Option<&mut Vec<GpuResult>>,
) -> Result<(), AppError> {
    preview_with(
        open()?,
        spec,
        params,
        json,
        &Line::print,
        rm::preview::offsets,
    )
}

pub(crate) fn preview_with(
    owner: Installed,
    spec: &Devices,
    params: &OverclockParams,
    json: Option<&mut Vec<GpuResult>>,
    emit: &dyn Fn(Line),
    plan: impl Fn(Selected<'_>, rm::Request) -> Result<Preview, GroupError>,
) -> Result<(), AppError> {
    each(owner, spec, json, emit, |device, sink| {
        let power = params.power_limit.map(|pct| target_power(device, pct));
        let power = power.transpose();
        // A real run needs it first. Text shows the plan and the other settings anyway.
        if let (Sink::Json(_), Err(e)) = (&*sink, &power) {
            return Err(power_failed(params, sink, e.clone()));
        }
        let preview = match plan(device, request(params)) {
            Ok(preview) => preview,
            Err(e) => {
                sink.group(group(params), group_status(&e));
                sink.skip(ordered(params, || None));
                return Err(sink.in_outcome(error(e.to_string())));
            }
        };
        sink.emit(Line::Out(preview.text));
        let current_offset = || device.tuning().ok().map(|([graphics, _], _)| graphics);
        for mut setting in ordered(params, current_offset) {
            if let Setting::PowerLimit { watts, .. } = &mut setting {
                *watts = power.clone().map_err(error)?;
            }
            let status = Status::Preview;
            sink.report(Outcome { setting, status }, apply_text);
        }
        sink.group(group(params), Status::Preview);
        Ok(())
    })
}

pub(crate) fn each(
    owner: Installed,
    spec: &Devices,
    mut json: Option<&mut Vec<GpuResult>>,
    emit: &dyn Fn(Line),
    mut operation: impl FnMut(Selected<'_>, &mut Sink<'_>) -> Result<(), AppError>,
) -> Result<(), AppError> {
    let as_json = json.is_some();
    let result = (|| {
        let devices = resolve_with(
            spec,
            owner.count().map_err(error)?,
            |index| owner.by_index(index).map_err(error),
            |uuid| owner.by_uuid(uuid).map_err(error),
            |device| device.name().map_err(error),
        )
        .map_err(|e| e.or_kind(ErrorKind::Device))?;
        if devices.is_empty() {
            return Err(error("no devices selected".into()).or_kind(ErrorKind::Device));
        }
        let mut failed = false;
        for (index, device) in devices {
            if let Some(gpus) = &mut json {
                let uuid = device.uuid().ok();
                let mut results = Vec::new();
                let error = operation(device, &mut Sink::Json(&mut results)).err();
                failed |= error.is_some();
                gpus.push(GpuResult {
                    index,
                    uuid,
                    results,
                    error,
                });
                continue;
            }
            let name = device.name().unwrap_or_else(|_| "unknown".into());
            emit(Line::Out(format!("gpu {index}: {name}")));
            if let Err(e) = operation(device, &mut Sink::Text(emit)) {
                emit(Line::Err(format!("error[gpu {index}]: {}", e.text())));
                failed = true;
            }
        }
        if failed {
            return Err(AppError::printed("aggregate"));
        }
        Ok(())
    })();
    match (result, owner.close()) {
        (result, Ok(())) => result,
        (Ok(()), Err(cleanup)) => Err(error(cleanup)),
        (Err(e), Err(cleanup)) if as_json => Err(with_cleanup(e, cleanup)),
        (Err(e), Err(cleanup)) => {
            emit(Line::Err(format!("error[experimental cleanup]: {cleanup}")));
            Err(e)
        }
    }
}

/// The document has one place for an error that is not about a GPU.
pub(crate) fn with_cleanup(e: AppError, cleanup: String) -> AppError {
    if e.printed {
        return error(cleanup);
    }
    error(format!("{}, cleanup failed: {cleanup}", e.text())).or_kind(e.kind)
}

pub(crate) fn apply(
    spec: &Devices,
    params: &OverclockParams,
    json: Option<&mut Vec<GpuResult>>,
) -> Result<(), AppError> {
    let owner = open()?;
    let mixed = !ordered(params, || None).is_empty();
    let _legacy = mixed.then(super::init_with_cleanup).transpose()?;
    each(owner, spec, json, &Line::print, |device, sink| {
        let uuid = device
            .uuid()
            .map_err(|e| error(e).or_kind(ErrorKind::Device))?;
        rm::with_gpu_lock(&uuid, |lock| {
            apply_one(
                params,
                sink,
                |percent| target_power(device, percent),
                || {
                    let dev = crate::nvml::device_get_handle_by_uuid(&uuid)?;
                    dev.validate()?;
                    Ok(dev)
                },
                |power_mw, ordinary| {
                    let offsets = [params.graphics_offset, params.memory_offset];
                    rm::set_offset(device, lock, request(params), offsets, power_mw, ordinary)
                        .map(|plan| plan.report)
                },
            )
        })?
    })
}

/// Nothing is tried without the power target.
fn power_failed(params: &OverclockParams, sink: &mut Sink<'_>, e: String) -> AppError {
    let (power, others) = ordered(params, || None)
        .into_iter()
        .partition(|s| matches!(s, Setting::PowerLimit { .. }));
    sink.group(power, Status::Failed(e.clone()));
    sink.skip(others);
    sink.skip(group(params));
    sink.in_outcome(error(e))
}

/// `set` writes the group and runs the ordinary settings, its second argument, before that.
/// It returns the lines to show.
pub(crate) fn apply_one<D: Gpu>(
    params: &OverclockParams,
    sink: &mut Sink<'_>,
    target_power: impl FnOnce(u32) -> Result<u32, String>,
    open: impl Fn() -> crate::nvml::Result<D>,
    set: impl FnOnce(
        Option<u32>,
        &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<Vec<String>, GroupError>,
) -> Result<(), AppError> {
    #[derive(PartialEq)]
    enum Ordinary {
        NotRun,
        Unopened(ErrorKind),
        Failed,
        Applied,
    }

    let settings = ordered(params, || None);
    let power = match params.power_limit.map(target_power).transpose() {
        Ok(watts) => watts.map(w_to_mw),
        Err(e) => return Err(power_failed(params, sink, e)),
    };
    let mut ordinary = Ordinary::NotRun;
    let result = set(power, &mut || {
        if settings.is_empty() {
            return Ok(());
        }
        let dev = open().map_err(|e| {
            ordinary = Ordinary::Unopened(ErrorKind::from(&e));
            e.user_message().to_string()
        })?;
        ordinary = Ordinary::Failed;
        super::overclock::apply(dev, params, &mut |o| sink.report(o, apply_text))
            .map_err(|e| format!("{e}, skipping experimental offsets"))?;
        ordinary = Ordinary::Applied;
        Ok(())
    });
    let e = match result {
        Ok(lines) => {
            sink.group(group(params), Status::Applied);
            lines
                .into_iter()
                .for_each(|line| sink.emit(Line::Out(line)));
            return Ok(());
        }
        Err(e) => e,
    };
    let text = if ordinary == Ordinary::Applied {
        format!("ordinary settings applied, {e}")
    } else {
        e.to_string()
    };
    match ordinary {
        Ordinary::Unopened(kind) => {
            return Err(error(text).or_kind(kind).or_kind(ErrorKind::Device))
        }
        Ordinary::Failed => {
            sink.skip(group(params));
            // The results only have the error of the ordinary setting.
            if let (Sink::Json(_), Some(unclosed)) = (&*sink, e.unclosed) {
                return Err(error(unclosed));
            }
        }
        Ordinary::NotRun => {
            sink.group(group(params), group_status(&e));
            sink.skip(settings);
        }
        Ordinary::Applied => sink.group(group(params), group_status(&e)),
    }
    Err(if e.written == Written::Yes {
        error(text)
    } else {
        sink.in_outcome(error(text))
    })
}

pub(crate) fn reset(
    spec: &Devices,
    dry_run: bool,
    json: Option<&mut Vec<GpuResult>>,
) -> Result<(), AppError> {
    // Failure to open the private RM path must not short-circuit NVML reset.
    let owner = Installed::open();
    let as_json = json.is_some();
    let result = (|| {
        let _cleanup = super::init_with_cleanup()?;
        let devices = super::resolve_devices(spec)?;
        if devices.is_empty() {
            return Err(error("no devices selected".into()).or_kind(ErrorKind::Device));
        }
        let ok = reset_each(
            &devices,
            json,
            &Line::print,
            |idx, dev: NvmlDevice, sink| {
                let uuid = crate::nvml::device_get_uuid(dev)
                    .map_err(|e| AppError::new("device", e).or_kind(ErrorKind::Device))?;
                let select = || {
                    let (_, selected) = owner.as_ref().map_err(Clone::clone)?.by_uuid(&uuid)?;
                    if !selected.uuid()?.eq_ignore_ascii_case(&uuid) {
                        return Err("GPU identity mismatch".to_owned());
                    }
                    Ok(selected)
                };
                let ordinary =
                    |report: Report<'_>| super::reset::reset_gpu_settings(dev, dry_run, report);
                if dry_run {
                    let preview = |sink: &mut Sink<'_>| {
                        let preview = rm::preview::offsets(select()?, rm::Request::Reset)?;
                        sink.emit(Line::Out(preview.text));
                        Ok((preview.targets, ()))
                    };
                    return reset_one(idx, true, sink, preview, ordinary, |()| Ok(Vec::new()));
                }
                rm::with_gpu_lock(&uuid, |lock| {
                    let set = |_: &mut Sink<'_>| {
                        let request = rm::Request::Reset;
                        let plan =
                            rm::set_offset(select()?, lock, request, [None; 2], None, || Ok(()))?;
                        Ok((plan.settings(), plan))
                    };
                    reset_one(idx, false, sink, set, ordinary, |plan| {
                        rm::preview::verify_reset(select()?, &plan)?;
                        Ok(plan.report)
                    })
                })?
            },
        );
        if ok {
            Ok(())
        } else {
            Err(AppError::printed("aggregate"))
        }
    })();
    match (result, owner.map_or(Ok(()), Installed::close)) {
        (result, Ok(())) => result,
        (Err(e), Err(cleanup)) if as_json => Err(with_cleanup(e, cleanup)),
        (_, Err(cleanup)) => Err(error(cleanup)),
    }
}

pub(crate) fn reset_each<D: Gpu>(
    devices: &[(u32, D)],
    json: Option<&mut Vec<GpuResult>>,
    emit: &dyn Fn(Line),
    mut operation: impl FnMut(u32, D, &mut Sink<'_>) -> Result<(), AppError>,
) -> bool {
    if let Some(gpus) = json {
        return crate::collect(devices, gpus, |idx, dev, results| {
            operation(idx, dev, &mut Sink::Json(results))
        });
    }
    crate::for_each_device(devices, emit, |idx, dev| {
        let name = dev.name().unwrap_or_else(|_| "unknown".into());
        emit(Line::Out(format!("gpu {idx}: {name}")));
        operation(idx, dev, &mut Sink::Text(emit))
    })
}

/// Reset the group with `set`, then run `ordinary` even if that failed. `check` runs
/// last, if `set` succeeded, and returns the lines to show.
pub(crate) fn reset_one<P>(
    idx: u32,
    dry_run: bool,
    sink: &mut Sink<'_>,
    set: impl FnOnce(&mut Sink<'_>) -> Result<(Vec<Setting>, P), GroupError>,
    ordinary: impl FnOnce(Report<'_>) -> Result<(), AppError>,
    check: impl FnOnce(P) -> Result<Vec<String>, String>,
) -> Result<(), AppError> {
    let set = set(sink);
    if let Err(e) = &set {
        sink.emit(Line::Err(format!("error[gpu {idx} experimental]: {e}")));
    }
    let ordinary = ordinary(&mut |o| sink.report(o, reset_text));
    let (settings, plan) = match set {
        Ok(done) => done,
        Err(e) => {
            let status = group_status(&e);
            let error = error(e.to_string());
            let all = || {
                [
                    Domain::XbarOffset,
                    Domain::XbarMsvdd,
                    Domain::SysOffset,
                    Domain::SysMsvdd,
                ]
                .map(|domain| Setting::Domain(domain, 0))
                .to_vec()
            };
            sink.group_first(e.targets.unwrap_or_else(all), status);
            // Text has the error already, JSON only if the status is failed.
            return Err(match sink {
                Sink::Json(_) if e.written == Written::Yes => error,
                _ => error.reported(),
            });
        }
    };
    match check(plan) {
        Ok(lines) => {
            let status = if dry_run {
                Status::Preview
            } else {
                Status::Applied
            };
            sink.group_first(settings, status);
            lines
                .into_iter()
                .for_each(|line| sink.emit(Line::Out(line)));
            ordinary
        }
        Err(e) => {
            let reason =
                format!("reset, but the check after the ordinary reset failed: {e}{MAYBE_WRITTEN}");
            sink.group_first(settings, Status::Failed(reason));
            Err(sink.in_outcome(error(e)))
        }
    }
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

#[test]
fn experimental_reset_always_runs_ordinary_reset_after_experimental() {
    use std::cell::Cell;
    for (experimental_ok, nvml_ok) in [(false, true), (true, false), (false, false), (true, true)] {
        let calls = Cell::new(0);
        let result = reset_one(
            0,
            false,
            &mut Sink::Text(&|_| {}),
            |_| {
                calls.set(1);
                experimental_ok
                    .then_some((Vec::new(), ()))
                    .ok_or("experimental reset failed".to_owned().into())
            },
            |_| {
                assert_eq!(calls.get(), 1);
                calls.set(2);
                nvml_ok.then_some(()).ok_or(AppError::printed("reset"))
            },
            |()| {
                assert_eq!(calls.get(), 2);
                Ok(Vec::new())
            },
        );
        assert_eq!(calls.get(), 2);
        assert_eq!(result.is_ok(), experimental_ok && nvml_ok);
    }
}
