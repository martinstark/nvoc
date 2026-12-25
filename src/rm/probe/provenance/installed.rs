//! Verify the system NVML installation before loading it.
use super::*;

const SONAME: &str = "libnvidia-ml.so.1";

/// The first system library directory that has `soname`.
pub(super) fn find(soname: &str) -> Result<Option<PathBuf>> {
    for dir in ["/usr/lib/x86_64-linux-gnu", "/usr/lib64", "/usr/lib"] {
        let path = Path::new(dir).join(soname);
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
            Ok(_) => return Ok(Some(path)),
        }
    }
    Ok(None)
}

/// The file behind an installed soname, in a directory only `uid` can change.
pub(super) struct Target {
    pub path: PathBuf,
    source: PathBuf,
    uid: u32,
    label: &'static str,
}

impl Target {
    pub(super) fn resolve(root: &Path, path: &Path, uid: u32, label: &'static str) -> Result<Self> {
        let refused = |what: &str| Error::Detail(what.replace("{}", label));
        let (Some(directory), Some(soname)) = (
            path.parent(),
            path.file_name().and_then(|name| name.to_str()),
        ) else {
            return Err(Error::Refused("invalid installation directory"));
        };
        let canonical = directory.canonicalize()?;
        // Accommodate merged /usr where /usr/lib64 aliases /usr/lib.
        if canonical != directory
            && !(directory == root.join("usr/lib64") && canonical == root.join("usr/lib"))
        {
            return Err(refused("unexpected {} directory alias"));
        }
        for dir in canonical.ancestors() {
            let metadata = fs::symlink_metadata(dir)?;
            if !dir.starts_with(root)
                || !metadata.is_dir()
                || metadata.uid() != uid
                || metadata.mode() & 0o022 != 0
            {
                return Err(refused("untrusted {} installation directory"));
            }
            if dir == root {
                break;
            }
        }
        let source = canonical.join(soname);
        let target = source.canonicalize()?;
        // A soname ends in ".so.1", its target in ".so." and any dotted version.
        let versioned = target
            .file_name()
            .and_then(|name| name.to_str())
            .zip(soname.strip_suffix('1'))
            .and_then(|(name, prefix)| name.strip_prefix(prefix))
            .is_some_and(|version| {
                version
                    .split('.')
                    .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
            });
        if target.parent() != Some(&canonical) || !versioned {
            return Err(refused("unexpected {} installation target"));
        }
        Ok(Self {
            path: target,
            source,
            uid,
            label,
        })
    }

    /// The opened object must still be the one the directory entry names.
    pub(super) fn check(&self, tag: &FileTag) -> Result<()> {
        if tag.uid != self.uid || FileTag::read(&fs::metadata(&self.source)?)? != *tag {
            return Err(Error::Detail(format!(
                "untrusted installed {} backing object",
                self.label
            )));
        }
        Ok(())
    }
}

impl VerifiedLibrary {
    pub(in crate::rm::probe) fn installed(names: &[&'static str]) -> Result<Self> {
        let path = find(SONAME)?.ok_or(Error::Refused("installed NVML library not found"))?;
        // SAFETY: trust the system package administrator for NVML and its
        // dependencies. No caller path or environment library search.
        unsafe { Self::from_installation(Path::new("/"), &path, 0, names) }
    }

    /// # Safety
    /// The installation root and owner must be trusted to supply NVML code.
    unsafe fn from_installation(
        root: &Path,
        path: &Path,
        uid: u32,
        names: &[&'static str],
    ) -> Result<Self> {
        let target = Target::resolve(root, path, uid, "NVML")?;
        // SAFETY: the retained file must match this administrator-controlled
        // directory entry. open_checked rejects writable or linked objects.
        unsafe { Self::open_checked(&target.path, names, |tag| target.check(tag)) }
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
