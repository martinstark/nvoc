//! Private PID-owned NVML reference. No setting/session admission is issued here.

use super::{
    acquire::{Collector, Device},
    provenance::VerifiedLibrary,
    Error, Result,
};

use std::ffi::CString;

type Init = unsafe extern "C" fn() -> u32;
type Shutdown = unsafe extern "C" fn() -> u32;
type Select = unsafe extern "C" fn(*const libc::c_char, *mut Device) -> u32;

pub(super) const LIFETIME_SYMBOLS: [&str; 3] =
    ["nvmlInit_v2", "nvmlShutdown", "nvmlDeviceGetHandleByUUID"];

#[cfg(test)]
pub(super) fn required_symbols() -> Vec<&'static str> {
    super::acquire::READ_SYMBOLS
        .into_iter()
        .chain(LIFETIME_SYMBOLS)
        .collect()
}

pub(super) struct OwnedNvml {
    image: Option<VerifiedLibrary>,
    owner: u32,
    active: bool,
    shutdown: Shutdown,
}

impl OwnedNvml {
    unsafe fn start(image: VerifiedLibrary) -> Result<Self> {
        image.verify()?;
        // SAFETY: installed NVML owns these verified lifetime symbols.
        let init: Init = unsafe { image.function("nvmlInit_v2") }.map_err(Error::Detail)?;
        let shutdown: Shutdown =
            unsafe { image.function("nvmlShutdown") }.map_err(Error::Detail)?;
        let owner = std::process::id();
        // SAFETY: verified NVML signature. We own a reference on success only.
        let status = unsafe { init() };
        if status != 0 {
            return Err(Error::Detail(format!(
                "NVML initialization failed: {status}"
            )));
        }
        Ok(Self {
            image: Some(image),
            owner,
            active: true,
            shutdown,
        })
    }

    fn check(&self) -> Result<()> {
        if self.owner != std::process::id() || !self.active {
            return Err(Error::Refused("inactive or foreign NVML owner"));
        }
        Ok(())
    }

    pub(super) fn verify(&self) -> Result<()> {
        self.check()?;
        self.image
            .as_ref()
            .ok_or(Error::Refused("NVML image unavailable"))?
            .verify()
    }

    pub(super) fn close(mut self) -> Result<()> {
        let mut errors = vec![];
        if self.owner != std::process::id() {
            if let Some(image) = self.image.as_mut() {
                image.leak();
            }
            self.active = false;

            errors.push("foreign shutdown/unload refused".into());
        } else if self.active {
            if let Some(image) = &self.image {
                if let Err(error) = image.verify() {
                    errors.push(format!("object verification before cleanup: {error}"));
                }
            }
            self.active = false;
            // SAFETY: cached shutdown belongs to the still-owned initialized image; cleanup never renews authority.
            let status = unsafe { (self.shutdown)() };

            if status != 0 {
                errors.push(format!("NVML shutdown failed: {status}"));
            }
        }
        if let Some(image) = self.image.take() {
            if self.owner == std::process::id() {
                if let Err(error) = image.close() {
                    errors.push(error.to_string());
                }
            } // Foreign image already has its native handle deliberately leaked.
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(Error::Detail(errors.join(", ")))
        }
    }
}

impl Drop for OwnedNvml {
    fn drop(&mut self) {
        if self.owner != std::process::id() {
            if let Some(image) = self.image.as_mut() {
                image.leak();
            }
            return;
        }
        if self.active {
            self.active = false;
            // SAFETY: owned successful init and retained original image; Drop attempts client cleanup once.
            let _ = unsafe { (self.shutdown)() };
        }
    }
}

pub(in crate::rm) mod installed;
