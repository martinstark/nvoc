//! What apply and reset did to each setting, and how it is shown

use crate::gpu::control::{write, Gpu};
use crate::json;
use crate::AppError;

/// XBAR and SYS settings, which are written together as one group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Domain {
    XbarOffset,
    XbarMsvdd,
    SysOffset,
    SysMsvdd,
}

impl Domain {
    fn label(self) -> &'static str {
        match self {
            Self::XbarOffset => "xbar offset",
            Self::XbarMsvdd => "xbar msvdd offset",
            Self::SysOffset => "sys offset",
            Self::SysMsvdd => "sys msvdd offset",
        }
    }

    fn unit(self) -> &'static str {
        match self {
            Self::XbarOffset | Self::SysOffset => "MHz",
            Self::XbarMsvdd | Self::SysMsvdd => "mV",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Setting {
    LockGpuClocks {
        min: u32,
        max: u32,
    },
    UnlockGpuClocks,
    UnlockMemClocks,
    /// The curve step of an experimental reset, which clears every point.
    ClearCurve,
    GpuOffset(i32),
    MemOffset(i32),
    /// `watts` is known once the limit is written or previewed.
    PowerLimit {
        percent: u32,
        watts: Option<u32>,
    },
    DefaultPowerLimit {
        watts: Option<u32>,
    },
    /// In MHz or mV.
    Domain(Domain, i32),
}

impl Setting {
    pub fn label(&self) -> &'static str {
        match self {
            Self::LockGpuClocks { .. } => "clocks",
            Self::UnlockGpuClocks => "gpu clocks",
            Self::UnlockMemClocks => "mem clocks",
            Self::ClearCurve => "curve",
            Self::GpuOffset(_) => "gpu offset",
            Self::MemOffset(_) => "mem offset",
            Self::PowerLimit { .. } | Self::DefaultPowerLimit { .. } => "power limit",
            Self::Domain(domain, _) => domain.label(),
        }
    }

    fn json_fields(&self) -> (&'static str, String) {
        let watts = |w: &Option<u32>| w.map_or(String::new(), |w| format!(",\"actual_w\":{w}"));
        match self {
            Self::LockGpuClocks { min, max } => (
                "gpu_clocks",
                format!(",\"requested_min_mhz\":{min},\"requested_max_mhz\":{max}"),
            ),
            Self::UnlockGpuClocks => ("gpu_clocks", String::new()),
            Self::UnlockMemClocks => ("mem_clocks", String::new()),
            Self::ClearCurve => ("curve", String::new()),
            Self::GpuOffset(mhz) => ("gpu_offset", format!(",\"requested_mhz\":{mhz}")),
            Self::MemOffset(mhz) => ("mem_offset", format!(",\"requested_mhz\":{mhz}")),
            Self::PowerLimit { percent, watts: w } => (
                "power_limit",
                format!(",\"requested_percent\":{percent}{}", watts(w)),
            ),
            Self::DefaultPowerLimit { watts: w } => (
                "power_limit",
                format!(",\"requested_percent\":100{}", watts(w)),
            ),
            Self::Domain(domain, value) => {
                let setting = match domain {
                    Domain::XbarOffset => "xbar_offset",
                    Domain::XbarMsvdd => "xbar_msvdd",
                    Domain::SysOffset => "sys_offset",
                    Domain::SysMsvdd => "sys_msvdd",
                };
                let unit = domain.unit().to_lowercase();
                (setting, format!(",\"requested_{unit}\":{value}"))
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Applied,
    Preview,
    Failed(String),
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub setting: Setting,
    pub status: Status,
}

impl Outcome {
    pub fn run<D: Gpu>(device: D, mut setting: Setting, dry_run: bool) -> Self {
        let status = match write(device, &mut setting, dry_run) {
            Ok(()) if dry_run => Status::Preview,
            Ok(()) => Status::Applied,
            Err(e) => Status::Failed(e.user_message().into()),
        };
        Self { setting, status }
    }

    fn render_json(&self) -> String {
        let (setting, fields) = self.setting.json_fields();
        let (status, error) = match &self.status {
            Status::Applied => ("applied", None),
            Status::Preview => ("preview", None),
            Status::Failed(e) => ("failed", Some(e)),
            Status::Skipped => ("skipped", None),
        };
        let error = error.map_or(String::new(), |e| format!(",\"error\":{}", json::quoted(e)));
        format!("{{\"setting\":\"{setting}\",\"status\":\"{status}\"{fields}{error}}}")
    }
}

/// What an apply or reset has to say.
pub enum Event {
    Outcome(Outcome),
    /// About the curve. The command goes on.
    Warning(String),
    /// A failure that no outcome has. The command ends with a printed error.
    Error(AppError),
}

impl From<Outcome> for Event {
    fn from(outcome: Outcome) -> Self {
        Self::Outcome(outcome)
    }
}

impl Event {
    pub fn lines(&self, text: fn(&Outcome) -> Vec<Line>) -> Vec<Line> {
        match self {
            Self::Outcome(outcome) => text(outcome),
            Self::Warning(warning) => vec![Line::Err(format!("warning[curve]: {warning}"))],
            Self::Error(error) => vec![Line::Err(error.to_string())],
        }
    }
}

/// Receives each event as soon as it is known.
pub type Report<'a> = &'a mut dyn FnMut(Event);

/// The events of one GPU, for JSON.
#[derive(Default)]
pub struct Events {
    pub outcomes: Vec<Outcome>,
    warnings: Vec<String>,
    error: Option<AppError>,
}

impl Events {
    pub fn add(&mut self, event: Event) {
        match event {
            Event::Outcome(outcome) => self.outcomes.push(outcome),
            Event::Warning(warning) => self.warnings.push(warning),
            Event::Error(error) => self.error = Some(error),
        }
    }

    pub fn into_gpu(
        self,
        index: u32,
        uuid: Option<String>,
        result: Result<(), AppError>,
    ) -> GpuResult {
        let error = match (result.err(), self.error) {
            (Some(ended), Some(error)) if !ended.printed => Some(ended.and(&error)),
            (ended, error) => error.or(ended),
        };
        GpuResult {
            index,
            uuid,
            results: self.outcomes,
            warnings: self.warnings,
            error,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Line {
    Out(String),
    Err(String),
}

impl Line {
    pub fn print(self) {
        match self {
            Self::Out(text) => println!("{text}"),
            Self::Err(text) => eprintln!("{text}"),
        }
    }
}

/// The caller prints a failure, because it ends the operation.
pub fn apply_text(outcome: &Outcome) -> Vec<Line> {
    let suffix = match outcome.status {
        Status::Applied => "",
        Status::Preview => " (dry run)",
        Status::Failed(_) | Status::Skipped => return Vec::new(),
    };
    let value = match outcome.setting {
        Setting::LockGpuClocks { min, max } => format!("{min}-{max}MHz"),
        Setting::GpuOffset(mhz) | Setting::MemOffset(mhz) => format!("{mhz:+}MHz"),
        Setting::PowerLimit { percent, watts } => {
            format!("{percent}% ({}W)", watts.unwrap_or_default())
        }
        Setting::Domain(domain, value) => format!("{value:+}{}", domain.unit()),
        _ => "reset".into(),
    };
    vec![Line::Out(format!(
        "{}: {value}{suffix}",
        outcome.setting.label()
    ))]
}

pub fn reset_text(outcome: &Outcome) -> Vec<Line> {
    let label = outcome.setting.label();
    match &outcome.status {
        Status::Applied => vec![Line::Out(format!("{label}: reset"))],
        Status::Preview => {
            let value = match outcome.setting {
                Setting::GpuOffset(mhz) | Setting::MemOffset(mhz) => format!("{mhz:+}MHz"),
                Setting::DefaultPowerLimit { .. } => "default".into(),
                _ => "reset".into(),
            };
            vec![Line::Out(format!("{label}: {value} (dry run)"))]
        }
        Status::Failed(e) => {
            let mut lines = vec![Line::Err(format!("error[{label}]: {e}"))];
            if matches!(outcome.setting, Setting::GpuOffset(_)) {
                lines.push(Line::Err(
                    "  hint: clocks may remain elevated, try sudo nvoc -o 0".into(),
                ));
            }
            lines
        }
        Status::Skipped => Vec::new(),
    }
}

/// Everything one GPU reported. `error` is `None` only if every setting succeeded. It counts
/// as printed if a failed result has it.
pub struct GpuResult {
    pub index: u32,
    pub uuid: Option<String>,
    pub results: Vec<Outcome>,
    pub warnings: Vec<String>,
    pub error: Option<AppError>,
}

impl GpuResult {
    fn render_json(&self) -> String {
        let uuid = self.uuid.as_deref().map_or("null".into(), json::quoted);
        let results: Vec<String> = self.results.iter().map(Outcome::render_json).collect();
        let warnings: Vec<String> = self.warnings.iter().map(|w| json::quoted(w)).collect();
        let warnings = match &warnings[..] {
            [] => String::new(),
            _ => format!(",\"warnings\":[{}]", warnings.join(",")),
        };
        let error = self.error.as_ref().filter(|e| !e.printed);
        format!(
            "{{\"index\":{},\"uuid\":{uuid},\"results\":[{}]{warnings}{}}}",
            self.index,
            results.join(","),
            error.map_or(String::new(), error_fields)
        )
    }
}

pub(super) fn error_fields(error: &AppError) -> String {
    format!(
        ",\"error\":{},\"error_kind\":\"{}\"",
        json::quoted(error.text()),
        error.kind.name()
    )
}

/// `error` is about the whole command, not about one GPU.
pub fn render_json(
    dry_run: bool,
    ok: bool,
    gpus: &[GpuResult],
    error: Option<&AppError>,
) -> String {
    let gpus: Vec<String> = gpus.iter().map(GpuResult::render_json).collect();
    format!(
        "{{\"dry_run\":{dry_run},\"ok\":{ok},\"gpus\":[{}]{}}}",
        gpus.join(","),
        error.map_or(String::new(), error_fields)
    )
}
