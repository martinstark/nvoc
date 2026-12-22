//! Sole-consumer data-less notifications. Readiness never grants write authority.

use super::{
    abi,
    client::{Client, Transport},
    RmError,
};
use std::{
    io,
    time::{Duration, Instant},
};

mod lease;
mod native;
mod report;
pub(in crate::rm) use lease::Lease;
pub(super) use native::NativeSource;
use report::Action;
pub(crate) use report::Report;
pub(super) use report::{Revocation, State};

const EVENT_CLASS: u32 = 0x79;
const SET_NOTIFICATION: u32 = 0x2080_0301;
const NOTIFICATIONS: [u32; 6] = [157, 191, 192, 193, 194, 197];
const DATALESS_SUBDEVICE: u32 = 0x3000_0000;

pub(super) trait EventSource {
    fn key(&self) -> u32;
    fn bind(&mut self, root: u32) -> Result<(), RmError>;
    fn unbind(&mut self, root: u32) -> Result<(), RmError>;
    fn poll(&mut self, timeout: Duration) -> io::Result<i16>;
}

struct Event {
    id: u32,
    handle: u32,
    enable_attempted: bool,
}

pub(super) struct Observer {
    owner: u32,
    lease: lease::Owner,
    root: u32,
    subdevice: u32,
    instance: u32,
    source: Option<Box<dyn EventSource>>,
    bind_attempted: bool,
    events: Vec<Event>,
    started: Instant,
    pub(super) report: Report,
}

impl Observer {
    pub(super) fn new(root: u32, subdevice: u32, instance: u32) -> Self {
        let owner = std::process::id();
        Self {
            owner,
            lease: lease::Owner::new(),
            root,
            subdevice,
            instance,
            source: None,
            bind_attempted: false,
            events: vec![],
            started: Instant::now(),
            report: Report::new(owner, root, subdevice, instance),
        }
    }

    fn record(
        &mut self,
        action: Action,
        id: Option<u32>,
        handle: Option<u32>,
        result: Result<(), &RmError>,
    ) {
        self.report.record(
            action,
            id,
            handle,
            self.started.elapsed(),
            result.map(|_| None),
        );
    }

    pub(super) fn revoke(&mut self, reason: Revocation) {
        self.lease.revoke();
        if self.report.state == State::Closed {
            return;
        }
        if self.report.revoked_by.is_none() {
            self.report.revoked_by = Some(reason);
        }
        self.report.state = State::Revoked;
    }

    pub(super) fn lease(&self) -> Lease {
        self.lease.lease()
    }

    pub(super) fn setup<T: Transport>(
        &mut self,
        client: &mut Client<T>,
        open: impl FnOnce() -> Result<Box<dyn EventSource>, RmError>,
    ) -> Result<(), RmError> {
        let result = open();
        self.record(Action::Open, None, None, result.as_ref().map(|_| ()));
        self.source = Some(result?);
        let key = self.source.as_ref().unwrap().key();
        self.report.descriptor_key = Some(key);
        if key > i32::MAX as u32 {
            return Err(invalidated("notification descriptor key is invalid"));
        }
        self.bind_attempted = true;
        let result = self.source.as_mut().unwrap().bind(self.root);
        self.record(Action::Bind, None, None, result.as_ref().map(|_| ()));
        result?;
        for id in NOTIFICATIONS {
            let params = abi::EventAllocParams {
                parent_client: self.root,
                source: self.subdevice,
                class: EVENT_CLASS,
                notify_index: id | DATALESS_SUBDEVICE | (self.instance << 16),
                data: u64::from(key),
            };
            let mut bytes = [0; 24];
            for (index, value) in [
                params.parent_client,
                params.source,
                params.class,
                params.notify_index,
            ]
            .into_iter()
            .enumerate()
            {
                bytes[index * 4..index * 4 + 4].copy_from_slice(&value.to_le_bytes());
            }
            bytes[16..].copy_from_slice(&params.data.to_le_bytes());
            // SAFETY: fixed NV0005 layout with class 0x79; data is an owned OS-event fd key, not a userspace pointer.
            let result = unsafe { client.allocate(self.subdevice, EVENT_CLASS, &mut bytes) };
            self.record(
                Action::Allocate,
                Some(id),
                result.as_ref().ok().copied(),
                result.as_ref().map(|_| ()),
            );
            self.events.push(Event {
                id,
                handle: result?,
                enable_attempted: false,
            });
        }
        for index in 0..self.events.len() {
            self.events[index].enable_attempted = true;
            let id = self.events[index].id;
            let result = self.set_notification(client, id, 2);
            self.record(Action::Enable, Some(id), None, result.as_ref().map(|_| ()));
            result?;
        }
        self.poll(Duration::ZERO)?;
        if self.report.revoked_by.is_none() {
            if !self.lease.arm() {
                return Err(invalidated("notification lease could not be armed"));
            }
            self.report.state = State::Armed;
            self.report.armed_elapsed_ns = Some(self.started.elapsed().as_nanos());
        }
        Ok(())
    }

    fn set_notification<T: Transport>(
        &self,
        client: &Client<T>,
        event: u32,
        action: u32,
    ) -> Result<(), RmError> {
        let mut bytes = [0; 20];
        bytes[..4].copy_from_slice(&event.to_le_bytes());
        bytes[4..8].copy_from_slice(&action.to_le_bytes());
        // SAFETY: initialized pointer-free notification payload on an owned subdevice, fixed command/IDs.
        unsafe { client.control(self.subdevice, SET_NOTIFICATION, &mut bytes) }?;
        if bytes[..4] != event.to_le_bytes() || bytes[4..8] != action.to_le_bytes() {
            return Err(RmError::InvalidResponse {
                command: SET_NOTIFICATION,
                reason: "notification event/action changed",
            });
        }
        Ok(())
    }

    pub(super) fn poll(&mut self, timeout: Duration) -> Result<State, RmError> {
        if self.owner != std::process::id() {
            self.revoke(Revocation::ForeignProcess);
            return Err(invalidated(
                "notification observer belongs to another process",
            ));
        }
        if matches!(self.report.state, State::Revoked | State::Closed) {
            return Ok(self.report.state);
        }
        if self.report.state == State::Armed && !self.lease.lease().active() {
            self.revoke(Revocation::ContextLost);
            return Ok(State::Revoked);
        }
        let result = self
            .source
            .as_mut()
            .unwrap()
            .poll(timeout)
            .map_err(|source| RmError::Environment {
                query: "notification poll",
                source,
            });
        self.report.record(
            Action::Poll,
            None,
            None,
            self.started.elapsed(),
            result.as_ref().map(|mask| Some(*mask)),
        );
        match result {
            Ok(0) => Ok(self.report.state),
            Ok(revents) => {
                self.revoke(Revocation::Readiness { revents });
                Ok(State::Revoked)
            }
            Err(error) => {
                self.revoke(Revocation::PollError);
                Err(error)
            }
        }
    }

    pub(super) fn close<T: Transport>(&mut self, client: &mut Client<T>) -> Result<(), RmError> {
        self.lease.revoke();
        if self.report.state == State::Closed {
            return Ok(());
        }
        if self.owner != std::process::id() {
            self.revoke(Revocation::ForeignProcess);
            self.report.state = State::Closed;
            return Err(invalidated(
                "notification cleanup belongs to another process",
            ));
        }
        let mut errors = vec![];
        for index in (0..self.events.len()).rev() {
            let event = &self.events[index];
            if event.enable_attempted {
                let id = event.id;
                let result = self.set_notification(client, id, 0);
                self.record(Action::Disable, Some(id), None, result.as_ref().map(|_| ()));
                if let Err(error) = result {
                    errors.push(error);
                }
            }
        }
        while let Some(event) = self.events.pop() {
            let result = client.free_leaf(event.handle);
            self.record(
                Action::Free,
                Some(event.id),
                Some(event.handle),
                result.as_ref().map(|_| ()),
            );
            if let Err(error) = result {
                errors.push(error);
            }
        }
        if self.bind_attempted {
            self.bind_attempted = false;
            let result = self.source.as_mut().unwrap().unbind(self.root);
            self.record(Action::Unbind, None, None, result.as_ref().map(|_| ()));
            if let Err(error) = result {
                errors.push(error);
            }
        }
        drop(self.source.take());
        if self.report.revoked_by.is_none() {
            self.report.revoked_by = Some(Revocation::Closed);
        }
        self.report.state = State::Closed;
        self.record(Action::Close, None, None, Ok(()));
        if errors.is_empty() {
            Ok(())
        } else {
            Err(RmError::Cleanup { errors })
        }
    }

    pub(super) fn setup_failed(&mut self) {
        self.revoke(Revocation::SetupError);
    }
}

fn invalidated(reason: &'static str) -> RmError {
    RmError::SessionInvalidated { reason }
}

#[cfg(test)]
mod tests;
