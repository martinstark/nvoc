//! An initialized library and borrowed selections for ordinary experimental reads.
use super::*;
use crate::rm::{
    held::{Environment, Probe},
    lifecycle::ClockSample,
    snapshot::model::HostContext,
    RmError,
};

type Count = unsafe extern "C" fn(*mut u32) -> u32;
type ByIndex = unsafe extern "C" fn(u32, *mut Device) -> u32;
type Index = unsafe extern "C" fn(Device, *mut u32) -> u32;

pub(in crate::rm::probe) fn symbols() -> Vec<&'static str> {
    [
        "nvmlSystemGetDriverVersion",
        "nvmlDeviceGetUUID",
        "nvmlDeviceGetPciInfo_v3",
        "nvmlDeviceGetMinorNumber",
        "nvmlDeviceGetVbiosVersion",
        "nvmlDeviceGetArchitecture",
        "nvmlDeviceGetVirtualizationMode",
        "nvmlDeviceGetMigMode",
        "nvmlDeviceGetClockOffsets",
        "nvmlDeviceSetClockOffsets",
    ]
    .into_iter()
    .chain(LIFETIME_SYMBOLS)
    .chain([
        "nvmlDeviceGetCount_v2",
        "nvmlDeviceGetHandleByIndex_v2",
        "nvmlDeviceGetIndex",
        "nvmlDeviceGetName",
        "nvmlDeviceGetPowerManagementLimit",
        "nvmlDeviceGetPowerManagementDefaultLimit",
        "nvmlDeviceGetPowerManagementLimitConstraints",
    ])
    .collect()
}

fn error(e: impl std::fmt::Display) -> String {
    format!("experimental NVML: {e}")
}

fn check(api: &str, status: u32) -> std::result::Result<(), String> {
    if status != 0 {
        return Err(error(format!("{api} failed with status {status}")));
    }
    Ok(())
}

pub(crate) struct Installed(OwnedNvml);

#[derive(Clone, Copy)]
pub(crate) struct Selected<'a> {
    image: &'a VerifiedLibrary,
    device: Device,
}

impl Installed {
    #[cfg(test)]
    pub(crate) fn with_fixture(run: impl FnOnce(Self)) {
        let mock = crate::rm::probe::provenance::tests::Mock::new(&["-DMOCK_COUNT=2"]);
        let image = VerifiedLibrary::installed_mock(&mock, &symbols()).unwrap();
        run(Self::start(image).unwrap());
        assert_eq!(mock.events(), "CISD");
    }

    pub(crate) fn open() -> std::result::Result<Self, String> {
        Self::start(VerifiedLibrary::installed(&symbols()).map_err(error)?)
    }

    fn start(image: VerifiedLibrary) -> std::result::Result<Self, String> {
        // SAFETY: installed() verifies the system NVML object and all ABI symbols.
        unsafe { OwnedNvml::start(image) }.map(Self).map_err(error)
    }

    fn image(&self) -> std::result::Result<&VerifiedLibrary, String> {
        self.0.verify().map_err(error)?;
        Ok(self.0.image.as_ref().unwrap())
    }

    pub(crate) fn count(&self) -> std::result::Result<u32, String> {
        let image = self.image()?;
        let mut count = u32::MAX;
        // SAFETY: verified count ABI, initialized output and live owner.
        let status = unsafe { image.function::<Count>("nvmlDeviceGetCount_v2")?(&mut count) };
        check("nvmlDeviceGetCount_v2", status)?;
        if count > crate::rm::abi::MAX_ATTACHED_GPUS as u32 {
            return Err(error("invalid or unsupported NVML device count"));
        }
        Ok(count)
    }

    fn lookup(
        &self,
        api: &str,
        call: impl FnOnce(&VerifiedLibrary, &mut Device) -> std::result::Result<u32, String>,
    ) -> std::result::Result<Selected<'_>, String> {
        let image = self.image()?;
        let mut device = Device {
            handle: std::ptr::null_mut(),
        };
        check(api, call(image, &mut device)?)?;
        if device.handle.is_null() {
            return Err(error("null NVML device"));
        }
        image.verify().map_err(error)?;
        Ok(Selected { image, device })
    }

    pub(crate) fn by_index(&self, index: u32) -> std::result::Result<Selected<'_>, String> {
        const API: &str = "nvmlDeviceGetHandleByIndex_v2";
        self.lookup(API, |image, out| {
            // SAFETY: verified index ABI and initialized handle storage.
            unsafe { Ok(image.function::<ByIndex>(API)?(index, out)) }
        })
    }

    pub(crate) fn by_uuid(&self, uuid: &str) -> std::result::Result<(u32, Selected<'_>), String> {
        const API: &str = "nvmlDeviceGetHandleByUUID";
        let uuid = CString::new(uuid).map_err(error)?;
        let selected = self.lookup(API, |image, out| {
            // SAFETY: verified UUID ABI, NUL-terminated UUID and initialized output.
            unsafe { Ok(image.function::<Select>(API)?(uuid.as_ptr(), out)) }
        })?;
        let mut index = u32::MAX;
        // SAFETY: verified index ABI, handle from this image, initialized output.
        check("nvmlDeviceGetIndex", unsafe {
            selected.image.function::<Index>("nvmlDeviceGetIndex")?(selected.device, &mut index)
        })?;
        if index >= self.count()? {
            return Err(error("invalid NVML device index"));
        }
        Ok((index, selected))
    }

    pub(crate) fn close(self) -> std::result::Result<(), String> {
        self.0.close().map_err(error)
    }
}

impl Selected<'_> {
    pub(crate) fn uuid(self) -> std::result::Result<String, String> {
        let mut device = self;
        Ok(device.probe().map_err(error)?.identity.uuid)
    }
    pub(in crate::rm) fn clock_abi(self, driver: &str) -> std::result::Result<(), String> {
        self.image.clock_abi(driver).map_err(error)
    }
    pub(in crate::rm) fn tuning(self) -> std::result::Result<([i32; 2], [u32; 4]), String> {
        let mut c = self.collector().map_err(error)?;
        let graphics = c.offset(0).ok_or("graphics offset unavailable")?;
        let memory = c.offset(2).ok_or("memory offset unavailable")?;
        Ok(([graphics.offset_mhz, memory.offset_mhz], self.power_mw()?))
    }
    fn collector(&self) -> Result<Collector<'_>> {
        // SAFETY: the borrow prevents owner shutdown and the handle was obtained from this image.
        unsafe { Collector::from_owned(self.image, self.device.handle) }
    }

    pub(crate) fn power_mw(&self) -> std::result::Result<[u32; 4], String> {
        let limits = self
            .collector()
            .and_then(|mut c| c.power_mw())
            .map_err(error)?;
        self.image.verify().map_err(error)?;
        Ok(limits)
    }

    pub(crate) fn name(&self) -> std::result::Result<String, String> {
        self.collector().and_then(|mut c| c.name()).map_err(error)
    }
}

impl Environment for Selected<'_> {
    fn probe(&mut self) -> std::result::Result<Probe, RmError> {
        let read = || -> Result<_> {
            let identity = self.collector()?.live_identity()?;
            self.image.verify()?;
            Ok((identity, HostContext::read()?))
        };
        let ((driver, identity, pci_id), host) =
            read().map_err(|err| RmError::UnsupportedDevice {
                reason: err.to_string(),
            })?;
        Ok(Probe {
            pci_id: Some(pci_id),
            driver,
            identity,
            host,
            clock: ClockSample::read()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{DeviceRef, Devices};
    use crate::rm::probe::provenance::tests::Mock;

    #[test]
    fn installed_selection_and_queries_use_one_owner_without_profile_pinning() {
        let mock = Mock::new(&["-DMOCK_DRIVER=\"999.123\""]);
        let image = VerifiedLibrary::installed_mock(&mock, &symbols()).unwrap();
        assert_eq!(image.record.sha256.len(), 64);
        assert_eq!(image.symbols.len(), symbols().len());
        let installed = Installed::start(image).unwrap();
        let spec = Devices::List(vec![
            DeviceRef::Uuid("GPU-12345678-1234-1234-1234-123456789abd".into()),
            DeviceRef::Index(0),
            DeviceRef::Name("mock".into()),
        ]);
        let map = |message| crate::AppError::msg("device", message);
        let mut devices = crate::gpu::resolve_with(
            &spec,
            installed.count().unwrap(),
            |index| installed.by_index(index).map_err(map),
            |uuid| installed.by_uuid(uuid).map_err(map),
            |selected| selected.name().map_err(map),
        )
        .ok()
        .unwrap();
        assert_eq!(devices.len(), 1);
        let observed = devices[0].1.probe().unwrap();
        assert_eq!(observed.driver, "999.123");
        assert_eq!(observed.pci_id, Some(0x2b85_10de));
        installed.close().unwrap();
        assert_eq!(mock.events(), "CIGSD");
    }

    #[test]
    fn configuration_and_identity_failures_refuse_live_reads() {
        for scenario in [10, 13, 15, 22] {
            let mock = Mock::new(&[&format!("-DOWNER_SCENARIO={scenario}")]);
            let image = VerifiedLibrary::installed_mock(&mock, &symbols()).unwrap();
            let installed = Installed::start(image).unwrap();
            assert!(installed.by_index(0).unwrap().probe().is_err());
            installed.close().unwrap();
            assert_eq!(mock.events(), "CISD");
        }
    }

    #[test]
    fn untrusted_installation_does_not_run_constructors() {
        use std::os::unix::fs::PermissionsExt;
        let mock = Mock::new(&[]);
        std::fs::set_permissions(&mock.path, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(VerifiedLibrary::installed_mock(&mock, &symbols()).is_err());
        assert_eq!(mock.events(), "");
    }
}
