use super::{digest, StateError, Store};
use std::{
    fs::{self, DirBuilder, File},
    io::{self, BufRead, BufReader, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{symlink, DirBuilderExt, PermissionsExt},
            net::UnixStream,
        },
    },
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
};

pub(super) const UUID: &str = "GPU-12345678-1234-1234-1234-123456789abd";
pub(super) const OTHER_UUID: &str = "GPU-12345678-1234-1234-1234-123456789abe";
pub(crate) struct Temp(pub(crate) PathBuf);
impl Temp {
    pub(crate) fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "nvoc-state-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }
    fn path(&self, suffix: &str) -> PathBuf {
        self.0.join("nvoc").join(format!(
            "gpu-{}{suffix}",
            digest(UUID.to_ascii_lowercase().as_bytes())
        ))
    }
}
impl Default for Temp {
    fn default() -> Self {
        Self::new()
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
#[test]
fn gpu_locks_serialize_case_aliases_and_leave_other_gpus_independent() {
    let temp = Temp::new();
    let store = Store::for_test(&temp.0).unwrap();
    let first = store.lock(UUID).unwrap();
    let uppercase = format!("GPU-{}", UUID[4..].to_ascii_uppercase());
    assert!(matches!(store.lock(&uppercase), Err(StateError::Busy)));
    let other = store.lock(OTHER_UUID).unwrap();
    drop(first);
    assert!(store.lock(UUID).is_ok());
    drop(other);
}

struct ForkedChild(Option<libc::pid_t>);

impl Drop for ForkedChild {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            // SAFETY: pid is our unreaped child; kill/waitpid do not borrow Rust memory.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, std::ptr::null_mut(), 0);
            }
        }
    }
}

#[test]
fn dropping_a_gpu_guard_unlocks_while_a_forked_child_retains_the_descriptor() {
    let temp = Temp::new();
    let store = Store::for_test(&temp.0).unwrap();
    let locked = store.lock(UUID).unwrap();
    let (mut parent, child) = UnixStream::pair().unwrap();
    parent
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    // SAFETY: after fork the child uses only async-signal-safe libc calls and _exit.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0);
    if pid == 0 {
        let mut byte = [0u8];
        // SAFETY: socket descriptors and the one-byte buffers are live; _exit skips Rust destructors.
        unsafe {
            libc::close(parent.as_raw_fd());
            let ready = libc::write(child.as_raw_fd(), b"r".as_ptr().cast(), 1);
            let released = libc::read(child.as_raw_fd(), byte.as_mut_ptr().cast(), 1);
            libc::_exit(if ready == 1 && released == 1 { 0 } else { 1 });
        }
    }
    let mut process = ForkedChild(Some(pid));
    drop(child);
    let mut ready = [0];
    parent.read_exact(&mut ready).unwrap();
    assert_eq!(ready, [b'r']);
    assert!(matches!(store.lock(UUID), Err(StateError::Busy)));
    drop(locked);
    let acquired = store.lock(UUID).unwrap();
    parent.write_all(b"x").unwrap();
    let mut status = 0;
    // SAFETY: pid is our child and status is writable; the child exits after receiving the byte.
    assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
    process.0 = None;
    assert!(libc::WIFEXITED(status));
    assert_eq!(libc::WEXITSTATUS(status), 0);
    assert!(matches!(store.lock(UUID), Err(StateError::Busy)));
    drop(acquired);
    assert!(store.lock(UUID).is_ok());
}

#[test]
#[ignore = "subprocess helper for the lock-release regression"]
fn child_holds_gpu_lock() {
    let parent = PathBuf::from(std::env::var_os("NVOC_STATE_LOCK_TEST_PARENT").unwrap());
    let store = Store::for_test(&parent).unwrap();
    let _locked = store.lock(UUID).unwrap();
    println!("NVOC_TEST_LOCKED");
    let _ = io::stdin().read(&mut [0]);
}

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn another_process_cannot_lock_until_a_killed_holder_releases_its_descriptor() {
    let temp = Temp::new();
    let store = Store::for_test(&temp.0).unwrap();
    let mut child = ChildGuard(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "--ignored",
                "--nocapture",
                "rm::lock::tests::child_holds_gpu_lock",
            ])
            .env("NVOC_STATE_LOCK_TEST_PARENT", &temp.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut output = BufReader::new(child.0.stdout.take().unwrap());
    let mut line = String::new();
    loop {
        line.clear();
        assert!(
            output.read_line(&mut line).unwrap() > 0,
            "lock helper exited early"
        );
        if line.contains("NVOC_TEST_LOCKED") {
            break;
        }
    }
    let busy = store.with_lock(UUID, |_| panic!("busy GPU must skip all setters"));
    assert!(matches!(busy, Err(StateError::Busy)));
    store
        .with_lock(OTHER_UUID, |lock| assert_eq!(lock.uuid(), OTHER_UUID))
        .unwrap();
    child.0.kill().unwrap();
    child.0.wait().unwrap();
    assert!(store.lock(UUID).is_ok());
}

#[test]
fn writer_lock_covers_both_reset_steps_and_releases_on_error() {
    let temp = Temp::new();
    let writer = Store::for_test(&temp.0).unwrap();
    let competitor = Store::for_test(&temp.0).unwrap();
    let result = writer
        .with_lock(UUID, |_| {
            use crate::gpu::experimental::{reset_one, Sink};
            reset_one(
                0,
                false,
                &mut Sink::Text(&|_| {}),
                |_| {
                    assert!(matches!(competitor.lock(UUID), Err(StateError::Busy)));
                    Err("incompatible XBAR layout".to_string().into())
                },
                |_| {
                    assert!(matches!(competitor.lock(UUID), Err(StateError::Busy)));
                    Ok(())
                },
                |()| unreachable!(),
            )
        })
        .unwrap();
    assert!(result.is_err());
    assert!(competitor.lock(UUID).is_ok());
}

#[test]
fn existing_journals_block_experimental_writes_even_when_incomplete() {
    let temp = Temp::new();
    let store = Store::for_test(&temp.0).unwrap();
    let lock = store.lock(UUID).unwrap();
    for suffix in [
        ".json",
        ".probe.json",
        ".probe-follow-up.json",
        ".probe-game.json",
    ] {
        for path in [temp.path(suffix), temp.path(&format!("{suffix}.partial"))] {
            File::create(&path).unwrap();
            assert!(lock.check_journals().is_err());
            fs::remove_file(&path).unwrap();
        }
    }
    lock.check_journals().unwrap();
    symlink("missing", temp.path(".json")).unwrap();
    assert!(lock.check_journals().is_err());
}

#[test]
fn symlinked_lock_is_refused() {
    let temp = Temp::new();
    let store = Store::for_test(&temp.0).unwrap();
    symlink("missing", temp.path(".lock")).unwrap();
    assert!(store.lock(UUID).is_err());
}

#[test]
fn lock_directory_and_file_must_stay_private() {
    let temp = Temp::new();
    let set = |path: PathBuf, mode| {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    };
    let store = Store::for_test(&temp.0).unwrap();
    drop(store.lock(UUID).unwrap());
    set(temp.path(".lock"), 0o644);
    assert!(store.lock(UUID).is_err());
    set(temp.path(".lock"), 0o600);
    assert!(store.lock(UUID).is_ok());
    set(temp.0.join("nvoc"), 0o755);
    assert!(Store::for_test(&temp.0).is_err());
}
