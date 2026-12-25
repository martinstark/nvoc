//! Evidence for the private V/F curve SET in the installed NVIDIA library.
//! The file is read as data and never loaded. A match shows that NVIDIA's own code
//! uses this command, size and entry layout. It does not show that the driver accepts it.
use super::*;

const SONAME: &str = "libnvidia-api.so.1";
const MAX_FILE: u64 = 32 * 1024 * 1024;

// x86-64. The dispatcher passes the payload size and command to RM.
const DISPATCH: &[u8] = &[
    0x41, 0xb9, 0x14, 0x10, 0, 0, 0x4c, 0x8d, 0x45, 0x10, 0xb9, 0x2d, 0xd0, 0x80, 0x20,
];
const COMMAND: &[u8] = &[0x41, 0xc7, 0x44, 0x24, 0x08, 0x2d, 0xd0, 0x80, 0x20];
// The public wrapper around the command store. Its payload starts 0x10 into the buffer.
const BEFORE: usize = 0x200;
const AFTER: usize = 0x100;
const WRAPPER: [&[u8]; 7] = [
    &[0x41, 0x0f, 0x11, 0x44, 0x24, 0x14], // caller's mask to payload +4
    &[0x41, 0x0f, 0x11, 0x4c, 0x24, 0x24],
    &[0x49, 0x8d, 0x4c, 0x24, 0x34], // first entry at payload +0x24
    &[0x81, 0xfb, 0xff, 0, 0, 0],    // 255 points
    COMMAND,
    &[0x80, 0xfa, 0x07], // highest supported point type
    &[0x88, 0x11, 0xc6, 0x41, 0x04, 0, 0x44, 0x89, 0x41, 0x08], // type, mode 0, i32 at +8
];

pub(in crate::rm::probe) fn check(driver: &str) -> Result<()> {
    let module = fs::read_to_string("/sys/module/nvidia/version")?;
    if driver.is_empty() || module.trim() != driver {
        return Err(Error::Refused(
            "reported driver and loaded NVIDIA module must match for curve SET",
        ));
    }
    let path = installed::find(SONAME)?.ok_or(Error::Refused(
        "libnvidia-api.so.1 is not installed, it is needed to check curve SET",
    ))?;
    inspect(Path::new("/"), &path, 0, driver)
}

fn inspect(root: &Path, path: &Path, uid: u32, driver: &str) -> Result<()> {
    let target = installed::Target::resolve(root, path, uid, "NVAPI")?;
    let (file, tag, elf) = open_object(&target.path)?;
    target.check(&tag)?;
    if tag.bytes > MAX_FILE {
        return Err(Error::Refused("installed NVAPI library is too large"));
    }
    let mut bytes = vec![0; tag.bytes as usize];
    file.read_exact_at(&mut bytes, 0)?;
    if FileTag::read(&file.metadata()?)? != tag {
        return Err(Error::Refused(
            "installed NVAPI library changed while reading",
        ));
    }
    if positions(&bytes, format!("\0{driver}\0").as_bytes())
        .next()
        .is_none()
    {
        return Err(Error::Refused(
            "installed NVAPI library does not belong to the loaded driver",
        ));
    }
    let mut code = elf
        .segments
        .iter()
        .filter(|s| s.kind == 1 && s.flags & 1 != 0);
    let recognized = match (code.next(), code.next()) {
        (Some(s), None) if s.flags & 2 == 0 => {
            recognized(&bytes[s.offset as usize..(s.offset + s.bytes) as usize])
        }
        _ => None,
    };
    recognized.ok_or(Error::Refused(
        "unrecognized NVAPI curve SET implementation",
    ))
}

fn positions<'a>(bytes: &'a [u8], pattern: &'a [u8]) -> impl Iterator<Item = usize> + 'a {
    bytes
        .windows(pattern.len())
        .enumerate()
        .filter(move |(_, window)| *window == pattern)
        .map(|(at, _)| at)
}

fn only(bytes: &[u8], pattern: &[u8]) -> Option<usize> {
    let mut found = positions(bytes, pattern);
    found.next().filter(|_| found.next().is_none())
}

fn recognized(code: &[u8]) -> Option<()> {
    only(code, DISPATCH)?;
    let command = only(code, COMMAND)?;
    let window = &code[command.saturating_sub(BEFORE)..code.len().min(command + AFTER)];
    let mut end = 0;
    for pattern in WRAPPER {
        let at = only(window, pattern)?;
        if at < end {
            return None;
        }
        end = at + pattern.len();
    }
    Some(())
}

#[cfg(test)]
mod tests;
