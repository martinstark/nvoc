//! Show the GPC voltage/frequency curve and its per-point offsets, or edit them.
use super::{domain::kilo, experimental::visit, outcome::error_fields};
use crate::{
    cli::{curve::CurveArgs, Devices},
    json,
    rm::{self, Curve, Installed, Selected},
    AppError, ErrorKind,
};
use std::fmt::Write;

mod edit;
pub(crate) use edit::{clear, preview_clear};

struct Reading {
    uuid: String,
    gpu_offset_mhz: Option<i32>,
    curve: Curve,
}

struct Gpu {
    index: u32,
    name: String,
    reading: Result<Reading, AppError>,
}

struct Report {
    driver: Option<String>,
    gpus: Vec<Gpu>,
    result: Result<(), AppError>,
}

/// `allowed` is the result of the root check, which only real edits can fail.
pub fn run(spec: &Devices, args: CurveArgs, allowed: Result<(), AppError>) -> Result<(), AppError> {
    match args.edit {
        Some(edit) => edit::run(spec, args.json, edit, allowed),
        None => show(spec, args.json),
    }
}

/// With `--json` the document already holds every error.
fn finish(result: Result<(), AppError>, as_json: bool) -> Result<(), AppError> {
    result.map_err(|e| {
        if as_json {
            AppError::printed("curve")
        } else {
            e
        }
    })
}

/// The JSON field for an error that belongs to no GPU.
fn top_level_error(result: &Result<(), AppError>) -> String {
    match result {
        Err(e) if !e.printed => error_fields(e),
        _ => String::new(),
    }
}

fn show(spec: &Devices, as_json: bool) -> Result<(), AppError> {
    let report = collect(Installed::open(), spec, |device| {
        let curve = rm::read_curve(device).and_then(|reading| reading.curve);
        Ok(curve?)
    });
    if as_json {
        println!("{}", report.render_json());
        return finish(report.result, as_json);
    }
    if !report.gpus.is_empty() {
        println!("driver: {}", report.driver.as_deref().unwrap_or("n/a"));
    }
    for gpu in &report.gpus {
        println!("gpu {}: {}", gpu.index, gpu.name);
        match &gpu.reading {
            Ok(reading) => print!("{}", reading.render_human()),
            Err(e) => eprintln!("error[gpu {}]: {}", gpu.index, e.text()),
        }
    }
    report.result
}

/// Its error is one of the GPU.
fn uuid_of(device: Selected<'_>) -> Result<String, AppError> {
    let uuid = device.uuid();
    uuid.map_err(|e| AppError::msg("curve", e).or_kind(ErrorKind::Device))
}

fn collect(
    owner: Result<Installed, String>,
    spec: &Devices,
    read: impl Fn(Selected<'_>) -> Result<Curve, AppError>,
) -> Report {
    let mut driver = None;
    let mut gpus = Vec::new();
    let result = owner
        .map_err(|e| AppError::msg("curve", e).or_kind(ErrorKind::Driver))
        .and_then(|owner| {
            visit(owner, spec, None, |index, device| {
                driver = driver.take().or_else(|| device.driver());
                let reading = uuid_of(device).and_then(|uuid| {
                    Ok(Reading {
                        uuid,
                        gpu_offset_mhz: device.graphics_offset(),
                        curve: read(device)?,
                    })
                });
                let ok = reading.is_ok();
                gpus.push(Gpu {
                    index,
                    name: device.name().unwrap_or_else(|_| "unknown".into()),
                    reading,
                });
                ok
            })
        });
    Report {
        driver,
        gpus,
        result,
    }
}

impl Report {
    fn render_json(&self) -> String {
        let driver = self.driver.as_deref().map_or("null".into(), json::quoted);
        let gpus: Vec<String> = self.gpus.iter().map(Gpu::render_json).collect();
        format!(
            "{{\"driver\":{driver},\"gpus\":[{}]{}}}",
            gpus.join(","),
            top_level_error(&self.result)
        )
    }
}

impl Gpu {
    fn render_json(&self) -> String {
        let reading = match &self.reading {
            Ok(reading) => reading,
            Err(e) => {
                let name = json::quoted(&self.name);
                let error = error_fields(e);
                return format!("{{\"index\":{},\"name\":{name}{error}}}", self.index);
            }
        };
        let (min, max) = reading.curve.range_mhz;
        let points: Vec<String> = reading
            .curve
            .points
            .iter()
            .map(|p| {
                format!(
                    "{{\"index\":{},\"voltage_mv\":{},\"mhz\":{},\"base_mhz\":{},\"offset_mhz\":{}}}",
                    p.index,
                    kilo(p.voltage_uv),
                    kilo(p.reported_khz),
                    kilo(p.base_khz),
                    kilo(p.offset_khz)
                )
            })
            .collect();
        format!(
            concat!(
                "{{\"index\":{},\"name\":{},\"uuid\":{},\"gpu_offset_mhz\":{},",
                "\"curve\":{{\"domain\":\"gpc\",\"offset_min_mhz\":{},\"offset_max_mhz\":{},\"points\":[{}]}}}}"
            ),
            self.index,
            json::quoted(&self.name),
            json::quoted(&reading.uuid),
            json::opt_num(reading.gpu_offset_mhz),
            min,
            max,
            points.join(",")
        )
    }
}

impl Reading {
    fn render_human(&self) -> String {
        let offset = self
            .gpu_offset_mhz
            .map_or("n/a".into(), |mhz| format!("{mhz}MHz"));
        let (min, max) = self.curve.range_mhz;
        let mut out = format!(
            "gpu offset: {offset}\npoint offset range: {min:+}..{max:+}MHz\n{:>5} {:>8} {:>11} {:>11} {:>13}\n",
            "point", "voltage", "clock", "base", "offset"
        );
        for p in &self.curve.points {
            let _ = writeln!(
                out,
                "{:>5} {:>6}mV {:>8}MHz {:>8}MHz {:>+10}MHz",
                p.index,
                kilo(p.voltage_uv),
                kilo(p.reported_khz),
                kilo(p.base_khz),
                kilo(p.offset_khz)
            );
        }
        if let Some((anchor, khz)) = self.curve.flat_from() {
            let _ = writeln!(
                out,
                "flat at {}MHz from {}mV",
                kilo(khz),
                kilo(anchor.voltage_uv)
            );
        }
        out
    }
}

#[cfg(test)]
mod tests;
