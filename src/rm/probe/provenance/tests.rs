use super::*;
use std::{
    os::unix::fs::{symlink, PermissionsExt},
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};

struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(in crate::rm::probe) struct Mock {
    pub path: PathBuf,
    pub log: PathBuf,
    _temp: Temp,
    _loader_guard: std::sync::MutexGuard<'static, ()>,
}

impl Mock {
    pub(in crate::rm::probe) fn new(flags: &[&str]) -> Self {
        let loader_guard = crate::rm::probe::mock_loader_guard();
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let temp = Temp(std::env::temp_dir().join(format!(
            "nvoc-probe-owner-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )));
        fs::create_dir(&temp.0).unwrap();
        let path = temp.0.join("mock.so");
        let log = temp.0.join("events");
        let mut command = Command::new("cc");
        command
            .args([
                "-shared",
                "-fPIC",
                "-std=c11",
                "-Wl,--build-id=sha1",
                "-DOWNER_MOCK",
            ])
            .arg(format!("-DOWNER_LOG=\"{}\"", log.display()))
            .arg(format!("-DOWNER_OBJECT=\"{}\"", path.display()))
            .args(flags)
            .arg("-o")
            .arg(&path)
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/nvml/probe-mock.c"));
        let result = command.output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        Self {
            path,
            log,
            _temp: temp,
            _loader_guard: loader_guard,
        }
    }

    pub(in crate::rm::probe) fn events(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }
    pub(in crate::rm::probe) fn image(&self) -> Result<VerifiedLibrary> {
        let file = File::open(&self.path)?;
        let sha = hash(&file, file.metadata()?.len())?;
        // SAFETY: the fixture and its constructors are compiled from reviewed CPU-only code.
        unsafe {
            VerifiedLibrary::open(
                &self.path,
                &sha,
                &super::super::nvml_owner::required_symbols(),
            )
        }
    }
}

pub(super) fn note(id: &[u8]) -> Vec<u8> {
    let mut bytes = vec![];
    bytes.extend(4u32.to_le_bytes());
    bytes.extend((id.len() as u32).to_le_bytes());
    bytes.extend(3u32.to_le_bytes());
    bytes.extend(b"GNU\0");
    bytes.extend(id);
    while bytes.len() % 4 != 0 {
        bytes.push(0);
    }
    bytes
}

#[test]
fn loaded_symbols_bind_one_retained_file_and_matching_live_build_note() {
    let mock = Mock::new(&[]);
    let image = mock.image().unwrap();
    assert_eq!(image.symbols.len(), 17);
    assert_eq!(mock.events(), "C");
    assert_eq!(image.record.sha256.len(), 64);
    assert_eq!(image.record.build_id.len(), 40);
    image.verify().unwrap();
    assert!(image
        .symbols
        .values()
        .all(|entry| entry.mapping.executable && !entry.mapping.writable));
    image.close().unwrap();
    assert_eq!(mock.events(), "CD");
}

#[test]
fn hash_or_missing_build_id_refuses_loading_before_constructors() {
    let mock = Mock::new(&[]);
    // SAFETY: trusted fixture; hash intentionally does not match.
    assert!(unsafe {
        VerifiedLibrary::open(
            &mock.path,
            &"0".repeat(64),
            &super::super::nvml_owner::required_symbols(),
        )
    }
    .is_err());
    assert!(mock.events().is_empty());
    drop(mock);
    let mock = Mock::new(&["-Wl,--build-id=none"]);
    assert!(mock.image().is_err());
    assert!(mock.events().is_empty());
}

#[test]
fn deleted_replaced_or_metadata_changed_images_cannot_continue_queries() {
    for case in 0..3 {
        let mock = Mock::new(&[]);
        let image = mock.image().unwrap();
        match case {
            0 => fs::remove_file(&mock.path).unwrap(),
            1 => {
                let bytes = fs::read(&mock.path).unwrap();
                fs::rename(&mock.path, mock.path.with_extension("old")).unwrap();
                fs::write(&mock.path, bytes).unwrap();
            }
            _ => fs::set_permissions(&mock.path, fs::Permissions::from_mode(0o744)).unwrap(),
        }
        assert!(image.verify().is_err());
        image.close().unwrap();
        assert_eq!(mock.events(), "CD");
    }
}

#[test]
fn dependency_symbols_and_duplicate_names_are_not_accepted_as_object_bindings() {
    let mock = Mock::new(&[]);
    let file = File::open(&mock.path).unwrap();
    let sha = hash(&file, file.metadata().unwrap().len()).unwrap();
    // SAFETY: fixture is trusted; printf deliberately resolves to its libc dependency.
    assert!(
        unsafe { VerifiedLibrary::open(&mock.path, &sha, &["nvmlInit_v2", "printf"]) }.is_err()
    );
    assert_eq!(mock.events(), "CD");
    // SAFETY: duplicate table is intentionally rejected before use.
    assert!(
        unsafe { VerifiedLibrary::open(&mock.path, &sha, &["nvmlInit_v2", "nvmlInit_v2"]) }
            .is_err()
    );
    assert_eq!(mock.events(), "CDCD");
}

#[test]
fn symlinks_hardlinks_and_shared_writable_objects_are_refused() {
    for case in 0..3 {
        let mock = Mock::new(&[]);
        match case {
            0 => {
                let old = mock.path.with_extension("old");
                fs::rename(&mock.path, &old).unwrap();
                symlink(old, &mock.path).unwrap();
            }
            1 => fs::hard_link(&mock.path, mock.path.with_extension("hard")).unwrap(),
            _ => fs::set_permissions(&mock.path, fs::Permissions::from_mode(0o666)).unwrap(),
        }
        assert!(mock.image().is_err());
        assert!(mock.events().is_empty());
    }
}

#[test]
fn notes_and_elf_reject_truncation_overflow_and_conflicting_ids() {
    let bytes = note(&[1, 2, 3, 4]);
    assert_eq!(elf::notes(&bytes).unwrap().unwrap(), "01020304");
    for end in 1..bytes.len() {
        assert!(elf::notes(&bytes[..end]).is_err());
    }
    let mut conflict = bytes.clone();
    conflict.extend(note(&[5, 6, 7, 8]));
    assert!(elf::notes(&conflict).is_err());
    let mut oversized = bytes.clone();
    oversized[..4].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(elf::notes(&oversized).is_err());
    let mock = Mock::new(&[]);
    let original = fs::read(&mock.path).unwrap();
    for case in 0..5 {
        let mut bytes = original.clone();
        match case {
            0 => bytes[4] = 1,
            1 => bytes[5] = 2,
            2 => bytes[18] = 0,
            3 => bytes[32..40].copy_from_slice(&u64::MAX.to_le_bytes()),
            _ => bytes.truncate(63),
        };
        fs::write(&mock.path, bytes).unwrap();
        let file = File::open(&mock.path).unwrap();
        assert!(elf::Elf::read(&file, file.metadata().unwrap().len()).is_err());
    }
}

#[test]
fn maps_are_bounded_and_checked_without_using_pathnames_as_identity() {
    let entries =
        maps::parse("1000-2000 r-xp 00001000 08:02 123 /path with spaces (deleted)\n").unwrap();
    assert!(entries[0].deleted);
    assert_eq!(entries[0].inode, 123);
    for text in [
        "bad",
        "2000-1000 r-xp 0 08:02 1 /x",
        "1000-2000 r-xp ffffffffffffffff 08:02 1 /x",
        "1000-2000 r-xp 0 08:02 1 /x\n1800-3000 r--p 0 08:02 1 /x",
    ] {
        assert!(maps::parse(text).is_err());
    }
    assert!(maps::parse(&"x".repeat(4 * 1024 * 1024 + 1)).is_err());
}

#[test]
fn inconsistent_maps_get_three_bounded_reads_before_any_object_resolution() {
    let mut calls = 0;
    let good = b"1000-2000 r-xp 00001000 08:02 123 /x\n".to_vec();
    assert!(consistent_maps(|| {
        calls += 1;
        Ok(if calls < 3 {
            b"inconsistent".to_vec()
        } else {
            good.clone()
        })
    })
    .is_ok());
    assert_eq!(calls, 3);
    calls = 0;
    assert!(consistent_maps(|| {
        calls += 1;
        Ok(b"inconsistent".to_vec())
    })
    .is_err());
    assert_eq!(calls, 3);
}

#[test]
fn loaded_note_mismatch_is_not_accepted_as_file_identity_alone() {
    let mock = Mock::new(&[]);
    let mut image = mock.image().unwrap();
    image.record.build_id = "0".repeat(40);
    assert!(image.verify().is_err());
    image.close().unwrap();
    assert_eq!(mock.events(), "CD");
}
