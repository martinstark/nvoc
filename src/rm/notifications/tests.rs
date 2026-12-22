use super::*;
use crate::rm::abi::{AllocParams, ControlParams, FreeParams};
use std::{
    cell::RefCell,
    collections::{BTreeMap, VecDeque},
    os::fd::BorrowedFd,
    rc::Rc,
};

#[derive(Debug, Clone, PartialEq, Eq)]
enum Call {
    Open,
    Bind(u32, u32),
    Allocate(u32, u32),
    Enable(u32),
    Poll,
    Disable(u32),
    Free(u32),
    Unbind(u32, u32),
    DropSource,
}
#[derive(Clone, Copy)]
enum Failure {
    Os(i32),
    Driver(u32),
}
#[derive(Default)]
struct World {
    calls: Vec<Call>,
    failures: BTreeMap<usize, Failure>,
    next: u32,
    polls: VecDeque<Result<i16, i32>>,
    mutate_event_data: bool,
    mutate_enable_reply: bool,
    source_alive: bool,
}

impl World {
    fn record(&mut self, call: Call) -> Option<Failure> {
        self.calls.push(call);
        self.failures.remove(&self.calls.len())
    }
}

#[derive(Clone, Default)]
struct Fake(Rc<RefCell<World>>);

fn status(failure: Option<Failure>, output: &mut u32) -> io::Result<()> {
    match failure {
        Some(Failure::Os(errno)) => Err(io::Error::from_raw_os_error(errno)),
        Some(Failure::Driver(value)) => {
            *output = value;
            Ok(())
        }
        None => Ok(()),
    }
}

impl Transport for Fake {
    unsafe fn allocate(&self, params: &mut AllocParams) -> io::Result<()> {
        let mut world = self.0.borrow_mut();
        let failure = world.record(Call::Allocate(params.h_object_parent, params.h_class));
        assert_eq!(
            (params.flags, params.reserved, params.rights_requested),
            (0, 0, 0)
        );
        if params.h_class == EVENT_CLASS {
            assert!(world.source_alive);
            assert_eq!(
                (params.h_root, params.h_object_parent, params.params_size),
                (1, 3, 24)
            );
            // SAFETY: the typed observer passed an initialized 24-byte NV0005 buffer.
            let bytes =
                unsafe { std::slice::from_raw_parts_mut(params.alloc_params as *mut u8, 24) };
            assert_eq!(u32::from_le_bytes(bytes[..4].try_into().unwrap()), 1);
            assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), 3);
            assert_eq!(u32::from_le_bytes(bytes[8..12].try_into().unwrap()), 0x79);
            let index = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
            assert_eq!(index & 0xffff_0000, 0x3002_0000);
            assert!(NOTIFICATIONS.contains(&(index & 0xffff)));
            assert_eq!(u64::from_le_bytes(bytes[16..].try_into().unwrap()), 77);
            if world.mutate_event_data {
                bytes[16..].fill(0xa5);
            }
        }
        status(failure, &mut params.status)?;
        if params.status == 0 {
            world.next += 1;
            params.h_object_new = world.next;
        }
        Ok(())
    }
    unsafe fn control(&self, params: &mut ControlParams) -> io::Result<()> {
        assert_eq!(
            (
                params.h_client,
                params.h_object,
                params.command,
                params.flags,
                params.params_size
            ),
            (1, 3, SET_NOTIFICATION, 0, 20)
        );
        // SAFETY: the observer always passes a live initialized 20-byte control payload.
        let bytes = unsafe { std::slice::from_raw_parts_mut(params.params as *mut u8, 20) };
        let id = u32::from_le_bytes(bytes[..4].try_into().unwrap());
        let action = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        assert!(NOTIFICATIONS.contains(&id));
        assert!(bytes[8..].iter().all(|&value| value == 0));
        let call = match action {
            2 => Call::Enable(id),
            0 => Call::Disable(id),
            _ => panic!("unexpected action"),
        };
        let mut world = self.0.borrow_mut();
        assert!(world.source_alive);
        let failure = world.record(call);
        status(failure, &mut params.status)?;
        if action == 2 && world.mutate_enable_reply {
            bytes[0] ^= 1;
        }
        Ok(())
    }
    fn free(&self, params: &mut FreeParams) -> io::Result<()> {
        let mut world = self.0.borrow_mut();
        if params.h_object_old >= 4 {
            assert!(world.source_alive, "descriptor dropped before event free");
        }
        let failure = world.record(Call::Free(params.h_object_old));
        status(failure, &mut params.status)
    }
    fn register_device(&self, _: BorrowedFd<'_>) -> io::Result<()> {
        panic!("fake observer never opens a GPU node")
    }
}

struct Source(Fake);
impl Source {
    fn ioctl(&self, root: u32, request: libc::c_ulong, call: Call) -> Result<(), RmError> {
        assert_eq!(root, 1);
        match self.0 .0.borrow_mut().record(call) {
            Some(Failure::Os(errno)) => Err(RmError::Ioctl {
                request,
                source: io::Error::from_raw_os_error(errno),
            }),
            Some(Failure::Driver(status)) => Err(RmError::EventIoctlFailed { request, status }),
            None => Ok(()),
        }
    }
}
impl EventSource for Source {
    fn key(&self) -> u32 {
        77
    }
    fn bind(&mut self, root: u32) -> Result<(), RmError> {
        self.ioctl(root, abi::IOCTL_ALLOC_OS_EVENT, Call::Bind(root, 77))
    }
    fn unbind(&mut self, root: u32) -> Result<(), RmError> {
        self.ioctl(root, abi::IOCTL_FREE_OS_EVENT, Call::Unbind(root, 77))
    }
    fn poll(&mut self, _: Duration) -> io::Result<i16> {
        let mut world = self.0 .0.borrow_mut();
        if let Some(failure) = world.record(Call::Poll) {
            let errno = match failure {
                Failure::Os(errno) => errno,
                _ => panic!("poll is an OS call"),
            };
            return Err(io::Error::from_raw_os_error(errno));
        }
        // Like NVIDIA's data-less poll: observing readiness consumes the bit.
        world
            .polls
            .pop_front()
            .unwrap_or(Ok(0))
            .map_err(io::Error::from_raw_os_error)
    }
}
impl Drop for Source {
    fn drop(&mut self) {
        let mut world = self.0 .0.borrow_mut();
        world.source_alive = false;
        world.calls.push(Call::DropSource);
    }
}

fn fixture() -> (Client<Fake>, Fake) {
    let fake = Fake::default();
    let mut client = Client::from_transport(fake.clone()).unwrap();
    // SAFETY: injected allocation payloads never reach a real driver.
    let device = unsafe { client.allocate(1, abi::NV01_DEVICE_0, &mut [0; 56]) }.unwrap();
    let subdevice =
        unsafe { client.allocate(device, abi::NV20_SUBDEVICE_0, &mut 2_u32.to_le_bytes()) }
            .unwrap();
    assert_eq!(subdevice, 3);
    (client, fake)
}
fn start(client: &mut Client<Fake>, fake: &Fake) -> Result<(), RmError> {
    let fake = fake.clone();
    client.start_notifications(3, 2, move || {
        if let Some(Failure::Os(errno)) = fake.0.borrow_mut().record(Call::Open) {
            return Err(RmError::DeviceOpen {
                path: "fake-notification".into(),
                source: io::Error::from_raw_os_error(errno),
            });
        }
        fake.0.borrow_mut().source_alive = true;
        Ok(Box::new(Source(fake)))
    })
}

#[test]
fn setup_binds_fixed_dataless_events_then_polls_and_tears_down_before_device_objects() {
    let (mut client, fake) = fixture();
    fake.0.borrow_mut().mutate_event_data = true;
    start(&mut client, &fake).unwrap();
    let report = client.notification_report().unwrap();
    assert_eq!(report.state, State::Armed);
    let json = serde_json::to_value(report).unwrap();
    assert_eq!(json["qualification"], "unqualified");
    assert_eq!(json["write_support"], "disabled");
    assert_eq!(
        fake.0.borrow().calls[3..6],
        [
            Call::Open,
            Call::Bind(1, 77),
            Call::Allocate(3, EVENT_CLASS)
        ]
    );
    assert_eq!(
        &fake.0.borrow().calls[11..17],
        &NOTIFICATIONS.map(Call::Enable)
    );
    assert_eq!(fake.0.borrow().calls[17], Call::Poll);
    client.stop_notifications().unwrap();
    assert_eq!(client.notification_report().unwrap().state, State::Closed);
    let calls = fake.0.borrow().calls.clone();
    let tail: Vec<_> = NOTIFICATIONS
        .into_iter()
        .rev()
        .map(Call::Disable)
        .chain((4..=9).rev().map(Call::Free))
        .chain([Call::Unbind(1, 77), Call::DropSource])
        .collect();
    assert_eq!(&calls[18..], tail);
    client.stop_notifications().unwrap();
    assert_eq!(fake.0.borrow().calls, calls);
    client.close().unwrap();
    assert_eq!(
        &fake.0.borrow().calls[calls.len()..],
        [Call::Free(3), Call::Free(2), Call::Free(1)]
    );
}

#[test]
fn every_setup_failure_cleans_partial_resources_and_consumes_the_attempt() {
    // Open, bind, six allocations, six enable attempts, and the initial poll.
    for step in 4..=18 {
        let (mut client, fake) = fixture();
        fake.0
            .borrow_mut()
            .failures
            .insert(step, Failure::Os(libc::EIO));
        assert!(start(&mut client, &fake).is_err(), "step {step}");
        let report = client.notification_report().unwrap();
        assert_eq!(report.state, State::Closed);
        assert!(report.revoked_by.is_some());
        let report = serde_json::to_value(report).unwrap();
        assert!(report["records"]
            .as_array()
            .unwrap()
            .iter()
            .any(|record| record["os_errno"] == libc::EIO));
        assert!(!fake.0.borrow().source_alive);
        let before = fake.0.borrow().calls.len();
        assert!(start(&mut client, &fake).is_err());
        assert_eq!(fake.0.borrow().calls.len(), before);
        client.close().unwrap();
        let world = fake.0.borrow();
        assert!(world.failures.is_empty());
        let frees: Vec<_> = world
            .calls
            .iter()
            .filter_map(|call| {
                if let Call::Free(handle) = call {
                    Some(*handle)
                } else {
                    None
                }
            })
            .collect();
        let unique: std::collections::BTreeSet<_> = frees.iter().copied().collect();
        assert_eq!(
            frees.len(),
            unique.len(),
            "double free at setup step {step}"
        );
        assert_eq!(&frees[frees.len() - 3..], [3, 2, 1]);
        if step >= 5 {
            assert!(world.calls.contains(&Call::Unbind(1, 77)));
        }
    }
}

#[test]
fn readiness_initially_or_after_setup_is_permanent_even_when_poll_consumes_it() {
    for initial in [false, true] {
        for mask in [
            libc::POLLIN,
            libc::POLLPRI,
            libc::POLLERR,
            libc::POLLHUP,
            libc::POLLNVAL,
            libc::POLLOUT,
        ] {
            let (mut client, fake) = fixture();
            if initial {
                fake.0.borrow_mut().polls.push_back(Ok(mask));
            }
            start(&mut client, &fake).unwrap();
            if !initial {
                fake.0.borrow_mut().polls.push_back(Ok(mask));
            }
            assert_eq!(
                client.poll_notifications(Duration::ZERO).unwrap(),
                State::Revoked
            );
            assert_eq!(
                client.notification_report().unwrap().revoked_by,
                Some(Revocation::Readiness { revents: mask })
            );
            let before = fake.0.borrow().calls.len();
            assert_eq!(
                client.poll_notifications(Duration::ZERO).unwrap(),
                State::Revoked
            );
            assert_eq!(
                fake.0.borrow().calls.len(),
                before,
                "terminal state polled again"
            );
            client.close().unwrap();
        }
    }
}

#[test]
fn polling_errors_including_interruption_latch_and_keep_the_original_errno() {
    for errno in [libc::EIO, libc::EINTR, libc::EBADF] {
        let (mut client, fake) = fixture();
        start(&mut client, &fake).unwrap();
        fake.0.borrow_mut().polls.push_back(Err(errno));
        assert!(
            matches!(client.poll_notifications(Duration::ZERO),Err(RmError::Environment{source,..}) if source.raw_os_error()==Some(errno))
        );
        assert_eq!(
            client.notification_report().unwrap().revoked_by,
            Some(Revocation::PollError)
        );
        assert_eq!(
            client.poll_notifications(Duration::ZERO).unwrap(),
            State::Revoked
        );
        client.close().unwrap();
    }
}

#[test]
fn setup_driver_statuses_are_distinct_from_os_errors() {
    for step in [5, 6, 12] {
        let (mut client, fake) = fixture();
        fake.0
            .borrow_mut()
            .failures
            .insert(step, Failure::Driver(0x56));
        let error = start(&mut client, &fake).unwrap_err();
        match step {
            5 => assert!(matches!(
                error,
                RmError::EventIoctlFailed {
                    request: abi::IOCTL_ALLOC_OS_EVENT,
                    status: 0x56
                }
            )),
            6 => assert!(matches!(
                error,
                RmError::AllocFailed {
                    class: EVENT_CLASS,
                    status: 0x56
                }
            )),
            12 => assert!(matches!(
                error,
                RmError::ControlFailed {
                    command: SET_NOTIFICATION,
                    status: 0x56
                }
            )),
            _ => unreachable!(),
        }
        let report = serde_json::to_value(client.notification_report().unwrap()).unwrap();
        assert!(report["records"]
            .as_array()
            .unwrap()
            .iter()
            .any(|record| record["driver_status"] == 0x56 && record["os_errno"].is_null()));
        client.close().unwrap();
    }
}

#[test]
fn setup_and_multiple_cleanup_errors_are_all_preserved_without_retrying_frees() {
    let (mut client, fake) = fixture();
    for (step, failure) in [
        (12, Failure::Driver(0x1f)),
        (13, Failure::Os(libc::EIO)),
        (14, Failure::Driver(0x56)),
        (20, Failure::Os(libc::EINVAL)),
    ] {
        fake.0.borrow_mut().failures.insert(step, failure);
    }
    let error = start(&mut client, &fake).unwrap_err();
    assert!(
        matches!(error, RmError::OperationAndCleanup { operation, cleanup }
        if matches!(*operation, RmError::ControlFailed { command: SET_NOTIFICATION, status: 0x1f })
        && matches!(cleanup.as_ref(), RmError::Cleanup { errors } if errors.len() == 3))
    );
    let report = serde_json::to_value(client.notification_report().unwrap()).unwrap();
    assert_eq!(
        report["records"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|record| !record["error"].is_null())
            .count(),
        4
    );
    assert!(!fake.0.borrow().source_alive);
    let before = fake.0.borrow().calls.len();
    client.close().unwrap();
    assert_eq!(
        &fake.0.borrow().calls[before..],
        [Call::Free(3), Call::Free(2), Call::Free(1)]
    );
}

#[test]
fn teardown_attempts_all_stages_and_retains_os_and_driver_failures() {
    let (mut client, fake) = fixture();
    start(&mut client, &fake).unwrap();
    let base = fake.0.borrow().calls.len();
    for (offset, failure) in [
        (1, Failure::Os(libc::EIO)),
        (7, Failure::Driver(0x1f)),
        (13, Failure::Driver(0x56)),
    ] {
        fake.0.borrow_mut().failures.insert(base + offset, failure);
    }
    let error = client.stop_notifications().unwrap_err();
    assert!(matches!(error,RmError::Cleanup{errors} if errors.len()==3));
    let report = serde_json::to_value(client.notification_report().unwrap()).unwrap();
    assert!(report.to_string().contains("\"driver_status\":31"));
    assert!(report.to_string().contains("\"driver_status\":86"));
    assert!(!fake.0.borrow().source_alive);
    let before = fake.0.borrow().calls.len();
    client.close().unwrap();
    assert_eq!(
        &fake.0.borrow().calls[before..],
        [Call::Free(3), Call::Free(2), Call::Free(1)]
    );
}

#[test]
fn invalid_target_profile_and_repeated_setup_never_open_an_event_source() {
    let (mut client, fake) = fixture();
    for (handle, instance) in [(1, 0), (2, 0), (0xdead, 0), (3, 0), (3, 8)] {
        assert!(client
            .start_notifications(handle, instance, || panic!(
                "invalid target opened a source"
            ))
            .is_err());
    }
    start(&mut client, &fake).unwrap();
    assert!(
        client.free_leaf(3).is_err(),
        "parent with event children was freed"
    );
    assert!(start(&mut client, &fake).is_err());
    client.close().unwrap();
}

#[test]
fn mutated_successful_enable_reply_triggers_cleanup_of_the_attempted_notification() {
    let (mut client, fake) = fixture();
    fake.0.borrow_mut().mutate_enable_reply = true;
    assert!(matches!(
        start(&mut client, &fake),
        Err(RmError::InvalidResponse { .. })
    ));
    assert!(fake.0.borrow().calls.contains(&Call::Disable(157)));
    client.close().unwrap();
}

#[test]
fn drop_performs_cleanup_but_foreign_process_use_and_cleanup_dispatch_nothing() {
    let (mut client, fake) = fixture();
    start(&mut client, &fake).unwrap();
    drop(client);
    assert_eq!(fake.0.borrow().calls.last(), Some(&Call::Free(1)));
    let (mut client, fake) = fixture();
    start(&mut client, &fake).unwrap();
    let count = fake.0.borrow().calls.len();
    client.simulate_inherited_owner();
    assert!(client.poll_notifications(Duration::ZERO).is_err());
    assert_eq!(
        client.notification_report().unwrap().revoked_by,
        Some(Revocation::ForeignProcess)
    );
    assert!(client.close().is_err());
    assert_eq!(&fake.0.borrow().calls[count..], [Call::DropSource]);
}
