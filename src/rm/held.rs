//! Keep one mapped RM client and verify its context around every read.

use super::{
    client::Transport,
    clock_domains,
    device::{DeviceIdentity, MappedDevice},
    lifecycle::{invalidated, ClockGuard, ClockSample},
    notifications::State as NotificationState,
    snapshot::model::HostContext,
    RmError, Snapshot,
};
use std::time::Duration;
pub(super) mod setter;

// NVIDIA open-gpu-kernel-modules ca2d03e, ctrl2080gpu.h / nvtypes.h.
pub(super) const GET_RESET_STATUS: u32 = 0x2080_01ab;
const NV_ERR_NOT_SUPPORTED: u32 = 0x56;

pub(super) struct Probe {
    /// NVML packs device in the high word and vendor in the low word.
    pub pci_id: Option<u32>,
    pub driver: String,
    pub identity: DeviceIdentity,
    pub host: HostContext,
    pub clock: ClockSample,
}

pub(super) trait Environment {
    fn probe(&mut self) -> Result<Probe, RmError>;
}

pub(super) struct Held<T: Transport, E: Environment> {
    device: MappedDevice<T>,
    environment: E,
    initial: Probe,
    clock: ClockGuard,
    info: Option<Vec<u8>>,
    reset_supported: Option<bool>,
    valid: bool,
}

impl<T: Transport, E: Environment> Held<T, E> {
    pub(super) fn observed_binding(
        &self,
    ) -> Result<(super::notifications::Lease, u32, u32, u32), RmError> {
        let root = self.device.client.root_handle();
        let subdevice = self.device.subdevice_handle;
        let instance = self.device.instances.subdevice;
        if !self.valid
            || !self
                .device
                .client
                .notification_report()
                .is_some_and(|report| report.observes(root, subdevice, instance))
        {
            return Err(invalidated("held observer binding unavailable"));
        }
        let lease = self
            .device
            .client
            .notification_lease()
            .filter(|lease| lease.active())
            .ok_or_else(|| invalidated("held observer lease unavailable"))?;
        Ok((lease, root, subdevice, instance))
    }

    pub(super) fn poll_observer(&mut self) -> Result<(), RmError> {
        self.check_notifications()?;
        self.observed_binding().map(|_| ())
    }

    #[cfg(test)]
    pub(super) fn invalidate_observer(&mut self) {
        self.valid = false;
        self.device.client.invalidate_notifications();
    }
    pub(super) fn from_parts(
        mut device: MappedDevice<T>,
        environment: E,
        initial: Probe,
        clock: ClockGuard,
    ) -> Self {
        device.pci_id = initial.pci_id;
        Self {
            device,

            environment,
            initial,
            clock,
            info: None,
            reset_supported: None,
            valid: true,
        }
    }

    pub(super) fn close(mut self) -> Result<(), RmError> {
        let final_check = if self
            .device
            .client
            .notification_report()
            .is_some_and(|report| report.state == NotificationState::Armed)
        {
            self.check_notifications()
        } else {
            Ok(())
        };
        let stop = self.device.client.stop_notifications();
        combine(combine(final_check, stop), self.device.client.close())
    }

    fn check_notifications(&mut self) -> Result<(), RmError> {
        if self.device.client.notification_report().is_none() {
            return Ok(());
        }
        if self.device.client.poll_notifications(Duration::ZERO)? != NotificationState::Armed {
            return Err(invalidated("notification observer revoked or unavailable"));
        }
        Ok(())
    }

    fn check(&mut self, probe: &Probe) -> Result<(), RmError> {
        if probe.driver != self.initial.driver {
            return Err(invalidated("driver version changed"));
        }
        if probe.pci_id != self.initial.pci_id
            || probe.identity != self.initial.identity
            || probe.host != self.initial.host
        {
            return Err(invalidated("GPU or host context changed"));
        }
        self.clock.observe(probe.clock)?;
        self.device.recheck(&probe.identity)
    }

    fn check_reset(&mut self) -> Result<(), RmError> {
        let required = self.reset_required()?;
        if self
            .reset_supported
            .is_some_and(|supported| supported != required.is_some())
        {
            return Err(invalidated("reset-status availability changed"));
        }
        self.reset_supported = Some(required.is_some());
        if required == Some(true) {
            return Err(invalidated("driver reports that a GPU reset is required"));
        }
        Ok(())
    }
    fn reset_required(&self) -> Result<Option<bool>, RmError> {
        let mut bytes = [0xff];
        // SAFETY: GET_RESET_STATUS takes exactly one pointer-free NvBool (NvU8).
        let result = unsafe {
            self.device
                .client
                .control(self.device.subdevice_handle, GET_RESET_STATUS, &mut bytes)
        };
        Ok(match result {
            Ok(()) => match bytes[0] {
                0 => Some(false),
                1 => Some(true),
                _ => {
                    return Err(RmError::InvalidResponse {
                        command: GET_RESET_STATUS,
                        reason: "reset-required flag is not a written boolean",
                    })
                }
            },
            Err(RmError::ControlFailed {
                command: GET_RESET_STATUS,
                status: NV_ERR_NOT_SUPPORTED,
            }) => None,
            Err(error) => return Err(error),
        })
    }

    fn checked_snapshot(&mut self) -> Result<Snapshot<clock_domains::ControlLayout>, RmError> {
        let before = self.environment.probe()?;
        self.check(&before)?;
        self.check_reset()?;
        let snapshot = clock_domains::inspect_live(&self.device)?;
        self.check_reset()?;
        let after = self.environment.probe()?;
        self.check(&after)?;
        if self
            .info
            .as_deref()
            .is_some_and(|info| info != snapshot.raw_info())
        {
            return Err(invalidated("clock-domain information changed"));
        }
        self.info
            .get_or_insert_with(|| snapshot.raw_info().to_vec());
        Ok(snapshot)
    }
}

#[derive(Debug)]
pub(super) struct LiveObservation {
    pub driver: String,
    pub snapshot: Snapshot<clock_domains::ControlLayout>,
}

pub(super) fn read_live<E: Environment>(environment: E) -> Result<LiveObservation, RmError> {
    read_live_with(environment, MappedDevice::open_selected)
}

pub(super) fn read_live_with<T: Transport, E: Environment>(
    mut environment: E,
    open: impl FnOnce(DeviceIdentity) -> Result<MappedDevice<T>, RmError>,
) -> Result<LiveObservation, RmError> {
    let initial = environment.probe()?;
    let clock = ClockGuard::new(initial.clock)?;
    let device = open(initial.identity.clone())?;
    let mut held = Held::from_parts(device, environment, initial, clock);
    let result = held.checked_snapshot();
    let observation = result.map(|snapshot| LiveObservation {
        driver: held.initial.driver.clone(),

        snapshot,
    });
    combine(observation, held.close())
}

fn combine<R>(operation: Result<R, RmError>, cleanup: Result<(), RmError>) -> Result<R, RmError> {
    match (operation, cleanup) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
        (Err(operation), Err(cleanup)) => Err(RmError::OperationAndCleanup {
            operation: Box::new(operation),
            cleanup: Box::new(cleanup),
        }),
    }
}
