//! Optional read-only RM information, kept separate from ordinary NVML collection.

use super::domain::{Configured, Offsets};
use crate::{json, nvml::NvmlDevice};

pub struct AdvancedInfo(Result<Details, Failure>);

struct Details {
    driver: String,
    profile: String,
    uuid: String,
    pci: String,
    vbios: String,
    minor: u32,
    rm_gpu_id: u32,
    rm_device: u32,
    rm_subdevice: u32,
    domain_mask: u32,
    msvdd_range_mv: Option<(i32, i32)>,
    domains: Vec<Domain>,
}

struct Domain {
    slot: u8,
    object_type: u8,
    id: Option<u8>,
    range: Option<(i32, i32)>,
    frequency_offset_khz: Option<i32>,
    msvdd_request_uv: Option<i32>,
    measurement: Measurement,
}

enum Measurement {
    NotRequested,
    Value(u32),
    Failed(Failure),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Unsupported,
    PermissionDenied,
    IncompatibleLayout,
    QueryFailed,
}

impl Status {
    fn code(self) -> &'static str {
        match self {
            Self::Unsupported => "unsupported",
            Self::PermissionDenied => "permission_denied",
            Self::IncompatibleLayout => "incompatible_layout",
            Self::QueryFailed => "query_failed",
        }
    }
}

struct Failure {
    status: Status,
    reason: &'static str,
    message: String,
}

impl AdvancedInfo {
    pub(super) fn configured_offsets(&self) -> Option<[Option<Configured>; 2]> {
        let details = self.0.as_ref().ok()?;
        Some([1, 2].map(|id| {
            let domain = details.domains.iter().find(|d| d.id == Some(id))?;
            Some(Configured {
                offsets: Offsets {
                    frequency_khz: domain.frequency_offset_khz?,
                    msvdd_request_uv: domain.msvdd_request_uv,
                },
                range_mhz: domain.range,
                msvdd_range_mv: details.msvdd_range_mv,
            })
        }))
    }
}

pub fn collect(device: NvmlDevice) -> AdvancedInfo {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        AdvancedInfo(
            crate::rm::discover(device)
                .map(Details::from)
                .map_err(Failure::from_rm),
        )
    }
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    {
        let _ = device;
        AdvancedInfo(Err(Failure {
            status: Status::Unsupported,
            reason: "unsupported_platform",
            message: "experimental clock queries require Linux x86_64".into(),
        }))
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
impl From<(String, crate::rm::Snapshot)> for Details {
    fn from((driver, snapshot): (String, crate::rm::Snapshot)) -> Self {
        Self {
            driver,
            msvdd_range_mv: snapshot.msvdd_range_mv(),
            profile: snapshot.profile.name().into(),
            pci: snapshot.identity.pci.to_string(),
            uuid: snapshot.identity.uuid,
            vbios: snapshot.identity.vbios,
            minor: snapshot.identity.minor,
            rm_gpu_id: snapshot.instances.gpu_id,
            rm_device: snapshot.instances.device,
            rm_subdevice: snapshot.instances.subdevice,
            domain_mask: snapshot.domain_mask,
            domains: snapshot
                .domains
                .into_iter()
                .map(|domain| Domain {
                    slot: domain.slot,
                    object_type: domain.object_type,
                    id: domain.id,
                    range: domain.offset_range_mhz,
                    frequency_offset_khz: domain
                        .offsets
                        .as_ref()
                        .map(|offsets| offsets.frequency_khz),
                    msvdd_request_uv: domain
                        .offsets
                        .as_ref()
                        .and_then(|offsets| offsets.msvdd_request_uv),
                    measurement: match domain.measured_khz {
                        None => Measurement::NotRequested,
                        Some(Ok(frequency)) => Measurement::Value(frequency),
                        Some(Err(error)) => Measurement::Failed(Failure::from_rm(error)),
                    },
                })
                .collect(),
        }
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
impl Failure {
    fn from_rm(error: crate::rm::RmError) -> Self {
        let (status, reason) = Self::classify(&error);
        Self {
            status,
            reason,
            message: error.to_string(),
        }
    }

    fn classify(error: &crate::rm::RmError) -> (Status, &'static str) {
        use crate::{nvml::NvmlError, rm::RmError};
        // nvstatuscodes.h at the pinned 615.78.08 header revision.
        const INSUFFICIENT_PERMISSIONS: u32 = 0x1b;
        const NOT_SUPPORTED: u32 = 0x56;
        match error {
            RmError::UnsupportedDevice { .. } => (Status::Unsupported, "unsupported_device"),
            RmError::ControlFailed {
                status: INSUFFICIENT_PERMISSIONS,
                ..
            }
            | RmError::AllocFailed {
                status: INSUFFICIENT_PERMISSIONS,
                ..
            } => (Status::PermissionDenied, "rm_permission_denied"),
            RmError::ControlFailed {
                status: NOT_SUPPORTED,
                ..
            }
            | RmError::AllocFailed {
                status: NOT_SUPPORTED,
                ..
            } => (Status::Unsupported, "rm_not_supported"),
            RmError::Nvml {
                source: NvmlError::NoPermission,
                ..
            } => (Status::PermissionDenied, "nvml_permission_denied"),
            RmError::Nvml {
                source: NvmlError::FunctionNotFound,
                ..
            } => (Status::Unsupported, "nvml_function_missing"),
            RmError::Nvml {
                source: NvmlError::NotSupported,
                ..
            } => (Status::Unsupported, "nvml_query_unsupported"),
            RmError::DeviceOpen { source, .. }
                if source.kind() == std::io::ErrorKind::PermissionDenied =>
            {
                (Status::PermissionDenied, "device_permission_denied")
            }
            RmError::Ioctl { source, .. }
                if source.kind() == std::io::ErrorKind::PermissionDenied =>
            {
                (Status::PermissionDenied, "ioctl_permission_denied")
            }
            RmError::InvalidResponse { .. } => (Status::IncompatibleLayout, "invalid_rm_response"),
            RmError::InvalidIdentity { .. }
            | RmError::Nvml {
                source: NvmlError::InvalidResponse,
                ..
            } => (Status::IncompatibleLayout, "invalid_gpu_identity"),
            RmError::OperationAndCleanup { operation, .. } => Self::classify(operation),
            RmError::Cleanup { .. } | RmError::FreeFailed { .. } => {
                (Status::QueryFailed, "cleanup_failed")
            }
            RmError::DeviceOpen { .. } => (Status::QueryFailed, "device_open_failed"),
            RmError::ControlFailed { .. } => (Status::QueryFailed, "rm_control_failed"),
            RmError::AllocFailed { .. } => (Status::QueryFailed, "rm_allocation_failed"),
            RmError::EventIoctlFailed { .. } => (Status::QueryFailed, "rm_event_ioctl_failed"),
            _ => (Status::QueryFailed, "rm_query_failed"),
        }
    }
}

impl AdvancedInfo {
    pub fn render_json(&self) -> String {
        match &self.0 {
            Err(error) => format!(
                "{{\"status\":{},\"qualification\":\"unqualified\",\"write_support\":\"disabled\",\"reason\":{},\"message\":{}}}",
                json::quoted(error.status.code()), json::quoted(error.reason), json::quoted(&error.message),
            ),
            Ok(info) => {
                let domains = info.domains.iter().map(Domain::render_json).collect::<Vec<_>>().join(",");
                format!(concat!(
                    "{{\"status\":\"available\",\"qualification\":\"read_only_candidate\",\"write_support\":\"disabled\",",
                    "\"driver\":{},\"profile\":{},\"identity\":{{\"uuid\":{},\"pci\":{},\"minor\":{},\"vbios\":{},",
                    "\"rm_gpu_id\":{},\"rm_device_instance\":{},\"rm_subdevice_instance\":{}}},",
                    "\"domain_mask\":{},\"domains\":[{}]}}"),
                    json::quoted(&info.driver), json::quoted(&info.profile), json::quoted(&info.uuid), json::quoted(&info.pci), info.minor,
                    json::quoted(&info.vbios), info.rm_gpu_id, info.rm_device, info.rm_subdevice, info.domain_mask, domains,
                )
            }
        }
    }

    pub fn render_human(&self) -> String {
        let info = match &self.0 {
            Ok(info) => info,
            Err(error) => {
                return format!(
                    "experimental: unavailable ({})\nexperimental reason: {}\nexperimental detail: {}\n",
                    error.status.code(),
                    error.reason,
                    error.message
                )
            }
        };
        let mut out = format!(concat!(
            "experimental: read-only clock query\nexperimental profile: {}\n",
            "experimental driver: {}\nexperimental uuid: {}\nexperimental device: {} (minor {}, RM device {}, subdevice {})\nexperimental vbios: {}\n"),
            info.profile, info.driver, info.uuid, info.pci, info.minor, info.rm_device, info.rm_subdevice, info.vbios);
        for domain in &info.domains {
            let Some(id) = domain.id else {
                out.push_str(&format!(
                    "domain slot {}: unsupported object type {:#x}\n",
                    domain.slot, domain.object_type
                ));
                continue;
            };
            let name = domain_name(id)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("domain {id}"));
            let offset = domain
                .frequency_offset_khz
                .map(|v| format!("{}MHz", signed_kilo(v)))
                .unwrap_or_else(|| "n/a".into());
            let range = domain
                .range
                .map(|(min, max)| format!("{min:+}..{max:+}MHz"))
                .unwrap_or_else(|| "n/a".into());
            let request = domain
                .msvdd_request_uv
                .map(|v| format!("{}mV", signed_kilo(v)))
                .unwrap_or_else(|| "n/a".into());
            out.push_str(&format!(
                "{name} configured offset: {offset} (range {range}); MSVDD request: {request}\n"
            ));
            match &domain.measurement {
                Measurement::NotRequested => {}
                Measurement::Value(value) => out.push_str(&format!(
                    "{name} measured clock: {}MHz\n",
                    kilo(u64::from(*value))
                )),
                Measurement::Failed(error) => out.push_str(&format!(
                    "{name} measured clock: n/a ({}: {})\n",
                    error.reason, error.message
                )),
            }
        }
        out
    }
}

impl Domain {
    fn render_json(&self) -> String {
        format!(concat!(
            "{{\"slot\":{},\"object_type\":{},\"id\":{},\"name\":{},\"status\":{},",
            "\"offset_min_mhz\":{},\"offset_max_mhz\":{},\"frequency_offset_khz\":{},\"msvdd_request_uv\":{},\"measurement\":{}}}"),
            self.slot, self.object_type, json::opt_num(self.id), self.id.and_then(domain_name).map(json::quoted).unwrap_or_else(|| "null".into()),
            json::quoted(if self.id.is_some() { "available" } else { "unsupported_type" }),
            json::opt_num(self.range.map(|r|r.0)), json::opt_num(self.range.map(|r|r.1)),
            json::opt_num(self.frequency_offset_khz), json::opt_num(self.msvdd_request_uv), self.measurement.render_json(),
        )
    }
}

impl Measurement {
    fn render_json(&self) -> String {
        match self {
            Self::NotRequested => "{\"status\":\"not_requested\",\"frequency_khz\":null}".into(),
            Self::Value(value) => format!("{{\"status\":\"available\",\"frequency_khz\":{value}}}"),
            Self::Failed(error) => format!(
                "{{\"status\":{},\"frequency_khz\":null,\"reason\":{},\"message\":{}}}",
                json::quoted(error.status.code()),
                json::quoted(error.reason),
                json::quoted(&error.message)
            ),
        }
    }
}

fn domain_name(id: u8) -> Option<&'static str> {
    match id {
        0 => Some("GPC"),
        1 => Some("XBAR"),
        2 => Some("SYS"),
        3 => Some("HUB"),
        4 => Some("Memory"),
        _ => None,
    }
}

fn kilo(value: u64) -> String {
    if value.is_multiple_of(1000) {
        (value / 1000).to_string()
    } else {
        format!("{}.{:03}", value / 1000, value % 1000)
    }
}

fn signed_kilo(value: i32) -> String {
    format!(
        "{}{}",
        if value < 0 { "-" } else { "+" },
        kilo(i64::from(value).unsigned_abs())
    )
}

#[cfg(test)]
mod tests;
