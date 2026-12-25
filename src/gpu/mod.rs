//! GPU operations and device management

use crate::cli::{DeviceRef, Devices};
use crate::constants::hardware;
use crate::json;
use crate::nvml::{
    device_get_count, device_get_handle_by_index, device_get_handle_by_uuid, device_get_index,
    device_get_name, device_get_uuid, init, shutdown, system_get_driver_version, NvmlDevice,
    Result,
};

pub mod advanced;
pub mod clock_lock;
pub mod control;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub mod curve;
#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
pub mod curve {
    use super::outcome::error_fields;
    use crate::{cli, AppError, ErrorKind};

    pub fn run(
        _: &cli::Devices,
        args: cli::curve::CurveArgs,
        _: Result<(), AppError>,
    ) -> Result<(), AppError> {
        let error = AppError::msg("curve", "V/F curves require Linux x86_64".into())
            .or_kind(ErrorKind::Unsupported);
        if args.json {
            let head = match args.edit {
                Some(edit) => format!("\"dry_run\":{},\"ok\":false", edit.dry_run),
                None => "\"driver\":null".into(),
            };
            println!("{{{head},\"gpus\":[]{}}}", error_fields(&error));
            return Err(AppError::printed("curve"));
        }
        Err(error)
    }
}

pub mod domain;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub mod experimental;
#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
pub mod experimental {
    pub fn preview(
        _: &crate::cli::Devices,
        _: &crate::cli::OverclockParams,
        _: Option<&mut Vec<super::outcome::GpuResult>>,
    ) -> Result<(), crate::AppError> {
        Err(
            crate::AppError::msg("xbar", "XBAR/SYS preview requires Linux x86_64".into())
                .or_kind(crate::ErrorKind::Unsupported),
        )
    }
}
pub mod guard;
pub mod info;
#[cfg_attr(
    not(all(target_os = "linux", target_arch = "x86_64")),
    allow(dead_code)
)]
pub mod outcome;
pub mod overclock;
pub mod power;
pub mod reset;

pub mod validation;

/// Cleanup guard to ensure NVML is properly shut down
pub struct CleanupGuard;

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        let _ = shutdown();
    }
}

pub fn init_nvml() -> std::result::Result<(), crate::AppError> {
    init().map_err(|e| crate::AppError::new("driver", e))?;
    let driver_version =
        system_get_driver_version().map_err(|e| crate::AppError::new("driver", e))?;
    let major: u32 = driver_version
        .split('.')
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| {
            crate::AppError::msg("driver", format!("unparseable version: {driver_version}"))
        })?;
    if major < hardware::MIN_DRIVER_VERSION {
        return Err(crate::AppError::msg(
            "driver",
            format!(
                "version {driver_version} too old, need {}+",
                hardware::MIN_DRIVER_VERSION
            ),
        ));
    }
    Ok(())
}

pub fn init_with_cleanup() -> std::result::Result<CleanupGuard, crate::AppError> {
    init_nvml().map_err(|e| e.or_kind(crate::ErrorKind::Driver))?;
    Ok(CleanupGuard)
}

pub fn driver_version() -> Result<String> {
    system_get_driver_version()
}

/// A device entry returned by `nvoc list`.
#[derive(Debug)]
pub struct DeviceListing {
    pub index: u32,
    pub name: String,
    pub uuid: String,
}

/// Render a slice of device listings as a JSON array.
pub fn render_list_json(entries: &[DeviceListing]) -> String {
    let items: Vec<String> = entries
        .iter()
        .map(|e| {
            format!(
                "{{\"index\":{i},\"name\":{n},\"uuid\":{u}}}",
                i = e.index,
                n = json::quoted(&e.name),
                u = json::quoted(&e.uuid),
            )
        })
        .collect();
    format!("[{}]", items.join(","))
}

/// Enumerate all NVML-visible GPUs. Does not run architecture validation.
pub fn list_all() -> Result<Vec<DeviceListing>> {
    let count = device_get_count()?;
    let mut out = Vec::with_capacity(count as usize);
    for i in 0..count {
        let dev = device_get_handle_by_index(i)?;
        let Ok(name) = device_get_name(dev) else {
            continue;
        };
        let Ok(uuid) = device_get_uuid(dev) else {
            continue;
        };
        if !is_valid_nvml_uuid(&uuid) {
            continue;
        }
        out.push(DeviceListing {
            index: i,
            name,
            uuid,
        });
    }
    Ok(out)
}

fn is_valid_nvml_uuid(uuid: &str) -> bool {
    uuid.strip_prefix("GPU-")
        .or_else(|| uuid.strip_prefix("MIG-"))
        .is_some_and(|suffix| !suffix.is_empty())
}

/// Resolve a `Devices` spec into ordered `(index, handle)` pairs, deduplicating.
///
/// Strict semantics: every selector must resolve to at least one device. Out-of-range
/// indices, unknown UUIDs, and zero-match name patterns are all hard errors.
pub fn resolve_devices(
    spec: &Devices,
) -> std::result::Result<Vec<(u32, NvmlDevice)>, crate::AppError> {
    let error = |e| crate::AppError::new("device", e);
    resolve_with(
        spec,
        device_get_count().map_err(error)?,
        |index| device_get_handle_by_index(index).map_err(error),
        |uuid| {
            let device = device_get_handle_by_uuid(uuid).map_err(error)?;
            Ok((device_get_index(device).map_err(error)?, device))
        },
        |device| device_get_name(device).map_err(error),
    )
    .map_err(|e| e.or_kind(crate::ErrorKind::Device))
}

pub(crate) fn resolve_with<D: Copy>(
    spec: &Devices,
    count: u32,
    by_index: impl Fn(u32) -> std::result::Result<D, crate::AppError>,
    by_uuid: impl Fn(&str) -> std::result::Result<(u32, D), crate::AppError>,
    name: impl Fn(D) -> std::result::Result<String, crate::AppError>,
) -> std::result::Result<Vec<(u32, D)>, crate::AppError> {
    let mut pairs = Vec::new();
    let matching = |label: String, matches: &dyn Fn(&str) -> bool| {
        let mut found = Vec::new();
        for index in 0..count {
            let device = by_index(index)?;
            if matches(&name(device)?) {
                found.push((index, device));
            }
        }
        if found.is_empty() {
            return Err(crate::AppError::msg(
                "device",
                format!("no devices matched {label}"),
            ));
        }
        Ok(found)
    };
    match spec {
        Devices::All => {
            for i in 0..count {
                pairs.push((i, by_index(i)?));
            }
        }
        Devices::List(refs) => {
            for r in refs {
                match r {
                    DeviceRef::Index(i) => {
                        if *i >= count {
                            return Err(crate::AppError::msg(
                                "device",
                                format!("device index {i} out of range (have {count})"),
                            ));
                        }
                        pairs.push((*i, by_index(*i)?));
                    }
                    DeviceRef::Uuid(uuid) => pairs.push(by_uuid(uuid)?),
                    DeviceRef::Name(pattern) => {
                        let needle = pattern.to_ascii_lowercase();
                        pairs.extend(matching(format!("name '{pattern}'"), &|name| {
                            name.to_ascii_lowercase().contains(&needle)
                        })?);
                    }
                    DeviceRef::Regex(re) => pairs
                        .extend(matching(format!("regex '{}'", re.as_str()), &|name| {
                            re.is_match(name)
                        })?),
                }
            }
        }
    }

    // Dedup by index. Multiple selectors can resolve to the same device (e.g. an index
    // that also matches a name pattern); keep the first occurrence.
    let mut seen = std::collections::HashSet::new();
    let mut deduped = Vec::with_capacity(pairs.len());
    for (idx, h) in pairs {
        if seen.insert(idx) {
            deduped.push((idx, h));
        }
    }
    Ok(deduped)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listing(i: u32, name: &str, uuid: &str) -> DeviceListing {
        DeviceListing {
            index: i,
            name: name.into(),
            uuid: uuid.into(),
        }
    }

    #[test]
    fn render_list_json_empty() {
        assert_eq!(render_list_json(&[]), "[]");
    }

    #[test]
    fn render_list_json_single_entry() {
        let s = render_list_json(&[listing(0, "NVIDIA GeForce RTX 5090", "GPU-abc")]);
        assert_eq!(
            s,
            "[{\"index\":0,\"name\":\"NVIDIA GeForce RTX 5090\",\"uuid\":\"GPU-abc\"}]"
        );
    }

    #[test]
    fn render_list_json_multiple_entries_have_correct_separators() {
        let s = render_list_json(&[
            listing(0, "GPU A", "GPU-aaa"),
            listing(1, "GPU B", "GPU-bbb"),
            listing(2, "GPU C", "GPU-ccc"),
        ]);
        // Three objects, two commas between them.
        assert_eq!(s.matches("},{").count(), 2, "got {s}");
        assert_eq!(s.matches("\"index\":").count(), 3, "got {s}");
        assert!(s.starts_with('['));
        assert!(s.ends_with(']'));
    }

    #[test]
    fn render_list_json_escapes_names() {
        let s = render_list_json(&[listing(0, "weird\"name", "GPU-x")]);
        assert!(s.contains("\"name\":\"weird\\\"name\""), "got {s}");
    }

    #[test]
    fn valid_nvml_uuid_requires_known_prefix() {
        assert!(is_valid_nvml_uuid("GPU-abc"));
        assert!(is_valid_nvml_uuid("MIG-abc"));
        assert!(!is_valid_nvml_uuid(""));
        assert!(!is_valid_nvml_uuid("GPU-"));
        assert!(!is_valid_nvml_uuid("unknown"));
        assert!(!is_valid_nvml_uuid("gpu-abc"));
    }
}
