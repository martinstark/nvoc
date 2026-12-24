//! Apply and reset against fake GPUs. Nothing here reaches NVML or the real lock.

use super::*;
use crate::gpu::domain::PowerInfo;
use crate::nvml::Result as NvmlResult;
use serde_json::{json, Value};
use std::cell::RefCell;

/// `fail` holds (gpu, call, error). `log` holds GPU calls and emitted lines in order.
#[derive(Default)]
struct World {
    log: RefCell<Vec<String>>,
    fail: Vec<(u32, &'static str, NvmlError)>,
    lock_error: Option<(u32, fn() -> AppError)>,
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
        Ok(format!("GPU-{}", self.id))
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
    fn power_info(self) -> NvmlResult<PowerInfo> {
        self.check("power_info")?;
        Ok(PowerInfo {
            limit_watts: 575,
            default_watts: 575,
            min_watts: 400,
            max_watts: 600,
        })
    }
    fn lock_gpu_clocks(self, min: u32, max: u32) -> NvmlResult<()> {
        self.call("lock_gpu_clocks", format!("{min} {max}"))
    }
    fn unlock_gpu_clocks(self) -> NvmlResult<()> {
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
        json!({"setting": "gpu_clocks"}),
        json!({"setting": "mem_clocks"}),
        json!({"setting": "gpu_offset", "requested_mhz": 0}),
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
    "0 unlock_gpu_clocks",
    "0 unlock_mem_clocks",
    "0 set_gpu_offset 0",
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
                "gpus": [{"index": 0, "uuid": "GPU-0", "results": results}]})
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
                "gpus": [{"index": 0, "uuid": "GPU-0", "results": apply_results(statuses)}]}),
            "{call}"
        );
    }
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
                "gpus": [{"index": 0, "uuid": "GPU-0", "results": results}]})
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
            json!({"index": 0, "uuid": "GPU-0", "results": [],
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
            json!({"index": 0, "uuid": "GPU-0", "results": [], "error": text, "error_kind": kind})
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
            "0 unlock_gpu_clocks",
            "out: gpu clocks: reset",
            "0 unlock_mem_clocks",
            "out: mem clocks: reset",
            "0 set_gpu_offset 0",
            "out: gpu offset: reset",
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
            "out: gpu clocks: reset (dry run)",
            "out: mem clocks: reset (dry run)",
            "out: gpu offset: +0MHz (dry run)",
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
            "0 unlock_gpu_clocks",
            "out: gpu clocks: reset",
            "0 unlock_mem_clocks",
            "err: error[mem clocks]: invalid argument",
            "0 set_gpu_offset 0",
            "err: error[gpu offset]: invalid argument",
            "err:   hint: clocks may remain elevated, try sudo nvoc -o 0",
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
            "{\"dry_run\":false,\"ok\":false,\"gpus\":[{\"index\":0,\"uuid\":\"GPU-0\",\"results\":\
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
