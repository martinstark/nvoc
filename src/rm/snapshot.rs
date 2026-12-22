//! Durable diagnostic state. A persisted journal never authorizes GPU restoration.

pub(super) mod model;
pub(super) mod store;

use std::{fmt, io};

#[derive(Debug)]
pub(super) enum StateError {
    Io(io::Error),
    Format(serde_json::Error),
    Invalid(&'static str),
    Busy,
}

impl From<io::Error> for StateError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<serde_json::Error> for StateError {
    fn from(error: serde_json::Error) -> Self {
        Self::Format(error)
    }
}

impl fmt::Display for StateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "state storage: {error}"),
            Self::Format(error) => write!(f, "invalid state document: {error}"),
            Self::Invalid(reason) => write!(f, "invalid state: {reason}"),
            Self::Busy => f.write_str("GPU busy, locked by another nvoc operation"),
        }
    }
}

impl std::error::Error for StateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Format(error) => Some(error),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests;
