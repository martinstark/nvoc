//! Read-only planning. No journal, observer or SET entry point.
use super::{
    clock_domains::direct::{GroupError, Request},
    held::{read_live, LiveObservation},
    Selected,
};
use crate::gpu::outcome::Setting;

#[derive(Debug)]
pub(crate) struct Preview {
    pub text: String,
    pub targets: Vec<Setting>,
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
    let mut lines = plan.preview;
    lines.push(format!(
        "layout {:?}, driver {}",
        observation.snapshot.profile, observation.driver
    ));
    let result = match plan.blocker {
        Some(reason) => Err(reason),
        None if needs_write => check_set(),
        None => Ok(()),
    };
    if let Err(reason) = result.and_then(|_| check_tuning()) {
        return Err(GroupError {
            preview: Some(lines.join("\n")),
            targets: Some(targets),
            ..reason.into()
        });
    }
    lines.push(if needs_write {
        "experimental: SET implementation recognized, write access untested".into()
    } else {
        "experimental: no write needed".into()
    });
    Ok(Preview {
        text: lines.join("\n"),
        targets,
    })
}

pub(crate) fn verify_reset(
    device: Selected<'_>,
    expected: &super::clock_domains::direct::Plan,
) -> Result<(), String> {
    let observation = read_live(device).map_err(|e| e.to_string())?;
    expected.verify_reset(&observation.snapshot)
}
