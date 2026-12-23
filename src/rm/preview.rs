//! Read-only planning. No journal, observer or SET entry point.
use super::{
    clock_domains::direct::Request,
    held::{read_live, LiveObservation},
    Selected,
};

pub(crate) fn offsets(device: Selected<'_>, requested: Request) -> Result<String, String> {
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
) -> Result<String, String> {
    let needs_write = plan.needs_write(&observation.snapshot);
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
    result
        .and_then(|_| check_tuning())
        .map_err(|reason| format!("{}\nwrite unavailable: {reason}", lines.join("\n")))?;
    lines.push(if needs_write {
        "experimental: SET implementation recognized, write access untested".into()
    } else {
        "experimental: no write needed".into()
    });
    Ok(lines.join("\n"))
}

pub(crate) fn verify_reset(
    device: Selected<'_>,
    expected: &super::clock_domains::direct::Plan,
) -> Result<(), String> {
    let observation = read_live(device).map_err(|e| e.to_string())?;
    expected.verify_reset(&observation.snapshot)
}
