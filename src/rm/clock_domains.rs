//! Read-only clock-domain discovery from the R610 v35 research layout.
//!
//! Layout reference: LACT PR #1158, Panchovix/LACT at
//! 5deeab437eba50b88d06177a2839e0a1d37ee48f. License notice: src/rm/NOTICE.
//! R615 and R620 are explicit read-only candidates.

use super::{
    client::Transport,
    device::{DeviceIdentity, Instances, MappedDevice},
    error::RmError,
};
use crate::nvml::{self, NvmlDevice};

const GET_INFO: u32 = 0x2080_9019;
const GET_CONTROL: u32 = 0x2080_901b;
const MEASURE_FREQ: u32 = 0x2080_9006;
const INFO_SIZE: usize = 0x3030;
const CONTROL_SIZE: usize = 0x83c;
const INFO_HEADER: usize = 0x30;
const CONTROL_HEADER: usize = 0x3c;
const INFO_STRIDE: usize = 0x180;
const CONTROL_STRIDE: usize = 0x40;
const DOMAIN_COUNT: usize = 32;
const V35_TYPE: u8 = 0x10;

const _: () = {
    assert!(INFO_SIZE == INFO_HEADER + DOMAIN_COUNT * INFO_STRIDE);
    assert!(CONTROL_SIZE == CONTROL_HEADER + DOMAIN_COUNT * CONTROL_STRIDE);
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadProfile {
    R610,
    R615Candidate,
    R620Candidate,
}

impl ReadProfile {
    pub(super) fn for_driver(version: &str) -> Result<Self, RmError> {
        match version {
            "610.57.04" => Ok(Self::R610),
            "615.78.08" => Ok(Self::R615Candidate),
            "620.85.02" => Ok(Self::R620Candidate),
            _ => Err(RmError::UnsupportedDriver {
                version: version.into(),
            }),
        }
    }

    pub(crate) fn driver_version(self) -> &'static str {
        match self {
            Self::R610 => "610.57.04",
            Self::R615Candidate => "615.78.08",
            Self::R620Candidate => "620.85.02",
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::R610 => "r610-v35-read-only",
            Self::R615Candidate => "r615-v35-read-only-candidate",
            Self::R620Candidate => "r620-v35-read-only-candidate",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Offsets {
    pub frequency_khz: i32,
    pub msvdd_request_uv: i32,
}

#[derive(Debug)]
pub(crate) struct Domain {
    pub slot: u8,
    pub object_type: u8,
    pub id: Option<u8>,
    pub offset_range_mhz: Option<(i32, i32)>,
    pub offsets: Option<Offsets>,
    /// None means not requested; an error is distinct from a measured zero clock.
    pub measured_khz: Option<Result<u32, RmError>>,
}

#[derive(Debug)]
pub(crate) struct Snapshot<P = ReadProfile> {
    pub(super) pci_id: Option<u32>,
    pub profile: P,
    pub identity: DeviceIdentity,
    pub instances: Instances,
    pub domain_mask: u32,
    pub domains: Vec<Domain>,
    info_bytes: Vec<u8>,
    control_bytes: Vec<u8>,
}

impl<P> Snapshot<P> {
    pub(super) fn raw_info(&self) -> &[u8] {
        &self.info_bytes
    }
    pub(super) fn raw_control(&self) -> &[u8] {
        &self.control_bytes
    }
}
pub(crate) fn discover(device: NvmlDevice) -> Result<Snapshot, RmError> {
    let driver = nvml::system_get_driver_version().map_err(|source| RmError::Nvml {
        query: "driver version",
        source,
    })?;
    discover_with_driver(&driver, || MappedDevice::open(device))
}

fn discover_with_driver<T: Transport>(
    version: &str,
    open: impl FnOnce() -> Result<MappedDevice<T>, RmError>,
) -> Result<Snapshot, RmError> {
    let profile = ReadProfile::for_driver(version)?;
    let device = open()?;
    let result = inspect(&device, profile);
    let cleanup = device.client.close();
    match (result, cleanup) {
        (Ok(snapshot), Ok(())) => Ok(snapshot),
        (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
        (Err(operation), Err(cleanup)) => Err(RmError::OperationAndCleanup {
            operation: Box::new(operation),
            cleanup: Box::new(cleanup),
        }),
    }
}

/// Layout evidence for reads only. A compatible GET does not qualify SET.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ControlLayout {
    V35,
}

pub(in crate::rm) mod direct;

pub(super) fn inspect_live<T: Transport>(
    device: &MappedDevice<T>,
) -> Result<Snapshot<ControlLayout>, RmError> {
    inspect_group(device, true, classify_live)
}

fn classify_live(
    info: &[u8],
    control: &[u8],
    domains: &[Domain],
) -> Result<ControlLayout, RmError> {
    // Both captured v35 response groups carry the same board-object
    // header. A zero-filled request or mask echo alone is insufficient.
    for (command, bytes) in [(GET_INFO, info), (GET_CONTROL, control)] {
        if read_u32(bytes, 0) != 0xff {
            return Err(invalid(command, "unsupported v35 group header"));
        }
    }
    if domains.iter().any(|d| d.id.is_none()) {
        return Err(invalid(GET_INFO, "unsupported clock-domain object type"));
    }
    if !domains.iter().any(|d| matches!(d.id, Some(1 | 2))) {
        return Err(invalid(GET_INFO, "no supported clock domains"));
    }
    for domain in domains.iter().filter(|d| matches!(d.id, Some(1 | 2))) {
        let (min, max) = domain.offset_range_mhz.unwrap();
        if !(min * 1000..=max * 1000).contains(&domain.offsets.as_ref().unwrap().frequency_khz) {
            return Err(invalid(
                GET_CONTROL,
                "clock offset exceeds the reported range",
            ));
        }
    }
    Ok(ControlLayout::V35)
}

/// Ordinary info uses one group, without measurements or an observer.
pub(crate) fn configured_offsets(device: NvmlDevice) -> Option<[Option<(i32, i32)>; 2]> {
    let mapped = MappedDevice::open(device).ok()?;
    let result = read_offsets(&mapped);
    mapped.client.close().ok()?;
    result
}

fn read_offsets<T: Transport>(device: &MappedDevice<T>) -> Option<[Option<(i32, i32)>; 2]> {
    let snapshot = inspect_group(device, false, classify_live).ok()?;
    Some([1, 2].map(|id| {
        let offsets = snapshot
            .domains
            .iter()
            .find(|d| d.id == Some(id))?
            .offsets
            .as_ref()?;
        Some((offsets.frequency_khz, offsets.msvdd_request_uv))
    }))
}

pub(super) fn inspect<T: Transport>(
    device: &MappedDevice<T>,
    profile: ReadProfile,
) -> Result<Snapshot, RmError> {
    inspect_group(device, true, |_, _, _| Ok(profile))
}

fn inspect_group<T: Transport, P>(
    device: &MappedDevice<T>,

    measure_clocks: bool,
    classify: impl FnOnce(&[u8], &[u8], &[Domain]) -> Result<P, RmError>,
) -> Result<Snapshot<P>, RmError> {
    let mut info = vec![0; INFO_SIZE];
    query(device, Query::Info, &mut info)?;
    let (mask, mut domains) = decode_info(&info)?;

    let mut control = vec![0; CONTROL_SIZE];
    control[4..8].copy_from_slice(&mask.to_le_bytes());
    query(device, Query::Control, &mut control)?;
    decode_control_for(mask, &mut domains, &control, device.pci_id)?;
    let profile = classify(&info, &control, &domains)?;
    if measure_clocks {
        for domain in &mut domains {
            if let Some(id @ (1 | 2)) = domain.id {
                domain.measured_khz = Some(measure(device, id));
            }
        }
    }
    Ok(Snapshot {
        pci_id: device.pci_id,
        profile,
        identity: device.identity.clone(),
        instances: device.instances,
        domain_mask: mask,
        domains,
        info_bytes: info,
        control_bytes: control,
    })
}

fn decode_info(bytes: &[u8]) -> Result<(u32, Vec<Domain>), RmError> {
    require_size(GET_INFO, bytes, INFO_SIZE)?;
    let mask = read_u32(bytes, 4);
    if mask == 0 {
        return Err(invalid(GET_INFO, "empty domain mask"));
    }
    let mut seen = 0u32;
    let mut domains = Vec::new();
    for slot in 0..DOMAIN_COUNT {
        if mask & (1 << slot) == 0 {
            continue;
        }
        let entry =
            &bytes[INFO_HEADER + slot * INFO_STRIDE..INFO_HEADER + (slot + 1) * INFO_STRIDE];
        let mut domain = Domain {
            slot: slot as u8,
            object_type: entry[0],
            id: None,
            offset_range_mhz: None,
            offsets: None,
            measured_khz: None,
        };
        if domain.object_type == V35_TYPE {
            let bit = read_u32(entry, 4);
            if !bit.is_power_of_two() || seen & bit != 0 {
                return Err(invalid(
                    GET_INFO,
                    "domain identities must be single, unique bits",
                ));
            }
            seen |= bit;
            let min = i16::from_le_bytes(entry[0x26..0x28].try_into().unwrap()) as i32;
            let max = i32::from_le_bytes(entry[0x28..0x2c].try_into().unwrap());
            if min > 0 || max < 0 || min > max || max.checked_mul(1000).is_none() {
                return Err(invalid(GET_INFO, "invalid v35 frequency-offset range"));
            }
            domain.id = Some(bit.trailing_zeros() as u8);
            domain.offset_range_mhz = Some((min, max));
        }
        domains.push(domain);
    }
    Ok((mask, domains))
}

#[cfg(test)]
fn decode_control(mask: u32, domains: &mut [Domain], bytes: &[u8]) -> Result<(), RmError> {
    decode_control_for(mask, domains, bytes, None)
}

// NVML packs the PCI device ID above the vendor ID. See docs/rm-xbar-direct.md.
// These are byte offsets within one v35 clock-domain control entry.
fn msvdd_field(pci_id: Option<u32>) -> Option<usize> {
    match pci_id? {
        // Rail 0: desktop RTX 5060, 5060 Ti and GB205 RTX 5070.
        0x2d05_10de | 0x2f06_10de | 0x2d04_10de | 0x2f04_10de => Some(16),
        // Rail 1: desktop GB203 RTX 5070 (inferred), 5070 Ti, 5080 and 5090.
        0x2c09_10de | 0x2c05_10de | 0x2c02_10de | 0x2b85_10de => Some(20),
        _ => None,
    }
}

fn decode_control_for(
    mask: u32,
    domains: &mut [Domain],
    bytes: &[u8],
    pci_id: Option<u32>,
) -> Result<(), RmError> {
    require_size(GET_CONTROL, bytes, CONTROL_SIZE)?;
    if read_u32(bytes, 4) != mask {
        return Err(invalid(GET_CONTROL, "domain mask differs from GET_INFO"));
    }
    for domain in domains {
        if domain.id.is_none() {
            continue;
        }
        let base = CONTROL_HEADER + usize::from(domain.slot) * CONTROL_STRIDE;
        let entry = &bytes[base..base + CONTROL_STRIDE];
        if entry[0] != V35_TYPE {
            return Err(invalid(
                GET_CONTROL,
                "control object type differs from information layout",
            ));
        }
        if entry[8] != 0 {
            return Err(invalid(
                GET_CONTROL,
                "frequency-offset mode is not signed kHz",
            ));
        }
        // Preserve the historical raw rail 1 reading for other domains and
        // unknown devices. Only an explicit model mapping permits writes.
        let at = match domain.id {
            Some(1 | 2) => msvdd_field(pci_id).unwrap_or(20),
            _ => 20,
        };
        domain.offsets = Some(Offsets {
            frequency_khz: i32::from_le_bytes(entry[12..16].try_into().unwrap()),
            msvdd_request_uv: i32::from_le_bytes(entry[at..at + 4].try_into().unwrap()),
        });
    }
    Ok(())
}

// A legacy call can update the GPC or memory frequency field. Only
// acknowledge the exact requested value, with independent NVML readback.
pub(super) fn check_legacy_changes(
    before: &Snapshot<ControlLayout>,
    fresh: &Snapshot<ControlLayout>,
    requested: [Option<i32>; 2],
) -> Result<(), RmError> {
    let mut allowed = before.raw_control().to_vec();
    for (id, mhz) in [0, 4].into_iter().zip(requested) {
        let Some(mhz) = mhz else { continue };
        let Some(domain) = before.domains.iter().find(|d| d.id == Some(id)) else {
            continue;
        };
        let at = CONTROL_HEADER + usize::from(domain.slot) * CONTROL_STRIDE + 12;
        if allowed[at..at + 4] != fresh.raw_control()[at..at + 4] {
            let khz = mhz
                .checked_mul(1000)
                .ok_or_else(|| invalid(GET_CONTROL, "legacy offset overflow"))?;
            allowed[at..at + 4].copy_from_slice(&khz.to_le_bytes());
        }
    }
    if before.raw_info() != fresh.raw_info() || fresh.raw_control() != allowed {
        return Err(invalid(
            GET_CONTROL,
            "unexpected RM change during NVML tuning, skipping XBAR",
        ));
    }
    Ok(())
}

fn measure<T: Transport>(device: &MappedDevice<T>, id: u8) -> Result<u32, RmError> {
    let mask = 1u32 << id;
    let mut bytes = [0; 8];
    bytes[..4].copy_from_slice(&mask.to_le_bytes());
    bytes[4..].copy_from_slice(&u32::MAX.to_le_bytes());
    query(device, Query::Measure, &mut bytes)?;
    let frequency = read_u32(&bytes, 4);
    if read_u32(&bytes, 0) != mask || frequency == u32::MAX {
        return Err(invalid(
            MEASURE_FREQ,
            "measurement did not return the requested domain and clock",
        ));
    }
    Ok(frequency)
}

enum Query {
    Info,
    Control,
    Measure,
}

fn query<T: Transport>(
    device: &MappedDevice<T>,
    query: Query,
    buffer: &mut [u8],
) -> Result<(), RmError> {
    let (command, size) = match query {
        Query::Info => (GET_INFO, INFO_SIZE),
        Query::Control => (GET_CONTROL, CONTROL_SIZE),
        Query::Measure => (MEASURE_FREQ, 8),
    };
    require_size(command, buffer, size)?;
    // SAFETY: these exact read-only layouts contain initialized integer fields, no pointers.
    unsafe {
        device
            .client
            .control(device.subdevice_handle, command, buffer)
    }
}
fn require_size(command: u32, bytes: &[u8], size: usize) -> Result<(), RmError> {
    if bytes.len() == size {
        Ok(())
    } else {
        Err(invalid(command, "incorrect parameter block length"))
    }
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn invalid(command: u32, reason: &'static str) -> RmError {
    RmError::InvalidResponse { command, reason }
}

#[cfg(test)]
mod tests;
