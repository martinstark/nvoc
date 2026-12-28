//! The GPU calls apply and reset need
//!
//! Tests implement `Gpu` themselves, so they never reach the NVML setters or the real lock.

use crate::gpu::clock_lock::{recorded, ClockLock};
use crate::gpu::domain::{self, PowerInfo};
use crate::gpu::outcome::Setting;
use crate::gpu::power::apply_power_limit;
use crate::gpu::validation::validate_blackwell_architecture;
use crate::nvml::{self, NvmlClockType, NvmlDevice, NvmlPerfState, Result};
use crate::AppError;

pub trait Gpu: Copy {
    fn validate(self) -> Result<()>;
    fn name(self) -> Result<String>;
    fn uuid(self) -> Result<String>;
    /// Run `operation` while no other nvoc can write to this GPU.
    fn locked<R>(self, operation: impl FnOnce() -> R) -> std::result::Result<R, AppError>;

    /// Where the clock lock nvoc last applied is recorded, opened for writing.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn clock_record(
        self,
        uuid: &str,
    ) -> std::result::Result<crate::rm::ClockRecord, crate::rm::StateError>;

    fn power_info(self) -> Result<PowerInfo>;
    /// The core offset the card has now, in MHz.
    fn gpu_offset(self) -> Result<i32>;
    /// The offsets stored in the points of the V/F curve. NVML stores the core offset there.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn curve(self) -> std::result::Result<crate::rm::Reading, crate::rm::RmError>;
    fn lock_gpu_clocks(self, min: u32, max: u32) -> Result<()>;
    fn unlock_gpu_clocks(self) -> Result<()>;
    fn unlock_mem_clocks(self) -> Result<()>;
    fn set_gpu_offset(self, mhz: i32) -> Result<()>;
    fn set_mem_offset(self, mhz: i32) -> Result<()>;
    fn set_power_limit(self, milliwatts: u32) -> Result<()>;
    /// Returns the default limit in watts.
    fn reset_power_limit(self) -> Result<u32>;
}

impl Gpu for NvmlDevice {
    fn validate(self) -> Result<()> {
        validate_blackwell_architecture(self)
    }

    fn name(self) -> Result<String> {
        nvml::device_get_name(self)
    }

    fn uuid(self) -> Result<String> {
        nvml::device_get_uuid(self)
    }

    fn locked<R>(self, operation: impl FnOnce() -> R) -> std::result::Result<R, AppError> {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            let uuid = self
                .uuid()
                .map_err(|e| AppError::new("device", e).or_kind(crate::ErrorKind::Device))?;
            Ok(crate::rm::with_gpu_lock(&uuid, |_| operation())?)
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        Ok(operation())
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn clock_record(
        self,
        uuid: &str,
    ) -> std::result::Result<crate::rm::ClockRecord, crate::rm::StateError> {
        crate::rm::ClockRecord::open(uuid)
    }

    fn power_info(self) -> Result<PowerInfo> {
        domain::get_power_info(self)
    }

    fn gpu_offset(self) -> Result<i32> {
        nvml::device_get_clock_offsets(self, NvmlClockType::Graphics).map(|o| o.clockOffsetMHz)
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn curve(self) -> std::result::Result<crate::rm::Reading, crate::rm::RmError> {
        crate::rm::read_curve_of(self)
    }

    fn lock_gpu_clocks(self, min: u32, max: u32) -> Result<()> {
        nvml::device_set_gpu_locked_clocks(self, min, max)
    }

    fn unlock_gpu_clocks(self) -> Result<()> {
        nvml::device_reset_gpu_locked_clocks(self)
    }

    fn unlock_mem_clocks(self) -> Result<()> {
        nvml::device_reset_memory_locked_clocks(self)
    }

    fn set_gpu_offset(self, mhz: i32) -> Result<()> {
        nvml::device_set_clock_offset(self, NvmlClockType::Graphics, NvmlPerfState::P0, mhz)
    }

    fn set_mem_offset(self, mhz: i32) -> Result<()> {
        nvml::device_set_memory_vf_offset(self, mhz)
    }

    fn set_power_limit(self, milliwatts: u32) -> Result<()> {
        nvml::device_set_power_limit(self, milliwatts)
    }

    fn reset_power_limit(self) -> Result<u32> {
        domain::reset_power_limit(self)
    }
}

/// `Ok` means the setter returned success, or that this is a dry run.
pub fn write<D: Gpu>(device: D, setting: &mut Setting, dry_run: bool) -> Result<()> {
    match setting {
        // The only setting whose dry run reads the GPU.
        Setting::PowerLimit { percent, watts } => {
            *watts = Some(apply_power_limit(device, *percent, dry_run)?);
        }
        _ if dry_run => {}
        Setting::LockGpuClocks { min, max } => {
            let (min, max) = (*min, *max);
            recorded(device, ClockLock::Locked { min, max }, || {
                device.lock_gpu_clocks(min, max)
            })?
        }
        Setting::UnlockGpuClocks => {
            recorded(device, ClockLock::Unlocked, || device.unlock_gpu_clocks())?
        }
        Setting::UnlockMemClocks => device.unlock_mem_clocks()?,
        Setting::GpuOffset(mhz) => device.set_gpu_offset(*mhz)?,
        Setting::MemOffset(mhz) => device.set_mem_offset(*mhz)?,
        Setting::DefaultPowerLimit { watts } => *watts = Some(device.reset_power_limit()?),
        Setting::Domain(..) => unreachable!("written as a group"),
        Setting::ClearCurve => unreachable!("not written through NVML"),
    }
    Ok(())
}
