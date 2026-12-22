//! Backing-object identity and loaded-note evidence, not live-memory attestation.
mod clock_abi;

mod backing;
use backing::ObjectMaps;
mod elf;
mod maps;

use super::{Error, Result};
use libloading::{
    os::unix::{Library as UnixLibrary, RTLD_LOCAL, RTLD_NOW},
    Library,
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File, Metadata, OpenOptions},
    io::Read,
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{FileExt, MetadataExt, OpenOptionsExt},
        },
    },
    path::{Path, PathBuf},
};

const MAX_OBJECT: u64 = 512 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct FileTag {
    pub device: u64,
    pub inode: u64,
    pub bytes: u64,
    pub links: u64,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
    pub mtime: (i64, i64),
    pub ctime: (i64, i64),
}

impl FileTag {
    fn read(metadata: &Metadata) -> Result<Self> {
        if !metadata.is_file()
            || metadata.nlink() != 1
            || metadata.len() == 0
            || metadata.len() > MAX_OBJECT
            || metadata.mode() & 0o022 != 0
        {
            return Err(Error::Refused(
                "object must be a bounded regular single-link non-writable-by-others file",
            ));
        }
        Ok(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            bytes: metadata.len(),
            links: metadata.nlink(),
            uid: metadata.uid(),
            gid: metadata.gid(),
            mode: metadata.mode(),
            mtime: (metadata.mtime(), metadata.mtime_nsec()),
            ctime: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }

    fn matches(&self, mapping: &maps::Mapping) -> bool {
        mapping.inode == self.inode
            && mapping.major == libc::major(self.device) as u64
            && mapping.minor == libc::minor(self.device) as u64
            && !mapping.deleted
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct ObjectRecord {
    pub file: FileTag,
    pub sha256: String,
    pub build_id: String,
    pub elf_type: u16,
    pub scope: &'static str,
}

#[derive(Serialize)]
pub(super) struct Resolved {
    pub address: u64,
    pub file_offset: u64,
    mapping: maps::Mapping,
}

pub(super) struct VerifiedLibrary {
    library: Option<Library>,
    file: Option<File>,
    path: PathBuf,
    owner: u32,
    elf: elf::Elf,
    bias: u64,
    pub(super) record: ObjectRecord,
    pub(super) symbols: BTreeMap<&'static str, Resolved>,
}

fn hash(file: &File, length: u64) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut offset = 0;
    let mut buffer = [0u8; 32768];
    while offset < length {
        let size = (length - offset).min(buffer.len() as u64) as usize;
        file.read_exact_at(&mut buffer[..size], offset)?;
        hasher.update(&buffer[..size]);
        offset += size as u64;
    }
    if file.read_at(&mut [0], length)? != 0 {
        return Err(Error::Refused("object grew during hashing"));
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn fingerprint(file: &File) -> Result<(ObjectRecord, elf::Elf)> {
    let before = FileTag::read(&file.metadata()?)?;
    let elf = elf::Elf::read(file, before.bytes)?;
    let sha256 = hash(file, before.bytes)?;
    if FileTag::read(&file.metadata()?)? != before {
        return Err(Error::Refused("object changed while fingerprinting"));
    }
    Ok((
        ObjectRecord {
            file: before,
            sha256,
            build_id: elf.build_id.clone(),
            elf_type: elf.kind,
            scope: "retained_backing_file_and_loaded_build_id",
        },
        elf,
    ))
}

fn current_maps() -> Result<Vec<maps::Mapping>> {
    consistent_maps(|| {
        const LIMIT: usize = 4 * 1024 * 1024;
        // Allocate before reading: growing this buffer can itself change /proc/self/maps.
        let mut bytes = vec![0; LIMIT + 1];
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open("/proc/self/maps")?;
        if !file.metadata()?.is_file() {
            return Err(Error::Refused("process maps are not a regular file"));
        }
        let mut used = 0;
        while used < bytes.len() {
            let count = file.read(&mut bytes[used..])?;
            if count == 0 {
                break;
            }
            used += count;
        }
        if used > LIMIT {
            return Err(Error::Refused("process maps exceed limit"));
        }
        bytes.truncate(used);
        Ok(bytes)
    })
}

fn consistent_maps(mut read: impl FnMut() -> Result<Vec<u8>>) -> Result<Vec<maps::Mapping>> {
    let mut last = None;
    for _ in 0..3 {
        let bytes = read()?;
        match maps::parse(std::str::from_utf8(&bytes).map_err(|_| Error::Refused("non-UTF8 maps"))?)
        {
            Ok(maps) => return Ok(maps),
            Err(error) => last = Some(error),
        }
    }
    Err(last.unwrap())
}

fn resolved(
    elf: &elf::Elf,
    tag: &FileTag,
    mappings: &ObjectMaps,
    address: u64,
) -> Result<(Resolved, u64)> {
    let mapping = mappings
        .mappings
        .iter()
        .find(|entry| entry.start <= address && address < entry.end)
        .ok_or(Error::Refused("resolved address is not mapped"))?;
    if !mappings.matches(tag, mapping)?
        || !mapping.readable
        || !mapping.executable
        || mapping.writable
    {
        return Err(Error::Detail(format!(
            "resolved address is not executable code from retained inode {}:{}; mapped {}:{}:{} read={} write={} exec={} deleted={}",
            tag.device,tag.inode,mapping.major,mapping.minor,mapping.inode,
            mapping.readable,mapping.writable,mapping.executable,mapping.deleted
        )));
    }
    let file_offset = mapping
        .offset
        .checked_add(address - mapping.start)
        .ok_or(Error::Refused("address overflow"))?;
    let bias = elf.bias(address, file_offset)?;
    Ok((
        Resolved {
            address,
            file_offset,
            mapping: mapping.clone(),
        },
        bias,
    ))
}

fn loaded_id(elf: &elf::Elf, tag: &FileTag, mappings: &ObjectMaps, bias: u64) -> Result<String> {
    let memory = File::open("/proc/self/mem")?;
    let mut id = None;
    for segment in elf.segments.iter().filter(|segment| segment.kind == 4) {
        let start = bias
            .checked_add(segment.address)
            .ok_or(Error::Refused("note address overflow"))?;
        let end = start
            .checked_add(segment.bytes)
            .ok_or(Error::Refused("note address overflow"))?;
        let mut cursor = start;
        while cursor < end {
            let mapping = mappings
                .mappings
                .iter()
                .find(|entry| entry.start <= cursor && cursor < entry.end)
                .ok_or(Error::Refused("loaded note is not mapped"))?;
            if !mappings.matches(tag, mapping)?
                || !mapping.readable
                || mapping.offset.checked_add(cursor - mapping.start)
                    != segment.offset.checked_add(cursor - start)
            {
                return Err(Error::Refused(
                    "loaded note differs from the retained backing object",
                ));
            }
            cursor = mapping.end.min(end);
        }
        let mut bytes = vec![0; segment.bytes as usize];
        memory.read_exact_at(&mut bytes, start)?;
        if let Some(found) = elf::notes(&bytes)? {
            if id.as_ref().is_some_and(|previous| previous != &found) {
                return Err(Error::Refused("conflicting loaded build IDs"));
            }
            id = Some(found);
        }
    }
    id.ok_or(Error::Refused("loaded GNU build ID unavailable"))
}

mod installed;
impl VerifiedLibrary {
    /// # Safety
    /// The reviewed file and its dependencies/ELF constructors must be trusted code.
    /// Hash equality establishes correspondence, not code authenticity or ABI correctness.
    #[cfg(test)]
    pub(super) unsafe fn open(
        path: &Path,
        expected_sha256: &str,
        names: &[&'static str],
    ) -> Result<Self> {
        // SAFETY: the caller vouches for the pinned object and dependencies.
        unsafe {
            Self::open_checked(path, names, |record| {
                if record.sha256 != expected_sha256 {
                    return Err(Error::Refused("library type or reviewed hash mismatch"));
                }
                Ok(())
            })
        }
    }

    /// # Safety
    /// The check must establish trust in the retained object before dlopen.
    /// The caller also trusts its ABI, dependencies and loader environment.
    unsafe fn open_checked(
        path: &Path,
        names: &[&'static str],
        check: impl FnOnce(&ObjectRecord) -> Result<()>,
    ) -> Result<Self> {
        if !path.is_absolute() || path.as_os_str().as_bytes().len() > 4096 {
            return Err(Error::Refused("explicit absolute library file required"));
        }
        let path_handle = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        let tag = FileTag::read(&path_handle.metadata()?)?;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(format!("/proc/self/fd/{}", path_handle.as_raw_fd()))?;
        let (record, elf) = fingerprint(&file)?;
        if tag != record.file {
            return Err(Error::Refused("library backing file changed while opening"));
        }
        if record.elf_type != 3 {
            return Err(Error::Refused("library type or reviewed hash mismatch"));
        }
        check(&record)?;
        let mut image = Self {
            library: None,
            file: Some(file),
            path: path.into(),
            owner: std::process::id(),
            elf,
            bias: 0,
            record,
            symbols: BTreeMap::new(),
        };
        let fd_path = PathBuf::from(format!(
            "/proc/self/fd/{}",
            image.file.as_ref().unwrap().as_raw_fd()
        ));
        // SAFETY: caller trusts this exact retained object and its constructors/dependencies.
        image.library = Some(
            unsafe { UnixLibrary::open(Some(&fd_path), RTLD_NOW | RTLD_LOCAL) }
                .map_err(|_| Error::Refused("cannot load reviewed object"))?
                .into(),
        );
        image.check_owner()?;
        let mappings = ObjectMaps::read(image.file.as_ref().unwrap(), &image.record.file)?;
        let mut bias = None;
        for &name in names {
            // SAFETY: dlsym address lookup only; library remains owned and no symbol is invoked.
            let address = unsafe {
                image
                    .library
                    .as_ref()
                    .unwrap()
                    .get::<*mut libc::c_void>(name.as_bytes())
            }
            .map_err(|error| {
                Error::Detail(format!("cannot bind reviewed symbol {name}: {error}"))
            })?;
            let (symbol, found) =
                resolved(&image.elf, &image.record.file, &mappings, *address as u64)?;
            if bias.is_some_and(|previous| previous != found) || image.symbols.contains_key(name) {
                return Err(Error::Refused("symbols do not bind one object allocation"));
            }
            bias = Some(found);
            image.symbols.insert(name, symbol);
        }
        image.bias = bias.ok_or(Error::Refused("no reviewed symbols"))?;
        image.verify()?;
        Ok(image)
    }

    fn check_owner(&self) -> Result<()> {
        if self.owner != std::process::id() {
            return Err(Error::Refused("foreign loaded-object owner"));
        }
        Ok(())
    }

    pub(super) fn verify(&self) -> Result<()> {
        self.check_owner()?;
        if FileTag::read(
            &self
                .file
                .as_ref()
                .ok_or(Error::Refused("object descriptor unavailable"))?
                .metadata()?,
        )? != self.record.file
            || FileTag::read(&fs::symlink_metadata(&self.path)?)? != self.record.file
        {
            return Err(Error::Refused(
                "loaded object was changed, deleted or replaced",
            ));
        }
        let mappings = ObjectMaps::read(self.file.as_ref().unwrap(), &self.record.file)?;
        for symbol in self.symbols.values() {
            let (_, bias) = resolved(&self.elf, &self.record.file, &mappings, symbol.address)?;
            if bias != self.bias {
                return Err(Error::Refused("loaded object allocation changed"));
            }
        }
        if loaded_id(&self.elf, &self.record.file, &mappings, self.bias)? != self.record.build_id {
            return Err(Error::Refused("loaded and backing build IDs differ"));
        }
        if FileTag::read(
            &self
                .file
                .as_ref()
                .ok_or(Error::Refused("object descriptor unavailable"))?
                .metadata()?,
        )? != self.record.file
        {
            return Err(Error::Refused("object changed during verification"));
        }
        Ok(())
    }

    /// # Safety
    /// F must be the pinned function-pointer signature for this cached symbol.
    pub(super) unsafe fn function<F: Copy>(
        &self,
        name: &'static str,
    ) -> std::result::Result<F, String> {
        self.check_owner().map_err(|error| error.to_string())?;
        if self.library.is_none() {
            return Err("reviewed library handle unavailable".into());
        }
        let address = self
            .symbols
            .get(name)
            .ok_or("symbol outside reviewed table")?
            .address as usize;
        if std::mem::size_of::<F>() != std::mem::size_of::<usize>() {
            return Err("invalid function pointer size".into());
        }
        // SAFETY: nonzero verified dlsym code address; caller supplies its exact ABI signature.
        Ok(unsafe { std::mem::transmute_copy(&address) })
    }

    pub(super) fn leak(&mut self) {
        if let Some(library) = self.library.take() {
            std::mem::forget(library);
        }
        if let Some(file) = self.file.take() {
            std::mem::forget(file);
        }
    }

    pub(super) fn close(mut self) -> Result<()> {
        if self.check_owner().is_err() {
            self.leak();
            return Err(Error::Refused("foreign library close refused"));
        }
        if let Some(library) = self.library.take() {
            library
                .close()
                .map_err(|_| Error::Refused("dlclose failed"))?;
        }
        Ok(())
    }
}

impl Drop for VerifiedLibrary {
    fn drop(&mut self) {
        if self.owner != std::process::id() {
            self.leak();
        }
    }
}

#[cfg(test)]
pub(super) mod tests;
