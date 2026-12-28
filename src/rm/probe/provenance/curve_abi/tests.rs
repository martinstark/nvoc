use super::*;
use std::os::unix::fs::{symlink, PermissionsExt};

/// Synthetic code: the patterns in order, separated by padding.
fn code() -> Vec<u8> {
    let mut code = vec![0x90; 0x300];
    for pattern in WRAPPER {
        code.extend(pattern);
        code.extend([0x90; 9]);
    }
    code.extend([0x90; 0x300]);
    code.extend(DISPATCH);
    code
}

fn at(code: &[u8], pattern: &[u8]) -> usize {
    only(code, pattern).unwrap()
}

/// An ELF64 shared object with one executable segment and a build ID.
fn object(code: &[u8], driver: &str) -> Vec<u8> {
    let note = super::super::tests::note(&[1, 2, 3, 4]);
    let start = 64 + 2 * 56;
    let data = [&note[..], format!("\0{driver}\0").as_bytes()].concat();
    let mut elf = b"\x7fELF\x02\x01\x01".to_vec();
    elf.resize(64, 0);
    for (at, value) in [(16, 3u16), (18, 62), (52, 64), (54, 56), (56, 2)] {
        elf[at..at + 2].copy_from_slice(&value.to_le_bytes());
    }
    elf[20] = 1;
    elf[32] = 64;
    for (kind, flags, offset, size) in [
        (4u32, 4u32, start, note.len()),
        (1, 5, start + data.len(), code.len()),
    ] {
        elf.extend(kind.to_le_bytes());
        elf.extend(flags.to_le_bytes());
        for word in [offset, offset, offset, size, size, 0] {
            elf.extend((word as u64).to_le_bytes());
        }
    }
    [elf, data, code.to_vec()].concat()
}

struct Root(PathBuf);

impl Root {
    fn new(name: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("nvoc-curve-abi-{}-{name}", std::process::id()));
        fs::create_dir(&root).unwrap();
        Self(root.canonicalize().unwrap())
    }

    /// Install into a directory layout, as `find` would return it.
    fn install(&self, dir: &str, bytes: &[u8]) -> PathBuf {
        let dir = self.0.join(dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(SONAME);
        fs::write(&path, bytes).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn inspect(&self, path: &Path) -> std::result::Result<(), String> {
        let uid = fs::metadata(&self.0).unwrap().uid();
        inspect(&self.0, path, uid, "999.1").map_err(|e| e.to_string())
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn the_wrapper_is_recognized_at_any_position() {
    let mut code = code();
    assert!(recognized(&code).is_some());
    code.splice(..0, [0x90; 77]);
    assert!(recognized(&code).is_some());
    code.drain(..0x300 + 77);
    assert!(recognized(&code).is_some(), "window clipped at the start");
}

#[test]
fn every_pattern_byte_order_and_count_matters() {
    let good = code();
    let refused = |code: &[u8], why: &str| assert!(recognized(code).is_none(), "{why}");
    for pattern in WRAPPER.into_iter().chain([DISPATCH]) {
        let start = at(&good, pattern);
        for i in start..start + pattern.len() {
            let mut bad = good.clone();
            bad[i] ^= 0x40;
            refused(&bad, &format!("byte {i:#x}"));
        }
        let mut twice = good.clone();
        let second = at(&good, COMMAND) + 0x80;
        twice.splice(second..second, pattern.iter().copied());
        refused(&twice, "duplicate");
    }
    for pair in WRAPPER.windows(2) {
        let (a, b) = (at(&good, pair[0]), at(&good, pair[1]));
        let gap = &good[a + pair[0].len()..b];
        let swapped = [pair[1], gap, pair[0]].concat();
        let mut bad = good.clone();
        bad.splice(a..b + pair[1].len(), swapped);
        refused(&bad, "order");
    }
    let last = at(&good, DISPATCH) + DISPATCH.len();
    for end in 0..last {
        refused(&good[..end], "truncated");
    }
    let mut far = good.clone();
    let gap = at(&good, COMMAND) + COMMAND.len();
    far.splice(gap..gap, [0x90; AFTER]);
    refused(&far, "outside the window");
}

#[test]
fn supported_directory_layouts_are_accepted() {
    let object = object(&code(), "999.1");
    for dir in ["usr/lib/x86_64-linux-gnu", "usr/lib64", "usr/lib"] {
        let root = Root::new(&dir.replace('/', "-"));
        let path = root.install(dir, &object);
        assert_eq!(root.inspect(&path), Ok(()), "{dir}");
        // The same soname as a link to a versioned file, as NVML is installed.
        fs::rename(&path, path.with_file_name("libnvidia-api.so.999.1")).unwrap();
        symlink("libnvidia-api.so.999.1", &path).unwrap();
        assert_eq!(root.inspect(&path), Ok(()), "{dir}");
    }
    let root = Root::new("merged");
    root.install("usr/lib", &object);
    symlink("lib", root.0.join("usr/lib64")).unwrap();
    assert_eq!(root.inspect(&root.0.join("usr/lib64").join(SONAME)), Ok(()));
}

#[test]
fn untrusted_or_unrelated_libraries_are_refused() {
    let good = object(&code(), "999.1");
    let root = Root::new("refused");
    let mut unrecognized = code();
    unrecognized.truncate(0x400);
    let mut writable_code = good.clone();
    writable_code[64 + 56 + 4] = 7;
    for (bytes, expected) in [
        (object(&code(), "999.10"), "does not belong"),
        (object(&code(), "1999.1"), "does not belong"),
        (object(&unrecognized, "999.1"), "unrecognized"),
        (writable_code, "unrecognized"),
        (
            good[..good.len() - 1].to_vec(),
            "invalid or unsupported ELF64",
        ),
        (b"text".to_vec(), "invalid or unsupported ELF64"),
    ] {
        let path = root.install("usr/lib", &bytes);
        let error = root.inspect(&path).unwrap_err();
        assert!(error.contains(expected), "{error}");
    }
    let path = root.install("usr/lib", &good);
    let mode = |path: &Path, mode| {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    };
    mode(&path, 0o775);
    assert!(root.inspect(&path).is_err(), "writable file");
    mode(&path, 0o755);
    mode(&root.0.join("usr"), 0o777);
    let error = root.inspect(&path).unwrap_err();
    assert_eq!(error, "untrusted NVAPI installation directory");
    mode(&root.0.join("usr"), 0o755);
    let elsewhere = root.0.join("libnvidia-api.so.999.1");
    fs::rename(&path, &elsewhere).unwrap();
    symlink(&elsewhere, &path).unwrap();
    let error = root.inspect(&path).unwrap_err();
    assert_eq!(error, "unexpected NVAPI installation target");
    let uid = fs::metadata(&root.0).unwrap().uid();
    assert!(inspect(&root.0, &path, uid + 1, "999.1").is_err(), "owner");
}

#[test]
fn a_file_replaced_after_resolving_is_refused() {
    let good = object(&code(), "999.1");
    let root = Root::new("replaced");
    let path = root.install("usr/lib", &good);
    let uid = fs::metadata(&root.0).unwrap().uid();
    let target = installed::Target::resolve(&root.0, &path, uid, "NVAPI").unwrap();
    let (_file, tag, _) = open_object(&target.path).unwrap();
    assert!(target.check(&tag).is_ok());
    fs::rename(&path, root.0.join("old")).unwrap();
    root.install("usr/lib", &good);
    assert_eq!(
        target.check(&tag).unwrap_err().to_string(),
        "untrusted installed NVAPI backing object"
    );
}

#[test]
fn unexpected_names_and_directory_links_are_refused() {
    let good = object(&code(), "999.1");
    let root = Root::new("names");
    let path = root.install("usr/lib", &good);
    for name in [
        "libnvidia-api.so.x",
        "libnvidia-api.so.1.",
        "libnvidia-ml.so.1",
    ] {
        let target = path.with_file_name(name);
        fs::rename(&path, &target).unwrap();
        symlink(name, &path).unwrap();
        let error = root.inspect(&path).unwrap_err();
        assert_eq!(error, "unexpected NVAPI installation target", "{name}");
        fs::rename(&target, &path).unwrap();
    }
    assert_eq!(root.inspect(&path), Ok(()));
    symlink("lib", root.0.join("usr/lib32")).unwrap();
    let error = root.inspect(&root.0.join("usr/lib32").join(SONAME));
    assert_eq!(error.unwrap_err(), "unexpected NVAPI directory alias");
}
