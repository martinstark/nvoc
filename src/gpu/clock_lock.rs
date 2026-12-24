//! The clock lock nvoc last applied
//!
//! NVML cannot read locked clocks back, so info shows what nvoc recorded. Another tool or a
//! driver reload can make the record wrong.

use crate::gpu::control::Gpu;
use crate::json;
use crate::nvml::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClockLock {
    Locked { min: u32, max: u32 },
    Unlocked,
}

impl ClockLock {
    pub fn render_json(self) -> String {
        let (state, min, max) = match self {
            Self::Locked { min, max } => ("locked", Some(min), Some(max)),
            Self::Unlocked => ("unlocked", None, None),
        };
        format!(
            "{{\"source\":\"last_applied\",\"state\":\"{state}\",\"min_mhz\":{},\"max_mhz\":{}}}",
            json::opt_num(min),
            json::opt_num(max)
        )
    }
}

/// `None` if nothing trustworthy is recorded.
pub fn last_applied(uuid: &str) -> Option<ClockLock> {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    return crate::rm::ClockRecord::read(uuid);
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    {
        let _ = uuid;
        None
    }
}

/// Run `set`, which applies `clocks`, and record them if it succeeds. The caller holds the
/// GPU lock. The old record goes first, so a crash or failure normally leaves none instead of
/// a wrong one. If it cannot be deleted, it stays until a later write succeeds. A problem with
/// the record only warns.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub fn recorded<D: Gpu>(
    device: D,
    clocks: ClockLock,
    set: impl FnOnce() -> Result<()>,
) -> Result<()> {
    use std::io::Write;

    let record = device
        .uuid()
        .map_err(|_| crate::rm::StateError::Invalid("GPU UUID unavailable"))
        .and_then(|uuid| device.clock_record(&uuid));
    let (record, mut problem) = match record {
        Ok(record) => {
            let problem = record.remove().err();
            (Some(record), problem)
        }
        Err(e) => (None, Some(e)),
    };
    let result = set();
    if let (Some(record), Ok(())) = (&record, &result) {
        problem = record.write(clocks).err();
    }
    if let Some(e) = problem {
        // Unlike eprintln, this cannot panic and stop the settings that follow.
        let _ = writeln!(
            std::io::stderr(),
            "warning[clock record]: {e}, info may show an old clock lock or none"
        );
    }
    result
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
pub fn recorded<D: Gpu>(_: D, _: ClockLock, set: impl FnOnce() -> Result<()>) -> Result<()> {
    set()
}
