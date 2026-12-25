use super::EventSource;
use crate::rm::{abi, RmError};
use std::{
    fs::File,
    io,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::fs::OpenOptionsExt,
    },
    path::Path,
    time::Duration,
};

pub(in crate::rm) struct NativeSource {
    fd: OwnedFd,
}

impl NativeSource {
    pub(in crate::rm) fn open() -> Result<Self, RmError> {
        let path = Path::new("/dev/nvidiactl");
        // nvidia_poll only registers its waitqueue when O_NONBLOCK is absent.
        let fd = File::options()
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC)
            .open(path)
            .map_err(|source| RmError::DeviceOpen {
                path: path.into(),
                source,
            })?
            .into();
        Ok(Self { fd })
    }

    fn ioctl(&self, root: u32, request: libc::c_ulong) -> Result<(), RmError> {
        let fd = self.fd.as_raw_fd() as u32;
        let mut params = abi::OsEventParams {
            h_client: root,
            h_device: 0,
            fd,
            status: u32::MAX,
        };
        // SAFETY: the fixed pointer-free carrier is initialized and lives through the ioctl.
        if unsafe { libc::ioctl(self.fd.as_raw_fd(), request, &mut params) } < 0 {
            return Err(RmError::Ioctl {
                request,
                source: io::Error::last_os_error(),
            });
        }
        if params.status != 0 {
            return Err(RmError::EventIoctlFailed {
                request,
                status: params.status,
            });
        }
        if (params.h_client, params.h_device, params.fd) != (root, 0, fd) {
            return Err(RmError::InvalidResponse {
                command: request as u32,
                reason: "OS-event binding key changed",
            });
        }
        Ok(())
    }
}

impl EventSource for NativeSource {
    fn key(&self) -> u32 {
        self.fd.as_raw_fd() as u32
    }
    fn bind(&mut self, root: u32) -> Result<(), RmError> {
        self.ioctl(root, abi::IOCTL_ALLOC_OS_EVENT)
    }
    fn unbind(&mut self, root: u32) -> Result<(), RmError> {
        self.ioctl(root, abi::IOCTL_FREE_OS_EVENT)
    }
    fn poll(&mut self, timeout: Duration) -> io::Result<i16> {
        let milliseconds = timeout.as_millis().try_into().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "notification poll timeout exceeds i32",
            )
        })?;
        let mut fd = libc::pollfd {
            fd: self.fd.as_raw_fd(),
            events: libc::POLLIN | libc::POLLPRI,
            revents: 0,
        };
        // SAFETY: one live owned descriptor and one initialized pollfd.
        let result = unsafe { libc::poll(&mut fd, 1, milliseconds) };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        if result == 0 && fd.revents != 0 {
            return Err(io::Error::other("poll returned inconsistent readiness"));
        }
        Ok(fd.revents)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, os::fd::FromRawFd};

    #[test]
    fn native_poll_reports_readiness_and_hangup_on_an_owned_cpu_only_descriptor() {
        let mut fds = [-1; 2];
        // SAFETY: two writable descriptor slots, initialized by successful pipe2.
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        // SAFETY: each successful pipe2 descriptor is transferred to exactly one owner.
        let mut source = NativeSource {
            fd: unsafe { OwnedFd::from_raw_fd(fds[0]) },
        };
        let mut write = File::from(unsafe { OwnedFd::from_raw_fd(fds[1]) });
        assert_eq!(source.poll(Duration::ZERO).unwrap(), 0);
        write.write_all(&[1]).unwrap();
        assert_ne!(source.poll(Duration::ZERO).unwrap() & libc::POLLIN, 0);
        drop(write);
        // A child of a parallel test holds a copy of the write end until its exec.
        assert!((0..1000).any(|_| {
            std::thread::sleep(Duration::from_millis(1));
            source.poll(Duration::ZERO).unwrap() & libc::POLLHUP != 0
        }));
        assert!(source.poll(Duration::MAX).is_err());
    }
}
