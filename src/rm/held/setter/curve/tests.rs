use super::*;
use crate::{
    cli::curve::Selector,
    rm::{
        lock::Store,
        vf_points::tests::{put, replies, Fake, State, UUID},
    },
};
use std::{
    cell::{Cell, RefCell},
    io,
    os::unix::fs::DirBuilderExt,
    path::PathBuf,
    rc::Rc,
};

const POINTS: usize = 80;
const SET: u32 = 0x2080_d02d;
const TUNING: Tuning = ([100, 3000], [500_000, 500_000, 400_000, 600_000]);

fn control_at(point: usize) -> usize {
    0x24 + point * 16
}

fn status_at(point: usize) -> usize {
    0x28 + point * 24
}

fn stored(state: &State, point: usize) -> i32 {
    let at = control_at(point) + 8;
    i32::from_le_bytes(state.replies.control[at..at + 4].try_into().unwrap())
}

/// Base clocks rise from 1000 to 2580MHz in 20MHz steps.
fn base_khz(point: usize) -> i32 {
    1_000_000 + point as i32 * 20_000
}

/// Report base plus offset, and raise every point to the highest one before it.
fn update_clocks(state: &mut State) {
    let mut highest = 0;
    for point in 0..POINTS {
        highest = highest.max(base_khz(point) + stored(state, point));
        put(
            &mut state.replies.status,
            status_at(point) + 4,
            highest as u32,
        );
    }
}

/// What a driver does with the image: only masked entries matter.
fn store(state: &mut State, image: &[u8]) {
    for point in (0..255).filter(|p| image[4 + p / 8] & (1 << (p % 8)) != 0) {
        let at = control_at(point) + 8;
        state.replies.control[at..at + 4].copy_from_slice(&image[at..at + 4]);
    }
}

type OnSet = fn(&mut State, &mut [u8]) -> io::Result<u32>;

fn apply(state: &mut State, image: &mut [u8]) -> io::Result<u32> {
    store(state, image);
    update_clocks(state);
    Ok(0)
}

struct Temp(PathBuf);

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Events(Rc<Cell<i16>>);

impl EventSource for Events {
    fn key(&self) -> u32 {
        3
    }
    fn bind(&mut self, _: u32) -> Result<(), RmError> {
        Ok(())
    }
    fn unbind(&mut self, _: u32) -> Result<(), RmError> {
        Ok(())
    }
    fn poll(&mut self, _: Duration) -> io::Result<i16> {
        Ok(self.0.get())
    }
}

/// One GPU with a uniform +100MHz table, and everything a write asks of its host.
struct Rig {
    fake: Fake,
    sets: Rc<RefCell<Vec<Vec<u8>>>>,
    event: Rc<Cell<i16>>,
    qualified: Result<(), String>,
    tuning: RefCell<Vec<Result<Tuning, String>>>,
    pauses: Cell<usize>,
    on_pause: Option<fn(&mut State)>,
    lock_uuid: &'static str,
    journal: bool,
}

impl Rig {
    fn new(on_set: OnSet) -> Self {
        let mut r = replies(POINTS, |i| 500_000 + i * 5000);
        for point in 0..POINTS + 2 {
            put(&mut r.control, control_at(point) + 8, 100_000);
        }
        for point in 0..POINTS {
            put(&mut r.status, status_at(point) + 16, base_khz(point) as u32);
        }
        let fake = Fake::new(r);
        let sets = Rc::new(RefCell::new(Vec::new()));
        let seen = sets.clone();
        let mut state = fake.0.borrow_mut();
        update_clocks(&mut state);
        state.hook = Some(Box::new(move |state, command, bytes| match command {
            SET => {
                seen.borrow_mut().push(bytes.to_vec());
                Some(on_set(state, bytes))
            }
            0x2080_0301 => Some(Ok(0)),
            _ => None,
        }));
        drop(state);
        Self {
            fake,
            sets,
            event: Rc::default(),
            qualified: Ok(()),
            tuning: RefCell::new(vec![]),
            pauses: Cell::new(0),
            on_pause: None,
            lock_uuid: UUID,
            journal: false,
        }
    }

    /// Wrap the hook, so a test can act on one control before the fixture sees it.
    fn before(&self, mut act: impl FnMut(&mut State, u32) + 'static) {
        let mut hook = self.fake.0.borrow_mut().hook.take().unwrap();
        self.fake.0.borrow_mut().hook = Some(Box::new(move |state, command, bytes| {
            act(state, command);
            hook(state, command, bytes)
        }));
    }

    fn try_run(&self, edit: &Edit) -> Result<Outcome, AppError> {
        let directory = Temp(std::env::temp_dir().join(format!(
            "nvoc-curve-set-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        )));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory.0)
            .unwrap();
        let store = Store::for_test(&directory.0).unwrap();
        let lock = store.lock(self.lock_uuid).unwrap();
        if self.journal {
            let state = directory.0.join("nvoc");
            let entry = std::fs::read_dir(&state).unwrap().next().unwrap().unwrap();
            let name = entry.file_name().into_string().unwrap();
            let journal = name.replace(".lock", ".json");
            std::fs::write(state.join(journal), "x").unwrap();
        }
        let mut environment = self.fake.clone();
        let initial = environment.probe().unwrap();
        let clock = ClockGuard::new(initial.clock).unwrap();
        let device = self.fake.mapped(initial.identity.clone());
        let held = Held::from_parts(device, environment, initial, clock);
        let outcome = write(held, &lock, edit, self);
        assert!(self.sets.borrow().len() <= 1, "more than one SET");
        outcome
    }

    fn run(&self, edit: &Edit) -> Outcome {
        self.try_run(edit).unwrap_or_else(|e| panic!("{e}"))
    }
}

impl Host for Rig {
    fn qualify(&self, driver: &str) -> Result<(), String> {
        assert_eq!(driver, "999.1");
        self.qualified.clone()
    }
    fn events(&self) -> Result<Box<dyn EventSource>, RmError> {
        Ok(Box::new(Events(self.event.clone())))
    }
    fn tuning(&self) -> Result<Tuning, String> {
        self.tuning.borrow_mut().pop().unwrap_or(Ok(TUNING))
    }
    fn pause(&self, delay: Duration) {
        assert_eq!(delay, Duration::from_millis(200));
        self.pauses.set(self.pauses.get() + 1);
        if let Some(act) = self.on_pause {
            act(&mut self.fake.0.borrow_mut());
        }
    }
}

fn set(points: &[(u16, i32)]) -> Edit {
    let sets = points
        .iter()
        .map(|&(p, mhz)| (Selector::Points(p, p), mhz * 1000))
        .collect();
    Edit::Change {
        sets,
        flatten: None,
    }
}

fn flatten(point: u16) -> Edit {
    Edit::Change {
        sets: vec![],
        flatten: Some(Selector::Points(point, point)),
    }
}

fn reason(outcome: &Outcome) -> String {
    outcome.message().unwrap_or_default()
}

/// Every write ends in one of these states with this reason, after at most one SET.
fn check(rig: &Rig, edit: &Edit, status: Status, expected: &str, sets: usize) {
    let outcome = rig.run(edit);
    let error = reason(&outcome);
    assert_eq!(outcome.status, status, "{error}");
    assert!(error.contains(expected), "{error}");
    assert_eq!(rig.sets.borrow().len(), sets, "{expected}");
    let recovery = matches!(
        status,
        Status::Partial | Status::NotFlat | Status::Uncertain
    );
    assert_eq!(error.contains(RECOVERY), recovery, "{error}");
}

#[test]
fn the_image_is_sparse_and_exact() {
    let rig = Rig::new(apply);
    let before = rig.fake.0.borrow().replies.control.clone();
    let outcome = rig.run(&set(&[(3, -15), (9, 100), (72, 130)]));
    assert_eq!(outcome.status, Status::Applied, "{}", reason(&outcome));
    let mut image = vec![0; 0x1014];
    // Points 3 and 72. Point 9 already stores +100MHz.
    image[4] = 0b1000;
    image[4 + 9] = 1;
    image[0x24 + 3 * 16] = 7;
    image[0x24 + 3 * 16 + 8..][..4].copy_from_slice(&[0x68, 0xc5, 0xff, 0xff]);
    image[0x24 + 72 * 16] = 7;
    image[0x24 + 72 * 16 + 8..][..4].copy_from_slice(&[0xd0, 0xfb, 0x01, 0x00]);
    assert_eq!(*rig.sets.borrow(), [image]);
    let mut wanted = before;
    wanted[0x24 + 3 * 16 + 8..][..4].copy_from_slice(&(-15_000i32).to_le_bytes());
    wanted[0x24 + 72 * 16 + 8..][..4].copy_from_slice(&130_000i32.to_le_bytes());
    let state = rig.fake.0.borrow();
    assert_eq!(state.replies.control, wanted);
    let read = outcome.read_khz.unwrap();
    assert_eq!(
        (read.len(), read[3], read[9], read[72]),
        (POINTS, -15_000, 100_000, 130_000)
    );
}

#[test]
fn reset_masks_every_point_but_no_memory_point() {
    let rig = Rig::new(apply);
    let outcome = rig.run(&Edit::Reset);
    assert_eq!(outcome.status, Status::Applied, "{}", reason(&outcome));
    assert!(
        outcome.plan.warnings.is_empty(),
        "{:?}",
        outcome.plan.warnings
    );
    let sets = rig.sets.borrow();
    assert_eq!(sets[0][4..0x24], [&[0xff; 10][..], &[0; 22]].concat());
    let state = rig.fake.0.borrow();
    assert!((0..POINTS).all(|p| stored(&state, p) == 0));
    assert_eq!((stored(&state, 80), stored(&state, 81)), (100_000, 100_000));
}

#[test]
fn unchanged_and_refused_edits_send_nothing() {
    let mut rig = Rig::new(apply);
    rig.qualified = Err("not checked for these".into());
    check(&rig, &set(&[(5, 100)]), Status::Unchanged, "", 0);
    for (edit, expected) in [
        (set(&[(80, 0)]), "not found"),
        (flatten(79), "no point is above it"),
    ] {
        let mut rig = Rig::new(apply);
        rig.qualified = Err("not checked for these".into());
        check(&rig, &edit, Status::Failed, expected, 0);
    }
}

#[test]
fn every_check_before_the_set_stops_it() {
    type Break = fn(&mut Rig);
    let breaks: [(&str, Break); 8] = [
        ("nothing was sent: unknown library", |r| {
            r.qualified = Err("unknown library".into())
        }),
        ("nothing was sent: wrong GPU lock", |r| {
            r.lock_uuid = "GPU-12345678-1234-1234-1234-123456789abe"
        }),
        ("recovery journal requires inspection", |r| r.journal = true),
        (
            "nothing was sent: RM session invalidated: notification observer",
            |r| r.event.set(1),
        ),
        ("nothing was sent: no limits", |r| {
            r.tuning = RefCell::new(vec![Err("no limits".into())])
        }),
        ("the V/F table changed after planning", |r| {
            let mut reads = 0;
            r.before(move |state, command| {
                reads += usize::from(command == 0x2080_902c);
                if command == 0x2080_902c && reads == 2 {
                    put(&mut state.replies.control, control_at(40) + 8, 99_000);
                }
            });
        }),
        ("notification observer revoked", |r| {
            // During the last read before the SET.
            let event = r.event.clone();
            let mut reads = 0;
            r.before(move |_, command| {
                reads += usize::from(command == 0x2080_902c);
                event.set(i16::from(reads == 2));
            });
        }),
        ("nothing was sent: RM session invalidated", |r| {
            let mut reads = 0;
            r.before(move |state, command| {
                reads += usize::from(command == 0x2080_902a);
                state.reset_required = u8::from(reads == 2);
            });
        }),
    ];
    for (expected, change) in breaks {
        let mut rig = Rig::new(apply);
        change(&mut rig);
        check(&rig, &set(&[(5, 90)]), Status::Failed, expected, 0);
    }
    let rig = Rig::new(apply);
    rig.fake.0.borrow_mut().replies.control[0] = 0;
    assert!(rig.try_run(&Edit::Reset).is_err(), "an unreadable table");
    assert!(rig.sets.borrow().is_empty());
}

#[test]
fn driver_errors_are_failed_only_when_nothing_changed() {
    let edit = set(&[(5, 90), (6, 95)]);
    let cases: [(OnSet, Status, &str); 7] = [
        (
            |_, _| Ok(0x1f),
            Status::Failed,
            "table unchanged: RM control 0x2080d02d",
        ),
        (
            |_, _| Err(io::Error::from_raw_os_error(libc::EIO)),
            Status::Failed,
            "table unchanged: ioctl",
        ),
        (
            |_, _| Ok(0),
            Status::Failed,
            "accepted the change, but the table did not",
        ),
        (
            |s, b| apply(s, b).map(|_| 0x1f),
            Status::Uncertain,
            "status=0x1f",
        ),
        (
            |s, b| apply(s, b).and(Err(io::Error::from_raw_os_error(libc::EIO))),
            Status::Uncertain,
            "ioctl",
        ),
        (
            |s, b| {
                put(&mut s.replies.control, control_at(7) + 8, 1000);
                apply(s, b)
            },
            Status::Uncertain,
            "outside the requested points",
        ),
        (
            |s, b| {
                apply(s, b)?;
                put(&mut s.replies.control, control_at(6) + 8, 100_000);
                Ok(0)
            },
            Status::Partial,
            "point 6 stores +100MHz instead of +95MHz",
        ),
    ];
    for (on_set, status, expected) in cases {
        let rig = Rig::new(on_set);
        check(&rig, &edit, status, expected, 1);
    }
}

#[test]
fn a_reply_that_overwrites_the_image_does_not_change_the_comparison() {
    let rig = Rig::new(|state, image| {
        apply(state, image)?;
        image.fill(0xa5);
        Ok(0)
    });
    check(&rig, &set(&[(5, 90)]), Status::Applied, "", 1);
}

#[test]
fn side_effects_and_lost_context_are_uncertain() {
    let edit = set(&[(5, 90)]);
    let cases: [(OnSet, &str); 6] = [
        (
            |s, b| {
                s.domain_offset = 5000;
                apply(s, b)
            },
            "clock-domain settings changed",
        ),
        (
            |s, b| {
                s.failure = Some((0x2080_9019, 0x1f));
                apply(s, b)
            },
            "clock-domain settings could not be read",
        ),
        (
            |s, b| {
                s.replies.info[0x24 + 80 * 3 + 2] ^= 1;
                apply(s, b)
            },
            "point information changed",
        ),
        (
            |s, b| {
                s.failure = Some((0x2080_902c, 0x1f));
                apply(s, b)
            },
            "no readback: RM control 0x2080902c",
        ),
        (
            |s, b| {
                s.reset_required = 1;
                apply(s, b)
            },
            "GPU reset is required",
        ),
        (
            // A rejection next to a side effect is not a clean failure.
            |s, _| {
                s.domain_offset = 5000;
                Ok(0x1f)
            },
            "status=0x1f",
        ),
    ];
    for (on_set, expected) in cases {
        check(&Rig::new(on_set), &edit, Status::Uncertain, expected, 1);
    }

    let rig = Rig::new(apply);
    let event = rig.event.clone();
    rig.before(move |_, command| {
        if command == SET {
            event.set(1);
        }
    });
    let error = rig.run(&edit).error.unwrap();
    assert!(
        error.starts_with("RM session invalidated: notification observer"),
        "{error}"
    );
}

#[test]
fn memory_and_power_must_stay_but_the_graphics_offset_may_move() {
    let edit = set(&[(5, 90)]);
    let (offsets, power) = TUNING;
    for (after, expected) in [
        (Ok(([100, 0], power)), "memory offset or power limit"),
        (Ok((offsets, [1, 2, 3, 4])), "memory offset or power limit"),
        (Err("NVML is gone".to_owned()), "NVML is gone"),
    ] {
        let mut rig = Rig::new(apply);
        rig.tuning = RefCell::new(vec![after, Ok(TUNING)]);
        check(&rig, &edit, Status::Uncertain, expected, 1);
    }
    let mut rig = Rig::new(apply);
    rig.tuning = RefCell::new(vec![Ok(([0, 3000], power)), Ok(TUNING)]);
    let outcome = rig.run(&edit);
    assert_eq!(outcome.status, Status::Applied);
    assert_eq!(
        outcome.plan.warnings,
        ["the reported graphics offset moved from +100MHz to +0MHz"]
    );
}

#[test]
fn a_flatten_reports_its_plateau() {
    // The anchor requests 2300MHz.
    let rig = Rig::new(apply);
    let outcome = rig.run(&flatten(60));
    assert_eq!(outcome.status, Status::Applied, "{}", reason(&outcome));
    assert_eq!(outcome.plateau_khz, Some(2_300_000));
    assert!(outcome.plan.warnings.is_empty());
    assert_eq!(rig.pauses.get(), 0);
}

#[test]
fn clocks_that_never_become_flat_are_reported_after_five_reads() {
    let cases: [(OnSet, &str); 3] = [
        (
            // The clocks never follow.
            |s, b| {
                store(s, b);
                Ok(0)
            },
            "point 79 (895mV) reports 2680MHz, above the 2300MHz requested at point 60 (800mV)",
        ),
        (
            |s, b| {
                apply(s, b)?;
                put(&mut s.replies.status, status_at(70) + 4, 2_000_000);
                Ok(0)
            },
            "point 70 (850mV) reports 2000MHz, below the 2300MHz at point 60 (800mV)",
        ),
        (
            |s, b| {
                apply(s, b)?;
                put(&mut s.replies.status, status_at(60) + 4, 2_200_000);
                Ok(0)
            },
            "point 61 (805mV) reports 2300MHz, above the 2200MHz at point 60 (800mV)",
        ),
    ];
    for (on_set, expected) in cases {
        let rig = Rig::new(on_set);
        check(&rig, &flatten(60), Status::NotFlat, expected, 1);
        assert_eq!(rig.pauses.get(), 4);
    }
}

fn shift_top(state: &mut State, khz: i32) {
    for point in 60..POINTS {
        put(
            &mut state.replies.status,
            status_at(point) + 4,
            (2_300_000 + khz) as u32,
        );
    }
}

#[test]
fn plateau_tolerance_is_fifteen_mhz_on_both_sides() {
    let cases: [(OnSet, Status, usize); 4] = [
        (
            |s, b| apply(s, b).inspect(|_| shift_top(s, 15_000)),
            Status::Applied,
            0,
        ),
        (
            |s, b| apply(s, b).inspect(|_| shift_top(s, 15_001)),
            Status::NotFlat,
            4,
        ),
        (
            |s, b| apply(s, b).inspect(|_| shift_top(s, -15_000)),
            Status::Applied,
            0,
        ),
        (
            |s, b| apply(s, b).inspect(|_| shift_top(s, -15_001)),
            Status::Applied,
            4,
        ),
    ];
    for (on_set, status, pauses) in cases {
        let rig = Rig::new(on_set);
        let outcome = rig.run(&flatten(60));
        assert_eq!(outcome.status, status, "{}", reason(&outcome));
        assert_eq!(rig.pauses.get(), pauses);
        if status == Status::Applied && pauses == 4 {
            assert_eq!(
                outcome.plan.warnings,
                ["point 60 (800mV) reports 2284.999MHz, below its requested 2300MHz"]
            );
        }
    }
}

#[test]
fn late_clocks_are_waited_for() {
    let mut rig = Rig::new(|s, b| {
        store(s, b);
        Ok(0)
    });
    rig.on_pause = Some(update_clocks);
    let outcome = rig.run(&flatten(60));
    assert_eq!(outcome.status, Status::Applied, "{}", reason(&outcome));
    assert_eq!(
        (outcome.plateau_khz, rig.pauses.get()),
        (Some(2_300_000), 1)
    );

    rig = Rig::new(|s, b| {
        store(s, b);
        Ok(0)
    });
    rig.on_pause = Some(|s| put(&mut s.replies.control, control_at(3) + 8, 0));
    let expected = "changed again after the readback";
    check(&rig, &flatten(60), Status::Uncertain, expected, 1);
}

#[test]
fn a_clock_above_every_request_is_a_warning() {
    let rig = Rig::new(|s, b| {
        apply(s, b)?;
        put(&mut s.replies.status, status_at(79) + 4, 2_700_000);
        Ok(0)
    });
    let outcome = rig.run(&set(&[(5, 90)]));
    assert_eq!(outcome.status, Status::Applied);
    assert_eq!(
        outcome.plan.warnings,
        ["highest reported clock is 2700MHz, above the highest requested 2680MHz"]
    );
    assert_eq!(rig.pauses.get(), 4);
}

#[test]
fn recovery_needs_no_clocks() {
    let lose_clocks: OnSet = |s, b| {
        apply(s, b)?;
        s.failure = Some((0x2080_902b, 0x1f));
        Ok(0)
    };
    let expected = "clocks could not be checked";
    check(
        &Rig::new(lose_clocks),
        &flatten(60),
        Status::Uncertain,
        expected,
        1,
    );
    let outcome = Rig::new(lose_clocks).run(&set(&[(5, 90)]));
    assert_eq!(outcome.status, Status::Applied);
    assert!(outcome.plan.warnings[0].contains(expected));

    // Reset without STATUS, NVML limits or readable clock domains.
    let mut rig = Rig::new(|s, b| {
        store(s, b);
        Ok(0)
    });
    rig.fake.0.borrow_mut().failure = Some((0x2080_9019, 0x1f));
    rig.tuning = RefCell::new(vec![Err("no limits".into())]);
    let outcome = rig.run(&Edit::Reset);
    assert_eq!(outcome.status, Status::Applied, "{}", reason(&outcome));
    assert!((0..POINTS).all(|p| stored(&rig.fake.0.borrow(), p) == 0));
    assert_eq!(
        outcome.plan.warnings.len(),
        3,
        "{:?}",
        outcome.plan.warnings
    );
    let refused = Rig::new(apply);
    refused.fake.0.borrow_mut().failure = Some((0x2080_9019, 0x1f));
    check(&refused, &set(&[(5, 90)]), Status::Failed, "0x20809019", 0);
}

#[test]
fn a_late_event_or_failed_cleanup_downgrades_the_result() {
    let rig = Rig::new(apply);
    // The first notification control after the SET belongs to the cleanup.
    let mut sent = false;
    rig.before(move |state, command| {
        sent |= command == SET;
        if sent && command == 0x2080_0301 {
            state.failure = Some((command, 1));
        }
    });
    let mut hook = rig.fake.0.borrow_mut().hook.take().unwrap();
    rig.fake.0.borrow_mut().hook = Some(Box::new(move |state, command, bytes| {
        let answer = hook(state, command, bytes);
        match state.failure {
            Some((failing, status)) if failing == command => Some(Ok(status)),
            _ => answer,
        }
    }));
    let expected = "offsets read back, RM close failed";
    check(&rig, &set(&[(5, 90)]), Status::Uncertain, expected, 1);
}

#[test]
fn an_unchanged_edit_with_a_failed_cleanup_is_failed() {
    let rig = Rig::new(apply);
    rig.fake.0.borrow_mut().fail_free = true;
    check(
        &rig,
        &set(&[(5, 100)]),
        Status::Failed,
        "RM close failed",
        0,
    );
}
