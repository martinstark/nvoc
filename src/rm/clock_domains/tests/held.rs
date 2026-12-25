use super::*;
use crate::gpu::outcome::{Domain, Setting};
use crate::rm::{
    held::{Environment, Probe},
    lifecycle::ClockSample,
};
use std::time::Duration;

type Change = Box<dyn FnMut(usize, &mut Probe)>;

struct Env {
    identity: DeviceIdentity,
    count: usize,
    change: Change,
    fail: Option<usize>,
}

impl Environment for Env {
    fn probe(&mut self) -> Result<Probe, RmError> {
        self.count += 1;
        if self.fail == Some(self.count) {
            return Err(RmError::Environment {
                query: "synthetic environment",
                source: io::Error::from_raw_os_error(libc::EIO),
            });
        }
        let base = self.count as u64 * 100;
        let mut probe = Probe {
            pci_id: None,
            driver: "615.78.08".into(),
            identity: self.identity.clone(),
            clock: ClockSample {
                before: Duration::from_nanos(base),
                boot: Duration::from_nanos(base + 5),
                after: Duration::from_nanos(base + 10),
            },
        };
        (self.change)(self.count, &mut probe);
        Ok(probe)
    }
}

#[test]
fn experimental_layout_uses_live_bytes_and_keeps_observed_identity() {
    for (driver, uuid) in [("615.78.08", "GPU-a"), ("999.22", "GPU-b")] {
        let fake = Fake::new();
        let mut device = mapped(&fake);
        device.identity.uuid = uuid.into();
        let env = Env {
            identity: device.identity.clone(),
            count: 0,
            change: Box::new(move |_, probe| {
                probe.driver = driver.into();
            }),
            fail: None,
        };
        let observed = crate::rm::held::read_live_with(env, |_| Ok(device)).unwrap();
        assert_eq!(observed.driver, driver);

        assert_eq!(observed.snapshot.identity.uuid, uuid);
        assert_eq!(observed.snapshot.profile, ControlLayout::V35);
        let mut expected = fake.0.borrow().control.clone();
        let field = 0x3c + 5 * 0x40 + 12;
        expected[field..field + 4].copy_from_slice(&100_000i32.to_le_bytes());
        assert_eq!(
            observed
                .snapshot
                .live_plan(direct::Request::Set {
                    xbar_mhz: Some(100),
                    sys_mhz: None,
                    xbar_mv: None,
                    sys_mv: None
                })
                .unwrap()
                .image
                .as_slice(),
            expected
        );
        assert_eq!(fake.0.borrow().freed.len(), 3);
    }
}

#[test]
fn experimental_layout_rejects_unknown_or_ambiguous_groups_before_planning() {
    for case in 0..7 {
        let fake = Fake::new();
        {
            let mut state = fake.0.borrow_mut();
            let xbar = 0x30 + 5 * 0x180;
            match case {
                0 => state.info[0] = 0,
                1 => state.control[1] = 1,
                2 => state.control[4] ^= 1,
                3 => put_u32(&mut state.info, xbar + 4, 8),
                4 => put_u32(&mut state.info, xbar + 4, 4),
                5 => state.control[0x3c + 5 * 0x40 + 8] = 1,
                _ => state.info[0x30 + 31 * 0x180] = 0x11,
            }
        }
        let device = mapped(&fake);
        if case == 3 {
            assert!(inspect_live(&device).is_ok());
        } else {
            assert!(inspect_live(&device).is_err(), "case {case}");
        }
        device.client.close().unwrap();
    }
}

#[test]
fn unchanged_reset_skips_set_recognition_but_keeps_other_checks() {
    use crate::rm::{held::LiveObservation, preview::describe};
    let fake = Fake::new();
    for slot in [5, 31] {
        let base = 0x3c + slot * 0x40;
        put_u32(&mut fake.0.borrow_mut().control, base + 12, 0);
        put_u32(&mut fake.0.borrow_mut().control, base + 20, 0);
    }
    let obs = LiveObservation {
        driver: "999.42".into(),
        snapshot: capture(&fake).unwrap(),
    };
    let reset = || obs.snapshot.live_plan(direct::Request::Reset).unwrap();
    let no_set = || panic!("unchanged reset checked SET");
    let preview = describe(&obs, reset(), no_set, || Ok(())).unwrap();
    assert!(preview.text().contains("experimental: no write needed"));
    assert!(!preview.text().contains("SET implementation recognized"));
    let zero = [Domain::XbarOffset, Domain::SysOffset].map(|d| Setting::Domain(d, 0));
    assert_eq!(preview.targets, zero);
    let error = describe(&obs, reset(), no_set, || Err("tuning unavailable".into())).unwrap_err();
    assert_eq!(error.reason, "tuning unavailable");
    assert_eq!(error.targets.as_deref(), Some(&zero[..]));
    assert!(error
        .to_string()
        .ends_with("\nwrite unavailable: tuning unavailable"));
    let unsupported = obs
        .snapshot
        .live_plan(direct::Request::Set {
            xbar_mhz: None,
            sys_mhz: None,
            xbar_mv: Some(0),
            sys_mv: None,
        })
        .unwrap();
    assert!(!unsupported.needs_write(&obs.snapshot));
    assert!(describe(&obs, unsupported, no_set, || Ok(()))
        .unwrap_err()
        .reason
        .contains("read-only"));
}

#[test]
fn preview_subprocess() {
    const CASE: &str = "NVOC_PREVIEW_FIXTURE_CASE";
    if let Ok(case) = std::env::var(CASE) {
        use crate::rm::{held::read_live_with, lock::RUNTIME_OPENS, preview::describe, Installed};
        let mut args = vec![
            "nvoc",
            "--experimental",
            "--dry-run",
            "--xbar-offset",
            &case,
            "-d",
            "all",
        ];
        if case == "5" {
            args.extend(["--xbar-msvdd-offset", "5", "--sys-msvdd-offset", "-5"]);
        }
        if matches!(case.as_str(), "2" | "1000") {
            args.extend(["-c", "100,3000", "-o", "10", "-m", "-20", "-p", "90"]);
        }
        if case == "-1000" {
            args.extend(["-c", "100,3000", "-o", "900"]);
        }
        if case == "7" {
            args.push("--json");
        }
        let config = crate::cli::Config::try_from_iter(args).unwrap();
        let calls = Cell::new(0);
        // Scenario 18 has no valid power limits, which also hides the current offset.
        let scenario = if case == "2" { 18 } else { 0 };
        Installed::with_fixture(scenario, |owner| {
            let result = crate::run_config(config, |spec, params, json| {
                let emit = &crate::Line::print;
                let plan = |device: crate::rm::Selected<'_>, offset| {
                    let fake = Fake::new();
                    calls.set(calls.get() + 1);
                    // Both groups begin at zero. Inject a missing XBAR on only
                    // the first GPU for one case and verify the second runs.
                    put_u32(&mut fake.0.borrow_mut().control, 0x3c + 5 * 0x40 + 12, 0);
                    if case == "1" && calls.get() == 1 {
                        put_u32(&mut fake.0.borrow_mut().info, 0x30 + 5 * 0x180 + 4, 8);
                    }
                    let observed = read_live_with(device, |identity| {
                        let mut mapped = mapped(&fake);
                        mapped.identity = identity;
                        Ok(mapped)
                    });
                    assert!(fake
                        .0
                        .borrow()
                        .queries
                        .iter()
                        .all(|(cmd, _)| *cmd != crate::rm::held::setter::SET_CONTROL));
                    let mut obs = observed.map_err(|e| e.to_string())?;
                    if case == "5" && calls.get() == 1 {
                        obs.snapshot.pci_id = Some(0x2d19_10de);
                    }
                    let plan = obs.snapshot.live_plan(offset)?;
                    describe(
                        &obs,
                        plan,
                        || {
                            assert_ne!(case, "0", "unchanged request checked SET");
                            if case == "6" && calls.get() == 1 {
                                return Err("unrecognized SET implementation".into());
                            }
                            Ok(())
                        },
                        || Ok(()),
                    )
                };
                let curve = |device: crate::rm::Selected<'_>, always| {
                    let unsupported = RmError::ControlFailed {
                        command: 0x2080_902c,
                        status: 0x56,
                    };
                    let graphics = || device.tuning().ok().map(|([graphics, _], _)| graphics);
                    crate::gpu::guard::Curve::new(Err(unsupported), always, graphics)
                };
                crate::gpu::experimental::preview_with(owner, spec, params, json, emit, curve, plan)
            });
            assert_eq!(
                result.is_ok(),
                matches!(case.as_str(), "0" | "7" | "-1000" | "1000")
            );
        });
        assert_eq!(calls.get(), 2);
        assert_eq!(RUNTIME_OPENS.load(std::sync::atomic::Ordering::Relaxed), 0);
        return;
    }
    let run = |offset| {
        std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "rm::clock_domains::tests::held::preview_subprocess",
                "--nocapture",
            ])
            .env(CASE, offset)
            .output()
            .unwrap()
    };
    let json = run("7");
    let stdout = String::from_utf8(json.stdout).unwrap();
    assert!(json.status.success() && json.stderr.is_empty(), "{stdout}");
    let results = r#""results":[{"setting":"xbar_offset","status":"preview","requested_mhz":7}]}"#;
    assert_eq!(stdout.matches(results).count(), 2, "{stdout}");
    assert!(
        !stdout.contains("Mock GPU") && !stdout.contains("dry run"),
        "{stdout}"
    );
    for (offset, expected) in [
        ("0", "experimental: no write needed"),
        ("6", "write unavailable: unrecognized SET implementation"),
        ("5", "read-only for this device (PCI 10de:2d19)"),
        ("-1000", "xbar offset: -1000MHz (dry run)"),
        ("1000", "power limit: 90% (517W)"),
        (
            "2",
            "error[gpu 0]: experimental NVML: invalid or unavailable power limits",
        ),
        ("1001", "outside driver range"),
        ("2147483647", "overflows"),
        ("1", "XBAR domain is missing"),
    ] {
        let output = run(offset);
        let log = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.status.success() && log.contains(expected) && log.contains("gpu 1: Mock GPU"),
            "{log}"
        );
        assert_eq!(
            log.matches("nvoc github issues").count(),
            usize::from(offset == "5"),
            "{log}"
        );
        if offset == "1" {
            assert!(log.contains("xbar offset: +1MHz (dry run)"), "{log}");
        }
        // The mock has a graphics offset of 856.
        let clocks_first = "clocks: 100-3000MHz (dry run)\ngpu offset: +900MHz (dry run)\n";
        assert_eq!(log.contains(clocks_first), offset == "-1000", "{log}");
        // Zero is what it has for XBAR.
        let at = |text| log.find(text);
        if let (Some(xbar), Some(clocks)) = (at("xbar offset: "), at("clocks: ")) {
            assert_eq!(xbar < clocks, offset == "-1000", "{log}");
        }
        let offset_first = "gpu offset: +10MHz (dry run)\nclocks: 100-3000MHz (dry run)\n";
        assert_eq!(log.contains(offset_first), offset == "1000", "{log}");
        if offset == "2" {
            let fallback = "clocks: 100-3000MHz (dry run)\ngpu offset: +10MHz (dry run)\n";
            assert!(
                log.contains(fallback) && !log.contains("power limit:"),
                "{log}"
            );
        }
        if offset == "1000" {
            for legacy in [
                "clocks: 100-3000MHz",
                "xbar offset: +1000MHz (dry run)",
                "gpu offset: +10MHz",
                "mem offset: -20MHz",
            ] {
                assert!(log.contains(legacy), "{log}");
            }
        }
    }
}

#[test]
fn ordinary_offset_info_only_reads_configuration() {
    for valid in [true, false] {
        let fake = Fake::new();
        let device = mapped(&fake);
        {
            let mut state = fake.0.borrow_mut();
            put_u32(&mut state.control, 0x3c + 5 * 0x40 + 12, (-1250i32) as u32);
            put_u32(&mut state.info, 0x30 + 31 * 0x180 + 0x28, 125);
            if !valid {
                state.control[4] ^= 1;
            }
        }
        assert_eq!(
            read_offsets(&device),
            valid.then_some([
                Some(Configured {
                    offsets: Offsets {
                        frequency_khz: -1250,
                        msvdd_request_uv: Some(20123)
                    },
                    range_mhz: Some((-1000, 1000)),
                    // Readable, but the layout is not one that nvoc writes.
                    msvdd_range_mv: None,
                }),
                Some(Configured {
                    offsets: Offsets {
                        frequency_khz: 100000,
                        msvdd_request_uv: Some(-5000)
                    },
                    range_mhz: Some((-1000, 125)),
                    msvdd_range_mv: None,
                })
            ])
        );
        device.client.close().unwrap();
        assert_eq!(
            fake.0
                .borrow()
                .queries
                .iter()
                .map(|q| q.0)
                .collect::<Vec<_>>(),
            [GET_INFO, GET_CONTROL]
        );
    }
}

#[test]
fn changed_xbar_range_rejects_stale_requests_and_invalid_current_values() {
    let fake = Fake::new();
    let device = mapped(&fake);
    let max = 0x30 + 5 * 0x180 + 0x28;
    let offset = 0x3c + 5 * 0x40 + 12;
    put_u32(&mut fake.0.borrow_mut().info, max, 50);
    let current = inspect_live(&device).unwrap();
    let request = |mhz| {
        current.plan(
            direct::Request::Set {
                xbar_mhz: Some(mhz),
                sys_mhz: None,
                xbar_mv: None,
                sys_mv: None,
            },
            Default::default(),
        )
    };
    assert!(request(100).unwrap_err().contains("-1000..+50MHz"));
    assert_eq!(read_u32(&request(50).unwrap().image, offset), 50_000);
    assert_eq!(read_u32(&request(0).unwrap().image, offset), 0);
    put_u32(&mut fake.0.borrow_mut().control, offset, 100_000);
    assert!(inspect_live(&device).is_err());
    put_u32(&mut fake.0.borrow_mut().control, offset, 0);
    put_u32(&mut fake.0.borrow_mut().info, max, u32::MAX);
    assert!(inspect_live(&device).is_err());
    device.client.close().unwrap();
    assert!(fake
        .0
        .borrow()
        .queries
        .iter()
        .all(|(cmd, _)| *cmd != crate::rm::held::setter::SET_CONTROL));
}

#[test]
fn sys_uses_its_own_range_and_sparse_slot() {
    let fake = Fake::new();
    let device = mapped(&fake);
    let at = 0x3c + 31 * 0x40 + 12;
    let info = 0x30 + 31 * 0x180;
    put_u32(&mut fake.0.borrow_mut().info, info + 0x28, 125);
    let obs = inspect_live(&device).unwrap();
    let request = |sys_mhz| direct::Request::Set {
        xbar_mhz: Some(500),
        sys_mhz,
        xbar_mv: None,
        sys_mv: None,
    };
    let plan = obs.plan(request(Some(125)), Default::default()).unwrap();
    assert_eq!(read_u32(&plan.image, at), 125000);
    // Info shows the same limit.
    let [_, sys] = read_offsets(&device).unwrap();
    assert_eq!(sys.unwrap().range_mhz, Some((-1000, 125)));
    assert_eq!(read_u32(&plan.image, at + 8) as i32, -5000);
    assert!(obs.plan(request(Some(126)), Default::default()).is_err());
    put_u32(&mut fake.0.borrow_mut().control, at, 125001);
    assert!(inspect_live(&device).is_err());
    put_u32(&mut fake.0.borrow_mut().info, info + 4, 8);
    let obs = inspect_live(&device).unwrap();
    assert!(obs.plan(request(Some(0)), Default::default()).is_err());
    assert!(obs.plan(request(None), Default::default()).is_ok());
    assert_eq!(
        read_u32(
            &obs.plan(direct::Request::Reset, Default::default())
                .unwrap()
                .image,
            at
        ),
        125001
    );
    device.client.close().unwrap();
}

#[test]
fn info_and_advanced_select_the_same_rail_by_pci_id() {
    for (pci_id, expected) in [
        (None, [None, None]),
        (Some(0x2d19_10de), [None, None]),
        (Some(0x2d05_10de), [Some(-3000), Some(4000)]),
        (Some(0x2f04_10de), [Some(-3000), Some(4000)]),
        (Some(0x2c09_10de), [Some(20123), Some(-5000)]),
        (Some(0x2c05_10de), [Some(20123), Some(-5000)]),
    ] {
        let fake = Fake::new();
        let mut device = mapped(&fake);
        device.pci_id = pci_id;
        for (slot, uv) in [(5, -3000i32), (31, 4000)] {
            put_u32(
                &mut fake.0.borrow_mut().control,
                0x3c + slot * 0x40 + 16,
                uv as u32,
            );
        }
        let offsets = [0, 1].map(|i| {
            Some(Offsets {
                frequency_khz: [-123456, 100000][i],
                msvdd_request_uv: expected[i],
            })
        });
        assert_eq!(
            read_offsets(&device).unwrap().map(|d| Some(d?.offsets)),
            offsets
        );
        let advanced = inspect_live(&device).unwrap();
        assert_eq!(
            advanced
                .domains
                .iter()
                .map(|d| d.offsets)
                .collect::<Vec<_>>(),
            offsets
        );
        device.client.close().unwrap();
    }
}
