//! Independent SET qualification for an observed, selected GPU.
//! The private GET ABI does not advertise an equivalent SET contract.
use super::*;
use crate::rm::{
    clock_domains::{
        direct::{Plan, Request},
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
    before: Snapshot<ControlLayout>,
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
        self.dispatch(held, &mut false)
    }

    /// The caller cannot supply replacement control bytes. Consume the permit
    /// on every path, including transport uncertainty and preflight failure.
    fn dispatch<T: Transport, E: Environment>(
        mut self,
        held: &mut Held<T, E>,
        attempted: &mut bool,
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
        *attempted = true;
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
        lock: &crate::rm::snapshot::store::LockedGpu<'_>,
        verify_tuning: impl Fn() -> Result<(), String>,
    ) -> Result<bool, String> {
        let before = self.before.raw_control().to_vec();
        // Preserve the intended image separately from the mutable ioctl carrier.
        let expected = self.request;
        let record = |phase| {
            lock.record_offset(phase, &before, &expected)
                .map_err(|e| e.to_string())
        };
        if !lock.uuid().eq_ignore_ascii_case(&self.before.identity.uuid) {
            return Err("wrong GPU lock".into());
        }
        let changed = before != expected;
        if changed {
            record("prepared").map_err(|e| format!("no SET, intent save failed: {e}"))?;
        }
        let mut attempted = false;
        let result = (|| {
            verify_tuning()?;
            self.dispatch(held, &mut attempted)
                .map_err(|e| e.to_string())?;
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
        match result {
            Ok(true) => {
                record("verified").map_err(|e| format!("SET verified, result save failed: {e}"))?;
                Ok(true)
            }
            Ok(false) => Ok(false),
            Err(e) => {
                let phase = if attempted {
                    "SET outcome uncertain"
                } else {
                    "SET not submitted"
                };
                if changed {
                    record(phase)
                        .map_err(|save| format!("{phase}: {e}, result save failed: {save}"))?;
                }
                Err(format!("{phase}: {e}"))
            }
        }
    }

    fn check<T: Transport, E: Environment>(&self, held: &Held<T, E>) -> Result<(), RmError> {
        let (lease, root, subdevice, instance) = held.observed_binding()?;
        if !self.lease.same(&lease)
            || !self.lease.active()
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

/// Only this process's fresh control image is eligible. A reset is simply
/// another absolute request with a zero offset, never a saved-group replay.
pub(crate) fn set_offset(
    mut selected: crate::rm::Selected<'_>,
    lock: &mut crate::rm::snapshot::store::LockedGpu<'_>,
    request: Request,
    offsets: [Option<i32>; 2],
    power_mw: Option<u32>,
    legacy: impl FnOnce() -> Result<(), String>,
) -> Result<Plan, String> {
    use crate::rm::notifications::NativeSource;
    lock.check_journals().map_err(|e| e.to_string())?;
    let initial = selected.probe().map_err(|e| e.to_string())?;
    if !initial.identity.uuid.eq_ignore_ascii_case(lock.uuid()) {
        return Err("selected NVML device identity changed".into());
    }
    let clock = ClockGuard::new(initial.clock).map_err(|e| e.to_string())?;
    let device =
        MappedDevice::open_selected(initial.identity.clone()).map_err(|e| e.to_string())?;
    let mut held = Held::from_parts(device, selected, initial, clock);
    let result = (|| {
        let start = held.checked_snapshot().map_err(|e| e.to_string())?;
        let plan = start.live_plan(request)?.writable()?;
        let permit = if plan.image == start.raw_control() {
            None
        } else {
            let contract = assess(start.profile, &held.initial.driver, selected)?;
            let permit = LivePermit::admit(&mut held, contract, request, || {
                Ok(Box::new(NativeSource::open()?))
            })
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
        legacy()?;
        if selected.tuning()? != tuning {
            return Err(
                "unexpected NVML offset or power readback, skipping experimental offsets".into(),
            );
        }
        let fresh = held.checked_snapshot().map_err(|e| e.to_string())?;
        clock_domains::check_legacy_changes(&start, &fresh, offsets).map_err(|e| e.to_string())?;
        let Some(mut permit) = permit else {
            return Ok(plan);
        };
        // Rebuild only after independently checking the legacy changes.
        let plan = fresh.live_plan(request)?.writable()?;
        permit.request = plan.image;
        permit.before = fresh;
        permit.execute(&mut held, lock, || {
            if selected.tuning()? != tuning {
                return Err("graphics, memory or power changed".into());
            }
            Ok(())
        })?;
        Ok(plan)
    })();
    match (result, held.close()) {
        (result, Ok(())) => result,
        (Ok(_), Err(e)) => Err(format!("offsets verified, RM close failed: {e}")),
        (Err(error), Err(e)) => Err(format!("{error}, RM close failed: {e}")),
    }
}
