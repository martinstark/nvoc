//! RM ioctl carrier layouts and request codes for Linux x86_64.
//!
//! Adapted from nv-vf at 64e9db0. Carrier definitions checked against NVIDIA
//! open-gpu-kernel-modules at ca2d03e6fafd4d4b56b383497d931c25b283bfcf (615.78.08):
//! nvos.h, nv_escape.h, and kernel-open/common/inc/nv-ioctl{,-numbers}.h.
//! NVIDIA's license notice is retained in src/rm/NOTICE.

use std::mem::{align_of, offset_of, size_of};

pub(super) const NV01_ROOT: u32 = 0;
pub(super) const NV01_DEVICE_0: u32 = 0x80;
pub(super) const NV20_SUBDEVICE_0: u32 = 0x2080;

// ctrl0000gpu.h, cl0080.h, cl2080.h, and nvlimits.h at the same source revision.
pub(super) const GET_ATTACHED_IDS: u32 = 0x201;
pub(super) const GET_ID_INFO_V2: u32 = 0x205;
pub(super) const GET_PCI_INFO: u32 = 0x21b;
pub(super) const INVALID_GPU_ID: u32 = u32::MAX;
pub(super) const MAX_ATTACHED_GPUS: usize = 32;
pub(super) const MAX_DEVICES: u32 = 32;
pub(super) const MAX_SUBDEVICES: u32 = 8;
pub(super) const DEVICE_ALLOC_SIZE: usize = 56;
pub(super) const SUBDEVICE_ALLOC_SIZE: usize = 4;

const fn iowr<T>(number: u8) -> libc::c_ulong {
    assert!(size_of::<T>() < (1 << 14));
    (3 << 30)
        | ((size_of::<T>() as libc::c_ulong) << 16)
        | ((b'F' as libc::c_ulong) << 8)
        | number as libc::c_ulong
}

/// NVOS64_PARAMETERS. The final word represents the C struct's trailing padding.
#[repr(C)]
#[derive(Default)]
pub(super) struct AllocParams {
    pub h_root: u32,
    pub h_object_parent: u32,
    pub h_object_new: u32,
    pub h_class: u32,
    pub alloc_params: u64,
    pub rights_requested: u64,
    pub params_size: u32,
    pub flags: u32,
    pub status: u32,
    pub reserved: u32,
}

/// NVOS54_PARAMETERS; command payload length is independent of carrier length.
#[repr(C)]
#[derive(Default)]
pub(super) struct ControlParams {
    pub h_client: u32,
    pub h_object: u32,
    pub command: u32,
    pub flags: u32,
    pub params: u64,
    pub params_size: u32,
    pub status: u32,
}

/// NVOS00_PARAMETERS.
#[repr(C)]
#[derive(Default)]
pub(super) struct FreeParams {
    pub h_root: u32,
    pub h_object_parent: u32,
    pub h_object_old: u32,
    pub status: u32,
}

#[repr(C)]
pub(super) struct RegisterFdParams {
    pub ctl_fd: libc::c_int,
}

#[repr(C)]
pub(super) struct OsEventParams {
    pub h_client: u32,
    pub h_device: u32,
    pub fd: u32,
    pub status: u32,
}

#[repr(C)]
pub(super) struct EventAllocParams {
    pub parent_client: u32,
    pub source: u32,
    pub class: u32,
    pub notify_index: u32,
    pub data: u64,
}

#[repr(C)]
pub(super) struct NotificationParams {
    pub event: u32,
    pub action: u32,
    pub notify_state: u8,
    pub padding: [u8; 3],
    pub info32: u32,
    pub info16: u16,
    pub tail_padding: [u8; 2],
}

pub(super) const IOCTL_ALLOC: libc::c_ulong = iowr::<AllocParams>(0x2b);
pub(super) const IOCTL_CONTROL: libc::c_ulong = iowr::<ControlParams>(0x2a);
pub(super) const IOCTL_FREE: libc::c_ulong = iowr::<FreeParams>(0x29);
pub(super) const IOCTL_REGISTER_FD: libc::c_ulong = iowr::<RegisterFdParams>(0xc9);
pub(super) const IOCTL_ALLOC_OS_EVENT: libc::c_ulong = iowr::<OsEventParams>(0xce);
pub(super) const IOCTL_FREE_OS_EVENT: libc::c_ulong = iowr::<OsEventParams>(0xcf);

const _: () = {
    assert!(size_of::<AllocParams>() == 48);
    assert!(align_of::<AllocParams>() == 8);
    assert!(offset_of!(AllocParams, alloc_params) == 16);
    assert!(offset_of!(AllocParams, rights_requested) == 24);
    assert!(offset_of!(AllocParams, params_size) == 32);
    assert!(offset_of!(AllocParams, flags) == 36);
    assert!(offset_of!(AllocParams, status) == 40);
    assert!(offset_of!(AllocParams, reserved) == 44);
    assert!(size_of::<ControlParams>() == 32);
    assert!(align_of::<ControlParams>() == 8);
    assert!(offset_of!(ControlParams, params) == 16);
    assert!(offset_of!(ControlParams, params_size) == 24);
    assert!(offset_of!(ControlParams, status) == 28);
    assert!(size_of::<FreeParams>() == 16);
    assert!(align_of::<FreeParams>() == 4);
    assert!(offset_of!(FreeParams, status) == 12);
    assert!(size_of::<RegisterFdParams>() == 4);
    assert!(align_of::<RegisterFdParams>() == 4);
    assert!(size_of::<OsEventParams>() == 16);
    assert!(align_of::<OsEventParams>() == 4);
    assert!(offset_of!(OsEventParams, status) == 12);
    assert!(size_of::<EventAllocParams>() == 24);
    assert!(align_of::<EventAllocParams>() == 8);
    assert!(offset_of!(EventAllocParams, data) == 16);
    assert!(size_of::<NotificationParams>() == 20);
    assert!(align_of::<NotificationParams>() == 4);
    assert!(offset_of!(NotificationParams, notify_state) == 8);
    assert!(offset_of!(NotificationParams, info32) == 12);
    assert!(offset_of!(NotificationParams, info16) == 16);
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_match_linux_x86_64_carrier_abi() {
        assert_eq!(IOCTL_ALLOC, 0xc030_462b);
        assert_eq!(IOCTL_CONTROL, 0xc020_462a);
        assert_eq!(IOCTL_FREE, 0xc010_4629);
        assert_eq!(IOCTL_REGISTER_FD, 0xc004_46c9);
        assert_eq!(IOCTL_ALLOC_OS_EVENT, 0xc010_46ce);
        assert_eq!(IOCTL_FREE_OS_EVENT, 0xc010_46cf);
    }
}
