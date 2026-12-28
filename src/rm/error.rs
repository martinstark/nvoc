//! RM errors that distinguish OS failures, driver status, ownership, and cleanup.

use super::held::NV_ERR_NOT_SUPPORTED;
use crate::ErrorKind;
use std::{fmt, io, path::PathBuf};

#[derive(Debug)]
pub(crate) enum RmError {
    DeviceOpen {
        path: PathBuf,
        source: io::Error,
    },
    Ioctl {
        request: libc::c_ulong,
        source: io::Error,
    },
    AllocFailed {
        class: u32,
        status: u32,
    },
    ControlFailed {
        command: u32,
        status: u32,
    },
    FreeFailed {
        handle: u32,
        status: u32,
    },
    EventIoctlFailed {
        request: libc::c_ulong,
        status: u32,
    },
    PayloadTooLarge {
        length: usize,
    },
    UnknownObject {
        handle: u32,
    },
    InvalidAllocatedHandle {
        handle: u32,
    },
    Nvml {
        query: &'static str,
        source: crate::nvml::NvmlError,
    },
    Environment {
        query: &'static str,
        source: io::Error,
    },
    SessionInvalidated {
        reason: &'static str,
    },
    UnsupportedDevice {
        reason: String,
    },
    InvalidIdentity {
        reason: &'static str,
    },
    GpuNotFound {
        pci: String,
    },
    AmbiguousGpu {
        pci: String,
    },
    InvalidResponse {
        command: u32,
        reason: &'static str,
    },
    OperationAndCleanup {
        operation: Box<RmError>,
        cleanup: Box<RmError>,
    },
    Cleanup {
        errors: Vec<RmError>,
    },
}

impl RmError {
    pub(crate) fn kind(&self) -> ErrorKind {
        match self {
            Self::DeviceOpen { source, .. }
            | Self::Ioctl { source, .. }
            | Self::Environment { source, .. }
                if source.kind() == io::ErrorKind::PermissionDenied =>
            {
                ErrorKind::Permission
            }
            Self::ControlFailed {
                status: NV_ERR_NOT_SUPPORTED,
                ..
            }
            | Self::UnsupportedDevice { .. } => ErrorKind::Unsupported,
            Self::Nvml { source, .. } => ErrorKind::from(source),
            Self::GpuNotFound { .. } | Self::AmbiguousGpu { .. } | Self::InvalidIdentity { .. } => {
                ErrorKind::Device
            }
            Self::SessionInvalidated { .. } => ErrorKind::Other,
            Self::OperationAndCleanup { operation, .. } => operation.kind(),
            _ => ErrorKind::Driver,
        }
    }
}

impl fmt::Display for RmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DeviceOpen { path, source } => {
                write!(f, "failed to open {}: {source}", path.display())
            }
            Self::Ioctl { request, source } => write!(f, "ioctl {request:#x} failed: {source}"),
            Self::AllocFailed { class, status } => {
                write!(
                    f,
                    "RM allocation class={class:#x} failed: status={status:#x}"
                )
            }
            Self::ControlFailed { command, status } => {
                write!(f, "RM control {command:#x} failed: status={status:#x}")
            }
            Self::FreeFailed { handle, status } => {
                write!(f, "RM free handle={handle:#x} failed: status={status:#x}")
            }
            Self::EventIoctlFailed { request, status } => {
                write!(f, "OS event ioctl {request:#x} failed: status={status:#x}")
            }
            Self::PayloadTooLarge { length } => write!(f, "RM payload length {length} exceeds u32"),
            Self::UnknownObject { handle } => {
                write!(f, "RM object {handle:#x} is not owned by this client")
            }
            Self::InvalidAllocatedHandle { handle } => {
                write!(f, "RM returned invalid allocation handle {handle:#x}")
            }
            Self::Nvml { query, source } => write!(f, "NVML {query} query failed: {source}"),
            Self::Environment { query, source } => write!(f, "{query} query failed: {source}"),
            Self::SessionInvalidated { reason } => write!(f, "RM session invalidated: {reason}"),
            Self::UnsupportedDevice { reason } => write!(f, "unsupported RM device: {reason}"),
            Self::InvalidIdentity { reason } => write!(f, "invalid GPU identity: {reason}"),
            Self::GpuNotFound { pci } => write!(f, "no RM GPU matches PCI address {pci}"),
            Self::AmbiguousGpu { pci } => write!(f, "multiple RM GPUs match PCI address {pci}"),
            Self::InvalidResponse { command, reason } => {
                write!(f, "RM control {command:#x} returned invalid data: {reason}")
            }
            Self::OperationAndCleanup { operation, cleanup } => {
                write!(f, "{operation}; additionally, {cleanup}")
            }
            Self::Cleanup { errors } => {
                write!(f, "RM cleanup failed")?;
                for error in errors {
                    write!(f, "; {error}")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for RmError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::DeviceOpen { source, .. }
            | Self::Ioctl { source, .. }
            | Self::Environment { source, .. } => Some(source),
            Self::Nvml { source, .. } => Some(source),
            Self::OperationAndCleanup { operation, .. } => Some(operation.as_ref()),
            Self::Cleanup { errors } => errors.first().map(|e| e as &dyn std::error::Error),
            _ => None,
        }
    }
}
