//! Private NVIDIA RM backend for advanced clock domains.
//! Direct offsets and compatibility checks: docs/rm-xbar-direct.md.

#![deny(unsafe_op_in_unsafe_fn)]

mod abi;
mod client;
mod clock_domains;
mod device;
mod error;
mod held;
mod lifecycle;
mod notifications;
mod probe;
mod snapshot;
pub(crate) use probe::nvml_owner::installed::{Installed, Selected};
pub(crate) mod preview;
pub(crate) use clock_domains::direct::Request;
pub(crate) use clock_domains::{configured_offsets, discover, Snapshot};
pub(crate) use error::RmError;
pub(crate) use held::setter::live::set_offset;

/// Every CLI writer takes the same nonblocking per-UUID lock.
pub(crate) fn with_gpu_lock<R>(
    uuid: &str,
    operation: impl FnOnce(&mut snapshot::store::LockedGpu<'_>) -> R,
) -> Result<R, String> {
    snapshot::store::Store::open()
        .and_then(|store| store.with_lock(uuid, operation))
        .map_err(|e| e.to_string())
}
