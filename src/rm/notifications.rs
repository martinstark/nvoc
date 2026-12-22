//! Sole-consumer data-less notifications. Readiness never grants write authority.

use super::{
    abi,
    client::{Client, Transport},
    RmError,
};
use std::{
    io,
    rc::{Rc, Weak},
    time::Duration,
};

mod native;

pub(super) use native::NativeSource;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum State {
    Starting,
    Armed,
    Revoked,
    Closed,
}

// Only the armed observer owns a strong reference. A permit cannot keep it
// alive, and a replacement observer always has a distinct allocation.
pub(super) struct Lease(Weak<()>);

impl Lease {
    pub(super) fn same(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0) && self.0.strong_count() == 1
    }
}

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
    lease: Option<Rc<()>>,
    root: u32,
    subdevice: u32,
    instance: u32,
    source: Option<Box<dyn EventSource>>,
    bind_attempted: bool,
    events: Vec<Event>,
    pub(super) state: State,
}

impl Observer {
    pub(super) fn new(root: u32, subdevice: u32, instance: u32) -> Self {
        let owner = std::process::id();
        Self {
            owner,
            lease: None,
            root,
            subdevice,
            instance,
            source: None,
            bind_attempted: false,
            events: vec![],
            state: State::Starting,
        }
    }

    pub(super) fn binding(&self, root: u32, subdevice: u32, instance: u32) -> Option<Lease> {
        if self.owner != std::process::id()
            || self.state != State::Armed
            || (self.root, self.subdevice, self.instance) != (root, subdevice, instance)
        {
            return None;
        }
        Some(Lease(Rc::downgrade(self.lease.as_ref()?)))
    }

    pub(super) fn revoke(&mut self) {
        self.lease = None;
        if self.state != State::Closed {
            self.state = State::Revoked;
        }
    }

    pub(super) fn setup<T: Transport>(
        &mut self,
        client: &mut Client<T>,
        open: impl FnOnce() -> Result<Box<dyn EventSource>, RmError>,
    ) -> Result<(), RmError> {
        self.source = Some(open()?);
        let key = self.source.as_ref().unwrap().key();
        if key > i32::MAX as u32 {
            return Err(invalidated("notification descriptor key is invalid"));
        }
        self.bind_attempted = true;
        self.source.as_mut().unwrap().bind(self.root)?;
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
            self.events.push(Event {
                id,
                handle: result?,
                enable_attempted: false,
            });
        }
        for index in 0..self.events.len() {
            self.events[index].enable_attempted = true;
            let id = self.events[index].id;
            self.set_notification(client, id, 2)?;
        }
        if self.poll(Duration::ZERO)? == State::Starting {
            self.lease = Some(Rc::new(()));
            self.state = State::Armed;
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
            self.revoke();
            return Err(invalidated(
                "notification observer belongs to another process",
            ));
        }
        if matches!(self.state, State::Revoked | State::Closed) {
            return Ok(self.state);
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
        match result {
            Ok(0) => Ok(self.state),
            Ok(_) => {
                self.revoke();
                Ok(State::Revoked)
            }
            Err(error) => {
                self.revoke();
                Err(error)
            }
        }
    }

    pub(super) fn close<T: Transport>(&mut self, client: &mut Client<T>) -> Result<(), RmError> {
        self.revoke();
        if self.state == State::Closed {
            return Ok(());
        }
        if self.owner != std::process::id() {
            self.state = State::Closed;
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
                if let Err(error) = result {
                    errors.push(error);
                }
            }
        }
        while let Some(event) = self.events.pop() {
            let result = client.free_leaf(event.handle);
            if let Err(error) = result {
                errors.push(error);
            }
        }
        if self.bind_attempted {
            self.bind_attempted = false;
            let result = self.source.as_mut().unwrap().unbind(self.root);
            if let Err(error) = result {
                errors.push(error);
            }
        }
        drop(self.source.take());
        self.state = State::Closed;
        if errors.is_empty() {
            Ok(())
        } else {
            Err(RmError::Cleanup { errors })
        }
    }
}

fn invalidated(reason: &'static str) -> RmError {
    RmError::SessionInvalidated { reason }
}

#[cfg(test)]
mod tests;
