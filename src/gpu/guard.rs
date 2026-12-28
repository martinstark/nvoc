//! What `-o`, `-m` and both resets do about offsets that point edits left in the curve.
//! NVML stores its graphics offset in the same points.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use crate::rm::{curve_unsupported, Reading, RmError};
use crate::{
    cli::OverclockParams,
    gpu::{
        control::Gpu,
        domain::kilo,
        outcome::{Event, Outcome, Report, Setting, Status},
    },
    nvml::NvmlError,
    AppError, ErrorKind,
};

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    not(all(target_os = "linux", target_arch = "x86_64")),
    allow(dead_code)
)]
pub enum State {
    /// The driver has no such interface for this GPU, or nothing asked for the curve.
    Unsupported,
    Unknown(String, ErrorKind),
    /// All zero, or what `-o` alone would store.
    Explained,
    /// Explained, except for low points up to this voltage in uV that store 0. Either the
    /// board holds them there or they were edited.
    LowZeros(u32),
    /// The same offset in every point, but what NVML reports is not known.
    OffsetUnread,
    /// All zero, but NVML still reports a graphics offset that `-m` could bring back.
    Cleared,
    Edited,
}

/// The core offsets that a GPU has now.
#[derive(Debug)]
pub struct Curve {
    pub state: State,
    /// What each point stores, if that can be read.
    offsets_khz: Option<Vec<i32>>,
    graphics_mhz: Option<i32>,
}

impl Curve {
    /// `graphics` reads what NVML reports. An unreadable curve only asks for it if `always`.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub fn new(
        reading: Result<Reading, RmError>,
        always: bool,
        graphics: impl FnOnce() -> Option<i32>,
    ) -> Self {
        let graphics_mhz = (always || reading.is_ok()).then(graphics).flatten();
        let offsets_khz = reading.as_ref().ok().map(|r| r.offsets_khz().to_vec());
        let state = match reading {
            Ok(reading) if reading.cleared_under(graphics_mhz) => State::Cleared,
            Ok(reading) if reading.explained_by(graphics_mhz) => {
                match (reading.stored_khz(), graphics_mhz) {
                    ((highest, lowest), None) if highest == lowest => State::OffsetUnread,
                    _ => reading
                        .zero_up_to_uv()
                        .map_or(State::Explained, State::LowZeros),
                }
            }
            Ok(_) => State::Edited,
            Err(error) if curve_unsupported(&error) => State::Unsupported,
            Err(error) => State::Unknown(error.to_string(), error.kind()),
        };
        Self {
            state,
            offsets_khz,
            graphics_mhz,
        }
    }

    pub fn of<D: Gpu>(device: D, always: bool) -> Self {
        // Without the interface NVML has no offset that could be raised.
        let graphics = || match device.gpu_offset() {
            Err(NvmlError::NotSupported) => Some(0),
            offset => offset.ok(),
        };
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        return Self::new(device.curve(), always, graphics);
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        Self {
            state: State::Unsupported,
            offsets_khz: None,
            graphics_mhz: always.then(graphics).flatten(),
        }
    }

    /// What an apply has to know. `read` gets the `always` of `new`.
    pub fn for_apply(params: &OverclockParams, read: impl FnOnce(bool) -> Self) -> Self {
        if params.graphics_offset.is_none() && params.memory_offset.is_none() {
            return Self {
                state: State::Unsupported,
                offsets_khz: None,
                graphics_mhz: None,
            };
        }
        read(params.clocks.is_some() && params.graphics_offset.is_some())
    }

    fn graphics_khz(&self) -> Option<i64> {
        self.graphics_mhz.map(|mhz| i64::from(mhz) * 1000)
    }

    /// The highest and lowest offset of the points.
    fn stored_khz(&self) -> Option<(i32, i32)> {
        let offsets = || self.offsets_khz.iter().flatten().copied();
        offsets().max().zip(offsets().min())
    }

    /// The offset that raises clocks most. NVML's own can differ from what the points store.
    pub fn active_khz(&self) -> Option<i64> {
        let highest = self.stored_khz().map(|(highest, _)| highest.into());
        highest.or_else(|| self.graphics_khz())
    }

    /// Whether setting every point to `mhz` lowers some edited points and raises others
    /// above stock.
    pub fn mixed_around(&self, mhz: i32) -> bool {
        let khz = i64::from(mhz) * 1000;
        let around = |(high, low): (i32, i32)| i64::from(low) < khz && khz < i64::from(high);
        self.state == State::Edited && mhz > 0 && self.stored_khz().is_some_and(around)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// For a result, on one line.
    reason: String,
    /// For the terminal.
    pub text: String,
}

impl Refusal {
    /// `raised` is the offset that `-m` would put in every point, if it is known.
    fn new(params: &OverclockParams, raised: Option<i32>, edited: bool) -> Self {
        let why = match raised {
            Some(mhz) => format!("to {mhz:+}MHz, which raises clocks."),
            None => "to the graphics offset, which could not be read.".into(),
        };
        let why = format!("nothing applied: -m would also set every curve point {why}");
        let how = if params.names_device {
            "Choose the core offset in the same command. It applies to every GPU that -d selects:"
        } else {
            "Choose the core offset in the same command:"
        };
        let command = |mhz| match params.memory_offset {
            Some(memory) if params.only_offsets() => format!("sudo nvoc -o {mhz} -m {memory}"),
            _ => format!("add -o {mhz}"),
        };
        let mut choices = vec![(command(0), "stock core clocks".to_owned())];
        if let Some(mhz) = raised {
            let effect = format!("{mhz:+}MHz on every point, raises clocks");
            choices.push((command(mhz), effect));
        }
        let width = choices.iter().map(|c| c.0.len()).max().unwrap_or_default();
        let rows = choices.iter();
        let rows = rows.map(|(command, effect)| format!("\n    {command:width$}    {effect}"));
        let mut text = format!("{why}\n  {how}{}", rows.collect::<String>());
        let inline = choices.iter();
        let inline = inline.map(|(command, effect)| format!("`{command}` ({effect})"));
        let inline = inline.collect::<Vec<_>>().join(" or ");
        let mut reason = format!("{why} {how} {inline}.");
        if edited {
            let again = "Then apply your curve edits again.";
            text += &format!("\n  {again}");
            reason += &format!(" {again}");
        }
        Self { reason, text }
    }

    /// The result of each requested setting.
    pub fn outcome(&self, setting: Setting) -> Outcome {
        let status = match setting {
            Setting::MemOffset(_) => Status::Failed(self.reason.clone()),
            _ => Status::Skipped,
        };
        Outcome { setting, status }
    }
}

/// Whether the settings may go ahead, asked before anything is written. Setting the memory
/// offset, even to its current value, puts the NVML graphics offset back in every point. Only
/// `-m` without `-o` is refused, if that would raise a point above stock or cannot be known.
pub fn check(params: &OverclockParams, curve: &Curve) -> Result<Option<String>, Refusal> {
    let (graphics, memory) = (params.graphics_offset, params.memory_offset);
    match (&curve.state, graphics, memory) {
        (State::Edited | State::Cleared, None, Some(_)) => {
            let edited = curve.state == State::Edited;
            let below = |khz| {
                curve
                    .stored_khz()
                    .is_none_or(|(_, low)| i64::from(low) < khz)
            };
            match curve.graphics_khz() {
                Some(khz) if khz <= 0 || !below(khz) => Ok(None),
                _ => Err(Refusal::new(params, curve.graphics_mhz, edited)),
            }
        }
        (State::Unknown(error, _), ..) => Ok(Some(unchecked(error))),
        (State::LowZeros(_), Some(0), _) => Ok(None),
        (State::LowZeros(uv), ..) => Ok(Some(format!(
            "points up to {}mV store 0 and may be overwritten",
            kilo(*uv)
        ))),
        (State::OffsetUnread, None, Some(_)) => Ok(Some(
            "the NVML graphics offset could not be read, and -m may bring it back on every point"
                .into(),
        )),
        _ => Ok(None),
    }
}

/// The option that replaces the point edits of this curve. `-m` alone, or else `-o`.
pub fn replaced_by(params: &OverclockParams, curve: &Curve) -> Option<&'static str> {
    let memory = params.memory_offset.map(|_| "-m");
    let option = params.graphics_offset.map(|_| "-o").or(memory);
    option.filter(|_| curve.state == State::Edited)
}

/// What became of point edits after `-o` or `-m`, also after a failure. A write can report an
/// error and still take effect, so only the curve can tell.
pub fn read_back(
    params: &OverclockParams,
    before: &Curve,
    read: impl FnOnce() -> Curve,
) -> Vec<String> {
    let Some(option) = replaced_by(params, before) else {
        return Vec::new();
    };
    let curve = read();
    if curve.offsets_khz.is_none() {
        let error = match &curve.state {
            State::Unknown(error, _) => error,
            _ => "not supported",
        };
        let unchecked = unchecked(error);
        return vec![format!(
            "{option} may have replaced your curve edits, {unchecked}"
        )];
    }
    let replaced = (curve.offsets_khz != before.offsets_khz)
        .then(|| format!("{option} replaced your curve edits, apply the curve again"));
    let left = (params.graphics_offset == Some(0)).then(|| left_over(&curve));
    let left = left
        .flatten()
        .map(|left| format!("{left}, run `sudo nvoc reset --experimental`"));
    replaced.into_iter().chain(left).collect()
}

fn unchecked(error: &str) -> String {
    format!("curve offsets could not be checked: {error}")
}

fn left_over(curve: &Curve) -> Option<String> {
    let (highest, lowest) = curve.stored_khz().filter(|ends| *ends != (0, 0))?;
    Some(format!(
        "curve point offsets remain, from {:+}MHz to {:+}MHz",
        kilo(lowest),
        kilo(highest)
    ))
}

/// Why a reset cannot release the GPU clock lock, after it tried to clear both offsets.
/// `offset_failed` is about the core offset. The plain reset is the way out if the curve cannot
/// be read, so only `experimental` keeps the lock because of that.
pub fn lock_needed(curve: &Curve, offset_failed: bool, experimental: bool) -> Option<String> {
    let reason = match (curve.active_khz(), &curve.state) {
        (Some(khz), _) if khz > 0 => match curve.stored_khz() {
            Some(_) => format!("a curve point still stores {:+}MHz", kilo(khz)),
            None => format!("the graphics offset is still {:+}MHz", kilo(khz)),
        },
        // NVML's offset says little about the points if it could not be written to them.
        (Some(_), State::Unknown(error, _)) if experimental && offset_failed => format!(
            "the graphics offset was not cleared, and {}. \
             Plain `sudo nvoc reset` goes by the offset NVML reports and releases the lock",
            unchecked(error)
        ),
        (Some(_), _) => return None,
        (None, _) if offset_failed => "the graphics offset was not cleared and could not be read. \
             As a last resort, `sudo nvidia-smi -rgc` releases the lock with the offset possibly \
             still raised"
            .into(),
        (None, State::Unknown(error, _)) if experimental => format!(
            "{}, and neither could the graphics offset. \
             While they cannot be read, plain `sudo nvoc reset` releases the lock",
            unchecked(error)
        ),
        _ => return None,
    };
    Some(format!("not released, {reason}"))
}

/// Why a reset leaves the memory offset alone after the core offset could not be cleared:
/// setting it would raise points to the core offset that NVML still has.
pub fn memory_keeps_points(curve: &Curve) -> Option<String> {
    let (_, lowest) = curve.stored_khz()?;
    if curve.state == State::Explained {
        return None;
    }
    let raises = |khz| khz > i64::from(lowest);
    curve.graphics_khz().is_none_or(raises).then(|| {
        "not reset, it could put a graphics offset that was not cleared back in every point".into()
    })
}

/// The last step of a reset. False if point offsets remain, or if `reset --experimental`
/// cannot tell.
pub fn after_reset(curve: &Curve, experimental: bool, report: Report<'_>) -> bool {
    let (text, kind) = match (&curve.state, left_over(curve)) {
        (State::Unknown(error, kind), _) if experimental => {
            (format!("curve state unknown: {error}"), *kind)
        }
        (State::Unknown(error, _), _) => {
            report(Event::Warning(unchecked(error)));
            return true;
        }
        (_, Some(left)) => {
            // The experimental reset has no curve step for a table that `-o` explains.
            let next = "run `sudo nvoc curve --experimental --reset`, then `sudo nvoc reset`, \
                both with this version of nvoc or newer, and reboot if they persist";
            (format!("{left}, {next}"), ErrorKind::Other)
        }
        _ => return true,
    };
    report(Event::Error(AppError::msg("curve", text).or_kind(kind)));
    false
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
mod tests;
