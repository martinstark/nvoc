//! What `info` shows as the last applied clock lock. Anyone can read it, only root writes it.
use super::{check_file, effective_uid, gpu_name, open_child, StateError};
use crate::gpu::clock_lock::ClockLock;
use std::{
    fs::{self, File, OpenOptions, Permissions},
    io::{self, Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

const DIRECTORY: &str = "nvoc-public";
/// Longer than any valid record.
const MAX_LEN: u64 = 64;

pub(crate) struct ClockRecord {
    directory: File,
    path: PathBuf,
    owner: u32,
}

impl ClockRecord {
    /// For writing, so the caller must hold the lock of this GPU.
    pub(crate) fn open(uuid: &str) -> Result<Self, StateError> {
        if effective_uid() != 0 {
            return Err(StateError::Invalid("clock record requires root ownership"));
        }
        Self::create_in(Path::new("/run"), 0, uuid)
    }

    /// Works for any user and creates nothing.
    pub(crate) fn read(uuid: &str) -> Option<ClockLock> {
        Self::read_in(Path::new("/run"), 0, uuid).ok()
    }

    fn create_in(parent: &Path, owner: u32, uuid: &str) -> Result<Self, StateError> {
        let record = Self::open_in(parent, owner, uuid, true)?;
        // The umask may have hidden the directory from other users.
        let mode = record.directory.metadata()?.permissions().mode();
        if mode & 0o7777 != 0o755 {
            record
                .directory
                .set_permissions(Permissions::from_mode(0o755))?;
        }
        Ok(record)
    }

    fn read_in(parent: &Path, owner: u32, uuid: &str) -> Result<ClockLock, StateError> {
        Self::open_in(parent, owner, uuid, false)?.load()
    }

    fn open_in(parent: &Path, owner: u32, uuid: &str, create: bool) -> Result<Self, StateError> {
        let name = gpu_name(uuid)?;
        let (directory, anchored) = open_child(parent, DIRECTORY, owner, false, create)?;
        Ok(Self {
            directory,
            path: anchored.join(format!("{name}.clocks")),
            owner,
        })
    }

    #[cfg(test)]
    pub(crate) fn for_test(parent: &Path, uuid: &str) -> Result<Self, StateError> {
        Self::create_in(parent, effective_uid(), uuid)
    }

    #[cfg(test)]
    pub(crate) fn read_for_test(parent: &Path, uuid: &str) -> Option<ClockLock> {
        Self::read_in(parent, effective_uid(), uuid).ok()
    }

    pub(crate) fn remove(&self) -> Result<(), StateError> {
        remove_if_present(&self.path)
    }

    pub(crate) fn write(&self, clocks: ClockLock) -> Result<(), StateError> {
        let partial = self.path.with_extension("clocks.partial");
        remove_if_present(&partial)?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&partial)?;
        file.write_all(line(clocks).as_bytes())?;
        file.set_permissions(Permissions::from_mode(0o644))?;
        Ok(fs::rename(&partial, &self.path)?)
    }

    fn load(&self) -> Result<ClockLock, StateError> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&self.path)?;
        check_file(&file, self.owner, false)?;
        let mut text = String::new();
        file.take(MAX_LEN).read_to_string(&mut text)?;
        parse(&text).ok_or(StateError::Invalid("malformed clock record"))
    }
}

fn remove_if_present(path: &Path) -> Result<(), StateError> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

fn line(clocks: ClockLock) -> String {
    match clocks {
        ClockLock::Locked { min, max } => format!("locked {min} {max}\n"),
        ClockLock::Unlocked => "unlocked\n".into(),
    }
}

/// Accepts only what `line` writes, for clocks that `-c` accepts.
fn parse(text: &str) -> Option<ClockLock> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let clocks = match words[..] {
        ["unlocked"] => ClockLock::Unlocked,
        ["locked", min, max] => ClockLock::Locked {
            min: min.parse().ok()?,
            max: max.parse().ok()?,
        },
        _ => return None,
    };
    let ordered = !matches!(clocks, ClockLock::Locked { min, max } if min >= max);
    (ordered && line(clocks) == text).then_some(clocks)
}

#[cfg(test)]
mod tests;
