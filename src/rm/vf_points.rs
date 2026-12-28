//! GPC voltage/frequency points from an undocumented RM interface. Reads only.
//!
//! The layout was observed on one RTX 5090 with driver 620.85.02. Every field used
//! here is checked against the live replies, and an unexpected shape is refused.
//! INFO and CONTROL hold the stored offsets, STATUS holds the clocks.

use super::{
    client::Transport,
    clock_domains::{self, invalid, read_u32, require_size},
    device::{DeviceIdentity, MappedDevice},
    held::{self, with_held, Environment},
    RmError, Selected,
};
use crate::nvml::NvmlDevice;

pub(super) mod plan;

const GET_INFO: u32 = 0x2080_902a;
const GET_STATUS: u32 = 0x2080_902b;
const GET_CONTROL: u32 = 0x2080_902c;
const INFO_SIZE: usize = 0x324;
const STATUS_SIZE: usize = 0x1810;
pub(super) const CONTROL_SIZE: usize = 0x1014;
const POINTS: usize = 255;
pub(super) const MASK_END: usize = 0x24;
const INFO_STRIDE: usize = 3;
const STATUS_STRIDE: usize = 24;
pub(super) const CONTROL_STRIDE: usize = 16;
// STATUS has a word between its mask and entries that says whether base values are present.
const STATUS_ENTRIES: usize = MASK_END + 4;
pub(super) const GPC: u8 = 7;
const GPC_TYPE: [u8; 4] = [GPC, GPC, 0, 0];
/// Two clocks this close count as equal. Clock steps are 7.5 or 15MHz.
pub(super) const TOLERANCE_KHZ: i64 = 15_000;
/// Some boards may refuse offsets at points with a lower base than this.
const LOW_BASE_KHZ: u32 = 500_000;

const _: () = {
    // INFO ends with padding to a whole word.
    assert!(INFO_SIZE == (MASK_END + POINTS * INFO_STRIDE).next_multiple_of(4));
    assert!(STATUS_SIZE == STATUS_ENTRIES + POINTS * STATUS_STRIDE);
    assert!(CONTROL_SIZE == MASK_END + POINTS * CONTROL_STRIDE);
};

/// INFO and CONTROL as the driver returned them. Writes are compared against these bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Table {
    pub info: Vec<u8>,
    pub control: Vec<u8>,
    /// The stored offset of every GPC point. The NVML graphics offset is stored here too,
    /// in every point. kHz was confirmed for a positive value only.
    pub offsets_khz: Vec<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Point {
    pub index: u16,
    /// Nominal voltage of the point, not a measurement.
    pub voltage_uv: u32,
    /// The curve the driver currently reports, with offsets.
    pub reported_khz: u32,
    /// The same point without offsets.
    pub base_khz: u32,
    pub offset_khz: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Curve {
    pub points: Vec<Point>,
    /// GPC clock-domain range. The driver does not advertise one for points.
    pub range_mhz: (i32, i32),
}

impl Curve {
    /// The point from which edits made the reported curve flat, and its highest clock.
    /// Points that merely report close clocks store the same offset as their neighbours,
    /// or have base clocks that are just as close.
    pub(crate) fn flat_from(&self) -> Option<(&Point, u32)> {
        (0..self.points.len()).find_map(|at| {
            let (anchor, above) = self.points[at..].split_first()?;
            let close = |clock: fn(&Point) -> u32| {
                let clocks = || self.points[at..].iter().map(clock);
                let (low, high) = (clocks().min()?, clocks().max()?);
                Some(i64::from(high - low) <= TOLERANCE_KHZ)
            };
            let edited = above.iter().all(|p| p.offset_khz != anchor.offset_khz);
            let flat = close(|p| p.reported_khz)? && !close(|p| p.base_khz)?;
            let high = self.points[at..].iter().map(|p| p.reported_khz).max()?;
            (edited && flat).then_some((anchor, high))
        })
    }
}

/// Offsets stay usable when the clocks are not, so a reset does not need STATUS.
#[derive(Debug)]
pub(crate) struct Reading {
    pub(super) table: Table,
    /// The clock-domain control group, kept to notice side effects of a write.
    pub(super) domains: Option<Vec<u8>>,
    pub curve: Result<Curve, RmError>,
}

impl Reading {
    /// Whether `-o` alone accounts for the stored offsets.
    pub(crate) fn explained_by(&self, graphics_mhz: Option<i32>) -> bool {
        let pinned = |index: usize| {
            let curve = self.curve.as_ref();
            curve.is_ok_and(|curve| curve.points[index].base_khz < LOW_BASE_KHZ)
        };
        let offsets = self.table.offsets_khz.iter().enumerate();
        let mut offsets = offsets
            .filter(|&(index, &khz)| khz != 0 || !pinned(index))
            .map(|(_, &khz)| i64::from(khz));
        let Some(first) = offsets.next() else {
            return true;
        };
        let near = |mhz| (first - i64::from(mhz) * 1000).abs() <= TOLERANCE_KHZ;
        offsets.all(|khz| khz == first) && (first == 0 || graphics_mhz.is_none_or(near))
    }

    /// The highest voltage of a point that stores 0 while others do not. In an explained
    /// table those are the low points that `explained_by` ignored.
    pub(crate) fn zero_up_to_uv(&self) -> Option<u32> {
        if self.stored_khz() == (0, 0) {
            return None;
        }
        let points = &self.curve.as_ref().ok()?.points;
        let stored = points.iter().zip(&self.table.offsets_khz);
        stored
            .filter(|&(_, &khz)| khz == 0)
            .map(|(p, _)| p.voltage_uv)
            .max()
    }

    /// Every point stores 0, but NVML still reports an offset, as after `curve --reset`.
    pub(crate) fn cleared_under(&self, graphics_mhz: Option<i32>) -> bool {
        self.stored_khz() == (0, 0)
            && graphics_mhz.is_some_and(|mhz| i64::from(mhz).abs() * 1000 > TOLERANCE_KHZ)
    }

    pub(crate) fn offsets_khz(&self) -> &[i32] {
        &self.table.offsets_khz
    }

    /// The highest and lowest stored offsets. A table always has points.
    pub(crate) fn stored_khz(&self) -> (i32, i32) {
        let offsets = || self.table.offsets_khz.iter().copied();
        let ends = offsets().max().zip(offsets().min());
        ends.unwrap_or_default()
    }
}

pub(crate) fn read_curve(device: Selected<'_>) -> Result<Reading, RmError> {
    read_with(device, MappedDevice::open_selected)
}

/// For the ordinary commands, which do not own a verified NVML image.
pub(crate) fn read_curve_of(device: NvmlDevice) -> Result<Reading, RmError> {
    let mapped = MappedDevice::open(device)?;
    held::combine(read(&mapped), mapped.client.close())
}

/// The driver has no V/F point interface for this GPU, so no point can be set.
pub(crate) fn curve_unsupported(error: &RmError) -> bool {
    matches!(
        error,
        RmError::ControlFailed {
            command: GET_INFO | GET_CONTROL,
            status: held::NV_ERR_NOT_SUPPORTED,
        }
    )
}

fn read_with<T: Transport, E: Environment>(
    environment: E,
    open: impl FnOnce(DeviceIdentity) -> Result<MappedDevice<T>, RmError>,
) -> Result<Reading, RmError> {
    with_held(environment, open, |held| held.checked(read))
}

pub(super) fn read<T: Transport>(device: &MappedDevice<T>) -> Result<Reading, RmError> {
    let info = query(device, GET_INFO, vec![0; INFO_SIZE])?;
    let count = gpc_points(&info)?;
    let control = query(device, GET_CONTROL, seeded(&info, CONTROL_SIZE))?;
    let table = Table {
        offsets_khz: decode_offsets(&info, count, &control)?,
        info,
        control,
    };
    let (curve, domains) = match clock_domains::gpc_group(device) {
        Ok((range_mhz, control)) => (read_points(device, &table, range_mhz), Some(control)),
        Err(error) => (Err(error), None),
    };
    Ok(Reading {
        table,
        domains,
        curve,
    })
}

fn read_points<T: Transport>(
    device: &MappedDevice<T>,
    table: &Table,
    range_mhz: (i32, i32),
) -> Result<Curve, RmError> {
    let status = query(device, GET_STATUS, seeded(&table.info, STATUS_SIZE))?;
    Ok(Curve {
        points: decode_points(table, &status)?,
        range_mhz,
    })
}

fn seeded(info: &[u8], size: usize) -> Vec<u8> {
    let mut buffer = vec![0; size];
    buffer[4..MASK_END].copy_from_slice(&info[4..MASK_END]);
    buffer
}

fn query<T: Transport>(
    device: &MappedDevice<T>,
    command: u32,
    mut buffer: Vec<u8>,
) -> Result<Vec<u8>, RmError> {
    // SAFETY: the callers pair each GET command with its exact, initialized, pointer-free layout.
    unsafe {
        device
            .client
            .control(device.subdevice_handle, command, &mut buffer)
    }?;
    Ok(buffer)
}

fn check_header(command: u32, bytes: &[u8], size: usize) -> Result<(), RmError> {
    require_size(command, bytes, size)?;
    if read_u32(bytes, 0) != 0xff {
        return Err(invalid(command, "unsupported V/F point header"));
    }
    Ok(())
}

/// Length of the leading GPC bank. A GPC type anywhere after it means the bank was cut short.
fn gpc_points(info: &[u8]) -> Result<usize, RmError> {
    check_header(GET_INFO, info, INFO_SIZE)?;
    let mask = &info[4..MASK_END];
    let active: usize = mask.iter().map(|b| b.count_ones() as usize).sum();
    if active > POINTS || (0..active).any(|i| mask[i / 8] & (1 << (i % 8)) == 0) {
        return Err(invalid(GET_INFO, "V/F point mask is not contiguous"));
    }
    let entries = || info[MASK_END..].chunks_exact(INFO_STRIDE).take(POINTS);
    let count = entries()
        .take(active)
        .take_while(|entry| **entry == [GPC, GPC, 1])
        .count();
    if count == 0 || entries().skip(count).any(|e| e[..2].contains(&GPC)) {
        return Err(invalid(GET_INFO, "unsupported V/F point types"));
    }
    Ok(count)
}

/// CONTROL and STATUS must describe the points that INFO named.
fn check_reply(command: u32, bytes: &[u8], size: usize, info: &[u8]) -> Result<(), RmError> {
    check_header(command, bytes, size)?;
    if bytes[4..MASK_END] != info[4..MASK_END] {
        return Err(invalid(command, "V/F point mask differs from GET_INFO"));
    }
    Ok(())
}

fn decode_offsets(info: &[u8], count: usize, control: &[u8]) -> Result<Vec<i32>, RmError> {
    check_reply(GET_CONTROL, control, CONTROL_SIZE, info)?;
    control[MASK_END..]
        .chunks_exact(CONTROL_STRIDE)
        .take(count)
        .map(|entry| {
            if entry[..4] != GPC_TYPE {
                return Err(invalid(GET_CONTROL, "unsupported V/F point type"));
            }
            if entry[4..8].iter().chain(&entry[12..]).any(|&b| b != 0) {
                return Err(invalid(GET_CONTROL, "unsupported V/F offset mode or data"));
            }
            Ok(read_u32(entry, 8) as i32)
        })
        .collect()
}

fn decode_points(table: &Table, status: &[u8]) -> Result<Vec<Point>, RmError> {
    check_reply(GET_STATUS, status, STATUS_SIZE, &table.info)?;
    if read_u32(status, MASK_END) != 1 {
        return Err(invalid(GET_STATUS, "base V/F curve is not available"));
    }
    let entries = status[STATUS_ENTRIES..].chunks_exact(STATUS_STRIDE);
    let mut previous_uv = 0;
    (0..)
        .zip(table.offsets_khz.iter().zip(entries))
        .map(|(index, (&offset_khz, entry))| {
            let point = Point {
                index,
                voltage_uv: read_u32(entry, 8),
                reported_khz: read_u32(entry, 4),
                base_khz: read_u32(entry, 16),
                offset_khz,
            };
            if entry[..4] != GPC_TYPE
                || read_u32(entry, 12) != 0
                || read_u32(entry, 20) != point.voltage_uv
                || point.reported_khz == 0
                || point.base_khz == 0
            {
                return Err(invalid(GET_STATUS, "unsupported V/F point status"));
            }
            if point.voltage_uv <= previous_uv {
                return Err(invalid(GET_STATUS, "V/F voltages are not ascending"));
            }
            previous_uv = point.voltage_uv;
            Ok(point)
        })
        .collect()
}

#[cfg(test)]
pub(super) mod tests;
