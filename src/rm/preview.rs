//! Read-only planning. No journal, observer or SET entry point.
use super::{
    clock_domains::direct::Request,
    held::{read_live, LiveObservation},
    Selected,
};

pub(crate) fn offsets(device: Selected<'_>, requested: Request) -> Result<String, String> {
    let observation = read_live(device).map_err(|error| error.to_string())?;
    let plan = observation.snapshot.live_plan(requested)?;
    describe(&observation, plan, || {
        super::held::setter::live::assess(
            observation.snapshot.profile,
            &observation.driver,
            device,
        )?;
        device.tuning()?;
        Ok(())
    })
}

pub(super) fn describe(
    observation: &LiveObservation,
    plan: super::clock_domains::direct::Plan,
    check_write: impl FnOnce() -> Result<(), String>,
) -> Result<String, String> {
    let mut lines = plan.preview;
    lines.push(format!(
        "layout {:?}, driver {}",
        observation.snapshot.profile, observation.driver
    ));
    let result = match plan.blocker {
        Some(reason) => Err(reason),
        None => check_write(),
    };
    match result {
        Err(reason) => Err(format!("{}\nwrite unavailable: {reason}", lines.join("\n"))),
        Ok(()) => {
            lines.push("experimental: SET implementation recognized, write access untested".into());
            Ok(lines.join("\n"))
        }
    }
}

pub(crate) fn verify_reset(
    device: Selected<'_>,
    expected: &super::clock_domains::direct::Plan,
) -> Result<(), String> {
    let observation = read_live(device).map_err(|e| e.to_string())?;
    expected.verify_reset(&observation.snapshot)
}
