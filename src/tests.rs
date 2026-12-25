//! Apply and reset against fake GPUs. Nothing here reaches NVML or the real lock.

use super::*;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use crate::gpu::clock_lock::ClockLock;
use crate::gpu::domain::PowerInfo;
use crate::nvml::Result as NvmlResult;
use serde_json::{json, Value};
use std::cell::RefCell;

fn uuid(id: u32) -> String {
    format!("GPU-00000000-0000-0000-0000-{id:012}")
}

/// `fail` holds (gpu, call, error). `log` holds GPU calls and emitted lines in order.
/// `offset` is the core offset the cards have, and `offset_reads` holds whether the GPU was
/// locked during each read of it. `run` is the temporary directory that stands in for /run.
#[derive(Default)]
struct World {
    log: RefCell<Vec<String>>,
    offset: i32,
    offset_reads: RefCell<Vec<bool>>,
    fail: Vec<(u32, &'static str, NvmlError)>,
    lock_error: Option<(u32, fn() -> AppError)>,
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    run: rm::Temp,
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
impl World {
    fn record(&self, id: u32) -> Option<ClockLock> {
        rm::ClockRecord::read_for_test(&self.run.0, &uuid(id))
    }

    fn records_dir(&self) -> std::path::PathBuf {
        self.run.0.join("nvoc-public")
    }
}

#[derive(Clone, Copy)]
struct Fake<'a> {
    id: u32,
    world: &'a World,
}

impl Fake<'_> {
    fn log(self, text: String) {
        self.world.log.borrow_mut().push(text);
    }

    fn check(self, call: &str) -> NvmlResult<()> {
        match self
            .world
            .fail
            .iter()
            .find(|(id, name, _)| *id == self.id && *name == call)
        {
            Some((.., error)) => Err(error.clone()),
            None => Ok(()),
        }
    }

    /// The old record is gone before the clocks change, and the new one is not there yet.
    fn check_no_record(self) {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        assert_eq!(self.world.record(self.id), None);
    }

    fn is_locked(self) -> bool {
        let count = |event: &str| {
            let entry = format!("{} {event}", self.id);
            let log = self.world.log.borrow();
            log.iter().filter(|e| **e == entry).count()
        };
        count("locked") > count("unlocked")
    }

    fn call(self, name: &str, args: impl std::fmt::Display) -> NvmlResult<()> {
        self.log(format!("{} {name} {args}", self.id).trim_end().into());
        self.check(name)
    }
}

impl Gpu for Fake<'_> {
    fn validate(self) -> NvmlResult<()> {
        self.check("validate")
    }
    fn name(self) -> NvmlResult<String> {
        self.check("name")?;
        Ok(format!("Fake {}", self.id))
    }
    fn uuid(self) -> NvmlResult<String> {
        self.check("uuid")?;
        Ok(uuid(self.id))
    }
    fn locked<R>(self, operation: impl FnOnce() -> R) -> Result<R, AppError> {
        if let Some((_, error)) = self.world.lock_error.filter(|(id, _)| *id == self.id) {
            return Err(error());
        }
        self.log(format!("{} locked", self.id));
        let result = operation();
        self.log(format!("{} unlocked", self.id));
        Ok(result)
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn clock_record(self, uuid: &str) -> Result<rm::ClockRecord, rm::StateError> {
        assert!(self.is_locked(), "needs the GPU lock");
        rm::ClockRecord::for_test(&self.world.run.0, uuid)
    }
    fn power_info(self) -> NvmlResult<PowerInfo> {
        self.check("power_info")?;
        Ok(PowerInfo {
            limit_watts: 575,
            default_watts: 575,
            min_watts: 400,
            max_watts: 600,
        })
    }
    fn gpu_offset(self) -> NvmlResult<i32> {
        self.world.offset_reads.borrow_mut().push(self.is_locked());
        self.check("gpu_offset")?;
        Ok(self.world.offset)
    }
    fn lock_gpu_clocks(self, min: u32, max: u32) -> NvmlResult<()> {
        self.check_no_record();
        self.call("lock_gpu_clocks", format!("{min} {max}"))
    }
    fn unlock_gpu_clocks(self) -> NvmlResult<()> {
        self.check_no_record();
        self.call("unlock_gpu_clocks", "")
    }
    fn unlock_mem_clocks(self) -> NvmlResult<()> {
        self.call("unlock_mem_clocks", "")
    }
    fn set_gpu_offset(self, mhz: i32) -> NvmlResult<()> {
        self.call("set_gpu_offset", mhz)
    }
    fn set_mem_offset(self, mhz: i32) -> NvmlResult<()> {
        self.call("set_mem_offset", mhz)
    }
    fn set_power_limit(self, milliwatts: u32) -> NvmlResult<()> {
        self.call("set_power_limit", milliwatts)
    }
    fn reset_power_limit(self) -> NvmlResult<u32> {
        self.call("reset_power_limit", "")?;
        Ok(575)
    }
}

fn fail(fail: &[(u32, &'static str, NvmlError)]) -> World {
    World {
        fail: fail.to_vec(),
        ..World::default()
    }
}

/// Parse `args` and run them on `count` fake GPUs, connecting `tune_all` and `finish_json`
/// as `run_config` does. Does not cover `run_config` itself, the root check or the
/// `NvmlDevice` implementation of `Gpu`.
fn run_on(world: &World, count: u32, args: &str, emit: &dyn Fn(Line)) -> Result<(), AppError> {
    let config = cli::Config::try_from_iter(["nvoc"].into_iter().chain(args.split(' '))).unwrap();
    let devices: Vec<_> = (0..count).map(|id| (id, Fake { id, world })).collect();
    let mut gpus = Vec::new();
    let dry_run = config.operation.json_dry_run();
    let json = dry_run.is_some().then_some(&mut gpus);
    let result = if tune_all(&devices, &config.operation, json, emit) {
        Ok(())
    } else {
        Err(AppError::printed("aggregate"))
    };
    match dry_run {
        Some(dry_run) => finish_json(dry_run, &gpus, result, emit),
        None => result,
    }
}

/// Returns the log, and whether the exit code is 0.
fn run(world: &World, count: u32, args: &str) -> (Vec<String>, bool) {
    let result = run_on(world, count, args, &|line| {
        world.log.borrow_mut().push(match line {
            Line::Out(text) => format!("out: {text}"),
            Line::Err(text) => format!("err: {text}"),
        })
    });
    if let Err(e) = &result {
        assert!(e.printed, "main would print {e}");
    }
    (world.log.take(), result.is_ok())
}

/// Returns the GPU calls, the only document, and whether the exit code is 0.
fn run_json(world: &World, count: u32, args: &str) -> (Vec<String>, Value, bool) {
    let (mut log, ok) = run(world, count, &format!("{args} --json"));
    let document = log.pop().unwrap();
    let is_line = |entry: &String| entry.starts_with("out: ") || entry.starts_with("err: ");
    assert!(!log.iter().any(is_line), "more than one line: {log:?}");
    let document: Value = serde_json::from_str(document.strip_prefix("out: ").unwrap()).unwrap();
    assert_eq!(document["ok"], ok);
    (log, document, ok)
}

const APPLY: &str = "-c 200,2800 -o 150 -m -300 -p 104";

fn apply_results(statuses: [&str; 4]) -> Vec<Value> {
    let requested = [
        json!({"setting": "gpu_clocks", "requested_min_mhz": 200, "requested_max_mhz": 2800}),
        json!({"setting": "gpu_offset", "requested_mhz": 150}),
        json!({"setting": "mem_offset", "requested_mhz": -300}),
        json!({"setting": "power_limit", "requested_percent": 104}),
    ];
    let mut results = requested.to_vec();
    for (result, status) in results.iter_mut().zip(statuses) {
        result["status"] = status.into();
        if status == "failed" {
            result["error"] = "invalid argument".into();
        }
    }
    if matches!(statuses[3], "applied" | "preview") {
        results[3]["actual_w"] = 598.into();
    }
    results
}

fn reset_results(statuses: [&str; 5]) -> Vec<Value> {
    let requested = [
        json!({"setting": "gpu_offset", "requested_mhz": 0}),
        json!({"setting": "gpu_clocks"}),
        json!({"setting": "mem_clocks"}),
        json!({"setting": "mem_offset", "requested_mhz": 0}),
        json!({"setting": "power_limit", "requested_percent": 100}),
    ];
    let mut results = requested.to_vec();
    for (result, status) in results.iter_mut().zip(statuses) {
        result["status"] = status.into();
        if status == "failed" {
            result["error"] = "invalid argument".into();
        }
    }
    if statuses[4] == "applied" {
        results[4]["actual_w"] = 575.into();
    }
    results
}

const APPLY_CALLS: [&str; 4] = [
    "0 lock_gpu_clocks 200 2800",
    "0 set_gpu_offset 150",
    "0 set_mem_offset -300",
    "0 set_power_limit 598000",
];

const RESET_CALLS: [&str; 5] = [
    "0 set_gpu_offset 0",
    "0 unlock_gpu_clocks",
    "0 unlock_mem_clocks",
    "0 set_mem_offset 0",
    "0 reset_power_limit",
];

fn locked(calls: &[&str]) -> Vec<String> {
    [&["0 locked"], calls, &["0 unlocked"]]
        .concat()
        .into_iter()
        .map(String::from)
        .collect()
}

#[test]
fn json_success() {
    for (args, calls, results) in [
        (APPLY, &APPLY_CALLS[..], apply_results(["applied"; 4])),
        ("reset", &RESET_CALLS[..], reset_results(["applied"; 5])),
    ] {
        let (log, document, ok) = run_json(&World::default(), 1, args);
        assert!(ok);
        assert_eq!(log, locked(calls));
        assert_eq!(
            document,
            json!({"dry_run": false, "ok": true,
                "gpus": [{"index": 0, "uuid": uuid(0), "results": results}]})
        );
    }
}

#[test]
fn json_apply_skips_settings_after_a_failure() {
    let invalid = NvmlError::InvalidArgument;
    for (call, tried, statuses) in [
        (
            "lock_gpu_clocks",
            1,
            ["failed", "skipped", "skipped", "skipped"],
        ),
        (
            "set_gpu_offset",
            2,
            ["applied", "failed", "skipped", "skipped"],
        ),
        (
            "set_mem_offset",
            3,
            ["applied", "applied", "failed", "skipped"],
        ),
        (
            "set_power_limit",
            4,
            ["applied", "applied", "applied", "failed"],
        ),
        ("power_info", 3, ["applied", "applied", "applied", "failed"]),
    ] {
        let (log, document, ok) = run_json(&fail(&[(0, call, invalid.clone())]), 1, APPLY);
        assert!(!ok);
        assert_eq!(log, locked(&APPLY_CALLS[..tried]), "{call}");
        assert_eq!(
            document,
            json!({"dry_run": false, "ok": false,
                "gpus": [{"index": 0, "uuid": uuid(0), "results": apply_results(statuses)}]}),
            "{call}"
        );
    }
}

fn with_offset(offset: i32) -> World {
    World {
        offset,
        ..World::default()
    }
}

/// `APPLY` requests +150.
#[test]
fn apply_order_follows_the_current_offset() {
    let unreadable = || World {
        offset: 856,
        ..fail(&[(0, "gpu_offset", NvmlError::NotSupported)])
    };
    for (world, offset_first) in [
        (with_offset(856), true),
        (with_offset(151), true),
        (with_offset(150), false),
        (with_offset(149), false),
        (with_offset(-200), false),
        (unreadable(), false),
    ] {
        let mut calls = APPLY_CALLS;
        let mut lines = [
            "out: clocks: 200-2800MHz",
            "out: gpu offset: +150MHz",
            "out: mem offset: -300MHz",
            "out: power limit: 104% (598W)",
        ];
        let [mut applied, mut preview] = ["applied", "preview"].map(|s| apply_results([s; 4]));
        if offset_first {
            calls.swap(0, 1);
            lines.swap(0, 1);
            applied.swap(0, 1);
            preview.swap(0, 1);
        }

        let (log, document, ok) = run_json(&world, 1, APPLY);
        assert!(ok);
        assert_eq!(log, locked(&calls));
        assert_eq!(document["gpus"][0]["results"], json!(applied));

        let (log, ok) = run(&world, 1, APPLY);
        assert!(ok);
        let written: Vec<_> = calls.into_iter().zip(lines).collect();
        let written: Vec<_> = written
            .iter()
            .flat_map(|(call, line)| [*call, *line])
            .collect();
        assert_eq!(log[0], "out: gpu 0: Fake 0");
        assert_eq!(log[1..], locked(&written));
        assert_eq!(world.offset_reads.take(), [true; 2]);

        let dry_run = format!("{APPLY} --dry-run");
        let (log, document, ok) = run_json(&world, 1, &dry_run);
        assert!(ok);
        assert_eq!(log, [""; 0]);
        assert_eq!(document["gpus"][0]["results"], json!(preview));

        let (log, ok) = run(&world, 1, &dry_run);
        assert!(ok);
        assert_eq!(log[1..], lines.map(|line| format!("{line} (dry run)")));
        assert_eq!(world.offset_reads.take(), [false; 2]);
    }
}

#[test]
fn offset_is_only_read_with_clocks_and_offset() {
    let world = with_offset(856);
    for args in ["-o 0", "-c 200,2800", "-c 200,2800 -m 1 -p 100", "reset"] {
        for suffix in ["", " --dry-run"] {
            assert!(run(&world, 1, &format!("{args}{suffix}")).1);
            assert_eq!(world.offset_reads.take(), [false; 0], "{args}{suffix}");
        }
    }
}

#[test]
fn failed_lower_offset_skips_the_clocks() {
    let world = World {
        offset: 856,
        ..fail(&[(0, "set_gpu_offset", NvmlError::InvalidArgument)])
    };
    let (log, document, ok) = run_json(&world, 1, APPLY);
    assert!(!ok);
    assert_eq!(log, locked(&["0 set_gpu_offset 150"]));
    let mut results = apply_results(["skipped", "failed", "skipped", "skipped"]);
    results.swap(0, 1);
    assert_eq!(document["gpus"][0]["results"], json!(results));

    let (log, ok) = run(&world, 1, APPLY);
    assert!(!ok);
    assert_eq!(
        log,
        [
            "out: gpu 0: Fake 0",
            "0 locked",
            "0 set_gpu_offset 150",
            "0 unlocked",
            "err: error[gpu offset]: invalid argument",
        ]
    );
}

#[test]
fn json_reset_tries_everything() {
    let invalid = NvmlError::InvalidArgument;
    let world = fail(&[
        (0, "unlock_gpu_clocks", invalid.clone()),
        (0, "set_gpu_offset", invalid.clone()),
        (0, "reset_power_limit", invalid),
    ]);
    let (log, document, ok) = run_json(&world, 1, "reset");
    assert!(!ok);
    assert_eq!(log, locked(&RESET_CALLS));
    assert_eq!(
        document["gpus"][0]["results"],
        json!(reset_results([
            "failed", "failed", "applied", "applied", "failed"
        ]))
    );
}

#[test]
fn json_dry_run_only_previews() {
    for (args, results) in [
        (APPLY, apply_results(["preview"; 4])),
        ("reset", reset_results(["preview"; 5])),
    ] {
        let (log, document, ok) = run_json(&World::default(), 1, &format!("{args} --dry-run"));
        assert!(ok);
        assert_eq!(log, [""; 0]);
        assert_eq!(
            document,
            json!({"dry_run": true, "ok": true,
                "gpus": [{"index": 0, "uuid": uuid(0), "results": results}]})
        );
    }
}

#[test]
fn json_dry_run_reports_a_failed_power_read() {
    let world = fail(&[(0, "power_info", NvmlError::InvalidArgument)]);
    let (log, document, ok) = run_json(&world, 1, &format!("{APPLY} --dry-run"));
    assert!(!ok);
    assert_eq!(log, [""; 0]);
    assert_eq!(
        document["gpus"][0]["results"],
        json!(apply_results(["preview", "preview", "preview", "failed"]))
    );
}

#[test]
fn json_one_failing_gpu_does_not_stop_the_others() {
    let world = fail(&[(0, "set_gpu_offset", NvmlError::InvalidArgument)]);
    let (log, document, ok) = run_json(&world, 3, "-d all -o 100 -m 200");
    assert!(!ok);
    assert_eq!(
        log,
        [
            "0 locked",
            "0 set_gpu_offset 100",
            "0 unlocked",
            "1 locked",
            "1 set_gpu_offset 100",
            "1 set_mem_offset 200",
            "1 unlocked",
            "2 locked",
            "2 set_gpu_offset 100",
            "2 set_mem_offset 200",
            "2 unlocked",
        ]
    );
    let statuses: Vec<_> = document["gpus"]
        .as_array()
        .unwrap()
        .iter()
        .map(|gpu| {
            (
                gpu["index"].as_u64().unwrap(),
                gpu["results"][0]["status"].as_str().unwrap(),
                gpu["results"][1]["status"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        statuses,
        [
            (0, "failed", "skipped"),
            (1, "applied", "applied"),
            (2, "applied", "applied")
        ]
    );
}

#[test]
fn json_unsupported_gpu_is_not_written() {
    let world = fail(&[
        (0, "validate", NvmlError::NotSupported),
        (1, "validate", NvmlError::GpuIsLost),
        (1, "uuid", NvmlError::GpuIsLost),
    ]);
    for args in ["-d all -o 100", "reset -d all"] {
        let (log, document, ok) = run_json(&world, 3, args);
        assert!(!ok);
        assert!(log.iter().all(|call| call.starts_with("2 ")), "{log:?}");
        assert_eq!(
            document["gpus"][0],
            json!({"index": 0, "uuid": uuid(0), "results": [],
                "error": "not supported by this gpu", "error_kind": "unsupported"})
        );
        assert_eq!(
            document["gpus"][1],
            json!({"index": 1, "uuid": null, "results": [],
                "error": "gpu lost, reset required", "error_kind": "device"})
        );
        assert_eq!(document["gpus"][2]["results"][0]["status"], "applied");
    }
}

#[test]
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn lock_errors_stop_one_gpu() {
    let busy = "GPU busy, locked by another nvoc operation";
    let io = "state storage: permission denied";
    for (error, text, kind) in [
        (
            (|| rm::StateError::Busy.into()) as fn() -> AppError,
            busy,
            "busy",
        ),
        (
            || {
                rm::StateError::from(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
                    .into()
            },
            io,
            "lock",
        ),
    ] {
        let world = World {
            lock_error: Some((0, error)),
            ..World::default()
        };
        let (log, document, ok) = run_json(&world, 2, "-d all -o 100");
        assert!(!ok);
        assert_eq!(log, ["1 locked", "1 set_gpu_offset 100", "1 unlocked"]);
        assert_eq!(
            document["gpus"][0],
            json!({"index": 0, "uuid": uuid(0), "results": [], "error": text, "error_kind": kind})
        );
        assert_eq!(document["gpus"][1]["results"][0]["status"], "applied");

        let (log, ok) = run(&world, 2, "reset -d all");
        assert!(!ok);
        assert_eq!(
            log[..4],
            [
                "out: gpu 0: Fake 0".into(),
                format!("err: error[lock]: {text}"),
                "out: gpu 1: Fake 1".into(),
                "1 locked".into()
            ]
        );
    }
}

#[test]
fn json_errors_before_any_gpu() {
    let new = AppError::new;
    for (error, text, kind) in [
        (
            new("nvoc", NvmlError::NoPermission),
            "not root, did you forget sudo?",
            "permission",
        ),
        (
            new("driver", NvmlError::LibraryNotFound),
            "nvml not found, install nvidia-utils",
            "driver",
        ),
        (
            new("driver", NvmlError::Unknown(7)).or_kind(ErrorKind::Driver),
            "unknown nvml error",
            "driver",
        ),
        (
            new("device", NvmlError::NotFound).or_kind(ErrorKind::Device),
            "gpu not found, check nvoc list",
            "device",
        ),
        (
            AppError::msg("device", "no devices matched name 'a\"b\\\n'".into())
                .or_kind(ErrorKind::Device),
            "no devices matched name 'a\"b\\\n'",
            "device",
        ),
        (
            new("device", NvmlError::Timeout),
            "operation timed out",
            "other",
        ),
    ] {
        let lines = RefCell::new(Vec::new());
        let result = finish_json(false, &[], Err(error), &|line| {
            lines.borrow_mut().push(line)
        });
        // `main` exits with 1 and prints nothing more.
        assert!(result.unwrap_err().printed);
        let [Line::Out(document)] = &lines.take()[..] else {
            panic!("expected one line on stdout")
        };
        assert_eq!(
            serde_json::from_str::<Value>(document).unwrap(),
            json!({"dry_run": false, "ok": false, "gpus": [], "error": text, "error_kind": kind})
        );
    }
}

#[test]
fn power_is_clamped_to_the_limits_of_the_card() {
    for (percent, watts) in [(10, 400), (100, 575), (200, 600)] {
        let args = format!("-p {percent}");
        let (log, document, _) = run_json(&World::default(), 1, &args);
        assert_eq!(log, locked(&[&format!("0 set_power_limit {watts}000")]));
        assert_eq!(
            document["gpus"][0]["results"],
            json!([{"setting": "power_limit", "status": "applied",
                "requested_percent": percent, "actual_w": watts}])
        );
        let (log, _) = run(&World::default(), 1, &args);
        assert_eq!(log[3], format!("out: power limit: {percent}% ({watts}W)"));
    }
}

#[test]
fn text_lines_follow_each_write() {
    let (log, ok) = run(&World::default(), 1, APPLY);
    assert!(ok);
    assert_eq!(
        log,
        [
            "out: gpu 0: Fake 0",
            "0 locked",
            "0 lock_gpu_clocks 200 2800",
            "out: clocks: 200-2800MHz",
            "0 set_gpu_offset 150",
            "out: gpu offset: +150MHz",
            "0 set_mem_offset -300",
            "out: mem offset: -300MHz",
            "0 set_power_limit 598000",
            "out: power limit: 104% (598W)",
            "0 unlocked",
        ]
    );
    let (log, ok) = run(&World::default(), 1, "reset");
    assert!(ok);
    assert_eq!(
        log,
        [
            "out: gpu 0: Fake 0",
            "0 locked",
            "0 set_gpu_offset 0",
            "out: gpu offset: reset",
            "0 unlock_gpu_clocks",
            "out: gpu clocks: reset",
            "0 unlock_mem_clocks",
            "out: mem clocks: reset",
            "0 set_mem_offset 0",
            "out: mem offset: reset",
            "0 reset_power_limit",
            "out: power limit: reset",
            "0 unlocked",
        ]
    );
}

#[test]
fn text_dry_runs() {
    let (log, ok) = run(&World::default(), 1, &format!("{APPLY} --dry-run"));
    assert!(ok);
    assert_eq!(
        log,
        [
            "out: gpu 0: Fake 0",
            "out: clocks: 200-2800MHz (dry run)",
            "out: gpu offset: +150MHz (dry run)",
            "out: mem offset: -300MHz (dry run)",
            "out: power limit: 104% (598W) (dry run)",
        ]
    );
    let (log, ok) = run(&World::default(), 1, "reset --dry-run");
    assert!(ok);
    assert_eq!(
        log,
        [
            "out: gpu 0: Fake 0",
            "out: gpu offset: +0MHz (dry run)",
            "out: gpu clocks: reset (dry run)",
            "out: mem clocks: reset (dry run)",
            "out: mem offset: +0MHz (dry run)",
            "out: power limit: default (dry run)",
        ]
    );
}

#[test]
fn text_failures() {
    for (call, label, lines) in [
        ("lock_gpu_clocks", "clocks", 0),
        ("set_gpu_offset", "gpu offset", 1),
        ("set_mem_offset", "mem offset", 2),
        ("set_power_limit", "power limit", 3),
    ] {
        let world = fail(&[(0, call, NvmlError::InvalidArgument)]);
        let (log, ok) = run(&world, 1, APPLY);
        assert!(!ok);
        // Header, lock, a call and a line for each success, then the failure.
        assert_eq!(log.len(), 2 + 2 * lines + 3, "{log:?}");
        assert_eq!(
            log[log.len() - 2..],
            [
                "0 unlocked".into(),
                format!("err: error[{label}]: invalid argument")
            ]
        );
    }

    let invalid = NvmlError::InvalidArgument;
    let world = fail(&[
        (0, "unlock_mem_clocks", invalid.clone()),
        (0, "set_gpu_offset", invalid.clone()),
        (0, "reset_power_limit", invalid),
        (1, "validate", NvmlError::NotSupported),
        (2, "name", NvmlError::Unknown(1)),
    ]);
    let (log, ok) = run(&world, 3, "reset -d all");
    assert!(!ok);
    assert_eq!(
        log[..17],
        [
            "out: gpu 0: Fake 0",
            "0 locked",
            "0 set_gpu_offset 0",
            "err: error[gpu offset]: invalid argument",
            "err:   hint: clocks may remain elevated, try sudo nvoc -o 0",
            "0 unlock_gpu_clocks",
            "out: gpu clocks: reset",
            "0 unlock_mem_clocks",
            "err: error[mem clocks]: invalid argument",
            "0 set_mem_offset 0",
            "out: mem offset: reset",
            "0 reset_power_limit",
            "err: error[power limit]: invalid argument",
            "0 unlocked",
            "err: error[gpu 1]: not supported by this gpu",
            "out: gpu 2: unknown",
            "2 locked",
        ]
    );
}

// A child process, so that the real stdout and stderr can be compared.
#[test]
fn lines_reach_the_right_stream() {
    const CHILD: &str = "NVOC_STREAMS_CHILD";
    let invalid = || NvmlError::InvalidArgument;
    if let Ok(args) = std::env::var(CHILD) {
        let world = fail(&[
            (0, "set_gpu_offset", invalid()),
            (0, "set_mem_offset", invalid()),
        ]);
        assert!(run_on(&world, 1, &args, &Line::print).is_err());
        return;
    }
    let offset = "error[gpu offset]: invalid argument\n";
    for (args, stdout, stderr) in [
        (
            "-c 200,2800 -o 1 -m 2",
            "gpu 0: Fake 0\nclocks: 200-2800MHz\n",
            offset.to_owned(),
        ),
        (
            "reset",
            "gpu 0: Fake 0\ngpu clocks: reset\nmem clocks: reset\npower limit: reset\n",
            format!(
                "{offset}  hint: clocks may remain elevated, try sudo nvoc -o 0\n\
                 error[mem offset]: invalid argument\n"
            ),
        ),
        (
            "-o 1 --json",
            "{\"dry_run\":false,\"ok\":false,\"gpus\":[{\"index\":0,\"uuid\":\"GPU-00000000-0000-0000-0000-000000000000\",\"results\":\
             [{\"setting\":\"gpu_offset\",\"status\":\"failed\",\"requested_mhz\":1,\
             \"error\":\"invalid argument\"}]}]}\n",
            String::new(),
        ),
    ] {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::lines_reach_the_right_stream", "--nocapture"])
            .env(CHILD, args)
            .output()
            .unwrap();
        assert!(output.status.success());
        let actual = String::from_utf8(output.stdout).unwrap();
        // The test harness prints its own lines around these.
        assert!(actual.contains(stdout), "{args}: {actual}");
        assert_eq!(String::from_utf8(output.stderr).unwrap(), stderr, "{args}");
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod clock_record {
    use super::*;
    use std::fs;

    const LOCKED: Option<ClockLock> = Some(ClockLock::Locked {
        min: 200,
        max: 2800,
    });
    const UNLOCKED: Option<ClockLock> = Some(ClockLock::Unlocked);

    /// `Fake` also checks that no record is there while the clocks change.
    #[test]
    fn follows_apply_and_reset() {
        for json in ["", " --json"] {
            let world = World::default();
            assert_eq!(world.record(0), None);
            for (args, expected) in [
                (APPLY, LOCKED),
                ("reset", UNLOCKED),
                ("reset", UNLOCKED),
                ("-c 200,2800", LOCKED),
                (
                    "-c 300,2900",
                    Some(ClockLock::Locked {
                        min: 300,
                        max: 2900,
                    }),
                ),
            ] {
                assert!(run(&world, 1, &format!("{args}{json}")).1);
                assert_eq!(world.record(0), expected, "{args}{json}");
            }
        }
    }

    #[test]
    fn is_gone_after_a_failed_setter() {
        for (call, args) in [("lock_gpu_clocks", APPLY), ("unlock_gpu_clocks", "reset")] {
            let mut world = World::default();
            assert!(run(&world, 1, "-c 200,2800").1);
            assert_eq!(world.record(0), LOCKED);
            world.fail = vec![(0, call, NvmlError::InvalidArgument)];
            assert!(!run(&world, 1, args).1);
            assert_eq!(world.record(0), None, "{args}");
            assert_eq!(fs::read_dir(world.records_dir()).unwrap().count(), 0);
        }
    }

    #[test]
    fn is_about_the_clocks_and_not_the_other_settings() {
        for (args, expected) in [(APPLY, LOCKED), ("reset", UNLOCKED)] {
            let world = fail(&[(0, "set_gpu_offset", NvmlError::InvalidArgument)]);
            assert!(!run(&world, 1, args).1);
            assert_eq!(world.record(0), expected);
        }
    }

    #[test]
    fn is_left_alone_if_lowering_the_offset_fails() {
        let mut world = with_offset(856);
        assert!(run(&world, 1, "-c 200,2800").1);
        world.fail = vec![(0, "set_gpu_offset", NvmlError::InvalidArgument)];
        assert!(!run(&world, 1, "-c 200,3090 -o 0").1);
        assert_eq!(world.record(0), LOCKED);
    }

    #[test]
    fn is_left_alone_without_a_clock_write() {
        const OTHERS: [&str; 3] = ["-o 1 -m 2 -p 100", "-c 1,2 --dry-run", "reset --dry-run"];
        let world = World::default();
        for args in OTHERS {
            assert!(run(&world, 1, args).1);
            assert!(!world.records_dir().exists(), "{args}");
        }
        assert!(run(&world, 1, "-c 200,2800").1);
        let file = || {
            let mut entries = fs::read_dir(world.records_dir()).unwrap();
            let entry = entries.next().unwrap().unwrap();
            assert!(entries.next().is_none());
            use std::os::unix::fs::MetadataExt;
            (entry.file_name(), entry.metadata().unwrap().ino())
        };
        let before = file();
        for args in OTHERS {
            assert!(run(&world, 1, args).1);
            assert_eq!(file(), before, "{args}");
            assert_eq!(world.record(0), LOCKED, "{args}");
        }
    }

    #[test]
    fn is_kept_for_each_gpu() {
        let world = World::default();
        assert!(run(&world, 2, "-d all -c 200,2800").1);
        assert!(run(&world, 1, "reset").1);
        assert_eq!([world.record(0), world.record(1)], [UNLOCKED, LOCKED]);
    }

    // A child process, so that its stderr can be one that fails.
    #[test]
    fn unwritable_warning_does_not_stop_a_reset() {
        const CHILD: &str = "NVOC_RECORD_FULL_CHILD";
        const TEST: &str = "tests::clock_record::unwritable_warning_does_not_stop_a_reset";
        if std::env::var_os(CHILD).is_some() {
            let world = World::default();
            fs::write(world.records_dir(), "").unwrap();
            let (log, document, ok) = run_json(&world, 1, "reset");
            assert!(ok);
            assert_eq!(log, locked(&RESET_CALLS));
            assert_eq!(
                document["gpus"][0]["results"],
                json!(reset_results(["applied"; 5]))
            );
            println!("NVOC_TEST_RESET_FINISHED");
            return;
        }
        let full = fs::OpenOptions::new().write(true).open("/dev/full");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, "1")
            .stderr(full.unwrap())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("NVOC_TEST_RESET_FINISHED"),
            "{stdout}"
        );
    }

    // A child process, so that the real stderr can be compared.
    #[test]
    fn problem_warns_once_and_changes_nothing_else() {
        const CHILD: &str = "NVOC_RECORD_CHILD";
        const TEST: &str = "tests::clock_record::problem_warns_once_and_changes_nothing_else";
        if let Ok(child) = std::env::var(CHILD) {
            let (problem, args) = child.split_once(' ').unwrap();
            let world = World::default();
            match problem {
                "directory" => fs::write(world.records_dir(), "").unwrap(),
                "remove" | "write" => {
                    assert!(run(&world, 1, "-c 200,2800").1);
                    let entry = fs::read_dir(world.records_dir()).unwrap().next().unwrap();
                    let path = entry.unwrap().path();
                    if problem == "remove" {
                        fs::remove_file(&path).unwrap();
                        fs::create_dir(&path).unwrap();
                    } else {
                        fs::create_dir(path.with_extension("clocks.partial")).unwrap();
                    }
                }
                _ => unreachable!(),
            }
            assert!(run_on(&world, 1, args, &Line::print).is_ok());
            assert_eq!(world.record(0), None);
            return;
        }
        let end = "info may show an old clock lock or none\n";
        for (problem, error) in [
            ("directory", "Not a directory (os error 20)"),
            ("remove", "Is a directory (os error 21)"),
            ("write", "Is a directory (os error 21)"),
        ] {
            for args in [APPLY, "reset", "-c 200,2800 --json", "reset --json"] {
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", TEST, "--nocapture"])
                    .env(CHILD, format!("{problem} {args}"))
                    .output()
                    .unwrap();
                let stdout = String::from_utf8(output.stdout).unwrap();
                assert!(output.status.success(), "{problem} {args}: {stdout}");
                assert_eq!(
                    String::from_utf8(output.stderr).unwrap(),
                    format!("warning[clock record]: state storage: {error}, {end}"),
                    "{problem} {args}"
                );
                // The same output as without a problem.
                let expected = RefCell::new(String::new());
                run_on(&World::default(), 1, args, &|line| match line {
                    Line::Out(text) => *expected.borrow_mut() += &format!("{text}\n"),
                    Line::Err(text) => panic!("{text}"),
                })
                .unwrap_or_else(|e| panic!("{e}"));
                assert!(stdout.contains(&expected.take()), "{args}: {stdout}");
            }
        }
    }
}
