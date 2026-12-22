use super::*;
use crate::rm::{
    abi::{self, AllocParams, ControlParams, FreeParams},
    client::Client,
    device::{DeviceIdentity, Instances, MappedDevice, PciAddress},
    lifecycle::ClockSample,
    snapshot::model::HostContext,
};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    io,
    os::fd::BorrowedFd,
    rc::Rc,
    time::Duration,
};

const UUID: &str = "GPU-12345678-1234-1234-1234-123456789abd";
const GET_INFO: u32 = 0x2080_9019;
const GET_CONTROL: u32 = 0x2080_901b;
const MEASURE: u32 = 0x2080_9006;

enum Action {
    Apply,
    Ignore,
    ApplyThenStatus,
    Os,
    MutateReply,
}

struct State {
    pci_id: Option<u32>,
    info: Vec<u8>,
    control: Vec<u8>,
    driver: String,
    identity: DeviceIdentity,
    instances: Instances,
    queries: Vec<(u32, Vec<u8>)>,
    notification_actions: Vec<(u32, u32)>,
    control_reads: usize,
    on_control: Option<Box<dyn FnMut(usize)>>,
    sets: Vec<Vec<u8>>,
    actions: VecDeque<Action>,
    next_handle: u32,
    freed: Vec<u32>,
    fail_free: bool,
    on_free: Option<Box<dyn FnMut()>>,
    probes: u64,
    suspend: bool,
    reset_flag: u8,
    reset_status: u32,
    fail_read: bool,
}

#[derive(Clone)]
struct Fake(Rc<RefCell<State>>);

fn put(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

impl Transport for Fake {
    unsafe fn allocate(&self, params: &mut AllocParams) -> io::Result<()> {
        let mut state = self.0.borrow_mut();
        state.next_handle += 1;
        params.h_object_new = state.next_handle;
        Ok(())
    }

    unsafe fn control(&self, params: &mut ControlParams) -> io::Result<()> {
        assert_eq!(params.h_client, 1);
        assert_eq!(params.flags, 0);
        let root = matches!(
            params.command,
            abi::GET_ATTACHED_IDS | abi::GET_PCI_INFO | abi::GET_ID_INFO_V2
        );
        assert_eq!(params.h_object, if root { 1 } else { 3 });
        // SAFETY: the tested typed operations pass live initialized buffers of params_size bytes.
        let bytes = unsafe {
            std::slice::from_raw_parts_mut(params.params as *mut u8, params.params_size as usize)
        };
        let mut state = self.0.borrow_mut();
        state.queries.push((params.command, bytes.to_vec()));
        match params.command {
            0x2080_0301 => {
                assert_eq!(bytes.len(), 20);
                let id = u32::from_le_bytes(bytes[..4].try_into().unwrap());
                let action = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
                assert!([157, 191, 192, 193, 194, 197].contains(&id));
                assert!([0, 2].contains(&action));
                state.notification_actions.push((id, action));
            }
            abi::GET_ATTACHED_IDS => {
                bytes.fill(0xff);
                put(bytes, 0, state.instances.gpu_id);
            }
            abi::GET_PCI_INFO => {
                put(bytes, 4, state.identity.pci.domain);
                bytes[8..10].copy_from_slice(&u16::from(state.identity.pci.bus).to_le_bytes());
                bytes[10..12].copy_from_slice(&u16::from(state.identity.pci.slot).to_le_bytes());
            }
            abi::GET_ID_INFO_V2 => {
                put(bytes, 4, 0);
                put(bytes, 8, state.instances.device);
                put(bytes, 12, state.instances.subdevice);
            }
            GET_RESET_STATUS => {
                assert_eq!(bytes, [0xff]);
                bytes[0] = state.reset_flag;
                params.status = state.reset_status;
            }
            GET_INFO => {
                if state.fail_read {
                    return Err(io::Error::from_raw_os_error(libc::EIO));
                }
                bytes.copy_from_slice(&state.info);
            }
            GET_CONTROL => {
                state.control_reads += 1;
                let count = state.control_reads;
                if let Some(hook) = &mut state.on_control {
                    hook(count);
                }
                bytes.copy_from_slice(&state.control);
            }
            MEASURE => put(bytes, 4, 1_234_567),
            SET_CONTROL => {
                assert_eq!(params.command, 0x2080_d01c);
                assert_eq!(bytes.len(), 2108);
                state.sets.push(bytes.to_vec());
                match state.actions.pop_front().unwrap_or(Action::Apply) {
                    Action::Apply => state.control.copy_from_slice(bytes),
                    Action::Ignore => {}

                    Action::ApplyThenStatus => {
                        state.control.copy_from_slice(bytes);
                        params.status = 0x1f;
                    }
                    Action::Os => return Err(io::Error::from_raw_os_error(libc::EIO)),
                    Action::MutateReply => {
                        state.control.copy_from_slice(bytes);
                        bytes.fill(0xa5);
                    }
                }
            }
            command => panic!("unexpected command: {command:#x}"),
        }
        Ok(())
    }

    fn free(&self, params: &mut FreeParams) -> io::Result<()> {
        let mut state = self.0.borrow_mut();
        state.freed.push(params.h_object_old);
        if let Some(hook) = &mut state.on_free {
            hook();
        }
        if state.fail_free {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        Ok(())
    }
    fn register_device(&self, _: BorrowedFd<'_>) -> io::Result<()> {
        panic!("simulation never opens a native GPU node")
    }
}

#[derive(Clone)]
struct Env(Fake);

impl Environment for Env {
    fn probe(&mut self) -> Result<Probe, RmError> {
        let mut state = self.0 .0.borrow_mut();
        state.probes += 1;
        let time = state.probes * 1000;
        Ok(Probe {
            pci_id: state.pci_id,
            driver: state.driver.clone(),
            identity: state.identity.clone(),
            host: HostContext {
                boot_id: "00000000-0000-0000-0000-000000000001".into(),
                kernel_release: "test-kernel".into(),
            },
            clock: ClockSample {
                before: Duration::from_nanos(time),
                boot: Duration::from_nanos(time + 5)
                    + if state.suspend {
                        Duration::from_secs(1)
                    } else {
                        Duration::ZERO
                    },
                after: Duration::from_nanos(time + 10),
            },
        })
    }
}

fn fixture(change: impl FnOnce(&mut State)) -> (Held<Fake, Env>, Fake) {
    // Synthetic v35 topology with distinct slots and domain IDs.
    let mut info = vec![0; 0x3030];
    let mut control = vec![0; 0x83c];
    for group in [&mut info, &mut control] {
        group[0] = 0xff;
        put(group, 4, 0x1ff);
    }
    for (slot, id) in [0, 1, 4, 2, 20, 19, 21, 6, 3].into_iter().enumerate() {
        let base = 0x30 + slot * 0x180;
        info[base] = 0x10;
        put(&mut info, base + 4, 1 << id);
        info[base + 0x26..base + 0x28].copy_from_slice(&(-1000i16).to_le_bytes());
        put(&mut info, base + 0x28, 1000);
        control[0x3c + slot * 0x40] = 0x10;
    }
    let mut state = State {
        pci_id: Some(0x2b85_10de),
        info,
        control,
        driver: "615.78.08".into(),
        identity: DeviceIdentity {
            uuid: UUID.into(),
            pci: PciAddress {
                domain: 0,
                bus: 1,
                slot: 0,
                function: 0,
            },
            minor: 0,
            vbios: "98.02.2E.40.AC".into(),
        },
        instances: Instances {
            gpu_id: 256,
            device: 0,
            subdevice: 0,
        },
        queries: vec![],
        notification_actions: vec![],
        control_reads: 0,
        on_control: None,
        sets: vec![],
        actions: VecDeque::new(),
        next_handle: 0,
        freed: vec![],
        fail_free: false,
        on_free: None,
        probes: 0,
        suspend: false,
        reset_flag: 0,
        reset_status: 0,
        fail_read: false,
    };
    change(&mut state);
    let fake = Fake(Rc::new(RefCell::new(state)));
    let mut client = Client::from_transport(fake.clone()).unwrap();
    // SAFETY: only the injected transport consumes these pointer-free allocation buffers.
    let device_handle = unsafe { client.allocate(1, abi::NV01_DEVICE_0, &mut [0; 56]) }.unwrap();
    // SAFETY: the same injected transport consumes a single subdevice ID.
    let subdevice_handle =
        unsafe { client.allocate(device_handle, abi::NV20_SUBDEVICE_0, &mut [0; 4]) }.unwrap();
    let mapped = MappedDevice {
        pci_id: None,
        client,
        identity: fake.0.borrow().identity.clone(),
        instances: fake.0.borrow().instances,
        device_handle,
        subdevice_handle,
    };
    let mut env = Env(fake.clone());
    let initial = env.probe().unwrap();
    let clock = ClockGuard::new(initial.clock).unwrap();
    (Held::from_parts(mapped, env, initial, clock), fake)
}

mod execution;
mod offsets;
