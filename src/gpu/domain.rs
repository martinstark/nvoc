//! Domain layer for GPU operations and business logic
//!
//! This module provides high-level abstractions over raw NVML operations,
//! handling unit conversions, business logic, and domain-specific calculations.
//! It keeps the NVML wrapper purely focused on API bindings.

use crate::constants::hardware;
use crate::nvml::{self, NvmlDevice, Result};

/// A known clock offset does not imply a known voltage rail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Offsets {
    pub frequency_khz: i32,
    pub msvdd_request_uv: Option<i32>,
}

/// What `info` shows of the XBAR or SYS domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Configured {
    pub offsets: Offsets,
    /// The frequency offsets a write accepts, from the same query.
    pub range_mhz: Option<(i32, i32)>,
    /// The voltage offsets a write accepts. None if it refuses them on this card.
    pub msvdd_range_mv: Option<(i32, i32)>,
}

/// Power information for a GPU device
#[derive(Debug, Clone)]
pub struct PowerInfo {
    /// Current power limit in watts
    pub limit_watts: u32,
    /// Default (100%) power limit in watts
    pub default_watts: u32,
    /// Minimum allowed power limit in watts
    pub min_watts: u32,
    /// Maximum allowed power limit in watts
    pub max_watts: u32,
}

impl PowerInfo {
    /// Get current power limit as percentage of default
    pub fn current_percentage(&self) -> u32 {
        (self.limit_watts as f32 / self.default_watts as f32 * 100.0) as u32
    }

    /// Calculate watts from percentage of default
    pub fn calculate_watts_from_percentage(&self, percentage: u32) -> u32 {
        (self.default_watts as f32 * percentage as f32 / 100.0) as u32
    }

    /// Get the effective watts that would be set (clamped to hardware limits)
    pub fn effective_watts_from_percentage(&self, percentage: u32) -> u32 {
        let target_watts = self.calculate_watts_from_percentage(percentage);
        target_watts.max(self.min_watts).min(self.max_watts)
    }
}

/// Get comprehensive power information for a device
pub fn get_power_info(device: NvmlDevice) -> Result<PowerInfo> {
    let limit_watts = mw_to_w(nvml::device_get_power_limit(device)?);
    let default_watts = mw_to_w(nvml::device_get_power_default_limit(device)?);
    let (min_mw, max_mw) = nvml::device_get_power_limit_constraints(device)?;

    Ok(PowerInfo {
        limit_watts,
        default_watts,
        min_watts: mw_to_w(min_mw),
        max_watts: mw_to_w(max_mw),
    })
}

/// Get current power usage in watts
pub fn get_power_usage_watts(device: NvmlDevice) -> Result<u32> {
    let power_mw = nvml::device_get_power_usage(device)?;
    Ok(mw_to_w(power_mw))
}

/// Reset power limit to default and return it in watts
pub fn reset_power_limit(device: NvmlDevice) -> Result<u32> {
    let default_mw = nvml::device_get_power_default_limit(device)?;
    nvml::device_set_power_limit(device, default_mw)?;
    Ok(mw_to_w(default_mw))
}

/// kHz to MHz or uV to mV, for display.
pub fn kilo(value: impl Into<i64>) -> f64 {
    value.into() as f64 / 1000.0
}

#[inline]
pub fn mw_to_w(milliwatts: u32) -> u32 {
    milliwatts / hardware::MILLIWATTS_TO_WATTS
}

#[inline]
pub fn w_to_mw(watts: u32) -> u32 {
    watts * hardware::MILLIWATTS_TO_WATTS
}
