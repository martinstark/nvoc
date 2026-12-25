//! Own one initialized NVML image for the lifetime of all selected devices.
use super::{acquire::Collector, provenance::VerifiedLibrary, Result};
use crate::nvml::NvmlDevice;
use crate::rm::{
    held::{Environment, Probe},
    lifecycle::ClockSample,
    RmError,
};
use std::ffi::CString;

type Init = unsafe extern "C" fn() -> u32;
type Shutdown = unsafe extern "C" fn() -> u32;
type Select = unsafe extern "C" fn(*const libc::c_char, *mut NvmlDevice) -> u32;
type Count = unsafe extern "C" fn(*mut u32) -> u32;
type ByIndex = unsafe extern "C" fn(u32, *mut NvmlDevice) -> u32;
type Index = unsafe extern "C" fn(NvmlDevice, *mut u32) -> u32;

pub(super) const SYMBOLS: &[&str] = &[
    "nvmlInit_v2",
    "nvmlShutdown",
    "nvmlDeviceGetHandleByUUID",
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
    "nvmlDeviceGetCount_v2",
    "nvmlDeviceGetHandleByIndex_v2",
    "nvmlDeviceGetIndex",
    "nvmlDeviceGetName",
    "nvmlDeviceGetPowerManagementLimit",
    "nvmlDeviceGetPowerManagementDefaultLimit",
    "nvmlDeviceGetPowerManagementLimitConstraints",
];

fn error(e: impl std::fmt::Display) -> String {
    format!("experimental NVML: {e}")
}

fn check(api: &str, status: u32) -> std::result::Result<(), String> {
    if status != 0 {
        return Err(error(format!("{api} failed with status {status}")));
    }
    Ok(())
}

pub(crate) struct Installed {
    image: Option<VerifiedLibrary>,
    shutdown: Shutdown,
    owner: u32,
}

impl Drop for Installed {
    fn drop(&mut self) {
        if self.image.is_some() && self.owner == std::process::id() {
            // SAFETY: this process initialized NVML and still owns the library.
            let _ = unsafe { (self.shutdown)() };
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Selected<'a> {
    image: &'a VerifiedLibrary,
    device: NvmlDevice,
}

impl Installed {
    #[cfg(test)]
    pub(crate) fn with_fixture(scenario: u32, run: impl FnOnce(Self)) {
        let scenario = format!("-DOWNER_SCENARIO={scenario}");
        let mock = crate::rm::probe::provenance::tests::Mock::new(&["-DMOCK_COUNT=2", &scenario]);
        let image = VerifiedLibrary::installed_mock(&mock, SYMBOLS).unwrap();
        run(Self::start(image).unwrap());
        assert_eq!(mock.events(), "CISD");
    }

    pub(crate) fn open() -> std::result::Result<Self, String> {
        Self::start(VerifiedLibrary::installed(SYMBOLS).map_err(error)?)
    }

    fn start(image: VerifiedLibrary) -> std::result::Result<Self, String> {
        image.verify().map_err(error)?;
        // SAFETY: both symbols belong to the verified NVML image.
        let init: Init = unsafe { image.function("nvmlInit_v2") }?;
        let shutdown: Shutdown = unsafe { image.function("nvmlShutdown") }?;
        // SAFETY: the library remains loaded through shutdown.
        check("nvmlInit_v2", unsafe { init() })?;
        Ok(Self {
            image: Some(image),
            shutdown,
            owner: std::process::id(),
        })
    }

    fn image(&self) -> std::result::Result<&VerifiedLibrary, String> {
        let image = self.image.as_ref().ok_or("NVML already closed")?;
        image.verify().map_err(error)?;
        Ok(image)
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
        call: impl FnOnce(&VerifiedLibrary, &mut NvmlDevice) -> std::result::Result<u32, String>,
    ) -> std::result::Result<Selected<'_>, String> {
        let image = self.image()?;
        let mut device = std::ptr::null_mut();
        check(api, call(image, &mut device)?)?;
        if device.is_null() {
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

    pub(crate) fn close(mut self) -> std::result::Result<(), String> {
        if self.owner != std::process::id() {
            return Err(error("foreign shutdown/unload refused"));
        }
        let image = self.image.take().ok_or("NVML already closed")?;
        let mut errors = Vec::new();
        if let Err(e) = image.verify() {
            errors.push(format!("object verification before cleanup: {e}"));
        }
        // SAFETY: the cached shutdown belongs to the retained image. Taking it
        // above prevents Drop from releasing the same NVML reference twice.
        if let Err(e) = check("nvmlShutdown", unsafe { (self.shutdown)() }) {
            errors.push(e);
        }
        if let Err(e) = image.close() {
            errors.push(e.to_string());
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join(", "))
        }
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
    /// `[graphics, memory]` offsets in MHz and the power limits in mW.
    pub(crate) fn tuning(self) -> std::result::Result<([i32; 2], [u32; 4]), String> {
        let mut c = self.collector().map_err(error)?;
        let graphics = c.offset(0).ok_or("graphics offset unavailable")?;
        let memory = c.offset(2).ok_or("memory offset unavailable")?;
        Ok(([graphics, memory], self.power_mw()?))
    }
    pub(crate) fn driver(&self) -> Option<String> {
        self.collector().ok()?.driver()
    }
    pub(crate) fn graphics_offset(&self) -> Option<i32> {
        self.collector().ok()?.offset(0)
    }
    fn collector(&self) -> Result<Collector<'_>> {
        // SAFETY: the borrow prevents owner shutdown and the handle was obtained from this image.
        unsafe { Collector::from_owned(self.image, self.device) }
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
            Ok(identity)
        };
        let (driver, identity, pci_id) = read().map_err(|err| RmError::UnsupportedDevice {
            reason: err.to_string(),
        })?;
        Ok(Probe {
            pci_id: Some(pci_id),
            driver,
            identity,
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
        let image = VerifiedLibrary::installed_mock(&mock, SYMBOLS).unwrap();
        assert_eq!(image.symbols.len(), SYMBOLS.len());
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
    fn a_cleanup_failure_is_the_error_of_a_document() {
        for ok in [true, false] {
            let mock = Mock::new(&["-DMOCK_COUNT=2"]);
            let image = VerifiedLibrary::installed_mock(&mock, SYMBOLS).unwrap();
            let owner = Installed::start(image).unwrap();
            let directory = mock.path.parent().unwrap();
            let mut calls = 0;
            let result = crate::gpu::experimental::visit(owner, &Devices::All, None, |_, _| {
                calls += 1;
                let _ = std::fs::remove_file(directory.join("libnvidia-ml.so.999.123"));
                ok
            });
            let error = result.err().unwrap();
            assert_eq!(calls, 2);
            assert!(!error.printed && !error.text().is_empty());
        }
    }

    #[test]
    fn configuration_and_identity_failures_refuse_live_reads() {
        for scenario in [9, 10, 11, 12, 13, 15, 20, 22] {
            let mock = Mock::new(&[&format!("-DOWNER_SCENARIO={scenario}")]);
            let image = VerifiedLibrary::installed_mock(&mock, SYMBOLS).unwrap();
            let installed = Installed::start(image).unwrap();
            assert!(installed.by_index(0).unwrap().probe().is_err());
            installed.close().unwrap();
            assert_eq!(mock.events(), "CISD");
        }
    }

    #[test]
    fn tuning_rejects_bad_offset_and_power_readbacks() {
        for scenario in [1, 3, 4, 5, 6, 18, 19, 21] {
            let mock = Mock::new(&[&format!("-DOWNER_SCENARIO={scenario}")]);
            let image = VerifiedLibrary::installed_mock(&mock, SYMBOLS).unwrap();
            let installed = Installed::start(image).unwrap();
            assert!(
                installed.by_index(0).unwrap().tuning().is_err(),
                "scenario {scenario}"
            );
            drop(installed);
            assert_eq!(mock.events(), "CISD");
        }
    }

    #[test]
    fn untrusted_installation_does_not_run_constructors() {
        use std::os::unix::fs::PermissionsExt;
        let mock = Mock::new(&[]);
        std::fs::set_permissions(&mock.path, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(VerifiedLibrary::installed_mock(&mock, SYMBOLS).is_err());
        assert_eq!(mock.events(), "");
    }
}
