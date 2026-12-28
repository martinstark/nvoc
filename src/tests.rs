//! Apply and reset against fake GPUs. Nothing here reaches NVML or the real lock.

use super::*;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use crate::gpu::clock_lock::ClockLock;
use crate::gpu::domain::PowerInfo;
use crate::nvml::Result as NvmlResult;
use serde_json::{json, Value};
use std::cell::RefCell;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod curve;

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
    /// Tests with a curve are in `curve`.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn curve(self) -> Result<rm::Reading, rm::RmError> {
        Err(rm::RmError::ControlFailed {
            command: 0x2080_902c,
            status: 0x56,
        })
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
        json!({"setting": "mem_offset", "requested_mhz": 0}),
        json!({"setting": "gpu_clocks"}),
        json!({"setting": "mem_clocks"}),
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
    "0 set_mem_offset 0",
    "0 unlock_gpu_clocks",
    "0 unlock_mem_clocks",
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
    for args in ["-o 0", "-c 200,2800", "-c 200,2800 -m 1 -p 100"] {
        for suffix in ["", " --dry-run"] {
            assert!(run(&world, 1, &format!("{args}{suffix}")).1);
            assert_eq!(world.offset_reads.take(), [false; 0], "{args}{suffix}");
        }
    }
    // A reset asks once, before it releases the clock lock.
    let world = with_offset(0);
    assert!(run(&world, 1, "reset --dry-run").1);
    assert_eq!(world.offset_reads.take(), [false; 0]);
    assert!(run(&world, 1, "reset").1);
    assert_eq!(world.offset_reads.take(), [true]);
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
            "failed", "applied", "failed", "applied", "failed"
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
            "0 set_mem_offset 0",
            "out: mem offset: reset",
            "0 unlock_gpu_clocks",
            "out: gpu clocks: reset",
            "0 unlock_mem_clocks",
            "out: mem clocks: reset",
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
            "out: mem offset: +0MHz (dry run)",
            "out: gpu clocks: reset (dry run)",
            "out: mem clocks: reset (dry run)",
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
            "0 set_mem_offset 0",
            "out: mem offset: reset",
            "0 unlock_gpu_clocks",
            "out: gpu clocks: reset",
            "0 unlock_mem_clocks",
            "err: error[mem clocks]: invalid argument",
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

/// XBAR and SYS next to the fake GPUs. Real parts are `each` with the mock NVML library,
/// `apply_one`, `reset_one` and `preview_with`. The group itself is only pretended to be written:
/// `src/rm` tests that part.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod experimental {
    use super::*;
    use crate::gpu::experimental::{
        apply_one, curve_with, each, preview_with, reset_each, reset_one, with_cleanup, Card,
        RunOrdinary,
    };
    use crate::gpu::guard::Curve;
    use crate::gpu::outcome::{Domain, Setting};
    use crate::rm::{preview::Preview, GroupError, Installed, Request, Written};
    use std::cell::Cell;

    /// What happens to the group. Only `Blocked` and `NoPlan` stop before the ordinary settings.
    #[derive(Clone, Copy, PartialEq)]
    enum Group {
        Written,
        NoPlan,
        Blocked,
        Fails(&'static str, Written),
    }
    use Group::*;

    const UNSENT: Group = Fails("SET not submitted: x", Written::No);
    const UNCERTAIN: Group = Fails("SET outcome uncertain: x", Written::Unknown);
    const UNCLOSED: Group = Fails("offsets verified, RM close failed: x", Written::Yes);

    /// Not closed after an ordinary setting failed, which `set_offset` adds to its error.
    const UNCLOSED_EARLY: Group = Fails("RM close failed: x", Written::No);

    fn group_error(reason: &str, written: Written, targets: Option<Vec<Setting>>) -> GroupError {
        GroupError {
            targets,
            written,
            ..reason.to_owned().into()
        }
    }

    /// Returns the log, and whether the exit code is 0.
    fn finish(
        world: &World,
        json: bool,
        run: impl FnOnce(Option<&mut Vec<GpuResult>>, &dyn Fn(Line)) -> Result<(), AppError>,
    ) -> (Vec<String>, bool) {
        let emit = |line| {
            world.log.borrow_mut().push(match line {
                Line::Out(text) => format!("out: {text}"),
                Line::Err(text) => format!("err: {text}"),
            })
        };
        let mut gpus = Vec::new();
        let result = run(json.then_some(&mut gpus), &emit);
        let ok = if json {
            finish_json(false, &gpus, result, &emit).is_ok()
        } else {
            result.is_ok()
        };
        (world.log.take(), ok)
    }

    /// The `[xbar, sys, xbar msvdd, sys msvdd]` offsets of a card, and what happens to its group.
    #[derive(Clone, Copy)]
    struct Offsets {
        now: [i32; 4],
        /// The write of the safer offsets before the ordinary settings.
        first: Group,
        last: Group,
        /// Another program undoes the first write.
        lost: Option<Lost>,
        /// Another program makes an offset less safe before the second write.
        raised: bool,
        /// The ordinary device only opens once.
        opens_once: bool,
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Lost {
        /// Before the second write.
        Before,
        /// Before the second write, but it cannot be read afterwards.
        Unreadable,
        During,
    }

    impl From<Group> for Offsets {
        fn from(last: Group) -> Self {
            Self {
                now: [0; 4],
                first: Written,
                last,
                lost: None,
                raised: false,
                opens_once: false,
            }
        }
    }

    /// XBAR has +100 and the rest is 0.
    fn from_100(first: Group, last: Group) -> Offsets {
        Offsets {
            now: [100, 0, 0, 0],
            first,
            ..last.into()
        }
    }

    fn targets(request: Request) -> Vec<Setting> {
        let Request::Set {
            xbar_mhz,
            sys_mhz,
            xbar_mv,
            sys_mv,
        } = request
        else {
            unreachable!()
        };
        [
            xbar_mhz.map(|v| Setting::Domain(Domain::XbarOffset, v)),
            xbar_mv.map(|v| Setting::Domain(Domain::XbarMsvdd, v)),
            sys_mhz.map(|v| Setting::Domain(Domain::SysOffset, v)),
            sys_mv.map(|v| Setting::Domain(Domain::SysMsvdd, v)),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    /// Stands in for `Plan::safer`, which has its own test.
    fn safer(request: Request, now: [i32; 4]) -> Option<Request> {
        let Request::Set {
            xbar_mhz,
            sys_mhz,
            xbar_mv,
            sys_mv,
        } = request
        else {
            unreachable!()
        };
        let safer = Request::Set {
            xbar_mhz: xbar_mhz.filter(|v| *v < now[0]),
            sys_mhz: sys_mhz.filter(|v| *v < now[1]),
            xbar_mv: xbar_mv.filter(|v| *v > now[2]),
            sys_mv: sys_mv.filter(|v| *v > now[3]),
        };
        (!targets(safer).is_empty()).then_some(safer)
    }

    struct FakeCard<'a> {
        device: Fake<'a>,
        offsets: Offsets,
        /// The first write is still to come.
        has_first: Cell<bool>,
        /// What the first write changed.
        written: RefCell<Vec<Setting>>,
        opened: Cell<bool>,
        all: Vec<Setting>,
        ordinary: [Option<i32>; 2],
    }

    impl<'a> Card for FakeCard<'a> {
        type Ordinary = Fake<'a>;

        fn target_power(&self, percent: u32) -> Result<u32, String> {
            let info = self.device.power_info();
            let info = info.map_err(|e| e.user_message().to_owned())?;
            Ok(info.effective_watts_from_percentage(percent))
        }

        fn open_ordinary(&self) -> NvmlResult<Fake<'a>> {
            if self.opened.replace(true) && self.offsets.opens_once {
                return Err(NvmlError::GpuIsLost);
            }
            self.device.validate().map(|()| self.device)
        }

        fn curve(&self, always: bool) -> Curve {
            Curve::of(self.device, always)
        }

        fn safer(&self, request: Request) -> Result<Option<Request>, GroupError> {
            assert_eq!(targets(request), self.all, "all of the request is checked");
            if self.offsets.last == Blocked {
                return Err("outside driver range".to_owned().into());
            }
            let safer = safer(request, self.offsets.now);
            self.has_first.set(safer.is_some());
            Ok(safer)
        }

        fn set(
            &self,
            request: Request,
            offsets: [Option<i32>; 2],
            power_mw: Option<u32>,
            ordinary: &mut RunOrdinary<'_>,
        ) -> Result<(), GroupError> {
            let id = self.device.id;
            let request = targets(request);
            let is_first = self.has_first.take();
            let group = if is_first {
                self.offsets.first
            } else {
                self.offsets.last
            };
            if matches!(group, Blocked | NoPlan) {
                return Err("outside driver range".to_owned().into());
            }
            let mut pending = request.clone();
            let lost = matches!(self.offsets.lost, Some(Lost::Before | Lost::Unreadable));
            if !lost {
                pending.retain(|s| !self.written.borrow().contains(s));
            }
            if !is_first {
                assert_eq!(offsets, self.ordinary);
            }
            if let Err(e) = ordinary(&pending, is_first || lost || self.offsets.raised) {
                return Err(match group {
                    UNCLOSED_EARLY => GroupError {
                        unclosed: Some("RM close failed: x".into()),
                        ..format!("{e}, RM close failed: x").into()
                    },
                    _ => e.into(),
                });
            }
            if is_first {
                assert_eq!((offsets, power_mw), ([None; 2], None));
                let labels: Vec<_> = request.iter().map(Setting::label).collect();
                self.device.log(format!("{id} first {}", labels.join(", ")));
                self.written.replace(request);
            } else {
                self.device.log(format!("{id} group, power {power_mw:?}"));
            }
            match group {
                Fails(reason, written) => Err(group_error(reason, written, None)),
                _ => Ok(()),
            }
        }

        fn changed(&self, _: Request) -> bool {
            matches!(self.offsets.lost, Some(Lost::Before | Lost::During))
        }
    }

    /// `groups` has one entry for each GPU of the mock that `args` selects, from 0.
    fn apply<G: Copy + Into<Offsets>>(
        world: &World,
        args: &str,
        groups: &[G],
    ) -> (Vec<String>, bool) {
        let args = ["nvoc", "--experimental"]
            .into_iter()
            .chain(args.split(' '));
        let config = cli::Config::try_from_iter(args).unwrap();
        let Operation::Overclock(params) = &config.operation else {
            unreachable!()
        };
        let mut result = None;
        Installed::with_fixture(0, |owner| {
            let ids = Cell::new(0);
            result = Some(finish(world, params.json, |json, emit| {
                each(owner, &config.devices, json, emit, |_, sink| {
                    let id = ids.replace(ids.get() + 1);
                    let device = Fake { id, world };
                    let card = FakeCard {
                        device,
                        offsets: groups[id as usize].into(),
                        has_first: Cell::default(),
                        written: RefCell::default(),
                        opened: Cell::default(),
                        ordinary: [params.graphics_offset, params.memory_offset],
                        all: targets(Request::Set {
                            xbar_mhz: params.xbar_offset,
                            sys_mhz: params.sys_offset,
                            xbar_mv: params.xbar_msvdd,
                            sys_mv: params.sys_msvdd,
                        }),
                    };
                    device.locked(|| apply_one(params, sink, &card))?
                })
            }));
        });
        result.unwrap()
    }

    fn document(log: &mut Vec<String>) -> Value {
        let document = log.pop().unwrap();
        let is_line = |e: &String| e.starts_with("out: ") || e.starts_with("err: ");
        assert!(!log.iter().any(is_line), "more than one line: {log:?}");
        serde_json::from_str(document.strip_prefix("out: ").unwrap()).unwrap()
    }

    fn apply_json<G: Copy + Into<Offsets>>(
        world: &World,
        args: &str,
        groups: &[G],
    ) -> (Vec<String>, Value) {
        let (mut log, ok) = apply(world, &format!("{args} --json"), groups);
        let document = document(&mut log);
        assert_eq!(document["ok"], ok);
        (log, document)
    }

    type Row<'a> = (&'a str, &'a str, &'a str);

    /// `(setting, status, error)` of each result.
    fn summary(gpu: &Value) -> Vec<Row<'_>> {
        fn text<'a>(result: &'a Value, key: &str) -> &'a str {
            result.get(key).map_or("", |v| v.as_str().unwrap())
        }
        let results = gpu["results"].as_array().unwrap().iter();
        results
            .map(|r| (text(r, "setting"), text(r, "status"), text(r, "error")))
            .collect()
    }

    const MIXED: &str = "-x 100 -xm -5 -y 0 -ym -5 -c 200,2800 -o 150";
    const GROUP: [&str; 4] = ["xbar_offset", "xbar_msvdd", "sys_offset", "sys_msvdd"];

    fn group(status: &'static str, error: &'static str) -> Vec<Row<'static>> {
        GROUP.map(|setting| (setting, status, error)).to_vec()
    }

    fn with_group<'a>(
        ordinary: &[Row<'a>],
        status: &'static str,
        error: &'static str,
    ) -> Vec<Row<'a>> {
        [ordinary, &group(status, error)].concat()
    }

    #[test]
    fn apply_success() {
        let args = "-y -76 -xm 5 -x 100 -ym -5 -c 200,2800 -o 150 -p 104";
        for lowers_core in [false, true] {
            let world = with_offset(if lowers_core { 856 } else { 0 });
            let card = Offsets {
                now: [0, -100, 5, 0],
                ..Written.into()
            };
            let (log, document) = apply_json(&world, args, &[card]);
            let mut calls = vec![
                "0 lock_gpu_clocks 200 2800",
                "0 set_gpu_offset 150",
                "0 set_power_limit 598000",
                "0 group, power Some(598000)",
            ];
            let mut results = vec![
                json!({"setting": "gpu_clocks", "status": "applied",
                    "requested_min_mhz": 200, "requested_max_mhz": 2800}),
                json!({"setting": "gpu_offset", "status": "applied", "requested_mhz": 150}),
                json!({"setting": "power_limit", "status": "applied",
                    "requested_percent": 104, "actual_w": 598}),
                json!({"setting": "xbar_offset", "status": "applied", "requested_mhz": 100}),
                json!({"setting": "xbar_msvdd", "status": "applied", "requested_mv": 5}),
                json!({"setting": "sys_offset", "status": "applied", "requested_mhz": -76}),
                json!({"setting": "sys_msvdd", "status": "applied", "requested_mv": -5}),
            ];
            if lowers_core {
                calls.swap(0, 1);
                results.swap(0, 1);
            }
            assert_eq!(log, locked(&calls));
            assert_eq!(
                document,
                json!({"dry_run": false, "ok": true, "gpus": [{"index": 0,
                    "uuid": "GPU-12345678-1234-1234-1234-123456789abd", "results": results}]})
            );
        }
        let (log, ok) = apply(&World::default(), "-x 100 -o 150", &[Written]);
        assert!(ok);
        assert_eq!(
            log,
            [
                "out: gpu 0: Mock GPU",
                "0 locked",
                "0 set_gpu_offset 150",
                "out: gpu offset: +150MHz",
                "0 group, power None",
                "out: xbar offset: +100MHz",
                "0 unlocked",
            ]
        );
    }

    #[test]
    fn apply_of_the_group_alone_needs_no_ordinary_device() {
        let world = fail(&[(0, "validate", NvmlError::NotSupported)]);
        let (log, document) = apply_json(&world, "-x 100", &[Written]);
        assert_eq!(log, locked(&["0 group, power None"]));
        assert_eq!(
            summary(&document["gpus"][0]),
            [("xbar_offset", "applied", "")]
        );
    }

    #[test]
    fn blocked_plan_writes_nothing() {
        let (log, document) = apply_json(&World::default(), MIXED, &[Blocked]);
        assert_eq!(log, locked(&[]));
        let mut expected = group("failed", "outside driver range");
        expected.extend([("gpu_clocks", "skipped", ""), ("gpu_offset", "skipped", "")]);
        assert_eq!(summary(&document["gpus"][0]), expected);
        assert!(document["gpus"][0].get("error").is_none());

        let (log, ok) = apply(&World::default(), MIXED, &[Blocked]);
        assert!(!ok);
        assert_eq!(log[3..], ["err: error[gpu 0]: outside driver range"]);
    }

    #[test]
    fn ordinary_failure_skips_the_group() {
        let world = || fail(&[(0, "lock_gpu_clocks", NvmlError::InvalidArgument)]);
        let (log, document) = apply_json(&world(), MIXED, &[Written]);
        assert_eq!(log, locked(&["0 lock_gpu_clocks 200 2800"]));
        let ordinary = [
            ("gpu_clocks", "failed", "invalid argument"),
            ("gpu_offset", "skipped", ""),
        ];
        assert_eq!(
            summary(&document["gpus"][0]),
            with_group(&ordinary, "skipped", "")
        );
        assert!(document["gpus"][0].get("error").is_none());

        let (log, ok) = apply(&world(), MIXED, &[Written]);
        assert!(!ok);
        assert_eq!(
            log[4..],
            ["err: error[gpu 0]: error[clocks]: invalid argument, skipping experimental offsets"]
        );
    }

    #[test]
    fn close_failure_after_an_ordinary_failure_is_an_error_of_the_gpu() {
        let world = || fail(&[(0, "set_gpu_offset", NvmlError::InvalidArgument)]);
        let args = "-x 100 -o 150";
        let (_, document) = apply_json(&world(), args, &[UNCLOSED_EARLY]);
        let gpu = &document["gpus"][0];
        assert_eq!(
            summary(gpu),
            [
                ("gpu_offset", "failed", "invalid argument"),
                ("xbar_offset", "skipped", ""),
            ]
        );
        assert_eq!(gpu["error"], "RM close failed: x");
        assert_eq!(gpu["error_kind"], "other");

        let (log, ok) = apply(&world(), args, &[UNCLOSED_EARLY]);
        assert!(!ok);
        assert_eq!(
            log.last().unwrap(),
            "err: error[gpu 0]: error[gpu offset]: invalid argument, \
             skipping experimental offsets, RM close failed: x"
        );
    }

    #[test]
    fn group_failure_keeps_the_applied_settings() {
        let ordinary = [("gpu_clocks", "applied", ""), ("gpu_offset", "applied", "")];
        for (outcome, status, error, gpu_error) in [
            (UNSENT, "failed", "SET not submitted: x", None),
            (
                UNCERTAIN,
                "failed",
                "SET outcome uncertain: x, the offsets may have been written",
                None,
            ),
            (
                UNCLOSED,
                "applied",
                "",
                Some("ordinary settings applied, offsets verified, RM close failed: x"),
            ),
        ] {
            let (_, document) = apply_json(&World::default(), MIXED, &[outcome]);
            assert_eq!(document["ok"], false);
            let gpu = &document["gpus"][0];
            assert_eq!(summary(gpu), with_group(&ordinary, status, error));
            assert_eq!(gpu.get("error").and_then(Value::as_str), gpu_error);
            assert_eq!(gpu.get("error_kind").is_some(), gpu_error.is_some());

            let (log, ok) = apply(&World::default(), MIXED, &[outcome]);
            assert!(!ok);
            let Fails(reason, _) = outcome else {
                unreachable!()
            };
            assert_eq!(
                log.last().unwrap(),
                &format!("err: error[gpu 0]: ordinary settings applied, {reason}")
            );
        }
    }

    /// XBAR goes down and SYS goes up from what `from_100` has.
    const ORDER: &str = "-x 0 -xm 5 -y 50 -ym -5 -c 200,2860 -o 150";
    const FIRST: &str = "0 first xbar offset, xbar msvdd offset";
    const LOCK: &str = "0 lock_gpu_clocks 200 2860";

    fn rows<'a>(names: &[&'a str], status: &'a str, error: &'a str) -> Vec<Row<'a>> {
        names.iter().map(|name| (*name, status, error)).collect()
    }

    /// The names of `labels` in JSON.
    fn keys(labels: &[&'static str]) -> Vec<&'static str> {
        let key = |label: &&str| match *label {
            "xbar offset" => "xbar_offset",
            "xbar msvdd offset" => "xbar_msvdd",
            "sys offset" => "sys_offset",
            "sys msvdd offset" => "sys_msvdd",
            _ => unreachable!(),
        };
        labels.iter().map(key).collect()
    }

    /// `(now, first, last)` for the XBAR and SYS part of `ORDER`.
    type Split = ([i32; 4], &'static [&'static str], &'static [&'static str]);
    const SPLITS: [Split; 8] = {
        const X: &str = "xbar offset";
        const XM: &str = "xbar msvdd offset";
        const S: &str = "sys offset";
        const SM: &str = "sys msvdd offset";
        [
            ([100, 0, 0, 0], &[X, XM], &[S, SM]),
            ([-10, 60, 10, -10], &[S, SM], &[X, XM]),
            // XBAR: frequency and voltage down. SYS: up.
            ([100, 0, 10, -10], &[X, SM], &[XM, S]),
            // The other way round.
            ([-10, 60, 0, 0], &[XM, S], &[X, SM]),
            ([100, 60, 0, -10], &[X, XM, S, SM], &[]),
            ([-10, 0, 10, 0], &[], &[X, XM, S, SM]),
            ([0, 50, 5, -5], &[], &[X, XM, S, SM]),
            ([0, 50, 0, -5], &[XM], &[X, S, SM]),
        ]
    };

    #[test]
    fn safer_offsets_go_before_the_clock_lock() {
        const SET: &str = "0 set_gpu_offset 150";
        const GROUP: &str = "0 group, power None";
        let run = |now, core, args: &str, first: &[&'static str], last: &[&'static str]| {
            let card = Offsets {
                now,
                ..Written.into()
            };
            let (log, document) = apply_json(&with_offset(core), args, &[card]);
            let first_write = format!("0 first {}", first.join(", "));
            let (mut calls, mut ordinary) = ([LOCK, SET], ["gpu_clocks", "gpu_offset"]);
            if core > 150 {
                calls.reverse();
                ordinary.reverse();
            }
            let mut expected = calls.to_vec();
            expected.push(GROUP);
            if !first.is_empty() {
                expected.insert(0, &first_write);
            }
            assert_eq!(log, locked(&expected), "{now:?} {args}");
            assert_eq!(document["ok"], true);
            let order = [keys(first), ordinary.to_vec(), keys(last)].concat();
            assert_eq!(summary(&document["gpus"][0]), rows(&order, "applied", ""));
        };
        for (now, first, last) in SPLITS {
            run(now, 0, ORDER, first, last);
            run(now, 856, ORDER, first, last);
        }
        for (arg, label, safe) in [
            ("-x", "xbar offset", -5),
            ("-xm", "xbar msvdd offset", 5),
            ("-y", "sys offset", -5),
            ("-ym", "sys msvdd offset", 5),
        ] {
            let args = |value| format!("{arg} {value} -c 200,2860 -o 150");
            run([0; 4], 0, &args(safe), &[label], &[]);
            run([0; 4], 0, &args(-safe), &[], &[label]);
            run([0; 4], 0, &args(0), &[], &[label]);
        }
        let args = "-x 0 -xm 5 -y 50 -o 150";
        let (log, _) = apply_json(&World::default(), args, &[from_100(Written, Written)]);
        assert_eq!(log, locked(&[SET, GROUP]), "nothing to protect without -c");

        let (log, ok) = apply(&World::default(), ORDER, &[from_100(Written, Written)]);
        assert!(ok);
        assert_eq!(
            log[2..],
            [
                FIRST,
                "out: xbar offset: +0MHz",
                "out: xbar msvdd offset: +5mV",
                LOCK,
                "out: clocks: 200-2860MHz",
                SET,
                "out: gpu offset: +150MHz",
                GROUP,
                "out: sys offset: +50MHz",
                "out: sys msvdd offset: -5mV",
                "0 unlocked",
            ]
        );
    }

    #[test]
    fn nothing_goes_first_if_the_rest_cannot_be_set() {
        let blocked = from_100(Written, Blocked);
        let (log, document) = apply_json(&World::default(), ORDER, &[blocked]);
        assert_eq!(log, locked(&[]));
        let mut expected = group("failed", "outside driver range");
        expected.extend(rows(&["gpu_clocks", "gpu_offset"], "skipped", ""));
        assert_eq!(summary(&document["gpus"][0]), expected);

        let world = fail(&[(0, "validate", NvmlError::NotSupported)]);
        let (log, document) = apply_json(&world, ORDER, &[from_100(Written, Written)]);
        assert_eq!(log, locked(&[]));
        assert_eq!(document["gpus"][0]["results"], json!([]));
        assert_eq!(document["gpus"][0]["error_kind"], "unsupported");
    }

    #[test]
    fn failed_lowering_leaves_the_clock_lock_alone() {
        let uncertain = "SET outcome uncertain: x, the offsets may have been written";
        let unclosed = "offsets verified, RM close failed: x, skipping the other settings";
        for (first, status, error, gpu_error) in [
            (UNSENT, "failed", "SET not submitted: x", None),
            (UNCERTAIN, "failed", uncertain, None),
            (UNCLOSED, "applied", "", Some(unclosed)),
        ] {
            let world = World::default();
            let (log, document) = apply_json(&world, ORDER, &[from_100(first, Written)]);
            assert_eq!(log, locked(&[FIRST]));
            assert!(world.record(0).is_none());
            assert_eq!(document["ok"], false);
            let gpu = &document["gpus"][0];
            let others = ["gpu_clocks", "gpu_offset", "sys_offset", "sys_msvdd"];
            assert_eq!(
                summary(gpu),
                [
                    rows(&["xbar_offset", "xbar_msvdd"], status, error),
                    rows(&others, "skipped", "")
                ]
                .concat()
            );
            assert_eq!(gpu.get("error").and_then(Value::as_str), gpu_error);

            let (log, ok) = apply(&World::default(), ORDER, &[from_100(first, Written)]);
            assert!(!ok);
            let Fails(reason, _) = first else {
                unreachable!()
            };
            assert_eq!(
                log[2..],
                [
                    FIRST,
                    "0 unlocked",
                    &format!("err: error[gpu 0]: {reason}, skipping the other settings"),
                ]
            );
        }
    }

    #[test]
    fn failure_after_the_lowering_keeps_its_result() {
        const XBAR: [&str; 2] = ["xbar_offset", "xbar_msvdd"];
        const SYS: [&str; 2] = ["sys_offset", "sys_msvdd"];
        const ORDINARY: [&str; 2] = ["gpu_clocks", "gpu_offset"];
        let world = || fail(&[(0, "lock_gpu_clocks", NvmlError::InvalidArgument)]);
        let card = from_100(Written, Written);
        let (log, document) = apply_json(&world(), ORDER, &[card]);
        assert_eq!(log, locked(&[FIRST, LOCK]));
        let gpu = &document["gpus"][0];
        assert_eq!(
            summary(gpu),
            [
                rows(&XBAR, "applied", ""),
                rows(&["gpu_clocks"], "failed", "invalid argument"),
                rows(&["gpu_offset"], "skipped", ""),
                rows(&SYS, "skipped", ""),
            ]
            .concat()
        );
        assert!(gpu.get("error").is_none());
        let (log, _) = apply(&world(), ORDER, &[card]);
        assert_eq!(
            log.last().unwrap(),
            "err: error[gpu 0]: safer offsets applied, error[clocks]: invalid argument, \
             skipping the other experimental offsets"
        );
        let (log, _) = apply(&world(), "-x 0 -c 200,2860", &[card]);
        assert_eq!(
            log.last().unwrap(),
            "err: error[gpu 0]: safer offsets applied, error[clocks]: invalid argument"
        );

        let uncertain = "SET outcome uncertain: x, the offsets may have been written";
        let done = "safer offsets and ordinary settings applied";
        for (last, runs, status, error, prefix) in [
            (
                NoPlan,
                false,
                "failed",
                "outside driver range",
                "safer offsets applied",
            ),
            (UNSENT, true, "failed", "SET not submitted: x", done),
            (UNCERTAIN, true, "failed", uncertain, done),
            (UNCLOSED, true, "applied", "", done),
        ] {
            let card = from_100(Written, last);
            let (log, document) = apply_json(&World::default(), ORDER, &[card]);
            assert_eq!(log.contains(&LOCK.to_owned()), runs);
            let gpu = &document["gpus"][0];
            let group = rows(&SYS, status, error);
            let rest = if runs {
                [rows(&ORDINARY, "applied", ""), group]
            } else {
                [group, rows(&ORDINARY, "skipped", "")]
            };
            let expected = [rows(&XBAR, "applied", ""), rest.concat()].concat();
            assert_eq!(summary(gpu), expected);
            assert_eq!(gpu.get("error").is_some(), last == UNCLOSED);
            let (log, _) = apply(&World::default(), ORDER, &[card]);
            let text = log.last().unwrap();
            assert!(
                text.starts_with(&format!("err: error[gpu 0]: {prefix}, ")),
                "{text}"
            );

            // Without another offset to name, the error is one of the GPU.
            let (_, document) = apply_json(&World::default(), "-x 0 -c 200,2860", &[card]);
            let gpu = &document["gpus"][0];
            let clocks = if runs { "applied" } else { "skipped" };
            assert_eq!(
                summary(gpu),
                [("xbar_offset", "applied", ""), ("gpu_clocks", clocks, "")]
            );
            assert!(gpu["error"].as_str().unwrap().starts_with(prefix));
        }

        let card = Offsets {
            opens_once: true,
            ..from_100(Written, Written)
        };
        let (log, document) = apply_json(&World::default(), ORDER, &[card]);
        assert_eq!(log, locked(&[FIRST]));
        let gpu = &document["gpus"][0];
        let skipped = [rows(&ORDINARY, "skipped", ""), rows(&SYS, "skipped", "")].concat();
        assert_eq!(summary(gpu), [rows(&XBAR, "applied", ""), skipped].concat());
        assert_eq!(
            gpu["error"],
            "safer offsets applied, gpu lost, reset required"
        );
    }

    #[test]
    fn lost_first_write_is_not_reported_as_applied() {
        let lost_text = "the safer offsets changed after they were written";
        let maybe = format!("{lost_text}, the offsets may have been written");
        let during = format!("ordinary settings applied, SET not submitted: x, {lost_text}");
        let unclosed = format!("{lost_text}, RM close failed: x");
        // The last column is the error of the GPU if only safer offsets are requested.
        for (lost, last, runs, text, gpu_error) in [
            (Lost::Before, Written, false, lost_text, None),
            (Lost::Unreadable, Written, false, lost_text, None),
            (
                Lost::Before,
                UNCLOSED_EARLY,
                false,
                &unclosed,
                Some("RM close failed: x"),
            ),
            (
                Lost::During,
                UNSENT,
                true,
                &during,
                Some("ordinary settings applied, SET not submitted: x"),
            ),
        ] {
            let card = Offsets {
                lost: Some(lost),
                ..from_100(Written, last)
            };
            for (args, gpu_error) in [(ORDER, None), ("-x 0 -c 200,2860", gpu_error)] {
                let (log, document) = apply_json(&World::default(), args, &[card]);
                assert_eq!(log.contains(&LOCK.to_owned()), runs);
                assert_eq!(document["ok"], false);
                let gpu = &document["gpus"][0];
                let rows = summary(gpu);
                assert_eq!(rows[0], ("xbar_offset", "failed", &*maybe));
                let lock = rows.iter().find(|r| r.0 == "gpu_clocks").unwrap();
                assert_eq!(lock.1, if runs { "applied" } else { "skipped" });
                assert_eq!(gpu.get("error").and_then(Value::as_str), gpu_error);

                let (log, ok) = apply(&World::default(), args, &[card]);
                assert!(!ok);
                assert_eq!(log.last().unwrap(), &format!("err: error[gpu 0]: {text}"));
            }
        }
    }

    #[test]
    fn offset_raised_by_another_program_stops_before_the_clock_lock() {
        let error = "an XBAR or SYS offset became less safe during the command";
        let raised = |now| Offsets {
            raised: true,
            now,
            ..Written.into()
        };
        let ordinary = rows(&["gpu_clocks", "gpu_offset"], "skipped", "");
        let args = "-x 0 -y 50 -c 200,2860 -o 150";
        let (log, document) = apply_json(&World::default(), args, &[raised([0; 4])]);
        assert_eq!(log, locked(&[]));
        let failed = rows(&["xbar_offset", "sys_offset"], "failed", error);
        assert_eq!(
            summary(&document["gpus"][0]),
            [failed, ordinary.clone()].concat()
        );

        let (log, document) = apply_json(&World::default(), args, &[raised([100, 0, 0, 0])]);
        assert_eq!(log, locked(&["0 first xbar offset"]));
        let gpu = &document["gpus"][0];
        let xbar = rows(&["xbar_offset"], "applied", "");
        let sys = rows(&["sys_offset"], "failed", error);
        assert_eq!(summary(gpu), [xbar, sys, ordinary].concat());
        assert!(gpu.get("error").is_none());
        let (log, _) = apply(&World::default(), args, &[raised([100, 0, 0, 0])]);
        assert_eq!(
            log.last().unwrap(),
            &format!("err: error[gpu 0]: safer offsets applied, {error}")
        );

        let (_, document) = apply_json(&World::default(), "-x 0 -o 5", &[raised([0; 4])]);
        assert_eq!(document["ok"], true, "nothing to protect without -c");
    }

    #[test]
    fn each_gpu_has_its_own_order() {
        let cards = [from_100(Written, Written), Written.into()];
        let args = "-d all -x 0 -c 200,2860";
        let (_, document) = apply_json(&World::default(), args, &cards);
        for (gpu, order) in [
            (0, ["xbar_offset", "gpu_clocks"]),
            (1, ["gpu_clocks", "xbar_offset"]),
        ] {
            assert_eq!(summary(&document["gpus"][gpu]), rows(&order, "applied", ""));
        }
        let cards = [from_100(UNCERTAIN, Written), from_100(Written, Written)];
        let (_, document) = apply_json(&World::default(), args, &cards);
        assert_eq!(document["ok"], false);
        assert_eq!(
            summary(&document["gpus"][0])[1],
            ("gpu_clocks", "skipped", "")
        );
        assert_eq!(
            summary(&document["gpus"][1]),
            rows(&["xbar_offset", "gpu_clocks"], "applied", "")
        );
    }

    #[test]
    fn unreadable_power_limits_stop_everything() {
        let world = fail(&[(0, "power_info", NvmlError::Timeout)]);
        let (log, document) = apply_json(&world, "-x 1 -o 5 -p 90", &[Written]);
        assert_eq!(log, locked(&[]));
        assert_eq!(
            summary(&document["gpus"][0]),
            [
                ("power_limit", "failed", "operation timed out"),
                ("gpu_offset", "skipped", ""),
                ("xbar_offset", "skipped", ""),
            ]
        );
    }

    #[test]
    fn unusable_device_is_an_error_of_the_gpu() {
        for (error, kind) in [
            (NvmlError::NotSupported, "unsupported"),
            (NvmlError::Unknown(7), "device"),
        ] {
            let text = error.user_message();
            let world = fail(&[(0, "validate", error)]);
            let (log, document) = apply_json(&world, "-x 1 -o 5", &[Written]);
            assert_eq!(log, locked(&[]));
            let gpu = &document["gpus"][0];
            assert_eq!(gpu["results"], json!([]));
            assert_eq!(gpu["error"], text);
            assert_eq!(gpu["error_kind"], kind);
        }
    }

    #[test]
    fn one_failing_gpu_does_not_stop_the_other() {
        let args = "-d all -x 100 -o 150";
        for failing in [0, 1] {
            let mut groups = [Written; 2];
            groups[failing] = UNCERTAIN;
            let (_, document) = apply_json(&World::default(), args, &groups);
            assert_eq!(document["ok"], false);
            for (i, gpu) in document["gpus"].as_array().unwrap().iter().enumerate() {
                assert_eq!(gpu["index"], i);
                let statuses: Vec<_> = summary(gpu).iter().map(|r| r.1).collect();
                let group = if i == failing { "failed" } else { "applied" };
                assert_eq!(statuses, ["applied", group]);
            }
        }
        let world = World {
            lock_error: Some((0, || rm::StateError::Busy.into())),
            ..World::default()
        };
        let (_, document) = apply_json(&world, args, &[Written; 2]);
        assert_eq!(document["gpus"][0]["results"], json!([]));
        assert_eq!(document["gpus"][0]["error_kind"], "busy");
        assert_eq!(summary(&document["gpus"][1]).len(), 2);
        let (log, _) = apply(&world, args, &[Written; 2]);
        assert_eq!(
            log[1],
            "err: error[gpu 0]: GPU busy, locked by another nvoc operation"
        );
    }

    fn zero(domains: &[Domain]) -> Vec<Setting> {
        domains.iter().map(|d| Setting::Domain(*d, 0)).collect()
    }

    /// `check` is the result of the check after the ordinary reset. The card has no known
    /// voltage rail.
    fn reset(
        world: &World,
        json: bool,
        groups: &[Group],
        check: Result<(), &str>,
    ) -> (Vec<String>, bool) {
        let targets = zero(&[Domain::XbarOffset, Domain::SysOffset]);
        let devices: Vec<_> = (0..groups.len() as u32)
            .map(|id| (id, Fake { id, world }))
            .collect();
        finish(world, json, |json, emit| {
            let ok = reset_each(&devices, json, emit, |idx, dev, sink| {
                dev.locked(|| {
                    reset_one(
                        idx,
                        false,
                        sink,
                        |_| {
                            dev.log(format!("{idx} group"));
                            match groups[idx as usize] {
                                NoPlan => Err(group_error("no plan", Written::No, None)),
                                Fails(reason, written) => {
                                    Err(group_error(reason, written, Some(targets.clone())))
                                }
                                _ => Ok((targets.clone(), ())),
                            }
                        },
                        |report| {
                            let clear = || panic!("no curve");
                            gpu::reset::reset_with_curve(dev, false, clear, report)
                        },
                        |()| match check {
                            Ok(()) => Ok(vec!["xbar offset: +0MHz".into()]),
                            Err(e) => Err(e.into()),
                        },
                    )
                })?
            });
            ok.then_some(()).ok_or(AppError::printed("aggregate"))
        })
    }

    #[test]
    fn reset_reports_both_halves() {
        let failing = || fail(&[(0, "unlock_mem_clocks", NvmlError::InvalidArgument)]);
        let changed = "reset, but the check after the ordinary reset failed: changed, \
                       the offsets may have been written";
        let uncertain = "SET outcome uncertain: x, the offsets may have been written";
        let unclosed = "offsets verified, RM close failed: x";
        for (outcome, check, status, error, gpu_error) in [
            (Written, Ok(()), "applied", "", None),
            (Written, Err("changed"), "failed", changed, None),
            (UNSENT, Ok(()), "failed", "SET not submitted: x", None),
            (UNCERTAIN, Ok(()), "failed", uncertain, None),
            (UNCLOSED, Ok(()), "applied", "", Some(unclosed)),
            (NoPlan, Ok(()), "failed", "no plan", None),
        ] {
            for ordinary_ok in [true, false] {
                let world = if ordinary_ok {
                    World::default()
                } else {
                    failing()
                };
                let (mut log, ok) = reset(&world, true, &[outcome], check);
                let document = document(&mut log);
                assert_eq!(
                    ok,
                    ordinary_ok && status == "applied" && gpu_error.is_none()
                );
                assert_eq!(document["ok"], ok);
                assert_eq!(
                    log[2..],
                    locked(&RESET_CALLS)[1..],
                    "ordinary reset always runs"
                );

                let gpu = &document["gpus"][0];
                let names: &[&str] = if outcome == NoPlan {
                    &GROUP
                } else {
                    &["xbar_offset", "sys_offset"]
                };
                let mut expected: Vec<_> = names.iter().map(|n| (*n, status, error)).collect();
                let mem = if ordinary_ok {
                    ("mem_clocks", "applied", "")
                } else {
                    ("mem_clocks", "failed", "invalid argument")
                };
                expected.extend([
                    ("gpu_offset", "applied", ""),
                    ("mem_offset", "applied", ""),
                    ("gpu_clocks", "applied", ""),
                    mem,
                    ("power_limit", "applied", ""),
                ]);
                assert_eq!(summary(gpu), expected);
                assert_eq!(gpu.get("error").and_then(Value::as_str), gpu_error);
            }
        }
    }

    #[test]
    fn reset_text() {
        let ordinary = [
            "0 set_gpu_offset 0",
            "out: gpu offset: reset",
            "0 set_mem_offset 0",
            "out: mem offset: reset",
            "0 unlock_gpu_clocks",
            "out: gpu clocks: reset",
            "0 unlock_mem_clocks",
            "out: mem clocks: reset",
            "0 reset_power_limit",
            "out: power limit: reset",
        ];
        let start = ["out: gpu 0: Fake 0", "0 locked", "0 group"];
        let world = World::default();
        let (log, ok) = reset(&world, false, &[Written], Ok(()));
        assert!(ok);
        let end = ["out: xbar offset: +0MHz", "0 unlocked"];
        assert_eq!(log, [&start[..], &ordinary, &end].concat());

        let (log, ok) = reset(&world, false, &[UNCERTAIN], Ok(()));
        assert!(!ok);
        let error = ["err: error[gpu 0 experimental]: SET outcome uncertain: x"];
        assert_eq!(
            log,
            [&start[..], &error, &ordinary, &["0 unlocked"]].concat()
        );

        let (log, ok) = reset(&world, false, &[Written], Err("changed"));
        assert!(!ok);
        let end = ["0 unlocked", "err: error[experimental]: changed"];
        assert_eq!(log, [&start[..], &ordinary, &end].concat());
    }

    #[test]
    fn reset_of_several_gpus() {
        let world = fail(&[(0, "validate", NvmlError::NotSupported)]);
        let (mut log, ok) = reset(&world, true, &[Written, NoPlan, Written], Ok(()));
        let document = document(&mut log);
        assert!(!ok);
        assert_eq!(document["gpus"][0]["results"], json!([]));
        assert_eq!(document["gpus"][0]["error_kind"], "unsupported");
        assert_eq!(summary(&document["gpus"][1]).len(), 9);
        assert_eq!(
            summary(&document["gpus"][1])[0],
            ("xbar_offset", "failed", "no plan")
        );
        assert!(summary(&document["gpus"][2])
            .iter()
            .all(|r| r.1 == "applied"));
    }

    /// The mock has a graphics offset of 856. Scenario 18 has no valid power limits.
    fn preview(scenario: u32, args: &str, blocked: &[u32]) -> (Vec<String>, bool) {
        preview_from([0; 4], scenario, args, blocked)
    }

    fn preview_from(
        now: [i32; 4],
        scenario: u32,
        args: &str,
        blocked: &[u32],
    ) -> (Vec<String>, bool) {
        let args = format!("nvoc --experimental {args} --dry-run");
        let config = cli::Config::try_from_iter(args.split(' ')).unwrap();
        let Operation::Overclock(params) = &config.operation else {
            unreachable!()
        };
        let world = World::default();
        let mut result = None;
        Installed::with_fixture(scenario, |owner| {
            let calls = Cell::new(0);
            let plan = |_: rm::Selected<'_>, request| {
                if blocked.contains(&calls.replace(calls.get() + 1)) {
                    return Err(GroupError {
                        preview: Some("the plan".into()),
                        ..group_error("unrecognized", Written::No, None)
                    });
                }
                Ok(Preview {
                    lines: targets(request)
                        .iter()
                        .map(|s| format!("{} plan", s.label()))
                        .collect(),
                    summary: "the plan".into(),
                    targets: targets(request),
                    safer: safer(request, now),
                })
            };
            let read = |_: rm::Selected<'_>| {
                Fake {
                    id: 0,
                    world: &world,
                }
                .curve()
            };
            let curve = |device: rm::Selected<'_>, always| curve_with(device, always, read);
            result = Some(finish(&world, params.json, |json, emit| {
                preview_with(owner, &config.devices, params, json, emit, curve, plan)
            }));
        });
        result.unwrap()
    }

    #[test]
    fn dry_run_has_the_order_of_the_real_run() {
        for (args, first, second) in [
            ("-c 200,3090 -o 0", "gpu_offset", "gpu_clocks"),
            ("-c 200,2860 -o 900", "gpu_clocks", "gpu_offset"),
        ] {
            let (mut log, ok) = preview(0, &format!("-x 100 {args} --json"), &[]);
            assert!(ok);
            let document = document(&mut log);
            assert!(log.is_empty());
            assert_eq!(
                summary(&document["gpus"][0]),
                [first, second, "xbar_offset"].map(|setting| (setting, "preview", ""))
            );
        }
    }

    #[test]
    fn dry_run_shows_safer_offsets_first() {
        const VALUES: &str = "-x 0 -xm 5 -y 50 -ym -5";
        const ALL: [&str; 4] = [
            "xbar offset",
            "xbar msvdd offset",
            "sys offset",
            "sys msvdd offset",
        ];
        let locked = SPLITS.map(|(now, first, last)| (now, true, first, last));
        let unlocked = SPLITS.map(|(now, ..)| (now, false, &[][..], &ALL[..]));
        for (now, lock, first, last) in locked.into_iter().chain(unlocked) {
            let (args, lines, clocks) = if lock {
                let line = "out: clocks: 200-2860MHz (dry run)".to_owned();
                let args = format!("{VALUES} -c 200,2860");
                (args, vec![line], vec!["gpu_clocks"])
            } else {
                (VALUES.to_owned(), vec![], vec![])
            };
            let plans = |labels: &[&str]| -> Vec<_> {
                labels.iter().map(|l| format!("out: {l} plan")).collect()
            };
            let (log, ok) = preview_from(now, 0, &args, &[]);
            assert!(ok);
            let end = vec!["out: the plan".to_owned()];
            assert_eq!(log[1..], [plans(first), lines, plans(last), end].concat());

            let (mut log, ok) = preview_from(now, 0, &format!("{args} --json"), &[]);
            assert!(ok);
            let order = [keys(first), clocks, keys(last)].concat();
            let document = document(&mut log);
            assert_eq!(summary(&document["gpus"][0]), rows(&order, "preview", ""));
        }
    }

    #[test]
    fn blocked_dry_run_of_one_gpu() {
        let args = "-d all -x 100 -o 5";
        let (mut log, ok) = preview(0, &format!("{args} --json"), &[0]);
        assert!(!ok);
        let document = document(&mut log);
        assert_eq!(
            summary(&document["gpus"][0]),
            [
                ("xbar_offset", "failed", "unrecognized"),
                ("gpu_offset", "skipped", ""),
            ]
        );
        assert_eq!(
            summary(&document["gpus"][1]),
            [
                ("gpu_offset", "preview", ""),
                ("xbar_offset", "preview", ""),
            ]
        );
        let (log, ok) = preview(0, args, &[0]);
        assert!(!ok);
        assert_eq!(
            log,
            [
                "out: gpu 0: Mock GPU",
                "err: error[gpu 0]: the plan\nwrite unavailable: unrecognized",
                "out: gpu 1: Mock GPU",
                "out: gpu offset: +5MHz (dry run)",
                "out: xbar offset plan",
                "out: the plan",
            ]
        );
    }

    #[test]
    fn dry_run_without_power_limits() {
        let error = "experimental NVML: invalid or unavailable power limits";
        // As in `unreadable_power_limits_stop_everything`, also if the plan would fail too.
        for blocked in [&[][..], &[0]] {
            let (mut log, ok) = preview(18, "-x 100 -o 5 -p 90 --json", blocked);
            assert!(!ok);
            assert_eq!(
                summary(&document(&mut log)["gpus"][0]),
                [
                    ("power_limit", "failed", error),
                    ("gpu_offset", "skipped", ""),
                    ("xbar_offset", "skipped", ""),
                ]
            );
        }
        let (log, ok) = preview(18, "-x 100 -o 5 -p 90", &[]);
        assert!(!ok);
        assert_eq!(
            log,
            [
                "out: gpu 0: Mock GPU".into(),
                "out: gpu offset: +5MHz (dry run)".into(),
                "out: xbar offset plan".into(),
                "out: the plan".into(),
                format!("err: error[gpu 0]: {error}"),
            ]
        );
    }

    #[test]
    fn selection_and_cleanup_errors_are_at_the_top() {
        let (mut log, ok) = preview(0, "-x 100 -d 5 --json", &[]);
        assert!(!ok);
        assert_eq!(
            document(&mut log),
            json!({"dry_run": false, "ok": false, "gpus": [],
                "error": "device index 5 out of range (have 2)", "error_kind": "device"})
        );
        let lost = AppError::new("device", NvmlError::GpuIsLost);
        let both = with_cleanup(lost, "unload".into());
        assert_eq!(
            both.text(),
            "gpu lost, reset required, cleanup failed: unload"
        );
        assert!(both.kind == ErrorKind::Device && !both.printed);
        let cleanup = with_cleanup(AppError::printed("aggregate"), "unload".into());
        assert!(cleanup.text() == "unload" && !cleanup.printed);
    }
}
