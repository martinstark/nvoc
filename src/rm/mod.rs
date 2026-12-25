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
mod lock;
mod notifications;
mod probe;
pub(crate) use probe::nvml_owner::{Installed, Selected};
pub(crate) mod preview;
pub(crate) use clock_domains::direct::{GroupError, Request, Written};
pub(crate) use clock_domains::{configured_offsets, discover, Snapshot};
pub(crate) use error::RmError;
pub(crate) use held::setter::live::set_offset;
#[cfg(test)]
pub(crate) use lock::tests::Temp;
pub(crate) use lock::{ClockRecord, LockedGpu, StateError};

/// Every CLI writer takes the same nonblocking per-UUID lock.
pub(crate) fn with_gpu_lock<R>(
    uuid: &str,
    operation: impl FnOnce(&mut lock::LockedGpu<'_>) -> R,
) -> Result<R, StateError> {
    lock::Store::open().and_then(|store| store.with_lock(uuid, operation))
}
