use super::*;
use crate::cli::curve::{Edit, Selector};
use crate::rm::{
    abi::{self, AllocParams, ControlParams, FreeParams},
    client::Client,
    device::{DeviceIdentity, Instances, PciAddress},
    held::{Environment, Probe, GET_RESET_STATUS},
    lifecycle::ClockSample,
};
use std::{cell::RefCell, io, os::fd::BorrowedFd, rc::Rc, time::Duration};

pub(in crate::rm) const UUID: &str = "GPU-12345678-1234-1234-1234-123456789abd";
const DOMAIN_INFO: u32 = 0x2080_9019;
const DOMAIN_CONTROL: u32 = 0x2080_901b;

/// Synthetic replies. Literal offsets keep them independent of the reader.
#[derive(Clone)]
pub(in crate::rm) struct Replies {
    pub info: Vec<u8>,
    pub control: Vec<u8>,
    pub status: Vec<u8>,
}

pub(in crate::rm) fn put(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

/// A GPC bank followed by two memory points.
pub(in crate::rm) fn replies(points: usize, voltage: fn(u32) -> u32) -> Replies {
    let mut r = Replies {
        info: vec![0; 0x324],
        control: vec![0; 0x1014],
        status: vec![0; 0x1810],
    };
    for bytes in [&mut r.info, &mut r.control, &mut r.status] {
        put(bytes, 0, 0xff);
        for i in 0..points + 2 {
            bytes[4 + i / 8] |= 1 << (i % 8);
        }
    }
    r.status[0x24] = 1;
    for i in 0..points + 2 {
        let kind = if i < points { 7 } else { 4 };
        let control = 0x24 + i * 16;
        let status = 0x28 + i * 24;
        r.info[0x24 + i * 3..][..3].copy_from_slice(&[kind, kind, (kind == 7).into()]);
        r.control[control..][..2].fill(kind);
        r.status[status..][..2].fill(kind);
        let i = i as u32;
        put(&mut r.control, control + 8, 856_000);
        put(&mut r.status, status + 4, 1_080_000 + i * 7500);
        put(&mut r.status, status + 8, voltage(i));
        put(&mut r.status, status + 16, 225_000 + i * 7500);
        put(&mut r.status, status + 20, voltage(i));
    }
    r
}

fn fixture() -> Replies {
    replies(80, |i| 500_000 + i * 5000)
}

/// Sees every control before the fixture answers it. It may answer itself with a status.
type Hook = Box<dyn FnMut(&mut State, u32, &mut [u8]) -> Option<io::Result<u32>>>;

pub(in crate::rm) struct State {
    pub replies: Replies,
    domain_id: u32,
    pub domain_offset: u32,
    pub failure: Option<(u32, u32)>,
    pub reset_required: u8,
    pub fail_free: bool,
    pub hook: Option<Hook>,
    pub queries: Vec<(u32, Vec<u8>)>,
    probes: u64,
    handles: u32,
    freed: u32,
}

#[derive(Clone)]
pub(in crate::rm) struct Fake(pub Rc<RefCell<State>>);

impl Fake {
    pub(in crate::rm) fn new(replies: Replies) -> Self {
        Self(Rc::new(RefCell::new(State {
            replies,
            domain_id: 0,
            domain_offset: 0,
            failure: None,
            reset_required: 0,
            fail_free: false,
            hook: None,
            queries: vec![],
            probes: 0,
            handles: 0,
            freed: 0,
        })))
    }

    fn reading(&self) -> Result<Reading, RmError> {
        read_with(self.clone(), |identity| Ok(self.mapped(identity)))
    }

    fn read(&self) -> Result<Curve, RmError> {
        self.reading()?.curve
    }

    pub(in crate::rm) fn mapped(&self, identity: DeviceIdentity) -> MappedDevice<Self> {
        let mut client = Client::from_transport(self.clone()).unwrap();
        // SAFETY: only this fake consumes these pointer-free allocation payloads.
        let device = unsafe { client.allocate(1, abi::NV01_DEVICE_0, &mut [0; 56]) }.unwrap();
        // SAFETY: as above.
        let subdevice_handle =
            unsafe { client.allocate(device, abi::NV20_SUBDEVICE_0, &mut [0; 4]) }.unwrap();
        MappedDevice {
            pci_id: None,
            client,
            identity,
            instances: Instances {
                gpu_id: 7,
                device: 0,
                subdevice: 0,
            },
            subdevice_handle,
        }
    }
}

impl Environment for Fake {
    fn probe(&mut self) -> Result<Probe, RmError> {
        let mut state = self.0.borrow_mut();
        state.probes += 1;
        let at = Duration::from_nanos(state.probes * 100);
        Ok(Probe {
            pci_id: None,
            driver: "999.1".into(),
            identity: DeviceIdentity {
                uuid: UUID.into(),
                pci: PciAddress {
                    domain: 0,
                    bus: 1,
                    slot: 0,
                    function: 0,
                },
                minor: 0,
                vbios: "fixture".into(),
            },
            clock: ClockSample {
                before: at,
                boot: at,
                after: at,
            },
        })
    }
}

impl Transport for Fake {
    unsafe fn allocate(&self, params: &mut AllocParams) -> io::Result<()> {
        let mut state = self.0.borrow_mut();
        state.handles += 1;
        params.h_object_new = state.handles;
        Ok(())
    }

    unsafe fn control(&self, params: &mut ControlParams) -> io::Result<()> {
        // SAFETY: Client::control passes a live buffer of params_size bytes.
        let bytes = unsafe {
            std::slice::from_raw_parts_mut(params.params as *mut u8, params.params_size as usize)
        };
        let mut state = self.0.borrow_mut();
        state.queries.push((params.command, bytes.to_vec()));
        if let Some((_, status)) = state.failure.filter(|f| f.0 == params.command) {
            params.status = status;
            return Ok(());
        }
        if let Some(mut hook) = state.hook.take() {
            let answer = hook(&mut state, params.command, bytes);
            state.hook = Some(hook);
            if let Some(status) = answer {
                params.status = status?;
                return Ok(());
            }
        }
        match params.command {
            abi::GET_ATTACHED_IDS => {
                bytes.fill(0xff);
                put(bytes, 0, 7);
            }
            abi::GET_PCI_INFO => bytes[4..].copy_from_slice(&[0, 0, 0, 0, 1, 0, 0, 0]),
            abi::GET_ID_INFO_V2 => bytes[4..16].fill(0),
            GET_RESET_STATUS => bytes[0] = state.reset_required,
            DOMAIN_INFO => {
                put(bytes, 0, 0xff);
                put(bytes, 4, 0b11);
                for (slot, id) in [(0, state.domain_id), (1, 1)] {
                    let entry = &mut bytes[0x30 + slot * 0x180..];
                    entry[0] = 0x10;
                    put(entry, 4, 1 << id);
                    entry[0x26..0x28].copy_from_slice(&(-900i16).to_le_bytes());
                    put(entry, 0x28, 800);
                }
            }
            DOMAIN_CONTROL => {
                put(bytes, 0, 0xff);
                bytes[0x3c] = 0x10;
                bytes[0x7c] = 0x10;
                put(bytes, 0x7c + 12, state.domain_offset);
            }
            0x2080_902a => bytes.copy_from_slice(&state.replies.info),
            0x2080_902b => bytes.copy_from_slice(&state.replies.status),
            0x2080_902c => bytes.copy_from_slice(&state.replies.control),
            command => panic!("unexpected command: {command:#x}"),
        }
        Ok(())
    }

    fn free(&self, _: &mut FreeParams) -> io::Result<()> {
        let mut state = self.0.borrow_mut();
        state.freed += 1;
        if state.fail_free {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        Ok(())
    }

    fn register_device(&self, _: BorrowedFd<'_>) -> io::Result<()> {
        panic!("the fixture never opens a GPU node")
    }
}

#[test]
fn reads_only_the_gpc_bank_for_different_shapes() {
    let uneven = |i: u32| (450_000 + i * 6250).next_multiple_of(5000);
    type Voltage = fn(u32) -> u32;
    let shapes: [(usize, Voltage); 3] = [
        (127, uneven),
        (80, |i| 500_000 + i * 5000),
        (253, |i| 1 + i),
    ];
    for (points, voltage) in shapes {
        let mut r = replies(points, voltage);
        put(&mut r.control, 0x24 + 16 + 8, (-15_125i32) as u32);
        let curve = Fake::new(r).read().unwrap();
        assert_eq!(curve.range_mhz, (-900, 800));
        assert_eq!(curve.points.len(), points);
        for (i, point) in (0..).zip(&curve.points) {
            let expected = Point {
                index: i as u16,
                voltage_uv: voltage(i),
                reported_khz: 1_080_000 + i * 7500,
                base_khz: 225_000 + i * 7500,
                offset_khz: if i == 1 { -15_125 } else { 856_000 },
            };
            assert_eq!(*point, expected);
        }
    }
}

#[test]
fn sends_only_reads_and_copies_only_the_point_mask() {
    let r = fixture();
    let fake = Fake::new(r.clone());
    fake.read().unwrap();
    let state = fake.0.borrow();
    let requests: Vec<_> = state
        .queries
        .iter()
        .filter(|(command, _)| command >> 16 == 0x2080 && *command != GET_RESET_STATUS)
        .collect();
    assert_eq!(
        requests.iter().map(|q| q.0).collect::<Vec<_>>(),
        [
            0x2080_902a,
            0x2080_902c,
            DOMAIN_INFO,
            DOMAIN_CONTROL,
            0x2080_902b
        ]
    );
    assert_eq!(requests[0].1, vec![0; 0x324]);
    for (request, size) in [(&requests[1].1, 0x1014), (&requests[4].1, 0x1810)] {
        let mut expected = vec![0; size];
        expected[4..0x24].copy_from_slice(&r.info[4..0x24]);
        assert_eq!(*request, expected);
    }
    assert_eq!(state.freed, 3);
}

#[test]
fn every_checked_byte_is_required() {
    type Pick = fn(&mut Replies) -> &mut Vec<u8>;
    let info: Pick = |r| &mut r.info;
    let control: Pick = |r| &mut r.control;
    let status: Pick = |r| &mut r.status;
    let mut cases = Vec::new();
    for pick in [info, control, status] {
        cases.extend((0..0x24).map(|at| (pick, at)));
    }
    cases.extend((0x24..0x28).map(|at| (status, at)));
    for point in [0, 40, 79] {
        cases.extend((0..3).map(|b| (info, 0x24 + point * 3 + b)));
        // The offset at 8..12 and both clocks may hold any value.
        let control_bytes = (0..8).chain(12..16);
        cases.extend(control_bytes.map(|b| (control, 0x24 + point * 16 + b)));
        let status_bytes = (0..4).chain(8..16).chain(20..24);
        cases.extend(status_bytes.map(|b| (status, 0x28 + point * 24 + b)));
    }
    for (pick, at) in cases {
        let mut r = fixture();
        pick(&mut r)[at] ^= 1;
        let result = Fake::new(r).read();
        assert!(
            matches!(result, Err(RmError::InvalidResponse { .. })),
            "{at:#x}: {result:?}"
        );
    }
}

#[test]
fn implausible_banks_and_points_are_refused() {
    type Edit = fn(&mut Replies);
    let edits: [(&str, Edit); 7] = [
        ("empty mask", |r| {
            for bytes in [&mut r.info, &mut r.control, &mut r.status] {
                bytes[4..0x24].fill(0);
            }
        }),
        ("256 points", |r| {
            for bytes in [&mut r.info, &mut r.control, &mut r.status] {
                bytes[4..0x24].fill(0xff);
            }
        }),
        ("no leading GPC bank", |r| r.info[0x24..0x27].fill(4)),
        ("GPC after the bank", |r| {
            r.info[0x24 + 81 * 3..][..3].copy_from_slice(&[7, 7, 1])
        }),
        ("zero clock", |r| put(&mut r.status, 0x28 + 40 * 24 + 4, 0)),
        ("zero base", |r| put(&mut r.status, 0x28 + 40 * 24 + 16, 0)),
        ("repeated voltage", |r| {
            for field in [8, 20] {
                put(&mut r.status, 0x28 + 40 * 24 + field, 500_000 + 39 * 5000);
            }
        }),
    ];
    for (name, edit) in edits {
        let mut r = fixture();
        edit(&mut r);
        let result = Fake::new(r).read();
        assert!(
            matches!(result, Err(RmError::InvalidResponse { .. })),
            "{name}: {result:?}"
        );
    }
}

#[test]
fn wrong_reply_sizes_are_refused() {
    let r = fixture();
    let table = Fake::new(r.clone()).reading().unwrap().table;
    assert_eq!(gpc_points(&r.info).unwrap(), 80);
    assert_eq!(decode_offsets(&r.info, 80, &r.control).unwrap().len(), 80);
    assert_eq!(decode_points(&table, &r.status).unwrap().len(), 80);
    for bytes in [&r.info, &r.control, &r.status] {
        let short = &bytes[..bytes.len() - 1];
        let long = [&bytes[..], &[0]].concat();
        for wrong in [short, &long] {
            assert!(gpc_points(wrong).is_err());
            assert!(decode_offsets(&r.info, 80, wrong).is_err());
            assert!(decode_points(&table, wrong).is_err());
        }
    }
}

#[test]
fn offsets_and_reset_plans_survive_unusable_clocks() {
    type Break = fn(&mut State);
    let breaks: [Break; 3] = [
        |s| s.failure = Some((0x2080_902b, 0x56)),
        |s| s.replies.status[0x24] = 0,
        |s| s.domain_id = 3,
    ];
    for change in breaks {
        let fake = Fake::new(fixture());
        change(&mut fake.0.borrow_mut());
        let reading = fake.reading().unwrap();
        assert!(reading.curve.is_err());
        assert_eq!(reading.table.offsets_khz, vec![856_000; 80]);
        assert!(reading.explained_by(Some(856)) && !reading.explained_by(Some(0)));
        let plan = plan::plan_edit(&reading, &Edit::Reset).unwrap();
        assert_eq!(plan.changes.len(), 80);
        assert_eq!(plan.changes[3].voltage_uv, None);
        assert_eq!(
            (plan.changes[3].from_khz, plan.changes[3].to_khz),
            (856_000, 0)
        );
        assert!(plan.warnings[0].starts_with("clocks could not be read: "));
        let set = Edit::Change {
            sets: vec![(Selector::Points(3, 3), 0)],
            flatten: None,
        };
        assert!(plan::plan_edit(&reading, &set).is_err());
    }
}

#[test]
fn only_minus_o_shapes_are_explained() {
    // Bases are 225MHz upwards in 7.5MHz steps, so points 0 to 36 are under 500MHz.
    let explained = |graphics: Option<i32>, offsets: &dyn Fn(usize) -> i32| {
        let mut r = fixture();
        for point in 0..80 {
            put(&mut r.control, 0x24 + point * 16 + 8, offsets(point) as u32);
        }
        Fake::new(r).reading().unwrap().explained_by(graphics)
    };
    assert!(explained(Some(500), &|_| 0));
    assert!(explained(Some(856), &|_| 856_000));
    assert!(explained(Some(841), &|_| 856_000) && explained(Some(871), &|_| 856_000));
    assert!(!explained(Some(840), &|_| 856_000) && !explained(Some(872), &|_| 856_000));
    assert!(explained(Some(-15), &|_| -15_000));
    assert!(explained(None, &|_| 856_000));
    assert!(!explained(None, &|p| if p == 40 { 1 } else { 0 }));
    assert!(!explained(Some(856), &|p| if p == 79 {
        855_999
    } else {
        856_000
    }));
    // Low points may store 0 next to a uniform offset. Other values and points may not.
    assert!(explained(Some(856), &|p| if p <= 36 { 0 } else { 856_000 }));
    assert!(!explained(Some(856), &|p| if p <= 37 {
        0
    } else {
        856_000
    }));
    assert!(!explained(Some(856), &|p| if p == 0 { 1 } else { 856_000 }));
}

#[test]
fn ignored_low_points_are_named_by_their_highest_voltage() {
    let zeros = |count: usize| {
        let mut r = fixture();
        for point in 0..count {
            put(&mut r.control, 0x24 + point * 16 + 8, 0);
        }
        Fake::new(r).reading().unwrap().zero_up_to_uv()
    };
    // Points are 5mV apart from 500mV. A uniform table, zero or not, ignores nothing.
    assert_eq!(zeros(0), None);
    assert_eq!(zeros(80), None);
    assert_eq!(zeros(1), Some(500_000));
    assert_eq!(zeros(37), Some(680_000));
}

#[test]
fn driver_errors_missing_gpc_and_pending_reset_stop_the_read_and_clean_up() {
    for (command, status) in [
        (0x2080_902a, 0x56),
        (0x2080_902c, 0x56),
        (0x2080_902a, 0x1f),
        (0x2080_902b, 0x56),
    ] {
        let fake = Fake::new(fixture());
        fake.0.borrow_mut().failure = Some((command, status));
        let error = fake.read().unwrap_err();
        assert!(matches!(
            error,
            RmError::ControlFailed { command: c, status: s } if (c, s) == (command, status)
        ));
        let unsupported = command != 0x2080_902b && status == 0x56;
        assert_eq!(curve_unsupported(&error), unsupported);
        assert_eq!(fake.0.borrow().freed, 3);
    }
    let fake = Fake::new(fixture());
    fake.0.borrow_mut().domain_id = 3;
    assert!(fake
        .read()
        .unwrap_err()
        .to_string()
        .contains("GPC domain is missing"));
    let fake = Fake::new(fixture());
    fake.0.borrow_mut().reset_required = 1;
    assert!(matches!(
        fake.read(),
        Err(RmError::SessionInvalidated { .. })
    ));
    assert_eq!(fake.0.borrow().freed, 3);
}

impl Reading {
    /// For tests outside this module, which cannot build the raw replies.
    pub(crate) fn fixture(curve: Result<Curve, RmError>, offsets_khz: &[i32]) -> Self {
        Self {
            table: Table {
                info: vec![],
                control: vec![],
                offsets_khz: offsets_khz.to_vec(),
            },
            domains: None,
            curve,
        }
    }
}
