//! One sparse SET of the changed V/F points, then a comparison of the whole table.
//! The layout matches the installed NVAPI wrapper, see probe/provenance/curve_abi.rs.
use super::*;
use crate::{
    cli::curve::Edit,
    gpu::domain::kilo,
    rm::{
        lock::LockedGpu,
        notifications::{EventSource, Lease, NativeSource},
        vf_points::{
            self,
            plan::{name, plan_edit, Change, Flatten, Plan},
            Curve, Reading, Table, CONTROL_SIZE, CONTROL_STRIDE, GPC, MASK_END, TOLERANCE_KHZ,
        },
        Selected,
    },
    AppError,
};

const SET_POINTS: u32 = 0x2080_d02d;
const READS: usize = 5;
const READ_DELAY: Duration = Duration::from_millis(200);
const RECOVERY: &str = "Check `nvoc curve`, then run `sudo nvoc reset --experimental`. \
    If the driver does not respond, reboot, and first disable any boot service that applies settings";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Status {
    Preview,
    Unchanged,
    /// Accepted and read back. This says nothing about clocks under load.
    Applied,
    Partial,
    NotFlat,
    Uncertain,
    Failed,
}

pub(crate) struct Outcome {
    pub plan: Plan,
    pub status: Status,
    /// Why the edit did not succeed. `message` adds the recovery steps.
    pub error: Option<String>,
    /// The stored offset of every point after a SET.
    pub read_khz: Option<Vec<i32>>,
    pub plateau_khz: Option<u32>,
}

impl Outcome {
    pub(crate) fn new(plan: Plan, status: Status) -> Self {
        Self {
            plan,
            status,
            error: None,
            read_khz: None,
            plateau_khz: None,
        }
    }

    pub(crate) fn failed(plan: Plan, reason: String) -> Self {
        Self::new(plan, Status::Failed).with(Status::Failed, reason)
    }

    fn with(mut self, status: Status, reason: String) -> Self {
        self.status = status;
        self.error = Some(reason);
        self
    }

    pub(crate) fn message(&self) -> Option<String> {
        let error = self.error.as_ref()?;
        Some(match self.status {
            Status::Partial | Status::NotFlat | Status::Uncertain => {
                format!("{error}. {RECOVERY}")
            }
            _ => error.clone(),
        })
    }
}

type Tuning = ([i32; 2], [u32; 4]);

/// What a write needs besides the RM client.
trait Host {
    fn qualify(&self, driver: &str) -> Result<(), String>;
    fn events(&self) -> Result<Box<dyn EventSource>, RmError>;
    /// Graphics and memory offsets, then power limits.
    fn tuning(&self) -> Result<Tuning, String>;
    fn pause(&self, delay: Duration);
}

impl Host for Selected<'_> {
    fn qualify(&self, driver: &str) -> Result<(), String> {
        crate::rm::curve_abi(driver)
    }
    fn events(&self) -> Result<Box<dyn EventSource>, RmError> {
        Ok(Box::new(NativeSource::open()?))
    }
    fn tuning(&self) -> Result<Tuning, String> {
        Selected::tuning(*self)
    }
    fn pause(&self, delay: Duration) {
        std::thread::sleep(delay);
    }
}

/// An error means that nvoc stopped before it could look at the edit.
pub(crate) fn set_curve(
    mut selected: Selected<'_>,
    lock: &LockedGpu<'_>,
    edit: &Edit,
) -> Result<Outcome, AppError> {
    let held = (|| {
        let initial = selected.probe()?;
        let clock = ClockGuard::new(initial.clock)?;
        let device = MappedDevice::open_selected(initial.identity.clone())?;
        Ok(Held::from_parts(device, selected, initial, clock))
    })()
    .map_err(|e: RmError| AppError::from(e))?;
    write(held, lock, edit, &selected)
}

fn write<T: Transport, E: Environment>(
    mut held: Held<T, E>,
    lock: &LockedGpu<'_>,
    edit: &Edit,
    host: &impl Host,
) -> Result<Outcome, AppError> {
    let result = attempt(&mut held, lock, edit, host);
    let Err(close) = held.close() else {
        return result;
    };
    let close = format!("RM close failed: {close}");
    match result {
        Ok(outcome) if outcome.status == Status::Applied => {
            Ok(outcome.with(Status::Uncertain, format!("offsets read back, {close}")))
        }
        Ok(mut outcome) => {
            let error = outcome.error.take();
            outcome.error = Some(error.map_or(close.clone(), |e| format!("{e}, {close}")));
            if outcome.status == Status::Unchanged {
                outcome.status = Status::Failed;
            }
            Ok(outcome)
        }
        Err(error) => Err(error.and(&AppError::msg("curve", close))),
    }
}

fn attempt<T: Transport, E: Environment>(
    held: &mut Held<T, E>,
    lock: &LockedGpu<'_>,
    edit: &Edit,
    host: &impl Host,
) -> Result<Outcome, AppError> {
    let before = held.checked(vf_points::read)?;
    let mut plan = match plan_edit(&before, edit) {
        Ok(plan) if plan.changes.is_empty() => return Ok(Outcome::new(plan, Status::Unchanged)),
        Ok(plan) => plan,
        Err(error) => return Ok(Outcome::failed(Plan::default(), error)),
    };
    let tuning = match host.tuning() {
        Ok(tuning) => Some(tuning),
        // A reset is the way out of a bad state, so it needs only the table itself.
        Err(error) if *edit == Edit::Reset => {
            let warning = format!("other settings could not be checked: {error}");
            plan.warnings.push(warning);
            None
        }
        Err(error) => return Ok(Outcome::failed(plan, format!("nothing was sent: {error}"))),
    };
    let sent = CurvePermit::admit(held, lock, &before.table, &plan.changes, host)
        .and_then(|permit| permit.send(held));
    let reply = match sent {
        Ok(reply) => reply,
        Err(error) => return Ok(Outcome::failed(plan, format!("nothing was sent: {error}"))),
    };
    Ok(verify(held, &before, tuning, plan, reply, host))
}

/// Exists only after the lock, journal, library and preimage checks passed.
struct CurvePermit<'a> {
    lock: &'a LockedGpu<'a>,
    lease: Lease,
    root: u32,
    subdevice: u32,
    image: [u8; CONTROL_SIZE],
}

impl<'a> CurvePermit<'a> {
    fn admit<T: Transport, E: Environment>(
        held: &mut Held<T, E>,
        lock: &'a LockedGpu<'a>,
        before: &Table,
        changes: &[Change],
        host: &impl Host,
    ) -> Result<Self, String> {
        lock.check_journals().map_err(|e| e.to_string())?;
        if !lock
            .uuid()
            .eq_ignore_ascii_case(&held.initial.identity.uuid)
        {
            return Err("wrong GPU lock".into());
        }
        host.qualify(&held.initial.driver)?;
        let (lease, root, subdevice) = (|| {
            held.device.client.start_notifications(
                held.device.subdevice_handle,
                held.device.instances.subdevice,
                || host.events(),
            )?;
            held.poll_observer()?;
            if held.checked(vf_points::read)?.table != *before {
                return Err(invalidated("the V/F table changed after planning"));
            }
            let (lease, root, subdevice, _) = held.observed_binding()?;
            Ok((lease, root, subdevice))
        })()
        .map_err(|e| e.to_string())?;
        Ok(Self {
            lock,
            lease,
            root,
            subdevice,
            image: set_image(changes),
        })
    }

    /// Uses up the permit. The outer error means that nothing was sent.
    fn send<T: Transport, E: Environment>(
        mut self,
        held: &mut Held<T, E>,
    ) -> Result<Result<(), RmError>, String> {
        self.lock.check_owner().map_err(|e| e.to_string())?;
        held.poll_observer().map_err(|e| e.to_string())?;
        let (lease, root, subdevice, _) = held.observed_binding().map_err(|e| e.to_string())?;
        if !self.lease.same(&lease) || (self.root, self.subdevice) != (root, subdevice) {
            return Err("curve permit no longer owns this observer and GPU".into());
        }
        // SAFETY: a fixed-size, initialized, pointer-free image for this exact subdevice,
        // in the layout that the installed driver library uses for this command.
        Ok(unsafe {
            held.device
                .client
                .control(self.subdevice, SET_POINTS, &mut self.image)
        })
    }
}

/// Only changed points are masked. The rest stays zero, as NVIDIA's own wrapper leaves it.
fn set_image(changes: &[Change]) -> [u8; CONTROL_SIZE] {
    let mut image = [0; CONTROL_SIZE];
    for change in changes {
        let index = usize::from(change.index);
        image[4 + index / 8] |= 1 << (index % 8);
        let entry = &mut image[MASK_END + index * CONTROL_STRIDE..][..CONTROL_STRIDE];
        entry[0] = GPC;
        entry[8..12].copy_from_slice(&change.to_khz.to_le_bytes());
    }
    image
}

/// `table` with the requested offsets in it and nothing else changed.
fn expected(table: &Table, changes: &[Change]) -> Table {
    let mut table = table.clone();
    for change in changes {
        let index = usize::from(change.index);
        let at = MASK_END + index * CONTROL_STRIDE + 8;
        table.control[at..at + 4].copy_from_slice(&change.to_khz.to_le_bytes());
        table.offsets_khz[index] = change.to_khz;
    }
    table
}

fn verify<T: Transport, E: Environment>(
    held: &mut Held<T, E>,
    before: &Reading,
    tuning: Option<Tuning>,
    plan: Plan,
    reply: Result<(), RmError>,
    host: &impl Host,
) -> Outcome {
    let mut outcome = Outcome::new(plan, Status::Applied);
    let mut problems: Vec<String> = Vec::new();
    let after = held.checked(vf_points::read);
    if let Err(error) = held.poll_observer() {
        problems.push(error.to_string());
    }
    if let Some((offsets, power)) = tuning {
        match host.tuning() {
            Ok((now, now_power)) => {
                if (now[1], now_power) != (offsets[1], power) {
                    problems.push("the memory offset or power limit changed".into());
                }
                if now[0] != offsets[0] {
                    outcome.plan.warnings.push(format!(
                        "the reported graphics offset moved from {:+}MHz to {:+}MHz",
                        offsets[0], now[0]
                    ));
                }
            }
            Err(error) => problems.push(error),
        }
    }
    let after = match after {
        Ok(after) => after,
        Err(error) => {
            problems.extend(reply.err().map(|e| e.to_string()));
            problems.push(format!("no readback: {error}"));
            return outcome.with(Status::Uncertain, problems.join(", "));
        }
    };
    outcome.read_khz = Some(after.table.offsets_khz.clone());
    if after.table.info != before.table.info {
        problems.push("the V/F point information changed".into());
    }
    match (&before.domains, &after.domains) {
        (Some(_), None) => problems.push("the clock-domain settings could not be read".into()),
        (Some(before), Some(after)) if before != after => {
            problems.push("the clock-domain settings changed".into())
        }
        _ => {}
    }
    let unchanged = after.table == before.table;
    if let Err(error) = reply {
        if problems.is_empty() && unchanged {
            let reason = format!("driver rejected the change, table unchanged: {error}");
            return outcome.with(Status::Failed, reason);
        }
        problems.push(error.to_string());
    }
    let wanted = expected(&before.table, &outcome.plan.changes);
    // Filling in the requested points must leave no other difference.
    if expected(&after.table, &outcome.plan.changes) != wanted {
        problems.push("the table changed outside the requested points".into());
    }
    if !problems.is_empty() {
        return outcome.with(Status::Uncertain, problems.join(", "));
    }
    if unchanged {
        let reason = "the driver accepted the change, but the table did not change";
        return outcome.with(Status::Failed, reason.into());
    }
    if after.table != wanted {
        let reason = differences(&outcome.plan.changes, &after.table.offsets_khz);
        return outcome.with(Status::Partial, reason);
    }
    settle(held, outcome, after, host)
}

fn differences(changes: &[Change], read_khz: &[i32]) -> String {
    let wrong: Vec<String> = changes
        .iter()
        .filter_map(|change| {
            let read = read_khz[usize::from(change.index)];
            (read != change.to_khz).then(|| {
                format!(
                    "point {} stores {:+}MHz instead of {:+}MHz",
                    change.index,
                    kilo(read),
                    kilo(change.to_khz)
                )
            })
        })
        .collect();
    let more = match wrong.len() {
        0..=3 => String::new(),
        n => format!(" and {} more", n - 3),
    };
    format!("{}{more}", wrong[..wrong.len().min(3)].join(", "))
}

/// Give the reported clocks a moment to follow, then compare them with the plan.
fn settle<T: Transport, E: Environment>(
    held: &mut Held<T, E>,
    mut outcome: Outcome,
    mut reading: Reading,
    host: &impl Host,
) -> Outcome {
    let table = reading.table.clone();
    for _ in 1..READS {
        if !reading
            .curve
            .as_ref()
            .is_ok_and(|curve| waiting(&outcome.plan, curve))
        {
            break;
        }
        host.pause(READ_DELAY);
        reading = match held.checked(vf_points::read) {
            Ok(reading) if reading.table == table => reading,
            Ok(_) => {
                let reason = "the table changed again after the readback";
                return outcome.with(Status::Uncertain, reason.into());
            }
            Err(error) => {
                let reason = format!("offsets read back, then: {error}");
                return outcome.with(Status::Uncertain, reason);
            }
        };
    }
    let curve = match reading.curve {
        Ok(curve) => curve,
        Err(error) => {
            let reason = format!("offsets read back, but clocks could not be checked: {error}");
            if outcome.plan.flatten.is_some() {
                return outcome.with(Status::Uncertain, reason);
            }
            outcome.plan.warnings.push(reason);
            return outcome;
        }
    };
    if let Some((reported, requested)) = too_high(&outcome.plan, &curve) {
        outcome.plan.warnings.push(format!(
            "highest reported clock is {}MHz, above the highest requested {}MHz",
            kilo(reported),
            kilo(requested)
        ));
    }
    let Some(flatten) = &outcome.plan.flatten else {
        return outcome;
    };
    match plateau(flatten, &curve) {
        Ok(khz) => {
            outcome.plateau_khz = Some(khz);
            if anchor_low(flatten, &curve) {
                let warning = format!(
                    "{} reports {}MHz, below its requested {}MHz",
                    flatten.name,
                    kilo(curve.points[flatten.anchor].reported_khz),
                    kilo(flatten.requested_khz)
                );
                outcome.plan.warnings.push(warning);
            }
            outcome
        }
        Err(reason) => outcome.with(Status::NotFlat, reason),
    }
}

fn waiting(plan: &Plan, curve: &Curve) -> bool {
    too_high(plan, curve).is_some()
        || plan
            .flatten
            .as_ref()
            .is_some_and(|f| plateau(f, curve).is_err() || anchor_low(f, curve))
}

fn too_high(plan: &Plan, curve: &Curve) -> Option<(u32, i64)> {
    let reported = curve.points.iter().map(|p| p.reported_khz).max()?;
    let requested = plan.highest_khz?;
    (i64::from(reported) > requested + TOLERANCE_KHZ).then_some((reported, requested))
}

fn anchor_low(flatten: &Flatten, curve: &Curve) -> bool {
    let reported = curve.points[flatten.anchor].reported_khz;
    i64::from(reported) + TOLERANCE_KHZ < flatten.requested_khz
}

/// The highest reported clock from the anchor up, if that part is flat and not too high.
fn plateau(flatten: &Flatten, curve: &Curve) -> Result<u32, String> {
    let top = &curve.points[flatten.anchor..];
    let anchor = &top[0];
    let (mut low, mut high) = (anchor, anchor);
    for point in top {
        if point.reported_khz < low.reported_khz {
            low = point;
        }
        if point.reported_khz > high.reported_khz {
            high = point;
        }
    }
    if i64::from(high.reported_khz) > flatten.requested_khz + TOLERANCE_KHZ {
        return Err(format!(
            "not flat: {} reports {}MHz, above the {}MHz requested at {}",
            name(high),
            kilo(high.reported_khz),
            kilo(flatten.requested_khz),
            flatten.name
        ));
    }
    if i64::from(high.reported_khz - low.reported_khz) > TOLERANCE_KHZ {
        let above = high.reported_khz - anchor.reported_khz;
        let below = anchor.reported_khz - low.reported_khz;
        let (point, side) = if above >= below {
            (high, "above")
        } else {
            (low, "below")
        };
        return Err(format!(
            "not flat: {} reports {}MHz, {side} the {}MHz at {}",
            name(point),
            kilo(point.reported_khz),
            kilo(anchor.reported_khz),
            flatten.name
        ));
    }
    Ok(high.reported_khz)
}

#[cfg(test)]
mod tests;
