//! `nvoc curve` arguments: point selectors, offsets and the edit file.
use super::{devices_arg, dry_run_arg, experimental_arg, json_arg};
use crate::gpu::domain::kilo;
use clap::{Arg, ArgAction, ArgGroup, ArgMatches, Command};
use std::{fs::File, io::Read, path::PathBuf};

const MAX_FILE: u64 = 64 * 1024;
const HEADING: &str = "Edits (--experimental required)";

/// Inclusive on both ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selector {
    Points(u16, u16),
    Millivolts { lo_uv: u32, hi_uv: u32 },
}

impl std::fmt::Display for Selector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::Points(lo, hi) if lo == hi => write!(f, "point {lo}"),
            Self::Points(lo, hi) => write!(f, "points {lo}-{hi}"),
            Self::Millivolts { lo_uv, hi_uv } if lo_uv == hi_uv => write!(f, "{}mV", kilo(lo_uv)),
            Self::Millivolts { lo_uv, hi_uv } => write!(f, "{}-{}mV", kilo(lo_uv), kilo(hi_uv)),
        }
    }
}

/// Offsets are stored values in kHz. They replace the graphics offset, not add to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Edit {
    Reset,
    Change {
        sets: Vec<(Selector, i32)>,
        flatten: Option<Selector>,
    },
}

#[derive(Debug)]
pub struct EditArgs {
    pub dry_run: bool,
    edit: Edit,
    file: Option<PathBuf>,
}

impl EditArgs {
    /// The complete edit, including the lines of `--file`.
    pub fn load(self) -> Result<Edit, String> {
        match (self.edit, self.file) {
            (Edit::Change { flatten, .. }, Some(path)) => Ok(Edit::Change {
                sets: parse_file(&read_file(&path)?)?,
                flatten,
            }),
            (edit, _) => Ok(edit),
        }
    }
}

#[derive(Debug)]
pub struct CurveArgs {
    pub json: bool,
    pub edit: Option<EditArgs>,
}

impl CurveArgs {
    pub(super) fn from_matches(matches: &ArgMatches) -> Self {
        let edit = matches.contains_id("edit").then(|| EditArgs {
            dry_run: matches.get_flag("dry-run"),
            edit: if matches.get_flag("reset") {
                Edit::Reset
            } else {
                Edit::Change {
                    sets: matches
                        .get_many("set")
                        .map_or(Vec::new(), |sets| sets.copied().collect()),
                    flatten: matches.get_one("flatten").copied(),
                }
            },
            file: matches.get_one("file").cloned(),
        });
        Self {
            json: matches.get_flag("json"),
            edit,
        }
    }
}

pub(super) fn command() -> Command {
    let edit = |name: &'static str, help: &'static str| {
        Arg::new(name).long(name).help(help).help_heading(HEADING)
    };
    Command::new("curve")
        .about("Show the GPU voltage/frequency curve, or change its offsets")
        .after_help(
            "SEL is a point (72), a range (60-72), a voltage (900mV) or a voltage range (450-900mV).\n\
             MHZ is the offset stored at that point. It replaces the graphics offset (-o) there:\n\
             with -o 856 active, --set 950mV=-15 requests 871MHz less at that point.",
        )
        .arg(devices_arg())
        .arg(json_arg())
        .arg(dry_run_arg().requires("edit"))
        .arg(
            experimental_arg()
                .help("Opt in to experimental curve edits")
                .requires("edit"),
        )
        .arg(
            edit("set", "Set the offset of the selected points (repeatable)")
                .value_name("SEL=MHZ")
                .action(ArgAction::Append)
                .value_parser(parse_set),
        )
        .arg(
            edit("file", "Read one SEL=MHZ per line from a file, or - for stdin")
                .value_name("PATH")
                .conflicts_with("set")
                .value_parser(clap::value_parser!(PathBuf)),
        )
        .arg(
            edit("flatten", "Lower every point above this one to the minimum offset")
                .value_name("SEL")
                .value_parser(parse_point),
        )
        .arg(
            edit("reset", "Set every offset to 0, including the one -o stored")
                .action(ArgAction::SetTrue)
                .conflicts_with_all(["set", "file", "flatten"]),
        )
        .group(
            ArgGroup::new("edit")
                .multiple(true)
                .args(["set", "file", "flatten", "reset"])
                .requires("experimental"),
        )
}

/// A plain decimal with up to three places, in thousandths.
fn parse_thousandths(s: &str) -> Option<u32> {
    let (whole, fraction) = match s.split_once('.') {
        Some((whole, fraction)) if (1..=3).contains(&fraction.len()) => (whole, fraction),
        Some(_) => return None,
        None => (s, ""),
    };
    if whole.is_empty() || !(whole.bytes().chain(fraction.bytes())).all(|b| b.is_ascii_digit()) {
        return None;
    }
    format!("{whole}{fraction:0<3}").parse().ok()
}

fn parse_offset(s: &str) -> Result<i32, String> {
    let (sign, digits) = match s.strip_prefix('-') {
        Some(digits) => (-1, digits),
        None => (1, s.strip_prefix('+').unwrap_or(s)),
    };
    parse_thousandths(digits)
        .and_then(|khz| i32::try_from(khz).ok())
        .map(|khz| sign * khz)
        .ok_or_else(|| "offset must be in MHz with up to 3 decimals".into())
}

fn parse_selector(s: &str) -> Result<Selector, String> {
    const ERROR: &str = "expected a point (72), range (60-72) or voltage (900mV, 450-900mV)";
    let (body, millivolts) = match s.len().checked_sub(2).and_then(|at| s.split_at_checked(at)) {
        Some((body, unit)) if unit.eq_ignore_ascii_case("mV") => (body, true),
        _ => (s, false),
    };
    let (lo, hi) = body.split_once('-').unwrap_or((body, body));
    let selector = if millivolts {
        let bounds = parse_thousandths(lo).zip(parse_thousandths(hi));
        bounds.map(|(lo_uv, hi_uv)| (lo_uv <= hi_uv, Selector::Millivolts { lo_uv, hi_uv }))
    } else {
        let point = |s: &str| {
            s.bytes()
                .all(|b| b.is_ascii_digit())
                .then(|| s.parse().ok())?
        };
        let bounds = point(lo).zip(point(hi));
        bounds.map(|(lo, hi)| (lo <= hi, Selector::Points(lo, hi)))
    };
    match selector {
        Some((true, selector)) => Ok(selector),
        Some((false, _)) => Err("the range is reversed".into()),
        None => Err(ERROR.into()),
    }
}

fn parse_point(s: &str) -> Result<Selector, String> {
    match parse_selector(s)? {
        Selector::Points(lo, hi) if lo != hi => Err("expected one point, not a range".into()),
        Selector::Millivolts { lo_uv, hi_uv } if lo_uv != hi_uv => {
            Err("expected one voltage, not a range".into())
        }
        selector => Ok(selector),
    }
}

fn parse_set(s: &str) -> Result<(Selector, i32), String> {
    let (selector, offset) = s.split_once('=').ok_or("expected SEL=MHZ")?;
    Ok((
        parse_selector(selector.trim())?,
        parse_offset(offset.trim())?,
    ))
}

fn read_file(path: &PathBuf) -> Result<String, String> {
    let error = |e| format!("cannot read the curve file: {e}");
    let input: Box<dyn Read> = if path.as_os_str() == "-" {
        Box::new(std::io::stdin())
    } else {
        Box::new(File::open(path).map_err(error)?)
    };
    let mut bytes = Vec::new();
    input
        .take(MAX_FILE + 1)
        .read_to_end(&mut bytes)
        .map_err(error)?;
    if bytes.len() as u64 > MAX_FILE {
        return Err("the curve file is larger than 64 KiB".into());
    }
    String::from_utf8(bytes).map_err(|_| "the curve file is not UTF-8 text".into())
}

/// Errors name the line but never repeat it, because root may read any path.
fn parse_file(text: &str) -> Result<Vec<(Selector, i32)>, String> {
    let mut sets = Vec::new();
    for (number, line) in (1..).zip(text.lines()) {
        let line = line.split('#').next().unwrap_or_default().trim();
        if !line.is_empty() {
            sets.push(parse_set(line).map_err(|e| format!("curve file line {number}: {e}"))?);
        }
    }
    if sets.is_empty() {
        return Err("the curve file has no edits".into());
    }
    Ok(sets)
}

#[cfg(test)]
mod tests;
