use super::*;

/// Ten points, 800 to 890mV. Base clocks are 1000 to 2800MHz in 200MHz steps.
fn curve(offset_khz: i32) -> Curve {
    let points = (0..10)
        .map(|i| Point {
            index: i,
            voltage_uv: 800_000 + u32::from(i) * 10_000,
            reported_khz: 1,
            base_khz: 1_000_000 + u32::from(i) * 200_000,
            offset_khz,
        })
        .collect();
    Curve {
        points,
        range_mhz: (-1000, 1000),
    }
}

fn mv(lo: u32, hi: u32) -> Selector {
    Selector::Millivolts {
        lo_uv: lo * 1000,
        hi_uv: hi * 1000,
    }
}

fn change(sets: &[(Selector, i32)], flatten: Option<Selector>) -> Edit {
    let sets = sets.iter().map(|&(s, mhz)| (s, mhz * 1000)).collect();
    Edit::Change { sets, flatten }
}

fn targets(plan: &Plan) -> Vec<(u16, i32)> {
    let mhz = |c: &Change| (c.index, c.to_khz / 1000);
    plan.changes.iter().map(mhz).collect()
}

fn error(curve: &Curve, edit: &Edit) -> String {
    plan(curve, edit).unwrap_err()
}

#[test]
fn sets_change_only_the_named_points() {
    let edit = change(&[(Selector::Points(1, 2), 30), (mv(845, 860), -15)], None);
    let plan = plan(&curve(0), &edit).unwrap();
    assert_eq!(targets(&plan), [(1, 30), (2, 30), (5, -15), (6, -15)]);
    assert_eq!(
        plan.changes[2],
        Change {
            index: 5,
            voltage_uv: Some(850_000),
            from_khz: 0,
            to_khz: -15_000,
            requested_khz: Some(1_985_000),
        }
    );
    assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
}

#[test]
fn reset_and_repeated_edits_only_list_real_changes() {
    assert_eq!(
        plan(&curve(856_000), &Edit::Reset).unwrap().changes.len(),
        10
    );
    let same = change(&[(Selector::Points(0, 9), 856)], None);
    for (offset, edit) in [(0, &Edit::Reset), (856_000, &same)] {
        let plan = plan(&curve(offset), edit).unwrap();
        assert!(plan.changes.is_empty() && plan.warnings.is_empty());
    }
}

#[test]
fn unknown_points_name_the_neighbours() {
    let one = |selector| error(&curve(0), &change(&[(selector, 0)], None));
    assert_eq!(
        one(mv(845, 845)),
        "no point at 845mV, nearest: point 4 (840mV) and point 5 (850mV)"
    );
    assert_eq!(
        one(mv(700, 700)),
        "no point at 700mV, nearest: point 0 (800mV)"
    );
    assert_eq!(
        one(mv(900, 950)),
        "no point at 900-950mV, nearest: point 9 (890mV)"
    );
    assert!(one(mv(841, 849)).contains("point 4 (840mV) and point 5 (850mV)"));
    assert_eq!(
        one(Selector::Points(9, 10)),
        "points 9-10 not found, this GPU has points 0-9"
    );
}

#[test]
fn overlaps_and_values_outside_the_range_are_refused() {
    let twice = change(&[(Selector::Points(1, 4), 5), (mv(840, 840), 5)], None);
    assert_eq!(
        error(&curve(0), &twice),
        "point 4 (840mV) is selected more than once"
    );
    for mhz in [-1000, 1000] {
        assert!(plan(&curve(0), &change(&[(Selector::Points(3, 3), mhz)], None)).is_ok());
    }
    for khz in [-1_000_001, 1_000_001, i32::MIN, i32::MAX] {
        let edit = Edit::Change {
            sets: vec![(Selector::Points(3, 3), khz)],
            flatten: None,
        };
        assert!(error(&curve(0), &edit).contains("outside the driver range -1000..+1000MHz"));
    }
}

#[test]
fn flatten_lowers_the_tail_and_keeps_the_anchor() {
    // Point 5 requests 2800MHz, the highest tail request is 2800 - 1000.
    let keep = plan(&curve(800_000), &change(&[], Some(mv(850, 850)))).unwrap();
    assert_eq!(
        targets(&keep),
        [(6, -1000), (7, -1000), (8, -1000), (9, -1000)]
    );
    assert!(keep.warnings.is_empty(), "the tail is not a warning");
    let point = Selector::Points(6, 6);
    let lowered = plan(&curve(800_000), &change(&[(point, 700)], Some(point))).unwrap();
    assert_eq!(
        targets(&lowered),
        [(6, 700), (7, -1000), (8, -1000), (9, -1000)]
    );
    assert_eq!(lowered.changes[0].requested_khz, Some(2_900_000));
    assert!(lowered.warnings.is_empty());
    let expected = Flatten {
        anchor: 6,
        name: "point 6 (860mV)".into(),
        requested_khz: 2_900_000,
    };
    assert_eq!(lowered.flatten, Some(expected));
    assert_eq!(lowered.highest_khz, Some(2_900_000));
}

#[test]
fn flatten_refuses_an_anchor_that_is_not_the_highest_request() {
    let flatten = |sets: &[_], at| change(sets, Some(Selector::Points(at, at)));
    assert!(error(&curve(0), &flatten(&[], 9)).contains("no point is above it"));
    // Base 1600 at the anchor, 2800 - 1000 at the last point.
    assert_eq!(
        error(&curve(0), &flatten(&[], 3)),
        "cannot flatten at point 3 (830mV): it requests 1600MHz, \
         but point 9 (890mV) requests 1800MHz even at the minimum offset"
    );
    assert!(
        plan(&curve(0), &flatten(&[], 4)).is_ok(),
        "equal is allowed"
    );
    let earlier = flatten(&[(Selector::Points(5, 5), 500)], 6);
    assert_eq!(
        error(&curve(0), &earlier),
        "cannot flatten at point 6 (860mV): it requests 2200MHz, \
         but point 5 (850mV) requests 2500MHz"
    );
    for set in [Selector::Points(7, 7), Selector::Points(2, 7)] {
        assert!(error(&curve(0), &flatten(&[(set, 5)], 6))
            .contains("point 7 (870mV) is above the flatten point"));
    }
}

#[test]
fn falling_and_rising_requests_are_warnings() {
    let one = |at, mhz| change(&[(Selector::Points(at, at), mhz)], None);
    let equal = plan(&curve(0), &one(5, -200)).unwrap();
    assert!(equal.warnings.is_empty(), "{:?}", equal.warnings);
    assert_eq!(
        plan(&curve(0), &one(5, -201)).unwrap().warnings,
        ["point 5 (850mV) requested below an earlier point, the driver may raise them"]
    );
    assert_eq!(
        plan(&curve(0), &one(5, 500)).unwrap().warnings,
        ["point 6 (860mV) and 1 more requested below an earlier point, the driver may raise them"]
    );
    assert_eq!(
        plan(&curve(0), &one(9, 100)).unwrap().warnings,
        ["highest requested clock rises from 2800MHz to 2900MHz"]
    );
}

#[test]
fn a_flat_base_is_not_falling_and_old_drops_are_not_repeated() {
    let mut flat = curve(0);
    for point in &mut flat.points[..5] {
        point.base_khz = 1_000_000;
    }
    let last = change(&[(Selector::Points(9, 9), -5)], None);
    assert!(plan(&flat, &last).unwrap().warnings.is_empty());

    let mut flattened = curve(800_000);
    for point in &mut flattened.points[6..] {
        point.offset_khz = -1_000_000;
    }
    let one = |at, mhz| change(&[(Selector::Points(at, at), mhz)], None);
    for (at, mhz) in [(2, 790), (8, -999)] {
        let plan = plan(&flattened, &one(at, mhz)).unwrap();
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
    }
    assert_eq!(
        plan(&flattened, &one(4, 500)).unwrap().warnings,
        ["point 4 (840mV) requested below an earlier point, the driver may raise them"]
    );
}

#[test]
fn changed_points_must_request_a_positive_clock() {
    let edit = |khz| Edit::Change {
        sets: vec![(Selector::Points(0, 0), khz)],
        flatten: None,
    };
    let mut odd = curve(0);
    odd.points[0].base_khz = 900_000;
    for (khz, expected) in [
        (
            -1_000_000,
            "point 0 (800mV) would request -100MHz (base 900MHz, offset -1000MHz)",
        ),
        (
            -900_000,
            "point 0 (800mV) would request 0MHz (base 900MHz, offset -900MHz)",
        ),
    ] {
        assert_eq!(error(&odd, &edit(khz)), expected);
    }
    assert!(plan(&odd, &edit(-899_999)).is_ok());
    odd.points[0].offset_khz = -1_000_000;
    assert_eq!(targets(&plan(&odd, &Edit::Reset).unwrap()), [(0, 0)]);
    let other = change(&[(Selector::Points(9, 9), 5)], None);
    assert_eq!(targets(&plan(&odd, &other).unwrap()), [(9, 5)]);
}
