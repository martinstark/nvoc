//! Map NVML-selected GPU identities to Linux device minors and RM instances.

use std::{
    fmt,
    fs::File,
    os::{fd::OwnedFd, unix::fs::OpenOptionsExt},
    path::{Path, PathBuf},
};

use super::{
    abi,
    client::{Client, Transport},
    error::RmError,
};
use crate::nvml::{self, identity, NvmlDevice, NVML_DEVICE_ARCH_BLACKWELL};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PciAddress {
    pub domain: u32,
    pub bus: u8,
    pub slot: u8,
    pub function: u8,
}

impl PciAddress {
    pub(super) fn from_nvml(info: &identity::PciInfo) -> Result<Self, RmError> {
        let invalid = || RmError::InvalidIdentity {
            reason: "malformed or inconsistent PCI address",
        };
        let address: Vec<_> = info.bus_id.split(':').collect();
        if address.len() != 3 {
            return Err(invalid());
        }
        let (slot, function) = address[2].split_once('.').ok_or_else(invalid)?;
        let parts = [address[0], address[1], slot, function];
        if !matches!(parts[0].len(), 4 | 8)
            || parts[1].len() != 2
            || parts[2].len() != 2
            || parts[3].len() != 1
            || parts
                .iter()
                .any(|part| !part.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(invalid());
        }
        let domain = u32::from_str_radix(parts[0], 16).map_err(|_| invalid())?;
        let bus = u8::from_str_radix(parts[1], 16).map_err(|_| invalid())?;
        let slot = u8::from_str_radix(parts[2], 16).map_err(|_| invalid())?;
        let function = u8::from_str_radix(parts[3], 16).map_err(|_| invalid())?;
        if (domain, u32::from(bus), u32::from(slot)) != (info.domain, info.bus, info.device)
            || slot > 31
            || function > 7
        {
            return Err(invalid());
        }
        Ok(Self {
            domain,
            bus,
            slot,
            function,
        })
    }
}

impl fmt::Display for PciAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:04x}:{:02x}:{:02x}.{}",
            self.domain, self.bus, self.slot, self.function
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeviceIdentity {
    pub uuid: String,
    pub pci: PciAddress,
    pub minor: u32,
    pub vbios: String,
}

impl DeviceIdentity {
    pub(super) fn query(device: NvmlDevice) -> Result<(Self, u32), RmError> {
        let architecture = nvml_query("architecture", nvml::device_get_architecture(device))?;
        let uuid = nvml_query("UUID", nvml::device_get_uuid(device))?;
        let virtualization = nvml_query(
            "virtualization mode",
            identity::device_get_virtualization_mode(device),
        )?;
        let mig = nvml_query("MIG mode", identity::device_get_mig_mode(device))?;
        check_configuration(architecture, &uuid, virtualization, mig)?;
        let info = nvml_query("PCI information", identity::device_get_pci_info(device))?;
        let pci = PciAddress::from_nvml(&info)?;
        let selected = Self {
            uuid,
            pci,
            minor: nvml_query("minor number", identity::device_get_minor_number(device))?,
            vbios: nvml_query("VBIOS version", identity::device_get_vbios_version(device))?,
        };
        selected.validate()?;
        Ok((selected, info.device_id))
    }

    fn validate(&self) -> Result<(), RmError> {
        if self
            .uuid
            .strip_prefix("GPU-")
            .is_none_or(|suffix| suffix.is_empty())
            || self.vbios.is_empty()
        {
            return Err(RmError::InvalidIdentity {
                reason: "physical GPU UUID and VBIOS are required",
            });
        }
        if self.pci.function != 0 {
            return Err(RmError::UnsupportedDevice {
                reason: format!(
                    "PCI function {} cannot be distinguished by the RM PCI query",
                    self.pci.function
                ),
            });
        }
        Ok(())
    }

    fn device_path(&self) -> PathBuf {
        PathBuf::from(format!("/dev/nvidia{}", self.minor))
    }
}

fn nvml_query<T>(query: &'static str, result: nvml::Result<T>) -> Result<T, RmError> {
    result.map_err(|source| RmError::Nvml { query, source })
}

pub(super) fn check_configuration(
    architecture: u32,
    uuid: &str,
    virtualization: u32,
    mig: Option<(u32, u32)>,
) -> Result<(), RmError> {
    let reason = if architecture != NVML_DEVICE_ARCH_BLACKWELL {
        Some("advanced RM operations currently require Blackwell".into())
    } else if uuid.starts_with("MIG-") || mig.is_some_and(|modes| modes != (0, 0)) {
        Some("MIG handles and enabled or pending MIG mode are unsupported".into())
    } else if virtualization != 0 {
        Some(format!(
            "virtualization mode {virtualization} is not qualified for RM operations"
        ))
    } else {
        None
    };
    match reason {
        Some(reason) => Err(RmError::UnsupportedDevice { reason }),
        None => Ok(()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Instances {
    pub gpu_id: u32,
    pub device: u32,
    pub subdevice: u32,
}

pub(super) struct MappedDevice<T: Transport = super::client::IoctlTransport> {
    pub pci_id: Option<u32>,
    pub client: Client<T>,
    pub identity: DeviceIdentity,
    pub instances: Instances,
    #[allow(dead_code)] // Retained for later device-level queries.
    pub device_handle: u32,
    pub subdevice_handle: u32,
}

impl MappedDevice {
    pub(super) fn open(device: NvmlDevice) -> Result<Self, RmError> {
        let (identity, pci_id) = DeviceIdentity::query(device)?;
        let mut mapped = Self::open_selected(identity)?;
        mapped.pci_id = Some(pci_id);
        Ok(mapped)
    }

    pub(super) fn open_selected(identity: DeviceIdentity) -> Result<Self, RmError> {
        Self::from_client(Client::open()?, identity, open_device)
    }
}

impl<T: Transport> MappedDevice<T> {
    pub(super) fn recheck(&self, identity: &DeviceIdentity) -> Result<(), RmError> {
        if identity != &self.identity {
            return Err(RmError::SessionInvalidated {
                reason: "selected GPU identity changed",
            });
        }
        if resolve(&self.client, identity.pci)? != self.instances {
            return Err(RmError::SessionInvalidated {
                reason: "RM GPU mapping changed",
            });
        }
        Ok(())
    }

    pub(super) fn from_client(
        mut client: Client<T>,
        identity: DeviceIdentity,
        open: impl FnOnce(&Path) -> Result<OwnedFd, RmError>,
    ) -> Result<Self, RmError> {
        let result = (|| {
            identity.validate()?;
            let instances = resolve(&client, identity.pci)?;
            client.register_device(open(&identity.device_path())?)?;
            let mut device_params = [0; abi::DEVICE_ALLOC_SIZE];
            device_params[..4].copy_from_slice(&instances.device.to_le_bytes());
            // SAFETY: fixed initialized pointer-free NV0080 allocation for the resolved device.
            let device_handle = unsafe {
                client.allocate(client.root_handle(), abi::NV01_DEVICE_0, &mut device_params)
            }?;
            let mut subdevice_params = instances.subdevice.to_le_bytes();
            // SAFETY: fixed initialized NV2080 subdevice ID under the owned device.
            let subdevice_handle = unsafe {
                client.allocate(device_handle, abi::NV20_SUBDEVICE_0, &mut subdevice_params)
            }?;
            Ok((instances, device_handle, subdevice_handle))
        })();
        let (instances, device_handle, subdevice_handle) = match result {
            Ok(parts) => parts,
            Err(operation) => {
                return match client.close() {
                    Ok(()) => Err(operation),
                    Err(cleanup) => Err(RmError::OperationAndCleanup {
                        operation: Box::new(operation),
                        cleanup: Box::new(cleanup),
                    }),
                }
            }
        };
        Ok(Self {
            pci_id: None,
            client,
            identity,
            instances,
            device_handle,
            subdevice_handle,
        })
    }
}

fn open_device(path: &Path) -> Result<OwnedFd, RmError> {
    File::options()
        .read(true)
        .write(true)
        .custom_flags(libc::O_CLOEXEC)
        .open(path)
        .map(Into::into)
        .map_err(|source| RmError::DeviceOpen {
            path: path.into(),
            source,
        })
}

fn resolve<T: Transport>(client: &Client<T>, pci: PciAddress) -> Result<Instances, RmError> {
    if pci.function != 0 {
        return Err(RmError::UnsupportedDevice {
            reason: "RM PCI lookup requires function zero".into(),
        });
    }
    let mut attached = [0xff; abi::MAX_ATTACHED_GPUS * 4];
    query_root(client, RootQuery::Attached, &mut attached)?;
    let mut ids = Vec::new();
    let mut ended = false;
    for bytes in attached.chunks_exact(4) {
        let id = u32::from_le_bytes(bytes.try_into().unwrap());
        if id == abi::INVALID_GPU_ID {
            ended = true;
            continue;
        }
        if ended || ids.contains(&id) {
            return Err(invalid_response(
                abi::GET_ATTACHED_IDS,
                "GPU IDs must be unique and contiguous",
            ));
        }
        ids.push(id);
    }
    let mut matched = None;
    for id in ids {
        let mut location = [0xff; 12];
        location[..4].copy_from_slice(&id.to_le_bytes());
        query_root(client, RootQuery::Pci, &mut location)?;
        let domain = read_u32(&location, 4);
        let bus = u16::from_le_bytes(location[8..10].try_into().unwrap());
        let slot = u16::from_le_bytes(location[10..12].try_into().unwrap());
        if read_u32(&location, 0) != id || bus > 255 || slot > 31 {
            return Err(invalid_response(
                abi::GET_PCI_INFO,
                "invalid GPU ID or PCI location",
            ));
        }
        if (domain, bus, slot) == (pci.domain, u16::from(pci.bus), u16::from(pci.slot))
            && matched.replace(id).is_some()
        {
            return Err(RmError::AmbiguousGpu {
                pci: pci.to_string(),
            });
        }
    }
    let id = matched.ok_or_else(|| RmError::GpuNotFound {
        pci: pci.to_string(),
    })?;
    let mut info = [0xff; 32];
    info[..4].copy_from_slice(&id.to_le_bytes());
    query_root(client, RootQuery::IdInfo, &mut info)?;
    let device = read_u32(&info, 8);
    let subdevice = read_u32(&info, 12);
    if read_u32(&info, 0) != id || device >= abi::MAX_DEVICES || subdevice >= abi::MAX_SUBDEVICES {
        return Err(invalid_response(
            abi::GET_ID_INFO_V2,
            "invalid GPU ID or RM instances",
        ));
    }
    if read_u32(&info, 4) & 2 != 0 {
        return Err(RmError::UnsupportedDevice {
            reason: "linked SLI devices are unsupported".into(),
        });
    }
    Ok(Instances {
        gpu_id: id,
        device,
        subdevice,
    })
}

enum RootQuery {
    Attached,
    Pci,
    IdInfo,
}

fn query_root<T: Transport>(
    client: &Client<T>,
    query: RootQuery,
    buffer: &mut [u8],
) -> Result<(), RmError> {
    let (command, size) = match query {
        RootQuery::Attached => (abi::GET_ATTACHED_IDS, abi::MAX_ATTACHED_GPUS * 4),
        RootQuery::Pci => (abi::GET_PCI_INFO, 12),
        RootQuery::IdInfo => (abi::GET_ID_INFO_V2, 32),
    };
    if buffer.len() != size {
        return Err(invalid_response(
            command,
            "incorrect root-query buffer length",
        ));
    }
    // SAFETY: these three public root queries contain only integer fields and no pointers.
    unsafe { client.control(client.root_handle(), command, buffer) }
}

fn read_u32(buffer: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(buffer[offset..offset + 4].try_into().unwrap())
}

fn invalid_response(command: u32, reason: &'static str) -> RmError {
    RmError::InvalidResponse { command, reason }
}

#[cfg(test)]
mod tests;
