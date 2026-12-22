//! Correlate kernel VMA identifiers with a retained descriptor on Btrfs.
use super::*;

struct Witness(*mut libc::c_void);

impl Witness {
    fn new(file: &File) -> Result<Self> {
        // SAFETY: ask the kernel for a new non-accessible private mapping.
        // No bytes are dereferenced and the returned range remains owned here.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                1,
                libc::PROT_NONE,
                libc::MAP_PRIVATE,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(Self(ptr))
    }
}

impl Drop for Witness {
    fn drop(&mut self) {
        // SAFETY: this exact mapping was created by Witness::new.
        unsafe {
            libc::munmap(self.0, 1);
        }
    }
}

pub(super) struct ObjectMaps {
    pub mappings: Vec<maps::Mapping>,
    witness: Option<(maps::Mapping, PathBuf)>,
}

fn backing_path(mapping: &maps::Mapping) -> Result<PathBuf> {
    fs::read_link(format!(
        "/proc/self/map_files/{:x}-{:x}",
        mapping.start, mapping.end
    ))
    .map_err(Into::into)
}

impl ObjectMaps {
    pub fn read(file: &File, tag: &FileTag) -> Result<Self> {
        let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: fstatfs writes one statfs on success.
        if unsafe { libc::fstatfs(file.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: the successful call initialized stat.
        if unsafe { stat.assume_init() }.f_type != libc::BTRFS_SUPER_MAGIC {
            return Ok(Self {
                mappings: current_maps()?,
                witness: None,
            });
        }
        Self::with_witness(file, tag)
    }

    fn with_witness(file: &File, tag: &FileTag) -> Result<Self> {
        let witness = Witness::new(file)?;
        let mappings = current_maps()?;
        let mapping = mappings
            .iter()
            .find(|m| m.start == witness.0 as u64)
            .ok_or(Error::Refused("retained file mapping unavailable"))?;
        let path = fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
        if mapping.deleted
            || mapping.inode != tag.inode
            || mapping.offset != 0
            || !path.is_absolute()
            || backing_path(mapping)? != path
            || FileTag::read(&fs::symlink_metadata(&path)?)? != *tag
            || FileTag::read(&file.metadata()?)? != *tag
        {
            return Err(Error::Refused("retained mapping identity mismatch"));
        }
        Ok(Self {
            witness: Some((mapping.clone(), path)),
            mappings,
        })
    }

    pub fn matches(&self, tag: &FileTag, mapping: &maps::Mapping) -> Result<bool> {
        let Some((witness, path)) = &self.witness else {
            return Ok(tag.matches(mapping));
        };
        // Btrfs subvolumes may expose the same VMA device AND inode.
        // Require the kernel's link for this exact range to identify the
        // live retained file including its subvolume-specific stat device.
        Ok(!mapping.deleted
            && mapping.inode == tag.inode
            && mapping.major == witness.major
            && mapping.minor == witness.minor
            && backing_path(mapping)? == *path
            && FileTag::read(&fs::symlink_metadata(path)?)? == *tag)
    }
}

#[test]
fn witness_rejects_another_backing_object_even_with_the_same_vma_numbers() {
    use super::tests::Mock;
    let mock = Mock::new(&[]);
    let file = File::open(&mock.path).unwrap();
    let tag = FileTag::read(&file.metadata().unwrap()).unwrap();
    let other_path = mock.path.with_extension("other");
    fs::copy(&mock.path, &other_path).unwrap();
    let other_file = File::open(&other_path).unwrap();
    let original = Witness::new(&file).unwrap();
    let other = Witness::new(&other_file).unwrap();
    let mut maps = ObjectMaps::with_witness(&file, &tag).unwrap();
    let mapping = |address: &Witness| {
        maps.mappings
            .iter()
            .find(|m| m.start == address.0 as u64)
            .unwrap()
            .clone()
    };
    let mut correct = mapping(&original);
    let mut foreign = mapping(&other);
    // Simulate two subvolumes on the same VMA device. The kernel range
    // links still identify two actual, distinct files of identical content.
    let witness = &mut maps.witness.as_mut().unwrap().0;
    witness.minor += 1;
    correct.minor = witness.minor;
    foreign.minor = witness.minor;
    foreign.inode = tag.inode;
    assert!(!tag.matches(&correct));
    assert!(maps.matches(&tag, &correct).unwrap());
    assert!(!maps.matches(&tag, &foreign).unwrap());
    correct.deleted = true;
    assert!(!maps.matches(&tag, &correct).unwrap());
    correct.deleted = false;
    correct.major += 1;
    assert!(!maps.matches(&tag, &correct).unwrap());
    correct.major -= 1;
    fs::rename(&other_path, &mock.path).unwrap();
    assert!(!maps.matches(&tag, &correct).unwrap());
}
