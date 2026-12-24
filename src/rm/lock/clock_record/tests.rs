use super::super::{
    check_directory,
    tests::{Temp, OTHER_UUID, UUID},
};
use super::*;
use std::os::unix::{ffi::OsStrExt, fs::symlink};

const LOCKED: ClockLock = ClockLock::Locked {
    min: 200,
    max: 2860,
};

fn read(temp: &Temp) -> Option<ClockLock> {
    ClockRecord::read_for_test(&temp.0, UUID)
}

fn write(temp: &Temp, clocks: ClockLock) -> ClockRecord {
    let record = ClockRecord::for_test(&temp.0, UUID).unwrap();
    record.write(clocks).unwrap();
    record
}

fn directory(temp: &Temp) -> PathBuf {
    temp.0.join(DIRECTORY)
}

fn file(temp: &Temp) -> PathBuf {
    directory(temp).join(format!("{}.clocks", gpu_name(UUID).unwrap()))
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
}

fn mkfifo(path: &Path) {
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: path is a live C string.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o644) }, 0);
}

#[test]
fn records_round_trip_until_removed() {
    let temp = Temp::new();
    for clocks in [LOCKED, ClockLock::Unlocked, LOCKED] {
        write(&temp, clocks);
        assert_eq!(read(&temp), Some(clocks));
    }
    assert_eq!(fs::read(file(&temp)).unwrap(), b"locked 200 2860\n");
    let uppercase = format!("GPU-{}", UUID[4..].to_ascii_uppercase());
    assert_eq!(
        ClockRecord::read_for_test(&temp.0, &uppercase),
        Some(LOCKED)
    );
    assert_eq!(ClockRecord::read_for_test(&temp.0, OTHER_UUID), None);
    let record = ClockRecord::for_test(&temp.0, UUID).unwrap();
    record.remove().unwrap();
    record.remove().unwrap();
    assert_eq!(read(&temp), None);
    assert_eq!(fs::read_dir(directory(&temp)).unwrap().count(), 0);
}

#[test]
fn reading_creates_nothing() {
    let temp = Temp::new();
    assert_eq!(read(&temp), None);
    assert_eq!(fs::read_dir(&temp.0).unwrap().count(), 0);
    assert_eq!(ClockRecord::read_for_test(&temp.0.join("no"), UUID), None);
    fs::create_dir(directory(&temp)).unwrap();
    chmod(&directory(&temp), 0o700);
    assert_eq!(read(&temp), None);
    assert_eq!(fs::read_dir(directory(&temp)).unwrap().count(), 0);
    assert_eq!(mode(&directory(&temp)), 0o700);
}

#[test]
fn only_a_physical_gpu_uuid_names_a_file() {
    let temp = Temp::new();
    for uuid in [
        "",
        "GPU-",
        "GPU-0",
        "GPU-../../../../../../../../../../etc/passwd",
        "GPU-12345678-1234-1234-1234-123456789ab/",
        "GPU-12345678-1234-1234-1234-123456789abde",
        "MIG-12345678-1234-1234-1234-123456789abd",
        "12345678-1234-1234-1234-123456789abd",
    ] {
        let opened = ClockRecord::for_test(&temp.0, uuid);
        assert!(matches!(opened, Err(StateError::Invalid(_))), "{uuid}");
        assert_eq!(ClockRecord::read_for_test(&temp.0, uuid), None);
    }
    assert_eq!(fs::read_dir(&temp.0).unwrap().count(), 0);
}

#[test]
fn only_exact_content_is_accepted() {
    let temp = Temp::new();
    write(&temp, LOCKED);
    let long = format!("unlocked\n{}", " ".repeat(1 << 20));
    for text in [
        "",
        "\n",
        "locked",
        "locked 200 2860",
        "locked 200\n",
        "locked 200 2860 \n",
        "locked  200 2860\n",
        " locked 200 2860\n",
        "locked 200 2860\n\n",
        "locked 200 2860\nunlocked\n",
        "locked 200 2860 1\n",
        "locked +200 2860\n",
        "locked 0200 2860\n",
        "locked -200 2860\n",
        "locked 200 4294967296\n",
        "locked 2860 200\n",
        "locked 200 200\n",
        "Locked 200 2860\n",
        "unlocked 200 2860\n",
        "unlocked\0\n",
        "{\"state\":\"unlocked\"}\n",
        &long,
    ] {
        // Written in place, so that owner and mode stay right.
        fs::write(file(&temp), text).unwrap();
        assert_eq!(read(&temp), None, "{:?}", &text[..text.len().min(40)]);
    }
    fs::write(file(&temp), b"unlocked\xff\n").unwrap();
    assert_eq!(read(&temp), None);
    fs::write(file(&temp), "locked 0 4294967295\n").unwrap();
    assert!(read(&temp).is_some());
}

#[test]
fn files_others_can_change_are_ignored() {
    let temp = Temp::new();
    write(&temp, LOCKED);
    for unsafe_mode in [0o664, 0o646, 0o666] {
        chmod(&file(&temp), unsafe_mode);
        assert_eq!(read(&temp), None, "{unsafe_mode:o}");
    }
    chmod(&file(&temp), 0o644);
    assert_eq!(read(&temp), Some(LOCKED));
    for unsafe_mode in [0o775, 0o757, 0o1777] {
        chmod(&directory(&temp), unsafe_mode);
        assert_eq!(read(&temp), None, "{unsafe_mode:o}");
        assert!(ClockRecord::for_test(&temp.0, UUID).is_err());
        assert_eq!(mode(&directory(&temp)), unsafe_mode);
    }
    chmod(&directory(&temp), 0o755);
    assert_eq!(read(&temp), Some(LOCKED));
    fs::hard_link(file(&temp), temp.0.join("link")).unwrap();
    assert_eq!(read(&temp), None);
}

// Changing the owner needs root, so the checks get another expected owner instead.
#[test]
fn another_owner_is_refused() {
    let temp = Temp::new();
    let mut record = write(&temp, LOCKED);
    let owner = effective_uid();
    assert_eq!(record.load().unwrap(), LOCKED);
    record.owner = owner + 1;
    assert!(matches!(record.load(), Err(StateError::Invalid(_))));
    assert!(check_directory(&record.directory, owner, false).is_ok());
    assert!(check_directory(&record.directory, owner + 1, false).is_err());
    assert!(ClockRecord::read_in(&temp.0, owner + 1, UUID).is_err());
    assert!(ClockRecord::create_in(&temp.0, owner + 1, UUID).is_err());
}

#[test]
fn symlinks_are_not_followed() {
    let temp = Temp::new();
    write(&temp, LOCKED);
    let target = temp.0.join("target");
    fs::rename(file(&temp), &target).unwrap();
    symlink(&target, file(&temp)).unwrap();
    assert_eq!(read(&temp), None);
    // A write replaces the link and leaves its target alone.
    write(&temp, ClockLock::Unlocked);
    assert_eq!(read(&temp), Some(ClockLock::Unlocked));
    assert_eq!(fs::read(&target).unwrap(), b"locked 200 2860\n");

    let real = temp.0.join("real");
    fs::rename(directory(&temp), &real).unwrap();
    symlink(&real, directory(&temp)).unwrap();
    assert_eq!(read(&temp), None);
    assert!(ClockRecord::for_test(&temp.0, UUID).is_err());
}

#[test]
fn fifos_do_not_block() {
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let temp = Temp::new();
        mkfifo(&directory(&temp));
        assert_eq!(read(&temp), None);
        assert!(ClockRecord::for_test(&temp.0, UUID).is_err());
        fs::remove_file(directory(&temp)).unwrap();
        ClockRecord::for_test(&temp.0, UUID).unwrap();
        mkfifo(&file(&temp));
        chmod(&file(&temp), 0o644);
        assert_eq!(read(&temp), None);
        done.send(()).unwrap();
    });
    finished
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("blocked or failed");
}

#[test]
fn leftovers_of_a_crash_are_replaced() {
    let temp = Temp::new();
    fs::create_dir(directory(&temp)).unwrap();
    chmod(&directory(&temp), 0o700);
    let partial = file(&temp).with_extension("clocks.partial");
    fs::write(&partial, "locked 1").unwrap();
    assert_eq!(read(&temp), None);
    write(&temp, LOCKED);
    assert_eq!(read(&temp), Some(LOCKED));
    assert_eq!(mode(&directory(&temp)), 0o755);
    assert!(!partial.exists());
}

// The umask belongs to the whole process, so each one needs a child.
#[test]
fn modes_do_not_depend_on_the_umask() {
    const CHILD: &str = "NVOC_RECORD_UMASK_CHILD";
    if let Ok(umask) = std::env::var(CHILD) {
        // SAFETY: umask only changes this process, which runs just this test.
        unsafe { libc::umask(u32::from_str_radix(&umask, 8).unwrap()) };
        let temp = Temp::new();
        write(&temp, LOCKED);
        assert_eq!(mode(&directory(&temp)), 0o755);
        assert_eq!(mode(&file(&temp)), 0o644);
        assert_eq!(read(&temp), Some(LOCKED));
        super::super::Store::for_test(&temp.0)
            .unwrap()
            .lock(UUID)
            .unwrap();
        assert_eq!(mode(&temp.0.join("nvoc")), 0o700);
        println!("NVOC_TEST_MODES_CHECKED");
        return;
    }
    for umask in ["077", "022", "000"] {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "rm::lock::clock_record::tests::modes_do_not_depend_on_the_umask",
                "--nocapture",
            ])
            .env(CHILD, umask)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("NVOC_TEST_MODES_CHECKED"),
            "umask {umask}: {stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
