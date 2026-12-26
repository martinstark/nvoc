//! `src/tests/curve.rs` tests the commands that use this.
use super::*;
use crate::rm::{Curve as Points, Point};

/// A readable table of (base MHz, offset MHz) points at 450, 460, ... mV.
fn clocked(points: &[(u32, i32)]) -> Result<Reading, RmError> {
    let khz: Vec<i32> = points.iter().map(|p| p.1 * 1000).collect();
    let points = (0..).zip(points).map(|(i, &(base, offset))| Point {
        index: i as u16,
        voltage_uv: 450_000 + i * 10_000,
        reported_khz: base.saturating_add_signed(offset) * 1000,
        base_khz: base * 1000,
        offset_khz: offset * 1000,
    });
    let points = Points {
        points: points.collect(),
        range_mhz: (-1000, 1000),
    };
    Ok(Reading::fixture(Ok(points), &khz))
}

/// A table without clocks. Those only matter for the low-point exemption.
fn table(offsets_mhz: &[i32]) -> Result<Reading, RmError> {
    let khz: Vec<i32> = offsets_mhz.iter().map(|mhz| mhz * 1000).collect();
    let error = RmError::SessionInvalidated { reason: "none" };
    Ok(Reading::fixture(Err(error), &khz))
}

fn failed(status: u32) -> Result<Reading, RmError> {
    Err(RmError::ControlFailed {
        command: 0x2080_902c,
        status,
    })
}

fn params(args: &str) -> OverclockParams {
    let args = ["nvoc"].into_iter().chain(args.split_whitespace());
    match crate::cli::Config::try_from_iter(args).unwrap().operation {
        crate::cli::Operation::Overclock(params) => params,
        _ => panic!("not an overclock"),
    }
}

fn curve(reading: Result<Reading, RmError>, graphics: Option<i32>) -> Curve {
    Curve::new(reading, true, || graphics)
}

#[test]
fn tables_and_errors_become_states() {
    use State::*;
    let unknown = || {
        Unknown(
            "RM control 0x2080902c failed: status=0x1f".into(),
            ErrorKind::Driver,
        )
    };
    // The last column is the offset in MHz that is really active.
    for (reading, graphics, expected, active) in [
        (table(&[0, 0]), Some(856), Cleared, Some(0)),
        (table(&[0, 0]), Some(-16), Cleared, Some(0)),
        (table(&[0, 0]), Some(16), Cleared, Some(0)),
        (table(&[0, 0]), Some(15), Explained, Some(0)),
        (table(&[0, 0]), Some(-15), Explained, Some(0)),
        (table(&[0, 0]), Some(0), Explained, Some(0)),
        (table(&[0, 0]), None, OffsetUnread, Some(0)),
        (clocked(&[(300, 0), (600, 0)]), None, OffsetUnread, Some(0)),
        (clocked(&[(300, 0), (600, 0)]), Some(0), Explained, Some(0)),
        (
            clocked(&[(300, 856), (600, 856)]),
            Some(856),
            Explained,
            Some(856),
        ),
        (
            clocked(&[(300, 0), (499, 0), (600, 856)]),
            Some(856),
            LowZeros(460_000),
            Some(856),
        ),
        (
            clocked(&[(300, 0), (400, 856), (600, 856)]),
            None,
            LowZeros(450_000),
            Some(856),
        ),
        (
            clocked(&[(300, 0), (500, 0), (600, 856)]),
            Some(856),
            Edited,
            Some(856),
        ),
        (table(&[0, 1]), Some(856), Edited, Some(1)),
        (table(&[856, 856]), Some(856), Explained, Some(856)),
        (table(&[856, 856]), None, OffsetUnread, Some(856)),
        (
            clocked(&[(300, 856), (600, 856)]),
            None,
            OffsetUnread,
            Some(856),
        ),
        (table(&[856, 856]), Some(0), Edited, Some(856)),
        (table(&[856, -1000]), Some(856), Edited, Some(856)),
        (table(&[856, -1000]), None, Edited, Some(856)),
        (table(&[-1000, -5]), Some(856), Edited, Some(-5)),
        (failed(0x56), Some(7), Unsupported, Some(7)),
        (failed(0x56), None, Unsupported, None),
        (failed(0x1f), Some(7), unknown(), Some(7)),
        (failed(0x1f), None, unknown(), None),
    ] {
        let curve = curve(reading, graphics);
        assert_eq!(curve.state, expected);
        assert_eq!(curve.active_khz(), active.map(|mhz| mhz * 1000));
    }
}

#[test]
fn nvml_is_only_asked_if_the_curve_is_not_enough() {
    for (reading, always) in [(failed(0x56), false), (failed(0x1f), false)] {
        let curve = Curve::new(reading, always, || panic!("asked NVML"));
        assert_eq!(curve.active_khz(), None);
    }
    for args in ["-c 200,2860", "-p 100", "-c 200,2860 -p 100"] {
        let curve = Curve::for_apply(&params(args), |_| panic!("read"));
        assert_eq!(curve.state, State::Unsupported);
    }
    for (args, always) in [
        ("-o 0", false),
        ("-c 1,2 -m 0", false),
        ("-c 1,2 -o 0", true),
    ] {
        Curve::for_apply(&params(args), |asked| {
            assert_eq!(asked, always, "{args}");
            curve(table(&[0]), None)
        });
    }
}

const ALL: [&str; 6] = ["-o 0", "-o 0 -m 5", "-o 5", "-o 5 -m 5", "-m 0", "-m 5"];

fn in_state(state: State) -> Curve {
    Curve {
        state,
        ..curve(table(&[0]), None)
    }
}

#[test]
fn edited_and_cleared_curves_refuse_what_would_overwrite_them() {
    let ok = Ok(None);
    let refuse = |memory, reason| Err(Refusal { memory, reason });
    let (offset, memory) = (refuse(false, OFFSET_REFUSED), refuse(true, MEMORY_REFUSED));
    let cleared = refuse(true, CLEARED_REFUSED);
    for (state, expected) in [
        (
            State::Edited,
            [&ok, &ok, &offset, &memory, &memory, &memory],
        ),
        (State::Cleared, [&ok, &ok, &ok, &ok, &cleared, &cleared]),
        (State::Explained, [&ok; 6]),
        (State::Unsupported, [&ok; 6]),
    ] {
        let curve = in_state(state);
        for (args, expected) in ALL.into_iter().zip(expected) {
            assert_eq!(&check(&params(args), &curve), expected, "{args}");
        }
    }
    for reason in [OFFSET_REFUSED, MEMORY_REFUSED, CLEARED_REFUSED] {
        assert!(reason.starts_with("nothing applied, "));
    }
}

#[test]
fn uncertain_tables_warn_and_go_ahead() {
    let low = "points up to 790mV store 0 and may be overwritten";
    let unread =
        "the NVML graphics offset could not be read, and -m may bring it back on every point";
    let unknown = "curve offsets could not be checked: bad";
    let state = State::Unknown("bad".into(), ErrorKind::Driver);
    for (state, text, warned) in [
        (State::LowZeros(790_000), low, &ALL[2..]),
        (State::OffsetUnread, unread, &ALL[4..]),
        (state, unknown, &ALL),
    ] {
        let curve = in_state(state);
        for args in ALL {
            let expected = warned.contains(&args).then(|| text.to_owned());
            assert_eq!(check(&params(args), &curve), Ok(expected), "{args}");
        }
    }
}

#[test]
fn only_a_positive_or_unknown_offset_needs_the_lock() {
    // (curve, NVML offset, whether the core offset step failed)
    let needed = |reading, graphics, offset_failed| {
        let curve = curve(reading, graphics);
        [false, true].map(|experimental| lock_needed(&curve, offset_failed, experimental))
    };
    let both = |text: &str| [Some(text.to_owned()), Some(text.to_owned())];
    for offset_failed in [false, true] {
        for graphics in [None, Some(0), Some(856)] {
            for (offsets, reason) in [
                (&[0, 0][..], None),
                (&[-30, -5], None),
                (
                    &[-5, 30],
                    Some("not released, a curve point still stores +30MHz"),
                ),
            ] {
                let expected = reason.map_or([None, None], both);
                assert_eq!(needed(table(offsets), graphics, offset_failed), expected);
            }
        }
        for status in [0x56, 0x1f] {
            for graphics in [0, -5] {
                let [plain, experimental] = needed(failed(status), Some(graphics), offset_failed);
                assert_eq!(plain, None);
                // Then NVML says nothing about the points.
                let kept = status == 0x1f && offset_failed;
                assert_eq!(experimental.is_some(), kept, "{experimental:?}");
            }
            let reason = "not released, the graphics offset is still +856MHz";
            assert_eq!(
                needed(failed(status), Some(856), offset_failed),
                both(reason)
            );
        }
    }
    let reason = "not released, the graphics offset was not cleared and could not be read. \
        As a last resort, `sudo nvidia-smi -rgc` releases the lock with the offset possibly \
        still raised";
    assert_eq!(needed(failed(0x56), None, false), [None, None]);
    assert_eq!(needed(failed(0x56), None, true), both(reason));
    assert_eq!(needed(failed(0x1f), None, true), both(reason));
    let [plain, experimental] = needed(failed(0x1f), None, false);
    assert_eq!(plain, None);
    assert!(experimental
        .unwrap()
        .contains("plain `sudo nvoc reset` releases the lock"));
}
