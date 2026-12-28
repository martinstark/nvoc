//! Clock queries use the verified NVML owner. Legacy operations keep their own handles.
use super::{
    control::Gpu,
    curve,
    domain::{mw_to_w, w_to_mw, PowerInfo},
    guard::{self, Curve, Refusal},
    outcome::{
        apply_text, reset_text, Domain, Event, Events, GpuResult, Line, Outcome, Report, Setting,
        Status,
    },
    overclock::{ordered, Plan},
    reset::reset_with_curve,
    resolve_with,
};
use crate::{
    cli::{Devices, OverclockParams},
    nvml::NvmlDevice,
    rm::{
        self, preview::Preview, GroupError, Installed, LockedGpu, Reading, Request, RmError,
        Selected, Written,
    },
    AppError, ErrorKind,
};

fn error(message: String) -> AppError {
    AppError::msg("experimental", message)
}

fn request(params: &OverclockParams) -> Request {
    Request::Set {
        xbar_mhz: params.xbar_offset,
        sys_mhz: params.sys_offset,
        xbar_mv: params.xbar_msvdd,
        sys_mv: params.sys_msvdd,
    }
}

fn settings(request: Request) -> Vec<Setting> {
    let Request::Set {
        xbar_mhz,
        sys_mhz,
        xbar_mv,
        sys_mv,
    } = request
    else {
        return Vec::new();
    };
    [
        (Domain::XbarOffset, xbar_mhz),
        (Domain::XbarMsvdd, xbar_mv),
        (Domain::SysOffset, sys_mhz),
        (Domain::SysMsvdd, sys_mv),
    ]
    .into_iter()
    .filter_map(|(domain, value)| Some(Setting::Domain(domain, value?)))
    .collect()
}

/// The XBAR and SYS settings of an apply.
fn group(params: &OverclockParams) -> Vec<Setting> {
    settings(request(params))
}

/// The settings of the group to write before and after the ordinary ones.
fn split(params: &OverclockParams, safer: Option<Request>) -> (Vec<Setting>, Vec<Setting>) {
    let first = safer.map(settings).unwrap_or_default();
    let last = group(params).into_iter().filter(|s| !first.contains(s));
    let last = last.collect();
    (first, last)
}

/// Text is emitted as it happens. JSON only keeps the outcomes.
pub(crate) enum Sink<'a> {
    Text(&'a dyn Fn(Line)),
    Json(&'a mut Events),
}

impl Sink<'_> {
    fn emit(&self, line: Line) {
        if let Self::Text(emit) = self {
            emit(line);
        }
    }

    fn report(&mut self, event: Event, text: fn(&Outcome) -> Vec<Line>) {
        match self {
            Self::Text(emit) => event.lines(text).into_iter().for_each(emit),
            Self::Json(events) => events.add(event),
        }
    }

    fn warn(&mut self, warnings: impl IntoIterator<Item = String>) {
        for warning in warnings {
            self.report(Event::Warning(warning), apply_text);
        }
    }

    /// Text shows the error or the plan instead.
    fn group(&mut self, settings: Vec<Setting>, status: Status) {
        if let Self::Json(events) = self {
            events.outcomes.extend(outcomes(settings, status));
        }
    }

    /// A reset only knows the status of the group at the end, but starts with it.
    fn group_first(&mut self, settings: Vec<Setting>, status: Status) {
        if let Self::Json(events) = self {
            events.outcomes.splice(0..0, outcomes(settings, status));
        }
    }

    fn applied(&mut self, settings: Vec<Setting>) {
        outcomes(settings, Status::Applied).for_each(|o| self.report(o.into(), apply_text));
    }

    /// The first `count` results turned out to be wrong.
    fn amend(&mut self, count: usize, status: Status) {
        if let Self::Json(events) = self {
            for result in &mut events.outcomes[..count] {
                result.status = status.clone();
            }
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
        curve_of,
        rm::preview::offsets,
    )
}

fn curve_of(device: Selected<'_>, always: bool) -> Curve {
    curve_with(device, always, rm::read_curve)
}

/// `read` opens the GPU, so tests bring their own.
pub(crate) fn curve_with<'a>(
    device: Selected<'a>,
    always: bool,
    read: impl FnOnce(Selected<'a>) -> Result<Reading, RmError>,
) -> Curve {
    let graphics = || device.tuning().ok().map(|([graphics, _], _)| graphics);
    Curve::new(read(device), always, graphics)
}

/// Nothing is tried if `-m` is refused. `safer` is only for the order of the results.
fn refused(
    params: &OverclockParams,
    sink: &mut Sink<'_>,
    refusal: Refusal,
    settings: Vec<Setting>,
    safer: impl FnOnce() -> Option<Request>,
) -> AppError {
    if let Sink::Json(events) = &mut *sink {
        let safer = params.clocks.and_then(|_| safer());
        let (first, last) = split(params, safer);
        let all = [first, settings, last].concat();
        let outcomes = all.into_iter().map(|setting| refusal.outcome(setting));
        events.outcomes.extend(outcomes);
    }
    sink.in_outcome(error(refusal.text))
}

pub(crate) fn preview_with(
    owner: Installed,
    spec: &Devices,
    params: &OverclockParams,
    json: Option<&mut Vec<GpuResult>>,
    emit: &dyn Fn(Line),
    curve: impl Fn(Selected<'_>, bool) -> Curve,
    plan: impl Fn(Selected<'_>, Request) -> Result<Preview, GroupError>,
) -> Result<(), AppError> {
    each(owner, spec, json, emit, |device, sink| {
        let power = params.power_limit.map(|pct| target_power(device, pct));
        let power = power.transpose();
        // A real run needs it first. Text shows the other settings anyway.
        if let (Sink::Json(_), Err(e)) = (&*sink, &power) {
            return Err(power_failed(params, sink, e.clone()));
        }
        let curve = Curve::for_apply(params, |always| curve(device, always));
        let ordinary = Plan::new(params, &curve);
        let warnings = ordinary.preview_warnings();
        let settings = ordinary.settings;
        match guard::check(params, &curve) {
            Ok(warning) => sink.warn(warning),
            Err(refusal) => {
                let safer = || plan(device, request(params)).ok()?.safer;
                return Err(refused(params, sink, refusal, settings, safer));
            }
        }
        let preview = match plan(device, request(params)) {
            Ok(preview) => preview,
            Err(e) => {
                sink.group(group(params), group_status(&e));
                sink.skip(settings);
                return Err(sink.in_outcome(error(e.to_string())));
            }
        };
        sink.warn(warnings);
        let safer = preview.safer.filter(|_| params.clocks.is_some());
        let (first, last) = split(params, safer);
        let show = |sink: &mut Sink<'_>, settings: Vec<Setting>| {
            for (target, line) in preview.targets.iter().zip(&preview.lines) {
                if settings.contains(target) {
                    sink.emit(Line::Out(line.clone()));
                }
            }
            sink.group(settings, Status::Preview);
        };
        show(sink, first);
        for mut setting in settings {
            if let Setting::PowerLimit { watts, .. } = &mut setting {
                let Ok(target) = power else { continue };
                *watts = target;
            }
            let status = Status::Preview;
            sink.report(Outcome { setting, status }.into(), apply_text);
        }
        show(sink, last);
        sink.emit(Line::Out(preview.summary));
        power.map(|_| ()).map_err(error)
    })
}

pub(crate) fn each(
    owner: Installed,
    spec: &Devices,
    mut json: Option<&mut Vec<GpuResult>>,
    emit: &dyn Fn(Line),
    mut operation: impl FnMut(Selected<'_>, &mut Sink<'_>) -> Result<(), AppError>,
) -> Result<(), AppError> {
    let text = json.is_none().then_some(emit);
    visit(owner, spec, text, |index, device| {
        if let Some(gpus) = &mut json {
            let uuid = device.uuid().ok();
            let mut events = Events::default();
            let result = operation(device, &mut Sink::Json(&mut events));
            let gpu = events.into_gpu(index, uuid, result);
            let ok = gpu.error.is_none();
            gpus.push(gpu);
            return ok;
        }
        let name = device.name().unwrap_or_else(|_| "unknown".into());
        emit(Line::Out(format!("gpu {index}: {name}")));
        let result = operation(device, &mut Sink::Text(emit));
        if let Err(e) = &result {
            emit(Line::Err(format!("error[gpu {index}]: {}", e.text())));
        }
        result.is_ok()
    })
}

/// Run `operation` on each GPU. It reports its own failure and returns false. A second error,
/// from unloading NVML, goes to `text`, or becomes part of the result without it.
pub(crate) fn visit(
    owner: Installed,
    spec: &Devices,
    text: Option<&dyn Fn(Line)>,
    mut operation: impl FnMut(u32, Selected<'_>) -> bool,
) -> Result<(), AppError> {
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
            failed |= !operation(index, device);
        }
        if failed {
            return Err(AppError::printed("aggregate"));
        }
        Ok(())
    })();
    match (result, owner.close()) {
        (result, Ok(())) => result,
        (Ok(()), Err(cleanup)) => Err(error(cleanup)),
        (Err(e), Err(cleanup)) => match text {
            None => Err(with_cleanup(e, cleanup)),
            Some(emit) => {
                emit(Line::Err(format!("error[experimental cleanup]: {cleanup}")));
                Err(e)
            }
        },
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
    let mixed = !ordered(params, None).is_empty();
    let _legacy = mixed.then(super::init_with_cleanup).transpose()?;
    each(owner, spec, json, &Line::print, |device, sink| {
        let uuid = device
            .uuid()
            .map_err(|e| error(e).or_kind(ErrorKind::Device))?;
        rm::with_gpu_lock(&uuid, |lock| {
            let card = Locked {
                device,
                lock,
                uuid: &uuid,
            };
            apply_one(params, sink, &card)
        })?
    })
}

pub(crate) type RunOrdinary<'a> = dyn FnMut(&[Setting], bool) -> Result<(), String> + 'a;

/// The card of an apply.
pub(crate) trait Card {
    type Ordinary: Gpu;

    /// In watts.
    fn target_power(&self, percent: u32) -> Result<u32, String>;
    fn open_ordinary(&self) -> crate::nvml::Result<Self::Ordinary>;
    /// The arguments are those of `Curve::new`.
    fn curve(&self, always: bool) -> Curve;
    /// Check that all of `request` can be written, and return the part that moves to the
    /// safe side.
    fn safer(&self, request: Request) -> Result<Option<Request>, GroupError>;
    /// Run `ordinary` and then write `request`. `offsets` and `power_mw` are what `ordinary`
    /// sets. It gets the settings that the card does not have yet, and whether that moves
    /// one to the safe side.
    fn set(
        &self,
        request: Request,
        offsets: [Option<i32>; 2],
        power_mw: Option<u32>,
        ordinary: &mut RunOrdinary<'_>,
    ) -> Result<(), GroupError>;
    /// Whether the card is known to have lost `written`.
    fn changed(&self, written: Request) -> bool;
}

struct Locked<'a> {
    device: Selected<'a>,
    lock: &'a LockedGpu<'a>,
    uuid: &'a str,
}

impl Card for Locked<'_> {
    type Ordinary = NvmlDevice;

    fn target_power(&self, percent: u32) -> Result<u32, String> {
        target_power(self.device, percent)
    }

    fn open_ordinary(&self) -> crate::nvml::Result<NvmlDevice> {
        let device = crate::nvml::device_get_handle_by_uuid(self.uuid)?;
        device.validate()?;
        Ok(device)
    }

    fn curve(&self, always: bool) -> Curve {
        curve_of(self.device, always)
    }

    fn safer(&self, request: Request) -> Result<Option<Request>, GroupError> {
        rm::preview::offsets(self.device, request).map(|preview| preview.safer)
    }

    fn set(
        &self,
        request: Request,
        offsets: [Option<i32>; 2],
        power_mw: Option<u32>,
        ordinary: &mut RunOrdinary<'_>,
    ) -> Result<(), GroupError> {
        rm::set_offset(self.device, self.lock, request, offsets, power_mw, ordinary).map(|_| ())
    }

    fn changed(&self, written: Request) -> bool {
        rm::preview::changed(self.device, written)
    }
}

/// Nothing is tried without the power target.
fn power_failed(params: &OverclockParams, sink: &mut Sink<'_>, e: String) -> AppError {
    let (power, others) = ordered(params, None)
        .into_iter()
        .partition(|s| matches!(s, Setting::PowerLimit { .. }));
    sink.group(power, Status::Failed(e.clone()));
    sink.skip(others);
    sink.skip(group(params));
    sink.in_outcome(error(e))
}

const LOST: &str = "the safer offsets changed after they were written";
const LESS_SAFE: &str = "an XBAR or SYS offset became less safe during the command";

/// The old XBAR and SYS offsets may only be stable with the old clock lock, and the new ones
/// with the new lock. So with a lock, the values that move to the safe side (a lower frequency
/// or a higher voltage) are written and verified on their own before it. `Card::set` then runs
/// the ordinary settings and writes the rest.
pub(crate) fn apply_one(
    params: &OverclockParams,
    sink: &mut Sink<'_>,
    card: &impl Card,
) -> Result<(), AppError> {
    #[derive(PartialEq)]
    enum Ordinary {
        NotRun,
        Unopened(ErrorKind),
        Failed,
        Applied,
    }

    let power = params.power_limit.map(|percent| card.target_power(percent));
    let power = match power.transpose() {
        Ok(watts) => watts.map(w_to_mw),
        Err(e) => return Err(power_failed(params, sink, e)),
    };
    let curve = Curve::for_apply(params, |always| card.curve(always));
    let plan = Plan::new(params, &curve);
    match guard::check(params, &curve) {
        Ok(warning) => sink.warn(warning),
        Err(refusal) => {
            let safer = || card.safer(request(params)).ok()?;
            return Err(refused(params, sink, refusal, plan.settings, safer));
        }
    }
    let safer = match params.clocks.map(|_| card.safer(request(params))) {
        None => None,
        Some(Ok(safer)) => safer,
        Some(Err(e)) => {
            sink.group(group(params), group_status(&e));
            sink.skip(plan.settings);
            return Err(sink.in_outcome(error(e.reason)));
        }
    };
    let (first, last) = split(params, safer);
    if let Some(safer) = safer {
        if let Err(e) = card.open_ordinary() {
            return Err(AppError::new("gpu", e).or_kind(ErrorKind::Device));
        }
        if let Err(e) = card.set(safer, [None; 2], None, &mut |_, _| Ok(())) {
            sink.group(first, group_status(&e));
            sink.skip(plan.settings);
            sink.skip(last);
            let error = error(format!("{e}, skipping the other settings"));
            return Err(if e.written == Written::Yes {
                error
            } else {
                sink.in_outcome(error)
            });
        }
        sink.applied(first.clone());
    }

    // Another program can change the card between the two writes.
    let mut seen_lost = false;
    let mut ordinary = Ordinary::NotRun;
    let offsets = [params.graphics_offset, params.memory_offset];
    let result = card.set(
        request(params),
        offsets,
        power,
        &mut |pending, gets_safer| {
            seen_lost = first.iter().any(|setting| pending.contains(setting));
            if seen_lost {
                return Err(LOST.into());
            }
            if gets_safer && params.clocks.is_some() {
                return Err(LESS_SAFE.into());
            }
            if plan.settings.is_empty() {
                return Ok(());
            }
            let device = card.open_ordinary().map_err(|e| {
                ordinary = Ordinary::Unopened(ErrorKind::from(&e));
                e.user_message().to_string()
            })?;
            ordinary = Ordinary::Failed;
            let report = &mut |e| sink.report(e, apply_text);
            plan.write(device, false, report).map_err(|e| {
                match (first.is_empty(), last.is_empty()) {
                    (true, _) => format!("{e}, skipping experimental offsets"),
                    (false, true) => e.to_string(),
                    (false, false) => format!("{e}, skipping the other experimental offsets"),
                }
            })?;
            ordinary = Ordinary::Applied;
            Ok(())
        },
    );
    if matches!(ordinary, Ordinary::Failed | Ordinary::Applied) {
        sink.warn(guard::read_back(params, &curve, || card.curve(false)));
    }
    let Err(e) = result else {
        sink.applied(last);
        return Ok(());
    };
    let lost = seen_lost || safer.is_some_and(|safer| card.changed(safer));
    let mut text = match (first.is_empty() || lost, ordinary == Ordinary::Applied) {
        (true, false) => e.to_string(),
        (true, true) => format!("ordinary settings applied, {e}"),
        (false, false) => format!("safer offsets applied, {e}"),
        (false, true) => format!("safer offsets and ordinary settings applied, {e}"),
    };
    if lost {
        let status = Status::Failed(format!("{LOST}{MAYBE_WRITTEN}"));
        sink.amend(first.len(), status);
        if let (Sink::Text(_), false) = (&*sink, seen_lost) {
            text = format!("{text}, {LOST}");
        }
    }
    // Whether the results have the reason, apart from a failure to close.
    let has_reason = ordinary == Ordinary::Failed || (seen_lost && last.is_empty());
    let in_outcome = has_reason || (e.written != Written::Yes && !last.is_empty());
    match ordinary {
        Ordinary::Unopened(kind) => {
            if !first.is_empty() {
                sink.skip(plan.settings);
                sink.skip(last);
            }
            return Err(error(text).or_kind(kind).or_kind(ErrorKind::Device));
        }
        Ordinary::Failed => sink.skip(last),
        Ordinary::NotRun => {
            sink.group(last, group_status(&e));
            sink.skip(plan.settings);
        }
        Ordinary::Applied => sink.group(last, group_status(&e)),
    }
    if let (Sink::Json(_), true, Some(unclosed)) = (&*sink, has_reason, e.unclosed) {
        return Err(error(unclosed));
    }
    Err(if in_outcome {
        sink.in_outcome(error(text))
    } else {
        error(text)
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
                if dry_run {
                    let ordinary = |report: Report<'_>| {
                        let clear = || match select() {
                            Ok(gpu) => curve::preview_clear(gpu),
                            Err(e) => (vec![], Err(e)),
                        };
                        reset_with_curve(dev, true, clear, report)
                    };
                    let preview = |sink: &mut Sink<'_>| {
                        let preview = rm::preview::offsets(select()?, Request::Reset)?;
                        sink.emit(Line::Out(preview.text()));
                        Ok((preview.targets, ()))
                    };
                    return reset_one(idx, true, sink, preview, ordinary, |()| Ok(Vec::new()));
                }
                rm::with_gpu_lock(&uuid, |lock| {
                    let ordinary = |report: Report<'_>| {
                        let clear = || match select() {
                            Ok(gpu) => curve::clear(gpu, lock),
                            Err(e) => (vec![], Err(e)),
                        };
                        reset_with_curve(dev, false, clear, report)
                    };
                    let set = |_: &mut Sink<'_>| {
                        let request = Request::Reset;
                        let plan =
                            rm::set_offset(select()?, lock, request, [None; 2], None, |_, _| {
                                Ok(())
                            })?;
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
        return crate::collect(devices, gpus, |idx, dev, events| {
            operation(idx, dev, &mut Sink::Json(events))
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
    let ordinary = ordinary(&mut |e| sink.report(e, reset_text));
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
