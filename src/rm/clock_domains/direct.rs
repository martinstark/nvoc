//! Absolute XBAR and SYS requests on the current GPU control group.
use super::*;
use crate::gpu::outcome::{Domain as Name, Setting};

#[derive(Clone, Copy, Debug)]
pub(crate) enum Request {
    Set {
        xbar_mhz: Option<i32>,
        sys_mhz: Option<i32>,
        xbar_mv: Option<i32>,
        sys_mv: Option<i32>,
    },
    Reset,
}

// See docs/rm-xbar-direct.md for voltage mapping evidence. Keep the
// frequency path independent of the narrower voltage mapping evidence.
#[derive(Clone, Copy, Default)]
pub(in crate::rm) struct VoltageSupport([bool; 2]);

impl VoltageSupport {
    #[cfg(test)]
    pub(in crate::rm) fn simulated(xbar: bool, sys: bool) -> Self {
        Self([xbar, sys])
    }
}

/// The voltage offsets that nvoc writes, on either domain. The driver reports no range.
const MSVDD_RANGE_MV: (i32, i32) = (-50, 50);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    Frequency,
    Msvdd,
}

#[derive(Debug, PartialEq, Eq)]
struct Patch {
    id: u8,
    field: Field,
    at: usize,
    raw: i32,
}

impl Patch {
    fn setting(&self) -> Setting {
        let name = match (self.id, self.field) {
            (1, Field::Frequency) => Name::XbarOffset,
            (1, Field::Msvdd) => Name::XbarMsvdd,
            (_, Field::Frequency) => Name::SysOffset,
            (_, Field::Msvdd) => Name::SysMsvdd,
        };
        Setting::Domain(name, self.raw / 1000)
    }
}

#[derive(Debug)]
pub(crate) struct Plan {
    pub(in crate::rm) image: [u8; CONTROL_SIZE],
    targets: Vec<Patch>,
    /// The settings that the card does not have yet.
    pub pending: Vec<Setting>,
    /// The part that moves to the safe side.
    pub(in crate::rm) safer: Option<Request>,
    pub report: Vec<String>,
    pub(in crate::rm) preview: Vec<String>,
    pub(in crate::rm) blocker: Option<String>,
}

/// Whether the group has the requested values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Written {
    No,
    /// Submitted, but the driver reported an error or the readback did not match.
    Unknown,
    Yes,
}

#[derive(Debug)]
pub(crate) struct GroupError {
    pub reason: String,
    /// What a dry run shows before the reason.
    pub preview: Option<String>,
    /// What would be set, if nvoc got as far as a plan.
    pub targets: Option<Vec<Setting>>,
    pub written: Written,
    /// Also in `reason`. Set if closing the driver connection failed as well.
    pub unclosed: Option<String>,
}

impl From<String> for GroupError {
    fn from(reason: String) -> Self {
        Self {
            reason,
            preview: None,
            targets: None,
            written: Written::No,
            unclosed: None,
        }
    }
}

impl std::fmt::Display for GroupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(preview) = &self.preview {
            write!(f, "{preview}\nwrite unavailable: ")?;
        }
        f.write_str(&self.reason)
    }
}

impl Plan {
    pub(crate) fn settings(&self) -> Vec<Setting> {
        self.targets.iter().map(Patch::setting).collect()
    }

    pub(in crate::rm) fn needs_write(&self, snapshot: &Snapshot) -> bool {
        self.image != snapshot.raw_control()
    }

    pub(in crate::rm) fn verify_reset(&self, snapshot: &Snapshot) -> Result<(), String> {
        let now = snapshot.live_plan(Request::Reset)?.writable()?;
        if now.needs_write(snapshot) || now.targets != self.targets {
            return Err("experimental offsets changed after ordinary reset".into());
        }
        Ok(())
    }

    pub(in crate::rm) fn writable(self) -> Result<Self, String> {
        if let Some(reason) = self.blocker {
            Err(reason)
        } else {
            Ok(self)
        }
    }
}

impl Snapshot {
    fn voltage_support(&self) -> VoltageSupport {
        // Model evidence and the wire layout are independent requirements.
        // Never try another rail if the driver rejects this one.
        let expected_layout = self.profile == ControlLayout::V35
            && self.domain_mask == 0x1ff
            && self
                .domains
                .iter()
                .map(|d| d.id)
                .eq([0, 1, 4, 2, 20, 19, 21, 6, 3].map(Some));
        VoltageSupport([msvdd_field(self.pci_id).is_some() && expected_layout; 2])
    }

    /// The limits of a voltage request. None if this card blocks one.
    pub(crate) fn msvdd_range_mv(&self) -> Option<(i32, i32)> {
        (self.voltage_support().0 == [true; 2]).then_some(MSVDD_RANGE_MV)
    }

    pub(in crate::rm) fn live_plan(&self, request: Request) -> Result<Plan, String> {
        let mapped = msvdd_field(self.pci_id).is_some();
        let mut plan = self.plan(request, self.voltage_support())?;
        if let Some(message) = &mut plan.blocker {
            match self.pci_id {
                Some(_) if mapped => message.push_str(" (unexpected domain layout)"),
                Some(id) => {
                    message.push_str(&format!(" (PCI {:04x}:{:04x})", id & 0xffff, id >> 16));
                    if id & 0xffff == 0x10de {
                        message.push_str(
                            "\nknow the correct MSVDD rail? report it at nvoc github issues",
                        );
                    }
                }
                None => message.push_str(" (PCI device ID unavailable)"),
            }
        }
        Ok(plan)
    }

    /// Whether the card does not have the requested values.
    pub(in crate::rm) fn differs(&self, request: Request) -> bool {
        self.live_plan(request)
            .is_ok_and(|plan| plan.needs_write(self))
    }

    /// The values of `request` that move to the safe side: a lower frequency offset or a
    /// higher voltage offset.
    fn safer(&self, request: Request) -> Option<Request> {
        let Request::Set {
            xbar_mhz,
            sys_mhz,
            xbar_mv,
            sys_mv,
        } = request
        else {
            return None;
        };
        let now = |id| self.domains.iter().find(|d| d.id == Some(id))?.offsets;
        let raw = |value: &i32| i64::from(*value) * 1000;
        let lower = |mhz: Option<i32>, now: Option<Offsets>| {
            mhz.filter(|v| now.is_some_and(|now| raw(v) < now.frequency_khz.into()))
        };
        let higher = |mv: Option<i32>, now: Option<Offsets>| {
            let now = now.and_then(|now| now.msvdd_request_uv);
            mv.filter(|v| now.is_some_and(|now| raw(v) > now.into()))
        };
        let (xbar, sys) = (now(1), now(2));
        let values = [
            lower(xbar_mhz, xbar),
            lower(sys_mhz, sys),
            higher(xbar_mv, xbar),
            higher(sys_mv, sys),
        ];
        let [xbar_mhz, sys_mhz, xbar_mv, sys_mv] = values;
        values.iter().any(Option::is_some).then_some(Request::Set {
            xbar_mhz,
            sys_mhz,
            xbar_mv,
            sys_mv,
        })
    }

    pub(in crate::rm) fn plan(
        &self,
        request: Request,
        support: VoltageSupport,
    ) -> Result<Plan, String> {
        let mut plan = Plan {
            image: self
                .raw_control()
                .try_into()
                .map_err(|_| "invalid control size")?,
            targets: vec![],
            pending: vec![],
            safer: self.safer(request),
            report: vec![],
            preview: vec![],
            blocker: None,
        };

        let mut read_only = Vec::new();
        for ((id, name), qualified) in [(1, "xbar"), (2, "sys")].into_iter().zip(support.0) {
            let (freq, voltage) = match request {
                Request::Reset => (Some(0), qualified.then_some(0)),
                Request::Set {
                    xbar_mhz,
                    sys_mhz,
                    xbar_mv,
                    sys_mv,
                } => {
                    if id == 1 {
                        (xbar_mhz, xbar_mv)
                    } else {
                        (sys_mhz, sys_mv)
                    }
                }
            };
            if freq.is_none() && voltage.is_none() {
                continue;
            }
            let Some(domain) = self.domains.iter().find(|d| d.id == Some(id)) else {
                if matches!(request, Request::Reset) {
                    continue;
                }
                return Err(format!("{} domain is missing", name.to_uppercase()));
            };
            let current = domain
                .offsets
                .as_ref()
                .ok_or("offset encoding unavailable")?;
            let base = CONTROL_HEADER + domain.slot as usize * CONTROL_STRIDE;
            if matches!(request, Request::Reset)
                && !qualified
                && current.msvdd_request_uv != Some(0)
            {
                let skipped = format!("{name} msvdd offset: unchanged (read-only)");
                plan.preview.push(skipped.clone());
                plan.report.push(skipped);
            }
            for (field, value) in [(Field::Frequency, freq), (Field::Msvdd, voltage)] {
                let Some(value) = value else { continue };
                let (label, unit, old, (min, max), source) = match field {
                    Field::Frequency => (
                        name.to_owned(),
                        "MHz",
                        Some(current.frequency_khz),
                        domain.offset_range_mhz.ok_or("driver range unavailable")?,
                        "driver range",
                    ),
                    Field::Msvdd => (
                        format!("{name} msvdd"),
                        "mV",
                        current.msvdd_request_uv,
                        MSVDD_RANGE_MV,
                        "nvoc policy",
                    ),
                };
                let raw = value
                    .checked_mul(1000)
                    .ok_or_else(|| format!("{label} conversion overflows i32"))?;
                if !(min..=max).contains(&value) {
                    return Err(format!(
                        "{label} offset: {value:+}{unit} outside {source} {min:+}..{max:+}{unit}"
                    ));
                }
                let at = match field {
                    Field::Frequency => base + 12,
                    Field::Msvdd if !qualified => {
                        read_only.push(name);
                        continue;
                    }
                    Field::Msvdd => {
                        base + msvdd_field(self.pci_id).ok_or("missing voltage mapping")?
                    }
                };
                let old = old.ok_or("missing voltage mapping")?;
                let action = if old == raw {
                    "no change"
                } else {
                    "change needed"
                };
                let line = format!("{label} offset: {value:+}{unit}");
                plan.preview.push(format!("{line} (dry run)\n{label}: configured {:+}{unit}, {source} {min:+}..{max:+}{unit} ({action})", f64::from(old)/1000.0));
                plan.report.push(line);
                let patch = Patch { id, at, raw, field };
                if old != raw {
                    plan.pending.push(patch.setting());
                }
                plan.targets.push(patch);
                plan.image[at..at + 4].copy_from_slice(&raw.to_le_bytes());
            }
        }
        if !read_only.is_empty() {
            plan.blocker = Some(format!(
                "{} msvdd offset is read-only for this device",
                read_only.join("/")
            ));
            return Ok(plan);
        }
        if plan.targets.is_empty() {
            return Err("no supported clock domains".into());
        }
        // Decode the result afresh and restore only authorized bytes in a
        // comparison copy. A change to any neighboring field is fatal.
        let (mask, mut domains) = decode_info(self.raw_info()).map_err(|e| e.to_string())?;
        decode_control_for(mask, &mut domains, &plan.image, self.pci_id)
            .map_err(|e| e.to_string())?;
        let mut check = plan.image;
        for &Patch { at, raw, id, field } in &plan.targets {
            let actual = domains
                .iter()
                .find(|d| d.id == Some(id))
                .and_then(|d| d.offsets.as_ref())
                .ok_or("missing planned domain")?;
            let value = if field == Field::Frequency {
                actual.frequency_khz
            } else {
                actual.msvdd_request_uv.ok_or("missing voltage mapping")?
            };
            if value != raw {
                return Err("incorrect planned offset".into());
            }
            check[at..at + 4].copy_from_slice(&self.raw_control()[at..at + 4]);
        }
        if check != self.raw_control() {
            return Err("unrequested control bytes changed".into());
        }
        Ok(plan)
    }
}
