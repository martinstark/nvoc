//! Preview or write curve edits.
use super::{finish, top_level_error, uuid_of};
use crate::{
    cli::{
        curve::{Edit, EditArgs},
        Devices,
    },
    gpu::{domain::kilo, experimental::visit, outcome::error_fields},
    json,
    rm::{self, Installed, LockedGpu, Outcome, Plan, Reading, Selected, Status},
    AppError, ErrorKind,
};
use std::fmt::Write;

struct Gpu {
    index: u32,
    name: String,
    uuid: Option<String>,
    /// The error is one that stopped nvoc before it could look at the edit.
    outcome: Result<Outcome, AppError>,
}

struct Report {
    dry_run: bool,
    gpus: Vec<Gpu>,
    result: Result<(), AppError>,
}

/// `allowed` is the root check. It comes before the edit file and NVML.
pub(super) fn run(
    spec: &Devices,
    as_json: bool,
    args: EditArgs,
    allowed: Result<(), AppError>,
) -> Result<(), AppError> {
    let dry_run = args.dry_run;
    let input = allowed.and_then(|()| {
        let error = |e| AppError::msg("curve", e);
        let edit = args.load().map_err(error)?;
        let owner = Installed::open().map_err(|e| error(e).or_kind(ErrorKind::Driver))?;
        Ok((edit, owner))
    });
    let report = collect(input, spec, dry_run, |device, uuid, edit| {
        if dry_run {
            return preview(device, edit);
        }
        rm::with_gpu_lock(uuid, |lock| rm::set_curve(device, lock, edit))?
    });
    if as_json {
        println!("{}", report.render_json());
    } else {
        for gpu in &report.gpus {
            println!("gpu {}: {}", gpu.index, gpu.name);
            if let Ok(outcome) = &gpu.outcome {
                print!("{}", render_human(outcome));
            }
            if let Some(message) = gpu.error() {
                eprintln!("error[gpu {}]: {message}", gpu.index);
            }
        }
    }
    finish(report.result, as_json)
}

fn preview(device: Selected<'_>, edit: &Edit) -> Result<Outcome, AppError> {
    let reading = rm::read_curve(device)?;
    Ok(assess(&reading, edit, || {
        let driver = device.driver().ok_or("driver version unavailable")?;
        rm::curve_abi(&driver)
    }))
}

type Cleared = (Vec<String>, Result<(), String>);

/// The curve step of `reset --experimental`.
pub(crate) fn clear(device: Selected<'_>, lock: &LockedGpu<'_>) -> Cleared {
    let (warnings, result) = cleared(rm::set_curve(device, lock, &Edit::Reset));
    let advice = |e| format!("{e}. Check `nvoc curve`, and reboot if the problem persists");
    (warnings, result.map_err(advice))
}

pub(crate) fn preview_clear(device: Selected<'_>) -> Cleared {
    cleared(preview(device, &Edit::Reset))
}

/// Keeps the bare error. Its usual advice is to run the reset that is already running.
fn cleared(outcome: Result<Outcome, AppError>) -> Cleared {
    match outcome {
        Ok(outcome) => (outcome.plan.warnings, outcome.error.map_or(Ok(()), Err)),
        Err(error) => (vec![], Err(error.text().into())),
    }
}

fn collect(
    input: Result<(Edit, Installed), AppError>,
    spec: &Devices,
    dry_run: bool,
    operation: impl Fn(Selected<'_>, &str, &Edit) -> Result<Outcome, AppError>,
) -> Report {
    let mut gpus: Vec<Gpu> = Vec::new();
    let result = input.and_then(|(edit, owner)| {
        visit(owner, spec, None, |index, device| {
            let uuid = uuid_of(device);
            let gpu = Gpu {
                index,
                name: device.name().unwrap_or_else(|_| "unknown".into()),
                uuid: uuid.as_ref().ok().cloned(),
                outcome: uuid.and_then(|uuid| operation(device, &uuid, &edit)),
            };
            let ok = gpu.error().is_none();
            gpus.push(gpu);
            ok
        })
    });
    Report {
        dry_run,
        gpus,
        result,
    }
}

fn assess(
    reading: &Reading,
    edit: &Edit,
    check_set: impl FnOnce() -> Result<(), String>,
) -> Outcome {
    let plan = match rm::plan_edit(reading, edit) {
        Ok(plan) => plan,
        Err(error) => return Outcome::failed(Plan::default(), error),
    };
    if plan.changes.is_empty() {
        return Outcome::new(plan, Status::Unchanged);
    }
    match check_set() {
        Ok(()) => Outcome::new(plan, Status::Preview),
        Err(error) => Outcome::failed(plan, format!("write unavailable: {error}")),
    }
}

impl Report {
    fn render_json(&self) -> String {
        let gpus: Vec<String> = self.gpus.iter().map(Gpu::render_json).collect();
        format!(
            "{{\"dry_run\":{},\"ok\":{},\"gpus\":[{}]{}}}",
            self.dry_run,
            self.result.is_ok(),
            gpus.join(","),
            top_level_error(&self.result)
        )
    }
}

impl Gpu {
    fn error(&self) -> Option<String> {
        match &self.outcome {
            Ok(outcome) => outcome.message(),
            Err(error) => Some(error.text().into()),
        }
    }

    fn render_json(&self) -> String {
        let uuid = self.uuid.as_deref().map_or("null".into(), json::quoted);
        let results = match &self.outcome {
            Ok(outcome) => format!("[{}]", render_json(outcome)),
            Err(error) => format!("[]{}", error_fields(error)),
        };
        format!(
            "{{\"index\":{},\"uuid\":{uuid},\"results\":{results}}}",
            self.index
        )
    }
}

fn status_name(status: Status) -> &'static str {
    match status {
        Status::Preview => "preview",
        Status::Unchanged => "unchanged",
        Status::Applied => "applied",
        Status::Partial => "partial",
        Status::NotFlat => "not_flat",
        Status::Uncertain => "uncertain",
        Status::Failed => "failed",
    }
}

/// The offset a point stored after the write.
fn read_offset(outcome: &Outcome, index: u16) -> Option<f64> {
    let read = outcome.read_khz.as_ref()?;
    read.get(usize::from(index)).copied().map(kilo)
}

fn render_json(outcome: &Outcome) -> String {
    let plan = &outcome.plan;
    let points: Vec<String> = plan
        .changes
        .iter()
        .map(|c| {
            format!(
                concat!(
                    "{{\"index\":{},\"voltage_mv\":{},\"from_offset_mhz\":{},\"to_offset_mhz\":{},",
                    "\"requested_mhz\":{},\"read_offset_mhz\":{}}}"
                ),
                c.index,
                json::opt_num(c.voltage_uv.map(kilo)),
                kilo(c.from_khz),
                kilo(c.to_khz),
                json::opt_num(c.requested_khz.map(kilo)),
                json::opt_num(read_offset(outcome, c.index))
            )
        })
        .collect();
    let warnings: Vec<String> = plan.warnings.iter().map(|w| json::quoted(w)).collect();
    let plateau = outcome.plateau_khz.map_or(String::new(), |khz| {
        format!("\"plateau_mhz\":{},", kilo(khz))
    });
    let error = outcome.message().map_or(String::new(), |e| {
        format!(",\"error\":{}", json::quoted(&e))
    });
    format!(
        "{{\"setting\":\"curve\",\"status\":\"{}\",{plateau}\"points\":[{}],\"warnings\":[{}]{error}}}",
        status_name(outcome.status),
        points.join(","),
        warnings.join(",")
    )
}

fn known(value: Option<impl Into<i64>>, unit: &str) -> String {
    value.map_or("n/a".into(), |value| format!("{}{unit}", kilo(value)))
}

fn render_human(outcome: &Outcome) -> String {
    let mut out = String::new();
    let plan = &outcome.plan;
    let changes = &plan.changes;
    if !changes.is_empty() {
        let read = outcome.read_khz.as_ref().map_or("", |_| "     read back");
        let _ = writeln!(
            out,
            "{:>5} {:>8} {:>13} {:>13} {:>11}{read}",
            "point", "voltage", "offset", "new offset", "requested"
        );
    }
    for c in changes {
        let read =
            read_offset(outcome, c.index).map_or(String::new(), |mhz| format!(" {mhz:>+10}MHz"));
        let _ = writeln!(
            out,
            "{:>5} {:>8} {:>+10}MHz {:>+10}MHz {:>11}{read}",
            c.index,
            known(c.voltage_uv, "mV"),
            kilo(c.from_khz),
            kilo(c.to_khz),
            known(c.requested_khz, "MHz")
        );
    }
    for warning in &plan.warnings {
        let _ = writeln!(out, "warning: {warning}");
    }
    let _ = match outcome.status {
        Status::Preview => {
            if let Some(flatten) = &plan.flatten {
                let _ = writeln!(
                    out,
                    "the driver is expected to raise the points above {} to its {}MHz",
                    flatten.name,
                    kilo(flatten.requested_khz)
                );
            }
            writeln!(
                out,
                "curve: changed points: {} (dry run)\n\
                 experimental: SET implementation recognized, nothing sent",
                changes.len()
            )
        }
        Status::Unchanged => writeln!(out, "curve: no write needed"),
        Status::Applied => writeln!(
            out,
            "curve: changed points: {}, offsets read back",
            changes.len()
        ),
        _ => Ok(()),
    };
    if let Some(khz) = outcome.plateau_khz {
        let _ = writeln!(out, "plateau: {}MHz reported by the driver", kilo(khz));
    }
    out
}

#[cfg(test)]
mod tests;
