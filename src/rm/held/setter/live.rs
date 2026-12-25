//! Independent SET qualification for an observed, selected GPU.
//! The private GET ABI does not advertise an equivalent SET contract.
use super::*;
use crate::gpu::outcome::Setting;
use crate::rm::{
    clock_domains::{
        direct::{GroupError, Plan, Request, Written},
        ControlLayout,
    },
    notifications::{EventSource, Lease},
};

/// GET alone cannot establish the SET ABI. Check the owned NVML implementation.
pub(in crate::rm) struct Contract {
    layout: ControlLayout,
    command: u32,
    payload_size: usize,
    full_group: bool,
}

pub(in crate::rm) fn assess(
    layout: ControlLayout,
    driver: &str,
    device: crate::rm::Selected<'_>,
) -> Result<Contract, String> {
    device.clock_abi(driver)?;
    match layout {
        ControlLayout::V35 => Ok(Contract {
            layout,
            command: 0x2080_d01c,
            payload_size: 0x83c,
            full_group: true,
        }),
    }
}

impl Contract {
    fn validate(&self, layout: ControlLayout) -> Result<(), RmError> {
        if self.layout != layout
            || self.command != SET_CONTROL
            || self.payload_size != CONTROL_SIZE
            || !self.full_group
        {
            return Err(invalidated("unsupported clock SET contract"));
        }
        Ok(())
    }
}

pub(super) struct LivePermit {
    lease: Lease,
    root: u32,
    subdevice: u32,
    before: Snapshot,
    request: [u8; CONTROL_SIZE],
}

impl LivePermit {
    pub(super) fn admit<T: Transport, E: Environment>(
        held: &mut Held<T, E>,
        contract: Contract,
        requested: Request,
        source: impl FnOnce() -> Result<Box<dyn EventSource>, RmError>,
    ) -> Result<Self, RmError> {
        held.device.client.start_notifications(
            held.device.subdevice_handle,
            held.device.instances.subdevice,
            source,
        )?;
        held.poll_observer()?;
        let before = held.checked_snapshot()?;
        contract.validate(before.profile)?;
        let request = before
            .live_plan(requested)
            .and_then(Plan::writable)
            .map_err(|reason| RmError::UnsupportedDevice { reason })?
            .image;
        held.poll_observer()?;
        let (lease, root, subdevice, _) = held.observed_binding()?;
        Ok(Self {
            lease,
            root,
            subdevice,
            before,
            request,
        })
    }

    #[cfg(test)]
    pub(super) fn submit<T: Transport, E: Environment>(
        self,
        held: &mut Held<T, E>,
    ) -> Result<(), RmError> {
        self.dispatch(held, &mut Written::No)
    }

    /// The caller cannot supply replacement control bytes. Consume the permit
    /// on every path, including transport uncertainty and preflight failure.
    fn dispatch<T: Transport, E: Environment>(
        mut self,
        held: &mut Held<T, E>,
        written: &mut Written,
    ) -> Result<(), RmError> {
        self.check(held)?;
        let fresh = held.checked_snapshot()?;
        if fresh.identity != self.before.identity
            || fresh.instances != self.before.instances
            || fresh.profile != self.before.profile
            || fresh.raw_info() != self.before.raw_info()
            || fresh.raw_control() != self.before.raw_control()
        {
            return Err(invalidated("clock SET context or preimage changed"));
        }
        if fresh.raw_control() == self.request {
            return Ok(());
        }
        held.poll_observer()?;
        self.check(held)?;
        *written = Written::Unknown;
        // SAFETY: this single-use permit owns a validated fixed-size group
        // bound to this exact lease, mapped subdevice and fresh preimage.
        unsafe {
            held.device
                .client
                .control(self.subdevice, SET_CONTROL, &mut self.request)
        }
    }

    pub(super) fn execute<T: Transport, E: Environment>(
        self,
        held: &mut Held<T, E>,
        lock: &crate::rm::lock::LockedGpu<'_>,
        written: &mut Written,
        verify_tuning: impl Fn() -> Result<(), String>,
    ) -> Result<bool, String> {
        lock.check_owner().map_err(|e| e.to_string())?;
        // The ioctl may mutate its input. Verify the original request independently.
        let expected = self.request;
        if !lock.uuid().eq_ignore_ascii_case(&self.before.identity.uuid) {
            return Err("wrong GPU lock".into());
        }
        let changed = self.before.raw_control() != expected;
        let result = (|| {
            verify_tuning()?;
            self.dispatch(held, written).map_err(|e| e.to_string())?;
            if !changed {
                return Ok(false);
            }
            held.poll_observer().map_err(|e| e.to_string())?;
            let observed = held.checked_snapshot().map_err(|e| e.to_string())?;
            if observed.raw_control() != expected {
                return Err("full control readback mismatch".to_owned());
            }
            verify_tuning()?;
            held.poll_observer().map_err(|e| e.to_string())?;
            Ok(true)
        })();
        result
            .inspect(|_| *written = Written::Yes)
            .map_err(|error: String| {
                let phase = if *written == Written::Unknown {
                    "SET outcome uncertain"
                } else {
                    "SET not submitted"
                };
                format!("{phase}: {error}")
            })
    }

    fn check<T: Transport, E: Environment>(&self, held: &Held<T, E>) -> Result<(), RmError> {
        let (lease, root, subdevice, instance) = held.observed_binding()?;
        if !self.lease.same(&lease)
            || self.root != root
            || self.subdevice != subdevice
            || self.before.instances.subdevice != instance
            || self.before.instances != held.device.instances
            || self.before.identity != held.device.identity
        {
            return Err(invalidated(
                "clock permit no longer owns this observer and GPU",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
impl Contract {
    pub(super) fn fixture(command: u32, payload_size: usize, full_group: bool) -> Self {
        Self {
            layout: ControlLayout::V35,
            command,
            payload_size,
            full_group,
        }
    }
}

/// What a change of the group needs besides the held RM client.
pub(super) trait Card {
    /// `[graphics, memory]` offsets in MHz and the power limits in mW.
    fn tuning(&self) -> Result<([i32; 2], [u32; 4]), String>;
    fn assess(&self, layout: ControlLayout, driver: &str) -> Result<Contract, String>;
    fn events(&self) -> Result<Box<dyn EventSource>, RmError>;
}

impl Card for crate::rm::Selected<'_> {
    fn tuning(&self) -> Result<([i32; 2], [u32; 4]), String> {
        (*self).tuning()
    }
    fn assess(&self, layout: ControlLayout, driver: &str) -> Result<Contract, String> {
        assess(layout, driver, *self)
    }
    fn events(&self) -> Result<Box<dyn EventSource>, RmError> {
        Ok(Box::new(crate::rm::notifications::NativeSource::open()?))
    }
}

/// Only this process's fresh control image is eligible. A reset is simply
/// another absolute request with a zero offset, never a saved-group replay.
/// `legacy` runs before the write. It gets the settings that the write will change, and
/// whether that moves one to the safe side.
pub(crate) fn set_offset(
    mut selected: crate::rm::Selected<'_>,
    lock: &crate::rm::lock::LockedGpu<'_>,
    request: Request,
    offsets: [Option<i32>; 2],
    power_mw: Option<u32>,
    legacy: impl FnOnce(&[Setting], bool) -> Result<(), String>,
) -> Result<Plan, GroupError> {
    lock.check_journals().map_err(|e| e.to_string())?;
    let initial = selected.probe().map_err(|e| e.to_string())?;
    if !initial.identity.uuid.eq_ignore_ascii_case(lock.uuid()) {
        return Err("selected NVML device identity changed".to_owned().into());
    }
    let clock = ClockGuard::new(initial.clock).map_err(|e| e.to_string())?;
    let device =
        MappedDevice::open_selected(initial.identity.clone()).map_err(|e| e.to_string())?;
    let held = Held::from_parts(device, selected, initial, clock);
    change(held, lock, request, offsets, power_mw, selected, legacy)
}

pub(super) fn change<T: Transport, E: Environment>(
    mut held: Held<T, E>,
    lock: &crate::rm::lock::LockedGpu<'_>,
    request: Request,
    offsets: [Option<i32>; 2],
    power_mw: Option<u32>,
    selected: impl Card,
    legacy: impl FnOnce(&[Setting], bool) -> Result<(), String>,
) -> Result<Plan, GroupError> {
    let mut targets = None;
    let mut written = Written::No;
    let result = (|| {
        let start = held.checked_snapshot().map_err(|e| e.to_string())?;
        let plan = start.live_plan(request)?.writable()?;
        targets = Some(plan.settings());
        let permit = if !plan.needs_write(&start) {
            None
        } else {
            let contract = selected.assess(start.profile, &held.initial.driver)?;
            let permit = LivePermit::admit(&mut held, contract, request, || selected.events())
                .map_err(|e| e.to_string())?;
            if permit.before.raw_control() != start.raw_control() {
                return Err("clock group changed during preflight".into());
            }
            Some(permit)
        };
        let mut tuning = selected.tuning()?;
        for (current, requested) in tuning.0.iter_mut().zip(offsets) {
            if let Some(value) = requested {
                *current = value;
            }
        }
        if let Some(mw) = power_mw {
            tuning.1[0] = mw;
        }
        legacy(&plan.pending, plan.safer.is_some())?;
        if selected.tuning()? != tuning {
            return Err(
                "unexpected NVML offset or power readback, skipping experimental offsets".into(),
            );
        }
        let fresh = held.checked_snapshot().map_err(|e| e.to_string())?;
        clock_domains::check_legacy_changes(&start, &fresh, offsets).map_err(|e| e.to_string())?;
        let Some(mut permit) = permit else {
            written = Written::Yes;
            return Ok(plan);
        };
        // Rebuild only after independently checking the legacy changes.
        let plan = fresh.live_plan(request)?.writable()?;
        permit.request = plan.image;
        permit.before = fresh;
        permit.execute(&mut held, lock, &mut written, || {
            if selected.tuning()? != tuning {
                return Err("graphics, memory or power changed".into());
            }
            Ok(())
        })?;
        Ok::<_, String>(plan)
    })();
    let unclosed = held.close().err().map(|e| format!("RM close failed: {e}"));
    let reason = match (result, &unclosed) {
        (Ok(plan), None) => return Ok(plan),
        (Err(error), None) => error,
        (Ok(_), Some(e)) => format!("offsets verified, {e}"),
        (Err(error), Some(e)) => format!("{error}, {e}"),
    };
    Err(GroupError {
        targets,
        written,
        unclosed,
        ..reason.into()
    })
}
