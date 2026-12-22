//! Verify the system NVML installation before loading it.
use super::*;

const SONAME: &str = "libnvidia-ml.so.1";

impl VerifiedLibrary {
    pub(in crate::rm::probe) fn installed(names: &[&'static str]) -> Result<Self> {
        for dir in ["/usr/lib/x86_64-linux-gnu", "/usr/lib64", "/usr/lib"] {
            let path = Path::new(dir).join(SONAME);
            match fs::symlink_metadata(&path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
                Ok(_) => {}
            }
            // SAFETY: trust the system package administrator for NVML and its
            // dependencies. No caller path or environment library search.
            return unsafe { Self::from_installation(Path::new("/"), &path, 0, names) };
        }
        Err(Error::Refused("installed NVML library not found"))
    }

    /// # Safety
    /// The installation root and owner must be trusted to supply NVML code.
    unsafe fn from_installation(
        root: &Path,
        path: &Path,
        uid: u32,
        names: &[&'static str],
    ) -> Result<Self> {
        let directory = path
            .parent()
            .ok_or(Error::Refused("invalid installation directory"))?;
        let canonical = directory.canonicalize()?;
        // Accommodate merged /usr where /usr/lib64 aliases /usr/lib.
        if canonical != directory
            && !(directory == root.join("usr/lib64") && canonical == root.join("usr/lib"))
        {
            return Err(Error::Refused("unexpected NVML directory alias"));
        }
        for dir in canonical.ancestors() {
            let metadata = fs::symlink_metadata(dir)?;
            if !dir.starts_with(root)
                || !metadata.is_dir()
                || metadata.uid() != uid
                || metadata.mode() & 0o022 != 0
            {
                return Err(Error::Refused("untrusted NVML installation directory"));
            }
            if dir == root {
                break;
            }
        }
        let source = canonical.join(SONAME);
        let target = source.canonicalize()?;
        if target.parent() != Some(&canonical)
            || !target
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_prefix("libnvidia-ml.so."))
                .is_some_and(|version| {
                    version
                        .split('.')
                        .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
                })
        {
            return Err(Error::Refused("unexpected NVML installation target"));
        }
        // SAFETY: the retained file must match this administrator-controlled
        // directory entry. open_checked rejects writable or linked objects.
        unsafe {
            Self::open_checked(&target, names, |record| {
                if record.file.uid != uid || FileTag::read(&fs::metadata(&source)?)? != record.file
                {
                    return Err(Error::Refused("untrusted installed NVML backing object"));
                }
                Ok(())
            })
        }
    }

    #[cfg(test)]
    pub(in crate::rm::probe) fn installed_mock(
        mock: &super::tests::Mock,
        names: &[&'static str],
    ) -> Result<Self> {
        let dir = mock.path.parent().unwrap();
        let soname = dir.join(SONAME);
        let version = "libnvidia-ml.so.999.123";
        fs::rename(&mock.path, dir.join(version))?;
        std::os::unix::fs::symlink(version, &soname)?;
        // SAFETY: the installation fixture is the reviewed CPU-only mock.
        unsafe { Self::from_installation(dir, &soname, fs::metadata(dir)?.uid(), names) }
    }
}

#[test]
#[ignore = "read-only system NVML mapping qualification on Btrfs"]
fn installed_btrfs_nvml_mapping() {
    let image =
        VerifiedLibrary::installed(&super::super::nvml_owner::installed::symbols()).unwrap();
    let tag = &image.record.file;
    let mapping = &image.symbols["nvmlInit_v2"].mapping;
    println!(
        "{} sha256={} retained={}:{} mapped={}:{} inode={} symbols={}",
        image.path.display(),
        image.record.sha256,
        libc::major(tag.device),
        libc::minor(tag.device),
        mapping.major,
        mapping.minor,
        mapping.inode,
        image.symbols.len()
    );
    assert!(
        !tag.matches(mapping),
        "expected original device-number mismatch"
    );
    image.verify().unwrap();
    image
        .clock_abi(
            fs::read_to_string("/sys/module/nvidia/version")
                .unwrap()
                .trim(),
        )
        .unwrap();
    image.close().unwrap();
}
