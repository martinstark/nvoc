use super::*;
use crate::cli::{Config, DeviceRef, Devices, Operation};

fn parse(args: &str) -> Result<(Devices, CurveArgs), clap::Error> {
    let config = Config::try_from_iter(["nvoc"].into_iter().chain(args.split_whitespace()))?;
    assert!(!config.operation.requests_experimental());
    let root = config.operation.requires_root();
    let Operation::Curve(args) = config.operation else {
        panic!("not a curve operation")
    };
    assert_eq!(root, args.edit.as_ref().is_some_and(|edit| !edit.dry_run));
    Ok((config.devices, args))
}

fn edit(args: &str) -> Edit {
    let args = parse(&format!("curve --experimental --dry-run {args}")).unwrap();
    args.1.edit.unwrap().load().unwrap()
}

fn mv(lo: u32, hi: u32) -> Selector {
    Selector::Millivolts {
        lo_uv: lo,
        hi_uv: hi,
    }
}

#[test]
fn showing_takes_only_device_and_json() {
    let (devices, args) = parse("curve").unwrap();
    assert!(!args.json && args.edit.is_none());
    assert!(matches!(devices, Devices::List(v) if v == [DeviceRef::Index(0)]));
    let (devices, args) = parse("curve -d all --json").unwrap();
    assert!(args.json && args.edit.is_none());
    assert!(matches!(devices, Devices::All));
}

#[test]
fn edits_combine_and_keep_their_order() {
    assert_eq!(edit("--reset"), Edit::Reset);
    assert_eq!(
        edit("--set 60-72=+30 --set 950mV=-15.125 --flatten 80"),
        Edit::Change {
            sets: vec![
                (Selector::Points(60, 72), 30_000),
                (mv(950_000, 950_000), -15_125)
            ],
            flatten: Some(Selector::Points(80, 80)),
        }
    );
    assert_eq!(
        edit("--flatten 456.25mv"),
        Edit::Change {
            sets: vec![],
            flatten: Some(mv(456_250, 456_250)),
        }
    );
}

#[test]
fn only_real_edits_require_root() {
    for (args, dry_run) in [("", false), ("--dry-run", true)] {
        for edit in ["--set 1=2", "--file -", "--flatten 1", "--reset"] {
            let args = parse(&format!("curve --experimental {args} {edit}"))
                .unwrap()
                .1;
            assert_eq!(args.edit.unwrap().dry_run, dry_run, "{edit}");
        }
    }
}

#[test]
fn invalid_combinations_are_usage_errors() {
    for args in [
        "curve --dry-run",
        "curve --experimental",
        "curve --experimental --dry-run",
        "curve --set 1=2",
        "curve --set 1=2 --dry-run",
        "curve --reset --dry-run",
        "curve --file - --dry-run",
        "curve --flatten 1 --dry-run",
        "curve --experimental --dry-run --set 1=2 --file -",
        "curve --experimental --dry-run --reset --set 1=2",
        "curve --experimental --dry-run --reset --file -",
        "curve --experimental --dry-run --reset --flatten 1",
        "curve --experimental --dry-run --flatten 1-2",
        "curve --experimental --dry-run --flatten 900-950mV",
        "curve --experimental --dry-run --flatten 1 --flatten 2",
        "curve --experimental --dry-run --set 1",
        "-o 10 curve",
    ] {
        assert_eq!(parse(args).unwrap_err().exit_code(), 2, "{args}");
    }
}

#[test]
fn selectors_and_offsets_are_exact() {
    for (text, expected) in [
        ("0", Selector::Points(0, 0)),
        ("60-72", Selector::Points(60, 72)),
        ("900mV", mv(900_000, 900_000)),
        ("450-456.25mV", mv(450_000, 456_250)),
    ] {
        let selector = parse_selector(text).unwrap();
        assert_eq!(selector, expected);
        assert!(selector.to_string().ends_with(text));
    }
    for text in [
        "",
        "-",
        "mV",
        "-5",
        "5-",
        "+5",
        "1.5",
        "72-60",
        "950-900mV",
        "900mV-950mV",
        "900 mV",
        "1-2-3",
        "65536",
        "900.1234mV",
        "900.mV",
        ".5mV",
        "5000000mV",
        "900V",
        "é",
    ] {
        assert!(parse_selector(text).is_err(), "{text}");
    }
    for (text, khz) in [
        ("0", 0),
        ("-0", 0),
        ("+30", 30_000),
        ("-15.5", -15_500),
        ("0.001", 1),
        ("2147483.647", i32::MAX),
    ] {
        assert_eq!(parse_offset(text), Ok(khz), "{text}");
    }
    for text in [
        "",
        "+",
        "-",
        "--5",
        "+-5",
        "1.",
        "1.0000",
        "1e3",
        "2147483.648",
        "5MHz",
        "٣",
    ] {
        assert!(parse_offset(text).is_err(), "{text}");
    }
}

#[test]
fn files_report_line_numbers_without_repeating_content() {
    let text = "# header\n\n 950mV = -15 # note\r\n60-72=+30\n";
    assert_eq!(
        parse_file(text).unwrap(),
        [
            (mv(950_000, 950_000), -15_000),
            (Selector::Points(60, 72), 30_000)
        ]
    );
    for bad in ["secret", "secret=5", "5=secret", "5==5"] {
        let error = parse_file(&format!("1=1\n\n{bad}\n2=2")).unwrap_err();
        assert!(error.starts_with("curve file line 3: "), "{error}");
        assert!(!error.contains("secret"), "{error}");
    }
    assert!(parse_file("").is_err() && parse_file("# only\n").is_err());
}

#[test]
fn files_are_bounded_text() {
    let path = std::env::temp_dir().join(format!("nvoc-curve-file-{}", std::process::id()));
    let read = |bytes: &[u8]| {
        std::fs::write(&path, bytes).unwrap();
        read_file(&path)
    };
    let limit = MAX_FILE as usize;
    let results = [
        read(&vec![b'#'; limit]),
        read(&vec![b'#'; limit + 1]),
        read(&[0xff]),
    ];
    std::fs::write(&path, "3=-1").unwrap();
    let args = format!("--flatten 4 --file {}", path.display());
    let loaded = edit(&args);
    std::fs::remove_file(&path).unwrap();
    assert_eq!(results[0].as_ref().map(String::len), Ok(limit));
    assert!(results[1].as_ref().unwrap_err().contains("64 KiB"));
    assert!(results[2].as_ref().unwrap_err().contains("UTF-8"));
    assert_eq!(
        loaded,
        Edit::Change {
            sets: vec![(Selector::Points(3, 3), -1000)],
            flatten: Some(Selector::Points(4, 4)),
        }
    );
    assert!(read_file(&path).unwrap_err().contains("cannot read"));
}
