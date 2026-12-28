use super::*;
use crate::{cli::DeviceRef, rm::Point};
use serde_json::{json, Value};

fn curve() -> Curve {
    let point = |index, voltage_uv, reported_khz, base_khz, offset_khz| Point {
        index,
        voltage_uv,
        reported_khz,
        base_khz,
        offset_khz,
    };
    Curve {
        points: vec![
            point(0, 450_000, 1_080_000, 225_000, 856_000),
            point(1, 460_000, 1_095_000, 1_110_000, -15_000),
            point(2, 465_500, 1_117_500, 1_110_375, 7_125),
        ],
        range_mhz: (-1000, 900),
    }
}

fn parsed(report: &Report) -> Value {
    serde_json::from_str(&report.render_json()).unwrap()
}

#[test]
fn json_keeps_good_gpus_next_to_failed_ones() {
    Installed::with_fixture(0, |owner| {
        let calls = std::cell::Cell::new(0);
        let report = collect(Ok(owner), &Devices::All, |_| {
            calls.set(calls.get() + 1);
            if calls.get() == 1 {
                Err(AppError::msg("curve", "bad \"layout\"".into()).or_kind(ErrorKind::Driver))
            } else {
                Ok(curve())
            }
        });
        assert!(report.result.as_ref().is_err_and(|e| e.printed));
        let doc = parsed(&report);
        assert!(doc["driver"].is_string() && doc.get("error").is_none());
        assert_eq!(
            doc["gpus"][0],
            json!({"index": 0, "name": "Mock GPU", "error": "bad \"layout\"",
                "error_kind": "driver"})
        );
        let gpu = &doc["gpus"][1];
        assert_eq!(gpu["index"], 1);
        assert!(gpu["uuid"].as_str().unwrap().starts_with("GPU-"));
        assert!(gpu["gpu_offset_mhz"].is_i64());
        assert_eq!(gpu["curve"]["domain"], "gpc");
        assert_eq!(gpu["curve"]["offset_min_mhz"], -1000);
        assert_eq!(gpu["curve"]["offset_max_mhz"], 900);
        assert_eq!(
            gpu["curve"]["points"],
            json!([
                {"index": 0, "voltage_mv": 450, "mhz": 1080, "base_mhz": 225, "offset_mhz": 856},
                {"index": 1, "voltage_mv": 460, "mhz": 1095, "base_mhz": 1110, "offset_mhz": -15},
                {"index": 2, "voltage_mv": 465.5, "mhz": 1117.5, "base_mhz": 1110.375, "offset_mhz": 7.125},
            ])
        );
    });
}

#[test]
fn json_reports_failures_before_any_gpu_at_the_top_level() {
    let read = |_: Selected<'_>| -> Result<Curve, AppError> { panic!("no GPU was selected") };
    let report = collect(Err("no driver".into()), &Devices::All, read);
    assert_eq!(
        parsed(&report),
        json!({"driver": null, "gpus": [], "error": "no driver", "error_kind": "driver"})
    );
    Installed::with_fixture(0, |owner| {
        let spec = Devices::List(vec![DeviceRef::Index(9)]);
        let doc = parsed(&collect(Ok(owner), &spec, read));
        assert_eq!(doc["gpus"], json!([]));
        assert!(doc["error"].as_str().unwrap().contains("out of range"));
        assert_eq!(doc["error_kind"], "device");
    });
}

#[test]
fn unavailable_gpu_offset_is_null_or_not_available() {
    let gpu = Gpu {
        index: 0,
        name: "GPU".into(),
        reading: Ok(Reading {
            uuid: "GPU-x".into(),
            gpu_offset_mhz: None,
            curve: curve(),
        }),
    };
    let doc: Value = serde_json::from_str(&gpu.render_json()).unwrap();
    assert!(doc["gpu_offset_mhz"].is_null());
    let text = gpu.reading.ok().unwrap().render_human();
    assert!(text.starts_with("gpu offset: n/a\npoint offset range: -1000..+900MHz\n"));
    let rows: Vec<Vec<&str>> = text
        .lines()
        .skip(3)
        .map(|line| line.split_whitespace().collect())
        .collect();
    assert_eq!(
        rows,
        [
            ["0", "450mV", "1080MHz", "225MHz", "+856MHz"],
            ["1", "460mV", "1095MHz", "1110MHz", "-15MHz"],
            ["2", "465.5mV", "1117.5MHz", "1110.375MHz", "+7.125MHz"],
        ]
    );
}

#[test]
fn only_an_edited_flat_top_is_named() {
    // (base MHz, reported MHz, offset MHz) of points at 800, 810, ... mV.
    let line_of = |points: &[(u32, u32, i32)]| {
        let points = (0..).zip(points).map(|(i, &(base, mhz, offset))| Point {
            index: i as u16,
            voltage_uv: 800_000 + i * 10_000,
            reported_khz: mhz * 1000,
            base_khz: base * 1000,
            offset_khz: offset * 1000,
        });
        let reading = Reading {
            uuid: "GPU-x".into(),
            gpu_offset_mhz: Some(856),
            curve: Curve {
                points: points.collect(),
                range_mhz: (-1000, 1000),
            },
        };
        let text = reading.render_human();
        let last = text.lines().last().unwrap().to_owned();
        last.starts_with("flat").then_some(last)
    };
    // The same without the base, which then rises by 16 MHz per point.
    let line = |points: &[(u32, i32)]| {
        let bases = (1000..).step_by(16).zip(points);
        line_of(&bases.map(|(b, p)| (b, p.0, p.1)).collect::<Vec<_>>())
    };
    let flat = Some("flat at 2820MHz from 810mV".to_owned());
    // The first point is close to the plateau, but was not edited apart from it.
    assert_eq!(
        line(&[(2815, 856), (2820, 856), (2820, -1000), (2820, -1000)]),
        flat
    );
    assert_eq!(
        line(&[(2700, 856), (2805, 856), (2820, -1000), (2812, -900)]),
        flat
    );
    for other in [
        &[(2800, 856), (2805, 856), (2810, 856)][..],
        &[(2820, 856), (2820, 856), (2820, 856)],
        &[(2700, 856), (2820, 856), (2820, -1000), (2836, -1000)],
        &[(2700, 856), (2820, 856), (2804, -1000)],
        &[
            (2700, 856),
            (2820, 856),
            (2820, -1000),
            (2820, 856),
            (2900, 856),
        ],
        &[(2820, 856)],
    ] {
        assert_eq!(line(other), None, "{other:?}");
    }
    // Close base clocks report close clocks without a flatten.
    for last in [-15, -1, 1, 5] {
        let mut points = [4042, 4050, 4065, 4066].map(|base| (base, base, 0));
        points[3].1 = 4066u32.saturating_add_signed(last);
        points[3].2 = last;
        assert_eq!(line_of(&points), None, "{last}");
    }
    for (base, expected) in [(2015, None), (2016, Some("flat at 2820MHz from 800mV"))] {
        let points = [(2000, 2820, 820), (base, 2820, -1000)];
        assert_eq!(line_of(&points).as_deref(), expected);
    }
}
