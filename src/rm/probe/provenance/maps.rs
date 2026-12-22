use crate::rm::probe::{Error, Result};
use serde::Serialize;

#[derive(Clone, Serialize)]
pub(super) struct Mapping {
    pub start: u64,
    pub end: u64,
    pub offset: u64,
    pub major: u64,
    pub minor: u64,
    pub inode: u64,
    pub readable: bool,
    pub writable: bool,
    pub executable: bool,
    pub deleted: bool,
}

pub(super) fn parse(text: &str) -> Result<Vec<Mapping>> {
    fn invalid() -> Error {
        Error::Refused("invalid or oversized process maps")
    }
    fn hex(value: &str) -> Result<u64> {
        u64::from_str_radix(value, 16).map_err(|_| invalid())
    }
    if text.len() > 4 * 1024 * 1024 {
        return Err(invalid());
    }
    let mut result = vec![];
    for line in text.lines() {
        if result.len() >= 16384 {
            return Err(invalid());
        }
        let mut fields = line.split_whitespace();
        let (start, end) = fields
            .next()
            .and_then(|field| field.split_once('-'))
            .ok_or_else(invalid)?;
        let perms = fields.next().ok_or_else(invalid)?.as_bytes();
        let offset = hex(fields.next().ok_or_else(invalid)?)?;
        let (major, minor) = fields
            .next()
            .and_then(|field| field.split_once(':'))
            .ok_or_else(invalid)?;
        let inode = fields
            .next()
            .ok_or_else(invalid)?
            .parse()
            .map_err(|_| invalid())?;
        let start = hex(start)?;
        let end = hex(end)?;
        if start >= end
            || perms.len() != 4
            || !b"r-".contains(&perms[0])
            || !b"w-".contains(&perms[1])
            || !b"x-".contains(&perms[2])
            || !b"ps".contains(&perms[3])
            || offset.checked_add(end - start).is_none()
        {
            return Err(invalid());
        }
        result.push(Mapping {
            start,
            end,
            offset,
            major: hex(major)?,
            minor: hex(minor)?,
            inode,
            readable: perms[0] == b'r',
            writable: perms[1] == b'w',
            executable: perms[2] == b'x',
            deleted: line.ends_with(" (deleted)"),
        });
    }
    result.sort_by_key(|entry| entry.start);
    if result.windows(2).any(|pair| pair[0].end > pair[1].start) {
        return Err(invalid());
    }
    Ok(result)
}
