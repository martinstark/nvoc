//! Turn a curve edit into per-point changes. Requested clocks are base plus offset.
use super::{Curve, Point, Reading};
use crate::{
    cli::curve::{Edit, Selector},
    gpu::domain::kilo,
};
use std::ops::RangeInclusive;

/// Voltage and requested clock are missing when the driver's clocks could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Change {
    pub index: u16,
    pub voltage_uv: Option<u32>,
    pub from_khz: i32,
    pub to_khz: i32,
    pub requested_khz: Option<i64>,
}

/// The driver is expected to raise every point above the anchor to its clock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Flatten {
    pub anchor: usize,
    pub name: String,
    pub requested_khz: i64,
}

#[derive(Debug, Default)]
pub(crate) struct Plan {
    /// Points whose stored offset differs from the request.
    pub changes: Vec<Change>,
    pub flatten: Option<Flatten>,
    pub highest_khz: Option<i64>,
    pub warnings: Vec<String>,
}

pub(crate) fn plan_edit(reading: &Reading, edit: &Edit) -> Result<Plan, String> {
    match (&reading.curve, edit) {
        (Ok(curve), _) => plan(curve, edit),
        (Err(error), Edit::Reset) => Ok(Plan {
            changes: (0..)
                .zip(&reading.table.offsets_khz)
                .filter(|(_, &from_khz)| from_khz != 0)
                .map(|(index, &from_khz)| Change {
                    index,
                    voltage_uv: None,
                    from_khz,
                    to_khz: 0,
                    requested_khz: None,
                })
                .collect(),
            warnings: vec![format!("clocks could not be read: {error}")],
            ..Plan::default()
        }),
        (Err(error), Edit::Change { .. }) => Err(error.to_string()),
    }
}

fn plan(curve: &Curve, edit: &Edit) -> Result<Plan, String> {
    let points = &curve.points;
    let (offsets, anchor) = match edit {
        Edit::Reset => (vec![0; points.len()], None),
        Edit::Change { sets, flatten } => {
            let anchor = flatten
                .map(|at| resolve(points, at))
                .transpose()?
                .map(|range| *range.start());
            let mut offsets = apply_sets(curve, sets, anchor)?;
            if let Some(anchor) = anchor {
                flatten_above(curve, &mut offsets, anchor)?;
            }
            (offsets, anchor)
        }
    };
    let requested: Vec<i64> = points
        .iter()
        .zip(&offsets)
        .map(|(point, &offset)| request(point, offset))
        .collect();
    let mut changes = Vec::new();
    for (point, (&to_khz, &requested_khz)) in points.iter().zip(offsets.iter().zip(&requested)) {
        if point.offset_khz == to_khz {
            continue;
        }
        if requested_khz <= 0 {
            return Err(format!(
                "{} would request {}MHz (base {}MHz, offset {:+}MHz)",
                name(point),
                kilo(requested_khz),
                kilo(point.base_khz),
                kilo(to_khz)
            ));
        }
        changes.push(Change {
            index: point.index,
            voltage_uv: Some(point.voltage_uv),
            from_khz: point.offset_khz,
            to_khz,
            requested_khz: Some(requested_khz),
        });
    }
    Ok(Plan {
        changes,
        flatten: anchor.map(|anchor| Flatten {
            anchor,
            name: name(&points[anchor]),
            requested_khz: requested[anchor],
        }),
        highest_khz: requested.iter().copied().max(),
        warnings: warnings(points, &requested, anchor),
    })
}

fn request(point: &Point, offset_khz: i32) -> i64 {
    i64::from(point.base_khz) + i64::from(offset_khz)
}

pub(in crate::rm) fn name(point: &Point) -> String {
    format!("point {} ({}mV)", point.index, kilo(point.voltage_uv))
}

fn resolve(points: &[Point], selector: Selector) -> Result<RangeInclusive<usize>, String> {
    let (lo_uv, hi_uv) = match selector {
        Selector::Points(lo, hi) => {
            let last = points.len() - 1;
            if usize::from(hi) > last {
                return Err(format!(
                    "{selector} not found, this GPU has points 0-{last}"
                ));
            }
            return Ok(lo.into()..=hi.into());
        }
        Selector::Millivolts { lo_uv, hi_uv } => (lo_uv, hi_uv),
    };
    let start = points.partition_point(|p| p.voltage_uv < lo_uv);
    let end = points.partition_point(|p| p.voltage_uv <= hi_uv);
    if start < end {
        return Ok(start..=end - 1);
    }
    let near: Vec<String> = [start.checked_sub(1), Some(start)]
        .into_iter()
        .flatten()
        .filter_map(|i| points.get(i))
        .map(name)
        .collect();
    Err(format!(
        "no point at {selector}, nearest: {}",
        near.join(" and ")
    ))
}

fn apply_sets(
    curve: &Curve,
    sets: &[(Selector, i32)],
    anchor: Option<usize>,
) -> Result<Vec<i32>, String> {
    let (min, max) = curve.range_mhz;
    let mut new = vec![None; curve.points.len()];
    for &(selector, khz) in sets {
        if !(min * 1000..=max * 1000).contains(&khz) {
            return Err(format!(
                "{selector}: {:+}MHz is outside the driver range {min:+}..{max:+}MHz",
                kilo(khz)
            ));
        }
        for index in resolve(&curve.points, selector)? {
            let point = &curve.points[index];
            if anchor.is_some_and(|anchor| index > anchor) {
                return Err(format!(
                    "{} is above the flatten point, which sets it already",
                    name(point)
                ));
            }
            if new[index].replace(khz).is_some() {
                return Err(format!("{} is selected more than once", name(point)));
            }
        }
    }
    Ok(new
        .iter()
        .zip(&curve.points)
        .map(|(new, point)| new.unwrap_or(point.offset_khz))
        .collect())
}

/// Every point above the anchor gets the range minimum and relies on the driver to
/// raise it to the anchor, so the anchor must be the highest request.
fn flatten_above(curve: &Curve, offsets: &mut [i32], anchor: usize) -> Result<(), String> {
    let points = &curve.points;
    if anchor + 1 == points.len() {
        return Err(format!(
            "cannot flatten at {}, no point is above it",
            name(&points[anchor])
        ));
    }
    offsets[anchor + 1..].fill(curve.range_mhz.0 * 1000);
    let limit = request(&points[anchor], offsets[anchor]);
    for (index, point) in points.iter().enumerate() {
        let requested = request(point, offsets[index]);
        if requested > limit {
            let at_minimum = if index > anchor {
                " even at the minimum offset"
            } else {
                ""
            };
            return Err(format!(
                "cannot flatten at {}: it requests {}MHz, but {} requests {}MHz{at_minimum}",
                name(&points[anchor]),
                kilo(limit),
                name(point),
                kilo(requested),
            ));
        }
    }
    Ok(())
}

/// For each point, whether it requests less than an earlier one.
fn falling(requested: impl Iterator<Item = i64>) -> impl Iterator<Item = bool> {
    requested.scan(i64::MIN, |highest, requested| {
        let lower = requested < *highest;
        *highest = requested.max(*highest);
        Some(lower)
    })
}

fn warnings(points: &[Point], requested: &[i64], anchor: Option<usize>) -> Vec<String> {
    let mut warnings = Vec::new();
    let before = || points.iter().map(|p| request(p, p.offset_khz));
    // Points that were already below an earlier one are not news.
    let lower: Vec<&Point> = points
        .iter()
        .zip(falling(before()).zip(falling(requested.iter().copied())))
        .take(anchor.map_or(points.len(), |anchor| anchor + 1))
        .filter(|(_, (before, after))| !before && *after)
        .map(|(point, _)| point)
        .collect();
    if let [first, rest @ ..] = &lower[..] {
        let more = match rest.len() {
            0 => String::new(),
            n => format!(" and {n} more"),
        };
        warnings.push(format!(
            "{}{more} requested below an earlier point, the driver may raise them",
            name(first)
        ));
    }
    let after = requested.iter().copied().max();
    if let Some((before, after)) = before()
        .max()
        .zip(after)
        .filter(|(before, after)| after > before)
    {
        warnings.push(format!(
            "highest requested clock rises from {}MHz to {}MHz",
            kilo(before),
            kilo(after)
        ));
    }
    warnings
}

#[cfg(test)]
mod tests;
