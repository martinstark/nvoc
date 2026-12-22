use super::*;
use crate::rm::abi::{AllocParams, ControlParams, FreeParams};
use std::{cell::RefCell, io, os::fd::BorrowedFd, rc::Rc};

#[derive(Clone)]
struct Gpu {
    id: u32,
    domain: u32,
    bus: u16,
    slot: u16,
    device: u32,
    subdevice: u32,
    flags: u32,
}

#[derive(Debug)]
enum Event {
    Allocate {
        class: u32,
        parent: u32,
        bytes: Vec<u8>,
    },
    Query(u32),
    Open(PathBuf),
    Register,
    Free(u32),
}

#[derive(Clone, Copy)]
enum Failure {
    Os,
    Status,
}

struct State {
    gpus: Vec<Gpu>,
    attached_override: Option<Vec<u32>>,
    fail_query: Option<(u32, Failure)>,
    fail_class: Option<u32>,
    fail_register: bool,
    fail_open: bool,
    fail_free: bool,
    bad_echo: bool,
    next_handle: u32,
    events: Vec<Event>,
}

#[derive(Clone)]
struct Fake(Rc<RefCell<State>>);

impl Transport for Fake {
    unsafe fn allocate(&self, params: &mut AllocParams) -> io::Result<()> {
        let bytes = if params.params_size == 0 {
            Vec::new()
        } else {
            // SAFETY: the tested factory supplies a live array of exactly params_size bytes.
            unsafe {
                std::slice::from_raw_parts(
                    params.alloc_params as *const u8,
                    params.params_size as usize,
                )
            }
            .to_vec()
        };
        let mut state = self.0.borrow_mut();
        state.events.push(Event::Allocate {
            class: params.h_class,
            parent: params.h_object_parent,
            bytes,
        });
        if state.fail_class == Some(params.h_class) {
            params.status = 0x37;
            return Ok(());
        }
        state.next_handle += 1;
        params.h_object_new = state.next_handle;
        Ok(())
    }

    unsafe fn control(&self, params: &mut ControlParams) -> io::Result<()> {
        let mut state = self.0.borrow_mut();
        assert_eq!(
            params.h_object, 1,
            "identity queries must target the root client"
        );
        state.events.push(Event::Query(params.command));
        if let Some((command, failure)) = state.fail_query {
            if command == params.command {
                return match failure {
                    Failure::Os => Err(io::Error::from_raw_os_error(libc::EIO)),
                    Failure::Status => {
                        params.status = 0x1f;
                        Ok(())
                    }
                };
            }
        }
        // SAFETY: Client::control borrows this initialized array for the whole call.
        let bytes = unsafe {
            std::slice::from_raw_parts_mut(params.params as *mut u8, params.params_size as usize)
        };
        match params.command {
            abi::GET_ATTACHED_IDS => {
                assert_eq!(bytes.len(), 128);
                let ids = state
                    .attached_override
                    .clone()
                    .unwrap_or_else(|| state.gpus.iter().map(|gpu| gpu.id).collect());
                bytes.fill(0xff);
                for (index, id) in ids.into_iter().enumerate() {
                    put_u32(bytes, index * 4, id);
                }
            }
            abi::GET_PCI_INFO => {
                assert_eq!(bytes.len(), 12);
                let gpu = state
                    .gpus
                    .iter()
                    .find(|gpu| gpu.id == read_u32(bytes, 0))
                    .unwrap();
                put_u32(bytes, 4, gpu.domain);
                bytes[8..10].copy_from_slice(&gpu.bus.to_le_bytes());
                bytes[10..12].copy_from_slice(&gpu.slot.to_le_bytes());
            }
            abi::GET_ID_INFO_V2 => {
                assert_eq!(bytes.len(), 32);
                let gpu = state
                    .gpus
                    .iter()
                    .find(|gpu| gpu.id == read_u32(bytes, 0))
                    .unwrap();
                put_u32(bytes, 4, gpu.flags);
                put_u32(bytes, 8, gpu.device);
                put_u32(bytes, 12, gpu.subdevice);
                // Bus-probe order is another identifier, not the Linux minor.
                put_u32(bytes, 24, 0);
            }
            _ => panic!("unexpected identity command"),
        }
        if state.bad_echo && params.command != abi::GET_ATTACHED_IDS {
            put_u32(bytes, 0, 0xdead);
        }
        Ok(())
    }

    fn free(&self, params: &mut FreeParams) -> io::Result<()> {
        let mut state = self.0.borrow_mut();
        state.events.push(Event::Free(params.h_object_old));
        if state.fail_free {
            params.status = 0x55;
        }
        Ok(())
    }

    fn register_device(&self, _: BorrowedFd<'_>) -> io::Result<()> {
        let mut state = self.0.borrow_mut();
        state.events.push(Event::Register);
        if state.fail_register {
            Err(io::Error::from_raw_os_error(libc::EINVAL))
        } else {
            Ok(())
        }
    }
}

fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn fixture() -> (Client<Fake>, Fake) {
    let fake = Fake(Rc::new(RefCell::new(State {
        gpus: vec![
            Gpu {
                id: 0xabc,
                domain: 0,
                bus: 0x2e,
                slot: 0,
                device: 4,
                subdevice: 0,
                flags: 0,
            },
            Gpu {
                id: 0x123,
                domain: 0,
                bus: 0x0d,
                slot: 0,
                device: 5,
                subdevice: 2,
                flags: 0,
            },
        ],
        attached_override: None,
        fail_query: None,
        fail_class: None,
        fail_register: false,
        fail_open: false,
        fail_free: false,
        bad_echo: false,
        next_handle: 0,
        events: Vec::new(),
    })));
    (Client::from_transport(fake.clone()).unwrap(), fake)
}

fn selected() -> DeviceIdentity {
    DeviceIdentity {
        uuid: "GPU-test-5090".into(),
        pci: PciAddress {
            domain: 0,
            bus: 0x0d,
            slot: 0,
            function: 0,
        },
        minor: 9,
        vbios: "98.02.2E.40.AC".into(),
    }
}

#[test]
fn recheck_preserves_handles_and_rejects_fresh_identity_or_mapping_changes() {
    let (client, fake) = fixture();
    let mapped = mapped(client, selected(), &fake).unwrap();
    mapped.recheck(&selected()).unwrap();
    let count = fake.0.borrow().events.len();
    let mut identity = selected();
    identity.uuid.push('x');
    assert!(matches!(
        mapped.recheck(&identity),
        Err(RmError::SessionInvalidated { .. })
    ));
    assert_eq!(fake.0.borrow().events.len(), count);
    fake.0.borrow_mut().gpus[1].subdevice += 1;
    assert!(matches!(
        mapped.recheck(&selected()),
        Err(RmError::SessionInvalidated { .. })
    ));
    assert!(freed(&fake).is_empty());
    drop(mapped);
    assert_eq!(freed(&fake), [3, 2, 1]);
}

#[test]
fn partial_mapping_retains_allocation_and_cleanup_statuses_without_free_retries() {
    let (client, fake) = fixture();
    {
        let mut state = fake.0.borrow_mut();
        state.fail_class = Some(abi::NV20_SUBDEVICE_0);
        state.fail_free = true;
    }
    let error = mapped(client, selected(), &fake).err().unwrap();
    match error {
        RmError::OperationAndCleanup { operation, cleanup } => {
            assert!(matches!(
                *operation,
                RmError::AllocFailed {
                    class: abi::NV20_SUBDEVICE_0,
                    status: 0x37
                }
            ));
            match *cleanup {
                RmError::Cleanup { errors } => {
                    assert_eq!(errors.len(), 2);
                    assert!(errors
                        .iter()
                        .all(|e| matches!(e, RmError::FreeFailed { status: 0x55, .. })));
                }
                error => panic!("{error}"),
            }
        }
        error => panic!("{error}"),
    }
    assert_eq!(freed(&fake), [2, 1]);
}

fn mapped(
    client: Client<Fake>,
    identity: DeviceIdentity,
    fake: &Fake,
) -> Result<MappedDevice<Fake>, RmError> {
    MappedDevice::from_client(client, identity, |path| {
        let mut state = fake.0.borrow_mut();
        state.events.push(Event::Open(path.into()));
        if state.fail_open {
            return Err(RmError::DeviceOpen {
                path: path.into(),
                source: io::Error::from_raw_os_error(libc::EACCES),
            });
        }
        Ok(File::open("/dev/null").unwrap().into())
    })
}

fn freed(fake: &Fake) -> Vec<u32> {
    fake.0
        .borrow()
        .events
        .iter()
        .filter_map(|event| {
            if let Event::Free(handle) = event {
                Some(*handle)
            } else {
                None
            }
        })
        .collect()
}

fn assert_no_device_open(fake: &Fake) {
    assert!(!fake.0.borrow().events.iter().any(|event| matches!(
        event,
        Event::Open(_)
            | Event::Register
            | Event::Allocate {
                class: abi::NV01_DEVICE_0 | abi::NV20_SUBDEVICE_0,
                ..
            }
    )));
}

#[test]
fn maps_by_pci_and_allocates_correct_instances_independent_of_minor_or_order() {
    let (client, fake) = fixture();
    let device = mapped(client, selected(), &fake).unwrap();
    assert_eq!(
        device.instances,
        Instances {
            gpu_id: 0x123,
            device: 5,
            subdevice: 2
        }
    );
    assert_eq!(device.identity.minor, 9);
    assert_eq!(device.device_handle, 2);
    assert_eq!(device.subdevice_handle, 3);
    let state = fake.0.borrow();
    assert_eq!(
        state
            .events
            .iter()
            .filter_map(|event| {
                if let Event::Query(command) = event {
                    Some(*command)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>(),
        [
            abi::GET_ATTACHED_IDS,
            abi::GET_PCI_INFO,
            abi::GET_PCI_INFO,
            abi::GET_ID_INFO_V2
        ]
    );
    assert!(state
        .events
        .iter()
        .any(|event| matches!(event, Event::Open(path) if path == Path::new("/dev/nvidia9"))));
    let allocations: Vec<_> = state
        .events
        .iter()
        .filter_map(|event| {
            if let Event::Allocate {
                class,
                parent,
                bytes,
            } = event
            {
                Some((*class, *parent, bytes))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(allocations[1].0, abi::NV01_DEVICE_0);
    assert_eq!(allocations[1].1, 1);
    assert_eq!(allocations[1].2.len(), 56);
    assert_eq!(read_u32(allocations[1].2, 0), 5);
    assert!(allocations[1].2[4..].iter().all(|&byte| byte == 0));
    assert_eq!(
        (allocations[2].0, allocations[2].1),
        (abi::NV20_SUBDEVICE_0, 2)
    );
    assert_eq!(allocations[2].2.as_slice(), 2u32.to_le_bytes());
    let register = state
        .events
        .iter()
        .position(|event| matches!(event, Event::Register))
        .unwrap();
    let allocation = state
        .events
        .iter()
        .position(|event| {
            matches!(
                event,
                Event::Allocate {
                    class: abi::NV01_DEVICE_0,
                    ..
                }
            )
        })
        .unwrap();
    assert!(register < allocation);
    drop(state);
    drop(device);
    assert_eq!(freed(&fake), [3, 2, 1]);
}

#[test]
fn missing_pci_address_and_wrong_domain_do_not_fall_back_to_first_gpu() {
    for pci in [
        PciAddress {
            domain: 0,
            bus: 0xff,
            slot: 0,
            function: 0,
        },
        PciAddress {
            domain: 1,
            ..selected().pci
        },
    ] {
        let (client, fake) = fixture();
        let mut identity = selected();
        identity.pci = pci;
        assert!(matches!(
            mapped(client, identity, &fake),
            Err(RmError::GpuNotFound { .. })
        ));
        assert_no_device_open(&fake);
        assert_eq!(freed(&fake), [1]);
    }
}

#[test]
fn nonzero_function_is_rejected_before_root_queries() {
    let (client, fake) = fixture();
    let mut identity = selected();
    identity.pci.function = 1;
    assert!(matches!(
        mapped(client, identity, &fake),
        Err(RmError::UnsupportedDevice { .. })
    ));
    assert!(!fake
        .0
        .borrow()
        .events
        .iter()
        .any(|event| matches!(event, Event::Query(_))));
    assert_no_device_open(&fake);
}

#[test]
fn ambiguous_pci_matches_are_rejected_before_allocating_device() {
    let (client, fake) = fixture();
    fake.0.borrow_mut().gpus[0].bus = 0x0d;
    assert!(matches!(
        mapped(client, selected(), &fake),
        Err(RmError::AmbiguousGpu { .. })
    ));
    assert_no_device_open(&fake);
}

#[test]
fn duplicate_or_noncontiguous_ids_are_rejected() {
    for ids in [vec![0xabc, 0xabc], vec![0xabc, u32::MAX, 0x123]] {
        let (client, fake) = fixture();
        fake.0.borrow_mut().attached_override = Some(ids);
        assert!(matches!(
            mapped(client, selected(), &fake),
            Err(RmError::InvalidResponse {
                command: abi::GET_ATTACHED_IDS,
                ..
            })
        ));
        assert_no_device_open(&fake);
    }
}

#[test]
fn root_query_failures_preserve_syscall_or_rm_status_and_abort_mapping() {
    for command in [
        abi::GET_ATTACHED_IDS,
        abi::GET_PCI_INFO,
        abi::GET_ID_INFO_V2,
    ] {
        for failure in [Failure::Os, Failure::Status] {
            let (client, fake) = fixture();
            fake.0.borrow_mut().fail_query = Some((command, failure));
            let result = mapped(client, selected(), &fake);
            match failure {
                Failure::Os => assert!(
                    matches!(result, Err(RmError::Ioctl { source, .. }) if source.raw_os_error() == Some(libc::EIO))
                ),
                Failure::Status => assert!(
                    matches!(result, Err(RmError::ControlFailed { command: actual, status: 0x1f }) if actual == command)
                ),
            }
            assert_no_device_open(&fake);
            assert_eq!(freed(&fake), [1]);
        }
    }
}

#[test]
fn invalid_locations_instances_and_gpu_id_echo_are_rejected() {
    for case in 0..5 {
        let (client, fake) = fixture();
        {
            let mut state = fake.0.borrow_mut();
            match case {
                0 => state.gpus[0].bus = 256,
                1 => state.gpus[0].slot = 32,
                2 => state.gpus[1].device = abi::MAX_DEVICES,
                3 => state.gpus[1].subdevice = abi::MAX_SUBDEVICES,
                _ => state.bad_echo = true,
            }
        }
        assert!(matches!(
            mapped(client, selected(), &fake),
            Err(RmError::InvalidResponse { .. })
        ));
        assert_no_device_open(&fake);
    }
}

#[test]
fn sli_devices_are_rejected_before_device_allocation() {
    let (client, fake) = fixture();
    fake.0.borrow_mut().gpus[1].flags = 2;
    assert!(matches!(
        mapped(client, selected(), &fake),
        Err(RmError::UnsupportedDevice { .. })
    ));
    assert_no_device_open(&fake);
}

#[test]
fn failed_device_or_subdevice_allocation_releases_every_owned_object() {
    for (class, expected) in [
        (abi::NV01_DEVICE_0, vec![1]),
        (abi::NV20_SUBDEVICE_0, vec![2, 1]),
    ] {
        let (client, fake) = fixture();
        fake.0.borrow_mut().fail_class = Some(class);
        assert!(
            matches!(mapped(client, selected(), &fake), Err(RmError::AllocFailed { class: actual, status: 0x37 }) if actual == class)
        );
        assert_eq!(freed(&fake), expected);
    }
}

#[test]
fn open_or_registration_failure_cleans_up_root_without_allocating_device() {
    for registration in [false, true] {
        let (client, fake) = fixture();
        {
            let mut state = fake.0.borrow_mut();
            state.fail_register = registration;
            state.fail_open = !registration;
        }
        assert!(mapped(client, selected(), &fake).is_err());
        assert!(!fake.0.borrow().events.iter().any(|event| matches!(
            event,
            Event::Allocate {
                class: abi::NV01_DEVICE_0,
                ..
            }
        )));
        assert_eq!(freed(&fake), [1]);
    }
}

fn pci_info(address: &str) -> identity::PciInfo {
    identity::PciInfo {
        device_id: 0x2b85_10de,
        domain: 0,
        bus: 0x0d,
        device: 0,
        bus_id: address.into(),
    }
}

#[test]
fn pci_parser_accepts_short_and_long_domains_and_checks_numeric_fields() {
    for text in ["0000:0d:00.0", "00000000:0D:00.0"] {
        assert_eq!(
            PciAddress::from_nvml(&pci_info(text)).unwrap(),
            selected().pci
        );
    }
    let mut info = pci_info("12345678:0d:00.0");
    info.domain = 0x12345678;
    assert_eq!(PciAddress::from_nvml(&info).unwrap().domain, 0x12345678);
    for text in [
        "0000:0d:00.8",
        "0000:0d:20.0",
        "0000:0d:00",
        "0000:0d:00.0junk",
        "0000.0d.00.0",
        "0:0d:00.0",
        "0000:0e:00.0",
        "0000:0d:00.+0",
    ] {
        assert!(
            matches!(
                PciAddress::from_nvml(&pci_info(text)),
                Err(RmError::InvalidIdentity { .. })
            ),
            "{text}"
        );
    }
}

#[test]
fn architecture_mig_and_virtualization_must_be_qualified() {
    assert!(check_configuration(NVML_DEVICE_ARCH_BLACKWELL, "GPU-test", 0, None).is_ok());
    assert!(check_configuration(NVML_DEVICE_ARCH_BLACKWELL, "GPU-test", 0, Some((0, 0))).is_ok());
    for (arch, uuid, virt, mig) in [
        (9, "GPU-test", 0, None),
        (NVML_DEVICE_ARCH_BLACKWELL, "MIG-test", 0, None),
        (NVML_DEVICE_ARCH_BLACKWELL, "GPU-test", 2, None),
        (NVML_DEVICE_ARCH_BLACKWELL, "GPU-test", u32::MAX, None),
        (NVML_DEVICE_ARCH_BLACKWELL, "GPU-test", 0, Some((1, 0))),
        (NVML_DEVICE_ARCH_BLACKWELL, "GPU-test", 0, Some((0, 1))),
    ] {
        assert!(matches!(
            check_configuration(arch, uuid, virt, mig),
            Err(RmError::UnsupportedDevice { .. })
        ));
    }
}

#[test]
fn nvml_failures_keep_the_query_context_and_original_error() {
    let result: Result<(), _> = nvml_query("PCI information", Err(nvml::NvmlError::NoPermission));
    assert!(matches!(
        result,
        Err(RmError::Nvml {
            query: "PCI information",
            source: nvml::NvmlError::NoPermission
        })
    ));
}
