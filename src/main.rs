//! NVOC - NVIDIA GPU overclocking utility for Linux
//!
//! Command-line utility for GPU overclocking using NVML.
//! Designed for Blackwell GPUs with nvidia-open drivers.

use std::process;

mod capabilities;
mod cli;
mod constants;
mod gpu;
mod json;
mod nvml;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod rm;
#[cfg(test)]
mod tests;

use cli::{ListFormat, Operation};
use gpu::control::Gpu;
use gpu::info::{collect_info, render_json_error, render_json_with_advanced, show_human};
use gpu::outcome::{self, Events, GpuResult, Line, Outcome, Report};
use nvml::NvmlDevice;
use nvml::NvmlError;

/// What stopped an operation, for programs that run nvoc.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Permission,
    Driver,
    Device,
    Unsupported,
    Busy,
    Lock,
    Other,
}

impl ErrorKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Permission => "permission",
            Self::Driver => "driver",
            Self::Device => "device",
            Self::Unsupported => "unsupported",
            Self::Busy => "busy",
            Self::Lock => "lock",
            Self::Other => "other",
        }
    }
}

impl From<&NvmlError> for ErrorKind {
    fn from(error: &NvmlError) -> Self {
        match error {
            NvmlError::NoPermission => Self::Permission,
            NvmlError::NotSupported => Self::Unsupported,
            NvmlError::LibraryNotFound
            | NvmlError::DriverNotLoaded
            | NvmlError::LibRmVersionMismatch
            | NvmlError::FunctionNotFound
            | NvmlError::Uninitialized => Self::Driver,
            NvmlError::NotFound | NvmlError::GpuIsLost | NvmlError::ResetRequired => Self::Device,
            _ => Self::Other,
        }
    }
}

pub struct AppError {
    domain: &'static str,
    kind: ErrorKind,
    source: Option<NvmlError>,
    message: Option<String>,
    printed: bool,
}

impl AppError {
    pub fn new(domain: &'static str, source: NvmlError) -> Self {
        Self {
            domain,
            kind: ErrorKind::from(&source),
            source: Some(source),
            message: None,
            printed: false,
        }
    }

    pub fn msg(domain: &'static str, message: String) -> Self {
        Self {
            domain,
            kind: ErrorKind::Other,
            source: None,
            message: Some(message),
            printed: false,
        }
    }

    pub fn printed(domain: &'static str) -> Self {
        Self {
            domain,
            kind: ErrorKind::Other,
            source: None,
            message: None,
            printed: true,
        }
    }

    /// The output has this error already.
    pub fn reported(self) -> Self {
        Self {
            printed: true,
            ..self
        }
    }

    /// This error, which ended an operation, together with one it did not cause.
    pub fn and(self, other: &Self) -> Self {
        let text = format!("{}, {}", self.text(), other.text());
        Self::msg(self.domain, text)
            .or_kind(self.kind)
            .or_kind(other.kind)
    }

    /// Set the kind, unless the error itself already gave one.
    pub fn or_kind(mut self, kind: ErrorKind) -> Self {
        if self.kind == ErrorKind::Other {
            self.kind = kind;
        }
        self
    }

    /// The message without its domain.
    pub fn text(&self) -> &str {
        match (&self.source, &self.message) {
            (Some(source), _) => source.user_message(),
            (_, Some(msg)) => msg,
            _ => "",
        }
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
impl From<rm::RmError> for AppError {
    fn from(error: rm::RmError) -> Self {
        Self::msg("curve", error.to_string()).or_kind(error.kind())
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
impl From<rm::StateError> for AppError {
    fn from(error: rm::StateError) -> Self {
        let kind = match error {
            rm::StateError::Busy => ErrorKind::Busy,
            _ => ErrorKind::Lock,
        };
        Self::msg("lock", error.to_string()).or_kind(kind)
    }
}

impl std::fmt::Display for AppError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match (&self.source, &self.message) {
            (Some(source), _) => write!(f, "error[{}]: {}", self.domain, source.user_message()),
            (_, Some(msg)) => write!(f, "error[{}]: {}", self.domain, msg),
            _ => write!(f, "error[{}]", self.domain),
        }
    }
}

fn run_list(format: ListFormat) -> Result<(), AppError> {
    let entries = gpu::list_all().map_err(|e| AppError::new("list", e))?;
    match format {
        ListFormat::Human => {
            for e in &entries {
                println!("{} - {} - {}", e.index, e.name, e.uuid);
            }
        }
        ListFormat::UuidOnly => {
            for e in &entries {
                println!("{}", e.uuid);
            }
        }
        ListFormat::Json => println!("{}", gpu::render_list_json(&entries)),
    }
    Ok(())
}

fn run_info(devices: &[(u32, NvmlDevice)], as_json: bool, experimental: bool) -> bool {
    let driver = gpu::driver_version().ok();
    let mut all_ok = true;

    if as_json {
        let mut entries: Vec<String> = Vec::with_capacity(devices.len());
        for &(idx, dev) in devices {
            match gpu::validation::validate_blackwell_architecture(dev) {
                Ok(()) => match collect_info(dev, idx, experimental) {
                    Ok((snap, extra)) => {
                        entries.push(render_json_with_advanced(&snap, extra.as_ref()));
                    }
                    Err(e) => {
                        all_ok = false;
                        entries.push(render_json_error(idx, "unknown", e.user_message()));
                    }
                },
                Err(e) => {
                    all_ok = false;
                    let name = nvml::device_get_name(dev).unwrap_or_else(|_| "unknown".into());
                    entries.push(render_json_error(idx, &name, e.user_message()));
                }
            }
        }
        let driver_field = match driver {
            Some(d) => json::quoted(&d),
            None => "null".into(),
        };
        println!(
            "{{\"driver\":{driver_field},\"gpus\":[{}]}}",
            entries.join(",")
        );
    } else {
        match driver {
            Some(d) => println!("driver: {d}"),
            None => println!("driver: n/a"),
        }
        for &(idx, dev) in devices {
            match gpu::validation::validate_blackwell_architecture(dev) {
                Ok(()) => match collect_info(dev, idx, experimental) {
                    Ok((snap, extra)) => {
                        show_human(&snap);
                        if let Some(extra) = extra {
                            print!("{}", extra.render_human());
                        }
                    }
                    Err(e) => {
                        all_ok = false;
                        eprintln!("error[gpu {idx}]: {}", e.user_message());
                    }
                },
                Err(e) => {
                    all_ok = false;
                    eprintln!("error[gpu {idx}]: {}", e.user_message());
                }
            }
        }
    }

    all_ok
}

/// Run a per-device action, isolating failures and tracking aggregate success.
fn for_each_device<D: Gpu>(
    devices: &[(u32, D)],
    emit: &dyn Fn(Line),
    mut f: impl FnMut(u32, D) -> Result<(), AppError>,
) -> bool {
    let mut all_ok = true;
    for &(idx, dev) in devices {
        match dev.validate() {
            Ok(()) => {
                if let Err(e) = f(idx, dev) {
                    all_ok = false;
                    if !e.printed {
                        emit(Line::Err(e.to_string()));
                    }
                }
            }
            Err(e) => {
                all_ok = false;
                emit(Line::Err(format!("error[gpu {idx}]: {}", e.user_message())));
            }
        }
    }
    all_ok
}

fn ordinary_tuning<D: Gpu>(
    device: D,
    dry_run: bool,
    operation: impl FnOnce() -> Result<(), AppError>,
) -> Result<(), AppError> {
    if dry_run {
        operation()
    } else {
        device.locked(operation)?
    }
}

/// Run `operation` on each GPU and keep the results for the JSON document.
fn collect<D: Gpu>(
    devices: &[(u32, D)],
    gpus: &mut Vec<GpuResult>,
    mut operation: impl FnMut(u32, D, &mut Events) -> Result<(), AppError>,
) -> bool {
    for &(index, dev) in devices {
        let uuid = dev.uuid().ok();
        let mut events = Events::default();
        let result = dev
            .validate()
            .map_err(|e| AppError::new("gpu", e).or_kind(ErrorKind::Device))
            .and_then(|()| operation(index, dev, &mut events));
        gpus.push(events.into_gpu(index, uuid, result));
    }
    gpus.iter().all(|gpu| gpu.error.is_none())
}

/// Apply or reset each GPU. Text is emitted as each setting finishes; with `json`,
/// nothing is emitted and the results are collected instead.
fn tune<D: Gpu>(
    devices: &[(u32, D)],
    dry_run: bool,
    json: Option<&mut Vec<GpuResult>>,
    emit: &dyn Fn(Line),
    text: fn(&Outcome) -> Vec<Line>,
    operation: impl Fn(D, Report<'_>) -> Result<(), AppError>,
) -> bool {
    let Some(gpus) = json else {
        return for_each_device(devices, emit, |idx, dev| {
            let name = dev.name().unwrap_or_else(|_| "unknown".into());
            emit(Line::Out(format!("gpu {idx}: {name}")));
            ordinary_tuning(dev, dry_run, || {
                operation(dev, &mut |e| e.lines(text).into_iter().for_each(emit))
            })
        });
    };
    collect(devices, gpus, |_, dev, events| {
        ordinary_tuning(dev, dry_run, || {
            operation(dev, &mut |e| events.add(e)).map_err(AppError::reported)
        })
    })
}

fn tune_all<D: Gpu>(
    devices: &[(u32, D)],
    operation: &Operation,
    json: Option<&mut Vec<GpuResult>>,
    emit: &dyn Fn(Line),
) -> bool {
    match operation {
        Operation::Reset { dry_run, .. } => tune(
            devices,
            *dry_run,
            json,
            emit,
            outcome::reset_text,
            |dev, report| gpu::reset::reset_gpu_settings(dev, *dry_run, false, report),
        ),
        Operation::Overclock(params) => tune(
            devices,
            params.dry_run,
            json,
            emit,
            outcome::apply_text,
            |dev, report| gpu::overclock::apply(dev, params, report),
        ),
        _ => unreachable!("not a write"),
    }
}

/// Emit the one JSON document of an apply or reset, which includes any error.
fn finish_json(
    dry_run: bool,
    gpus: &[GpuResult],
    result: Result<(), AppError>,
    emit: &dyn Fn(Line),
) -> Result<(), AppError> {
    let error = result.as_ref().err().filter(|e| !e.printed);
    emit(Line::Out(outcome::render_json(
        dry_run,
        result.is_ok(),
        gpus,
        error,
    )));
    result.map_err(|_| AppError::printed("json"))
}

fn run() -> Result<(), AppError> {
    let config = cli::Config::from_args().unwrap_or_else(|e| e.exit());
    run_config(config, gpu::experimental::preview)
}

fn run_config(
    config: cli::Config,
    preview: impl FnOnce(
        &cli::Devices,
        &cli::OverclockParams,
        Option<&mut Vec<GpuResult>>,
    ) -> Result<(), AppError>,
) -> Result<(), AppError> {
    let Some(dry_run) = config.operation.json_dry_run() else {
        return run_operation(config, preview, None);
    };
    let mut gpus = Vec::new();
    let result = run_operation(config, preview, Some(&mut gpus));
    finish_json(dry_run, &gpus, result, &Line::print)
}

/// `json` collects the results of an apply or reset, which then prints nothing.
fn run_operation(
    config: cli::Config,
    preview: impl FnOnce(
        &cli::Devices,
        &cli::OverclockParams,
        Option<&mut Vec<GpuResult>>,
    ) -> Result<(), AppError>,
    json: Option<&mut Vec<GpuResult>>,
) -> Result<(), AppError> {
    if let Operation::Capabilities { json } = config.operation {
        println!("{}", capabilities::render(json));
        return Ok(());
    }

    let allowed = if config.operation.requires_root() {
        gpu::validation::check_system_for_modification().map_err(|e| AppError::new("nvoc", e))
    } else {
        Ok(())
    };
    if let Operation::Curve(args) = config.operation {
        return gpu::curve::run(&config.devices, args, allowed);
    }
    allowed?;

    // The experimental path owns its verified image. Legacy operations resolve separate handles.
    if config.operation.requests_experimental() {
        if let Operation::Overclock(params) = &config.operation {
            if params.dry_run {
                return preview(&config.devices, params, json);
            }
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        return match &config.operation {
            Operation::Overclock(params) => gpu::experimental::apply(&config.devices, params, json),
            Operation::Reset { dry_run, .. } => {
                gpu::experimental::reset(&config.devices, *dry_run, json)
            }
            _ => unreachable!("experimental request"),
        };
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        return Err(
            AppError::msg("xbar", "XBAR/SYS tuning requires Linux x86_64".into())
                .or_kind(ErrorKind::Unsupported),
        );
    }

    let _cleanup = gpu::init_with_cleanup()?;

    if let Operation::List(format) = config.operation {
        return run_list(format);
    }

    let devices = gpu::resolve_devices(&config.devices)?;

    if devices.is_empty() {
        return Err(
            AppError::msg("device", "no devices selected".into()).or_kind(ErrorKind::Device)
        );
    }

    let all_ok = match config.operation {
        Operation::Info { json, experimental } => run_info(&devices, json, experimental),
        Operation::Reset { .. } | Operation::Overclock(_) => {
            tune_all(&devices, &config.operation, json, &Line::print)
        }
        Operation::List(_) | Operation::Curve(_) | Operation::Capabilities { .. } => {
            unreachable!("handled above")
        }
    };

    if !all_ok {
        return Err(AppError::printed("aggregate"));
    }
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        if !e.printed {
            eprintln!("{e}");
        }
        process::exit(1);
    }
}
