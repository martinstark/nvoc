//! GPU information display

use crate::gpu::clock_lock::{self, ClockLock};
use crate::gpu::domain::{get_power_info, get_power_usage_watts, Configured};
use crate::json;
use crate::nvml::{
    device_get_clock_info, device_get_clock_offsets, device_get_name, device_get_temperature,
    device_get_uuid, NvmlClockOffset, NvmlClockType, NvmlDevice, Result,
};

/// Snapshot of all per-GPU info fields. `None` means the underlying query was unavailable
/// (renders as `n/a` in human output and `null` in JSON).
#[derive(Debug)]
pub struct GpuInfoSnapshot {
    pub index: u32,
    pub name: String,
    pub uuid: String,
    pub gpu_clock_mhz: Option<u32>,
    /// What nvoc last applied, not a reading. Only in JSON.
    pub gpu_clock_lock: Option<ClockLock>,
    pub gpu_offset_mhz: Option<i32>,
    pub gpu_offset_range_mhz: Option<(i32, i32)>,
    pub mem_clock_mhz: Option<u32>,
    pub mem_offset_mhz: Option<i32>,
    pub mem_offset_range_mhz: Option<(i32, i32)>,
    pub xbar_offset_mhz: Option<f64>,
    pub xbar_offset_range_mhz: Option<(i32, i32)>,
    pub sys_offset_mhz: Option<f64>,
    pub sys_offset_range_mhz: Option<(i32, i32)>,
    pub xbar_msvdd_offset_mv: Option<f64>,
    pub xbar_msvdd_offset_range_mv: Option<(i32, i32)>,
    pub sys_msvdd_offset_mv: Option<f64>,
    pub sys_msvdd_offset_range_mv: Option<(i32, i32)>,
    pub temp_c: Option<u32>,
    pub power_w: Option<u32>,
    pub power_limit_w: Option<u32>,
    pub power_limit_percent: Option<u32>,
    pub power_min_w: Option<u32>,
    pub power_default_w: Option<u32>,
    pub power_max_w: Option<u32>,
}

impl GpuInfoSnapshot {
    fn read_offsets(&mut self, query: impl Fn(NvmlClockType) -> Result<NvmlClockOffset>) {
        let gpu = query(NvmlClockType::Graphics).ok();
        let mem = query(NvmlClockType::Memory).ok();
        self.gpu_offset_mhz = gpu.map(|o| o.clockOffsetMHz);
        self.gpu_offset_range_mhz = gpu.and_then(offset_range);
        self.mem_offset_mhz = mem.map(|o| o.clockOffsetMHz);
        self.mem_offset_range_mhz = mem.and_then(offset_range);
    }

    fn set_domains(&mut self, [xbar, sys]: [Option<Configured>; 2]) {
        let mhz = |v: Configured| f64::from(v.offsets.frequency_khz) / 1000.0;
        let mv = |v: Configured| Some(f64::from(v.offsets.msvdd_request_uv?) / 1000.0);
        self.xbar_offset_mhz = xbar.map(mhz);
        self.xbar_offset_range_mhz = xbar.and_then(|v| v.range_mhz);
        self.sys_offset_mhz = sys.map(mhz);
        self.sys_offset_range_mhz = sys.and_then(|v| v.range_mhz);
        self.xbar_msvdd_offset_mv = xbar.and_then(mv);
        self.xbar_msvdd_offset_range_mv = xbar.and_then(|v| v.msvdd_range_mv);
        self.sys_msvdd_offset_mv = sys.and_then(mv);
        self.sys_msvdd_offset_range_mv = sys.and_then(|v| v.msvdd_range_mv);
    }
}

/// `(min, max)`. NVML leaves both at 0 when it has no range to report.
fn offset_range(offset: NvmlClockOffset) -> Option<(i32, i32)> {
    let range = (offset.minClockOffsetMHz, offset.maxClockOffsetMHz);
    (range != (0, 0)).then_some(range)
}

/// Reuse configured offsets from the optional measurement query.
pub fn collect_info(
    device: NvmlDevice,
    index: u32,
    experimental: bool,
) -> Result<(GpuInfoSnapshot, Option<super::advanced::AdvancedInfo>)> {
    let mut snap = collect_gpu_info(device, index)?;
    let extra = experimental.then(|| super::advanced::collect(device));
    let values = extra
        .as_ref()
        .and_then(super::advanced::AdvancedInfo::configured_offsets);
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    let values = values.or_else(|| crate::rm::configured_offsets(device));
    if let Some(values) = values {
        snap.set_domains(values);
    }
    Ok((snap, extra))
}

/// Read NVML info fields from a device. The `name` field is required and bubbles up
/// errors; everything else degrades to `None`.
pub fn collect_gpu_info(device: NvmlDevice, index: u32) -> Result<GpuInfoSnapshot> {
    let name = device_get_name(device)?;
    let uuid = device_get_uuid(device).unwrap_or_default();
    let gpu_clock_lock = clock_lock::last_applied(&uuid);
    let power = get_power_info(device).ok();

    let mut snap = GpuInfoSnapshot {
        index,
        name,
        uuid,
        gpu_clock_mhz: device_get_clock_info(device, NvmlClockType::Graphics).ok(),
        gpu_clock_lock,
        gpu_offset_mhz: None,
        gpu_offset_range_mhz: None,
        mem_clock_mhz: device_get_clock_info(device, NvmlClockType::Memory).ok(),
        mem_offset_mhz: None,
        mem_offset_range_mhz: None,
        xbar_offset_mhz: None,
        xbar_offset_range_mhz: None,
        sys_offset_mhz: None,
        sys_offset_range_mhz: None,
        xbar_msvdd_offset_mv: None,
        xbar_msvdd_offset_range_mv: None,
        sys_msvdd_offset_mv: None,
        sys_msvdd_offset_range_mv: None,
        temp_c: device_get_temperature(device).ok(),
        power_w: get_power_usage_watts(device).ok(),
        power_limit_w: power.as_ref().map(|p| p.limit_watts),
        power_limit_percent: power.as_ref().map(|p| p.current_percentage()),
        power_min_w: power.as_ref().map(|p| p.min_watts),
        power_default_w: power.as_ref().map(|p| p.default_watts),
        power_max_w: power.as_ref().map(|p| p.max_watts),
    };
    snap.read_offsets(|clock| device_get_clock_offsets(device, clock));
    Ok(snap)
}

fn show_field<T: std::fmt::Display>(label: &str, unit: &str, val: Option<T>) {
    match val {
        Some(v) => println!("{label}: {v}{unit}"),
        None => println!("{label}: n/a"),
    }
}

pub fn show_human(snap: &GpuInfoSnapshot) {
    println!("gpu {}: {}", snap.index, snap.name);
    show_field("gpu clock", "MHz", snap.gpu_clock_mhz);
    show_field("gpu offset", "MHz", snap.gpu_offset_mhz);
    show_field("mem clock", "MHz", snap.mem_clock_mhz);
    show_field("mem offset", "MHz", snap.mem_offset_mhz);
    show_field("xbar offset", "MHz", snap.xbar_offset_mhz);
    show_field("sys offset", "MHz", snap.sys_offset_mhz);
    show_field("xbar msvdd offset", "mV", snap.xbar_msvdd_offset_mv);
    show_field("sys msvdd offset", "mV", snap.sys_msvdd_offset_mv);
    show_field("temp", "°C", snap.temp_c);
    show_field("power", "W", snap.power_w);

    match (snap.power_limit_w, snap.power_limit_percent) {
        (Some(w), Some(pct)) => println!("power limit: {w}W ({pct}%)"),
        _ => println!("power limit: n/a"),
    }
    if let (Some(mn), Some(def), Some(mx)) =
        (snap.power_min_w, snap.power_default_w, snap.power_max_w)
    {
        println!("power range: {mn}W-{def}W ({mx}W hard limit)");
    }
}

#[cfg(test)]
pub fn render_json(snap: &GpuInfoSnapshot) -> String {
    render_json_fields(snap, "")
}

pub fn render_json_with_advanced(
    snap: &GpuInfoSnapshot,
    advanced: Option<&crate::gpu::advanced::AdvancedInfo>,
) -> String {
    let mut fields = format!(
        concat!(
            r#","xbar_offset_mhz":{},"xbar_offset_min_mhz":{},"xbar_offset_max_mhz":{}"#,
            r#","sys_offset_mhz":{},"sys_offset_min_mhz":{},"sys_offset_max_mhz":{}"#,
            r#","xbar_msvdd_offset_mv":{},"xbar_msvdd_offset_min_mv":{},"xbar_msvdd_offset_max_mv":{}"#,
            r#","sys_msvdd_offset_mv":{},"sys_msvdd_offset_min_mv":{},"sys_msvdd_offset_max_mv":{}"#
        ),
        json::opt_num(snap.xbar_offset_mhz),
        json::opt_num(snap.xbar_offset_range_mhz.map(|r| r.0)),
        json::opt_num(snap.xbar_offset_range_mhz.map(|r| r.1)),
        json::opt_num(snap.sys_offset_mhz),
        json::opt_num(snap.sys_offset_range_mhz.map(|r| r.0)),
        json::opt_num(snap.sys_offset_range_mhz.map(|r| r.1)),
        json::opt_num(snap.xbar_msvdd_offset_mv),
        json::opt_num(snap.xbar_msvdd_offset_range_mv.map(|r| r.0)),
        json::opt_num(snap.xbar_msvdd_offset_range_mv.map(|r| r.1)),
        json::opt_num(snap.sys_msvdd_offset_mv),
        json::opt_num(snap.sys_msvdd_offset_range_mv.map(|r| r.0)),
        json::opt_num(snap.sys_msvdd_offset_range_mv.map(|r| r.1))
    );
    if let Some(advanced) = advanced {
        fields.push_str(",\"advanced\":");
        fields.push_str(&advanced.render_json());
    }
    render_json_fields(snap, &fields)
}

fn render_json_fields(snap: &GpuInfoSnapshot, fields: &str) -> String {
    format!(
        concat!(
            "{{",
            "\"index\":{idx},",
            "\"name\":{name},",
            "\"uuid\":{uuid},",
            "\"gpu_clock_mhz\":{gc},",
            "\"gpu_clock_lock\":{gcl},",
            "\"gpu_offset_mhz\":{go},",
            "\"gpu_offset_min_mhz\":{gomin},",
            "\"gpu_offset_max_mhz\":{gomax},",
            "\"mem_clock_mhz\":{mc},",
            "\"mem_offset_mhz\":{mo},",
            "\"mem_offset_min_mhz\":{momin},",
            "\"mem_offset_max_mhz\":{momax},",
            "\"temp_c\":{t},",
            "\"power_w\":{p},",
            "\"power_limit_w\":{plw},",
            "\"power_limit_percent\":{plp},",
            "\"power_min_w\":{pmin},",
            "\"power_default_w\":{pdef},",
            "\"power_max_w\":{pmax}{fields}",
            "}}"
        ),
        idx = snap.index,
        name = json::quoted(&snap.name),
        uuid = json::quoted(&snap.uuid),
        gc = json::opt_num(snap.gpu_clock_mhz),
        gcl = json::opt_num(snap.gpu_clock_lock.map(ClockLock::render_json)),
        go = json::opt_num(snap.gpu_offset_mhz),
        gomin = json::opt_num(snap.gpu_offset_range_mhz.map(|r| r.0)),
        gomax = json::opt_num(snap.gpu_offset_range_mhz.map(|r| r.1)),
        mc = json::opt_num(snap.mem_clock_mhz),
        mo = json::opt_num(snap.mem_offset_mhz),
        momin = json::opt_num(snap.mem_offset_range_mhz.map(|r| r.0)),
        momax = json::opt_num(snap.mem_offset_range_mhz.map(|r| r.1)),
        t = json::opt_num(snap.temp_c),
        p = json::opt_num(snap.power_w),
        plw = json::opt_num(snap.power_limit_w),
        plp = json::opt_num(snap.power_limit_percent),
        pmin = json::opt_num(snap.power_min_w),
        pdef = json::opt_num(snap.power_default_w),
        pmax = json::opt_num(snap.power_max_w),
        fields = fields,
    )
}

/// Render a device that failed validation or handle resolution as a JSON entry.
pub fn render_json_error(index: u32, name: &str, message: &str) -> String {
    format!(
        "{{\"index\":{idx},\"name\":{name},\"error\":{err}}}",
        idx = index,
        name = json::quoted(name),
        err = json::quoted(message),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::domain::Offsets;
    use crate::nvml::{NvmlError, NvmlPerfState};
    use serde_json::json;

    #[test]
    fn ordinary_info_adds_configured_offsets_only_to_cli_json() {
        let mut snapshot = full_snapshot(0);
        for offset in [Some(-0.001), Some(0.0), Some(100.0), None] {
            snapshot.xbar_offset_mhz = offset;
            let info: serde_json::Value =
                serde_json::from_str(&render_json_with_advanced(&snapshot, None)).unwrap();
            assert!(info.get("advanced").is_none());
            assert_eq!(info.get("xbar_offset_mhz").unwrap().as_f64(), offset);
            for (key, value) in [
                ("xbar_offset_min_mhz", -1000.0),
                ("xbar_offset_max_mhz", 1000.0),
                ("sys_offset_mhz", -1.25),
                ("sys_offset_min_mhz", -900.0),
                ("sys_offset_max_mhz", 950.0),
                ("xbar_msvdd_offset_mv", 0.125),
                ("xbar_msvdd_offset_min_mv", -50.0),
                ("xbar_msvdd_offset_max_mv", 50.0),
                ("sys_msvdd_offset_min_mv", -40.0),
                ("sys_msvdd_offset_max_mv", 45.0),
                ("sys_msvdd_offset_mv", -2.5),
            ] {
                assert_eq!(info[key], value);
                assert!(!render_json(&snapshot).contains(key));
                let empty: serde_json::Value =
                    serde_json::from_str(&render_json_with_advanced(&empty_snapshot(0), None))
                        .unwrap();
                assert!(empty.get(key).unwrap().is_null());
            }
            assert!(!render_json(&snapshot).contains("xbar_offset_mhz"));
        }
    }

    fn full_snapshot(index: u32) -> GpuInfoSnapshot {
        GpuInfoSnapshot {
            index,
            name: format!("NVIDIA GeForce RTX 5090 #{index}"),
            uuid: format!("GPU-abc-{index}"),
            gpu_clock_mhz: Some(1080),
            gpu_clock_lock: Some(ClockLock::Locked {
                min: 200,
                max: 2860,
            }),
            gpu_offset_mhz: Some(856),
            gpu_offset_range_mhz: Some((-1000, 1000)),
            mem_clock_mhz: Some(810),
            mem_offset_mhz: Some(2000),
            mem_offset_range_mhz: Some((-2000, 6000)),
            xbar_offset_mhz: Some(100.0),
            xbar_offset_range_mhz: Some((-1000, 1000)),
            sys_offset_mhz: Some(-1.25),
            sys_offset_range_mhz: Some((-900, 950)),
            xbar_msvdd_offset_mv: Some(0.125),
            xbar_msvdd_offset_range_mv: Some((-50, 50)),
            sys_msvdd_offset_mv: Some(-2.5),
            sys_msvdd_offset_range_mv: Some((-40, 45)),
            temp_c: Some(51),
            power_w: Some(39),
            power_limit_w: Some(600),
            power_limit_percent: Some(104),
            power_min_w: Some(400),
            power_default_w: Some(575),
            power_max_w: Some(600),
        }
    }

    fn empty_snapshot(index: u32) -> GpuInfoSnapshot {
        GpuInfoSnapshot {
            index,
            name: "GPU".into(),
            uuid: "GPU-x".into(),
            gpu_clock_mhz: None,
            gpu_clock_lock: None,
            gpu_offset_mhz: None,
            gpu_offset_range_mhz: None,
            mem_clock_mhz: None,
            mem_offset_mhz: None,
            mem_offset_range_mhz: None,
            xbar_offset_mhz: None,
            xbar_offset_range_mhz: None,
            sys_offset_mhz: None,
            sys_offset_range_mhz: None,
            xbar_msvdd_offset_mv: None,
            xbar_msvdd_offset_range_mv: None,
            sys_msvdd_offset_mv: None,
            sys_msvdd_offset_range_mv: None,
            temp_c: None,
            power_w: None,
            power_limit_w: None,
            power_limit_percent: None,
            power_min_w: None,
            power_default_w: None,
            power_max_w: None,
        }
    }

    #[test]
    fn domains_reach_their_own_keys() {
        let domain = |khz, uv: Option<i32>, range_mhz| {
            Some(Configured {
                offsets: Offsets {
                    frequency_khz: khz,
                    msvdd_request_uv: uv,
                },
                range_mhz,
                msvdd_range_mv: uv.map(|uv| (-50, uv / 1000)),
            })
        };
        let xbar = domain(100_000, Some(5000), Some((-1000, 1000)));
        let sys = domain(-1250, None, Some((0, 0)));
        for (domains, expected) in [
            (
                [xbar, sys],
                json!([100.0, -1000, 1000, 5.0, -50, 5, -1.25, 0, 0, null, null, null]),
            ),
            (
                [None, xbar],
                json!([null, null, null, null, null, null, 100.0, -1000, 1000, 5.0, -50, 5]),
            ),
        ] {
            let mut snap = empty_snapshot(0);
            snap.set_domains(domains);
            let doc = render_json_with_advanced(&snap, None);
            let doc: serde_json::Value = serde_json::from_str(&doc).unwrap();
            let fields: Vec<_> = ["xbar", "sys"]
                .iter()
                .flat_map(|name| {
                    [
                        "offset_mhz",
                        "offset_min_mhz",
                        "offset_max_mhz",
                        "msvdd_offset_mv",
                        "msvdd_offset_min_mv",
                        "msvdd_offset_max_mv",
                    ]
                    .map(|field| doc.get(format!("{name}_{field}")).unwrap().clone())
                })
                .collect();
            // Compares 100 and 100.0 as equal.
            for (field, expected) in fields.iter().zip(expected.as_array().unwrap()) {
                assert_eq!(field.as_f64(), expected.as_f64(), "{doc}");
            }
        }
    }

    /// Offset fields of the JSON built from what NVML returned, as `[offset, min, max]`.
    fn offsets_json(
        gpu: Result<[i32; 3]>,
        mem: Result<[i32; 3]>,
    ) -> (serde_json::Value, serde_json::Value) {
        let queried = std::cell::RefCell::new(Vec::new());
        let mut snap = empty_snapshot(0);
        snap.read_offsets(|clock| {
            queried.borrow_mut().push(clock);
            let [offset, min, max] = match clock {
                NvmlClockType::Graphics => gpu.clone()?,
                NvmlClockType::Memory => mem.clone()?,
            };
            Ok(NvmlClockOffset {
                minClockOffsetMHz: min,
                maxClockOffsetMHz: max,
                ..NvmlClockOffset::new_v1(clock, NvmlPerfState::P0, offset)
            })
        });
        assert_eq!(
            queried.into_inner(),
            [NvmlClockType::Graphics, NvmlClockType::Memory],
            "one query per clock"
        );
        let doc: serde_json::Value = serde_json::from_str(&render_json(&snap)).unwrap();
        let fields = |clock: &str| {
            ["", "_min", "_max"]
                .map(|end| doc.get(format!("{clock}_offset{end}_mhz")).unwrap().clone())
                .to_vec()
                .into()
        };
        (fields("gpu"), fields("mem"))
    }

    #[test]
    fn offsets_and_ranges_reach_their_own_keys() {
        assert_eq!(
            offsets_json(Ok([856, -1000, 1001]), Ok([2000, -2000, 6000])),
            (json!([856, -1000, 1001]), json!([2000, -2000, 6000]))
        );
    }

    #[test]
    fn offset_range_is_null_when_both_ends_are_zero() {
        assert_eq!(
            offsets_json(Ok([856, 0, 0]), Ok([2000, -2000, 6000])),
            (json!([856, null, null]), json!([2000, -2000, 6000]))
        );
        assert_eq!(
            offsets_json(Ok([0, -1000, 1000]), Ok([0, 0, 0])),
            (json!([0, -1000, 1000]), json!([0, null, null]))
        );
    }

    #[test]
    fn offset_range_with_one_zero_end_is_kept() {
        assert_eq!(
            offsets_json(Ok([0, 0, 1000]), Ok([0, -2000, 0])),
            (json!([0, 0, 1000]), json!([0, -2000, 0]))
        );
    }

    #[test]
    fn failed_offset_query_is_null_for_that_clock_only() {
        assert_eq!(
            offsets_json(Err(NvmlError::NotSupported), Ok([2000, -2000, 6000])),
            (json!([null, null, null]), json!([2000, -2000, 6000]))
        );
        assert_eq!(
            offsets_json(Ok([856, -1000, 1000]), Err(NvmlError::NotSupported)),
            (json!([856, -1000, 1000]), json!([null, null, null]))
        );
    }

    /// Naive JSON validator: each `{` must be balanced by `}`, `[`/`]` likewise,
    /// and quoted strings are skipped. Returns true if the document is balanced.
    fn json_balanced(s: &str) -> bool {
        let mut depth_curly = 0i32;
        let mut depth_square = 0i32;
        let mut in_str = false;
        let mut escaped = false;
        for c in s.chars() {
            if in_str {
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '"' {
                    in_str = false;
                }
                continue;
            }
            match c {
                '"' => in_str = true,
                '{' => depth_curly += 1,
                '}' => depth_curly -= 1,
                '[' => depth_square += 1,
                ']' => depth_square -= 1,
                _ => {}
            }
            if depth_curly < 0 || depth_square < 0 {
                return false;
            }
        }
        depth_curly == 0 && depth_square == 0 && !in_str
    }

    #[test]
    fn render_json_balanced_with_full_snapshot() {
        let s = render_json(&full_snapshot(0));
        assert!(json_balanced(&s), "unbalanced: {s}");
    }

    #[test]
    fn render_json_balanced_with_all_none_fields() {
        let s = render_json(&empty_snapshot(1));
        assert!(json_balanced(&s), "unbalanced: {s}");
    }

    #[test]
    fn render_json_emits_null_for_none_fields() {
        let s = render_json(&empty_snapshot(0));
        assert!(s.contains("\"gpu_clock_mhz\":null"), "got {s}");
        assert!(s.contains("\"temp_c\":null"), "got {s}");
        assert!(s.contains("\"power_limit_percent\":null"), "got {s}");
    }

    #[test]
    fn render_json_emits_numbers_for_some_fields() {
        let s = render_json(&full_snapshot(0));
        assert!(s.contains("\"gpu_clock_mhz\":1080"), "got {s}");
        assert!(s.contains("\"gpu_offset_mhz\":856"), "got {s}");
        assert!(s.contains("\"temp_c\":51"), "got {s}");
    }

    #[test]
    fn render_json_includes_all_expected_keys() {
        let s = render_json(&full_snapshot(0));
        for key in [
            "\"index\"",
            "\"name\"",
            "\"uuid\"",
            "\"gpu_clock_mhz\"",
            "\"gpu_clock_lock\"",
            "\"gpu_offset_mhz\"",
            "\"gpu_offset_min_mhz\"",
            "\"gpu_offset_max_mhz\"",
            "\"mem_clock_mhz\"",
            "\"mem_offset_mhz\"",
            "\"mem_offset_min_mhz\"",
            "\"mem_offset_max_mhz\"",
            "\"temp_c\"",
            "\"power_w\"",
            "\"power_limit_w\"",
            "\"power_limit_percent\"",
            "\"power_min_w\"",
            "\"power_default_w\"",
            "\"power_max_w\"",
        ] {
            assert!(s.contains(key), "missing {key} in {s}");
        }
    }

    #[test]
    fn gpu_clock_lock_is_an_object_or_null() {
        let mut snap = empty_snapshot(0);
        for (clocks, expected) in [
            (
                Some(ClockLock::Locked {
                    min: 200,
                    max: 2860,
                }),
                json!({"source": "last_applied", "state": "locked", "min_mhz": 200, "max_mhz": 2860}),
            ),
            (
                Some(ClockLock::Unlocked),
                json!({"source": "last_applied", "state": "unlocked", "min_mhz": null, "max_mhz": null}),
            ),
            (None, json!(null)),
        ] {
            snap.gpu_clock_lock = clocks;
            let doc: serde_json::Value =
                serde_json::from_str(&render_json_with_advanced(&snap, None)).unwrap();
            assert_eq!(doc.get("gpu_clock_lock"), Some(&expected));
        }
    }

    #[test]
    fn render_json_quotes_string_fields() {
        let s = render_json(&full_snapshot(2));
        assert!(
            s.contains("\"name\":\"NVIDIA GeForce RTX 5090 #2\""),
            "got {s}"
        );
        assert!(s.contains("\"uuid\":\"GPU-abc-2\""), "got {s}");
    }

    #[test]
    fn render_json_escapes_quotes_in_name() {
        let snap = GpuInfoSnapshot {
            name: "weird\"name".into(),
            ..full_snapshot(0)
        };
        let s = render_json(&snap);
        assert!(s.contains("\"name\":\"weird\\\"name\""), "got {s}");
        assert!(json_balanced(&s), "unbalanced: {s}");
    }

    #[test]
    fn render_json_uses_correct_index() {
        let s = render_json(&full_snapshot(7));
        assert!(s.contains("\"index\":7"), "got {s}");
    }

    #[test]
    fn render_json_error_balanced_and_well_formed() {
        let s = render_json_error(3, "unknown", "not supported by this gpu");
        assert!(json_balanced(&s), "unbalanced: {s}");
        assert!(s.contains("\"index\":3"));
        assert!(s.contains("\"name\":\"unknown\""));
        assert!(s.contains("\"error\":\"not supported by this gpu\""));
    }

    #[test]
    fn multi_gpu_array_concatenation_stays_balanced() {
        // Simulates how main.rs joins per-device JSON for `info --json`. This is the
        // path that runs on systems with >1 GPU; we can't exercise it on hardware here
        // but we can verify the building blocks compose into valid JSON.
        let entries: Vec<String> = (0..4).map(|i| render_json(&full_snapshot(i))).collect();
        let doc = format!(
            "{{\"driver\":\"595.71.05\",\"gpus\":[{}]}}",
            entries.join(",")
        );
        assert!(json_balanced(&doc), "unbalanced multi-gpu doc: {doc}");
        // each index appears exactly once
        for i in 0..4 {
            let needle = format!("\"index\":{i}");
            assert_eq!(
                doc.matches(&needle).count(),
                1,
                "index {i} not unique in {doc}"
            );
        }
    }

    #[test]
    fn multi_gpu_array_with_mixed_success_and_error_entries() {
        let entries = [
            render_json(&full_snapshot(0)),
            render_json_error(1, "Some GPU", "not supported by this gpu"),
            render_json(&empty_snapshot(2)),
        ];
        let doc = format!(
            "{{\"driver\":\"595.71.05\",\"gpus\":[{}]}}",
            entries.join(",")
        );
        assert!(json_balanced(&doc), "unbalanced: {doc}");
        assert!(doc.contains("\"index\":0"));
        assert!(doc.contains("\"index\":1"));
        assert!(doc.contains("\"index\":2"));
        assert!(doc.contains("\"error\":\"not supported by this gpu\""));
    }
}
