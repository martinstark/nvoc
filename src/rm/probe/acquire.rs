//! Read-only NVML preparation; no entry point or setting-session constructor.
//! ABI: NVIDIA/go-nvml blob d02cd644, NVML 13.4.92; license: src/nvml/NOTICE.

use super::provenance::VerifiedLibrary;
use super::{Error, Result};
use crate::{
    nvml::{identity::PciInfo, NvmlDevice},
    rm::device::{DeviceIdentity, PciAddress},
};
use libc::c_char;
#[cfg(test)]
pub(super) const READ_SYMBOLS: [&str; 14] = [
    "nvmlSystemGetDriverVersion",
    "nvmlDeviceGetUUID",
    "nvmlDeviceGetPciInfo_v3",
    "nvmlDeviceGetMinorNumber",
    "nvmlDeviceGetVbiosVersion",
    "nvmlDeviceGetArchitecture",
    "nvmlDeviceGetVirtualizationMode",
    "nvmlDeviceGetMigMode",
    "nvmlDeviceGetClockOffsets",
    "nvmlDeviceGetPowerManagementLimit",
    "nvmlDeviceGetPowerManagementLimitConstraints",
    "nvmlDeviceGetPowerManagementDefaultLimit",
    "nvmlDeviceGetGspFirmwareVersion",
    "nvmlDeviceGetGspFirmwareMode",
];

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct Device {
    pub(super) handle: NvmlDevice,
}

#[repr(C)]
struct ClockOffset {
    version: u32,
    clock_type: u32,
    pstate: u32,
    current: i32,
    min: i32,
    max: i32,
}

#[repr(C)]
struct Pci {
    legacy: [u8; 16],
    domain: u32,
    bus: u32,
    slot: u32,
    device_id: u32,
    subsystem_id: u32,
    address: [u8; 32],
}

const _: () = {
    assert!(std::mem::size_of::<Device>() == 8);
    assert!(std::mem::size_of::<ClockOffset>() == 24);
    assert!(std::mem::align_of::<ClockOffset>() == 4);
    assert!(std::mem::offset_of!(ClockOffset, clock_type) == 4);
    assert!(std::mem::offset_of!(ClockOffset, pstate) == 8);
    assert!(std::mem::offset_of!(ClockOffset, current) == 12);
    assert!(std::mem::offset_of!(ClockOffset, min) == 16);
    assert!(std::mem::offset_of!(ClockOffset, max) == 20);
    assert!(std::mem::size_of::<Pci>() == 68);
    assert!(std::mem::offset_of!(Pci, domain) == 16);
    assert!(std::mem::offset_of!(Pci, address) == 36);
};

pub(super) struct Collector<'a> {
    source: &'a VerifiedLibrary,
    device: Device,
    owner: u32,
    last_status: Option<u32>,
}

impl<'a> Collector<'a> {
    /// # Safety
    /// The owned NVML initialization must remain alive throughout this borrow;
    /// device must be its live selected handle from this exact verified image.
    pub(super) unsafe fn from_owned(
        image: &'a super::provenance::VerifiedLibrary,
        device: NvmlDevice,
    ) -> Result<Self> {
        if device.is_null() {
            return Err(Error::Refused("null NVML device"));
        }
        image.verify()?;
        Ok(Self {
            source: image,
            device: Device { handle: device },
            owner: std::process::id(),
            last_status: None,
        })
    }

    fn query<S, T>(
        &mut self,
        mut storage: S,
        call: impl FnOnce(&VerifiedLibrary, Device, &mut S) -> std::result::Result<u32, String>,
        decode: impl FnOnce(&S) -> std::result::Result<T, String>,
    ) -> Option<T> {
        self.last_status = None;
        if self.owner != std::process::id() {
            return None;
        }
        let status = call(self.source, self.device, &mut storage).ok()?;
        self.last_status = Some(status);
        if status != 0 {
            return None;
        }
        decode(&storage).ok()
    }

    fn text<const N: usize>(&mut self, api: &'static str) -> Option<String> {
        self.query(
            [0xffu8; N],
            |lib, device, bytes| {
                // SAFETY: fixed symbol signatures from the pinned header; initialized bounded outputs.
                unsafe {
                    if api == "nvmlSystemGetDriverVersion" {
                        lib.function::<unsafe extern "C" fn(*mut c_char, u32) -> u32>(api)
                            .map(|f| f(bytes.as_mut_ptr().cast(), N as u32))
                    } else {
                        lib.function::<unsafe extern "C" fn(Device, *mut c_char, u32) -> u32>(api)
                            .map(|f| f(device, bytes.as_mut_ptr().cast(), N as u32))
                    }
                }
            },
            |bytes| text(bytes),
        )
    }

    fn scalar(&mut self, api: &'static str) -> Option<u32> {
        self.query(
            [u32::MAX],
            |lib, device, value| {
                // SAFETY: each allowlisted scalar query takes a device and initialized u32 output.
                unsafe {
                    lib.function::<unsafe extern "C" fn(Device, *mut u32) -> u32>(api)
                        .map(|f| f(device, value.as_mut_ptr()))
                }
            },
            |value| {
                if value[0] == u32::MAX {
                    Err("scalar output not written".into())
                } else {
                    Ok(value[0])
                }
            },
        )
    }

    fn pair(&mut self, api: &'static str) -> Option<[u32; 2]> {
        self.query(
            [u32::MAX; 2],
            |lib, device, value| {
                let pointer = value.as_mut_ptr();
                // SAFETY: two distinct initialized u32 outputs in this array, fixed read signatures.
                unsafe {
                    lib.function::<unsafe extern "C" fn(Device, *mut u32, *mut u32) -> u32>(api)
                        .map(|f| f(device, pointer, pointer.add(1)))
                }
            },
            |value| {
                if value.contains(&u32::MAX) {
                    Err("pair output not written".into())
                } else {
                    Ok(*value)
                }
            },
        )
    }

    pub(super) fn offset(&mut self, clock_type: u32) -> Option<Offset> {
        let raw = ClockOffset {
            version: 0x0100_0018,
            clock_type,
            pstate: 0,
            current: i32::MIN,
            min: i32::MAX,
            max: i32::MIN,
        };
        self.query(
            raw,
            |lib, device, raw| {
                // SAFETY: initialized exact 24-byte integer-only v1 carrier, not Rust enum storage.
                unsafe {
                    lib.function::<unsafe extern "C" fn(Device, *mut ClockOffset) -> u32>(
                        "nvmlDeviceGetClockOffsets",
                    )
                    .map(|f| f(device, raw))
                }
            },
            |raw| {
                let offset = Offset {
                    version: raw.version,
                    clock_type: raw.clock_type,
                    pstate: raw.pstate,
                    offset_mhz: raw.current,
                    min_mhz: raw.min,
                    max_mhz: raw.max,
                };
                offset
                    .validate(clock_type)
                    .map_err(|error| error.to_string())?;
                if raw.current == i32::MIN {
                    return Err("offset output not written".into());
                }
                Ok(offset)
            },
        )
    }

    fn pci(&mut self) -> Option<(PciAddress, u32)> {
        let raw = Pci {
            legacy: [0xff; 16],
            domain: u32::MAX,
            bus: u32::MAX,
            slot: u32::MAX,
            device_id: u32::MAX,
            subsystem_id: u32::MAX,
            address: [0xff; 32],
        };
        self.query(
            raw,
            |lib, device, raw| {
                // SAFETY: pinned v3 layout is exactly 68 initialized pointer-free bytes.
                unsafe {
                    lib.function::<unsafe extern "C" fn(Device, *mut Pci) -> u32>(
                        "nvmlDeviceGetPciInfo_v3",
                    )
                    .map(|f| f(device, raw))
                }
            },
            |raw| {
                let info = PciInfo {
                    device_id: raw.device_id,
                    domain: raw.domain,
                    bus: raw.bus,
                    device: raw.slot,
                    bus_id: text(&raw.address)?,
                };
                PciAddress::from_nvml(&info)
                    .map(|address| (address, info.device_id))
                    .map_err(|error| error.to_string())
            },
        )
    }

    fn identity(&mut self) -> Option<(String, DeviceIdentity, u32)> {
        let driver = self.text::<80>("nvmlSystemGetDriverVersion");
        let uuid = self.text::<80>("nvmlDeviceGetUUID");
        let pci = self.pci();
        let minor = self.scalar("nvmlDeviceGetMinorNumber");
        let vbios = self.text::<32>("nvmlDeviceGetVbiosVersion");
        let (pci, pci_id) = pci?;
        Some((
            driver?,
            DeviceIdentity {
                uuid: uuid?,
                pci,
                minor: minor?,
                vbios: vbios?,
            },
            pci_id,
        ))
    }

    pub(super) fn name(&mut self) -> Result<String> {
        self.text::<128>("nvmlDeviceGetName")
            .ok_or(Error::Refused("invalid NVML device name"))
    }

    pub(super) fn power_mw(&mut self) -> Result<[u32; 4]> {
        let current = self.scalar("nvmlDeviceGetPowerManagementLimit");
        let default = self.scalar("nvmlDeviceGetPowerManagementDefaultLimit");
        let bounds = self.pair("nvmlDeviceGetPowerManagementLimitConstraints");
        match (current, default, bounds) {
            (Some(current), Some(default), Some([min, max]))
                if min > 0 && (min..=max).contains(&current) && (min..=max).contains(&default) =>
            {
                Ok([current, default, min, max])
            }
            _ => Err(Error::Refused("invalid or unavailable power limits")),
        }
    }

    pub(super) fn live_identity(&mut self) -> Result<(String, DeviceIdentity, u32)> {
        let before = self
            .identity()
            .ok_or(Error::Refused("NVML identity unavailable"))?;
        let arch = self
            .scalar("nvmlDeviceGetArchitecture")
            .ok_or(Error::Refused("architecture unavailable"))?;
        let virtualization = self
            .scalar("nvmlDeviceGetVirtualizationMode")
            .ok_or(Error::Refused("virtualization mode unavailable"))?;
        let mig = match self.pair("nvmlDeviceGetMigMode") {
            Some([current, pending]) => Some((current, pending)),
            None if self.last_status == Some(3) => None,
            None => return Err(Error::Refused("MIG mode unavailable")),
        };
        crate::rm::device::check_configuration(arch, &before.1.uuid, virtualization, mig)
            .map_err(|error| Error::Detail(error.to_string()))?;
        if self.identity().as_ref() != Some(&before) {
            return Err(Error::Refused("NVML identity changed during probe"));
        }
        Ok(before)
    }
}
fn text(bytes: &[u8]) -> std::result::Result<String, String> {
    let end = bytes
        .iter()
        .position(|&byte| byte == 0)
        .ok_or("string lacks bounded termination")?;
    let value = std::str::from_utf8(&bytes[..end]).map_err(|_| "string is not UTF-8")?;
    if value.is_empty() || value.chars().any(char::is_control) {
        return Err("string is empty or contains control characters".into());
    }
    Ok(value.into())
}

pub(super) struct Offset {
    pub version: u32,
    pub clock_type: u32,
    pub pstate: u32,
    pub offset_mhz: i32,
    pub min_mhz: i32,
    pub max_mhz: i32,
}

impl Offset {
    pub(super) fn validate(&self, clock_type: u32) -> Result<()> {
        if self.version != crate::nvml::types::NVML_CLOCK_OFFSET_V1
            || self.clock_type != clock_type
            || self.pstate != 0
            || self.min_mhz > self.max_mhz
            || !(self.min_mhz..=self.max_mhz).contains(&self.offset_mhz)
        {
            return Err(Error::Refused("invalid independent offset structure"));
        }
        Ok(())
    }
}
