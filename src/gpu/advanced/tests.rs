use super::*;

fn fixture() -> AdvancedInfo {
    AdvancedInfo(Ok(Details {
        driver: "615.78.08".into(),
        profile: "r615-v35-read-only-candidate".into(),
        uuid: "GPU-test".into(),
        pci: "0000:01:00.0".into(),
        vbios: "fixture".into(),
        minor: 9,
        rm_gpu_id: 123,
        rm_device: 5,
        rm_subdevice: 2,
        domain_mask: 6,
        domains: vec![
            Domain {
                slot: 1,
                object_type: 16,
                id: Some(1),
                range: Some((-1000, 1000)),
                frequency_offset_khz: Some(-1),
                msvdd_request_uv: Some(20_123),
                measurement: Measurement::Value(0),
            },
            Domain {
                slot: 2,
                object_type: 255,
                id: None,
                range: None,
                frequency_offset_khz: None,
                msvdd_request_uv: None,
                measurement: Measurement::NotRequested,
            },
        ],
    }))
}

#[test]
fn available_json_keeps_candidate_status_raw_units_and_unknown_entries() {
    let output = fixture().render_json();
    let expected = r#"{"status":"available","qualification":"read_only_candidate","write_support":"disabled","driver":"615.78.08","profile":"r615-v35-read-only-candidate","identity":{"uuid":"GPU-test","pci":"0000:01:00.0","minor":9,"vbios":"fixture","rm_gpu_id":123,"rm_device_instance":5,"rm_subdevice_instance":2},"domain_mask":6,"domains":[{"slot":1,"object_type":16,"id":1,"name":"XBAR","status":"available","offset_min_mhz":-1000,"offset_max_mhz":1000,"frequency_offset_khz":-1,"msvdd_request_uv":20123,"measurement":{"status":"available","frequency_khz":0}},{"slot":2,"object_type":255,"id":null,"name":null,"status":"unsupported_type","offset_min_mhz":null,"offset_max_mhz":null,"frequency_offset_khz":null,"msvdd_request_uv":null,"measurement":{"status":"not_requested","frequency_khz":null}}]}"#;
    assert_eq!(output, expected);
}

#[test]
fn human_output_distinguishes_requests_measurements_and_unknown_types() {
    let output = fixture().render_human();
    assert!(output.contains("advanced: read-only candidate (writes disabled)"));
    assert!(output.contains(
        "XBAR configured offset: -0.001MHz (range -1000..+1000MHz); MSVDD request: +20.123mV"
    ));
    assert!(output.contains("XBAR measured clock: 0MHz"));
    assert!(output.contains("domain slot 2: unsupported object type 0xff"));
    assert!(output.contains("minor 9, RM device 5, subdevice 2"));
}

#[test]
fn failed_measurement_is_null_and_does_not_hide_configured_requests() {
    let mut info = fixture();
    let details = info.0.as_mut().ok().unwrap();
    details.domains[0].measurement = Measurement::Failed(Failure {
        status: Status::QueryFailed,
        reason: "rm_control_failed",
        message: "read failed".into(),
    });
    let output = info.render_json();
    assert!(output.contains(r#""measurement":{"status":"query_failed","frequency_khz":null,"reason":"rm_control_failed","message":"read failed"}"#));
    assert!(output.contains(r#""frequency_offset_khz":-1"#));
    assert!(info
        .render_human()
        .contains("XBAR measured clock: n/a (rm_control_failed: read failed)"));
}

#[test]
fn unsupported_domain_ids_keep_their_numeric_identity_without_a_guessed_name() {
    let mut info = fixture();
    info.0.as_mut().ok().unwrap().domains[0].id = Some(20);
    assert!(info.render_json().contains(r#""id":20,"name":null"#));
    assert!(info.render_human().contains("domain 20 configured offset:"));
}

#[test]
fn json_failure_details_are_escaped_and_never_claim_write_support() {
    let info = AdvancedInfo(Err(Failure {
        status: Status::Unsupported,
        reason: "unsupported_driver",
        message: "driver \"new\"\nunknown".into(),
    }));
    let expected = r#"{"status":"unsupported","qualification":"unqualified","write_support":"disabled","reason":"unsupported_driver","message":"driver \"new\"\nunknown"}"#;
    assert_eq!(info.render_json(), expected);
    assert!(info
        .render_human()
        .contains("advanced: unavailable (unsupported)"));
}

#[test]
fn decimal_formatting_is_exact_for_negative_fractions_and_integer_limits() {
    for (value, expected) in [
        (0, "+0"),
        (-1, "-0.001"),
        (1, "+0.001"),
        (-1000, "-1"),
        (i32::MIN, "-2147483.648"),
        (i32::MAX, "+2147483.647"),
    ] {
        assert_eq!(signed_kilo(value), expected);
    }
    assert_eq!(kilo(u64::from(u32::MAX)), "4294967.295");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn failures_have_stable_categories_and_keep_combined_cleanup_details() {
    use crate::{nvml::NvmlError, rm::RmError};
    let cases = [
        (
            RmError::ControlFailed {
                command: 1,
                status: 0x1b,
            },
            Status::PermissionDenied,
            "rm_permission_denied",
        ),
        (
            RmError::AllocFailed {
                class: 0x80,
                status: 0x1b,
            },
            Status::PermissionDenied,
            "rm_permission_denied",
        ),
        (
            RmError::ControlFailed {
                command: 1,
                status: 0x56,
            },
            Status::Unsupported,
            "rm_not_supported",
        ),
        (
            RmError::AllocFailed {
                class: 0x80,
                status: 0x56,
            },
            Status::Unsupported,
            "rm_not_supported",
        ),
        (
            RmError::UnsupportedDriver {
                version: "unknown".into(),
            },
            Status::Unsupported,
            "unsupported_driver",
        ),
        (
            RmError::UnsupportedDevice {
                reason: "MIG".into(),
            },
            Status::Unsupported,
            "unsupported_device",
        ),
        (
            RmError::Nvml {
                query: "PCI",
                source: NvmlError::NoPermission,
            },
            Status::PermissionDenied,
            "nvml_permission_denied",
        ),
        (
            RmError::Nvml {
                query: "PCI",
                source: NvmlError::FunctionNotFound,
            },
            Status::Unsupported,
            "nvml_function_missing",
        ),
        (
            RmError::Nvml {
                query: "PCI",
                source: NvmlError::NotSupported,
            },
            Status::Unsupported,
            "nvml_query_unsupported",
        ),
        (
            RmError::DeviceOpen {
                path: "/dev/nvidia0".into(),
                source: std::io::Error::from(std::io::ErrorKind::PermissionDenied),
            },
            Status::PermissionDenied,
            "device_permission_denied",
        ),
        (
            RmError::Ioctl {
                request: 1,
                source: std::io::Error::from(std::io::ErrorKind::PermissionDenied),
            },
            Status::PermissionDenied,
            "ioctl_permission_denied",
        ),
        (
            RmError::InvalidResponse {
                command: 1,
                reason: "bad mask",
            },
            Status::IncompatibleLayout,
            "invalid_rm_response",
        ),
        (
            RmError::InvalidIdentity {
                reason: "bad PCI address",
            },
            Status::IncompatibleLayout,
            "invalid_gpu_identity",
        ),
        (
            RmError::ControlFailed {
                command: 1,
                status: 0x1f,
            },
            Status::QueryFailed,
            "rm_control_failed",
        ),
    ];
    for (error, expected_status, expected_reason) in cases {
        let failure = Failure::from_rm(error);
        assert_eq!(failure.status, expected_status);
        assert_eq!(failure.reason, expected_reason);
        assert!(!failure.message.is_empty());
        if expected_reason == "rm_permission_denied" {
            assert!(failure.message.contains("status=0x1b"));
        }
        if expected_reason == "rm_not_supported" {
            assert!(failure.message.contains("status=0x56"));
        }
    }
    let failure = Failure::from_rm(RmError::OperationAndCleanup {
        operation: Box::new(RmError::UnsupportedDriver {
            version: "unknown".into(),
        }),
        cleanup: Box::new(RmError::Cleanup {
            errors: vec![RmError::FreeFailed {
                handle: 1,
                status: 0x42,
            }],
        }),
    });
    assert_eq!(failure.status, Status::Unsupported);
    assert_eq!(failure.reason, "unsupported_driver");
    assert!(failure.message.contains("additionally, RM cleanup failed"));
}

#[test]
fn unknown_rail_keeps_configured_frequency() {
    let mut info = fixture();
    info.0.as_mut().ok().unwrap().domains[0].msvdd_request_uv = None;
    assert_eq!(
        info.configured_offsets().unwrap()[0],
        Some(Offsets {
            frequency_khz: -1,
            msvdd_request_uv: None,
        })
    );
    assert!(info.render_human().contains("MSVDD request: n/a"));
    let json: serde_json::Value = serde_json::from_str(&info.render_json()).unwrap();
    assert_eq!(json["domains"][0]["frequency_offset_khz"], -1);
    assert_eq!(
        json["domains"][0].get("msvdd_request_uv"),
        Some(&serde_json::Value::Null)
    );
}
