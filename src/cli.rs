//! Command-line interface parsing and configuration

use crate::constants::app;
use clap::{Arg, ArgAction, Command};
use regex::Regex;
use std::ffi::OsString;

pub mod curve;

#[derive(Debug, Clone)]
pub enum DeviceRef {
    Index(u32),
    Uuid(String),
    Name(String),
    Regex(Regex),
}

impl PartialEq for DeviceRef {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (DeviceRef::Index(a), DeviceRef::Index(b)) => a == b,
            (DeviceRef::Uuid(a), DeviceRef::Uuid(b)) => a == b,
            (DeviceRef::Name(a), DeviceRef::Name(b)) => a.eq_ignore_ascii_case(b),
            (DeviceRef::Regex(a), DeviceRef::Regex(b)) => a.as_str() == b.as_str(),
            _ => false,
        }
    }
}

impl Eq for DeviceRef {}

#[derive(Debug, Clone)]
pub enum Devices {
    All,
    List(Vec<DeviceRef>),
}

impl Default for Devices {
    fn default() -> Self {
        Devices::List(vec![DeviceRef::Index(0)])
    }
}

#[derive(Debug, Clone, Copy)]
pub enum ListFormat {
    Human,
    UuidOnly,
    Json,
}

#[derive(Debug)]
pub struct OverclockParams {
    pub clocks: Option<(u32, u32)>,
    pub graphics_offset: Option<i32>,
    pub xbar_offset: Option<i32>,
    pub sys_offset: Option<i32>,
    pub xbar_msvdd: Option<i32>,
    pub sys_msvdd: Option<i32>,
    pub memory_offset: Option<i32>,
    pub power_limit: Option<u32>,
    /// `-d` was given.
    pub names_device: bool,
    pub dry_run: bool,
    pub json: bool,
}

impl OverclockParams {
    /// Nothing but `-o` and `-m` was given, apart from `--json`.
    pub fn only_offsets(&self) -> bool {
        let domains = [
            self.xbar_offset,
            self.sys_offset,
            self.xbar_msvdd,
            self.sys_msvdd,
        ];
        let others = self.clocks.is_some() || self.power_limit.is_some() || domains != [None; 4];
        !(others || self.names_device || self.dry_run)
    }
}

#[derive(Debug)]
pub enum Operation {
    Info {
        json: bool,
        experimental: bool,
    },
    Curve(curve::CurveArgs),
    Reset {
        experimental: bool,
        dry_run: bool,
        json: bool,
    },
    Overclock(OverclockParams),
    List(ListFormat),
    Capabilities {
        json: bool,
    },
}

impl Operation {
    pub fn requests_experimental(&self) -> bool {
        match self {
            Self::Reset { experimental, .. } => *experimental,
            Self::Overclock(p) => {
                p.xbar_offset.is_some()
                    || p.sys_offset.is_some()
                    || p.xbar_msvdd.is_some()
                    || p.sys_msvdd.is_some()
            }
            _ => false,
        }
    }

    pub fn requires_root(&self) -> bool {
        match self {
            Operation::Reset { dry_run, .. } => !dry_run,
            Operation::Overclock(params) => !params.dry_run,
            Operation::Curve(args) => args.edit.as_ref().is_some_and(|edit| !edit.dry_run),
            _ => false,
        }
    }

    /// The `dry_run` of an apply or reset that reports as JSON.
    pub fn json_dry_run(&self) -> Option<bool> {
        match self {
            Operation::Reset { dry_run, json, .. } => json.then_some(*dry_run),
            Operation::Overclock(params) => params.json.then_some(params.dry_run),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub struct Config {
    pub devices: Devices,
    pub operation: Operation,
}

fn parse_clocks(s: &str) -> std::result::Result<(u32, u32), String> {
    let parts: Vec<&str> = s.split(',').collect();
    if parts.len() != 2 {
        return Err("Clock format must be 'min,max'".into());
    }

    let min = parts[0]
        .parse::<u32>()
        .map_err(|_| "Invalid minimum clock value".to_string())?;
    let max = parts[1]
        .parse::<u32>()
        .map_err(|_| "Invalid maximum clock value".to_string())?;

    if min >= max {
        return Err("Minimum clock must be less than maximum clock".into());
    }

    Ok((min, max))
}

fn is_uuid_token(s: &str) -> bool {
    let upper = s.get(..4).map(|p| p.to_ascii_uppercase());
    matches!(upper.as_deref(), Some("GPU-") | Some("MIG-"))
}

/// If `tok` begins with `name:` or `n:` (case-insensitive), return the trimmed pattern.
fn extract_name_pattern(tok: &str) -> Option<&str> {
    if tok
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case("name:"))
    {
        return Some(tok[5..].trim());
    }
    if tok.get(..2).is_some_and(|p| p.eq_ignore_ascii_case("n:")) {
        return Some(tok[2..].trim());
    }
    None
}

/// If `tok` begins with `regex:` or `r:` (case-insensitive), return the trimmed pattern.
fn extract_regex_pattern(tok: &str) -> Option<&str> {
    if tok
        .get(..6)
        .is_some_and(|p| p.eq_ignore_ascii_case("regex:"))
    {
        return Some(tok[6..].trim());
    }
    if tok.get(..2).is_some_and(|p| p.eq_ignore_ascii_case("r:")) {
        return Some(tok[2..].trim());
    }
    None
}

fn parse_devices(s: &str) -> std::result::Result<Devices, String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err("device spec is empty".into());
    }

    let tokens: Vec<&str> = trimmed.split(',').map(str::trim).collect();

    if tokens.iter().any(|t| t.eq_ignore_ascii_case("all")) {
        if tokens.len() != 1 {
            return Err("'all' must be the sole -d value".into());
        }
        return Ok(Devices::All);
    }

    let mut refs: Vec<DeviceRef> = Vec::with_capacity(tokens.len());
    for tok in tokens {
        if tok.is_empty() {
            return Err("empty entry in -d list".into());
        }
        let r = if let Some(pattern) = extract_name_pattern(tok) {
            if pattern.is_empty() {
                return Err("empty -d name pattern".into());
            }
            DeviceRef::Name(pattern.to_string())
        } else if let Some(pattern) = extract_regex_pattern(tok) {
            if pattern.is_empty() {
                return Err("empty -d regex pattern".into());
            }
            let re =
                Regex::new(pattern).map_err(|e| format!("invalid -d regex '{pattern}': {e}"))?;
            DeviceRef::Regex(re)
        } else if is_uuid_token(tok) {
            let canon = canonicalize_uuid(tok);
            DeviceRef::Uuid(canon)
        } else {
            tok.parse::<u32>()
                .map(DeviceRef::Index)
                .map_err(|_| format!("invalid -d value: '{tok}'"))?
        };
        if refs.contains(&r) {
            return Err(format!("duplicate -d entry: '{tok}'"));
        }
        refs.push(r);
    }
    Ok(Devices::List(refs))
}

fn canonicalize_uuid(s: &str) -> String {
    // Uppercase the prefix (GPU-/MIG-) to match NVML's output. Body kept verbatim;
    // NVML's lookup is case-insensitive on the hex portion in practice.
    let mut out = String::with_capacity(s.len());
    for (i, c) in s.chars().enumerate() {
        if i < 4 {
            out.push(c.to_ascii_uppercase());
        } else {
            out.push(c);
        }
    }
    out
}

fn devices_arg() -> Arg {
    Arg::new("device")
        .short('d')
        .long("device")
        .value_name("SPEC")
        .help("GPU spec: index, UUID, 'name:<pat>' / 'n:<pat>', 'regex:<re>' / 'r:<re>', 'all', or a comma-separated mix")
        .default_value("0")
        .value_parser(parse_devices)
}

fn dry_run_arg() -> Arg {
    Arg::new("dry-run")
        .long("dry-run")
        .help("Preview")
        .action(ArgAction::SetTrue)
}

fn json_arg() -> Arg {
    Arg::new("json")
        .long("json")
        .help("Emit JSON")
        .action(ArgAction::SetTrue)
}

fn domain_arg(name: &'static str, unit: &'static str, help: &'static str) -> Arg {
    Arg::new(name)
        .long(name)
        .value_name(unit)
        .help(help)
        .help_heading("Experimental (--experimental required)")
        .requires("experimental")
        .allow_negative_numbers(true)
        .value_parser(clap::value_parser!(i32))
}

fn experimental_arg() -> Arg {
    Arg::new("experimental")
        .long("experimental")
        .help("Opt in to experimental XBAR/SYS tuning")
        .action(ArgAction::SetTrue)
}

// clap only supports single-character short flags. Expand the two MSVDD
// shortcuts before clap interprets the "m" as a clock offset value.
fn expand_msvdd(arg: OsString) -> OsString {
    let Some(text) = arg.to_str() else { return arg };
    for (short, long) in [
        ("-xm", "--xbar-msvdd-offset"),
        ("-ym", "--sys-msvdd-offset"),
    ] {
        if let Some(value) = text.strip_prefix(short) {
            if value.is_empty() {
                return long.into();
            }
            return format!("{long}={}", value.strip_prefix('=').unwrap_or(value)).into();
        }
    }
    arg
}

impl Config {
    pub fn from_args() -> Result<Self, clap::Error> {
        Self::try_from_iter(std::env::args_os())
    }

    pub(crate) fn try_from_iter<I, T>(args: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString>,
    {
        let mut args = args.into_iter().map(Into::into);
        let program = args.next();
        let args = program.into_iter().chain(args.map(expand_msvdd));
        let matches = Command::new(app::NAME)
            .version(app::VERSION)
            .author(app::AUTHOR)
            .about(app::DESCRIPTION)
            .subcommand_required(false)
            .args_conflicts_with_subcommands(true)
            .subcommand(
                Command::new("reset")
                    .about("Reset GPU to defaults")
                    .arg(experimental_arg())
                    .arg(devices_arg())
                    .arg(dry_run_arg())
                    .arg(json_arg()),
            )
            .subcommand(
                Command::new("info")
                    .about("Show GPU information")
                    .arg(devices_arg())
                    .arg(json_arg())
                    .arg(
                        experimental_arg()
                            .help("Show XBAR/SYS ranges and measured clocks (read-only)"),
                    ),
            )
            .subcommand(curve::command())
            .subcommand(
                Command::new("list")
                    .about("List visible GPUs")
                    .arg(
                        Arg::new("uuid")
                            .long("uuid")
                            .help("Print UUIDs only, one per line")
                            .action(ArgAction::SetTrue)
                            .conflicts_with("json"),
                    )
                    .arg(json_arg()),
            )
            .subcommand(
                Command::new("capabilities")
                    .about("List features of this build")
                    .arg(json_arg()),
            )
            .arg(domain_arg("xbar-offset", "MHz", "Absolute XBAR clock offset").short('x'))
            .arg(domain_arg("sys-offset", "MHz", "Absolute SYS clock offset").short('y'))
            .arg(domain_arg(
                "xbar-msvdd-offset",
                "mV",
                "XBAR MSVDD request (±50 mV, shortcut -xm)",
            ))
            .arg(domain_arg(
                "sys-msvdd-offset",
                "mV",
                "SYS MSVDD request (±50 mV, shortcut -ym)",
            ))
            .arg(experimental_arg().requires("domain-offsets"))
            .group(clap::ArgGroup::new("domain-offsets").multiple(true).args([
                "xbar-offset",
                "sys-offset",
                "xbar-msvdd-offset",
                "sys-msvdd-offset",
            ]))
            .arg(
                Arg::new("clocks")
                    .short('c')
                    .long("clocks")
                    .value_name("MIN,MAX")
                    .help("GPU clocks MHz")
                    .value_parser(parse_clocks),
            )
            .arg(
                Arg::new("offset")
                    .short('o')
                    .long("offset")
                    .value_name("GRAPHICS_OFFSET")
                    .help("GPU offset MHz")
                    .allow_hyphen_values(true)
                    .value_parser(clap::value_parser!(i32)),
            )
            .arg(
                Arg::new("memory-offset")
                    .short('m')
                    .long("memory-offset")
                    .value_name("MEMORY_OFFSET")
                    .help("Mem offset MHz")
                    .allow_hyphen_values(true)
                    .value_parser(clap::value_parser!(i32)),
            )
            .arg(
                Arg::new("power")
                    .short('p')
                    .long("power")
                    .value_name("PERCENT")
                    .help("Power limit % of default")
                    .value_parser(clap::value_parser!(u32)),
            )
            .arg(devices_arg())
            .arg(dry_run_arg())
            .arg(json_arg())
            .try_get_matches_from(args)?;

        match matches.subcommand() {
            Some(("reset", sub_matches)) => Ok(Config {
                devices: sub_matches
                    .get_one::<Devices>("device")
                    .cloned()
                    .unwrap_or_default(),
                operation: Operation::Reset {
                    experimental: sub_matches.get_flag("experimental"),
                    dry_run: sub_matches.get_flag("dry-run"),
                    json: sub_matches.get_flag("json"),
                },
            }),
            Some(("info", sub_matches)) => Ok(Config {
                devices: sub_matches
                    .get_one::<Devices>("device")
                    .cloned()
                    .unwrap_or_default(),
                operation: Operation::Info {
                    json: sub_matches.get_flag("json"),
                    experimental: sub_matches.get_flag("experimental"),
                },
            }),
            Some(("curve", sub_matches)) => Ok(Config {
                devices: sub_matches
                    .get_one::<Devices>("device")
                    .cloned()
                    .unwrap_or_default(),
                operation: Operation::Curve(curve::CurveArgs::from_matches(sub_matches)),
            }),
            Some(("list", sub_matches)) => {
                let format = if sub_matches.get_flag("uuid") {
                    ListFormat::UuidOnly
                } else if sub_matches.get_flag("json") {
                    ListFormat::Json
                } else {
                    ListFormat::Human
                };
                Ok(Config {
                    devices: Devices::default(),
                    operation: Operation::List(format),
                })
            }
            Some(("capabilities", sub_matches)) => Ok(Config {
                devices: Devices::default(),
                operation: Operation::Capabilities {
                    json: sub_matches.get_flag("json"),
                },
            }),
            _ => {
                let clocks = matches.get_one::<(u32, u32)>("clocks").copied();
                let graphics_offset = matches.get_one::<i32>("offset").copied();
                let memory_offset = matches.get_one::<i32>("memory-offset").copied();
                let xbar_offset = matches.get_one::<i32>("xbar-offset").copied();
                let power_limit = matches.get_one::<u32>("power").copied();

                if clocks.is_none()
                    && graphics_offset.is_none()
                    && memory_offset.is_none()
                    && !matches.contains_id("domain-offsets")
                    && power_limit.is_none()
                {
                    return Err(Command::new(app::NAME)
                        .error(clap::error::ErrorKind::MissingRequiredArgument, "No operation specified. Use a subcommand (info, curve, list, reset, capabilities) or provide overclock options (-c, -o, -m, -p)."));
                }

                Ok(Config {
                    devices: matches
                        .get_one::<Devices>("device")
                        .cloned()
                        .unwrap_or_default(),
                    operation: Operation::Overclock(OverclockParams {
                        clocks,
                        graphics_offset,
                        xbar_offset,
                        sys_offset: matches.get_one::<i32>("sys-offset").copied(),
                        xbar_msvdd: matches.get_one::<i32>("xbar-msvdd-offset").copied(),
                        sys_msvdd: matches.get_one::<i32>("sys-msvdd-offset").copied(),
                        memory_offset,
                        power_limit,
                        names_device: matches.value_source("device")
                            == Some(clap::parser::ValueSource::CommandLine),
                        dry_run: matches.get_flag("dry-run"),
                        json: matches.get_flag("json"),
                    }),
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn experimental_domain_group_accepts_combinations_and_requires_opt_in() {
        let flags = [
            "--xbar-offset",
            "--sys-offset",
            "--xbar-msvdd-offset",
            "--sys-msvdd-offset",
        ];
        for mask in 1..16 {
            let mut args = vec!["nvoc", "--dry-run", "-m", "10"];
            let mut expected = [None; 4];
            for (i, flag) in flags.iter().enumerate() {
                if mask & (1 << i) != 0 {
                    args.extend([*flag, "-3"]);
                    expected[i] = Some(-3);
                }
            }
            assert!(Config::try_from_iter(&args).is_err());
            args.push("--experimental");
            let op = Config::try_from_iter(args).unwrap().operation;
            assert!(op.requests_experimental() && !op.requires_root());
            let Operation::Overclock(p) = op else {
                panic!()
            };
            assert_eq!(
                [p.xbar_offset, p.sys_offset, p.xbar_msvdd, p.sys_msvdd],
                expected
            );
        }
        let sys = Config::try_from_iter(["nvoc", "--experimental", "--sys-offset", "0"]).unwrap();
        assert!(sys.operation.requires_root() && sys.operation.requests_experimental());
        assert!(Config::try_from_iter(["nvoc", "--experimental", "-o", "20"]).is_err());
    }

    #[test]
    fn domain_shortcuts_keep_clock_voltage_and_memory_offsets_separate() {
        for args in [
            "-x 100 -y -10 -xm 5 -ym -4 -m 300",
            "-x100 -y-10 -xm5 -ym-4 -m300",
            "-x=100 -y=-10 -xm=5 -ym=-4 -m=300",
        ] {
            let config = Config::try_from_iter(
                ["nvoc", "--experimental", "--dry-run"]
                    .into_iter()
                    .chain(args.split_whitespace()),
            )
            .unwrap();
            let Operation::Overclock(p) = config.operation else {
                panic!()
            };
            assert_eq!(
                [
                    p.xbar_offset,
                    p.sys_offset,
                    p.xbar_msvdd,
                    p.sys_msvdd,
                    p.memory_offset
                ],
                [Some(100), Some(-10), Some(5), Some(-4), Some(300)]
            );
        }
        for (short, long) in [
            ("-y", "--sys-offset"),
            ("-xm", "--xbar-msvdd-offset"),
            ("-ym", "--sys-msvdd-offset"),
        ] {
            assert!(Config::try_from_iter(["nvoc", short, "5"]).is_err());
            assert!(
                Config::try_from_iter(["nvoc", "--experimental", short, "5", long, "6"]).is_err()
            );
            assert!(Config::try_from_iter(["nvoc", "--experimental", short]).is_err());
        }
    }

    #[test]
    fn experimental_xbar_requests() {
        for (args, offset, root) in [
            ("--experimental --xbar-offset 100 --dry-run", 100, false),
            ("--experimental --xbar-offset 100", 100, true),
            ("--experimental -x 100", 100, true),
            (
                "-o 50 -m -20 -p 90 --experimental -x -100 --dry-run",
                -100,
                false,
            ),
            (
                "--experimental --xbar-offset -100 -o 50 -m -20 -p 90 -d 0,1",
                -100,
                true,
            ),
            ("--experimental --xbar-offset 0", 0, true),
        ] {
            let config =
                Config::try_from_iter(["nvoc"].into_iter().chain(args.split_whitespace())).unwrap();
            assert!(config.operation.requests_experimental());
            assert_eq!(config.operation.requires_root(), root);
            let Operation::Overclock(params) = config.operation else {
                panic!()
            };
            assert_eq!(params.xbar_offset, Some(offset));
            if offset < 0 {
                assert_eq!(params.graphics_offset, Some(50));
                assert_eq!(params.memory_offset, Some(-20));
                assert_eq!(params.power_limit, Some(90));
            }
        }
        let reset = Config::try_from_iter(["nvoc", "reset", "--experimental"])
            .unwrap()
            .operation;
        assert!(reset.requests_experimental() && reset.requires_root());
        for args in [vec!["nvoc", "reset"], vec!["nvoc", "-o", "10"]] {
            assert!(!Config::try_from_iter(args)
                .unwrap()
                .operation
                .requests_experimental());
        }
        for args in [
            vec!["nvoc", "--experimental"],
            vec!["nvoc", "-x", "100"],
            vec!["nvoc", "-o", "10", "--xbar-offset", "0"],
            vec!["nvoc", "--experimental", "--xbar-offset", "2147483648"],
            vec!["nvoc", "--experimental", "--xbar-offset", "-2147483649"],
        ] {
            assert!(Config::try_from_iter(args).is_err());
        }
    }

    #[test]
    fn ordinary_info_does_not_request_experimental_queries() {
        let config = Config::try_from_iter(["nvoc", "info"]).unwrap();
        assert!(matches!(
            config.operation,
            Operation::Info {
                json: false,
                experimental: false
            }
        ));
    }

    #[test]
    fn experimental_info_supports_json_and_device_selectors_without_requiring_root() {
        let config =
            Config::try_from_iter(["nvoc", "info", "--experimental", "--json", "-d", "all"])
                .unwrap();
        assert!(matches!(
            config.operation,
            Operation::Info {
                json: true,
                experimental: true
            }
        ));
        assert!(matches!(config.devices, Devices::All));
        assert!(!config.operation.requires_root());
    }

    #[test]
    fn capabilities_supports_json_without_requiring_root() {
        for (args, expected) in [
            (vec!["nvoc", "capabilities"], false),
            (vec!["nvoc", "capabilities", "--json"], true),
        ] {
            let op = Config::try_from_iter(args).unwrap().operation;
            assert!(!op.requires_root() && !op.requests_experimental());
            assert!(matches!(op, Operation::Capabilities { json } if json == expected));
        }
        for args in [
            vec!["nvoc", "capabilities", "-d", "0"],
            vec!["nvoc", "capabilities", "--experimental"],
            vec!["nvoc", "--json", "capabilities"],
        ] {
            assert!(Config::try_from_iter(args).is_err());
        }
    }

    #[test]
    fn apply_and_reset_support_json() {
        for (args, expected) in [
            ("-o 100", None),
            ("-o 100 --json", Some(false)),
            ("-c 200,2800 -m 5 -p 90 -d all --json --dry-run", Some(true)),
            ("reset --dry-run", None),
            ("reset --json", Some(false)),
            ("reset --json -d 0 --dry-run", Some(true)),
            ("--experimental -x 100 --json", Some(false)),
            ("--experimental -x 100 -o 5 --dry-run --json", Some(true)),
            ("reset --experimental --json", Some(false)),
            ("reset --experimental --dry-run --json", Some(true)),
        ] {
            let op = Config::try_from_iter(["nvoc"].into_iter().chain(args.split(' ')))
                .unwrap()
                .operation;
            assert_eq!(op.json_dry_run(), expected, "{args}");
            assert_eq!(op.requires_root(), !args.contains("--dry-run"), "{args}");
        }
        for args in [
            "--json",
            "--json --dry-run",
            "--json reset",
            "--experimental --json",
            "-x 100 --json",
        ] {
            let error =
                Config::try_from_iter(["nvoc"].into_iter().chain(args.split(' '))).expect_err(args);
            assert_eq!(error.exit_code(), 2, "{args}");
        }
    }

    #[test]
    fn reject_retired_advanced_flag_and_experimental_list() {
        for args in [
            vec!["nvoc", "list", "--experimental"],
            vec!["nvoc", "info", "--advanced"],
            vec!["nvoc", "reset", "--advanced"],
            vec!["nvoc", "--advanced", "-o", "100"],
        ] {
            assert!(Config::try_from_iter(args).is_err());
        }
    }

    fn list(refs: &[DeviceRef]) -> Devices {
        Devices::List(refs.to_vec())
    }

    #[test]
    fn parses_single_index() {
        match parse_devices("0").unwrap() {
            Devices::List(v) => assert_eq!(v, vec![DeviceRef::Index(0)]),
            _ => panic!("expected List"),
        }
    }

    #[test]
    fn parses_multiple_indices() {
        match parse_devices("0,2,3").unwrap() {
            Devices::List(v) => assert_eq!(
                v,
                vec![
                    DeviceRef::Index(0),
                    DeviceRef::Index(2),
                    DeviceRef::Index(3)
                ]
            ),
            _ => panic!("expected List"),
        }
    }

    #[test]
    fn parses_all_sugar() {
        assert!(matches!(parse_devices("all").unwrap(), Devices::All));
        assert!(matches!(parse_devices("ALL").unwrap(), Devices::All));
        assert!(matches!(parse_devices(" all ").unwrap(), Devices::All));
    }

    #[test]
    fn rejects_all_mixed_with_others() {
        assert!(parse_devices("0,all").is_err());
        assert!(parse_devices("all,1").is_err());
    }

    #[test]
    fn parses_gpu_uuid() {
        let s = "GPU-86c2a1f9-0489-21c0-3fd3-f08768de469d";
        match parse_devices(s).unwrap() {
            Devices::List(v) => {
                assert_eq!(v.len(), 1);
                assert!(matches!(v[0], DeviceRef::Uuid(_)));
            }
            _ => panic!("expected List"),
        }
    }

    #[test]
    fn parses_mig_uuid() {
        let s = "MIG-abcdef01-2345-6789-abcd-ef0123456789";
        match parse_devices(s).unwrap() {
            Devices::List(v) => {
                assert!(matches!(v[0], DeviceRef::Uuid(ref u) if u.starts_with("MIG-")));
            }
            _ => panic!("expected List"),
        }
    }

    #[test]
    fn uuid_prefix_is_case_insensitive() {
        assert!(matches!(
            parse_devices("gpu-abc").unwrap(),
            Devices::List(_)
        ));
        assert!(matches!(
            parse_devices("mig-abc").unwrap(),
            Devices::List(_)
        ));
    }

    #[test]
    fn canonicalizes_uuid_prefix_to_uppercase() {
        match parse_devices("gpu-abc").unwrap() {
            Devices::List(v) => match &v[0] {
                DeviceRef::Uuid(u) => assert!(u.starts_with("GPU-"), "got {u}"),
                _ => panic!("expected Uuid"),
            },
            _ => panic!("expected List"),
        }
    }

    #[test]
    fn parses_mixed_index_and_uuid() {
        let s = "0,GPU-abc,2";
        match parse_devices(s).unwrap() {
            Devices::List(v) => {
                assert_eq!(v.len(), 3);
                assert_eq!(v[0], DeviceRef::Index(0));
                assert!(matches!(v[1], DeviceRef::Uuid(_)));
                assert_eq!(v[2], DeviceRef::Index(2));
            }
            _ => panic!("expected List"),
        }
    }

    #[test]
    fn rejects_duplicate_index() {
        assert!(parse_devices("0,0").is_err());
        assert!(parse_devices("1,0,1").is_err());
    }

    #[test]
    fn rejects_duplicate_uuid() {
        let s = "GPU-abc,GPU-abc";
        assert!(parse_devices(s).is_err());
    }

    #[test]
    fn duplicate_uuid_check_is_case_insensitive_on_prefix() {
        // Both canonicalize to "GPU-abc", should collide.
        let s = "GPU-abc,gpu-abc";
        assert!(parse_devices(s).is_err());
    }

    #[test]
    fn rejects_invalid_tokens() {
        assert!(parse_devices("abc").is_err());
        assert!(parse_devices("0,abc").is_err());
        assert!(parse_devices("1.5").is_err());
        assert!(parse_devices("-1").is_err());
    }

    #[test]
    fn rejects_empty_entries() {
        assert!(parse_devices("").is_err());
        assert!(parse_devices(",").is_err());
        assert!(parse_devices("0,").is_err());
        assert!(parse_devices(",0").is_err());
    }

    #[test]
    fn trims_whitespace_around_tokens() {
        match parse_devices(" 0 , 1 ").unwrap() {
            Devices::List(v) => assert_eq!(v, vec![DeviceRef::Index(0), DeviceRef::Index(1)]),
            _ => panic!("expected List"),
        }
    }

    #[test]
    fn default_devices_is_index_zero() {
        match Devices::default() {
            Devices::List(v) => assert_eq!(v, vec![DeviceRef::Index(0)]),
            _ => panic!("expected List"),
        }
    }

    #[test]
    fn is_uuid_token_recognizes_prefixes() {
        assert!(is_uuid_token("GPU-abc"));
        assert!(is_uuid_token("gpu-abc"));
        assert!(is_uuid_token("Gpu-abc"));
        assert!(is_uuid_token("MIG-abc"));
        assert!(is_uuid_token("mig-abc"));
        assert!(!is_uuid_token("0"));
        assert!(!is_uuid_token("GPU"));
        assert!(!is_uuid_token("GPUS-abc"));
        assert!(!is_uuid_token("abc"));
    }

    // Sanity: helper returns the same shape as List(...) for inline construction in
    // future tests. Kept to suppress dead-code on the `list` helper.
    #[test]
    fn list_helper_constructs_list_variant() {
        assert!(matches!(list(&[DeviceRef::Index(0)]), Devices::List(_)));
    }

    #[test]
    fn parses_name_prefix() {
        match parse_devices("name:5090").unwrap() {
            Devices::List(v) => assert_eq!(v, vec![DeviceRef::Name("5090".into())]),
            _ => panic!("expected List"),
        }
    }

    #[test]
    fn parses_n_shorthand() {
        match parse_devices("n:5090").unwrap() {
            Devices::List(v) => assert_eq!(v, vec![DeviceRef::Name("5090".into())]),
            _ => panic!("expected List"),
        }
    }

    #[test]
    fn name_prefix_is_case_insensitive() {
        for spec in ["NAME:5090", "Name:5090", "naMe:5090", "N:5090", "n:5090"] {
            match parse_devices(spec).unwrap() {
                Devices::List(v) => {
                    assert_eq!(v, vec![DeviceRef::Name("5090".into())], "spec {spec}")
                }
                _ => panic!("expected List for {spec}"),
            }
        }
    }

    #[test]
    fn parses_name_with_space() {
        match parse_devices("name:5060 Ti").unwrap() {
            Devices::List(v) => assert_eq!(v, vec![DeviceRef::Name("5060 Ti".into())]),
            _ => panic!("expected List"),
        }
    }

    #[test]
    fn parses_n_shorthand_with_space() {
        match parse_devices("n:5060 Ti").unwrap() {
            Devices::List(v) => assert_eq!(v, vec![DeviceRef::Name("5060 Ti".into())]),
            _ => panic!("expected List"),
        }
    }

    #[test]
    fn trims_whitespace_around_name_pattern() {
        match parse_devices("name:  5090  ").unwrap() {
            Devices::List(v) => assert_eq!(v, vec![DeviceRef::Name("5090".into())]),
            _ => panic!("expected List"),
        }
    }

    #[test]
    fn rejects_empty_name_pattern() {
        assert!(parse_devices("name:").is_err());
        assert!(parse_devices("n:").is_err());
        assert!(parse_devices("name:   ").is_err());
    }

    #[test]
    fn parses_mixed_index_uuid_and_name() {
        match parse_devices("0,name:5090,GPU-abc").unwrap() {
            Devices::List(v) => {
                assert_eq!(v.len(), 3);
                assert_eq!(v[0], DeviceRef::Index(0));
                assert_eq!(v[1], DeviceRef::Name("5090".into()));
                assert!(matches!(v[2], DeviceRef::Uuid(_)));
            }
            _ => panic!("expected List"),
        }
    }

    #[test]
    fn rejects_duplicate_name_pattern_case_insensitive() {
        assert!(parse_devices("name:5090,name:5090").is_err());
        assert!(parse_devices("n:5090,N:5090").is_err());
        assert!(parse_devices("name:5090,n:5090").is_err());
        assert!(parse_devices("name:5060 Ti,n:5060 ti").is_err());
    }

    #[test]
    fn name_and_uuid_with_same_text_are_not_dupes() {
        // A name pattern and a UUID never collide since their variants differ.
        match parse_devices("name:GPU-abc,GPU-abc").unwrap() {
            Devices::List(v) => assert_eq!(v.len(), 2),
            _ => panic!("expected List"),
        }
    }

    #[test]
    fn name_token_takes_priority_over_uuid_dispatch() {
        // "name:GPU-..." should be a Name selector, not a UUID, even though the body
        // starts with the UUID prefix.
        match parse_devices("name:GPU-5090").unwrap() {
            Devices::List(v) => {
                assert_eq!(v.len(), 1);
                assert!(matches!(v[0], DeviceRef::Name(ref p) if p == "GPU-5090"));
            }
            _ => panic!("expected List"),
        }
    }

    #[test]
    fn bare_name_or_n_without_colon_falls_through_to_invalid() {
        assert!(parse_devices("name").is_err());
        assert!(parse_devices("n").is_err());
    }

    #[test]
    fn extract_name_pattern_recognizes_prefixes() {
        assert_eq!(extract_name_pattern("name:5090"), Some("5090"));
        assert_eq!(extract_name_pattern("NAME:5090"), Some("5090"));
        assert_eq!(extract_name_pattern("n:5090"), Some("5090"));
        assert_eq!(extract_name_pattern("N:5090"), Some("5090"));
        assert_eq!(extract_name_pattern("name: 5060 Ti "), Some("5060 Ti"));
        assert_eq!(extract_name_pattern("name:"), Some(""));
        assert_eq!(extract_name_pattern("n:"), Some(""));
        assert_eq!(extract_name_pattern("GPU-abc"), None);
        assert_eq!(extract_name_pattern("0"), None);
        assert_eq!(extract_name_pattern("name"), None);
        assert_eq!(extract_name_pattern("n"), None);
    }

    #[test]
    fn parses_regex_prefix() {
        match parse_devices("regex:50[89]0").unwrap() {
            Devices::List(v) => {
                assert_eq!(v.len(), 1);
                assert!(matches!(v[0], DeviceRef::Regex(ref re) if re.as_str() == "50[89]0"));
            }
            _ => panic!("expected List"),
        }
    }

    #[test]
    fn parses_r_shorthand() {
        match parse_devices("r:5090").unwrap() {
            Devices::List(v) => {
                assert!(matches!(v[0], DeviceRef::Regex(ref re) if re.as_str() == "5090"));
            }
            _ => panic!("expected List"),
        }
    }

    #[test]
    fn regex_prefix_is_case_insensitive() {
        for spec in ["REGEX:5090", "Regex:5090", "reGEx:5090", "R:5090", "r:5090"] {
            match parse_devices(spec).unwrap() {
                Devices::List(v) => assert!(
                    matches!(v[0], DeviceRef::Regex(ref re) if re.as_str() == "5090"),
                    "spec {spec}"
                ),
                _ => panic!("expected List for {spec}"),
            }
        }
    }

    #[test]
    fn parses_regex_with_space() {
        match parse_devices("regex:RTX 50[89]0").unwrap() {
            Devices::List(v) => {
                assert!(matches!(v[0], DeviceRef::Regex(ref re) if re.as_str() == "RTX 50[89]0"));
            }
            _ => panic!("expected List"),
        }
    }

    #[test]
    fn trims_whitespace_around_regex_pattern() {
        match parse_devices("regex:  5090  ").unwrap() {
            Devices::List(v) => {
                assert!(matches!(v[0], DeviceRef::Regex(ref re) if re.as_str() == "5090"));
            }
            _ => panic!("expected List"),
        }
    }

    #[test]
    fn rejects_empty_regex_pattern() {
        assert!(parse_devices("regex:").is_err());
        assert!(parse_devices("r:").is_err());
        assert!(parse_devices("regex:   ").is_err());
    }

    #[test]
    fn rejects_invalid_regex() {
        assert!(parse_devices("r:5[09").is_err());
        assert!(parse_devices("regex:(unclosed").is_err());
    }

    #[test]
    fn rejects_duplicate_regex_pattern() {
        assert!(parse_devices("r:5090,r:5090").is_err());
        assert!(parse_devices("regex:5090,r:5090").is_err());
    }

    #[test]
    fn regex_dup_check_is_case_sensitive() {
        // Unlike name patterns, regex dedup is an exact string compare: differing
        // case is two distinct selectors, not a duplicate.
        match parse_devices("r:RTX,r:rtx").unwrap() {
            Devices::List(v) => assert_eq!(v.len(), 2),
            _ => panic!("expected List"),
        }
    }

    #[test]
    fn regex_token_takes_priority_over_uuid_dispatch() {
        match parse_devices("r:GPU-5090").unwrap() {
            Devices::List(v) => {
                assert_eq!(v.len(), 1);
                assert!(matches!(v[0], DeviceRef::Regex(ref re) if re.as_str() == "GPU-5090"));
            }
            _ => panic!("expected List"),
        }
    }

    #[test]
    fn parses_mixed_index_uuid_name_and_regex() {
        match parse_devices("0,name:5090,r:50[89]0,GPU-abc").unwrap() {
            Devices::List(v) => {
                assert_eq!(v.len(), 4);
                assert_eq!(v[0], DeviceRef::Index(0));
                assert_eq!(v[1], DeviceRef::Name("5090".into()));
                assert!(matches!(v[2], DeviceRef::Regex(ref re) if re.as_str() == "50[89]0"));
                assert!(matches!(v[3], DeviceRef::Uuid(_)));
            }
            _ => panic!("expected List"),
        }
    }

    #[test]
    fn bare_regex_or_r_without_colon_falls_through_to_invalid() {
        assert!(parse_devices("regex").is_err());
        assert!(parse_devices("r").is_err());
    }

    #[test]
    fn extract_regex_pattern_recognizes_prefixes() {
        assert_eq!(extract_regex_pattern("regex:5090"), Some("5090"));
        assert_eq!(extract_regex_pattern("REGEX:5090"), Some("5090"));
        assert_eq!(extract_regex_pattern("r:5090"), Some("5090"));
        assert_eq!(extract_regex_pattern("R:5090"), Some("5090"));
        assert_eq!(
            extract_regex_pattern("regex: RTX 50[89]0 "),
            Some("RTX 50[89]0")
        );
        assert_eq!(extract_regex_pattern("regex:"), Some(""));
        assert_eq!(extract_regex_pattern("r:"), Some(""));
        assert_eq!(extract_regex_pattern("GPU-abc"), None);
        assert_eq!(extract_regex_pattern("0"), None);
        assert_eq!(extract_regex_pattern("regex"), None);
        assert_eq!(extract_regex_pattern("r"), None);
        assert_eq!(extract_regex_pattern("name:5090"), None);
    }

    #[test]
    fn dry_run_operations_do_not_require_root() {
        assert!(!Operation::Reset {
            experimental: false,
            dry_run: true,
            json: false
        }
        .requires_root());
        assert!(!Operation::Overclock(OverclockParams {
            clocks: Some((200, 2800)),
            graphics_offset: None,
            xbar_offset: None,
            sys_offset: None,
            xbar_msvdd: None,
            sys_msvdd: None,
            memory_offset: None,
            power_limit: None,
            names_device: false,
            dry_run: true,
            json: false,
        })
        .requires_root());
    }

    #[test]
    fn mutating_operations_require_root() {
        assert!(Operation::Reset {
            experimental: false,
            dry_run: false,
            json: false
        }
        .requires_root());
        assert!(Operation::Overclock(OverclockParams {
            clocks: None,
            graphics_offset: Some(100),
            xbar_offset: None,
            sys_offset: None,
            xbar_msvdd: None,
            sys_msvdd: None,
            memory_offset: None,
            power_limit: None,
            names_device: false,
            dry_run: false,
            json: false,
        })
        .requires_root());
    }

    #[test]
    fn read_only_operations_do_not_require_root() {
        assert!(!Operation::Info {
            json: false,
            experimental: false
        }
        .requires_root());
        assert!(!Operation::List(ListFormat::Human).requires_root());
        assert!(!Operation::Capabilities { json: false }.requires_root());
    }
}
