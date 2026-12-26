//! Apply and reset on a simulated GPU whose curve points store offsets, as NVML and the
//! curve commands left them. Real parts are `tune_all`, `apply_one`, `reset_one` and
//! everything they call. XBAR and the write that clears the points are simulated.
use super::*;
use crate::gpu::{
    experimental::{
        apply_one, curve_with, preview_with, reset_each, reset_one, Card, RunOrdinary, Sink,
    },
    guard::Curve,
    outcome::{Domain, Setting},
};
use crate::rm::{GroupError, Installed, Reading, Request, RmError};

const LOCK: (u32, u32) = (200, 2860);

#[derive(Debug, Clone, PartialEq)]
struct State {
    /// In MHz.
    points: Vec<i32>,
    nvml: i32,
    lock: Option<(u32, u32)>,
    xbar: i32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Failure {
    /// The call fails and changes nothing.
    Refused,
    /// The call fails, but changed the GPU.
    Applied,
}

/// `history` has the state after each write.
struct Sim {
    state: RefCell<State>,
    history: RefCell<Vec<(String, State)>>,
    /// The RM status of a curve that cannot be read.
    curve_status: Option<u32>,
    nvml_error: Option<NvmlError>,
    fail: Option<(&'static str, Failure)>,
    run: rm::Temp,
}

impl Sim {
    fn new(points: &[i32], nvml: i32) -> Self {
        let sim = Self {
            state: RefCell::new(State {
                points: points.to_vec(),
                nvml,
                lock: Some(LOCK),
                xbar: 100,
            }),
            history: RefCell::default(),
            curve_status: None,
            nvml_error: None,
            fail: None,
            run: rm::Temp::default(),
        };
        let record = rm::ClockRecord::for_test(&sim.run.0, &uuid(0)).unwrap();
        let (min, max) = LOCK;
        record.write(ClockLock::Locked { min, max }).unwrap();
        sim
    }

    fn write(&self, name: &str, change: impl FnOnce(&mut State)) -> NvmlResult<()> {
        let failure = self.fail.filter(|(call, _)| *call == name).map(|f| f.1);
        if failure != Some(Failure::Refused) {
            change(&mut self.state.borrow_mut());
        }
        let state = self.state.borrow().clone();
        self.history.borrow_mut().push((name.into(), state));
        failure.map_or(Ok(()), |_| Err(NvmlError::InvalidArgument))
    }

    fn calls(&self) -> Vec<String> {
        self.history.borrow().iter().map(|h| h.0.clone()).collect()
    }

    fn record(&self) -> Option<ClockLock> {
        rm::ClockRecord::read_for_test(&self.run.0, &uuid(0))
    }

    /// Run the real command on this GPU, and return its document or its lines.
    fn run(&self, args: &str) -> (Vec<Line>, bool) {
        let config =
            cli::Config::try_from_iter(["nvoc"].into_iter().chain(args.split_whitespace()))
                .unwrap();
        let lines = RefCell::new(Vec::new());
        let emit = |line| lines.borrow_mut().push(line);
        let devices = [(0, self)];
        let mut gpus = Vec::new();
        let dry_run = config.operation.json_dry_run();
        let json = dry_run.is_some().then_some(&mut gpus);
        let ok = if config.operation.requests_experimental() {
            reset_each(
                &devices,
                json,
                &emit,
                |idx, sim: &Sim, sink| match &config.operation {
                    Operation::Overclock(params) => apply_one(params, sink, &sim),
                    Operation::Reset { dry_run, .. } => sim.reset(idx, *dry_run, sink),
                    _ => unreachable!(),
                },
            )
        } else {
            tune_all(&devices, &config.operation, json, &emit)
        };
        let result = ok.then_some(()).ok_or(AppError::printed("aggregate"));
        if let Some(dry_run) = dry_run {
            assert!(lines.borrow().is_empty(), "text next to a document");
            let _ = finish_json(dry_run, &gpus, result, &emit);
        }
        (lines.into_inner(), ok)
    }

    fn json(&self, args: &str) -> (Value, bool) {
        let (lines, ok) = self.run(&format!("{args} --json"));
        let [Line::Out(document)] = &lines[..] else {
            panic!("expected one document: {lines:?}")
        };
        let mut document: Value = serde_json::from_str(document).unwrap();
        (document["gpus"][0].take(), ok)
    }

    fn reset(&self, idx: u32, dry_run: bool, sink: &mut Sink<'_>) -> Result<(), AppError> {
        let write = |name, change: fn(&mut State)| match dry_run {
            true => Ok(()),
            false => self
                .write(name, change)
                .map_err(|e| e.user_message().to_owned()),
        };
        let xbar = |_: &mut Sink<'_>| {
            write("xbar", |s| s.xbar = 0)?;
            Ok((vec![Setting::Domain(Domain::XbarOffset, 0)], ()))
        };
        let clear = || {
            let warnings = vec!["about the clear".into()];
            (warnings, write("curve", |s| s.points.fill(0)))
        };
        let ordinary =
            |report: Report<'_>| crate::gpu::reset::reset_with_curve(self, dry_run, clear, report);
        reset_one(idx, dry_run, sink, xbar, ordinary, |()| Ok(vec![]))
    }
}

impl Gpu for &Sim {
    fn validate(self) -> NvmlResult<()> {
        Ok(())
    }
    fn name(self) -> NvmlResult<String> {
        Ok("Sim".into())
    }
    fn uuid(self) -> NvmlResult<String> {
        Ok(uuid(0))
    }
    fn locked<R>(self, operation: impl FnOnce() -> R) -> Result<R, AppError> {
        Ok(operation())
    }
    fn clock_record(self, uuid: &str) -> Result<rm::ClockRecord, rm::StateError> {
        rm::ClockRecord::for_test(&self.run.0, uuid)
    }
    fn power_info(self) -> NvmlResult<PowerInfo> {
        Ok(PowerInfo {
            limit_watts: 575,
            default_watts: 575,
            min_watts: 400,
            max_watts: 600,
        })
    }
    fn gpu_offset(self) -> NvmlResult<i32> {
        let mhz = self.state.borrow().nvml;
        self.nvml_error.clone().map_or(Ok(mhz), Err)
    }
    fn curve(self) -> Result<Reading, RmError> {
        if let Some(status) = self.curve_status {
            let command = 0x2080_902c;
            return Err(RmError::ControlFailed { command, status });
        }
        let points = &self.state.borrow().points;
        let khz: Vec<i32> = points.iter().map(|mhz| mhz * 1000).collect();
        let points = (0..).zip(&khz).map(|(index, &offset_khz)| rm::Point {
            index,
            voltage_uv: 780_000 + u32::from(index) * 10_000,
            reported_khz: 2_000_000,
            // The first two are low enough to be held at 0 by the board.
            base_khz: if index < 2 { 300_000 } else { 2_000_000 },
            offset_khz,
        });
        let curve = rm::Curve {
            points: points.collect(),
            range_mhz: (-1000, 1000),
        };
        Ok(Reading::fixture(Ok(curve), &khz))
    }
    fn lock_gpu_clocks(self, min: u32, max: u32) -> NvmlResult<()> {
        self.write("lock", |s| s.lock = Some((min, max)))
    }
    fn unlock_gpu_clocks(self) -> NvmlResult<()> {
        self.write("unlock", |s| s.lock = None)
    }
    fn unlock_mem_clocks(self) -> NvmlResult<()> {
        self.write("unlock mem", |_| ())
    }
    fn set_gpu_offset(self, mhz: i32) -> NvmlResult<()> {
        self.write("offset", |s| {
            s.nvml = mhz;
            s.points.fill(mhz);
        })
    }
    /// Also puts NVML's core offset back in every point.
    fn set_mem_offset(self, _: i32) -> NvmlResult<()> {
        self.write("memory", |s| s.points.fill(s.nvml))
    }
    fn set_power_limit(self, _: u32) -> NvmlResult<()> {
        self.write("power", |_| ())
    }
    fn reset_power_limit(self) -> NvmlResult<u32> {
        self.write("power", |_| ()).map(|()| 575)
    }
}

fn xbar_of(request: Request) -> i32 {
    match request {
        Request::Set {
            xbar_mhz: Some(mhz),
            ..
        } => mhz,
        _ => unreachable!("only XBAR is simulated"),
    }
}

impl<'a> Card for &'a Sim {
    type Ordinary = &'a Sim;

    fn target_power(&self, percent: u32) -> Result<u32, String> {
        let info = self.power_info().map_err(|e| e.user_message().to_owned())?;
        Ok(info.effective_watts_from_percentage(percent))
    }
    fn open_ordinary(&self) -> NvmlResult<&'a Sim> {
        Ok(self)
    }
    fn curve(&self, always: bool) -> Curve {
        Curve::of(*self, always)
    }
    fn safer(&self, request: Request) -> Result<Option<Request>, GroupError> {
        let safer = xbar_of(request) < self.state.borrow().xbar;
        Ok(safer.then_some(request))
    }
    fn set(
        &self,
        request: Request,
        _: [Option<i32>; 2],
        _: Option<u32>,
        ordinary: &mut RunOrdinary<'_>,
    ) -> Result<(), GroupError> {
        let mhz = xbar_of(request);
        let now = self.state.borrow().xbar;
        let setting = Setting::Domain(Domain::XbarOffset, mhz);
        let pending = if mhz == now { vec![] } else { vec![setting] };
        ordinary(&pending, mhz < now)?;
        if mhz != self.state.borrow().xbar {
            let written = self.write("xbar", |s| s.xbar = mhz);
            written.map_err(|e| e.user_message().to_owned())?;
        }
        Ok(())
    }
    fn changed(&self, _: Request) -> bool {
        false
    }
}

const EDITED: [i32; 4] = [856, 856, 856, -1000];

/// `(setting, status, error)` of each result.
fn rows(gpu: &Value) -> Vec<(&str, &str, &str)> {
    let results = gpu["results"].as_array().unwrap().iter();
    results
        .map(|r| {
            let text = |key: &str| r.get(key).map_or("", |v| v.as_str().unwrap());
            (text("setting"), text("status"), text("error"))
        })
        .collect()
}

#[test]
fn a_refused_offset_is_reported_and_nothing_is_written() {
    let memory = "nothing applied, -m overwrites the curve point offsets that are set. ";
    let offset = "nothing applied, -o may overwrite the curve point offsets that are set. ";
    let cleared = "nothing applied, every curve point stores 0 but NVML still reports ";
    for (points, args, refused, reason, order) in [
        (
            EDITED,
            "-c 200,3000 -o 900 -p 100",
            "gpu_offset",
            offset,
            &["gpu_clocks", "gpu_offset", "power_limit"][..],
        ),
        (
            EDITED,
            "-c 200,3000 -o 5 -m 5",
            "mem_offset",
            memory,
            &["gpu_offset", "gpu_clocks", "mem_offset"],
        ),
        (
            [0; 4],
            "-c 200,3000 -m 5",
            "mem_offset",
            cleared,
            &["gpu_clocks", "mem_offset"],
        ),
    ] {
        // XBAR goes first with a value below 100, and last with one above it.
        for xbar in ["", "-x 0", "-x 200"] {
            let mut order = order.to_vec();
            match xbar {
                "-x 0" => order.insert(0, "xbar_offset"),
                "-x 200" => order.push("xbar_offset"),
                _ => {}
            }
            let experimental = if xbar.is_empty() {
                ""
            } else {
                "--experimental"
            };
            let args = format!("{experimental} {xbar} {args}");
            let sim = Sim::new(&points, 856);
            let (gpu, ok) = sim.json(&args);
            assert!(!ok);
            assert_eq!(sim.calls(), [""; 0], "{args}");
            let rows = rows(&gpu);
            assert_eq!(rows.iter().map(|r| r.0).collect::<Vec<_>>(), order);
            for (setting, status, error) in rows {
                if setting == refused {
                    assert_eq!(status, "failed");
                    assert!(error.starts_with(reason), "{error}");
                } else {
                    assert_eq!((status, error), ("skipped", ""), "{args}");
                }
            }
            assert!(gpu.get("error").is_none() && gpu.get("warnings").is_none());

            let (lines, ok) = sim.run(&args);
            assert!(!ok);
            assert_eq!(lines.len(), 2, "{lines:?}");
            assert!(matches!(&lines[1], Line::Err(e) if e.contains(reason)));
            assert_eq!(sim.calls(), [""; 0]);
        }
        let sim = Sim::new(&points, 856);
        let (gpu, ok) = sim.json(&format!("{args} --dry-run"));
        assert!(!ok);
        assert!(rows(&gpu).iter().all(|r| r.1 != "preview"));
    }
}

#[test]
fn a_mixed_dry_run_uses_the_same_guard() {
    for (points, args, expected) in [
        (
            EDITED,
            "-x 0 -c 200,3000 -m 5",
            [
                ("xbar_offset", "skipped"),
                ("gpu_clocks", "skipped"),
                ("mem_offset", "failed"),
            ],
        ),
        (
            [0, 0, 856, 856],
            "-x 0 -c 200,3000 -m 5",
            [
                ("xbar_offset", "preview"),
                ("gpu_clocks", "preview"),
                ("mem_offset", "preview"),
            ],
        ),
    ] {
        let args = format!("nvoc --experimental {args} --dry-run --json");
        let config = cli::Config::try_from_iter(args.split(' ')).unwrap();
        let Operation::Overclock(params) = &config.operation else {
            unreachable!()
        };
        let sim = Sim::new(&points, 856);
        let mut gpus = Vec::new();
        Installed::with_fixture(0, |owner| {
            let curve = |_: rm::Selected<'_>, always| Curve::of(&sim, always);
            let plan = |_: rm::Selected<'_>, request| {
                Ok(rm::preview::Preview {
                    lines: vec!["xbar plan".into()],
                    summary: "the plan".into(),
                    targets: vec![Setting::Domain(Domain::XbarOffset, xbar_of(request))],
                    safer: (&&sim).safer(request)?,
                })
            };
            let emit = |_| panic!("text next to a document");
            let json = Some(&mut gpus);
            let _ = preview_with(owner, &config.devices, params, json, &emit, curve, plan);
        });
        let document = outcome::render_json(true, false, &gpus, None);
        let document: Value = serde_json::from_str(&document).unwrap();
        let gpu = &document["gpus"][0];
        let actual: Vec<_> = rows(gpu).iter().map(|r| (r.0, r.1)).collect();
        assert_eq!(actual, expected);
        let warnings = gpu.get("warnings");
        let low = json!(["points up to 790mV store 0 and may be overwritten"]);
        assert_eq!(warnings, (points != EDITED).then_some(&low));
    }
}

#[test]
fn warnings_are_in_the_document_or_on_stderr_but_never_both() {
    let low = "points up to 790mV store 0 and may be overwritten";
    for args in ["-o 900", "-m 5", "--experimental -x 200 -m 5"] {
        let sim = Sim::new(&[0, 0, 856, 856], 856);
        let (gpu, ok) = sim.json(args);
        assert!(ok);
        assert_eq!(gpu["warnings"], json!([low]), "{args}");
        let sim = Sim::new(&[0, 0, 856, 856], 856);
        let (lines, ok) = sim.run(args);
        assert!(ok);
        assert_eq!(lines[1], Line::Err(format!("warning[curve]: {low}")));
    }
    let (gpu, _) = Sim::new(&[856; 4], 856).json("-m 5");
    assert!(gpu.get("warnings").is_none());
}

#[test]
fn zero_offset_over_edits_is_read_back() {
    for args in ["-o 0", "-o 0 -m 5", "--experimental -x 200 -o 0"] {
        let sim = Sim::new(&EDITED, 0);
        let (gpu, ok) = sim.json(args);
        assert!(ok);
        assert!(gpu.get("warnings").is_none(), "{args}");
        assert_eq!(sim.state.borrow().points, [0; 4]);

        let mut sim = Sim::new(&EDITED, 0);
        sim.fail = Some(("offset", Failure::Refused));
        let (gpu, ok) = sim.json(args);
        assert!(!ok);
        let left = "curve point offsets remain, from -1000MHz to +856MHz, \
                    run `sudo nvoc reset --experimental`";
        assert_eq!(gpu["warnings"], json!([left]), "{args}");

        sim = Sim::new(&EDITED, 0);
        sim.fail = Some(("offset", Failure::Applied));
        assert!(sim.json(args).0.get("warnings").is_none(), "cleared anyway");
    }
}

#[test]
fn an_experimental_reset_reports_the_curve_step() {
    let steps = |gpu: &Value| -> Vec<(String, String)> {
        let rows = rows(gpu);
        rows.iter()
            .map(|r| (r.0.into(), r.1.into()))
            .take(2)
            .collect()
    };
    let row = |setting: &str, status: &str| (setting.to_owned(), status.to_owned());
    for (suffix, status) in [("", "applied"), (" --dry-run", "preview")] {
        let args = format!("reset --experimental{suffix}");
        let sim = Sim::new(&EDITED, 856);
        let (gpu, ok) = sim.json(&args);
        assert!(ok);
        assert_eq!(
            steps(&gpu),
            [row("xbar_offset", status), row("curve", status)]
        );
        assert_eq!(gpu["warnings"], json!(["about the clear"]));
        assert_eq!(sim.calls().is_empty(), !suffix.is_empty());
        let (lines, _) = Sim::new(&EDITED, 856).run(&args);
        let suffix = if suffix.is_empty() { "" } else { " (dry run)" };
        let line = Line::Out(format!("curve: reset{suffix}"));
        assert!(lines.contains(&line), "{lines:?}");

        let (gpu, _) = Sim::new(&[856; 4], 856).json(&args);
        assert!(rows(&gpu).iter().all(|r| r.0 != "curve"), "no edits");
    }
    let mut sim = Sim::new(&EDITED, 856);
    sim.fail = Some(("curve", Failure::Refused));
    let (gpu, ok) = sim.json("reset --experimental");
    assert!(!ok, "although `-o 0` cleared the points");
    assert_eq!(steps(&gpu)[1], row("curve", "failed"));
    assert!(gpu.get("error").is_none());
    assert_eq!(sim.state.borrow().lock, None);
}

#[test]
fn a_kept_lock_is_a_failed_setting_and_keeps_its_record() {
    let (min, max) = LOCK;
    let locked = Some(ClockLock::Locked { min, max });
    for args in ["reset", "reset --experimental"] {
        let mut sim = Sim::new(&[856; 4], 856);
        sim.fail = Some(("offset", Failure::Refused));
        let (gpu, ok) = sim.json(args);
        assert!(!ok);
        let kept = "not released, a curve point still stores +856MHz";
        let end = [
            ("gpu_offset", "failed", "invalid argument"),
            ("mem_offset", "applied", ""),
            ("gpu_clocks", "failed", kept),
            ("mem_clocks", "applied", ""),
            ("power_limit", "applied", ""),
        ];
        let rows = rows(&gpu);
        assert_eq!(rows[rows.len() - 5..], end);
        let left = "curve point offsets remain, from +856MHz to +856MHz, ";
        assert!(gpu["error"].as_str().unwrap().starts_with(left));
        assert_eq!(gpu["error_kind"], "other");
        assert_eq!(sim.state.borrow().lock, Some(LOCK));
        assert_eq!(sim.record(), locked);

        assert!(sim.fail.take().is_some());
        let (lines, ok) = sim.run(args);
        assert!(ok, "{lines:?}");
        assert_eq!(sim.record(), Some(ClockLock::Unlocked));
    }
}

#[test]
fn an_unknown_curve_is_an_error_of_the_experimental_reset() {
    for (args, fails) in [("reset", false), ("reset --experimental", true)] {
        let mut sim = Sim::new(&[0; 4], 0);
        sim.curve_status = Some(0x1f);
        let error = "RM control 0x2080902c failed: status=0x1f";
        let (gpu, ok) = sim.json(args);
        assert_eq!(ok, !fails);
        assert!(rows(&gpu).iter().all(|r| r.1 == "applied"));
        if fails {
            assert_eq!(gpu["error"], format!("curve state unknown: {error}"));
            assert_eq!(gpu["error_kind"], "driver");
        } else {
            let warning = format!("curve offsets could not be checked: {error}");
            assert_eq!(gpu["warnings"], json!([warning]));
        }
        sim.curve_status = Some(0x56);
        let (gpu, ok) = sim.json(args);
        assert!(ok);
        assert!(gpu.get("error").is_none() && gpu.get("warnings").is_none());
    }
}

#[test]
fn a_reset_does_not_bring_back_an_offset_it_could_not_clear() {
    // The experimental reset clears the points first, so the lock can go.
    for (points, args, stored, lock) in [
        (EDITED, "reset", EDITED, Some(LOCK)),
        (EDITED, "reset --experimental", [0; 4], None),
        ([0; 4], "reset", [0; 4], None),
        ([0; 4], "reset --experimental", [0; 4], None),
    ] {
        for nvml_error in [None, Some(NvmlError::Timeout)] {
            let mut sim = Sim::new(&points, 856);
            sim.nvml_error = nvml_error;
            sim.fail = Some(("offset", Failure::Refused));
            let (gpu, ok) = sim.json(args);
            assert!(!ok);
            let rows = rows(&gpu);
            let memory = rows.iter().find(|r| r.0 == "mem_offset").unwrap();
            assert_eq!(memory.1, "failed");
            assert!(memory.2.starts_with("not reset, it could put "));
            let state = sim.state.borrow();
            assert_eq!((&state.points[..], state.lock), (&stored[..], lock));
        }
    }
    // Lower than what the points store.
    let mut sim = Sim::new(&[0; 4], -100);
    sim.fail = Some(("offset", Failure::Refused));
    let (gpu, _) = sim.json("reset");
    assert_eq!(rows(&gpu)[1].1, "applied");
}

/// The `(status, error)` of a setting.
fn row<'a>(gpu: &'a Value, setting: &str) -> (&'a str, &'a str) {
    let rows = rows(gpu);
    let found = rows.iter().find(|r| r.0 == setting).unwrap();
    (found.1, found.2)
}

/// A core offset that can never be cleared, in every point.
#[test]
fn a_stuck_offset_has_a_way_out() {
    for args in ["reset", "reset --experimental"] {
        let mut sim = Sim::new(&[856; 4], 856);
        sim.fail = Some(("offset", Failure::Refused));
        let (gpu, _) = sim.json(args);
        assert_eq!(sim.state.borrow().lock, Some(LOCK));
        let next = "run `sudo nvoc curve --experimental --reset`, then `sudo nvoc reset`, ";
        let error = gpu["error"].as_str().unwrap();
        assert!(error.contains(next), "{error}");
        // What the first of these does.
        sim.state.borrow_mut().points.fill(0);
        let (gpu, _) = sim.json("reset");
        assert_eq!(row(&gpu, "gpu_clocks"), ("applied", ""));
        assert!(gpu.get("error").is_none());
        let state = sim.state.borrow();
        assert_eq!((&state.points[..], state.lock), (&[0; 4][..], None));
    }
}

#[test]
fn an_offset_that_nvml_does_not_support_is_not_raised() {
    for args in ["reset", "reset --experimental"] {
        for (error, released) in [(NvmlError::NotSupported, true), (NvmlError::Timeout, false)] {
            let mut sim = Sim::new(&[0; 4], 0);
            sim.curve_status = UNSUPPORTED;
            sim.nvml_error = Some(error);
            sim.fail = Some(("offset", Failure::Refused));
            let (gpu, ok) = sim.json(args);
            assert!(!ok);
            assert_eq!(sim.state.borrow().lock.is_none(), released);
            let lock = row(&gpu, "gpu_clocks");
            let last_resort = "`sudo nvidia-smi -rgc` releases the lock with the offset possibly";
            assert_eq!(lock.1.contains(last_resort), !released, "{lock:?}");
        }
    }
}

#[test]
fn an_unread_nvml_offset_makes_every_uniform_table_uncertain() {
    for points in [[0; 4], [856; 4], [-5; 4]] {
        for (args, warned) in [("-m 5", true), ("-o 5 -m 5", false), ("-o 5", false)] {
            let mut sim = Sim::new(&points, 900);
            sim.nvml_error = Some(NvmlError::Timeout);
            let (gpu, ok) = sim.json(args);
            assert!(ok);
            assert_eq!(gpu.get("warnings").is_some(), warned, "{points:?} {args}");
        }
        for args in ["reset", "reset --experimental"] {
            let mut sim = Sim::new(&points, 900);
            sim.nvml_error = Some(NvmlError::Timeout);
            sim.fail = Some(("offset", Failure::Refused));
            let (gpu, _) = sim.json(args);
            assert_eq!(row(&gpu, "mem_offset").0, "failed");
            assert_eq!(sim.state.borrow().points, points);
        }
    }
}

#[test]
fn an_experimental_reset_does_not_trust_nvml_after_a_failed_core_step() {
    for (status, args, fail, kept) in [
        (UNREADABLE, "reset --experimental", true, true),
        (UNREADABLE, "reset --experimental", false, false),
        (UNREADABLE, "reset", true, false),
        (UNSUPPORTED, "reset --experimental", true, false),
        (UNSUPPORTED, "reset", true, false),
    ] {
        let mut sim = Sim::new(&[0; 4], 0);
        sim.curve_status = status;
        sim.fail = fail.then_some(("offset", Failure::Refused));
        let (gpu, _) = sim.json(args);
        let lock = row(&gpu, "gpu_clocks");
        assert_eq!(sim.state.borrow().lock.is_some(), kept, "{status:?} {args}");
        assert_eq!(
            lock.1.contains("Plain `sudo nvoc reset` "),
            kept,
            "{lock:?}"
        );
    }
}

/// Points count from 1 kHz up. The 15 MHz tolerance is only for telling edits apart.
#[test]
fn a_small_positive_offset_keeps_the_lock() {
    for args in ["reset", "reset --experimental"] {
        let mut sim = Sim::new(&[5; 4], 5);
        sim.fail = Some(("offset", Failure::Refused));
        let (gpu, _) = sim.json(args);
        let kept = "not released, a curve point still stores +5MHz";
        assert_eq!(row(&gpu, "gpu_clocks"), ("failed", kept));
        sim.curve_status = UNSUPPORTED;
        let (gpu, _) = sim.json(args);
        let kept = "not released, the graphics offset is still +5MHz";
        assert_eq!(row(&gpu, "gpu_clocks"), ("failed", kept));
    }
}

/// The curve of the experimental commands. The mock has a graphics offset of 856, and no
/// valid power limits in scenario 18, which also hides it.
#[test]
fn the_experimental_curve_asks_nvml() {
    use crate::gpu::guard::State;
    for (scenario, points, state) in [
        (0, [0; 4], State::Cleared),
        (0, [856; 4], State::Explained),
        (0, [500; 4], State::Edited),
        (18, [500; 4], State::OffsetUnread),
    ] {
        Installed::with_fixture(scenario, |owner| {
            let device = owner.by_index(0).unwrap();
            let sim = Sim::new(&points, 0);
            let curve = curve_with(device, false, |_| (&sim).curve());
            assert_eq!(curve.state, state);
            let status = RmError::ControlFailed {
                command: 0x2080_902c,
                status: 0x1f,
            };
            let curve = curve_with(device, true, |_| Err(status));
            assert_eq!(curve.active_khz(), (scenario == 0).then_some(856_000));
        });
    }
}

#[test]
fn two_errors_of_a_gpu_are_joined() {
    let gpu = |ended: AppError| {
        let mut events = Events::default();
        let left = AppError::msg("curve", "offsets remain".into()).or_kind(ErrorKind::Driver);
        events.add(outcome::Event::Error(left));
        events.into_gpu(0, None, Err(ended)).error.unwrap()
    };
    let both = gpu(AppError::msg("experimental", "RM close failed".into()));
    assert_eq!(both.text(), "RM close failed, offsets remain");
    assert!(both.kind == ErrorKind::Driver && !both.printed);
    let one = gpu(AppError::printed("reset"));
    assert_eq!(one.text(), "offsets remain");
}

const STEPS: [&str; 8] = [
    "xbar",
    "curve",
    "offset",
    "memory",
    "lock",
    "unlock",
    "unlock mem",
    "power",
];

/// Every failure of one step, and none.
fn failures() -> impl Iterator<Item = Option<(&'static str, Failure)>> {
    let each = |step| [Failure::Refused, Failure::Applied].map(|kind| Some((step, kind)));
    STEPS.into_iter().flat_map(each).chain([None])
}

const READABLE: Option<u32> = None;
const UNREADABLE: Option<u32> = Some(0x1f);
const UNSUPPORTED: Option<u32> = Some(0x56);

#[test]
fn an_apply_never_has_an_offset_without_its_clock_lock() {
    const NEW: (u32, u32) = (200, 3000);
    let mut runs = 0;
    // The points, NVML's offset, and whether NVML alone gives the right order.
    for (points, nvml, nvml_is_enough) in [
        ([856; 4], 856, true),
        ([0; 4], 0, true),
        ([0, 0, 856, 856], 856, true),
        (EDITED, 856, true),
        (EDITED, 0, false),
        ([0; 4], 856, false),
        ([-5, -5, -5, -300], 856, false),
    ] {
        for status in [READABLE, UNSUPPORTED, UNREADABLE] {
            if status != READABLE && !nvml_is_enough {
                continue; // The order can be wrong then, see docs/rm-curve.md.
            }
            for offset in [None, Some(-50), Some(0), Some(500), Some(900)] {
                for (clocks, memory, xbar) in (0..12).map(|i| (i & 1 == 1, i & 2 == 2, i / 4)) {
                    let mut args = String::from("-p 100");
                    if clocks {
                        args += " -c 200,3000";
                    }
                    if let Some(offset) = offset {
                        args += &format!(" -o {offset}");
                    }
                    if memory {
                        args += " -m 5";
                    }
                    // XBAR has 100.
                    let new_xbar = [100, 0, 200][xbar];
                    if xbar != 0 {
                        args += &format!(" --experimental -x {new_xbar}");
                    }
                    for fail in failures() {
                        let mut sim = Sim::new(&points, nvml);
                        sim.curve_status = status;
                        sim.fail = fail;
                        sim.run(&args);
                        runs += 1;
                        let old = points.into_iter().max().unwrap();
                        let new = offset.unwrap_or(old);
                        // Without -c, the lock that is there is the one for the new offsets.
                        let (kept, kept_xbar) = if clocks {
                            (old, 100)
                        } else {
                            (old.max(new), new_xbar.max(100))
                        };
                        for (step, state) in sim.history.borrow().iter() {
                            let now = state.points.iter().copied().max().unwrap();
                            let (highest, highest_xbar) = match state.lock {
                                Some(LOCK) => (kept, kept_xbar),
                                Some(NEW) => (new, new_xbar),
                                _ => panic!("{args} released the lock"),
                            };
                            assert!(
                                now <= highest && state.xbar <= highest_xbar,
                                "{points:?} {nvml} {status:?} {args} {fail:?}: {step} {state:?}"
                            );
                        }
                    }
                }
            }
        }
    }
    assert_eq!(runs, 15 * 5 * 12 * 17);
}

#[test]
fn a_reset_never_has_a_raised_offset_without_a_clock_lock() {
    let mut kept = 0;
    // XBAR is not checked: its failed reset does not keep the lock.
    for (points, nvml, lock) in [
        ([856; 4], 856, Some(LOCK)),
        ([0; 4], 0, Some(LOCK)),
        ([0, 0, 856, 856], 856, Some(LOCK)),
        (EDITED, 856, Some(LOCK)),
        (EDITED, 0, Some(LOCK)),
        ([0; 4], 856, Some(LOCK)),
        ([-5, -5, -5, -300], 856, Some(LOCK)),
        ([0; 4], -100, Some(LOCK)),
        ([0; 4], 856, None),
        ([-5, -5, -5, -300], 856, None),
    ] {
        for status in [READABLE, UNSUPPORTED, UNREADABLE] {
            if lock.is_none() && status != READABLE {
                continue; // The memory offset can then bring NVML's offset back.
            }
            for nvml_error in [None, Some(NvmlError::Timeout)] {
                for (args, fail) in ["reset", "reset --experimental"]
                    .into_iter()
                    .flat_map(|args| failures().map(move |fail| (args, fail)))
                {
                    let mut sim = Sim::new(&points, nvml);
                    sim.state.borrow_mut().lock = lock;
                    sim.curve_status = status;
                    sim.nvml_error = nvml_error.clone();
                    sim.fail = fail;
                    let (_, ok) = sim.run(args);
                    let context =
                        format!("{points:?} {nvml} {status:?} {nvml_error:?} {args} {fail:?}");
                    let steps = sim.calls();
                    let at = |step: &str| steps.iter().position(|s| s == step);
                    let mut order: Vec<_> = steps.iter().map(String::as_str).collect();
                    order.retain(|step| *step != "xbar" && *step != "curve");
                    let mut expected = vec!["offset", "memory", "unlock", "unlock mem", "power"];
                    expected.retain(|step| at(step).is_some());
                    assert_eq!(order, expected, "{context}");
                    for step in ["offset", "unlock mem", "power"] {
                        assert!(at(step).is_some(), "{context}: no {step}");
                    }

                    let mut before = points.to_vec();
                    for (step, state) in sim.history.borrow().iter() {
                        let highest = state.points.iter().max().unwrap();
                        assert!(
                            state.lock.is_some() || *highest <= 0,
                            "{context}: {step} {state:?}"
                        );
                        // With a readable curve, nothing goes above 0 that was not there.
                        if status == READABLE {
                            let raised = state.points.iter().zip(&before);
                            let raised = raised.filter(|(now, old)| *now > *old && **now > 0);
                            assert_eq!(raised.count(), 0, "{context}: {step} {state:?}");
                        }
                        before.clone_from(&state.points);
                    }
                    let state = sim.state.borrow();
                    if at("unlock").is_none() {
                        kept += 1;
                        let (min, max) = LOCK;
                        assert_eq!(sim.record(), Some(ClockLock::Locked { min, max }));
                        assert!(!ok, "{context}");
                    } else if fail.is_none() {
                        assert_eq!((state.lock, &state.points[..]), (None, &[0; 4][..]));
                    }
                }
            }
        }
    }
    assert!(kept > 0);
}
