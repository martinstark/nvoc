//! RM session ownership, object allocation, control transport, and cleanup.

use std::{
    fs::File,
    io,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
        unix::fs::OpenOptionsExt,
    },
    path::Path,
};

use super::{
    abi::{self, AllocParams, ControlParams, FreeParams, RegisterFdParams},
    error::RmError,
    notifications::{
        EventSource, Observer, Report as NotificationReport, State as NotificationState,
    },
};
use std::time::Duration;

pub(super) trait Transport {
    /// # Safety
    /// All allocation pointers must be valid for the selected class and size.
    unsafe fn allocate(&self, params: &mut AllocParams) -> io::Result<()>;
    /// # Safety
    /// The payload and any embedded pointers must be valid for this command.
    unsafe fn control(&self, params: &mut ControlParams) -> io::Result<()>;
    fn free(&self, params: &mut FreeParams) -> io::Result<()>;
    fn register_device(&self, device: BorrowedFd<'_>) -> io::Result<()>;
}

pub(super) struct IoctlTransport {
    fd: OwnedFd,
}

impl IoctlTransport {
    fn open(path: &Path) -> Result<Self, RmError> {
        let file = File::options()
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC)
            .open(path)
            .map_err(|source| RmError::DeviceOpen {
                path: path.into(),
                source,
            })?;
        Ok(Self { fd: file.into() })
    }
}

fn syscall_result(result: libc::c_int) -> io::Result<()> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

impl Transport for IoctlTransport {
    unsafe fn allocate(&self, params: &mut AllocParams) -> io::Result<()> {
        // SAFETY: the carrier has an asserted layout; the caller owns all payload storage.
        syscall_result(unsafe { libc::ioctl(self.fd.as_raw_fd(), abi::IOCTL_ALLOC, params) })
    }

    unsafe fn control(&self, params: &mut ControlParams) -> io::Result<()> {
        // SAFETY: the caller guarantees command-specific pointer validity.
        syscall_result(unsafe { libc::ioctl(self.fd.as_raw_fd(), abi::IOCTL_CONTROL, params) })
    }
    fn free(&self, params: &mut FreeParams) -> io::Result<()> {
        // SAFETY: this asserted carrier contains only integer handles and status.
        syscall_result(unsafe { libc::ioctl(self.fd.as_raw_fd(), abi::IOCTL_FREE, params) })
    }

    fn register_device(&self, device: BorrowedFd<'_>) -> io::Result<()> {
        let mut params = RegisterFdParams {
            ctl_fd: self.fd.as_raw_fd(),
        };
        // SAFETY: both descriptors and the pointer-free carrier live through the call.
        syscall_result(unsafe {
            libc::ioctl(device.as_raw_fd(), abi::IOCTL_REGISTER_FD, &mut params)
        })
    }
}

struct Object {
    handle: u32,
    parent: u32,
    class: u32,
    subdevice_instance: Option<u32>,
}

pub(super) struct Client<T: Transport = IoctlTransport> {
    owner: u32,
    objects: Vec<Object>,
    devices: Vec<OwnedFd>,
    transport: T,
    notifications: Option<Observer>,
    notification_report: Option<NotificationReport>,
    notification_attempted: bool,
}

impl Client {
    pub(super) fn open() -> Result<Self, RmError> {
        Self::from_transport(IoctlTransport::open(Path::new("/dev/nvidiactl"))?)
    }
}

impl<T: Transport> Client<T> {
    pub(super) fn from_transport(transport: T) -> Result<Self, RmError> {
        let mut client = Self {
            owner: std::process::id(),
            objects: Vec::new(),
            devices: Vec::new(),
            transport,
            notifications: None,
            notification_report: None,
            notification_attempted: false,
        };
        let mut params = AllocParams {
            h_class: abi::NV01_ROOT,
            ..Default::default()
        };
        // SAFETY: the root allocation has no payload or embedded pointers.
        unsafe { client.transport.allocate(&mut params) }.map_err(|source| RmError::Ioctl {
            request: abi::IOCTL_ALLOC,
            source,
        })?;
        check_allocation(&params)?;
        client.objects.push(Object {
            handle: params.h_object_new,
            parent: params.h_object_new,
            class: abi::NV01_ROOT,
            subdevice_instance: None,
        });
        Ok(client)
    }

    pub(super) fn root_handle(&self) -> u32 {
        self.objects.first().map_or(0, |object| object.handle)
    }

    fn check_owned(&self, handle: u32) -> Result<(), RmError> {
        self.check_owner()?;
        if self.objects.iter().any(|object| object.handle == handle) {
            Ok(())
        } else {
            Err(RmError::UnknownObject { handle })
        }
    }

    fn check_owner(&self) -> Result<(), RmError> {
        if self.owner != std::process::id() {
            return Err(RmError::SessionInvalidated {
                reason: "RM client belongs to another process",
            });
        }
        Ok(())
    }

    /// # Safety
    /// The caller must validate the class, parent, payload layout, and any embedded
    /// pointers against the selected ABI. This is not a public arbitrary-allocation API.
    pub(super) unsafe fn allocate(
        &mut self,
        parent: u32,
        class: u32,
        payload: &mut [u8],
    ) -> Result<u32, RmError> {
        self.check_owned(parent)?;
        let subdevice_instance = (class == abi::NV20_SUBDEVICE_0
            && payload.len() == abi::SUBDEVICE_ALLOC_SIZE)
            .then(|| u32::from_le_bytes(payload[..4].try_into().unwrap()));
        let mut params = AllocParams {
            h_root: self.root_handle(),
            h_object_parent: parent,
            h_class: class,
            params_size: checked_length(payload.len())?,
            alloc_params: payload_pointer(payload),
            ..Default::default()
        };
        // SAFETY: the caller validates the class-specific payload; its borrow covers the ioctl.
        unsafe { self.transport.allocate(&mut params) }.map_err(|source| RmError::Ioctl {
            request: abi::IOCTL_ALLOC,
            source,
        })?;
        check_allocation(&params)?;
        let handle = params.h_object_new;
        if self.objects.iter().any(|object| object.handle == handle) {
            return Err(RmError::InvalidAllocatedHandle { handle });
        }
        self.objects.push(Object {
            handle,
            parent,
            class,
            subdevice_instance,
        });
        Ok(handle)
    }

    /// # Safety
    /// The caller must validate the command, object class, payload layout, and
    /// every embedded pointer. Typed discovery operations will enforce that policy.
    pub(super) unsafe fn control(
        &self,
        object: u32,
        command: u32,
        payload: &mut [u8],
    ) -> Result<(), RmError> {
        self.check_owned(object)?;
        let mut params = ControlParams {
            h_client: self.root_handle(),
            h_object: object,
            command,
            params_size: checked_length(payload.len())?,
            params: payload_pointer(payload),
            ..Default::default()
        };
        // SAFETY: payload validity is a caller obligation, including any embedded pointers.
        unsafe { self.transport.control(&mut params) }.map_err(|source| RmError::Ioctl {
            request: abi::IOCTL_CONTROL,
            source,
        })?;
        if params.status != 0 {
            return Err(RmError::ControlFailed {
                command,
                status: params.status,
            });
        }
        Ok(())
    }

    pub(super) fn register_device(&mut self, device: OwnedFd) -> Result<(), RmError> {
        self.check_owner()?;
        self.transport
            .register_device(device.as_fd())
            .map_err(|source| RmError::Ioctl {
                request: abi::IOCTL_REGISTER_FD,
                source,
            })?;
        self.devices.push(device);
        Ok(())
    }

    pub(super) fn close(mut self) -> Result<(), RmError> {
        self.cleanup()
    }

    pub(super) fn start_notifications(
        &mut self,
        subdevice: u32,
        instance: u32,
        open: impl FnOnce() -> Result<Box<dyn EventSource>, RmError>,
    ) -> Result<(), RmError> {
        self.check_owned(subdevice)?;
        if instance >= abi::MAX_SUBDEVICES
            || !self.objects.iter().any(|object| {
                object.handle == subdevice
                    && object.class == abi::NV20_SUBDEVICE_0
                    && object.subdevice_instance == Some(instance)
            })
        {
            return Err(RmError::InvalidIdentity {
                reason: "notification source must be an owned subdevice with a valid instance",
            });
        }
        if self.notification_attempted {
            return Err(RmError::SessionInvalidated {
                reason: "notification setup is single-use",
            });
        }
        self.notification_attempted = true;
        let mut observer = Observer::new(self.root_handle(), subdevice, instance);
        if let Err(operation) = observer.setup(self, open) {
            observer.setup_failed();
            let cleanup = observer.close(self);
            self.notification_report = Some(observer.report.clone());
            return match cleanup {
                Ok(()) => Err(operation),
                Err(cleanup) => Err(RmError::OperationAndCleanup {
                    operation: Box::new(operation),
                    cleanup: Box::new(cleanup),
                }),
            };
        }
        self.notifications = Some(observer);
        Ok(())
    }

    pub(super) fn notification_report(&self) -> Option<&NotificationReport> {
        self.notifications
            .as_ref()
            .map(|observer| &observer.report)
            .or(self.notification_report.as_ref())
    }

    pub(super) fn notification_lease(&self) -> Option<super::notifications::Lease> {
        self.notifications.as_ref().map(Observer::lease)
    }

    #[cfg(test)]
    pub(super) fn invalidate_notifications(&mut self) {
        self.revoke_notifications(super::notifications::Revocation::ContextLost);
    }

    pub(super) fn revoke_notifications(&mut self, reason: super::notifications::Revocation) {
        if let Some(observer) = self.notifications.as_mut() {
            observer.revoke(reason);
        }
    }

    pub(super) fn poll_notifications(
        &mut self,
        timeout: Duration,
    ) -> Result<NotificationState, RmError> {
        if let Err(error) = self.check_owner() {
            if let Some(observer) = self.notifications.as_mut() {
                observer.revoke(super::notifications::Revocation::ForeignProcess);
            }
            return Err(error);
        }
        self.notifications
            .as_mut()
            .ok_or(RmError::SessionInvalidated {
                reason: "notification observer is not active",
            })?
            .poll(timeout)
    }

    #[cfg(test)]
    pub(super) fn simulate_inherited_owner(&mut self) {
        self.owner = std::process::id().wrapping_add(1);
    }

    pub(super) fn stop_notifications(&mut self) -> Result<(), RmError> {
        if let Err(error) = self.check_owner() {
            self.revoke_notifications(super::notifications::Revocation::ForeignProcess);
            return Err(error);
        }
        let Some(mut observer) = self.notifications.take() else {
            return Ok(());
        };
        let result = observer.close(self);
        self.notifications = Some(observer);
        result
    }

    pub(super) fn free_leaf(&mut self, handle: u32) -> Result<(), RmError> {
        self.check_owned(handle)?;
        if self
            .objects
            .iter()
            .any(|object| object.parent == handle && object.handle != handle)
        {
            return Err(RmError::SessionInvalidated {
                reason: "cannot free an RM object with owned children",
            });
        }
        let index = self
            .objects
            .iter()
            .position(|object| object.handle == handle)
            .unwrap();
        self.free_at(index)
    }

    fn free_at(&mut self, index: usize) -> Result<(), RmError> {
        let root = self.root_handle();
        let object = self.objects.remove(index);
        let mut params = FreeParams {
            h_root: root,
            h_object_parent: object.parent,
            h_object_old: object.handle,
            status: 0,
        };
        self.transport
            .free(&mut params)
            .map_err(|source| RmError::Ioctl {
                request: abi::IOCTL_FREE,
                source,
            })?;
        if params.status != 0 {
            return Err(RmError::FreeFailed {
                handle: object.handle,
                status: params.status,
            });
        }
        Ok(())
    }

    fn cleanup(&mut self) -> Result<(), RmError> {
        self.check_owner()?;
        let mut errors = Vec::new();
        if let Err(error) = self.stop_notifications() {
            errors.push(error);
        }
        while !self.objects.is_empty() {
            if let Err(error) = self.free_at(self.objects.len() - 1) {
                errors.push(error);
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(RmError::Cleanup { errors })
        }
    }
}

impl<T: Transport> Drop for Client<T> {
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
}

fn checked_length(length: usize) -> Result<u32, RmError> {
    u32::try_from(length).map_err(|_| RmError::PayloadTooLarge { length })
}

fn payload_pointer(payload: &mut [u8]) -> u64 {
    if payload.is_empty() {
        0
    } else {
        payload.as_mut_ptr() as u64
    }
}

fn check_allocation(params: &AllocParams) -> Result<(), RmError> {
    if params.status != 0 {
        Err(RmError::AllocFailed {
            class: params.h_class,
            status: params.status,
        })
    } else if params.h_object_new == 0 {
        Err(RmError::InvalidAllocatedHandle { handle: 0 })
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests;
