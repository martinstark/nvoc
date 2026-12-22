use super::*;
use crate::rm::{
    abi::{self, AllocParams, ControlParams, FreeParams},
    client::Client,
    device::PciAddress,
};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    io,
    os::fd::BorrowedFd,
    rc::Rc,
};

// Synthetic v35 responses, not hardware captures. Layout source: LACT #1158 at
// 5deeab4, driver 610.57.04. Literal offsets keep the fixture independent of codecs.
fn responses() -> (Vec<u8>, Vec<u8>) {
    let mask = (1u32 << 5) | (1u32 << 31);
    let mut info = vec![0; 0x3030];
    let mut control = vec![0; 0x83c];
    put_u32(&mut info, 4, mask);
    put_u32(&mut control, 4, mask);
    for (slot, id, frequency, voltage) in [
        (5usize, 1u32, -123_456i32, 20_123i32),
        (31, 2, 100_000, -5_000),
    ] {
        let base = 0x30 + slot * 0x180;
        info[base] = 0x10;
        put_u32(&mut info, base + 4, 1 << id);
        info[base + 0x26..base + 0x28].copy_from_slice(&(-1000i16).to_le_bytes());
        info[base + 0x28..base + 0x2c].copy_from_slice(&1000i32.to_le_bytes());
        let base = 0x3c + slot * 0x40;
        control[base] = 0x10;
        control[base + 12..base + 16].copy_from_slice(&frequency.to_le_bytes());
        control[base + 20..base + 24].copy_from_slice(&voltage.to_le_bytes());
    }
    info[0x2f] = 0xa5;
    control[0x3b] = 0x5a;
    (info, control)
}

fn put_u32(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

struct RecordedQuery {
    command: u32,
    request: Vec<u8>,
    response: Vec<u8>,
}

struct State {
    info: Vec<u8>,
    control: Vec<u8>,
    queries: Vec<(u32, Vec<u8>)>,
    next_handle: u32,
    freed: Vec<u32>,
    failure: Option<(u32, Option<u32>, bool)>,
    cleanup_failure: bool,
    frequencies: [u32; 2],
    bad_measurement_mask: bool,
    unwritten_measurement: bool,
    replay: Option<VecDeque<RecordedQuery>>,
    reset_byte: u8,
    reset_status: u32,
    instances: Instances,
}

#[derive(Clone)]
struct Fake(Rc<RefCell<State>>);

impl Fake {
    fn new() -> Self {
        let (info, control) = responses();
        Self(Rc::new(RefCell::new(State {
            info,
            control,
            queries: Vec::new(),
            next_handle: 0,
            freed: Vec::new(),
            failure: None,
            cleanup_failure: false,
            frequencies: [2_400_123, 1_800_456],
            bad_measurement_mask: false,
            unwritten_measurement: false,
            replay: None,
            reset_byte: 0,
            reset_status: 0,
            instances: Instances {
                gpu_id: 0x123,
                device: 5,
                subdevice: 2,
            },
        })))
    }
}

impl Transport for Fake {
    unsafe fn allocate(&self, params: &mut AllocParams) -> io::Result<()> {
        let mut state = self.0.borrow_mut();
        state.next_handle += 1;
        params.h_object_new = state.next_handle;
        Ok(())
    }

    unsafe fn control(&self, params: &mut ControlParams) -> io::Result<()> {
        let identity_query = matches!(
            params.command,
            abi::GET_ATTACHED_IDS | abi::GET_PCI_INFO | abi::GET_ID_INFO_V2
        );
        assert_eq!(params.h_object, if identity_query { 1 } else { 3 });
        // SAFETY: query() passes a live mutable array through Client::control.
        let bytes = unsafe {
            std::slice::from_raw_parts_mut(params.params as *mut u8, params.params_size as usize)
        };
        let mut state = self.0.borrow_mut();
        state.queries.push((params.command, bytes.to_vec()));
        if let Some(replay) = state.replay.as_mut().filter(|_| !identity_query) {
            let RecordedQuery {
                command,
                request,
                response,
            } = replay.pop_front().expect("unexpected extra query");
            assert_eq!(params.command, command);
            assert_eq!(bytes, request);
            bytes.copy_from_slice(&response);
            return Ok(());
        }
        if let Some((command, mask, os_error)) = state.failure {
            if command == params.command && mask.is_none_or(|mask| read_u32(bytes, 0) == mask) {
                if os_error {
                    return Err(io::Error::from_raw_os_error(libc::EIO));
                }
                params.status = 0x1f;
                return Ok(());
            }
        }
        match params.command {
            abi::GET_ATTACHED_IDS => {
                bytes.fill(0xff);
                put_u32(bytes, 0, state.instances.gpu_id);
            }
            abi::GET_PCI_INFO => {
                put_u32(bytes, 4, 0);
                bytes[8..10].copy_from_slice(&1u16.to_le_bytes());
                bytes[10..12].copy_from_slice(&0u16.to_le_bytes());
            }
            abi::GET_ID_INFO_V2 => {
                put_u32(bytes, 4, 0);
                put_u32(bytes, 8, state.instances.device);
                put_u32(bytes, 12, state.instances.subdevice);
            }
            crate::rm::held::GET_RESET_STATUS => {
                assert_eq!(bytes, [0xff]);
                params.status = state.reset_status;
                bytes[0] = state.reset_byte;
            }
            GET_INFO => bytes.copy_from_slice(&state.info),
            GET_CONTROL => bytes.copy_from_slice(&state.control),
            MEASURE_FREQ => {
                assert_eq!(bytes.len(), 8);
                let mask = read_u32(bytes, 0);
                let frequency = match mask {
                    2 => state.frequencies[0],
                    4 => state.frequencies[1],
                    _ => panic!("unexpected measured domain"),
                };
                if state.bad_measurement_mask {
                    put_u32(bytes, 0, 0);
                }
                if !state.unwritten_measurement {
                    put_u32(bytes, 4, frequency);
                }
            }
            command => panic!("discovery submitted an unexpected command: {command:#x}"),
        }
        Ok(())
    }

    fn free(&self, params: &mut FreeParams) -> io::Result<()> {
        let mut state = self.0.borrow_mut();
        state.freed.push(params.h_object_old);
        if state.cleanup_failure && params.h_object_old == 1 {
            params.status = 0x42;
        }
        Ok(())
    }

    fn register_device(&self, _: BorrowedFd<'_>) -> io::Result<()> {
        panic!("fixture does not open a native GPU node")
    }
}

mod held;

fn mapped(fake: &Fake) -> MappedDevice<Fake> {
    let mut client = Client::from_transport(fake.clone()).unwrap();
    let root = client.root_handle();
    // SAFETY: these pointer-free allocation payloads are consumed only by Fake.
    let device = unsafe { client.allocate(root, abi::NV01_DEVICE_0, &mut [0; 56]) }.unwrap();
    // SAFETY: as above, no real RM allocation is submitted.
    let subdevice = unsafe { client.allocate(device, abi::NV20_SUBDEVICE_0, &mut [0; 4]) }.unwrap();
    MappedDevice {
        pci_id: Some(0x2b85_10de),
        client,
        device_handle: device,
        subdevice_handle: subdevice,
        identity: DeviceIdentity {
            uuid: "GPU-fixture".into(),
            pci: PciAddress {
                domain: 0,
                bus: 1,
                slot: 0,
                function: 0,
            },
            minor: 9,
            vbios: "fixture".into(),
        },
        instances: Instances {
            gpu_id: 0x123,
            device: 5,
            subdevice: 2,
        },
    }
}

fn capture(fake: &Fake) -> Result<Snapshot, RmError> {
    discover_with_driver("615.78.08", || Ok(mapped(fake)))
}
#[test]
fn exact_profiles_are_selected_before_opening_any_rm_session() {
    for version in ["555.42.02", "610.57.05", "615.78.08-extra", "616.1", ""] {
        let opened = Cell::new(false);
        let fake = Fake::new();
        let result = discover_with_driver(version, || {
            opened.set(true);
            Ok(mapped(&fake))
        });
        assert!(
            matches!(result, Err(RmError::UnsupportedDriver { version: actual }) if actual == version)
        );
        assert!(!opened.get());
        assert!(fake.0.borrow().queries.is_empty());
    }
    assert_eq!(
        ReadProfile::for_driver("610.57.04").unwrap(),
        ReadProfile::R610
    );
    assert_eq!(
        ReadProfile::for_driver("615.78.08").unwrap(),
        ReadProfile::R615Candidate
    );
}

#[test]
fn slot_masks_and_domain_ids_are_distinct_and_signed_units_are_exact() {
    let fake = Fake::new();
    let snapshot = capture(&fake).unwrap();
    assert_eq!(snapshot.domain_mask, (1 << 5) | (1 << 31));
    assert_eq!(snapshot.profile, ReadProfile::R615Candidate);
    assert_eq!(
        (snapshot.domains[0].slot, snapshot.domains[0].id),
        (5, Some(1))
    );
    assert_eq!(
        (snapshot.domains[1].slot, snapshot.domains[1].id),
        (31, Some(2))
    );
    assert_eq!(snapshot.domains[0].offset_range_mhz, Some((-1000, 1000)));
    assert_eq!(
        snapshot.domains[0].offsets,
        Some(Offsets {
            frequency_khz: -123_456,
            msvdd_request_uv: Some(20_123)
        })
    );
    assert_eq!(
        snapshot.domains[1].offsets,
        Some(Offsets {
            frequency_khz: 100_000,
            msvdd_request_uv: Some(-5_000)
        })
    );
    assert!(matches!(
        snapshot.domains[0].measured_khz,
        Some(Ok(2_400_123))
    ));
    assert!(matches!(
        snapshot.domains[1].measured_khz,
        Some(Ok(1_800_456))
    ));
    assert_eq!(snapshot.identity.minor, 9);
    assert_eq!(snapshot.instances.device, 5);
}

#[test]
fn reads_only_three_command_kinds_and_seeds_control_with_discovered_mask() {
    let fake = Fake::new();
    capture(&fake).unwrap();
    let state = fake.0.borrow();
    assert_eq!(
        state.queries.iter().map(|q| q.0).collect::<Vec<_>>(),
        [GET_INFO, GET_CONTROL, MEASURE_FREQ, MEASURE_FREQ]
    );
    assert_eq!(state.queries[0].1.len(), 0x3030);
    assert!(state.queries[0].1.iter().all(|&b| b == 0));
    let request = &state.queries[1].1;
    assert_eq!(request.len(), 0x83c);
    assert_eq!(read_u32(request, 4), (1 << 5) | (1 << 31));
    assert!(request[..4]
        .iter()
        .chain(request[8..].iter())
        .all(|&b| b == 0));
    assert_eq!(read_u32(&state.queries[2].1, 0), 2);
    assert_eq!(read_u32(&state.queries[3].1, 0), 4);
    assert_eq!(state.freed, [3, 2, 1]);
}

#[test]
fn raw_responses_are_retained_without_reconstructing_reserved_bytes() {
    let fake = Fake::new();
    let snapshot = capture(&fake).unwrap();
    let state = fake.0.borrow();
    assert_eq!(snapshot.raw_info(), state.info);
    assert_eq!(snapshot.raw_control(), state.control);
    assert_eq!(snapshot.raw_info()[0x2f], 0xa5);
    assert_eq!(snapshot.raw_control()[0x3b], 0x5a);
}

#[test]
fn unknown_and_legacy_types_remain_opaque_even_with_plausible_fields() {
    for object_type in [0, 0x0b, 0xff] {
        let fake = Fake::new();
        fake.0.borrow_mut().info[0x30 + 5 * 0x180] = object_type;
        let snapshot = capture(&fake).unwrap();
        let opaque = &snapshot.domains[0];
        assert_eq!(opaque.object_type, object_type);
        assert!(
            opaque.id.is_none()
                && opaque.offset_range_mhz.is_none()
                && opaque.offsets.is_none()
                && opaque.measured_khz.is_none()
        );
        assert_eq!(fake.0.borrow().queries.len(), 3);
        assert_eq!(read_u32(&fake.0.borrow().queries[2].1, 0), 4);
    }
}

#[test]
fn truncated_and_oversized_blocks_are_rejected_before_reading_fields() {
    for length in [0, 0x302f, 0x3031] {
        assert!(matches!(
            decode_info(&vec![0; length]),
            Err(RmError::InvalidResponse {
                command: GET_INFO,
                ..
            })
        ));
    }
    let (info, _) = responses();
    for length in [0, 0x83b, 0x83d] {
        let (mask, mut domains) = decode_info(&info).unwrap();
        assert!(matches!(
            decode_control(mask, &mut domains, &vec![0; length]),
            Err(RmError::InvalidResponse {
                command: GET_CONTROL,
                ..
            })
        ));
    }
}

#[test]
fn empty_mask_missing_identity_multi_bit_identity_and_duplicates_are_rejected() {
    for case in 0..4 {
        let (mut info, _) = responses();
        match case {
            0 => put_u32(&mut info, 4, 0),
            1 => put_u32(&mut info, 0x30 + 5 * 0x180 + 4, 0),
            2 => put_u32(&mut info, 0x30 + 5 * 0x180 + 4, 3),
            _ => put_u32(&mut info, 0x30 + 31 * 0x180 + 4, 2),
        }
        assert!(matches!(
            decode_info(&info),
            Err(RmError::InvalidResponse {
                command: GET_INFO,
                ..
            })
        ));
    }
}

#[test]
fn ranges_require_order_zero_and_representable_khz() {
    for (min, max) in [(1i16, 1000i32), (-1000, -1), (-1000, i32::MAX)] {
        let (mut info, _) = responses();
        let base = 0x30 + 5 * 0x180;
        info[base + 0x26..base + 0x28].copy_from_slice(&min.to_le_bytes());
        info[base + 0x28..base + 0x2c].copy_from_slice(&max.to_le_bytes());
        assert!(matches!(
            decode_info(&info),
            Err(RmError::InvalidResponse {
                command: GET_INFO,
                ..
            })
        ));
    }
    let (mut info, _) = responses();
    info[0x30 + 5 * 0x180 + 0x26..0x30 + 5 * 0x180 + 0x2c].fill(0);
    let (_, domains) = decode_info(&info).unwrap();
    assert_eq!(domains[0].offset_range_mhz, Some((0, 0)));
}

#[test]
fn control_masks_object_types_and_offset_modes_must_match() {
    for case in 0..3 {
        let (info, mut control) = responses();
        match case {
            0 => put_u32(&mut control, 4, 1),
            1 => control[0x3c + 5 * 0x40] = 0x0b,
            _ => control[0x3c + 5 * 0x40 + 8] = 1,
        }
        let (mask, mut domains) = decode_info(&info).unwrap();
        assert!(matches!(
            decode_control(mask, &mut domains, &control),
            Err(RmError::InvalidResponse {
                command: GET_CONTROL,
                ..
            })
        ));
    }
}

#[test]
fn query_errors_abort_and_free_every_object() {
    for command in [GET_INFO, GET_CONTROL] {
        for os_error in [false, true] {
            let fake = Fake::new();
            fake.0.borrow_mut().failure = Some((command, None, os_error));
            let error = capture(&fake).unwrap_err();
            if os_error {
                assert!(
                    matches!(error, RmError::Ioctl { source, .. } if source.raw_os_error() == Some(libc::EIO))
                );
            } else {
                assert!(
                    matches!(error, RmError::ControlFailed { command: actual, status: 0x1f } if actual == command)
                );
            }
            assert_eq!(fake.0.borrow().freed, [3, 2, 1]);
            assert_eq!(
                fake.0.borrow().queries.len(),
                if command == GET_INFO { 1 } else { 2 }
            );
        }
    }
}

#[test]
fn measurement_failures_are_field_specific_and_do_not_discard_controls() {
    for os_error in [false, true] {
        let fake = Fake::new();
        fake.0.borrow_mut().failure = Some((MEASURE_FREQ, Some(2), os_error));
        let snapshot = capture(&fake).unwrap();
        assert!(snapshot.domains[0].offsets.is_some());
        if os_error {
            assert!(matches!(&snapshot.domains[0].measured_khz,
                Some(Err(RmError::Ioctl { source, .. })) if source.raw_os_error() == Some(libc::EIO)));
        } else {
            assert!(matches!(
                snapshot.domains[0].measured_khz,
                Some(Err(RmError::ControlFailed {
                    command: MEASURE_FREQ,
                    status: 0x1f
                }))
            ));
        }
        assert!(matches!(
            snapshot.domains[1].measured_khz,
            Some(Ok(1_800_456))
        ));
        assert_eq!(fake.0.borrow().freed, [3, 2, 1]);
    }
}

#[test]
fn zero_measured_clock_is_valid_but_unwritten_or_wrong_domain_results_are_not() {
    let fake = Fake::new();
    fake.0.borrow_mut().frequencies[0] = 0;
    assert!(matches!(
        capture(&fake).unwrap().domains[0].measured_khz,
        Some(Ok(0))
    ));
    for wrong_domain in [false, true] {
        let fake = Fake::new();
        {
            let mut state = fake.0.borrow_mut();
            state.bad_measurement_mask = wrong_domain;
            state.unwritten_measurement = !wrong_domain;
        }
        assert!(matches!(
            capture(&fake).unwrap().domains[0].measured_khz,
            Some(Err(RmError::InvalidResponse {
                command: MEASURE_FREQ,
                ..
            }))
        ));
    }
}

#[test]
fn cleanup_errors_are_reported_and_do_not_replace_an_operation_error() {
    let fake = Fake::new();
    fake.0.borrow_mut().cleanup_failure = true;
    assert!(matches!(capture(&fake), Err(RmError::Cleanup { .. })));
    let fake = Fake::new();
    {
        let mut state = fake.0.borrow_mut();
        state.cleanup_failure = true;
        state.failure = Some((GET_INFO, None, false));
    }
    let error = capture(&fake).unwrap_err();
    match error {
        RmError::OperationAndCleanup { operation, cleanup } => {
            assert!(matches!(
                *operation,
                RmError::ControlFailed {
                    command: GET_INFO,
                    ..
                }
            ));
            assert!(matches!(*cleanup, RmError::Cleanup { .. }));
        }
        _ => panic!("expected operation and cleanup errors"),
    }
    assert_eq!(fake.0.borrow().freed, [3, 2, 1]);
}
