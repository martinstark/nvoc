//! Identity queries using NVIDIA's NVML PCI v3 ABI. Source notice: src/nvml/NOTICE.

use super::{loader, types::NvmlPciInfo, NvmlDevice, NvmlError, Result, NVML_SUCCESS};

#[derive(Debug, Clone)]
pub struct PciInfo {
    pub device_id: u32,
    pub domain: u32,
    pub bus: u32,
    pub device: u32,
    pub bus_id: String,
}

pub fn device_get_pci_info(device: NvmlDevice) -> Result<PciInfo> {
    let mut pci = NvmlPciInfo::default();
    check_status(loader::nvml_device_get_pci_info_v3(device, &mut pci)?)?;
    Ok(PciInfo {
        device_id: pci.pci_device_id,
        domain: pci.domain,
        bus: pci.bus,
        device: pci.device,
        bus_id: bounded_string(&pci.bus_id)?,
    })
}

pub fn device_get_minor_number(device: NvmlDevice) -> Result<u32> {
    let mut minor = u32::MAX;
    check_status(loader::nvml_device_get_minor_number(device, &mut minor)?)?;
    if minor == u32::MAX {
        return Err(NvmlError::InvalidResponse);
    }
    Ok(minor)
}

pub fn device_get_vbios_version(device: NvmlDevice) -> Result<String> {
    let mut version = [0; 32];
    check_status(loader::nvml_device_get_vbios_version(
        device,
        version.as_mut_ptr(),
        version.len() as u32,
    )?)?;
    bounded_string(&version)
}

pub fn device_get_virtualization_mode(device: NvmlDevice) -> Result<u32> {
    let mut mode = u32::MAX;
    check_status(loader::nvml_device_get_virtualization_mode(
        device, &mut mode,
    )?)?;
    Ok(mode)
}

pub fn device_get_mig_mode(device: NvmlDevice) -> Result<Option<(u32, u32)>> {
    let mut current = u32::MAX;
    let mut pending = u32::MAX;
    match check_status(loader::nvml_device_get_mig_mode(
        device,
        &mut current,
        &mut pending,
    )?) {
        Ok(()) => Ok(Some((current, pending))),
        Err(NvmlError::NotSupported) => Ok(None),
        Err(error) => Err(error),
    }
}

fn check_status(status: u32) -> Result<()> {
    if status == NVML_SUCCESS {
        Ok(())
    } else {
        Err(NvmlError::from_nvml_return(status))
    }
}

fn bounded_string(buffer: &[libc::c_char]) -> Result<String> {
    let end = buffer
        .iter()
        .position(|&byte| byte == 0)
        .ok_or(NvmlError::InvalidResponse)?;
    let bytes = buffer[..end].iter().map(|&byte| byte as u8).collect();
    let text = String::from_utf8(bytes).map_err(|_| NvmlError::InvalidResponse)?;
    if text.is_empty() {
        return Err(NvmlError::InvalidResponse);
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strings_require_termination_nonempty_text_and_valid_utf8() {
        assert_eq!(bounded_string(&[b'A' as _, 0, b'B' as _]).unwrap(), "A");
        for bytes in [&[0][..], &[b'A' as _][..], &[-1i8 as libc::c_char, 0][..]] {
            assert_eq!(bounded_string(bytes), Err(NvmlError::InvalidResponse));
        }
    }
}
