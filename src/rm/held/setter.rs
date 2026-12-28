//! Private layout source: LACT 5deeab4, driver.rs; attribution: src/rm/NOTICE.

use super::*;
pub(in crate::rm) mod curve;
pub(in crate::rm) mod live;
pub(in crate::rm) const SET_CONTROL: u32 = 0x2080_d01c;
const CONTROL_SIZE: usize = 0x83c;
#[cfg(test)]
mod tests;
