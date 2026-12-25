use super::*;
use crate::{
    cli::curve::Selector,
    rm::{Curve, Point, RmError},
};
use serde_json::{json, Value};

fn reading() -> Reading {
    let point = |index, voltage_uv, base_khz| Point {
        index,
        voltage_uv,
        reported_khz: base_khz,
        base_khz,
        offset_khz: 100_000,
    };
    let curve = Curve {
        points: vec![point(0, 900_000, 2_000_000), point(1, 906_250, 2_100_500)],
        range_mhz: (-1000, 1000),
    };
    Reading::fixture(Ok(curve), &[100_000; 2])
}

fn set(point: u16, khz: i32) -> Edit {
    Edit::Change {
        sets: vec![(Selector::Points(point, point), khz)],
        flatten: None,
    }
}

fn parsed(report: &Report) -> Value {
    serde_json::from_str(&report.render_json()).unwrap()
}

#[test]
fn preview_json_lists_changes_and_warnings_for_each_gpu() {
    Installed::with_fixture(0, |owner| {
        let calls = std::cell::Cell::new(0);
        let report = collect(
            Ok((set(1, 150_125), owner)),
            &Devices::All,
            true,
            |_, _, edit| {
                calls.set(calls.get() + 1);
                if calls.get() == 1 {
                    return Err(
                        AppError::msg("curve", "bad \"layout\"".into()).or_kind(ErrorKind::Driver)
                    );
                }
                Ok(assess(&reading(), edit, || Ok(())))
            },
        );
        assert!(report.result.as_ref().is_err_and(|e| e.printed));
        let doc = parsed(&report);
        assert_eq!((&doc["dry_run"], &doc["ok"]), (&json!(true), &json!(false)));
        assert!(doc.get("error").is_none());
        let uuid = doc["gpus"][0]["uuid"].as_str().unwrap().to_owned();
        assert_eq!(
            doc["gpus"][0],
            json!({"index": 0, "uuid": uuid, "results": [], "error": "bad \"layout\"",
                "error_kind": "driver"})
        );
        assert_eq!(
            doc["gpus"][1]["results"],
            json!([{"setting": "curve", "status": "preview",
                "points": [{"index": 1, "voltage_mv": 906.25, "from_offset_mhz": 100,
                    "to_offset_mhz": 150.125, "requested_mhz": 2250.625, "read_offset_mhz": null}],
                "warnings": ["highest requested clock rises from 2200.5MHz to 2250.625MHz"]}])
        );
    });
}

#[test]
fn unchanged_edits_skip_the_library_check_and_failures_keep_the_plan() {
    let render =
        |outcome: &Outcome| -> Value { serde_json::from_str(&render_json(outcome)).unwrap() };
    let unchanged = assess(&reading(), &set(1, 100_000), || panic!("checked SET"));
    assert_eq!(
        render(&unchanged),
        json!({"setting": "curve", "status": "unchanged", "points": [], "warnings": []})
    );
    assert_eq!(render_human(&unchanged), "curve: no write needed\n");
    let refused = assess(&reading(), &set(9, 0), || panic!("checked SET"));
    assert_eq!(render(&refused)["status"], "failed");
    assert_eq!(render(&refused)["points"], json!([]));
    assert_eq!(render_human(&refused), "");
    let unavailable = assess(&reading(), &Edit::Reset, || Err("unrecognized".into()));
    let doc = render(&unavailable);
    assert_eq!(doc["status"], "failed");
    assert_eq!(doc["error"], "write unavailable: unrecognized");
    assert_eq!(doc["points"].as_array().unwrap().len(), 2);
    let text = render_human(&unavailable);
    assert_eq!(text.lines().count(), 3);
    assert!(!text.contains("recognized"), "{text}");
}

#[test]
fn success_and_early_errors_set_ok_and_the_top_level_error() {
    let plan = |_: Selected<'_>, _: &str, edit: &Edit| Ok(assess(&reading(), edit, || Ok(())));
    Installed::with_fixture(0, |owner| {
        let report = collect(Ok((Edit::Reset, owner)), &Devices::All, true, plan);
        assert!(report.result.is_ok());
        assert_eq!(parsed(&report)["ok"], true);
        let text = render_human(report.gpus[0].outcome.as_ref().ok().unwrap());
        assert!(
            text.contains("curve: changed points: 2 (dry run)\n"),
            "{text}"
        );
    });
    let report = collect(
        Err(AppError::msg("curve", "curve file line 3: bad".into())),
        &Devices::All,
        true,
        plan,
    );
    assert_eq!(
        parsed(&report),
        json!({"dry_run": true, "ok": false, "gpus": [], "error": "curve file line 3: bad",
            "error_kind": "other"})
    );
}

#[test]
fn a_flatten_preview_names_the_clock_the_tail_should_reach() {
    let flatten = Edit::Change {
        sets: vec![],
        flatten: Some(Selector::Points(0, 0)),
    };
    let line = "the driver is expected to raise the points above point 0 (900mV) to its 2100MHz\n";
    let text = render_human(&assess(&reading(), &flatten, || Ok(())));
    assert!(text.contains(line), "{text}");
}

#[test]
fn a_reset_without_clocks_lists_points_without_them() {
    let error = RmError::SessionInvalidated {
        reason: "no status",
    };
    let reading = Reading::fixture(Err(error), &[0, 7_500]);
    let outcome = assess(&reading, &Edit::Reset, || Ok(()));
    let doc: Value = serde_json::from_str(&render_json(&outcome)).unwrap();
    assert_eq!(doc["status"], "preview");
    assert_eq!(
        doc["points"],
        json!([{"index": 1, "voltage_mv": null, "from_offset_mhz": 7.5, "to_offset_mhz": 0,
            "requested_mhz": null, "read_offset_mhz": null}])
    );
    assert!(render_human(&outcome).contains("n/a"));
}

#[test]
fn json_and_text_of_every_write_status() {
    use Status::*;
    let read = vec![100_000, 0];
    for (status, name) in [
        (Applied, "applied"),
        (Partial, "partial"),
        (NotFlat, "not_flat"),
        (Uncertain, "uncertain"),
        (Failed, "failed"),
    ] {
        let mut outcome = assess(&reading(), &Edit::Reset, || Ok(()));
        outcome.status = status;
        outcome.read_khz = (status != Failed).then(|| read.clone());
        outcome.plateau_khz = (status == Applied).then_some(2_107_500);
        outcome.error = (status != Applied).then(|| "why \"it\" stopped".into());
        let text = render_human(&outcome);
        assert_eq!(text.contains("offsets read back"), status == Applied);
        assert_eq!(text.contains("+0MHz\n"), status != Failed, "{text}");
        assert_eq!(
            text.contains("plateau: 2107.5MHz reported by the driver"),
            status == Applied
        );
        let gpu = Gpu {
            index: 0,
            name: "GPU".into(),
            uuid: None,
            outcome: Ok(outcome),
        };
        let ok = gpu.error().is_none();
        assert_eq!(ok, status == Applied);
        let report = Report {
            dry_run: false,
            gpus: vec![gpu],
            result: ok.then_some(()).ok_or(AppError::printed("aggregate")),
        };
        let doc = parsed(&report);
        assert_eq!((&doc["dry_run"], &doc["ok"]), (&json!(false), &json!(ok)));
        let result = &doc["gpus"][0]["results"][0];
        assert_eq!(result["status"], name);
        assert_eq!(result.get("error").is_some(), !ok);
        assert_eq!(result.get("plateau_mhz").is_some(), status == Applied);
        let offsets = [
            &result["points"][0]["read_offset_mhz"],
            &result["points"][1]["read_offset_mhz"],
        ];
        let expected = if status == Failed {
            [&json!(null), &json!(null)]
        } else {
            [&json!(100), &json!(0)]
        };
        assert_eq!(offsets, expected);
    }
}

#[test]
fn a_failed_root_check_stops_before_the_file_and_the_driver() {
    let args = ["nvoc", "curve", "--experimental", "--file", "/nonexistent"];
    let config = crate::cli::Config::try_from_iter(args).unwrap();
    assert!(config.operation.requires_root());
    let crate::cli::Operation::Curve(args) = config.operation else {
        panic!("not a curve operation")
    };
    let refused = Err(AppError::new("nvoc", crate::nvml::NvmlError::NoPermission));
    let error = run(&config.devices, false, args.edit.unwrap(), refused);
    assert_eq!(
        error.err().unwrap().to_string(),
        "error[nvoc]: not root, did you forget sudo?"
    );
    let refused = Err(AppError::new("nvoc", crate::nvml::NvmlError::NoPermission));
    let report = collect(refused, &Devices::All, false, |_, _, _| panic!("ran"));
    assert_eq!(
        parsed(&report),
        json!({"dry_run": false, "ok": false, "gpus": [], "error": "not root, did you forget sudo?", "error_kind": "permission"})
    );
}

#[test]
fn the_reset_step_fails_with_the_outcome_but_without_its_advice() {
    for (status, ok) in [
        (Status::Failed, false),
        (Status::Partial, false),
        (Status::Uncertain, false),
        (Status::Unchanged, true),
        (Status::Applied, true),
    ] {
        let mut outcome = Outcome::new(Plan::default(), status);
        outcome.error = (!ok).then(|| "stopped".into());
        outcome.plan.warnings.push("careful".into());
        let result = if ok { Ok(()) } else { Err("stopped".into()) };
        let expected = (vec!["careful".into()], result);
        assert_eq!(cleared(Ok(outcome)), expected, "{status:?}");
    }
}
