use super::execution::Temp;
use super::*;
use crate::gpu::outcome::{Domain, Setting};
use crate::rm::{
    clock_domains::{direct::Plan, ControlLayout},
    notifications::EventSource,
    GroupError, Written,
};

type PollHook = Box<dyn FnMut(usize)>;

#[derive(Default)]
struct Signals {
    pending: Rc<Cell<i16>>,
    polls: Cell<usize>,
    errno: Cell<Option<i32>>,
    on_poll: RefCell<Option<PollHook>>,
    bind_error: Cell<bool>,
    unbind_error: Cell<bool>,
}

struct Source(Rc<Signals>);
impl EventSource for Source {
    fn key(&self) -> u32 {
        77
    }
    fn bind(&mut self, _: u32) -> Result<(), RmError> {
        if self.0.bind_error.get() {
            return Err(event_error("event bind"));
        }
        Ok(())
    }
    fn unbind(&mut self, _: u32) -> Result<(), RmError> {
        if self.0.unbind_error.get() {
            return Err(event_error("event unbind"));
        }
        Ok(())
    }
    fn poll(&mut self, _: Duration) -> io::Result<i16> {
        self.0.polls.set(self.0.polls.get() + 1);
        if let Some(errno) = self.0.errno.take() {
            return Err(io::Error::from_raw_os_error(errno));
        }
        let mask = self.0.pending.replace(0);
        if let Some(hook) = &mut *self.0.on_poll.borrow_mut() {
            hook(self.0.polls.get());
        }
        Ok(mask)
    }
}

fn event_error(query: &'static str) -> RmError {
    RmError::Environment {
        query,
        source: io::Error::from_raw_os_error(libc::EIO),
    }
}

fn live_fixture(change: impl FnOnce(&mut State)) -> (Held<Fake, Env>, Fake, Rc<Signals>) {
    let (held, fake) = fixture(change);
    (held, fake, Rc::new(Signals::default()))
}

fn xbar(mhz: i32) -> crate::rm::Request {
    crate::rm::Request::Set {
        xbar_mhz: Some(mhz),
        sys_mhz: None,
        xbar_mv: None,
        sys_mv: None,
    }
}

fn candidate() -> live::Contract {
    live::Contract::fixture(0x2080_d01c, 0x83c, true)
}

#[test]
fn live_get_cannot_qualify_an_unknown_set_contract() {
    for contract in [
        live::Contract::fixture(GET_CONTROL, 0x83c, true),
        live::Contract::fixture(SET_CONTROL, 4, true),
        live::Contract::fixture(SET_CONTROL, 0x83c, false),
    ] {
        let (mut held, fake, signals) = live_fixture(|_| {});
        let snapshot = clock_domains::inspect_live(&held.device).unwrap();
        crate::rm::Installed::with_fixture(0, |owner| {
            assert!(live::assess(snapshot.profile, "999.42", owner.by_index(0).unwrap()).is_err())
        });
        let result = live::LivePermit::admit(&mut held, contract, xbar(1), || {
            Ok(Box::new(Source(signals)))
        });
        assert!(result
            .err()
            .unwrap()
            .to_string()
            .contains("unsupported clock SET contract"));
        held.close().unwrap();
        assert!(fake.0.borrow().sets.is_empty());
    }
}

#[test]
fn live_permit_requires_same_mapping_observer_and_fresh_full_group() {
    for case in 0..6 {
        let (mut held, fake, signals) = live_fixture(|_| {});
        if case == 0 {
            signals.bind_error.set(true);
        }
        let permit = live::LivePermit::admit(&mut held, candidate(), xbar(1), || {
            Ok(Box::new(Source(signals.clone())))
        });
        if case == 0 {
            assert!(permit.is_err());
        } else {
            let permit = permit.unwrap();
            match case {
                1 => fake.0.borrow_mut().instances.gpu_id += 1,
                2 => signals.pending.set(libc::POLLIN),
                3 => fake.0.borrow_mut().control[0x38] ^= 1,
                4 => held.device.client.revoke_notifications(),
                5 => {
                    let (mut other, other_fake, other_signals) = live_fixture(|_| {});
                    let _other_permit =
                        live::LivePermit::admit(&mut other, candidate(), xbar(1), || {
                            Ok(Box::new(Source(other_signals)))
                        })
                        .unwrap();
                    assert!(permit.submit(&mut other).is_err());
                    other.close().unwrap();
                    assert!(other_fake.0.borrow().sets.is_empty());
                    held.close().unwrap();
                    assert!(fake.0.borrow().sets.is_empty());
                    continue;
                }
                _ => unreachable!(),
            }
            assert!(permit.submit(&mut held).is_err());
        }
        let _ = held.close();
        assert!(fake.0.borrow().sets.is_empty(), "case {case}");
    }
}

#[test]
fn live_permit_does_not_pin_driver_or_vbios() {
    for driver in ["615.78.08", "999.42"] {
        let (mut held, fake, signals) = live_fixture(|state| {
            state.driver = driver.into();
            state.identity.uuid = format!("GPU-{driver}");
            state.identity.vbios = format!("VBIOS-{driver}");
        });
        let before = fake.0.borrow().control.clone();
        let permit = live::LivePermit::admit(&mut held, candidate(), xbar(1), || {
            Ok(Box::new(Source(signals)))
        })
        .unwrap();
        permit.submit(&mut held).unwrap();
        held.close().unwrap();
        let state = fake.0.borrow();
        assert_eq!(state.sets.len(), 1);
        assert_eq!(state.sets[0], {
            let mut expected = before;
            put(&mut expected, 0x88, 1000);
            expected
        });
    }
}

#[test]
fn absolute_offset_reopens_and_zeroes_instead_of_replaying_a_baseline() {
    let temp = Temp::new();
    let mut previous = None;
    for mhz in [100, 100, -10, 0, 0] {
        let store = temp.open().unwrap();
        let lock = store.lock(UUID).unwrap();
        let (mut held, fake, signals) = live_fixture(|state| {
            state.control = previous.take().unwrap_or_else(|| {
                let mut expected = state.control.clone();
                put(&mut expected, 0x88, 25000);
                expected
            });
            // Another setting changed while no nvoc process owned the GPU.
            state.control[0x38] ^= 1;
            state.actions.push_back(Action::MutateReply);
        });
        let before = fake.0.borrow().control.clone();
        let expected = {
            let mut expected = before.clone();
            put(&mut expected, 0x88, (mhz * 1000) as u32);
            expected
        };
        let permit = live::LivePermit::admit(&mut held, candidate(), xbar(mhz), || {
            Ok(Box::new(Source(signals)))
        })
        .unwrap();
        let mut written = Written::No;
        assert_eq!(
            permit
                .execute(&mut held, &lock, &mut written, || Ok(()))
                .unwrap(),
            before != expected
        );
        assert_eq!(written, Written::Yes);
        held.close().unwrap();
        let state = fake.0.borrow();
        assert_eq!(state.sets.len(), usize::from(before != expected));
        assert_eq!(state.control, expected);
        previous = Some(state.control.clone());
    }
}

#[test]
fn direct_set_never_retries_or_claims_unverified_success() {
    for case in 0..6 {
        let temp = Temp::new();
        let store = temp.open().unwrap();
        let lock = store.lock(UUID).unwrap();
        let (mut held, fake, signals) = live_fixture(|s| {
            s.actions.push_back(match case {
                0 => Action::Ignore,
                1 => Action::ApplyThenStatus,
                2 => Action::Os,
                _ => Action::Apply,
            });
        });
        let permit = live::LivePermit::admit(&mut held, candidate(), xbar(100), || {
            Ok(Box::new(Source(signals.clone())))
        })
        .unwrap();
        if case == 3 {
            signals.pending.set(libc::POLLIN);
        }
        let calls = Cell::new(0);
        let mut written = Written::No;
        let result = permit
            .execute(&mut held, &lock, &mut written, || {
                calls.set(calls.get() + 1);
                if (case == 4 && calls.get() == 1) || (case == 5 && calls.get() == 2) {
                    return Err("unexpected NVML change".into());
                }
                Ok(())
            })
            .unwrap_err();
        let attempted = !matches!(case, 3 | 4);
        assert!(
            result.contains(if attempted {
                "outcome uncertain"
            } else {
                "not submitted"
            }),
            "{result}"
        );
        let expected = if attempted {
            Written::Unknown
        } else {
            Written::No
        };
        assert_eq!(written, expected);
        assert_eq!(fake.0.borrow().sets.len(), usize::from(attempted));
        let _ = held.close();
    }
}

#[test]
fn mixed_request_only_adopts_requested_legacy_fields() {
    let (held, fake, _) = live_fixture(|_| {});
    let before = clock_domains::inspect_live(&held.device).unwrap();
    let mut image = before.raw_control().to_vec();
    for (id, mhz) in [(0, 50i32), (4, 200)] {
        let slot = before
            .domains
            .iter()
            .find(|d| d.id == Some(id))
            .unwrap()
            .slot;
        let base = 0x3c + usize::from(slot) * 0x40 + 12;
        image[base..base + 4].copy_from_slice(&(mhz * 1000).to_le_bytes());
    }
    fake.0.borrow_mut().control = image;
    let fresh = clock_domains::inspect_live(&held.device).unwrap();
    let offsets = [Some(50), Some(200)];
    clock_domains::check_legacy_changes(&before, &fresh, offsets).unwrap();
    assert!(clock_domains::check_legacy_changes(&before, &fresh, [None, Some(200)]).is_err());
    fake.0.borrow_mut().control[0x38] ^= 1;
    let conflict = clock_domains::inspect_live(&held.device).unwrap();
    assert!(clock_domains::check_legacy_changes(&before, &conflict, offsets).is_err());
    held.close().unwrap();
}

/// The fake card as NVML shows it. `tuning` changes with the ordinary settings.
struct FakeCard<'a> {
    tuning: &'a Cell<([i32; 2], [u32; 4])>,
    signals: Rc<Signals>,
}

impl live::Card for FakeCard<'_> {
    fn tuning(&self) -> Result<([i32; 2], [u32; 4]), String> {
        Ok(self.tuning.get())
    }
    fn assess(&self, _: ControlLayout, _: &str) -> Result<live::Contract, String> {
        Ok(candidate())
    }
    fn events(&self) -> Result<Box<dyn EventSource>, RmError> {
        Ok(Box::new(Source(self.signals.clone())))
    }
}

/// Returns the result of a change with `-o 50 -p`, and how many times the group was written.
fn change(
    request: crate::rm::Request,
    legacy: Result<(), &str>,
    setup: impl FnOnce(&mut State),
) -> (Result<Plan, GroupError>, usize) {
    let temp = Temp::new();
    let store = temp.open().unwrap();
    let lock = store.lock(UUID).unwrap();
    let (held, fake, signals) = live_fixture(setup);
    let tuning = Cell::new(([0, 0], [1, 2, 3, 4]));
    let card = FakeCard {
        tuning: &tuning,
        signals,
    };
    let result = live::change(
        held,
        &lock,
        request,
        [Some(50), None],
        Some(9),
        card,
        |_, _| {
            assert!(fake.0.borrow().sets.is_empty(), "the group goes last");
            legacy?;
            put(&mut fake.0.borrow_mut().control, 0x48, 50_000);
            tuning.set(([50, 0], [9, 2, 3, 4]));
            Ok(())
        },
    );
    let sets = fake.0.borrow().sets.len();
    (result, sets)
}

#[test]
fn change_reports_what_happened_to_the_group() {
    const CLOSE: &str = "RM close failed: ";
    let target = |mhz| Some(vec![Setting::Domain(Domain::XbarOffset, mhz)]);
    for unclosed in [false, true] {
        // 0 is what the card already has.
        for (mhz, legacy, action, written, error) in [
            (0, Ok(()), None, Written::Yes, None),
            (100, Ok(()), None, Written::Yes, None),
            (0, Err("legacy"), None, Written::No, Some("legacy")),
            (100, Err("legacy"), None, Written::No, Some("legacy")),
            (
                100,
                Ok(()),
                Some(Action::Ignore),
                Written::Unknown,
                Some("SET outcome uncertain: full control readback mismatch"),
            ),
        ] {
            let submitted = mhz != 0 && legacy.is_ok();
            let (result, sets) = change(xbar(mhz), legacy, |state| {
                state.fail_free = unclosed;
                state.actions.extend(action);
            });
            assert_eq!(sets, usize::from(submitted));
            let e = match result {
                Ok(plan) => {
                    assert!(error.is_none() && !unclosed);
                    assert_eq!(Some(plan.settings()), target(mhz));
                    continue;
                }
                Err(e) => e,
            };
            assert_eq!((e.written, &e.targets), (written, &target(mhz)));
            assert_eq!(e.unclosed.is_some(), unclosed);
            let start = error.unwrap_or("offsets verified");
            if unclosed {
                assert!(e.reason.starts_with(&format!("{start}, {CLOSE}")), "{e}");
                assert!(e.reason.ends_with(e.unclosed.as_ref().unwrap()));
            } else {
                assert_eq!(e.reason, start);
            }
        }
    }
    let (result, sets) = change(xbar(1001), Ok(()), |_| {});
    let e = result.unwrap_err();
    assert!(e.reason.contains("outside driver range"), "{e}");
    assert_eq!((e.written, e.targets, sets), (Written::No, None, 0));
}

const XBAR: usize = 0x88;
const SYS: usize = 0x108;

fn both(xbar_mhz: i32, sys_mhz: i32) -> crate::rm::Request {
    crate::rm::Request::Set {
        xbar_mhz: Some(xbar_mhz),
        sys_mhz: Some(sys_mhz),
        xbar_mv: None,
        sys_mv: None,
    }
}

/// `[xbar, sys, xbar msvdd, sys msvdd]` in MHz and mV.
const FIELDS: [usize; 4] = [XBAR, SYS, 0x90, 0x110];

fn put_offsets(control: &mut [u8], offsets: [i32; 4]) {
    for (at, value) in FIELDS.into_iter().zip(offsets) {
        put(control, at, (value * 1000) as u32);
    }
}

fn set([xbar_mhz, sys_mhz, xbar_mv, sys_mv]: [Option<i32>; 4]) -> crate::rm::Request {
    crate::rm::Request::Set {
        xbar_mhz,
        sys_mhz,
        xbar_mv,
        sys_mv,
    }
}

#[test]
fn safer_values_are_lower_frequencies_and_higher_voltages() {
    let (held, _, _) = live_fixture(|s| put_offsets(&mut s.control, [100, -50, 10, -10]));
    let snapshot = clock_domains::inspect_live(&held.device).unwrap();
    for (request, safer) in [
        ([Some(100), Some(-50), Some(10), Some(-10)], [None; 4]),
        ([Some(101), Some(-49), Some(9), Some(-11)], [None; 4]),
        (
            [Some(99), Some(-51), Some(11), Some(-9)],
            [Some(99), Some(-51), Some(11), Some(-9)],
        ),
        (
            [Some(99), Some(-49), Some(9), Some(-9)],
            [Some(99), None, None, Some(-9)],
        ),
        (
            [Some(101), Some(-51), Some(11), Some(-11)],
            [None, Some(-51), Some(11), None],
        ),
        ([Some(99), None, None, None], [Some(99), None, None, None]),
        ([None, Some(-51), None, None], [None, Some(-51), None, None]),
        ([None, None, Some(11), None], [None, None, Some(11), None]),
        ([None, None, None, Some(-9)], [None, None, None, Some(-9)]),
        ([None, None, Some(9), None], [None; 4]),
    ] {
        let plan = snapshot.live_plan(set(request)).unwrap();
        let expected = (safer != [None; 4]).then_some(set(safer));
        assert_eq!(
            format!("{:?}", plan.safer),
            format!("{expected:?}"),
            "{request:?}"
        );
    }
    let reset = snapshot.live_plan(crate::rm::Request::Reset).unwrap();
    assert!(reset.safer.is_none());
    for (xbar, sys, differs) in [(100, -50, false), (99, -50, true), (100, -49, true)] {
        assert_eq!(snapshot.differs(both(xbar, sys)), differs);
    }
    held.close().unwrap();
}

/// Two changes under one lock, as an apply with a clock lock makes them.
#[test]
fn safer_part_is_written_first() {
    const NOW: [i32; 4] = [100, 0, 10, 0];
    let temp = Temp::new();
    let store = temp.open().unwrap();
    let lock = store.lock(UUID).unwrap();
    let names = [
        Domain::XbarOffset,
        Domain::SysOffset,
        Domain::XbarMsvdd,
        Domain::SysMsvdd,
    ];
    // What the card has after the first write, and what another program makes of it.
    for (request, between, other) in [
        // Frequency and voltage down, then up.
        ([Some(0), None, Some(5), None], [0, 0, 10, 0], None),
        ([Some(150), None, Some(20), None], [100, 0, 20, 0], None),
        // One domain each way.
        ([Some(0), Some(50), Some(20), Some(-5)], [0, 0, 20, 0], None),
        (
            [Some(150), Some(-50), Some(5), Some(5)],
            [100, -50, 10, 5],
            None,
        ),
        // One value, and nothing left for the last write.
        ([None, None, Some(20), None], [100, 0, 20, 0], None),
        ([Some(0), None, None, None], [0, 0, 10, 0], None),
        // The first write is undone, or a value of the last one becomes less safe.
        ([Some(0), Some(50), None, None], [0, 0, 10, 0], Some(NOW)),
        ([None, None, Some(20), None], [100, 0, 20, 0], Some(NOW)),
        (
            [Some(0), Some(50), None, None],
            [0, 0, 10, 0],
            Some([0, 60, 10, 0]),
        ),
        (
            [Some(0), None, Some(5), None],
            [0, 0, 10, 0],
            Some([0, 0, 0, 0]),
        ),
    ] {
        let tuning = Cell::new(([0, 0], [1, 2, 3, 4]));
        let (held, fake, signals) = live_fixture(|s| put_offsets(&mut s.control, NOW));
        let mut expected = fake.0.borrow().control.clone();
        let snapshot = clock_domains::inspect_live(&held.device).unwrap();
        let safer = snapshot.live_plan(set(request)).unwrap().safer.unwrap();
        let card = FakeCard {
            tuning: &tuning,
            signals,
        };
        live::change(held, &lock, safer, [None; 2], None, card, |_, _| Ok(())).unwrap();
        put_offsets(&mut expected, between);
        assert_eq!(fake.0.borrow().sets, [expected.clone()], "{request:?}");

        let start = other.unwrap_or(between);
        put_offsets(&mut expected, start);
        let (held, fake, signals) = live_fixture(|s| s.control = expected.clone());
        let card = FakeCard {
            tuning: &tuning,
            signals,
        };
        let all = set(request);
        let mut seen = None;
        live::change(held, &lock, all, [None; 2], None, card, |pending, safer| {
            assert!(fake.0.borrow().sets.is_empty());
            seen = Some((pending.to_vec(), safer));
            Ok(())
        })
        .unwrap();
        let (mut pending, safer) = seen.unwrap();
        assert_eq!(safer, other.is_some(), "{request:?}");
        let mut left: Vec<_> = (0..4)
            .filter(|i| request[*i].is_some_and(|v| v != start[*i]))
            .map(|i| Setting::Domain(names[i], request[i].unwrap()))
            .collect();
        for settings in [&mut pending, &mut left] {
            settings.sort_by_key(|s| format!("{s:?}"));
        }
        assert_eq!(pending, left);
        let end: Vec<_> = (0..4).map(|i| request[i].unwrap_or(start[i])).collect();
        put_offsets(&mut expected, end.try_into().unwrap());
        assert_eq!(fake.0.borrow().control, expected);
        assert_eq!(fake.0.borrow().sets.len(), usize::from(!left.is_empty()));
    }
}

#[test]
fn change_stops_if_something_else_changes_the_card() {
    #[derive(Clone, Copy, PartialEq)]
    enum When {
        Preflight,
        NoTuning,
        OtherTuning,
        OtherControl,
    }
    use When::*;
    const TUNING: &str = "unexpected NVML offset or power readback, skipping experimental offsets";
    let temp = Temp::new();
    let store = temp.open().unwrap();
    let lock = store.lock(UUID).unwrap();
    // 0 is what the card already has, so there is no write whose own checks could stop it.
    for (when, mhz, error) in [
        (Preflight, 100, "clock group changed during preflight"),
        (NoTuning, 0, TUNING),
        (NoTuning, 100, TUNING),
        (OtherTuning, 0, TUNING),
        (OtherControl, 0, "unexpected RM change during NVML tuning"),
        (OtherControl, 100, "unexpected RM change during NVML tuning"),
    ] {
        let (held, fake, signals) = live_fixture(|_| {});
        if when == Preflight {
            let fake = fake.clone();
            *signals.on_poll.borrow_mut() = Some(Box::new(move |polls| {
                if polls == 1 {
                    fake.0.borrow_mut().control[0x38] ^= 1;
                }
            }));
        }
        let tuning = Cell::new(([0, 0], [1, 2, 3, 4]));
        let card = FakeCard {
            tuning: &tuning,
            signals,
        };
        let offsets = [Some(50), None];
        let result = live::change(held, &lock, xbar(mhz), offsets, None, card, |_, _| {
            assert!(when != Preflight, "the ordinary settings must not run");
            put(&mut fake.0.borrow_mut().control, 0x48, 50_000);
            match when {
                NoTuning => {}
                OtherTuning => tuning.set(([50, 7], [1, 2, 3, 4])),
                _ => tuning.set(([50, 0], [1, 2, 3, 4])),
            }
            if when == OtherControl {
                fake.0.borrow_mut().control[0x38] ^= 1;
            }
            Ok(())
        });
        let e = result.unwrap_err();
        assert!(e.reason.contains(error), "{e}");
        assert_eq!(e.written, Written::No);
        assert!(fake.0.borrow().sets.is_empty());
    }
}

// Literal R615 capture locations, independent of the planner and decoder.
// XBAR slot 1, SYS slot 3. Rail 0 immediately precedes each rail 1 field.
#[test]
fn direct_all_offset_combinations_preserve_other_rails_and_submit_once() {
    use crate::rm::Request;
    let temp = Temp::new();
    let store = temp.open().unwrap();
    let lock = store.lock(UUID).unwrap();
    for bits in 1..16 {
        let request = Request::Set {
            xbar_mhz: (bits & 1 != 0).then_some(123),
            sys_mhz: (bits & 2 != 0).then_some(-76),
            xbar_mv: (bits & 4 != 0).then_some(-50),
            sys_mv: (bits & 8 != 0).then_some(50),
        };
        let (mut held, fake, signals) = live_fixture(|s| {
            for (at, value) in [
                (0x88, 101),
                (0x8c, 202),
                (0x90, 303),
                (0x108, 404),
                (0x10c, 505),
                (0x110, 606),
            ] {
                put(&mut s.control, at, value);
            }
        });
        let mut expected = fake.0.borrow().control.clone();
        for (bit, at, value) in [
            (1, 0x88, 123000i32),
            (2, 0x108, -76000),
            (4, 0x90, -50000),
            (8, 0x110, 50000),
        ] {
            if bits & bit != 0 {
                put(&mut expected, at, value as u32);
            }
        }
        let contract = candidate();
        let permit = live::LivePermit::admit(&mut held, contract, request, || {
            Ok(Box::new(Source(signals)))
        })
        .unwrap();
        let mut written = Written::No;
        assert!(permit
            .execute(&mut held, &lock, &mut written, || Ok(()))
            .unwrap());
        held.close().unwrap();
        assert_eq!(fake.0.borrow().sets, [expected], "mask {bits}");
    }
}

#[test]
fn direct_unqualified_voltage_and_invalid_requests_never_submit() {
    use crate::rm::Request;
    for (sys, volts, reason) in [
        (0, Some(0), "read-only"),
        (12, Some(-5), "read-only"),
        (0, Some(51), "nvoc policy"),
        (0, Some(-51), "nvoc policy"),
        (1001, None, "driver range"),
        (i32::MIN, None, "overflows"),
    ] {
        let (mut held, fake, signals) = live_fixture(|s| s.pci_id = Some(0x2d19_10de));
        let request = Request::Set {
            xbar_mhz: Some(1),
            sys_mhz: Some(sys),
            xbar_mv: volts,
            sys_mv: volts,
        };
        let result = live::LivePermit::admit(&mut held, candidate(), request, || {
            Ok(Box::new(Source(signals)))
        });
        let error = result.err().unwrap().to_string();
        assert!(error.contains(reason));
        let read_only = reason == "read-only";
        assert_eq!(error.contains("PCI 10de:2d19"), read_only);
        assert_eq!(error.contains("is read-only for this device"), read_only);
        assert!(!error.contains("https://"));
        assert_eq!(
            error.matches("nvoc github issues").count(),
            usize::from(read_only)
        );
        held.close().unwrap();
        assert!(fake.0.borrow().sets.is_empty());
    }
}

#[test]
fn reset_only_targets_qualified_domains_and_verifies_post_nvml_state() {
    use crate::rm::{clock_domains::direct::VoltageSupport, Request};
    let (held, fake, _) = live_fixture(|s| {
        for at in [0x88, 0x108, 0x90, 0x110] {
            put(&mut s.control, at, 75000);
        }
    });
    let snapshot = clock_domains::inspect_live(&held.device).unwrap();
    for (xbar, sys) in [(false, false), (true, false), (false, true), (true, true)] {
        let plan = snapshot
            .plan(Request::Reset, VoltageSupport::simulated(xbar, sys))
            .unwrap()
            .writable()
            .unwrap();
        let mut expected = snapshot.raw_control().to_vec();
        put(&mut expected, 0x88, 0);
        put(&mut expected, 0x108, 0);
        if xbar {
            put(&mut expected, 0x90, 0);
        }
        if sys {
            put(&mut expected, 0x110, 0);
        }
        assert_eq!(plan.image.as_slice(), expected);
    }
    let reset = snapshot
        .live_plan(Request::Reset)
        .unwrap()
        .writable()
        .unwrap();
    fake.0.borrow_mut().control.copy_from_slice(&reset.image);
    reset
        .verify_reset(&clock_domains::inspect_live(&held.device).unwrap())
        .unwrap();
    put(&mut fake.0.borrow_mut().control, 0x108, 1);
    assert!(reset
        .verify_reset(&clock_domains::inspect_live(&held.device).unwrap(),)
        .is_err());
    assert!(fake.0.borrow().sets.is_empty());
    held.close().unwrap();
}

#[test]
fn changed_voltage_topology_blocks_mixed_apply_and_preserves_requests_on_reset() {
    use crate::rm::Request;
    let (held, fake, _) = live_fixture(|s| {
        // Swap the two equal-range domain identities in an otherwise valid group.
        put(&mut s.info, 0x30 + 0x180 + 4, 4);
        put(&mut s.info, 0x30 + 3 * 0x180 + 4, 2);
        put(&mut s.control, 0x90, 5000);
        put(&mut s.control, 0x110, (-5000i32) as u32);
        put(&mut s.control, 0x88, 100000);
    });
    let snapshot = clock_domains::inspect_live(&held.device).unwrap();
    let mixed = Request::Set {
        xbar_mhz: Some(10),
        sys_mhz: Some(0),
        xbar_mv: Some(0),
        sys_mv: Some(5),
    };
    assert!(snapshot.live_plan(mixed).unwrap().writable().is_err());
    let mut expected = snapshot.raw_control().to_vec();
    put(&mut expected, 0x88, 0);
    let reset = snapshot
        .live_plan(Request::Reset)
        .unwrap()
        .writable()
        .unwrap();
    assert_eq!(reset.image.as_slice(), expected);
    assert!(fake.0.borrow().sets.is_empty());
    held.close().unwrap();
}

#[test]
fn desktop_5090_voltage_is_model_based_and_rechecked_before_set() {
    use crate::rm::Request;
    let request = Request::Set {
        xbar_mhz: None,
        sys_mhz: None,
        xbar_mv: Some(5),
        sys_mv: Some(-5),
    };
    let (mut held, fake, signals) = live_fixture(|s| s.identity.vbios = "different VBIOS".into());
    let permit = live::LivePermit::admit(&mut held, candidate(), request, || {
        Ok(Box::new(Source(signals)))
    })
    .unwrap();
    fake.0.borrow_mut().pci_id = Some(0x2c18_10de);
    assert!(permit.submit(&mut held).is_err());
    assert!(fake.0.borrow().sets.is_empty());
    held.close().unwrap();

    let (held, fake, _) = live_fixture(|s| s.identity.vbios = "different VBIOS".into());
    let snapshot = clock_domains::inspect_live(&held.device).unwrap();
    let mut expected = snapshot.raw_control().to_vec();
    put(&mut expected, 0x90, 5000);
    put(&mut expected, 0x110, (-5000i32) as u32);
    let plan = snapshot.live_plan(request).unwrap().writable().unwrap();
    assert_eq!(plan.image.as_slice(), expected);
    fake.0.borrow_mut().control = expected;
    let mut applied = clock_domains::inspect_live(&held.device).unwrap();
    for pci in [
        None,
        Some(0),
        Some(u32::MAX),
        Some(0x2b85_1234),
        Some(0x10de_2b85),
        Some(0x2b87_10de),
        Some(0x2c18_10de),
        Some(0x2d19_10de),
        Some(0x2d18_10de),
        Some(0x2c19_10de),
    ] {
        applied.pci_id = pci;
        let preview = applied.live_plan(request).unwrap();
        let reportable = matches!(pci, Some(id) if id & 0xffff == 0x10de);
        assert_eq!(
            preview
                .blocker
                .as_deref()
                .unwrap()
                .contains("nvoc github issues"),
            reportable
        );
        assert!(preview.writable().is_err());
        let reset = applied
            .live_plan(Request::Reset)
            .unwrap()
            .writable()
            .unwrap();
        assert_eq!(reset.image, applied.raw_control());
        assert!(applied.live_plan(xbar(10)).unwrap().writable().is_ok());
    }
    held.close().unwrap();
}

#[test]
fn info_has_the_voltage_limits_of_a_write() {
    use crate::rm::Request;
    for (pci_id, swapped, writable) in [
        (Some(0x2b85_10de), false, true),
        (Some(0x2d05_10de), false, true),
        (Some(0x2b85_10de), true, false),
        (Some(0x2d19_10de), false, false),
        (None, false, false),
    ] {
        let (mut held, _, _) = live_fixture(|s| {
            s.pci_id = pci_id;
            if swapped {
                put(&mut s.info, 0x30 + 0x180 + 4, 4);
                put(&mut s.info, 0x30 + 3 * 0x180 + 4, 2);
            }
        });
        let snapshot = held.checked_snapshot().unwrap();
        held.device.pci_id = pci_id;
        let info = clock_domains::read_offsets(&held.device).unwrap();
        for (index, domain) in info.into_iter().enumerate() {
            let accepts = |mv| {
                let mv = [0, 1].map(|i| (i == index).then_some(mv));
                let request = Request::Set {
                    xbar_mhz: None,
                    sys_mhz: None,
                    xbar_mv: mv[0],
                    sys_mv: mv[1],
                };
                let plan = snapshot.live_plan(request);
                plan.and_then(Plan::writable).is_ok()
            };
            let range = domain.unwrap().msvdd_range_mv;
            assert_eq!(range.is_some(), writable, "{pci_id:x?}");
            let (min, max) = range.unwrap_or((0, 0));
            assert_eq!([min, max].map(accepts), [writable; 2]);
            assert_eq!([min - 1, max + 1].map(accepts), [false; 2]);
        }
        held.close().unwrap();
    }
}

#[test]
fn desktop_msvdd_apply_and_reset_preserve_the_other_rail() {
    use crate::rm::Request;
    let request = Request::Set {
        xbar_mhz: None,
        sys_mhz: None,
        xbar_mv: Some(5),
        sys_mv: Some(-5),
    };
    for (device, xbar_at, sys_at) in [
        (0x2d05u32, 0x8c, 0x10c),
        (0x2f06, 0x8c, 0x10c),
        (0x2d04, 0x8c, 0x10c),
        (0x2f04, 0x8c, 0x10c), // RTX 5070 GB205
        (0x2c09, 0x90, 0x110), // RTX 5070 GB203
        (0x2c05, 0x90, 0x110),
        (0x2c02, 0x90, 0x110),
        (0x2b85, 0x90, 0x110),
    ] {
        let (mut held, fake, signals) = live_fixture(|s| {
            s.pci_id = Some((device << 16) | 0x10de);
            for (at, value) in [(0x8c, 1000), (0x90, 2000), (0x10c, 3000), (0x110, 4000)] {
                put(&mut s.control, at, value);
            }
        });
        let mut expected = fake.0.borrow().control.clone();
        let permit = live::LivePermit::admit(&mut held, candidate(), request, || {
            Ok(Box::new(Source(signals)))
        })
        .unwrap();
        permit.submit(&mut held).unwrap();
        put(&mut expected, xbar_at, 5000);
        put(&mut expected, sys_at, (-5000i32) as u32);
        assert_eq!(fake.0.borrow().sets, [expected.clone()], "PCI {device:x}");
        let snapshot = clock_domains::inspect_live(&held.device).unwrap();
        let repeat = snapshot.live_plan(request).unwrap().writable().unwrap();
        assert!(repeat.preview.iter().all(|line| line.contains("no change")));
        assert_eq!(
            repeat.settings(),
            [
                Setting::Domain(Domain::XbarMsvdd, 5),
                Setting::Domain(Domain::SysMsvdd, -5)
            ]
        );
        let reset = snapshot
            .live_plan(Request::Reset)
            .unwrap()
            .writable()
            .unwrap();
        put(&mut expected, xbar_at, 0);
        put(&mut expected, sys_at, 0);
        put(&mut expected, 0x88, 0);
        put(&mut expected, 0x108, 0);
        assert_eq!(reset.image.as_slice(), expected);
        assert_eq!(
            reset.settings(),
            [
                Domain::XbarOffset,
                Domain::XbarMsvdd,
                Domain::SysOffset,
                Domain::SysMsvdd
            ]
            .map(|domain| Setting::Domain(domain, 0))
        );
        held.close().unwrap();
    }
}

#[test]
fn changes_after_preflight_block_submission() {
    for case in 0..7 {
        let (mut held, fake, signals) = live_fixture(|_| {});
        let permit = live::LivePermit::admit(&mut held, candidate(), xbar(1), || {
            Ok(Box::new(Source(signals)))
        })
        .unwrap();
        {
            let mut s = fake.0.borrow_mut();
            match case {
                0 => s.reset_flag = 1,
                1 => s.reset_flag = 0xff,
                2 => s.reset_status = NV_ERR_NOT_SUPPORTED,
                3 => s.suspend = true,
                4 => s.driver.push('1'),
                5 => s.identity.vbios.push('1'),
                _ => s.info[0x2f] ^= 1,
            }
        }
        assert!(permit.submit(&mut held).is_err(), "case {case}");
        assert!(fake.0.borrow().sets.is_empty());
        held.close().unwrap();
    }
}
