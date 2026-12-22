use crate::rm::probe::{Error, Result};
use std::{fs::File, os::unix::fs::FileExt};

pub(super) const MAX_NOTE: usize = 64 * 1024;

#[derive(Clone)]
pub(super) struct Segment {
    pub kind: u32,
    pub flags: u32,
    pub offset: u64,
    pub address: u64,
    pub bytes: u64,
    pub memory: u64,
}

pub(super) struct Elf {
    pub kind: u16,
    pub segments: Vec<Segment>,
    pub build_id: String,
}

fn invalid() -> Error {
    Error::Refused("invalid or unsupported ELF64/note data")
}
fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(b[at..at + 2].try_into().unwrap())
}
fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

pub(super) fn notes(bytes: &[u8]) -> Result<Option<String>> {
    if bytes.len() > MAX_NOTE {
        return Err(invalid());
    }
    let mut at = 0usize;
    let mut id = None;
    while at < bytes.len() {
        let header = bytes
            .get(at..at.checked_add(12).ok_or_else(invalid)?)
            .ok_or_else(invalid)?;
        let name_len = u32_at(header, 0) as usize;
        let data_len = u32_at(header, 4) as usize;
        let kind = u32_at(header, 8);
        let start = at.checked_add(12).ok_or_else(invalid)?;
        let name_end = start.checked_add(name_len).ok_or_else(invalid)?;
        let data_start = name_end.checked_add(3).ok_or_else(invalid)? & !3;
        let data_end = data_start.checked_add(data_len).ok_or_else(invalid)?;
        let end = data_end.checked_add(3).ok_or_else(invalid)? & !3;
        let name = bytes.get(start..name_end).ok_or_else(invalid)?;
        let data = bytes.get(data_start..data_end).ok_or_else(invalid)?;
        if end > bytes.len() {
            return Err(invalid());
        }
        if name == b"GNU\0" && kind == 3 {
            if data.is_empty() || data.len() > 64 {
                return Err(invalid());
            }
            let found: String = data.iter().map(|byte| format!("{byte:02x}")).collect();
            if id.as_ref().is_some_and(|previous| previous != &found) {
                return Err(invalid());
            }
            id = Some(found);
        }
        at = end;
    }
    Ok(id)
}

impl Elf {
    pub(super) fn read(file: &File, length: u64) -> Result<Self> {
        let mut header = [0u8; 64];
        if length < 64 {
            return Err(invalid());
        }
        file.read_exact_at(&mut header, 0)?;
        let kind = u16_at(&header, 16);
        if &header[..7] != b"\x7fELF\x02\x01\x01"
            || !matches!(kind, 2 | 3)
            || u16_at(&header, 18) != 62
            || u32_at(&header, 20) != 1
            || u16_at(&header, 52) != 64
            || u16_at(&header, 54) != 56
        {
            return Err(invalid());
        }
        let offset = u64_at(&header, 32);
        let count = u16_at(&header, 56) as u64;
        if count == 0
            || count > 256
            || offset < 64
            || offset
                .checked_add(count * 56)
                .is_none_or(|end| end > length)
        {
            return Err(invalid());
        }
        let mut segments = vec![];
        let mut build_id = None;
        let mut note_total = 0usize;
        for index in 0..count {
            let mut raw = [0u8; 56];
            file.read_exact_at(&mut raw, offset + index * 56)?;
            let segment = Segment {
                kind: u32_at(&raw, 0),
                flags: u32_at(&raw, 4),
                offset: u64_at(&raw, 8),
                address: u64_at(&raw, 16),
                bytes: u64_at(&raw, 32),
                memory: u64_at(&raw, 40),
            };
            if segment
                .offset
                .checked_add(segment.bytes)
                .is_none_or(|end| end > length)
                || segment.address.checked_add(segment.memory).is_none()
                || (segment.kind == 1 && segment.memory < segment.bytes)
            {
                return Err(invalid());
            }
            if segment.kind == 4 {
                let size = usize::try_from(segment.bytes).map_err(|_| invalid())?;
                note_total = note_total.checked_add(size).ok_or_else(invalid)?;
                if note_total > MAX_NOTE {
                    return Err(invalid());
                }
                let mut bytes = vec![0; size];
                file.read_exact_at(&mut bytes, segment.offset)?;
                if let Some(id) = notes(&bytes)? {
                    if build_id.as_ref().is_some_and(|previous| previous != &id) {
                        return Err(invalid());
                    }
                    build_id = Some(id);
                }
            }
            segments.push(segment);
        }
        if !segments
            .iter()
            .any(|segment| segment.kind == 1 && segment.flags & 5 == 5)
        {
            return Err(invalid());
        }
        Ok(Self {
            kind,
            segments,
            build_id: build_id.ok_or(Error::Refused("GNU build ID missing"))?,
        })
    }

    pub(super) fn bias(&self, address: u64, file_offset: u64) -> Result<u64> {
        let mut found = None;
        for segment in &self.segments {
            if segment.kind == 1
                && segment.flags & 5 == 5
                && file_offset >= segment.offset
                && file_offset < segment.offset + segment.bytes
            {
                let virtual_address = segment
                    .address
                    .checked_add(file_offset - segment.offset)
                    .ok_or_else(invalid)?;
                let bias = address.checked_sub(virtual_address).ok_or_else(invalid)?;
                if found.is_some_and(|previous| previous != bias) {
                    return Err(invalid());
                }
                found = Some(bias);
            }
        }
        found.ok_or(Error::Refused(
            "resolved symbol is outside ELF executable segments",
        ))
    }
}
