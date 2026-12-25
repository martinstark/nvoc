//! Read-only planning. No journal, observer or SET entry point.
use super::{
    clock_domains::direct::{GroupError, Request},
    held::{read_live, LiveObservation},
    Selected,
};
use crate::gpu::outcome::Setting;

#[derive(Debug)]
pub(crate) struct Preview {
    /// One for each target of an apply. A reset can have more.
    pub lines: Vec<String>,
    pub summary: String,
    pub targets: Vec<Setting>,
    /// What to write before a clock lock.
    pub lowered: Option<Request>,
}

impl Preview {
    pub(crate) fn text(&self) -> String {
        let summary = std::iter::once(&self.summary);
        let lines: Vec<&str> = self.lines.iter().chain(summary).map(|l| &**l).collect();
        lines.join("\n")
    }
}

/// Whether the group no longer has the requested values. `false` if it cannot be read.
pub(crate) fn changed(device: Selected<'_>, written: Request) -> bool {
    read_live(device).is_ok_and(|observation| observation.snapshot.differs(written))
}

pub(crate) fn offsets(device: Selected<'_>, requested: Request) -> Result<Preview, GroupError> {
    let observation = read_live(device).map_err(|error| error.to_string())?;
    let plan = observation.snapshot.live_plan(requested)?;
    describe(
        &observation,
        plan,
        || {
            super::held::setter::live::assess(
                observation.snapshot.profile,
                &observation.driver,
                device,
            )?;
            Ok(())
        },
        || device.tuning().map(|_| ()),
    )
}

pub(super) fn describe(
    observation: &LiveObservation,
    plan: super::clock_domains::direct::Plan,
    check_set: impl FnOnce() -> Result<(), String>,
    check_tuning: impl FnOnce() -> Result<(), String>,
) -> Result<Preview, GroupError> {
    let needs_write = plan.needs_write(&observation.snapshot);
    let targets = plan.settings();
    let mut preview = Preview {
        lines: plan.preview,
        summary: format!(
            "layout {:?}, driver {}",
            observation.snapshot.profile, observation.driver
        ),
        targets,
        lowered: plan.lowered,
    };
    let result = match plan.blocker {
        Some(reason) => Err(reason),
        None if needs_write => check_set(),
        None => Ok(()),
    };
    if let Err(reason) = result.and_then(|_| check_tuning()) {
        return Err(GroupError {
            preview: Some(preview.text()),
            targets: Some(preview.targets),
            ..reason.into()
        });
    }
    preview.summary += if needs_write {
        "\nexperimental: SET implementation recognized, write access untested"
    } else {
        "\nexperimental: no write needed"
    };
    Ok(preview)
}

pub(crate) fn verify_reset(
    device: Selected<'_>,
    expected: &super::clock_domains::direct::Plan,
) -> Result<(), String> {
    let observation = read_live(device).map_err(|e| e.to_string())?;
    expected.verify_reset(&observation.snapshot)
}
