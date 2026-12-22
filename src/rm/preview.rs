//! Read-only planning. No journal, observer or SET entry point.
use super::{
    clock_domains::direct::Request,
    held::{read_live, LiveObservation},
    Selected,
};

pub(crate) fn offsets(device: Selected<'_>, requested: Request) -> Result<String, String> {
    let observation = read_live(device).map_err(|error| error.to_string())?;
    let plan = observation.snapshot.live_plan(requested)?;
    let blocked = plan.blocker.is_some();
    let description = describe(&observation, plan);
    if blocked {
        return Ok(description);
    }
    let status = match super::held::setter::live::assess(
        observation.snapshot.profile,
        &observation.driver,
        device,
    ) {
        Ok(_) => match device.tuning() {
            Ok(_) => "SET implementation recognized, write access untested".into(),
            Err(reason) => format!("write unavailable: {reason}"),
        },
        Err(reason) => format!("write unavailable: {reason}"),
    };
    Ok(format!("{description}\nexperimental: {status}"))
}

pub(super) fn describe(
    observation: &LiveObservation,
    plan: super::clock_domains::direct::Plan,
) -> String {
    let snapshot = &observation.snapshot;

    let mut lines = plan.preview;

    lines.push(format!(
        "layout {:?}, driver {}",
        snapshot.profile, observation.driver
    ));
    if let Some(reason) = plan.blocker {
        lines.push(format!("write unavailable: {reason}"));
    }
    lines.join("\n")
}

pub(crate) fn verify_reset(
    device: Selected<'_>,
    expected: &super::clock_domains::direct::Plan,
) -> Result<(), String> {
    let observation = read_live(device).map_err(|e| e.to_string())?;
    expected.verify_reset(&observation.snapshot)
}
