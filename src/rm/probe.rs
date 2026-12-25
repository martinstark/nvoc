mod acquire;
pub(super) mod nvml_owner;
mod provenance;

use std::io;

/// Check that the installed NVIDIA library contains the curve SET this code would send.
pub(crate) fn curve_abi(driver: &str) -> std::result::Result<(), String> {
    provenance::curve_abi::check(driver).map_err(|e| e.to_string())
}

type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
enum Error {
    Refused(&'static str),
    Detail(String),
    Io(io::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(reason) => f.write_str(reason),
            Self::Detail(reason) => f.write_str(reason),
            Self::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for Error {}
impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}
#[cfg(test)]
fn mock_loader_guard() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
