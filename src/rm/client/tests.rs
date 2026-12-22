use super::*;
use std::{cell::RefCell, rc::Rc};

#[derive(Clone, Copy)]
enum Failure {
    Os(i32),
    Rm(u32),
}

#[derive(Debug, PartialEq)]
enum Event {
    Allocate {
        parent: u32,
        class: u32,
        length: u32,
        null: bool,
        reserved: u32,
    },
    Control {
        object: u32,
        command: u32,
        length: u32,
        null: bool,
    },
    Free {
        root: u32,
        parent: u32,
        handle: u32,
    },
    Register,
}

#[derive(Default)]
struct State {
    events: Vec<Event>,
    next_handle: u32,
    alloc_failure: Option<(u32, Failure)>,
    control_failure: Option<Failure>,
    free_failures: Vec<(u32, Failure)>,
    register_failure: bool,
    invalid_handle: Option<u32>,
}

#[derive(Clone, Default)]
struct Fake(Rc<RefCell<State>>);

fn apply_failure(failure: Option<Failure>, status: &mut u32) -> io::Result<()> {
    match failure {
        Some(Failure::Os(errno)) => Err(io::Error::from_raw_os_error(errno)),
        Some(Failure::Rm(value)) => {
            *status = value;
            Ok(())
        }
        None => Ok(()),
    }
}

impl Transport for Fake {
    unsafe fn allocate(&self, params: &mut AllocParams) -> io::Result<()> {
        let mut state = self.0.borrow_mut();
        state.events.push(Event::Allocate {
            parent: params.h_object_parent,
            class: params.h_class,
            length: params.params_size,
            null: params.alloc_params == 0,
            reserved: params.reserved,
        });
        let failure = state
            .alloc_failure
            .filter(|(class, _)| *class == params.h_class)
            .map(|(_, f)| f);
        apply_failure(failure, &mut params.status)?;
        if params.status == 0 {
            state.next_handle += 1;
            params.h_object_new = state.invalid_handle.unwrap_or(state.next_handle);
        }
        Ok(())
    }

    unsafe fn control(&self, params: &mut ControlParams) -> io::Result<()> {
        let mut state = self.0.borrow_mut();
        state.events.push(Event::Control {
            object: params.h_object,
            command: params.command,
            length: params.params_size,
            null: params.params == 0,
        });
        apply_failure(state.control_failure, &mut params.status)?;
        if params.status == 0 && params.params_size > 0 {
            // SAFETY: tests provide a live mutable payload through Client::control.
            unsafe { *(params.params as *mut u8) = 0x5a };
        }
        Ok(())
    }

    fn free(&self, params: &mut FreeParams) -> io::Result<()> {
        let mut state = self.0.borrow_mut();
        state.events.push(Event::Free {
            root: params.h_root,
            parent: params.h_object_parent,
            handle: params.h_object_old,
        });
        let failure = state
            .free_failures
            .iter()
            .find(|(h, _)| *h == params.h_object_old)
            .map(|(_, f)| *f);
        apply_failure(failure, &mut params.status)
    }

    fn register_device(&self, _device: BorrowedFd<'_>) -> io::Result<()> {
        let mut state = self.0.borrow_mut();
        state.events.push(Event::Register);
        if state.register_failure {
            Err(io::Error::from_raw_os_error(libc::EINVAL))
        } else {
            Ok(())
        }
    }
}

fn fixture() -> (Client<Fake>, Fake) {
    let fake = Fake::default();
    (Client::from_transport(fake.clone()).unwrap(), fake)
}

fn frees(fake: &Fake) -> Vec<u32> {
    fake.0
        .borrow()
        .events
        .iter()
        .filter_map(|event| {
            if let Event::Free { handle, .. } = event {
                Some(*handle)
            } else {
                None
            }
        })
        .collect()
}

// Tests exercise transport bookkeeping with a fake driver, not real class payloads.
unsafe fn child(client: &mut Client<Fake>, parent: u32, class: u32) -> Result<u32, RmError> {
    unsafe { client.allocate(parent, class, &mut [0; 56]) }
}

#[test]
fn inherited_client_rejects_operations_and_does_not_free_its_owners_objects() {
    let (mut client, fake) = fixture();
    let root = client.root_handle();
    let count = fake.0.borrow().events.len();
    client.owner = client.owner.wrapping_add(1);
    // SAFETY: valid fake payloads; ownership must reject before transport use.
    assert!(unsafe { client.allocate(root, 0, &mut [0; 4]) }.is_err());
    assert!(unsafe { client.control(root, 0, &mut [0; 4]) }.is_err());
    assert!(client
        .register_device(File::open("/dev/null").unwrap().into())
        .is_err());
    assert!(matches!(
        client.close(),
        Err(RmError::SessionInvalidated { .. })
    ));
    assert_eq!(fake.0.borrow().events.len(), count);
}

#[test]
fn root_has_no_payload_and_cleanup_uses_returned_handle() {
    let (client, fake) = fixture();
    let root = client.root_handle();
    assert_eq!(
        fake.0.borrow().events[0],
        Event::Allocate {
            parent: 0,
            class: abi::NV01_ROOT,
            length: 0,
            null: true,
            reserved: 0,
        }
    );
    client.close().unwrap();
    assert_eq!(frees(&fake), [root]);
    assert_eq!(
        fake.0.borrow().events[1],
        Event::Free {
            root,
            parent: root,
            handle: root
        }
    );
}

#[test]
fn children_are_freed_before_parents_without_double_cleanup() {
    let (mut client, fake) = fixture();
    let root = client.root_handle();
    let device = unsafe { child(&mut client, root, 0x80) }.unwrap();
    let subdevice = unsafe { child(&mut client, device, 0x2080) }.unwrap();
    client.close().unwrap();
    assert_eq!(frees(&fake), [subdevice, device, root]);
    let state = fake.0.borrow();
    assert!(state.events.contains(&Event::Free {
        root,
        parent: device,
        handle: subdevice
    }));
    assert!(state.events.contains(&Event::Free {
        root,
        parent: root,
        handle: device
    }));
}

#[test]
fn failed_root_allocation_distinguishes_syscall_and_driver_errors() {
    for failure in [Failure::Os(libc::EACCES), Failure::Rm(0x1f)] {
        let fake = Fake::default();
        fake.0.borrow_mut().alloc_failure = Some((abi::NV01_ROOT, failure));
        let error = match Client::from_transport(fake.clone()) {
            Err(error) => error,
            Ok(_) => panic!("allocation unexpectedly succeeded"),
        };
        match failure {
            Failure::Os(errno) => assert!(
                matches!(error, RmError::Ioctl { request: abi::IOCTL_ALLOC, source } if source.raw_os_error() == Some(errno))
            ),
            Failure::Rm(status) => assert!(
                matches!(error, RmError::AllocFailed { class: abi::NV01_ROOT, status: actual } if actual == status)
            ),
        }
        assert!(frees(&fake).is_empty());
    }
}

#[test]
fn zero_root_handle_is_rejected_without_attempting_to_free_it() {
    let fake = Fake::default();
    fake.0.borrow_mut().invalid_handle = Some(0);
    assert!(matches!(
        Client::from_transport(fake.clone()),
        Err(RmError::InvalidAllocatedHandle { handle: 0 })
    ));
    assert!(frees(&fake).is_empty());
}

#[test]
fn failed_child_setup_keeps_cleanup_active_and_preserves_original_error() {
    for failure in [Failure::Os(libc::EIO), Failure::Rm(0x37)] {
        let fake = Fake::default();
        let setup = || -> Result<(), RmError> {
            let mut client = Client::from_transport(fake.clone())?;
            let root = client.root_handle();
            let device = unsafe { child(&mut client, root, 0x80) }?;
            fake.0.borrow_mut().alloc_failure = Some((0x2080, failure));
            fake.0
                .borrow_mut()
                .free_failures
                .push((device, Failure::Rm(0x99)));
            unsafe { child(&mut client, device, 0x2080) }?;
            Ok(())
        };
        let error = setup().unwrap_err();
        match failure {
            Failure::Os(errno) => assert!(
                matches!(error, RmError::Ioctl { source, .. } if source.raw_os_error() == Some(errno))
            ),
            Failure::Rm(status) => assert!(
                matches!(error, RmError::AllocFailed { class: 0x2080, status: actual } if actual == status)
            ),
        }
        assert_eq!(frees(&fake), [2, 1]);
    }
}

#[test]
fn explicit_close_collects_failures_and_continues_to_root() {
    let (mut client, fake) = fixture();
    let root = client.root_handle();
    let device = unsafe { child(&mut client, root, 0x80) }.unwrap();
    fake.0.borrow_mut().free_failures =
        vec![(device, Failure::Os(libc::EIO)), (root, Failure::Rm(0x1f))];
    let error = client.close().unwrap_err();
    match error {
        RmError::Cleanup { errors } => {
            assert_eq!(errors.len(), 2);
            assert!(
                matches!(&errors[0], RmError::Ioctl { request: abi::IOCTL_FREE, source } if source.raw_os_error() == Some(libc::EIO))
            );
            assert!(
                matches!(errors[1], RmError::FreeFailed { handle, status: 0x1f } if handle == root)
            );
        }
        _ => panic!("expected aggregate cleanup error"),
    }
    assert_eq!(frees(&fake), [device, root]);
}

#[test]
fn control_preserves_response_and_uses_payload_length() {
    let (client, fake) = fixture();
    let root = client.root_handle();
    let mut payload = [0; 128];
    unsafe { client.control(root, 0x201, &mut payload) }.unwrap();
    assert_eq!(payload[0], 0x5a);
    assert_eq!(
        fake.0.borrow().events[1],
        Event::Control {
            object: root,
            command: 0x201,
            length: 128,
            null: false
        }
    );
}

#[test]
fn control_errors_are_not_reported_as_success() {
    let (client, fake) = fixture();
    for failure in [Failure::Os(libc::EPERM), Failure::Rm(0x37)] {
        fake.0.borrow_mut().control_failure = Some(failure);
        let error =
            unsafe { client.control(client.root_handle(), 0x201, &mut [0; 128]) }.unwrap_err();
        match failure {
            Failure::Os(errno) => assert!(
                matches!(error, RmError::Ioctl { request: abi::IOCTL_CONTROL, source } if source.raw_os_error() == Some(errno))
            ),
            Failure::Rm(status) => assert!(
                matches!(error, RmError::ControlFailed { command: 0x201, status: actual } if actual == status)
            ),
        }
    }
}

#[test]
fn foreign_handles_are_rejected_before_transport() {
    let (mut client, fake) = fixture();
    assert!(matches!(
        unsafe { child(&mut client, 0xdead, 0x80) },
        Err(RmError::UnknownObject { handle: 0xdead })
    ));
    assert!(matches!(
        unsafe { client.control(0xdead, 0x201, &mut [0; 128]) },
        Err(RmError::UnknownObject { handle: 0xdead })
    ));
    assert_eq!(fake.0.borrow().events.len(), 1);
}

#[test]
fn invalid_allocated_handles_do_not_corrupt_ownership() {
    let (mut client, fake) = fixture();
    let root = client.root_handle();
    for handle in [0, root] {
        fake.0.borrow_mut().invalid_handle = Some(handle);
        assert!(
            matches!(unsafe { child(&mut client, root, 0x80) }, Err(RmError::InvalidAllocatedHandle { handle: actual }) if actual == handle)
        );
    }
    client.close().unwrap();
    assert_eq!(frees(&fake), [root]);
}

#[test]
fn lengths_are_checked_before_narrowing_and_empty_payloads_are_null() {
    assert_eq!(checked_length(u32::MAX as usize).unwrap(), u32::MAX);
    let length = u32::MAX as usize + 1;
    assert!(
        matches!(checked_length(length), Err(RmError::PayloadTooLarge { length: actual }) if actual == length)
    );
    let (client, fake) = fixture();
    unsafe { client.control(client.root_handle(), 0x201, &mut []) }.unwrap();
    assert!(matches!(
        fake.0.borrow().events[1],
        Event::Control {
            length: 0,
            null: true,
            ..
        }
    ));
}

#[test]
fn registered_descriptors_are_owned_until_client_close() {
    let (mut client, fake) = fixture();
    let device: OwnedFd = File::open("/dev/null").unwrap().into();
    client.register_device(device).unwrap();
    let kept = &client.devices[0];
    assert!(kept.try_clone().is_ok());
    assert!(matches!(fake.0.borrow().events[1], Event::Register));
    client.close().unwrap();
    assert_eq!(frees(&fake), [1]);
}

#[test]
fn failed_registration_does_not_keep_descriptor_or_disarm_cleanup() {
    let (mut client, fake) = fixture();
    fake.0.borrow_mut().register_failure = true;
    let device: OwnedFd = File::open("/dev/null").unwrap().into();
    assert!(
        matches!(client.register_device(device), Err(RmError::Ioctl { request: abi::IOCTL_REGISTER_FD, source }) if source.raw_os_error() == Some(libc::EINVAL))
    );
    assert!(client.devices.is_empty());
    drop(client);
    assert_eq!(frees(&fake), [1]);
}

#[test]
fn native_device_opens_set_close_on_exec() {
    let transport = IoctlTransport::open(Path::new("/dev/null")).unwrap();
    // SAFETY: F_GETFD queries flags on a live, owned descriptor without a pointer argument.
    let flags = unsafe { libc::fcntl(transport.fd.as_raw_fd(), libc::F_GETFD) };
    assert!(flags >= 0);
    assert_ne!(flags & libc::FD_CLOEXEC, 0);
}

#[test]
fn native_ioctl_failure_preserves_errno_and_request() {
    let transport = IoctlTransport::open(Path::new("/dev/null")).unwrap();
    let result = Client::from_transport(transport);
    assert!(
        matches!(result, Err(RmError::Ioctl { request: abi::IOCTL_ALLOC, source }) if source.raw_os_error() == Some(libc::ENOTTY))
    );
}

#[test]
fn os_error_is_available_through_the_error_source() {
    use std::error::Error;
    let error = RmError::Ioctl {
        request: abi::IOCTL_CONTROL,
        source: io::Error::from_raw_os_error(libc::EACCES),
    };
    let source = error.source().unwrap().downcast_ref::<io::Error>().unwrap();
    assert_eq!(source.raw_os_error(), Some(libc::EACCES));
    assert!(error.to_string().contains("0xc020462a"));
}
