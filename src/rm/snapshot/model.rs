use super::StateError;
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read},
};
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::rm) struct HostContext {
    pub boot_id: String,
    pub kernel_release: String,
}

impl HostContext {
    pub(in crate::rm) fn read() -> io::Result<Self> {
        fn read(path: &str) -> io::Result<String> {
            let mut text = String::new();
            File::open(path)?.take(1025).read_to_string(&mut text)?;
            if text.len() > 1024 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "host context exceeds limit",
                ));
            }
            Ok(text.trim().into())
        }
        let host = Self {
            boot_id: read("/proc/sys/kernel/random/boot_id")?,
            kernel_release: read("/proc/sys/kernel/osrelease")?,
        };
        host.validate()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        Ok(host)
    }

    fn validate(&self) -> Result<(), StateError> {
        if !uuid_body(&self.boot_id) || !text(&self.kernel_release, 256) {
            return Err(StateError::Invalid("malformed host context"));
        }
        Ok(())
    }
}

pub(in crate::rm) fn validate_uuid(uuid: &str) -> Result<(), StateError> {
    if !uuid.strip_prefix("GPU-").is_some_and(uuid_body) {
        return Err(StateError::Invalid("physical GPU UUID required"));
    }
    Ok(())
}

fn uuid_body(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

fn text(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}
pub(in crate::rm) fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
