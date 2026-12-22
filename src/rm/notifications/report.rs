use super::*;
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    Starting,
    Armed,
    Revoked,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Revocation {
    Readiness { revents: i16 },
    PollError,
    SetupError,
    ForeignProcess,
    ContextLost,
    Closed,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Action {
    Open,
    Bind,
    Allocate,
    Enable,
    Poll,
    Disable,
    Free,
    Unbind,
    Close,
}

#[derive(Debug, Clone, Serialize)]
struct Record {
    action: Action,
    notification: Option<u32>,
    handle: Option<u32>,
    elapsed_ns: u128,
    revents: Option<i16>,
    error: Option<String>,
    os_errno: Option<i32>,
    driver_status: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Report {
    schema_version: u32,
    owner_pid: u32,
    root: u32,
    subdevice: u32,
    subdevice_instance: u32,
    started_unix_ns: Option<u128>,
    pub(super) armed_elapsed_ns: Option<u128>,
    pub(super) descriptor_key: Option<u32>,
    qualification: &'static str,
    write_support: &'static str,
    pub(crate) state: State,
    pub(crate) revoked_by: Option<Revocation>,
    records: Vec<Record>,
}

impl Report {
    pub(in crate::rm) fn observes(&self, root: u32, subdevice: u32, instance: u32) -> bool {
        self.owner_pid == std::process::id()
            && self.state == State::Armed
            && (self.root, self.subdevice, self.subdevice_instance) == (root, subdevice, instance)
    }

    pub(super) fn new(owner: u32, root: u32, subdevice: u32, instance: u32) -> Self {
        Self {
            schema_version: 1,
            owner_pid: owner,
            root,
            subdevice,
            subdevice_instance: instance,
            started_unix_ns: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|duration| duration.as_nanos()),
            armed_elapsed_ns: None,
            descriptor_key: None,
            qualification: "unqualified",
            write_support: "disabled",
            state: State::Starting,
            revoked_by: None,
            records: vec![],
        }
    }

    pub(super) fn record(
        &mut self,
        action: Action,
        notification: Option<u32>,
        handle: Option<u32>,
        elapsed: Duration,
        result: Result<Option<i16>, &RmError>,
    ) {
        let (revents, error, os_errno, driver_status) = match result {
            Ok(mask) => (mask, None, None, None),
            Err(error) => {
                let errno = match error {
                    RmError::Ioctl { source, .. }
                    | RmError::DeviceOpen { source, .. }
                    | RmError::Environment { source, .. } => source.raw_os_error(),
                    _ => None,
                };
                let status = match error {
                    RmError::EventIoctlFailed { status, .. }
                    | RmError::AllocFailed { status, .. }
                    | RmError::ControlFailed { status, .. }
                    | RmError::FreeFailed { status, .. } => Some(*status),
                    _ => None,
                };
                (None, Some(error.to_string()), errno, status)
            }
        };
        self.records.push(Record {
            action,
            notification,
            handle,
            elapsed_ns: elapsed.as_nanos(),
            revents,
            error,
            os_errno,
            driver_status,
        });
    }
}
