//! Evidence for the private clock SET in the verified x86-64 NVML image.
//! Recognize the linked read/modify/write sequence, not a particular build.
//! See docs/rm-xbar-direct.md for the scope of this check.
use super::*;

const SETTER: &str = "nvmlDeviceSetClockOffsets";
const MAX_CODE: u64 = 32 * 1024 * 1024;

fn matching_driver(path: &Path, driver: &str, module: &str) -> bool {
    !driver.is_empty()
        && module.trim() == driver
        && path
            .file_name()
            .and_then(|s| s.to_str())
            .and_then(|s| s.strip_prefix("libnvidia-ml.so."))
            == Some(driver)
}

impl VerifiedLibrary {
    pub(in crate::rm::probe) fn clock_abi(&self, driver: &str) -> Result<()> {
        self.verify()?;
        let module = fs::read_to_string("/sys/module/nvidia/version")?;
        if !matching_driver(&self.path, driver, &module) {
            return Err(Error::Refused(
                "NVML, reported driver and loaded NVIDIA module must match for XBAR SET",
            ));
        }
        let symbol = self
            .symbols
            .get(SETTER)
            .ok_or(Error::Refused("verified setter unavailable"))?;
        let file = self.file.as_ref().ok_or(Error::Refused("NVML closed"))?;
        let segment = self
            .elf
            .segments
            .iter()
            .find(|s| {
                s.kind == 1
                    && s.flags & 7 == 5
                    && s.bytes <= MAX_CODE
                    && symbol
                        .file_offset
                        .checked_sub(s.offset)
                        .is_some_and(|off| off < s.bytes)
            })
            .ok_or(Error::Refused(
                "missing bounded executable NVML setter segment",
            ))?;
        let start = symbol
            .address
            .checked_sub(symbol.file_offset - segment.offset)
            .ok_or(Error::Refused("invalid NVML load address"))?;
        if start < symbol.mapping.start
            || symbol
                .mapping
                .end
                .checked_sub(start)
                .is_none_or(|n| n < segment.bytes)
        {
            return Err(Error::Refused("NVML setter segment is not fully mapped"));
        }
        let mut code = vec![0; segment.bytes as usize];
        file.read_exact_at(&mut code, segment.offset)?;
        let mut loaded = vec![0; code.len()];
        File::open("/proc/self/mem")?.read_exact_at(&mut loaded, start)?;
        if loaded != code {
            return Err(Error::Refused(
                "loaded NVML code differs from retained file",
            ));
        }
        if !recognized(&code) {
            return Err(Error::Refused(
                "unrecognized NVML full-group clock SET implementation",
            ));
        }
        self.verify()
    }
}

// System V x86-64. The fourth argument (ecx) is the RM command, the fifth
// (r8) the group buffer and the sixth (r9d) its length. Match instructions
// around variable stack locations and resolve relative call destinations.
const GROUP: &[u8] = &[0x4c, 0x8d, 0xbd]; // lea disp32(%rbp),%r15
const INFO: &[u8] = &[0x41, 0xb9, 0x30, 0x30, 0, 0, 0x4c, 0x8d, 0x85];
const GET: &[u8] = &[0x8b, 0x85]; // mov mask(%rbp),%eax
const DISPATCH: &[u8] = &[
    0x55, 0x48, 0x89, 0xe5, 0x41, 0x57, 0x45, 0x89, 0xcf, 0x41, 0x56, 0x4d, 0x89, 0xc6, 0x41, 0x55,
    0x41, 0x89, 0xcd,
];
const FORWARD: &[u8] = &[
    0x45, 0x89, 0xf8, 0x4c, 0x89, 0xf1, 0x44, 0x89, 0xea, 0x44, 0x89, 0xe6, 0xff, 0x50, 0x20,
];

struct Site<'a> {
    code: &'a [u8],
    at: usize,
}

impl<'a> Site<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let bytes = self.code.get(self.at..self.at.checked_add(n)?)?;
        self.at += n;
        Some(bytes)
    }

    fn expect(&mut self, bytes: &[u8]) -> Option<()> {
        (self.take(bytes.len())? == bytes).then_some(())
    }

    fn word(&mut self) -> Option<i32> {
        Some(i32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    fn relative(&mut self) -> Option<usize> {
        let distance = self.word()?;
        self.at
            .checked_add_signed(distance as isize)
            .filter(|&p| p < self.code.len())
    }

    // Bound each search relative to the resolved call target.
    fn seek(&mut self, pattern: &[u8], limit: usize) -> Option<()> {
        let area = self.code.get(self.at..self.code.len().min(limit))?;
        self.at += area.windows(pattern.len()).position(|w| w == pattern)?;
        self.expect(pattern)
    }
}

fn recognized(code: &[u8]) -> bool {
    code.windows(GROUP.len())
        .enumerate()
        .any(|(at, w)| w == GROUP && sequence(Site { code, at }).is_some())
}

fn sequence(mut site: Site<'_>) -> Option<()> {
    // Pass the same stack buffer to the GET helper and the SET dispatcher.
    let caller = site.at;
    site.expect(GROUP)?;
    let group = site.word()?;
    site.expect(&[0x48, 0x8d, 0x95])?;
    let handle = site.word()?;
    if group > -0x83c || handle != group.checked_sub(8)? {
        return None;
    }
    site.expect(&[0x4c, 0x89, 0xee, 0x48, 0x89, 0xdf, 0x4c, 0x89, 0xf9, 0xe8])?;
    let helper = site.relative()?;
    site.expect(&[0x41, 0x89, 0xc4, 0x85, 0xc0, 0x0f, 0x85])?;
    let failed = site.relative()?;
    site.expect(&[0x45, 0x85, 0xf6, 0x0f, 0x94, 0xc0, 0x38, 0x85])?;
    if site.word()? != group + 13 {
        return None;
    }
    site.expect(&[0x74])?;
    let skip = site.take(1)?[0] as i8;
    let unchanged = site.at.checked_add_signed(skip as isize)?;
    site.expect(&[0x48, 0x83, 0xec, 0x08, 0x48, 0x8b, 0x7b, 0x10, 0xb9])?;
    site.expect(&crate::rm::held::setter::SET_CONTROL.to_le_bytes())?;
    site.expect(&[0x4d, 0x89, 0xf8, 0x88, 0x85])?;
    if site.word()? != group + 13 {
        return None;
    }
    site.expect(&[0x48, 0x8d, 0x05])?;
    site.word()?; // RIP-relative driver globals
    site.expect(&[
        0x41, 0xb9, 0x3c, 0x08, 0, 0, 0x41, 0xbc, 0xe7, 3, 0, 0, 0x8b, 0x95,
    ])?;
    if site.word()? != handle {
        return None;
    }
    site.expect(&[0x8b, 0xb0, 0x8c, 0, 0, 0, 0x6a, 0, 0xe8])?;
    let dispatch = site.relative()?;
    if failed < site.at || unchanged < site.at || unchanged >= site.code.len() {
        return None;
    }

    // GET_INFO fills the mask copied into GET_CONTROL. Both must dispatch
    // through the same function as SET, with the reviewed payload sizes.
    let caller_range = caller..site.at;
    if caller_range.contains(&helper) || caller_range.contains(&dispatch) || helper == dispatch {
        return None;
    }
    site.at = helper;
    site.expect(&[0x55, 0x48, 0x89, 0xe5, 0x41, 0x57, 0x41, 0x56])?;
    site.seek(&[0x49, 0x89, 0xce], helper + 256)?; // save rcx in r14
    site.seek(INFO, helper + 512)?;
    let info = site.word()?;
    if info > -0x3030 {
        return None;
    }
    site.expect(&[
        0xb9, 0x19, 0x90, 0x80, 0x20, 0x41, 0x8b, 0xb7, 0x8c, 0, 0, 0, 0x6a, 0, 0x8b, 0x13, 0xe8,
    ])?;
    if site.relative()? != dispatch {
        return None;
    }
    site.seek(GET, helper + 768)?;
    if site.word()? != info.checked_add(4)? {
        return None;
    }
    site.expect(&[
        0x48, 0x83, 0xec, 0x08, 0xb9, 0x1b, 0x90, 0x80, 0x20, 0x41, 0xb9, 0x3c, 0x08, 0, 0, 0x4d,
        0x89, 0xf0, 0x41, 0xbc, 0xe7, 3, 0, 0, 0x41, 0x89, 0x46, 4, 0x41, 0x8b, 0xb7, 0x8c, 0, 0,
        0, 0x6a, 0, 0x49, 0x8b, 0x7d, 0x10, 0x8b, 0x13, 0xe8,
    ])?;
    if site.relative()? != dispatch {
        return None;
    }
    if (helper..site.at).contains(&dispatch) || (helper..site.at).contains(&caller) {
        return None;
    }
    site.at = dispatch;
    site.expect(DISPATCH)?;
    site.seek(FORWARD, dispatch + 256)?;
    (!(dispatch..site.at).contains(&caller) && !(dispatch..site.at).contains(&helper)).then_some(())
}

#[test]
#[ignore = "read-only offline inspection of an unpacked NVML file, never loads code"]
fn offline_nvml_clock_abi() {
    let path = std::env::var_os("NVOC_TEST_NVML_ELF").unwrap();
    let file = File::open(path).unwrap();
    let elf = elf::Elf::read(&file, file.metadata().unwrap().len()).unwrap();
    let segment = elf
        .segments
        .iter()
        .find(|s| s.kind == 1 && s.flags & 7 == 5 && s.bytes <= MAX_CODE)
        .unwrap();
    let mut code = vec![0; segment.bytes as usize];
    file.read_exact_at(&mut code, segment.offset).unwrap();
    let expected = std::env::var("NVOC_TEST_EXPECT_ABI")
        .unwrap_or_else(|_| "true".into())
        .parse::<bool>()
        .unwrap();
    assert_eq!(recognized(&code), expected);
}

#[test]
fn driver_consistency_is_relative_to_the_host() {
    for version in ["610.57.04", "999.42"] {
        let path = PathBuf::from(format!("/usr/lib/libnvidia-ml.so.{version}"));
        assert!(matching_driver(&path, version, &format!("{version}\n")));
        assert!(!matching_driver(&path, version, "888.11"));
        assert!(!matching_driver(&path, "888.11", "888.11"));
    }
}

#[cfg(test)]
mod tests;
