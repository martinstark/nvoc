//! Nonblocking per-GPU locks shared by NVML and RM writes.
use sha2::{Digest, Sha256};
use std::{
    fmt,
    fs::{self, DirBuilder, File, OpenOptions},
    io,
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};

mod clock_record;
pub(crate) use clock_record::ClockRecord;

#[derive(Debug)]
pub(crate) enum StateError {
    Io(io::Error),
    Invalid(&'static str),
    Busy,
}

impl From<io::Error> for StateError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl fmt::Display for StateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "state storage: {error}"),
            Self::Invalid(reason) => write!(f, "invalid state: {reason}"),
            Self::Busy => f.write_str("GPU busy, locked by another nvoc operation"),
        }
    }
}

fn validate_uuid(uuid: &str) -> Result<(), StateError> {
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

// Share lock names with earlier builds, including the research branch.
fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// The start of every file name of this GPU.
fn gpu_name(uuid: &str) -> Result<String, StateError> {
    validate_uuid(uuid)?;
    Ok(format!(
        "gpu-{}",
        digest(uuid.to_ascii_lowercase().as_bytes())
    ))
}

pub(in crate::rm) struct Store {
    _directory: File,
    anchored: PathBuf,
    owner: u32,
}

pub(crate) struct LockedGpu<'a> {
    store: &'a Store,
    lock: File,
    owner_pid: libc::pid_t,
    uuid: String,
    name: String,
}

fn effective_uid() -> u32 {
    // SAFETY: geteuid has no parameters and cannot fail.
    unsafe { libc::geteuid() }
}

fn open_directory(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

fn check_directory(file: &File, owner: u32, private: bool) -> Result<(), StateError> {
    let metadata = file.metadata()?;
    let forbidden = if private { 0o077 } else { 0o022 };
    if !metadata.is_dir()
        || metadata.uid() != owner
        || metadata.permissions().mode() & forbidden != 0
    {
        return Err(StateError::Invalid(
            "unsafe state directory ownership or permissions",
        ));
    }
    Ok(())
}

fn check_file(file: &File, owner: u32, private: bool) -> Result<(), StateError> {
    let metadata = file.metadata()?;
    let forbidden = if private { 0o077 } else { 0o022 };
    if !metadata.is_file()
        || metadata.uid() != owner
        || metadata.nlink() != 1
        || metadata.permissions().mode() & forbidden != 0
    {
        return Err(StateError::Invalid(
            "unsafe state file type, ownership, links, or permissions",
        ));
    }
    Ok(())
}

/// Open `parent/name` and return it with a path that keeps pointing to it.
fn open_child(
    parent: &Path,
    name: &str,
    owner: u32,
    private: bool,
    create: bool,
) -> Result<(File, PathBuf), StateError> {
    let parent = open_directory(parent)?;
    check_directory(&parent, owner, false)?;
    let path = PathBuf::from(format!("/proc/self/fd/{}/{name}", parent.as_raw_fd()));
    if create {
        let mode = if private { 0o700 } else { 0o755 };
        match DirBuilder::new().mode(mode).create(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        };
    }
    let directory = open_directory(&path)?;
    check_directory(&directory, owner, private)?;
    let anchored = PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()));
    Ok((directory, anchored))
}

#[cfg(test)]
pub(in crate::rm) static RUNTIME_OPENS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

impl Store {
    pub(in crate::rm) fn open() -> Result<Self, StateError> {
        #[cfg(test)]
        RUNTIME_OPENS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if effective_uid() != 0 {
            return Err(StateError::Invalid("runtime state requires root ownership"));
        }
        Self::open_in(Path::new("/run"), 0)
    }

    fn open_in(parent: &Path, owner: u32) -> Result<Self, StateError> {
        let (directory, anchored) = open_child(parent, "nvoc", owner, true, true)?;
        Ok(Self {
            _directory: directory,
            anchored,
            owner,
        })
    }

    #[cfg(test)]
    pub(in crate::rm) fn for_test(parent: &Path) -> Result<Self, StateError> {
        Self::open_in(parent, effective_uid())
    }

    pub(in crate::rm) fn with_lock<R>(
        &self,
        uuid: &str,
        operation: impl FnOnce(&mut LockedGpu<'_>) -> R,
    ) -> Result<R, StateError> {
        let mut guard = self.lock(uuid)?;
        Ok(operation(&mut guard))
    }

    pub(in crate::rm) fn lock(&self, uuid: &str) -> Result<LockedGpu<'_>, StateError> {
        let name = gpu_name(uuid)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(self.anchored.join(format!("{name}.lock")))?;
        check_file(&file, self.owner, true)?;
        if file.metadata()?.len() != 0 {
            return Err(StateError::Invalid("lock file contains unexpected data"));
        }
        // SAFETY: the descriptor is live; the guard owns its lock until drop.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let error = io::Error::last_os_error();
            return Err(if error.kind() == io::ErrorKind::WouldBlock {
                StateError::Busy
            } else {
                error.into()
            });
        }
        Ok(LockedGpu {
            store: self,
            lock: file,
            // SAFETY: getpid has no parameters and cannot fail.
            owner_pid: unsafe { libc::getpid() },
            uuid: uuid.into(),
            name,
        })
    }
}

impl Drop for LockedGpu<'_> {
    fn drop(&mut self) {
        // SAFETY: getpid cannot fail; only the acquiring process may unlock this guard.
        if unsafe { libc::getpid() } != self.owner_pid {
            return;
        }
        // A forked child can retain the open description until exec despite CLOEXEC.
        loop {
            // SAFETY: lock remains owned and live for the duration of drop.
            if unsafe { libc::flock(self.lock.as_raw_fd(), libc::LOCK_UN) } == 0
                || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted
            {
                break;
            }
        }
    }
}

impl LockedGpu<'_> {
    pub(crate) fn uuid(&self) -> &str {
        &self.uuid
    }

    pub(in crate::rm) fn check_owner(&self) -> Result<(), StateError> {
        if self.owner_pid != std::process::id() as libc::pid_t {
            return Err(StateError::Invalid("GPU lock belongs to another process"));
        }
        Ok(())
    }

    fn path(&self, suffix: &str) -> PathBuf {
        self.store.anchored.join(format!("{}{}", self.name, suffix))
    }

    // Older experimental builds can leave pending restoration requests for this GPU.
    pub(in crate::rm) fn check_journals(&self) -> Result<(), StateError> {
        self.check_owner()?;
        for suffix in [
            ".json",
            ".probe.json",
            ".probe-follow-up.json",
            ".probe-game.json",
        ] {
            for path in [self.path(suffix), self.path(&format!("{suffix}.partial"))] {
                match fs::symlink_metadata(path) {
                    Ok(_) => {
                        return Err(StateError::Invalid(
                            "existing recovery journal requires inspection",
                        ))
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
pub(in crate::rm) mod tests;
