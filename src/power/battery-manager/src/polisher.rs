// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::fpower;
use log::{debug, info, warn};
use std::collections::VecDeque;

/// Polisher goes through the following stages of battery info processing to obtain better battery
//  level, level status, time to full estimation and so on.
///
/// Data flow:
///                             Raw Battery Info
///                                  |
///                                  V
///                               Filters
///                                  |
///                                  V
///             Optional Initial Scaler: offset - 100% => 0-100%
///                                  |
///             +--------------------+--------------------+
///             |                                         |
///             V                                         |
///      Battery Spoofing                                 |
///             |                                         |
///             V                                         |
///       Rate Limiter                                    |
///             |                                         |
///             V                                         |
///      Output Rounding                                  |
///             |                                         |
///             V                                         V
///        Full Latch                       Time-to-Full (TTF) Calculation
///             |                                         |
///             +--------------------+--------------------+
///                                  |
///                                  V
///                        Polished Battery Info
///
/// All stages before Output Rounding work on fractional levels, and the internal state (rate
/// limiter, curve splicing) is kept fractional. Only the level handed to clients is rounded.

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TimeEstimatorError {
    InvalidRange,
    MissingCurrent,
    NonPositiveCurrent,
    MissingConfig,
}

struct InitialScaler;

impl InitialScaler {
    /// Rescales the raw battery level so that `offset`% maps to 0% while 100% stays 100%, hiding
    /// the capacity below the shutdown offset from the UI.
    ///
    /// When an offset is configured (`0 < offset < 100`), the rescaled level is rounded up so that
    /// the UI never shows 0% while the battery is still above the shutdown offset. When no offset
    /// is configured (`offset <= 0`), the level passes through unchanged and is not rounded here:
    /// a fuel gauge reporting fractional percentages (e.g. 0.88%) must be able to reach 0% once it
    /// drops below 0.5%, so that the final rounding in `Polisher::polish_info` reports a critical
    /// battery before hardware cutoff.
    fn scale_level_with_offset(level: f32, offset: f32) -> f32 {
        if level >= 100.0 {
            return 100.0;
        }
        if offset <= 0.0 || offset >= 100.0 {
            return level.max(0.0);
        }
        if level >= offset {
            let scaled = (level - offset) * 100.0 / (100.0 - offset);
            return scaled.ceil();
        } else {
            return 0.0;
        }
    }
}

// Size of lookup table from 0% to 99%.
const LOOKUP_TABLE_SIZE: usize = 100;

struct ChargeTimeEstimator {
    baseline_duration_lookup: [i32; LOOKUP_TABLE_SIZE],
    // If true, use actual capacity to calculate time to full.
    // If false, use design capacity to calculate time to full.
    use_actual_capacity: bool,
    actual_capacity_uah: Option<i32>,
    config: crate::BatteryManagerConfig,

    // Average current tracking
    current_tier: Option<usize>,
    tier_accumulated_current_ua_ms: i64,
    tier_accumulated_time_ms: i64,
    last_update_timestamp_ns: Option<i64>,
}

impl ChargeTimeEstimator {
    // TODO(https://fxbug.dev/442619993): evaluate the use of actual capacity instead.
    fn get_delta_cc_uah(&self) -> Result<i64, TimeEstimatorError> {
        if self.use_actual_capacity {
            if let Some(cap) = self.actual_capacity_uah {
                return Ok(cap as i64 / 100);
            }
        }
        let design_cap =
            self.config.design_capacity_uah.ok_or(TimeEstimatorError::MissingConfig)?;
        Ok(design_cap / 100)
    }

    fn get_reference_current_ua(
        &self,
        level_percent: f32,
        temperature_mc: Option<i32>,
    ) -> Result<i32, TimeEstimatorError> {
        let limits =
            self.config.ttf_charge_temp_limits.as_ref().ok_or(TimeEstimatorError::MissingConfig)?;
        let thresholds =
            self.config.ttf_tier_thresholds.as_ref().ok_or(TimeEstimatorError::MissingConfig)?;
        let limits_matrix =
            self.config.chg_cc_limits_ua.as_ref().ok_or(TimeEstimatorError::MissingConfig)?;

        let temp_mc = temperature_mc.unwrap_or(25_000);

        let row_idx = limits
            .iter()
            .skip(1)
            .position(|&limit| temp_mc < limit)
            .unwrap_or_else(|| limits_matrix.len().saturating_sub(1));

        let col_idx = thresholds
            .iter()
            .skip(1)
            .position(|&threshold| level_percent < threshold)
            .unwrap_or_else(|| thresholds.len().saturating_sub(1));

        if let Some(row) = limits_matrix.get(row_idx) {
            if let Some(&val) = row.get(col_idx) {
                return Ok(val);
            }
        }

        Err(TimeEstimatorError::MissingConfig)
    }

    #[cfg(test)]
    pub fn get_static_reference_current_ua(
        level_percent: f32,
        temperature_mc: Option<i32>,
    ) -> Result<i32, TimeEstimatorError> {
        Self::new(false).get_reference_current_ua(level_percent, temperature_mc)
    }

    fn new_with_config(
        use_actual_capacity: bool,
        config: crate::BatteryManagerConfig,
    ) -> ChargeTimeEstimator {
        let mut table = [0i32; LOOKUP_TABLE_SIZE];
        let mut percent_start = 0;
        if let Some(ref steps) = config.percent_charge_duration {
            for step in steps {
                let end = step.soc_threshold.min((LOOKUP_TABLE_SIZE - 1).try_into().unwrap());
                for percent in percent_start..=end {
                    table[percent as usize] = step.duration_sec;
                }

                percent_start = end + 1;
                if percent_start >= LOOKUP_TABLE_SIZE as u32 {
                    break;
                }
            }
        }

        ChargeTimeEstimator {
            baseline_duration_lookup: table,
            use_actual_capacity,
            actual_capacity_uah: None,
            config,
            current_tier: None,
            tier_accumulated_current_ua_ms: 0,
            tier_accumulated_time_ms: 0,
            last_update_timestamp_ns: None,
        }
    }

    #[cfg(test)]
    fn new(use_actual_capacity: bool) -> ChargeTimeEstimator {
        Self::new_with_config(use_actual_capacity, crate::BatteryManagerConfig::default_for_test())
    }

    fn set_actual_capacity(&mut self, actual_capacity_uah: Option<i32>) {
        self.actual_capacity_uah = actual_capacity_uah;
    }

    fn get_tier_index(&self, level_percent: f32) -> Result<usize, TimeEstimatorError> {
        let thresholds =
            self.config.ttf_tier_thresholds.as_ref().ok_or(TimeEstimatorError::MissingConfig)?;
        if thresholds.len() > 1 {
            Ok(thresholds[1..].partition_point(|&threshold| threshold <= level_percent))
        } else {
            Ok(0)
        }
    }

    fn update_average_current(
        &mut self,
        level: f32,
        actual_current_ua: Option<i32>,
        timestamp_ns: Option<i64>,
        charge_status: Option<fpower::ChargeStatus>,
    ) -> Option<i32> {
        let timestamp_ns = timestamp_ns?;
        let tier_idx = self.get_tier_index(level).ok()?;

        if self.current_tier != Some(tier_idx) {
            self.current_tier = Some(tier_idx);
            self.tier_accumulated_current_ua_ms = 0;
            self.tier_accumulated_time_ms = 0;
        }

        if charge_status == Some(fpower::ChargeStatus::Charging) {
            if let Some(last_ts) = self.last_update_timestamp_ns {
                let dt_ns = timestamp_ns - last_ts;
                if dt_ns > 0 {
                    if let Some(current) = actual_current_ua {
                        let dt_ms =
                            std::time::Duration::from_nanos(dt_ns as u64).as_millis() as i64;
                        self.tier_accumulated_time_ms += dt_ms;
                        let ms_current = current as i64 * dt_ms;
                        self.tier_accumulated_current_ua_ms += ms_current;
                    }
                }
            }
            self.last_update_timestamp_ns = Some(timestamp_ns);
        } else {
            self.last_update_timestamp_ns = None;
        }

        let sixty_secs_ms = std::time::Duration::from_secs(60).as_millis() as i64;
        if self.tier_accumulated_time_ms >= sixty_secs_ms {
            let time_ms = self.tier_accumulated_time_ms;
            if time_ms > 0 {
                let avg = (self.tier_accumulated_current_ua_ms / time_ms) as i32;
                return Some(avg);
            }
        }

        None
    }

    fn reset_average_current(&mut self) {
        self.current_tier = None;
        self.tier_accumulated_current_ua_ms = 0;
        self.tier_accumulated_time_ms = 0;
        self.last_update_timestamp_ns = None;
    }

    // Calculate the implied reference current (uA) for a given SOC level.
    fn get_implied_ref_current_ua(&self, level: u32) -> Result<i32, TimeEstimatorError> {
        let base_elap = self.get_level_duration(level)?;
        if base_elap == 0 {
            return Ok(0);
        }

        let delta_cc = self.get_delta_cc_uah()?;
        Ok(((delta_cc * 3600) / (base_elap as i64)) as i32)
    }

    /// Calculates the time to full for the range [from_soc, to_soc].
    fn time_to_full(
        &self,
        from_soc: f32,
        to_soc: f32,
        actual_current_ua: Option<i32>,
        temperature_mc: Option<i32>,
    ) -> Result<zx::BootDuration, TimeEstimatorError> {
        if to_soc > 100.0 || to_soc < from_soc {
            return Err(TimeEstimatorError::InvalidRange);
        }
        if to_soc == from_soc {
            return Ok(zx::Duration::from_seconds(0));
        }

        // If both from_soc and to_soc fall within the same integer percentage (e.g. 99.2 to 99.8)
        if from_soc.floor() == to_soc.floor() {
            let ratio = self.ttf_current_ratio(actual_current_ua, from_soc, temperature_mc)?;
            let elap = self.ttf_elap_estimate_step(from_soc.floor() as u32, ratio)?;
            let estimate_s = elap * (to_soc - from_soc);
            return Ok(zx::Duration::from_seconds(estimate_s as i64));
        }

        let mut estimate_s = 0.0_f32;

        // FIRST: fraction part of from_soc if any
        let from_soc_int = from_soc.floor() as u32;
        let from_soc_frac = from_soc.fract();
        let mut i = from_soc_int;
        if from_soc_frac > 0.0 {
            let ratio = self.ttf_current_ratio(actual_current_ua, from_soc, temperature_mc)?;
            let elap = self.ttf_elap_estimate_step(i, ratio)?;
            estimate_s += elap * (1.0 - from_soc_frac);
            i += 1;
        }

        // accumulate ttf_elap_estimate_step starting from i until end
        let last_int = to_soc.floor() as u32;
        while i < last_int {
            let ratio = self.ttf_current_ratio(actual_current_ua, i as f32, temperature_mc)?;
            let elap = self.ttf_elap_estimate_step(i, ratio)?;
            estimate_s += elap;
            i += 1;
        }

        // LAST: fraction of to_soc if any
        let to_soc_frac = to_soc.fract();
        if to_soc_frac > 0.0 {
            let ratio = self.ttf_current_ratio(actual_current_ua, to_soc, temperature_mc)?;
            let elap = self.ttf_elap_estimate_step(last_int, ratio)?;
            estimate_s += elap * to_soc_frac;
        }

        debug!("actual_current: {:?}, estimate_s: {:?}", actual_current_ua, estimate_s);
        Ok(zx::Duration::from_seconds(estimate_s as i64))
    }

    // Predict the time in seconds needed to charge by 1% according to the lookup table.
    fn get_level_duration(&self, level: u32) -> Result<i32, TimeEstimatorError> {
        let level = level as usize;
        if level >= LOOKUP_TABLE_SIZE {
            return Err(TimeEstimatorError::InvalidRange);
        }
        if self.config.percent_charge_duration.is_none() {
            return Err(TimeEstimatorError::MissingConfig);
        }
        Ok(self.baseline_duration_lookup[level])
    }

    /// Calculates the power ratio used to scale time-to-full estimations.
    ///
    /// # Errors
    /// Returns `MissingCurrent` if `actual_current_ua` is `None`.
    /// Returns `NonPositiveCurrent` if `actual_current_ua <= 0`.
    fn ttf_current_ratio(
        &self,
        actual_current_ua: Option<i32>,
        level_percent: f32,
        temperature_mc: Option<i32>,
    ) -> Result<f32, TimeEstimatorError> {
        let actual_current = actual_current_ua.ok_or(TimeEstimatorError::MissingCurrent)?;

        if actual_current <= 0 {
            return Err(TimeEstimatorError::NonPositiveCurrent);
        }

        let level_int = level_percent.floor() as u32;

        // Calculate ref_cc_ua (Implied Reference Current)
        let ref_cc_ua = self.get_implied_ref_current_ua(level_int)?;
        if ref_cc_ua <= 0 {
            return Ok(1.0);
        }

        // Get cc_max_ua (Maximum Allowed Current)
        let cc_max_ua = self.get_reference_current_ua(level_percent, temperature_mc)?;

        // Determine equiv_icl_ua (Effective Expected Current)
        // TODO(https://fxbug.dev/442619993): Consider fast charging which could be higher than cc_max_ua.
        let equiv_icl_ua = actual_current.min(cc_max_ua);
        if equiv_icl_ua <= 0 {
            return Err(TimeEstimatorError::NonPositiveCurrent);
        }

        // Calculate ratio
        if equiv_icl_ua < ref_cc_ua { Ok(ref_cc_ua as f32 / equiv_icl_ua as f32) } else { Ok(1.0) }
    }

    /// Calculates the elapsed time to charge a single 1% SOC step.
    fn ttf_elap_estimate_step(&self, level: u32, ratio: f32) -> Result<f32, TimeEstimatorError> {
        let base_elap = self.get_level_duration(level)? as f32;
        Ok(base_elap * ratio)
    }
}

// Determine the LevelStatus
pub(crate) struct LevelChecker;

impl LevelChecker {
    // Used to determine the level_status, after scale_level
    const THRESHOLD_LEVEL_OK: f32 = 80.0;
    const THRESHOLD_LEVEL_WARNING: f32 = 40.0;
    const THRESHOLD_LEVEL_LOW: f32 = 0.0;

    pub(crate) fn determine_level_status(
        level: f32,
        charger_status: Option<fpower::ChargeStatus>,
    ) -> fpower::LevelStatus {
        if level > Self::THRESHOLD_LEVEL_OK {
            return fpower::LevelStatus::Ok;
        } else if level > Self::THRESHOLD_LEVEL_WARNING {
            return fpower::LevelStatus::Warning;
        } else if level > Self::THRESHOLD_LEVEL_LOW {
            return fpower::LevelStatus::Low;
        } else if charger_status == Some(fpower::ChargeStatus::NotCharging)
            || charger_status == Some(fpower::ChargeStatus::Discharging)
        {
            return fpower::LevelStatus::Critical;
        } else if charger_status == Some(fpower::ChargeStatus::Unknown) || charger_status == None {
            return fpower::LevelStatus::Unknown;
        } else {
            return fpower::LevelStatus::Low;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct CurvePoint {
    real: f32,
    ui: f32,
}

impl CurvePoint {
    fn interpolate(p1: &Self, p2: &Self, x: f32) -> f32 {
        let dx = p2.real - p1.real;
        if dx == 0.0 {
            return p1.ui;
        }

        let slope = (p2.ui - p1.ui) / dx;
        p1.ui + slope * (x - p1.real)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PlugTransition {
    PluggedIn,
    Unplugged,
    None,
}

struct CurveMapper {
    current_curve: [CurvePoint; CurveMapper::UICURVE_MAX],
    ssoc_spoof: f32,
}

impl CurveMapper {
    const UICURVE_MAX: usize = 3;

    // SSOC_TRUE: the point below which all "spoofing" is disabled.
    const SSOC_TRUE: f32 = 15.0;
    const SSOC_FULL: f32 = 100.0;
    // This is now the default value of ssoc_delta if not provided by the config.
    const SSOC_DELTA_DEFAULT: f32 = 3.0;

    #[cfg(test)]
    fn default_for_test() -> CurveMapper {
        Self::new_with_spoof(f32::from(crate::config::DEFAULT_FULL_SOC_THRESHOLD_PERCENT))
    }

    fn new_with_spoof(ssoc_spoof: f32) -> CurveMapper {
        CurveMapper { current_curve: Self::chg_curve(ssoc_spoof), ssoc_spoof }
    }

    fn chg_curve(ssoc_spoof: f32) -> [CurvePoint; Self::UICURVE_MAX] {
        [
            CurvePoint { real: Self::SSOC_TRUE, ui: Self::SSOC_TRUE },
            CurvePoint { real: ssoc_spoof, ui: ssoc_spoof },
            CurvePoint { real: Self::SSOC_FULL, ui: Self::SSOC_FULL },
        ]
    }

    fn chg_curve_default(&self) -> [CurvePoint; Self::UICURVE_MAX] {
        Self::chg_curve(self.ssoc_spoof)
    }

    fn discharge_curve_default(&self) -> [CurvePoint; Self::UICURVE_MAX] {
        [
            CurvePoint { real: Self::SSOC_TRUE, ui: Self::SSOC_TRUE },
            CurvePoint { real: self.ssoc_spoof, ui: Self::SSOC_FULL },
            CurvePoint { real: Self::SSOC_FULL, ui: Self::SSOC_FULL },
        ]
    }

    /// Maps the real battery level (scaled real SoC) to the UI level using the current curve.
    ///
    /// # Arguments
    /// * `real` - The real battery level (scaled real SoC) to map.
    fn ssoc_uicurve_map(&self, real: f32) -> f32 {
        // Destructure the array into the three points we know exist
        let [p_left, p_mid, p_right] = self.current_curve;

        if real < p_left.real {
            real
        } else if real < p_mid.real {
            CurvePoint::interpolate(&p_left, &p_mid, real)
        } else if real < p_right.real {
            CurvePoint::interpolate(&p_mid, &p_right, real)
        } else {
            p_right.ui
        }
    }

    /// Sets the midpoint of the curve (index 1).
    ///
    /// This is used to hold the UI at 100% or taper off on disconnect.
    ///
    /// # Arguments
    /// * `curve` - The curve to modify.
    /// * `real` - The real battery level for the midpoint.
    /// * `ui` - The UI battery level for the midpoint.
    fn set_midpoint(curve: &mut [CurvePoint; Self::UICURVE_MAX], real: f32, ui: f32) {
        if real < curve[0].real || real > curve[2].real {
            return;
        }
        curve[1].real = real;
        curve[1].ui = ui;
    }

    /// Updates the current curve based on connection state changes.
    ///
    /// # Arguments
    /// * `transition` - The plug transition state since last update.
    /// * `scaled_real_soc` - The current scaled real SoC.
    /// * `current_ui_soc` - The current UI SoC.
    pub fn update_curve_state(
        &mut self,
        transition: PlugTransition,
        scaled_real_soc: f32,
        current_ui_soc: f32,
        ssoc_delta_config: Option<f32>,
    ) {
        let ssoc_delta = ssoc_delta_config.unwrap_or(Self::SSOC_DELTA_DEFAULT);
        let mut curve_changed = false;
        let mut new_curve = self.current_curve;

        match transition {
            PlugTransition::Unplugged => {
                new_curve = self.discharge_curve_default();
                curve_changed = true;

                let (new_midpoint, ui) = if Polisher::round_reported_level(current_ui_soc)
                    >= Self::SSOC_FULL
                {
                    let new_midpoint = (scaled_real_soc.max(self.ssoc_spoof) - ssoc_delta).max(0.0);
                    info!(
                        "CurveMapper: Splicing discharge curve at real={:.2} due to disconnect while FULL",
                        new_midpoint
                    );
                    (new_midpoint, Self::SSOC_FULL)
                } else {
                    info!("CurveMapper: Switching to default discharge curve on disconnect");
                    (scaled_real_soc, current_ui_soc)
                };

                Self::set_midpoint(&mut new_curve, new_midpoint, ui);
            }
            PlugTransition::PluggedIn => {
                info!("CurveMapper: Detected Connect");
                new_curve = self.chg_curve_default();
                Self::set_midpoint(&mut new_curve, scaled_real_soc, current_ui_soc);
                curve_changed = true;
            }
            PlugTransition::None => {}
        }

        if curve_changed {
            self.current_curve = new_curve;
            info!("CurveMapper: New curve: {:?}", self.current_curve);
        }
    }
}

type TimeStampNs = zx::sys::zx_time_t;
type TimeDeltaSecs = f32;

struct RateLimiter {
    max_rate: f32,
    rl_ssoc_target: f32,
    rl_ssoc_last_update: TimeStampNs,
    rl_current_level: f32,
    is_initialized: bool,
    /// Whether the last update left the level short of its target, so that the level keeps
    /// moving as time passes even if the target does not change.
    is_limiting: bool,
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::new_with_config(&crate::BatteryManagerConfig::default())
    }
}

impl RateLimiter {
    const NANO_SECOND_TO_SECONDS: f32 = 0.000000001;

    fn new_with_config(config: &crate::BatteryManagerConfig) -> RateLimiter {
        if let (Some(max_delta), Some(max_time)) = (config.rl_max_delta_soc, config.rl_max_time_s) {
            if max_time > 0.0 {
                return RateLimiter::new(max_delta / max_time);
            }
        }
        RateLimiter::new(f32::MAX)
    }

    fn new(rate: f32) -> RateLimiter {
        RateLimiter {
            max_rate: rate,
            rl_ssoc_target: 0.0,
            rl_ssoc_last_update: 0,
            rl_current_level: 0.0,
            is_initialized: false,
            is_limiting: false,
        }
    }

    fn apply_rate_limit(
        &mut self,
        current_target: f32,
        is_charging: bool,
        current_timestamp_ns: TimeStampNs,
    ) -> f32 {
        // POWER-ON
        if !self.is_initialized {
            self.rl_ssoc_target = current_target;
            self.rl_current_level = current_target;
            self.rl_ssoc_last_update = current_timestamp_ns;
            self.is_initialized = true;
            self.is_limiting = false;
            return self.rl_current_level;
        }

        let now = current_timestamp_ns;
        let delta_time_s: TimeDeltaSecs =
            (now - self.rl_ssoc_last_update) as f32 * Self::NANO_SECOND_TO_SECONDS;
        if delta_time_s <= 0.0 {
            // If no time passed, return current level and don't update last time. The target is
            // not applied here, so the level may be short of it.
            let target =
                if is_charging { current_target } else { current_target.min(self.rl_ssoc_target) };
            self.is_limiting = target.clamp(0.0, 100.0) != self.rl_current_level;
            return self.rl_current_level;
        }
        let max_delta = self.max_rate * delta_time_s;

        // limit according to charging status
        let new_target =
            if is_charging { current_target } else { current_target.min(self.rl_ssoc_target) };
        self.rl_ssoc_target = new_target.clamp(0.0, 100.0);

        // Calculate step to target
        let limiting;
        let mut step = self.rl_ssoc_target - self.rl_current_level;
        if step.abs() > max_delta {
            step = if step > 0.0 { max_delta } else { -max_delta };
            limiting = true;
        } else {
            limiting = false;
        }

        let new_level = self.rl_current_level + step;
        self.rl_ssoc_last_update = now;
        self.rl_current_level = new_level.clamp(0.0, 100.0);
        self.is_limiting = limiting;

        if limiting {
            info!(
                "RateLimit: Target={:.2}, MaxDelta={:.4}, Step={:.4}, NewLevel={:.2} Timestamp={:?}",
                self.rl_ssoc_target, max_delta, step, self.rl_current_level, now,
            );
        }

        self.rl_current_level
    }

    fn reset(&mut self) {
        self.is_initialized = false;
        self.is_limiting = false;
    }
}

const NANOS_PER_SEC: i64 = 1_000_000_000;

/// A charger connect at most this long after a disconnect is considered a flap: most likely the
/// charger dropped and returned without the cable being unplugged. A user who replugs the cable
/// this quickly is counted as well.
const CHARGER_FLAP_MAX_RECONNECT_DELAY: zx::BootDuration = zx::BootDuration::from_seconds(1);

/// Flapping is reported once this many flaps fall within `CHARGER_FLAP_REPORTING_WINDOW`, so that
/// a single flap is not reported.
const CHARGER_FLAP_REPORTING_THRESHOLD: usize = 3;

/// Flapping starts once `CHARGER_FLAP_REPORTING_THRESHOLD` flaps fall within this long of each
/// other, and is over once this long passes without a flap, or once the charger is unplugged for
/// longer than `CHARGER_FLAP_MAX_RECONNECT_DELAY`.
const CHARGER_FLAP_REPORTING_WINDOW: zx::BootDuration = zx::BootDuration::from_seconds(60);

/// What `ChargerFlapDetector` saw on one update.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ChargerFlapEvent {
    /// The charger connected within `CHARGER_FLAP_MAX_RECONNECT_DELAY` of a disconnect.
    pub flapped: bool,
    /// That flap made the charger count as flapping.
    pub started_flapping: bool,
}

/// When the charger connected, as far as battery-manager saw it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ChargerConnection {
    /// No update with a timestamp has had a charger plugged in.
    #[default]
    Unknown,
    /// The charger was already plugged in on battery-manager's first update, taken at this time.
    /// It connected earlier, at a time battery-manager did not see.
    PluggedInSinceStart(i64),
    /// The charger last connected at this time.
    Connected(i64),
}

/// Detects a charger that repeatedly disconnects and reconnects while it stays plugged in, for
/// example because its input voltage sags.
///
/// A flap resets the averaged charge current, so a flapping charger can make the time to full
/// estimate fail on the current read right after each reconnect.
#[derive(Default)]
struct ChargerFlapDetector {
    /// Time of a disconnect that no connect has followed yet.
    last_disconnect_ns: Option<i64>,
    connection: ChargerConnection,
    /// Times of the flaps within the last `CHARGER_FLAP_REPORTING_WINDOW`, oldest first.
    recent_flap_times_ns: VecDeque<i64>,
    /// Flaps since battery-manager started.
    flap_count: u64,
    flapping: bool,
}

impl ChargerFlapDetector {
    /// Records that the charger was already plugged in on battery-manager's first update, taken
    /// at `timestamp_ns`.
    fn record_plugged_in_at_start(&mut self, timestamp_ns: i64) {
        self.connection = ChargerConnection::PluggedInSinceStart(timestamp_ns);
    }

    /// Records the plug `transition` of an update taken at `timestamp_ns`, logs when the charger
    /// starts or stops flapping, and returns what the update did.
    ///
    /// Elapsed times saturate, so that a timestamp at either end of the `i64` range is treated as
    /// far apart from the others.
    fn update(&mut self, transition: PlugTransition, timestamp_ns: i64) -> ChargerFlapEvent {
        let mut event = ChargerFlapEvent::default();
        let max_reconnect_delay_ns = CHARGER_FLAP_MAX_RECONNECT_DELAY.into_nanos();
        match transition {
            PlugTransition::Unplugged => self.last_disconnect_ns = Some(timestamp_ns),
            PlugTransition::PluggedIn => {
                self.connection = ChargerConnection::Connected(timestamp_ns);
                let is_flap = self.last_disconnect_ns.take().is_some_and(|disconnect_ns| {
                    (0..=max_reconnect_delay_ns)
                        .contains(&timestamp_ns.saturating_sub(disconnect_ns))
                });
                if is_flap {
                    self.flap_count += 1;
                    self.recent_flap_times_ns.push_back(timestamp_ns);
                    event.flapped = true;
                } else {
                    // A connect that is not a flap starts a new charging session, possibly on a
                    // different charger: the flaps of the previous session do not count toward
                    // it.
                    self.recent_flap_times_ns.clear();
                }
            }
            PlugTransition::None => {}
        }

        // A disconnect that outlasts the maximum reconnect delay is an unplug rather than a flap,
        // and ends the charging session in the same way.
        if self.last_disconnect_ns.is_some_and(|disconnect_ns| {
            timestamp_ns.saturating_sub(disconnect_ns) > max_reconnect_delay_ns
        }) {
            self.recent_flap_times_ns.clear();
        }

        while self.recent_flap_times_ns.front().is_some_and(|flap_ns| {
            timestamp_ns.saturating_sub(*flap_ns) > CHARGER_FLAP_REPORTING_WINDOW.into_nanos()
        }) {
            self.recent_flap_times_ns.pop_front();
        }

        if !self.flapping && self.recent_flap_times_ns.len() >= CHARGER_FLAP_REPORTING_THRESHOLD {
            self.flapping = true;
            event.started_flapping = true;
            warn!(
                "Charger is flapping: {} reconnects within {}s of a disconnect in the last {}s",
                self.recent_flap_times_ns.len(),
                CHARGER_FLAP_MAX_RECONNECT_DELAY.into_seconds(),
                CHARGER_FLAP_REPORTING_WINDOW.into_seconds(),
            );
        } else if self.flapping && self.recent_flap_times_ns.is_empty() {
            self.flapping = false;
            info!("Charger stopped flapping ({} flaps since start)", self.flap_count);
        }
        event
    }

    /// Describes the charger connection at `now_ns` for a log message: how long ago the charger
    /// connected, or how long ago it was first seen if it was plugged in from the start, and
    /// whether it is flapping.
    fn describe(&self, now_ns: Option<i64>) -> String {
        let seconds_since = |since_ns: i64| {
            now_ns
                .filter(|now_ns| *now_ns >= since_ns)
                .map(|now_ns| now_ns.saturating_sub(since_ns) as f64 / NANOS_PER_SEC as f64)
        };
        let connection = match self.connection {
            ChargerConnection::Connected(connect_ns) => seconds_since(connect_ns)
                .map(|seconds| format!("{seconds:.1}s since charger connect")),
            ChargerConnection::PluggedInSinceStart(first_seen_ns) => seconds_since(first_seen_ns)
                .map(|seconds| format!("plugged in since start {seconds:.1}s ago")),
            ChargerConnection::Unknown => None,
        }
        .unwrap_or_else(|| "charger connect time unknown".to_string());
        if self.flapping { format!("{connection}, charger flapping") } else { connection }
    }
}

pub(crate) struct Polisher {
    config: crate::BatteryManagerConfig,
    curve_mapper: CurveMapper,
    last_rate_limited_level: Option<f32>,
    last_post_curve: Option<f32>,
    estimator: ChargeTimeEstimator,
    rate_limiter: RateLimiter,
    last_is_plugged_in: Option<bool>,
    flap_detector: ChargerFlapDetector,
    /// What `flap_detector` saw on the last `polish_info`.
    charger_flap_event: ChargerFlapEvent,
    /// Whether `ChargeStatus::Full` is latched on the discharge curve while external power
    /// remains attached.
    full_latched: bool,
}

impl Polisher {
    #[cfg(test)]
    pub fn new() -> Polisher {
        Self::new_with_battery_manager_config(crate::BatteryManagerConfig::default_for_test())
    }

    pub fn new_with_battery_manager_config(config: crate::BatteryManagerConfig) -> Polisher {
        let ssoc_spoof = f32::from(config.full_soc_threshold_percent());
        let rate_limiter = RateLimiter::new_with_config(&config);
        let estimator = ChargeTimeEstimator::new_with_config(
            /*use_actual_capacity*/ false,
            config.clone(),
        );
        Polisher {
            config,
            curve_mapper: CurveMapper::new_with_spoof(ssoc_spoof),
            last_rate_limited_level: None,
            last_post_curve: None,
            estimator,
            rate_limiter,
            last_is_plugged_in: None,
            flap_detector: ChargerFlapDetector::default(),
            charger_flap_event: ChargerFlapEvent::default(),
            full_latched: false,
        }
    }

    fn scale_battery_level(&self, info: &mut fpower::BatteryInfo) {
        if let Some(level) = info.level_percent {
            info.level_percent = Some(InitialScaler::scale_level_with_offset(
                level as f32,
                self.config.shutdown_offset_percent,
            ));
        }
    }

    fn set_level_status(&self, level: Option<f32>, info: &mut fpower::BatteryInfo) {
        if let Some(l) = level {
            info.level_status = Some(LevelChecker::determine_level_status(l, info.charge_status));
        }
    }

    /// Calculates the estimated time to full charge.
    ///
    /// # Arguments
    /// * `scaled_real_soc` - The current scaled real SoC.
    /// * `reported_soc` - The current reported (rounded) UI level.
    /// * `raw_charge_status` - Pre-latch raw charger status used for current averaging and gating.
    /// * `info` - The BatteryInfo to update with the TTF result.
    fn calculate_time_to_full(
        &mut self,
        scaled_real_soc: Option<f32>,
        reported_soc: Option<f32>,
        raw_charge_status: Option<fpower::ChargeStatus>,
        info: &mut fpower::BatteryInfo,
    ) {
        let Some(real_level) = scaled_real_soc else {
            warn!("Missing real level for TTF");
            info.time_remaining = Some(fpower::TimeRemaining::Indeterminate(0));
            return;
        };
        let Some(current_ui_level) = reported_soc else {
            warn!("Missing UI level for TTF");
            info.time_remaining = Some(fpower::TimeRemaining::Indeterminate(0));
            return;
        };

        // Short-circuit if not plugged in (Time To Full is only calculated when plugged in)
        if !Self::is_plugged_in(info) {
            info.time_remaining = Some(fpower::TimeRemaining::Indeterminate(0));
            return;
        }

        // --- TTF "Full" Check ---
        // If the *UI* level is 100%, TTF is 0.
        if current_ui_level >= CurveMapper::SSOC_FULL {
            info.time_remaining = Some(fpower::TimeRemaining::FullCharge(0));
            return;
        }

        let actual_current = info.average_charging_current_ua.or(info.present_charging_current_ua);

        let avg_current = self.estimator.update_average_current(
            real_level,
            actual_current,
            info.timestamp,
            raw_charge_status,
        );

        if raw_charge_status != Some(fpower::ChargeStatus::Charging) {
            info.time_remaining = Some(fpower::TimeRemaining::Indeterminate(0));
            return;
        }

        debug!(
            "tier_accumulated_current_ua_ms: {:?}, average_current: {:?}",
            self.estimator.tier_accumulated_current_ua_ms, avg_current
        );

        let current_to_use = avg_current.or(actual_current);

        self.estimator.set_actual_capacity(info.full_capacity_uah);

        // --- Core TTF Estimation ---
        // The estimator.time_to_full function uses the REAL level (scaled_real_soc)
        let time_to_full_estimate = match self.estimator.time_to_full(
            real_level,
            100.0,
            current_to_use,
            info.temperature_mc,
        ) {
            Ok(duration) => duration.into_nanos(),
            Err(e) => {
                match e {
                    TimeEstimatorError::MissingConfig => {
                        debug!("Unable to estimate time to full: {:?}", e);
                    }
                    _ => {
                        // The current tells a battery that drains while plugged in from a
                        // configured charge limit of zero, and the connection tells a current read
                        // right after a connect from a steady one.
                        let current = match current_to_use {
                            Some(current_ua) if avg_current.is_some() => {
                                format!("{current_ua} uA tier average")
                            }
                            Some(current_ua) => format!("{current_ua} uA instantaneous"),
                            None => "unknown".to_string(),
                        };
                        warn!(
                            "Failed to estimate time to full: {:?} (current: {}, {})",
                            e,
                            current,
                            self.flap_detector.describe(info.timestamp)
                        );
                    }
                }
                info.time_remaining = Some(fpower::TimeRemaining::Indeterminate(0));
                return;
            }
        };
        info.time_remaining = Some(fpower::TimeRemaining::FullCharge(time_to_full_estimate));
    }

    pub(crate) fn is_plugged_in(info: &fpower::BatteryInfo) -> bool {
        !matches!(
            info.charge_source,
            Some(fpower::ChargeSource::None) | Some(fpower::ChargeSource::Unknown) | None
        ) || matches!(
            info.charge_status,
            Some(fpower::ChargeStatus::Charging) | Some(fpower::ChargeStatus::Full)
        )
    }

    fn rate_limit_level(&mut self, info: &mut fpower::BatteryInfo) {
        let Some(level) = info.level_percent else {
            warn!("Missing level for rate limiter");
            return;
        };
        let Some(timestamp_ns) = info.timestamp else {
            warn!("Missing timestamp for rate limiter");
            return;
        };
        // Keep ramping upward once full is latched even while resting in passthrough.
        let allow_increase = self.full_latched
            || matches!(
                info.charge_status,
                Some(fpower::ChargeStatus::Charging | fpower::ChargeStatus::Full)
            );

        // The curve-mapped level becomes the *target* for the rate limiter.
        let rate_limited_soc =
            self.rate_limiter.apply_rate_limit(level, allow_increase, timestamp_ns);

        info.level_percent = Some(rate_limited_soc);
    }

    /// Returns true while the charger remains connected and the battery is still reporting normally.
    fn can_hold_full_charge(info: &fpower::BatteryInfo) -> bool {
        matches!(
            info.charge_status,
            Some(fpower::ChargeStatus::NotCharging | fpower::ChargeStatus::Charging)
        ) && !matches!(
            info.charge_source,
            None | Some(fpower::ChargeSource::None | fpower::ChargeSource::Unknown)
        ) && !matches!(
            info.status,
            Some(fpower::BatteryStatus::NotAvailable | fpower::BatteryStatus::NotPresent)
        )
    }

    /// Updates `full_latched` (latching on full charge and releasing when full can no longer be
    /// held), switches to the discharge curve on full, and returns the mapped post-curve level.
    fn apply_spoofing(
        &mut self,
        info: &fpower::BatteryInfo,
        scaled_real_soc: Option<f32>,
    ) -> Option<f32> {
        let was_full_latched = self.full_latched;
        let is_plugged_in = Self::is_plugged_in(info);

        // Initialization on first run
        if self.last_is_plugged_in.is_none() {
            self.curve_mapper.current_curve = self.curve_mapper.chg_curve_default();
            if let Some(level) = scaled_real_soc {
                CurveMapper::set_midpoint(
                    &mut self.curve_mapper.current_curve,
                    level,
                    level, // Anchor UI to Real at boot
                );
            }
        }

        let was_plugged_in = self.last_is_plugged_in.unwrap_or(is_plugged_in);

        // Get the previous rate-limited level (RL) for curve state updates
        let prev_rate_limited_level =
            self.last_rate_limited_level.unwrap_or_else(|| scaled_real_soc.unwrap_or(0.0));

        if let Some(level) = scaled_real_soc {
            // Update Curve State (based on current scaled_real_soc and previous RL)
            let transition = match (was_plugged_in, is_plugged_in) {
                (true, false) => PlugTransition::Unplugged,
                (false, true) => PlugTransition::PluggedIn,
                _ => PlugTransition::None,
            };

            if let Some(timestamp_ns) = info.timestamp {
                if self.last_is_plugged_in.is_none() && is_plugged_in {
                    self.flap_detector.record_plugged_in_at_start(timestamp_ns);
                }
                self.charger_flap_event = self.flap_detector.update(transition, timestamp_ns);
            }

            self.curve_mapper.update_curve_state(
                transition,
                level,
                prev_rate_limited_level,
                self.config.ssoc_delta,
            );
        }

        if info.charge_status == Some(fpower::ChargeStatus::Full) {
            self.full_latched = true;
            self.curve_mapper.current_curve = self.curve_mapper.discharge_curve_default();
            if let Some(level) = scaled_real_soc {
                // Done below the curve threshold (e.g. under a large shutdown offset) must still
                // map to 100%.
                if level < self.curve_mapper.ssoc_spoof {
                    CurveMapper::set_midpoint(
                        &mut self.curve_mapper.current_curve,
                        level,
                        CurveMapper::SSOC_FULL,
                    );
                }
                if was_full_latched {
                    debug!("CurveMapper: Holding FULL on discharge curve at real={level:.2}");
                } else {
                    info!("CurveMapper: Entering FULL on discharge curve at real={level:.2}");
                }
            }
        } else if was_full_latched && !Self::can_hold_full_charge(info) {
            self.full_latched = false;
            if let Some(level) = scaled_real_soc {
                info!("CurveMapper: Releasing FULL at real={level:.2}");
            }
        }

        // Return the curve-mapped level (UIC equivalent)
        scaled_real_soc.map(|level| self.curve_mapper.ssoc_uicurve_map(level))
    }

    /// Resolves `ChargeStatus::Full` after rate limiting and rounding so `Full` matches a 100% UI
    /// level while staying latched through online rest and recharge until the rounded UI drops.
    fn resolve_full_charge_status(
        &mut self,
        post_curve: Option<f32>,
        reported_soc: Option<f32>,
        info: &mut fpower::BatteryInfo,
    ) {
        if !self.full_latched {
            return;
        }
        match reported_soc {
            None => info.charge_status = Some(fpower::ChargeStatus::Full),
            Some(reported) if reported >= CurveMapper::SSOC_FULL => {
                info.charge_status = Some(fpower::ChargeStatus::Full);
            }
            Some(reported) => {
                let target_is_full = post_curve
                    .is_some_and(|u| Self::round_reported_level(u) >= CurveMapper::SSOC_FULL);
                if target_is_full {
                    info.charge_status = Some(fpower::ChargeStatus::Charging);
                } else {
                    self.full_latched = false;
                    if info.charge_status == Some(fpower::ChargeStatus::Full) {
                        info.charge_status = Some(fpower::ChargeStatus::Charging);
                    }
                    info!("CurveMapper: Releasing FULL at reported={reported:.0}");
                }
            }
        }
    }

    pub fn polish_info(&mut self, info: fpower::BatteryInfo) -> fpower::BatteryInfo {
        let original_level = info.level_percent;
        let raw_charge_status = info.charge_status;
        let mut info = info;
        self.charger_flap_event = ChargerFlapEvent::default();

        // 1. Scaled Real SoC
        self.scale_battery_level(&mut info);
        let scaled_real_soc = info.level_percent;

        // 2. Apply Spoofing & Curve Mapping (returns UIC)
        let post_curve = self.apply_spoofing(&info, scaled_real_soc);
        info.level_percent = post_curve;

        // 3. Rate Limiting (RL equivalent)
        self.rate_limit_level(&mut info);
        let rate_limited_soc = info.level_percent; // RL

        // 4. Round to the integer percent reported to clients. This is the only place a level is
        //    rounded; everything above (and the state kept for the next cycle) stays fractional.
        let reported_soc = rate_limited_soc.map(Self::round_reported_level);
        info.level_percent = reported_soc;

        // 5. Gate Full on post-rate-limiter UI level
        self.resolve_full_charge_status(post_curve, reported_soc, &mut info);

        // 6. Time to Full Calculation (Uses scaled_real_soc for core, raw status for averaging)
        self.calculate_time_to_full(scaled_real_soc, reported_soc, raw_charge_status, &mut info);

        // 7. Set Level Status (Uses the reported level so that it matches what is displayed)
        self.set_level_status(reported_soc, &mut info);

        // Log when the polished level changes, not on every change of the raw level.
        if self.last_post_curve != post_curve || self.last_rate_limited_level != rate_limited_soc {
            info!(
                "Levels - original: {:?}, scaled: {:?}, post curve mapping: {:?}, \
                 rate limited: {:?}, reported: {:?}",
                original_level, scaled_real_soc, post_curve, rate_limited_soc, reported_soc
            );
            self.last_rate_limited_level = rate_limited_soc; // Store current RL for next cycle
            self.last_post_curve = post_curve; // Store UIC here!
        }
        if scaled_real_soc.is_some() {
            self.last_is_plugged_in = Some(Self::is_plugged_in(&info));
        }
        info
    }

    /// Rounds the final (rate limited) level to the integer percent handed to clients.
    ///
    /// Rounds half up (0.5% -> 1%, 0.49% -> 0%, 99.5% -> 100%). Doing this once here, as the last
    /// stage, lets clients that need an integer capacity use `level_percent` as is, and guarantees
    /// that the level status and the level shown to the user agree.
    fn round_reported_level(level: f32) -> f32 {
        level.round().clamp(0.0, 100.0)
    }

    pub fn reset_rate_limiter(&mut self) {
        self.rate_limiter.reset();
    }

    /// Whether the rate limiter is holding the reported level short of its target. While it
    /// is, polishing the same raw info again later gives a different level.
    pub fn is_level_rate_limited(&self) -> bool {
        self.rate_limiter.is_limiting
    }

    pub fn reset_average_current(&mut self) {
        self.estimator.reset_average_current();
    }

    /// Whether `ChargeStatus::Full` is currently latched on the discharge curve.
    pub(crate) fn is_full_latched(&self) -> bool {
        self.full_latched
    }

    /// Whether the update given to the last `polish_info` was a charger flap, and whether that
    /// flap made the charger count as flapping.
    pub fn charger_flap_event(&self) -> ChargerFlapEvent {
        self.charger_flap_event
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_matches::assert_matches;

    #[fuchsia::test]
    fn test_scale_level() {
        assert_eq!(InitialScaler::scale_level_with_offset(3.0, 3.0), 0.0);
        assert_eq!(InitialScaler::scale_level_with_offset(13.0, 3.0), 11.0);
        assert_eq!(InitialScaler::scale_level_with_offset(51.0, 3.0), 50.0);
        assert_eq!(InitialScaler::scale_level_with_offset(51.5, 3.0), 50.0);
        assert_eq!(InitialScaler::scale_level_with_offset(99.0, 3.0), 99.0);
        assert_eq!(InitialScaler::scale_level_with_offset(100.0, 3.0), 100.0);
        assert_eq!(InitialScaler::scale_level_with_offset(101.0, 3.0), 100.0);
    }

    #[fuchsia::test]
    fn test_scale_level_with_offset_bounds() {
        // Offset <= 0.0 or >= 100.0 should perform no scaling and no rounding: the fractional
        // level is passed through so that the final output rounding can reach 0%.
        assert_eq!(InitialScaler::scale_level_with_offset(50.0, 0.0), 50.0);
        assert_eq!(InitialScaler::scale_level_with_offset(50.5, 0.0), 50.5);
        assert_eq!(InitialScaler::scale_level_with_offset(50.0, -5.0), 50.0);
        assert_eq!(InitialScaler::scale_level_with_offset(50.5, -5.0), 50.5);
        assert_eq!(InitialScaler::scale_level_with_offset(50.0, 100.0), 50.0);
        assert_eq!(InitialScaler::scale_level_with_offset(50.5, 100.0), 50.5);
        assert_eq!(InitialScaler::scale_level_with_offset(50.0, 105.0), 50.0);
        assert_eq!(InitialScaler::scale_level_with_offset(50.5, 105.0), 50.5);

        // Fractional levels below 1% must not be rounded up to 1% when offset <= 0.0.
        assert_eq!(InitialScaler::scale_level_with_offset(0.87890625, 0.0), 0.87890625);
        assert_eq!(InitialScaler::scale_level_with_offset(0.25, 0.0), 0.25);
        assert_eq!(InitialScaler::scale_level_with_offset(0.0, 0.0), 0.0);
        // Negative levels are not meaningful and are clamped to 0.
        assert_eq!(InitialScaler::scale_level_with_offset(-1.0, 0.0), 0.0);

        // Level >= 100.0 should be capped at 100.0 even when offset <= 0.0
        assert_eq!(InitialScaler::scale_level_with_offset(101.0, 0.0), 100.0);

        // Valid offset (e.g. 3.0) scales normally and still rounds up.
        assert_eq!(InitialScaler::scale_level_with_offset(51.0, 3.0), 50.0);
        assert_eq!(InitialScaler::scale_level_with_offset(4.0, 3.0), 2.0);
        assert_eq!(InitialScaler::scale_level_with_offset(3.5, 3.0), 1.0);
    }

    #[fuchsia::test]
    fn test_round_reported_level() {
        // Round half up to the nearest integer percent.
        assert_eq!(Polisher::round_reported_level(0.0), 0.0);
        assert_eq!(Polisher::round_reported_level(0.25), 0.0);
        assert_eq!(Polisher::round_reported_level(0.49), 0.0);
        assert_eq!(Polisher::round_reported_level(0.5), 1.0);
        assert_eq!(Polisher::round_reported_level(0.87890625), 1.0);
        assert_eq!(Polisher::round_reported_level(1.0), 1.0);
        assert_eq!(Polisher::round_reported_level(50.4), 50.0);
        assert_eq!(Polisher::round_reported_level(50.5), 51.0);
        assert_eq!(Polisher::round_reported_level(99.49), 99.0);
        assert_eq!(Polisher::round_reported_level(99.5), 100.0);
        assert_eq!(Polisher::round_reported_level(100.0), 100.0);
        // Out of range values are clamped.
        assert_eq!(Polisher::round_reported_level(100.7), 100.0);
        assert_eq!(Polisher::round_reported_level(-0.3), 0.0);
    }

    #[fuchsia::test]
    fn test_determine_level_status() {
        assert_eq!(
            LevelChecker::determine_level_status(0.0, Some(fpower::ChargeStatus::NotCharging)),
            fpower::LevelStatus::Critical
        );
        assert_eq!(
            LevelChecker::determine_level_status(0.0, Some(fpower::ChargeStatus::Discharging)),
            fpower::LevelStatus::Critical
        );
        assert_eq!(
            LevelChecker::determine_level_status(0.0, Some(fpower::ChargeStatus::Unknown)),
            fpower::LevelStatus::Unknown
        );
        assert_eq!(LevelChecker::determine_level_status(0.0, None), fpower::LevelStatus::Unknown);
        assert_eq!(
            LevelChecker::determine_level_status(LevelChecker::THRESHOLD_LEVEL_OK + 1.0, None),
            fpower::LevelStatus::Ok
        );
        assert_eq!(
            LevelChecker::determine_level_status(LevelChecker::THRESHOLD_LEVEL_WARNING + 1.0, None),
            fpower::LevelStatus::Warning
        );
        assert_eq!(
            LevelChecker::determine_level_status(LevelChecker::THRESHOLD_LEVEL_LOW + 1.0, None),
            fpower::LevelStatus::Low
        );
        assert_eq!(
            LevelChecker::determine_level_status(100.0, Some(fpower::ChargeStatus::Charging)),
            fpower::LevelStatus::Ok
        );
    }

    #[fuchsia::test]
    fn test_scale_battery_level() {
        let polisher = Polisher::new_with_battery_manager_config(crate::BatteryManagerConfig {
            shutdown_offset_percent: 3.0,
            ..Default::default()
        });

        // Test when level_percent = shutdown offset (3.0)
        let mut info = fpower::BatteryInfo { level_percent: Some(3.0), ..Default::default() };
        polisher.scale_battery_level(&mut info);
        assert_eq!(info.level_percent, Some(0.0));

        // Test when level_percent = 100%
        info.level_percent = Some(100.0);
        polisher.scale_battery_level(&mut info);
        assert_eq!(info.level_percent, Some(100.0));
    }

    // Helper to create a default BatteryInfo for tests
    fn new_info(level: f32, status: fpower::ChargeStatus) -> fpower::BatteryInfo {
        fpower::BatteryInfo {
            level_percent: Some(level),
            charge_status: Some(status),
            charge_source: match status {
                fpower::ChargeStatus::Charging | fpower::ChargeStatus::Full => {
                    Some(fpower::ChargeSource::Usb)
                }
                _ => Some(fpower::ChargeSource::None),
            },
            ..Default::default()
        }
    }

    #[fuchsia::test]
    fn test_normal_charging_is_one_to_one() {
        let mut polisher = Polisher::new();
        // Input a normal charging level
        let info = polisher.polish_info(new_info(83.0, fpower::ChargeStatus::Charging));

        let expected_level = InitialScaler::scale_level_with_offset(83.0, 0.0);
        assert_matches!(info.level_percent, Some(p) if (p - expected_level).abs() < f32::EPSILON);

        // The curve should have its midpoint set at the first reading (83.0)
        let expected_curve = [
            CurvePoint { real: 15.0, ui: 15.0 },
            CurvePoint { real: 83.0, ui: 83.0 },
            CurvePoint { real: 100.0, ui: 100.0 },
        ];
        assert_eq!(polisher.curve_mapper.current_curve, expected_curve);
    }

    #[fuchsia::test]
    fn test_initialization_discharging_is_one_to_one() {
        let mut polisher = Polisher::new();
        // Input a discharging level at boot
        let info = polisher.polish_info(new_info(77.0, fpower::ChargeStatus::Discharging));

        let expected_level = InitialScaler::scale_level_with_offset(77.0, 0.0);
        assert_matches!(info.level_percent, Some(p) if (p - expected_level).abs() < f32::EPSILON);

        // The curve should have its midpoint set at the first reading (77.0)
        let expected_curve = [
            CurvePoint { real: 15.0, ui: 15.0 },
            CurvePoint { real: 77.0, ui: 77.0 },
            CurvePoint { real: 100.0, ui: 100.0 },
        ];
        assert_eq!(polisher.curve_mapper.current_curve, expected_curve);
    }

    #[fuchsia::test]
    fn test_unplug_unmodified_while_charging_is_smooth() {
        let mut polisher = Polisher::new();
        // Establish that we are in a charging state.
        let _ = polisher.polish_info(new_info(95.0, fpower::ChargeStatus::Charging));
        assert_eq!(
            polisher.curve_mapper.current_curve,
            CurveMapper::default_for_test().chg_curve_default()
        );

        // Unplug at 96%.
        let _ = polisher.polish_info(new_info(96.0, fpower::ChargeStatus::Charging));
        let info = polisher.polish_info(new_info(96.0, fpower::ChargeStatus::Discharging));
        let expected_level = InitialScaler::scale_level_with_offset(96.0, 0.0);
        assert_matches!(info.level_percent, Some(p) if (p - expected_level).abs() < f32::EPSILON);

        // Verify that the curve midpoint was set at the current point on disconnect
        assert_eq!(polisher.curve_mapper.current_curve[1].real, 96.0);
        assert_eq!(polisher.curve_mapper.current_curve[1].ui, 96.0);
    }

    #[fuchsia::test]
    fn test_discharge_curve_spoofing_hold() {
        let mut mapper = CurveMapper::default_for_test();
        mapper.current_curve = mapper.discharge_curve_default();

        // 97 real should be > 95 so it interpolates between (95, 100) and (100, 100), yielding 100.
        let mapped = mapper.ssoc_uicurve_map(97.0);
        assert_eq!(mapped, 100.0);

        // 90 real interpolates between (15, 15) and (95, 100).
        let mapped_90 = mapper.ssoc_uicurve_map(90.0);
        assert_eq!(mapped_90, 15.0 + 75.0 * (85.0 / 80.0));
    }

    #[fuchsia::test]
    fn test_comprehensive_cycle_without_zig_zag() {
        let mut polisher = Polisher::new();
        const T_SEC: i64 = 1000;
        let mut timestamp: zx::sys::zx_time_t = 0;

        // --- SETUP: Start with 10%  ---
        let mut info = new_info(10.0, fpower::ChargeStatus::Charging);
        info.timestamp = Some(timestamp);
        let polished = polisher.polish_info(info);
        assert!(polished.level_percent.is_some());
        let mut previous_level = polished.level_percent.unwrap();

        // --- CHARGE TO 90% ---
        for i in 11..=90 {
            timestamp += T_SEC * NANOS_PER_SEC;
            let mut info = new_info(i as f32, fpower::ChargeStatus::Charging);
            info.timestamp = Some(timestamp);
            let polished = polisher.polish_info(info);

            info!("Looping charging with input {}", i);
            assert!(polished.level_percent.is_some());
            let current_level = polished.level_percent.unwrap();
            assert!(
                current_level >= previous_level,
                "level_percent should increase or remain flat during charging"
            );
            previous_level = current_level;
        }

        // --- DISCHARGING TO 50% ---
        for i in (50..89).rev() {
            timestamp += T_SEC * NANOS_PER_SEC;
            let mut info = new_info(i as f32, fpower::ChargeStatus::Discharging);
            info.timestamp = Some(timestamp);
            let polished = polisher.polish_info(info);

            info!("Looping discharging with input {}", i);
            assert!(polished.level_percent.is_some());
            let current_level = polished.level_percent.unwrap();
            assert!(
                current_level <= previous_level,
                "level_percent should decrease or remain flat during discharging"
            );
            previous_level = current_level;
        }

        // --- CHARGE TO 90% ---
        for i in 51..=100 {
            timestamp += T_SEC * NANOS_PER_SEC;
            let mut info = new_info(i as f32, fpower::ChargeStatus::Charging);
            info.timestamp = Some(timestamp);
            let polished = polisher.polish_info(info);

            info!("Looping charging with input {}", i);
            assert!(polished.level_percent.is_some());
            let current_level = polished.level_percent.unwrap();
            assert!(
                current_level >= previous_level,
                "level_percent should increase or remain flat during charging"
            );
            previous_level = current_level;
        }

        // --- DISCHARGING TO 70% but FULL ---
        for i in (70..100).rev() {
            timestamp += T_SEC * NANOS_PER_SEC;
            let mut info = new_info(i as f32, fpower::ChargeStatus::Full);
            info.timestamp = Some(timestamp);
            let polished = polisher.polish_info(info);

            info!("Looping discharging with input {}", i);
            assert!(polished.level_percent.is_some());
            let current_level = polished.level_percent.unwrap();
            assert!(
                current_level <= previous_level,
                "level_percent should not increase when draining while full"
            );
            previous_level = current_level;
        }
    }

    #[fuchsia::test]
    fn test_get_level_duration_lookup() {
        let estimator = ChargeTimeEstimator::new(false);
        // 1. Below the lowest threshold (78)
        assert_eq!(estimator.get_level_duration(70).unwrap(), 32, "Level 70 should return 32.");
        assert_eq!(estimator.get_level_duration(78).unwrap(), 32, "Level 78 should return 32.");

        // 2. Between the first two thresholds (78 < L <= 86)
        assert_eq!(estimator.get_level_duration(79).unwrap(), 56, "Level 79 should return 56.");
        assert_eq!(estimator.get_level_duration(85).unwrap(), 56, "Level 85 should return 56.");
        assert_eq!(estimator.get_level_duration(86).unwrap(), 56, "Level 86 should return 56.");

        // 3. Between 86 and 96
        assert_eq!(estimator.get_level_duration(95).unwrap(), 84, "Level 95 should return 84.");
        assert_eq!(estimator.get_level_duration(96).unwrap(), 84, "Level 96 should return 84.");

        // 4. Near full (96 < L <= 100)
        assert_eq!(estimator.get_level_duration(97).unwrap(), 92, "Level 97 should return 92.");
        assert_eq!(estimator.get_level_duration(99).unwrap(), 92, "Level 99 should return 92.");
        assert_eq!(
            estimator.get_level_duration(100),
            Err(TimeEstimatorError::InvalidRange),
            "Level 100 should return Err."
        );

        // 5. Above table maximum (u32 input)
        assert_eq!(
            estimator.get_level_duration(101),
            Err(TimeEstimatorError::InvalidRange),
            "Level 101 should return Err."
        );
    }

    #[fuchsia::test]
    fn test_get_reference_current_ua() {
        // Temperature below 10C (row 0), SOC < 84 (col 0)
        assert_eq!(
            ChargeTimeEstimator::get_static_reference_current_ua(50.0, Some(5_000)),
            Ok(200_000)
        );

        // Temperature 10-20C (row 1), SOC < 84 (col 0)
        assert_eq!(
            ChargeTimeEstimator::get_static_reference_current_ua(50.0, Some(15_000)),
            Ok(275_000)
        );

        // Temperature 20-42C (row 2), SOC 84-90 (col 1)
        assert_eq!(
            ChargeTimeEstimator::get_static_reference_current_ua(85.0, Some(25_000)),
            Ok(500_000)
        );

        // Temperature 42-46C (row 3, SOC 84-90 (col 1))
        assert_eq!(
            ChargeTimeEstimator::get_static_reference_current_ua(89.0, Some(45_000)),
            Ok(400_000)
        );

        // Temperature > 46C (row 3, saturating fallback)
        assert_eq!(
            ChargeTimeEstimator::get_static_reference_current_ua(95.0, Some(50_000)),
            Ok(200_000)
        );

        // Default temperature (25_000)
        assert_eq!(ChargeTimeEstimator::get_static_reference_current_ua(50.0, None), Ok(500_000));
    }

    #[fuchsia::test]
    fn test_ttf_current_ratio() {
        let estimator = ChargeTimeEstimator::new(false);

        // Test Error conditions
        assert_eq!(
            estimator.ttf_current_ratio(None, 50.0, None),
            Err(TimeEstimatorError::MissingCurrent)
        );
        assert_eq!(
            estimator.ttf_current_ratio(Some(0), 50.0, None),
            Err(TimeEstimatorError::NonPositiveCurrent)
        );
        assert_eq!(
            estimator.ttf_current_ratio(Some(-100), 50.0, None),
            Err(TimeEstimatorError::NonPositiveCurrent)
        );

        // Test get_reference_current_ua and get_implied_ref_current_ua
        let reference_current = ChargeTimeEstimator::get_static_reference_current_ua(50.0, None);
        assert_eq!(reference_current, Ok(500_000));

        // At 50% SOC, implied ref is 472,500 uA.
        let implied_current = estimator.get_implied_ref_current_ua(50).unwrap();
        assert_eq!(implied_current, 472_500);

        // if charging with actual current >= limit and ref current, ratio is capped at 1.0
        let higher_actual_current = 1_000_000;
        assert!(higher_actual_current >= implied_current);
        assert_eq!(estimator.ttf_current_ratio(Some(higher_actual_current), 50.0, None), Ok(1.0));

        let higher_actual_current = 500_000;
        assert!(higher_actual_current >= implied_current);
        assert_eq!(estimator.ttf_current_ratio(Some(higher_actual_current), 50.0, None), Ok(1.0));

        // Actual current is small, giving a ratio > 1.0.
        // For 50% SOC, implied ref is 472,500 uA.
        // With 236,250 uA actual, it's capped at max limit. Ratio is capped at 1.0.
        assert_eq!(estimator.ttf_current_ratio(Some(236_250), 50.0, None), Ok(2.0));

        // Very cold temperature reduces cc_max_ua drastically.
        // At 0C and 50% SOC, cc_max_ua = 200,000 uA.
        // Actual current = 500,000 uA is capped at cc_max_ua = 200,000.
        // Ratio = 472,500 / 200,000 = 2.3625.
        assert_eq!(estimator.ttf_current_ratio(Some(500_000), 50.0, Some(0)), Ok(2.3625));
    }

    #[fuchsia::test]
    fn test_time_to_full() {
        let estimator = ChargeTimeEstimator::new(false);

        // Pre-calculated Bucket Sums (Seconds):
        // 79-86 (56s/level) = 8 * 56 = 448
        // 87-96 (84s/level) = 10 * 84 = 840
        // 97-100 (92s/level) = 4 * 92 = 368
        // 100 (0s/level) = 0
        // Total seconds from 78 to 100: 448 + 840 + 368 = 1656

        // --- CASE 1: Full (100.0) ---
        assert_eq!(estimator.time_to_full(100.0, 100.0, None, None).unwrap().into_seconds(), 0);

        // --- CASE 2: Near Full (99.0) ---
        // Sums: 99, 100 (2 levels) -> Call(99)=92s, Call(100)=0s. Total: 92s.
        // Use 500,000 uA as actual current to yield ratio = 1.0
        let expected_99 = 92;
        assert_eq!(
            estimator.time_to_full(99.0, 100.0, Some(500_000), None).unwrap().into_seconds(),
            expected_99
        );

        // --- CASE 3: Level 91.0 (Starts sum at 91) ---
        // Levels 91-96 (6 * 84s) + 97-99 (3 * 92s) + 100 (0s) = 504 + 276 = 780 seconds
        let expected_91 = 780;
        assert_eq!(
            estimator.time_to_full(91.0, 100.0, Some(500_000), None).unwrap().into_seconds(),
            expected_91
        );

        // --- CASE 4: Level 85.0 (Starts sum at 85)
        // Levels 85-86 (2 * 56s) + Levels 87-100 (10*84 + 3*92 + 0)
        // Sums: (2 * 56) + 840 + 276 = 112 + 1116 = 1228 seconds
        let expected_85 = 1228;
        assert_eq!(
            estimator
                .time_to_full(
                    85.0,
                    100.0,
                    // Supply a current that meets or exceeds cc_max_ua to yield ratio = 1.0
                    Some(500_000),
                    None,
                )
                .unwrap()
                .into_seconds(),
            expected_85,
            "At 85%, time remaining should be 1228 seconds."
        );

        // --- CASE 5: Level 50.0 (Starts sum at 50)
        // Levels 50-78 (29 * 32s) + Levels 79-100 (448 + 840 + 276)
        // Sums: (29 * 32) + 1564 = 928 + 1564 = 2492 seconds
        let expected_50 = 2492;
        assert_eq!(
            estimator.time_to_full(50.0, 100.0, Some(500_000), None).unwrap().into_seconds(),
            expected_50,
            "At 50%, time remaining should be 2492 seconds."
        );

        // --- CASE 6: Level 0.0% ---
        // Total seconds: (4184 - 92) = 4092 seconds.
        let expected_0 = 4092;
        assert_eq!(
            estimator.time_to_full(0.0, 100.0, Some(500_000), None).unwrap().into_seconds(),
            expected_0,
            "At 0%, time remaining should be 4092 seconds."
        );
    }

    #[fuchsia::test]
    fn test_charge_time_estimator_fractional() {
        let estimator = ChargeTimeEstimator::new(false);

        // 99.5% should be half of 99s level duration (92 / 2 = 46s)
        assert_eq!(
            estimator.time_to_full(99.5, 100.0, Some(500_000), None).unwrap().into_seconds(),
            46
        );

        // 98.2% = 0.8 * 92s (for 98 -> 99) + 92s (for 99 -> 100)
        // 0.8 * 92 = 73.6 (rounded to 73 in integer math: 92 * 80 / 100 = 73)
        // Test fractional calculation: 98.2% to 100.0%
        assert_eq!(
            estimator.time_to_full(98.2, 100.0, Some(500_000), None).unwrap().into_seconds(),
            165
        );

        // Test intra-level fractional calculation: 99.2% to 99.8%
        // elapsed for level 99 is 92. Since diff is 0.6, it should be 92 * 0.6 = 55.2 -> 55
        assert_eq!(
            estimator.time_to_full(99.2, 99.8, Some(500_000), None).unwrap().into_seconds(),
            55
        );

        // Test out of bounds SOC/last ratio
        assert_eq!(
            estimator.time_to_full(
                100.0,
                90.0, // Error: last < soc
                Some(500_000),
                None
            ),
            Err(TimeEstimatorError::InvalidRange)
        );

        // Test missing actual_current (None) yields MissingCurrent properly
        assert_eq!(
            estimator.time_to_full(
                50.0, 100.0, None, // Missing actual battery current
                None
            ),
            Err(TimeEstimatorError::MissingCurrent)
        );
    }

    #[fuchsia::test]
    fn test_charge_time_estimator_ratio() {
        let estimator = ChargeTimeEstimator::new(false);
        let ref_current =
            ChargeTimeEstimator::get_static_reference_current_ua(100.0, None).unwrap();

        // Base case with ref current: should match None
        assert_eq!(
            estimator.time_to_full(99.0, 100.0, Some(ref_current), None).unwrap().into_seconds(),
            92
        );

        // Half current -> double time: 92 * (100 / 0.5) / 100 = 184
        let implied_99 = estimator.get_implied_ref_current_ua(99).unwrap();
        assert_eq!(
            estimator.time_to_full(99.0, 100.0, Some(implied_99 / 2), None).unwrap().into_seconds(),
            184
        );

        // Negative current -> returns Err instead of falling back to base case
        assert_eq!(
            estimator.time_to_full(99.0, 100.0, Some(-100), None),
            Err(TimeEstimatorError::NonPositiveCurrent)
        );

        // Zero current -> returns Err instead of falling back to base case
        assert_eq!(
            estimator.time_to_full(99.0, 100.0, Some(0), None),
            Err(TimeEstimatorError::NonPositiveCurrent)
        );

        // Very high current -> capped at max cc_max meaning ratio clamped at 1.0. Time remains 92s.
        assert_eq!(
            estimator.time_to_full(99.0, 100.0, Some(implied_99 * 2), None).unwrap().into_seconds(),
            92
        );
    }

    #[fuchsia::test]
    fn test_calculate_time_to_full() {
        let mut polisher = Polisher::new();

        // Test None
        let mut info = fpower::BatteryInfo {
            charge_status: Some(fpower::ChargeStatus::Charging),
            charge_source: Some(fpower::ChargeSource::Usb),
            ..Default::default()
        };
        polisher.calculate_time_to_full(
            info.level_percent,
            info.level_percent,
            info.charge_status,
            &mut info,
        );
        assert_eq!(info.time_remaining, Some(fpower::TimeRemaining::Indeterminate(0)),);

        // Test glitched negative current
        info = new_info(50.0, fpower::ChargeStatus::Charging);
        info.average_charging_current_ua = Some(-1);
        polisher.calculate_time_to_full(
            info.level_percent,
            info.level_percent,
            info.charge_status,
            &mut info,
        );
        assert_eq!(info.time_remaining, Some(fpower::TimeRemaining::Indeterminate(0)));

        // Test 50%
        let expected_50_nanos = 2492 * NANOS_PER_SEC;
        info = new_info(50.0, fpower::ChargeStatus::Charging);
        info.average_charging_current_ua =
            Some(ChargeTimeEstimator::get_static_reference_current_ua(50.0, None).unwrap());
        polisher.calculate_time_to_full(
            info.level_percent,
            info.level_percent,
            info.charge_status,
            &mut info,
        );
        assert_eq!(
            info.time_remaining,
            Some(fpower::TimeRemaining::FullCharge(expected_50_nanos)),
            "At 50%, time remaining should be 2492 seconds."
        );

        // Test 100%
        info = new_info(100.0, fpower::ChargeStatus::Charging);
        info.average_charging_current_ua = None;
        polisher.calculate_time_to_full(
            info.level_percent,
            info.level_percent,
            info.charge_status,
            &mut info,
        );
        assert_eq!(
            info.time_remaining,
            Some(fpower::TimeRemaining::FullCharge(0)),
            "At 100%, time remaining should be 0 seconds."
        );
    }

    #[fuchsia::test]
    fn test_calculate_time_to_full_with_current_limits() {
        let mut polisher = Polisher::new();

        // Level 50%, temperature 25C (25000 mc)
        // From get_reference_current_ua:
        // temp_mc = 25000 -> row_idx = 2 (20-42C)
        // level = 50.0 -> col_idx = 0 (< 84%)
        // CHG_CC_LIMITS_UA[2][0] = 500_000 uA
        let ref_current_ua = 500_000;

        // Actual current is half of ref current (ratio = 50)
        let actual_current_ua = ref_current_ua / 2;

        let mut info = new_info(50.0, fpower::ChargeStatus::Charging);
        info.temperature_mc = Some(25_000);
        info.average_charging_current_ua = Some(actual_current_ua);

        polisher.calculate_time_to_full(
            info.level_percent,
            info.level_percent,
            info.charge_status,
            &mut info,
        );

        // At 50% with an actual current of 250,000uA:
        // - 50-78% (32 seconds): implied_cc=472.5mA, ratio=1.89. Total: 29 * 32s * 1.89 = 1753.92s
        // - 79-86% (56 seconds): implied_cc=270mA, ratio=1.08. Total: 8 * 56s * 1.08 = 483.84s
        // - 87-96% (84 seconds): implied_cc=180mA, ratio=1.0 (clamped). Total: 10 * 84s = 840s
        // - 97-99% (92 seconds): implied_cc=164mA, ratio=1.0 (clamped). Total: 3 * 92s = 276s
        // Total expected time: 1753.92 + 483.84 + 840 + 276 = 3353.76s = 3353s (result of as i64)
        let expected_seconds = 3353;
        let expected_nanos = expected_seconds * NANOS_PER_SEC;

        assert_eq!(
            info.time_remaining,
            Some(fpower::TimeRemaining::FullCharge(expected_nanos)),
            "At 50% with an actual current of 250mA, time remaining should be 3353s."
        );
    }

    #[fuchsia::test]
    fn test_uicurve_map_and_set_midpoint() {
        let mut curve = CurveMapper::default_for_test().chg_curve_default();
        CurveMapper::set_midpoint(&mut curve, 98.0, 100.0);

        assert_eq!(curve[1].real, 98.0);
        assert_eq!(curve[1].ui, 100.0);
    }

    #[fuchsia::test]
    fn test_interpolate() {
        let p1 = CurvePoint { real: 0.0, ui: 0.0 };
        let p2 = CurvePoint { real: 100.0, ui: 100.0 };

        // Midpoint
        assert_eq!(CurvePoint::interpolate(&p1, &p2, 50.0), 50.0);

        // Exact match with points
        assert_eq!(CurvePoint::interpolate(&p1, &p2, 0.0), 0.0);
        assert_eq!(CurvePoint::interpolate(&p1, &p2, 100.0), 100.0);

        // Different slope
        let p3 = CurvePoint { real: 10.0, ui: 0.0 };
        let p4 = CurvePoint { real: 90.0, ui: 100.0 };
        // slope = (100 - 0) / (90 - 10) = 100 / 80 = 1.25
        // for x = 30: 0 + 1.25 * (30 - 10) = 1.25 * 20 = 25.0
        assert_eq!(CurvePoint::interpolate(&p3, &p4, 30.0), 25.0);

        // dx == 0 case
        let p5 = CurvePoint { real: 50.0, ui: 50.0 };
        let p6 = CurvePoint { real: 50.0, ui: 60.0 };
        assert_eq!(CurvePoint::interpolate(&p5, &p6, 50.0), 50.0);
    }

    #[fuchsia::test]
    fn test_update_curve_state() {
        let mut mapper = CurveMapper::default_for_test();
        let chg_curve_default = mapper.chg_curve_default();

        // Initially CHG curve
        assert_eq!(mapper.current_curve, chg_curve_default);

        // No state change when transition is None
        mapper.update_curve_state(PlugTransition::None, 50.0, 50.0, None);
        assert_eq!(mapper.current_curve, chg_curve_default);

        // Connect (PluggedIn)
        // It should set the midpoint of the curve at real=50.0, ui=50.0
        mapper.update_curve_state(PlugTransition::PluggedIn, 50.0, 50.0, None);
        assert_eq!(mapper.current_curve[1].real, 50.0);
        assert_eq!(mapper.current_curve[1].ui, 50.0);

        // Disconnect when not full (Unplugged)
        mapper.update_curve_state(PlugTransition::Unplugged, 60.0, 60.0, None);
        assert_eq!(mapper.current_curve[1].real, 60.0);
        assert_eq!(mapper.current_curve[1].ui, 60.0);

        // Disconnect when full (Unplugged)
        // scaled_real_soc = 95.0, current_ui_soc = 100.0
        // new_midpoint = (95.0.max(95.0) - 2.0) = 93.0
        mapper.update_curve_state(PlugTransition::Unplugged, 95.0, 100.0, Some(2.0));
        assert_eq!(mapper.current_curve[1].real, 93.0);
        assert_eq!(mapper.current_curve[1].ui, 100.0);

        // Disconnect when full (Unplugged) with default ssoc_delta (3.0)
        // scaled_real_soc = 95.0, current_ui_soc = 100.0
        // new_midpoint = (95.0.max(95.0) - 3.0) = 92.0
        mapper.update_curve_state(PlugTransition::Unplugged, 95.0, 100.0, None);
        assert_eq!(mapper.current_curve[1].real, 92.0);
        assert_eq!(mapper.current_curve[1].ui, 100.0);
    }

    #[fuchsia::test]
    fn test_set_midpoint_guard() {
        let mut curve = CurveMapper::default_for_test().chg_curve_default();
        let original_mid_point = curve[1].real;

        // Force curve[2].real to 90.0
        curve[2].real = 90.0;

        // Attempt to set midpoint at real=95.0.
        // Reality check: 95.0 > 90.0 (curve[2].real).
        // The guard in set_midpoint should trigger and return early.
        CurveMapper::set_midpoint(&mut curve, 95.0, 95.0);

        // Verify that NO change occurred because the guard blocked it
        assert_eq!(curve[1].real, original_mid_point);
        assert_eq!(curve[2].real, 90.0);
    }

    #[fuchsia::test]
    fn test_set_midpoint_valid() {
        let mut curve = CurveMapper::default_for_test().chg_curve_default();

        // Set midpoint at a valid point (within 15.0 and 100.0)
        CurveMapper::set_midpoint(&mut curve, 77.0, 77.0);

        assert_eq!(curve[1].real, 77.0);
        assert_eq!(curve[1].ui, 77.0);
    }

    #[fuchsia::test]
    fn test_apply_spoofing() {
        let mut polisher = Polisher::new();

        let mut info = fpower::BatteryInfo {
            status: Some(fpower::BatteryStatus::Ok),
            charge_status: Some(fpower::ChargeStatus::Discharging), // off charger
            ..Default::default()
        };

        // First run, off-charger
        polisher.last_is_plugged_in = Some(false);
        polisher.last_rate_limited_level = Some(50.0);

        let level = polisher.apply_spoofing(&info, Some(50.0));
        assert_eq!(level, Some(50.0));

        // Now connect
        info.charge_status = Some(fpower::ChargeStatus::Charging);
        info.charge_source = Some(fpower::ChargeSource::Usb);
        // We simulated last_is_plugged_in = false and last_rate_limited_level = 50.0
        let level = polisher.apply_spoofing(&info, Some(60.0));
        assert_eq!(level, Some(50.0));

        // It should set midpoint at real=60.0, ui=prev_RL (50.0)
        assert_eq!(polisher.curve_mapper.current_curve[1].real, 60.0);
        assert_eq!(polisher.curve_mapper.current_curve[1].ui, 50.0);

        // Now test Full state spoofing
        info.charge_status = Some(fpower::ChargeStatus::Full);
        let level = polisher.apply_spoofing(&info, Some(95.0));
        assert_eq!(level, Some(100.0));
        // It should set midpoint to FULL (real=95, ui=100)
        assert_eq!(polisher.curve_mapper.current_curve[1].real, 95.0);
        assert_eq!(polisher.curve_mapper.current_curve[1].ui, 100.0);
    }

    fn seconds_to_nanoseconds(sec: TimeStampNs) -> TimeStampNs {
        sec * NANOS_PER_SEC
    }

    /// Verifies `RateLimiter::is_limiting` for an update at the timestamp of the last one, which
    /// is not applied, and after a reset.
    #[fuchsia::test]
    fn test_rate_limiter_is_limiting_without_time_passing_and_after_reset() {
        let mut rl = RateLimiter::new(0.125);
        let t0: TimeStampNs = seconds_to_nanoseconds(100);
        rl.apply_rate_limit(50.0, false, t0);
        assert!(!rl.is_limiting);

        // While discharging the target cannot rise, so the level is at its target.
        assert_eq!(rl.apply_rate_limit(55.0, false, t0), 50.0);
        assert!(!rl.is_limiting);

        // A drop cannot be applied before time has passed, which leaves the level short of it.
        assert_eq!(rl.apply_rate_limit(40.0, false, t0), 50.0);
        assert!(rl.is_limiting);

        rl.reset();
        assert!(!rl.is_limiting);
    }

    #[fuchsia::test]
    fn test_rate_limiter_advances() {
        // Pick a better rate: 2% / 16 seconds
        let mut rl = RateLimiter::new(0.125);

        let t0: TimeStampNs = seconds_to_nanoseconds(100);
        let initial_level: f32 = 50.0;
        rl.apply_rate_limit(initial_level, true, t0);

        // Advance time by 24 seconds with a huge jump to 100.
        let t1: TimeStampNs = seconds_to_nanoseconds(124);
        let target_level: f32 = 100.0;

        // Max change allowed: (2.0 / 16.0) * 24.0 = 3.0%
        let result = rl.apply_rate_limit(target_level, true, t1);

        // The level should move by the Max Allowed Delta: 50.0 + 3.0
        assert_eq!(result, 53.0, "Level should advance by 3.0% in 24 seconds.");
        assert!(rl.is_limiting, "The level is still short of its target.");
        assert_eq!(
            rl.rl_ssoc_last_update,
            seconds_to_nanoseconds(124),
            "Last update time should be 124."
        );
        assert_eq!(rl.rl_current_level, 53.0);

        // Advance time by 32 seconds with a small jump by 1%
        let t2: TimeStampNs = seconds_to_nanoseconds(156);
        let target_level: f32 = 54.0;

        let result = rl.apply_rate_limit(target_level, true, t2);

        assert_eq!(result, 54.0, "Level should advance by 1.0% in 32 seconds.");
        assert!(!rl.is_limiting, "The level has reached its target.");
        assert_eq!(
            rl.rl_ssoc_last_update,
            seconds_to_nanoseconds(156),
            "Last update time should be 156."
        );
        assert_eq!(rl.rl_current_level, 54.0);

        // Advance time by 16 seconds with a small drop by 1%
        let t3: TimeStampNs = seconds_to_nanoseconds(172);
        let target_level: f32 = 53.0;

        let result = rl.apply_rate_limit(target_level, false, t3);

        assert_eq!(result, 53.0, "Level should advance by -1.0% in 16 seconds.");
        assert_eq!(
            rl.rl_ssoc_last_update,
            seconds_to_nanoseconds(172),
            "Last update time should be 172."
        );
        assert_eq!(rl.rl_current_level, 53.0);

        // Advance time by 16 seconds with a large drop by 10%
        let t3: TimeStampNs = seconds_to_nanoseconds(188);
        let target_level: f32 = 43.0;

        let result = rl.apply_rate_limit(target_level, false, t3);

        assert_eq!(result, 51.0, "Level should advance by -2.0% in 16 seconds.");
        assert_eq!(
            rl.rl_ssoc_last_update,
            seconds_to_nanoseconds(188),
            "Last update time should be 188."
        );
        assert_eq!(rl.rl_current_level, 51.0);

        // Advance time by 16 seconds with a fluctuation.
        let t3: TimeStampNs = seconds_to_nanoseconds(204);
        let target_level: f32 = 50.0;

        let result = rl.apply_rate_limit(target_level, false, t3);

        assert_eq!(result, 49.0, "Level should advance by -2.0% in 16 seconds.");
        assert_eq!(
            rl.rl_ssoc_last_update,
            seconds_to_nanoseconds(204),
            "Last update time should be 172."
        );
        assert_eq!(rl.rl_current_level, 49.0);
    }

    #[fuchsia::test]
    fn test_rate_limiter_called_by_polisher() {
        let mut polisher = Polisher::new();

        let initial_level = 51.5;
        let mut incoming_info = new_info(initial_level, fpower::ChargeStatus::Charging);
        incoming_info.timestamp = Some(0);

        let info = polisher.polish_info(incoming_info);
        let initial_scaled_level = InitialScaler::scale_level_with_offset(
            initial_level,
            polisher.config.shutdown_offset_percent,
        );
        assert_matches!(info.level_percent, Some(p) if (p - initial_scaled_level).abs() < f32::EPSILON);

        let t0_s = 30;
        let t0: TimeStampNs = seconds_to_nanoseconds(t0_s);
        let new_level: f32 = 60.0;
        let mut incoming_info = new_info(new_level, fpower::ChargeStatus::Charging);
        incoming_info.timestamp = Some(t0);

        let info = polisher.polish_info(incoming_info);
        let expected_level2 = initial_scaled_level
            + t0_s as f32 * polisher.config.rl_max_delta_soc.unwrap()
                / polisher.config.rl_max_time_s.unwrap();
        assert_matches!(info.level_percent, Some(level) if expected_level2 == level);
    }

    #[fuchsia::test]
    fn test_polish_info_for_full_cycle() {
        let mut polisher = Polisher::new_with_battery_manager_config(crate::BatteryManagerConfig {
            shutdown_offset_percent: 3.0,
            ..crate::BatteryManagerConfig::default_for_test()
        });
        // Establish that we are charging.
        let info = polisher.polish_info(new_info(95.0, fpower::ChargeStatus::Charging));
        assert_eq!(
            polisher.curve_mapper.current_curve,
            CurveMapper::default_for_test().chg_curve_default()
        );
        let expected_real = InitialScaler::scale_level_with_offset(95.0, 3.0);
        assert_matches!(info.level_percent, Some(p) if (p - expected_real).abs() < f32::EPSILON);

        // Reaching 100%, then unplug. Real is 96%, but since previous UI was 100% and
        // we disconnected, we set midpoint.
        let _ = polisher.polish_info(new_info(100.0, fpower::ChargeStatus::Full));
        let info = polisher.polish_info(new_info(96.0, fpower::ChargeStatus::Discharging));

        // Since disconnect happened from 100% UI, it sets the midpoint at real = 96.0 - 2.0 = 94.0.
        // Curve will become [(15, 15), (94, 100), (100, 100)].
        assert_eq!(polisher.curve_mapper.current_curve[1].real, 94.0);
        assert_eq!(polisher.curve_mapper.current_curve[1].ui, 100.0);

        // UI level should be interpolated between 94 (100%) and 100 (100%), so for real=96, UI=100.0
        assert_matches!(info.level_percent, Some(p) if (p - 100.0).abs() < f32::EPSILON);

        // Drop to 90% (real)
        let info = polisher.polish_info(new_info(90.0, fpower::ChargeStatus::Discharging));
        // It's below the midpoint 94, so interpolates between 15,15 and 94,100 (~95.7), and the
        // reported level is rounded half up to an integer.
        let curve_level = polisher.curve_mapper.ssoc_uicurve_map(90.0);
        assert!(curve_level.fract() != 0.0, "expected a fractional curve level, got {curve_level}");
        let expected_level = Polisher::round_reported_level(curve_level);
        assert_eq!(expected_level, 96.0);
        assert_matches!(info.level_percent, Some(p) if (p - expected_level).abs() < f32::EPSILON);
        // The state kept for the next cycle (used for curve splicing) is still the unrounded level.
        assert_matches!(polisher.last_rate_limited_level,
            Some(p) if (p - curve_level).abs() < f32::EPSILON);

        // Back to Unmodified behavior?
        // Map function naturally maps real=12.0 to ui=12.0 since it's below curve[0].real (15.0).
        let info = polisher.polish_info(new_info(14.0, fpower::ChargeStatus::Discharging));
        assert_matches!(info.level_percent, Some(p) if (p - 12.0).abs() < f32::EPSILON);
    }

    /// Verifies that `Full` stays latched on the discharge curve through `NotCharging` (rest)
    /// and `Charging` (recharge) while external power remains attached and the curve output
    /// rounds to 100%, and releases when unpowered, unknown, or degraded battery status occurs.
    #[fuchsia::test]
    fn test_curve_driven_full_latch_release_conditions() {
        const FULL_LEVEL: f32 = 100.0;
        const RESTING_LEVEL: f32 = 96.0;

        let mut polisher = Polisher::new();
        let online_info = |level: f32, status: fpower::ChargeStatus| {
            let mut info = new_info(level, status);
            info.charge_source = Some(fpower::ChargeSource::Usb);
            info
        };

        // Not latched initially: statuses pass through.
        let info =
            polisher.polish_info(online_info(RESTING_LEVEL, fpower::ChargeStatus::NotCharging));
        assert_eq!(info.charge_status, Some(fpower::ChargeStatus::NotCharging));
        assert!(!polisher.full_latched);

        // Entering Full latches on the discharge curve.
        let info = polisher.polish_info(new_info(FULL_LEVEL, fpower::ChargeStatus::Full));
        assert_eq!(info.charge_status, Some(fpower::ChargeStatus::Full));
        assert!(polisher.full_latched);
        assert_eq!(
            polisher.curve_mapper.current_curve,
            CurveMapper::default_for_test().discharge_curve_default()
        );

        // Held through rest (NotCharging) and recharge (Charging) while level rounds to 100%.
        let info =
            polisher.polish_info(online_info(RESTING_LEVEL, fpower::ChargeStatus::NotCharging));
        assert_eq!(info.charge_status, Some(fpower::ChargeStatus::Full));
        assert!(polisher.full_latched);

        let info = polisher.polish_info(new_info(RESTING_LEVEL, fpower::ChargeStatus::Charging));
        assert_eq!(info.charge_status, Some(fpower::ChargeStatus::Full));
        assert!(polisher.full_latched);

        // Released by removing power (Discharging).
        let _ = polisher.polish_info(new_info(FULL_LEVEL, fpower::ChargeStatus::Full));
        assert!(polisher.full_latched);
        let info = polisher.polish_info(new_info(RESTING_LEVEL, fpower::ChargeStatus::Discharging));
        assert_eq!(info.charge_status, Some(fpower::ChargeStatus::Discharging));
        assert!(!polisher.full_latched);

        // Released by unknown status while online.
        let _ = polisher.polish_info(new_info(FULL_LEVEL, fpower::ChargeStatus::Full));
        assert!(polisher.full_latched);
        let info = polisher.polish_info(online_info(RESTING_LEVEL, fpower::ChargeStatus::Unknown));
        assert_eq!(info.charge_status, Some(fpower::ChargeStatus::Unknown));
        assert!(!polisher.full_latched);

        // Released by invalid charge source (None or Unknown).
        for invalid_source in [fpower::ChargeSource::None, fpower::ChargeSource::Unknown] {
            let _ = polisher.polish_info(new_info(FULL_LEVEL, fpower::ChargeStatus::Full));
            assert!(polisher.full_latched);
            let mut info = new_info(RESTING_LEVEL, fpower::ChargeStatus::NotCharging);
            info.charge_source = Some(invalid_source);
            let polished = polisher.polish_info(info);
            assert_eq!(polished.charge_status, Some(fpower::ChargeStatus::NotCharging));
            assert!(!polisher.full_latched);
        }

        // Released by invalid battery status (NotPresent or NotAvailable).
        for invalid_status in
            [fpower::BatteryStatus::NotPresent, fpower::BatteryStatus::NotAvailable]
        {
            let _ = polisher.polish_info(new_info(FULL_LEVEL, fpower::ChargeStatus::Full));
            assert!(polisher.full_latched);
            let mut info = online_info(RESTING_LEVEL, fpower::ChargeStatus::NotCharging);
            info.status = Some(invalid_status);
            let polished = polisher.polish_info(info);
            assert_eq!(polished.charge_status, Some(fpower::ChargeStatus::NotCharging));
            assert!(!polisher.full_latched);
        }
    }

    /// Verifies that entering `Full` switches to the discharge curve, holds 100% UI level across
    /// rest and recharge cycles, and drops smoothly via the rate limiter when SOC drifts below
    /// the discharge curve's 100% rounding threshold while still plugged in.
    #[fuchsia::test]
    fn test_polish_info_full_latch_tracks_discharge_curve() {
        const OFFSET: f32 = 3.0;
        const PRE_FULL_LEVEL: f32 = 95.0;
        const FULL_LEVEL: f32 = 100.0;
        const DRIFT_LEVEL_1: f32 = 99.0;
        const RESTING_LEVEL: f32 = 96.0;
        const RECHARGE_LEVEL: f32 = 96.0;
        const BELOW_ROUNDING_LEVEL: f32 = 85.0;
        const STEP_S: TimeStampNs = 60;

        let config = crate::BatteryManagerConfig {
            shutdown_offset_percent: OFFSET,
            ..crate::BatteryManagerConfig::default_for_test()
        };
        let rate_limit_step =
            config.rl_max_delta_soc.unwrap() / config.rl_max_time_s.unwrap() * STEP_S as f32;
        let mut polisher = Polisher::new_with_battery_manager_config(config);
        let mut timestamp = 0;
        let mut polish = |polisher: &mut Polisher, level: f32, status: fpower::ChargeStatus| {
            timestamp += seconds_to_nanoseconds(STEP_S);
            let mut info = new_info(level, status);
            info.timestamp = Some(timestamp);
            if status != fpower::ChargeStatus::Discharging {
                info.charge_source = Some(fpower::ChargeSource::Usb);
            }
            polisher.polish_info(info)
        };

        let _ = polish(&mut polisher, PRE_FULL_LEVEL, fpower::ChargeStatus::Charging);
        assert!(!polisher.full_latched);

        for (level, status) in [
            (FULL_LEVEL, fpower::ChargeStatus::Full),
            (DRIFT_LEVEL_1, fpower::ChargeStatus::Full),
            (RESTING_LEVEL, fpower::ChargeStatus::NotCharging),
            (RECHARGE_LEVEL, fpower::ChargeStatus::Charging),
        ] {
            let info = polish(&mut polisher, level, status);
            assert!(polisher.full_latched);
            assert_eq!(info.charge_status, Some(fpower::ChargeStatus::Full));
            assert_eq!(info.level_percent, Some(FULL_LEVEL));
            assert_eq!(info.time_remaining, Some(fpower::TimeRemaining::FullCharge(0)));
            assert_eq!(
                polisher.curve_mapper.current_curve,
                CurveMapper::default_for_test().discharge_curve_default()
            );
        }

        // Dropping below the discharge curve's 100% rounding threshold while still plugged in
        // releases the latch and the UI level drops by one rate-limiter step.
        let post_curve = polisher
            .curve_mapper
            .ssoc_uicurve_map(InitialScaler::scale_level_with_offset(BELOW_ROUNDING_LEVEL, OFFSET));
        assert!(FULL_LEVEL - post_curve > rate_limit_step, "release must be rate limited");
        let info = polish(&mut polisher, BELOW_ROUNDING_LEVEL, fpower::ChargeStatus::Charging);
        assert!(!polisher.full_latched);
        assert_eq!(info.charge_status, Some(fpower::ChargeStatus::Charging));
        assert_eq!(
            info.level_percent,
            Some(Polisher::round_reported_level(FULL_LEVEL - rate_limit_step))
        );
    }

    /// Verifies that `Full` without a charge source (a provider that reports no source) still
    /// splices the UI curve to 100%, and the latch clears on the next status without a source.
    #[fuchsia::test]
    fn test_full_without_source_still_splices_to_full() {
        const FULL_LEVEL: f32 = 97.0;
        let mut polisher = Polisher::new();
        let mut info = new_info(FULL_LEVEL, fpower::ChargeStatus::Full);
        info.charge_source = Some(fpower::ChargeSource::None);
        let info = polisher.polish_info(info);
        assert!(polisher.full_latched);
        assert_eq!(info.charge_status, Some(fpower::ChargeStatus::Full));
        assert_eq!(info.level_percent, Some(CurveMapper::SSOC_FULL));
        assert_eq!(polisher.curve_mapper.current_curve[1].ui, CurveMapper::SSOC_FULL);

        let info = polisher.polish_info(new_info(FULL_LEVEL, fpower::ChargeStatus::NotCharging));
        assert!(!polisher.full_latched);
        assert_eq!(info.charge_status, Some(fpower::ChargeStatus::NotCharging));
    }

    #[fuchsia::test]
    fn test_polish_info() {
        let mut polisher = Polisher::new_with_battery_manager_config(crate::BatteryManagerConfig {
            shutdown_offset_percent: 3.0,
            ..crate::BatteryManagerConfig::default_for_test()
        });

        // Test when level_percent = shutdown offset (3.0)
        let mut info = fpower::BatteryInfo {
            level_percent: Some(3.0),
            charge_status: Some(fpower::ChargeStatus::Discharging),
            charge_source: Some(fpower::ChargeSource::Usb),
            ..Default::default()
        };
        info = polisher.polish_info(info);
        assert_eq!(info.level_percent, Some(0.0));
        assert_eq!(info.level_status, Some(fpower::LevelStatus::Critical));

        // Test a dead battery
        info.level_percent = Some(0.0);
        info.charge_status = Some(fpower::ChargeStatus::Charging);
        info = polisher.polish_info(info);
        assert_eq!(info.level_status, Some(fpower::LevelStatus::Low));

        // Test a battery that is charging
        info.level_percent = Some(10.0);
        info.charge_status = Some(fpower::ChargeStatus::Charging);
        info = polisher.polish_info(info);
        assert_eq!(info.level_status, Some(fpower::LevelStatus::Low));

        info.level_percent = Some(49.0);
        info.charge_status = Some(fpower::ChargeStatus::Charging);
        info = polisher.polish_info(info);
        assert_eq!(info.level_status, Some(fpower::LevelStatus::Warning));

        info.level_percent = Some(49.0);
        info.charge_status = Some(fpower::ChargeStatus::Discharging);
        info = polisher.polish_info(info);
        assert_eq!(info.level_status, Some(fpower::LevelStatus::Warning));

        info.level_percent = Some(83.0);
        info.charge_status = Some(fpower::ChargeStatus::Charging);
        info.average_charging_current_ua =
            Some(ChargeTimeEstimator::get_static_reference_current_ua(83.0, None).unwrap());
        info = polisher.polish_info(info);
        assert_eq!(info.level_status, Some(fpower::LevelStatus::Ok));
        // Expected nanoseconds (1432 seconds * 1,000,000,000 nanos/sec)
        const EXPECTED_NANOS: i64 = 1_340_000_000_000;
        assert_eq!(info.time_remaining, Some(fpower::TimeRemaining::FullCharge(EXPECTED_NANOS)));

        // Test when level_percent = 100%
        info.level_percent = Some(100.0);
        info = polisher.polish_info(info);
        assert_eq!(info.level_percent, Some(100.0));
        assert_eq!(info.level_status, Some(fpower::LevelStatus::Ok));
        assert_eq!(
            info.time_remaining,
            Some(fpower::TimeRemaining::FullCharge(0)),
            "When level is 100%, time_remaining must be set to FullCharge(0)."
        );
    }

    /// b/570057072: with no shutdown offset, a fuel gauge that reports fractional percentages
    /// must be able to reach 0% / Critical before the hardware cuts off, and the reported level
    /// must be an integer so that clients don't have to round it themselves.
    #[fuchsia::test]
    fn test_polish_info_fractional_level_without_offset() {
        let mut polisher = Polisher::new_with_battery_manager_config(crate::BatteryManagerConfig {
            shutdown_offset_percent: 0.0,
            ..Default::default()
        });
        let mut timestamp: zx::sys::zx_time_t = 0;
        let mut discharge = |polisher: &mut Polisher, level: f32| {
            timestamp += 60 * NANOS_PER_SEC;
            let mut info = new_info(level, fpower::ChargeStatus::Discharging);
            info.timestamp = Some(timestamp);
            polisher.polish_info(info)
        };

        // Levels are reported as integers, rounded half up.
        let info = discharge(&mut polisher, 50.25);
        assert_eq!(info.level_percent, Some(50.0));
        assert_eq!(info.level_status, Some(fpower::LevelStatus::Warning));
        let info = discharge(&mut polisher, 1.5);
        assert_eq!(info.level_percent, Some(2.0));
        assert_eq!(info.level_status, Some(fpower::LevelStatus::Low));

        // 225/256 = 0.87890625%: reporting 1% for it is correct (nearest integer)...
        let info = discharge(&mut polisher, 0.87890625);
        assert_eq!(info.level_percent, Some(1.0));
        assert_eq!(info.level_status, Some(fpower::LevelStatus::Low));

        // ...but once the gauge drops below 0.5% the device must report 0% / Critical. The
        // previous ceil() in the scaler made that impossible until the gauge reported exactly 0.
        let info = discharge(&mut polisher, 0.49);
        assert_eq!(info.level_percent, Some(0.0));
        assert_eq!(info.level_status, Some(fpower::LevelStatus::Critical));
        let info = discharge(&mut polisher, 0.0);
        assert_eq!(info.level_percent, Some(0.0));
        assert_eq!(info.level_status, Some(fpower::LevelStatus::Critical));
    }

    #[fuchsia::test]
    fn test_polish_info_rounds_up_to_full_without_offset() {
        let mut polisher = Polisher::new_with_battery_manager_config(crate::BatteryManagerConfig {
            shutdown_offset_percent: 0.0,
            ..Default::default()
        });
        let mut info = new_info(99.5, fpower::ChargeStatus::Charging);
        info.timestamp = Some(NANOS_PER_SEC);
        let info = polisher.polish_info(info);
        // 99.5% rounds up to 100%, which is reported as full.
        assert_eq!(info.level_percent, Some(100.0));
        assert_eq!(info.level_status, Some(fpower::LevelStatus::Ok));
        assert_eq!(info.time_remaining, Some(fpower::TimeRemaining::FullCharge(0)));
    }

    /// Edge case: when `rate_limited_soc` is in `[99.5, 100.0)` (e.g. 99.6%), `polish_info`
    /// rounds `reported_soc` to 100.0% and reports `FullCharge(0)`. If the user unplugs at that
    /// point, `CurveMapper::update_curve_state` must treat the UI as full and splice the discharge
    /// curve at `(scaled_real_soc.max(95.0) - ssoc_delta, 100.0)` so 100% is held across
    /// `ssoc_delta`.
    #[fuchsia::test]
    fn test_unplug_at_rounded_full_holds_100_across_ssoc_delta() {
        let mut polisher = Polisher::new_with_battery_manager_config(crate::BatteryManagerConfig {
            shutdown_offset_percent: 0.0,
            ssoc_delta: Some(2.0),
            ..Default::default()
        });

        // 1. Charging at 99.6%: reported UI level is 100% and TTF is FullCharge(0).
        let mut info = new_info(99.6, fpower::ChargeStatus::Charging);
        info.timestamp = Some(NANOS_PER_SEC);
        let info = polisher.polish_info(info);
        assert_eq!(info.level_percent, Some(100.0));
        assert_eq!(info.time_remaining, Some(fpower::TimeRemaining::FullCharge(0)));

        // 2. Unplug at 99.6%: because UI was 100%, the discharge curve should splice its midpoint
        // at (99.6 - 2.0, 100.0) = (97.6, 100.0).
        let mut info = new_info(99.6, fpower::ChargeStatus::Discharging);
        info.timestamp = Some(2 * NANOS_PER_SEC);
        let info = polisher.polish_info(info);
        assert_eq!(info.level_percent, Some(100.0));

        // 3. Discharge to 98.4% (1.2% drop, still above the 97.6% midpoint within ssoc_delta = 2%).
        let mut info = new_info(98.4, fpower::ChargeStatus::Discharging);
        info.timestamp = Some(60 * NANOS_PER_SEC);
        let info = polisher.polish_info(info);
        assert_eq!(
            info.level_percent,
            Some(100.0),
            "UI was showing 100% on unplug at 99.6%; at 98.4% (within ssoc_delta = 2.0%) it should still hold 100%"
        );
    }

    /// With `to_soc = 100.0`, at 99.49% (`reported_soc` = 99%) TTF integrates from 99.49% to
    /// 100.0% (`0.51 * 92s = 46s`), and once `reported_soc` rounds to 100% at 99.50% it short-
    /// circuits to `FullCharge(0)`.
    #[fuchsia::test]
    fn test_ttf_near_99_5_with_100_target() {
        let mut polisher = Polisher::new_with_battery_manager_config(crate::BatteryManagerConfig {
            shutdown_offset_percent: 0.0,
            ..crate::BatteryManagerConfig::default_for_test()
        });

        let mut info = new_info(99.49, fpower::ChargeStatus::Charging);
        info.timestamp = Some(NANOS_PER_SEC);
        info.present_charging_current_ua = Some(500_000);
        let info = polisher.polish_info(info);
        assert_eq!(info.level_percent, Some(99.0));
        assert_eq!(
            info.time_remaining,
            Some(fpower::TimeRemaining::FullCharge(46 * NANOS_PER_SEC))
        );

        let mut info = new_info(99.5, fpower::ChargeStatus::Charging);
        info.timestamp = Some(2 * NANOS_PER_SEC);
        info.present_charging_current_ua = Some(500_000);
        let info = polisher.polish_info(info);
        assert_eq!(info.level_percent, Some(100.0));
        assert_eq!(info.time_remaining, Some(fpower::TimeRemaining::FullCharge(0)));
    }

    /// Because core TTF estimation uses `scaled_real_soc` (`real_level`) rather than
    /// `rate_limited_soc`, when `scaled_real_soc` reaches 100.0% (`== to_soc`) while `RateLimiter`
    /// still holds `reported_soc` at 92.0%, `time_to_full(100.0, 100.0)` returns `FullCharge(0)`.
    #[fuchsia::test]
    fn test_ttf_uses_real_soc_when_rate_limited_below_100() {
        let mut polisher = Polisher::new_with_battery_manager_config(crate::BatteryManagerConfig {
            shutdown_offset_percent: 0.0,
            ..crate::BatteryManagerConfig::default_for_test()
        });

        // Start charging at 90% at t = 0.
        let mut info = new_info(90.0, fpower::ChargeStatus::Charging);
        info.timestamp = Some(0);
        info.present_charging_current_ua = Some(500_000);
        let info = polisher.polish_info(info);
        assert_eq!(info.level_percent, Some(90.0));

        // At t = 15s (max rate-limiter step = +2.0%), raw level jumps to 100.0%.
        // Reported UI level is rate-limited to 92.0%, while TTF uses `real_level` (100.0%).
        let mut info = new_info(100.0, fpower::ChargeStatus::Charging);
        info.timestamp = Some(15 * NANOS_PER_SEC);
        info.present_charging_current_ua = Some(500_000);
        let info = polisher.polish_info(info);
        assert_eq!(info.level_percent, Some(92.0));
        assert_eq!(info.time_remaining, Some(fpower::TimeRemaining::FullCharge(0)));
    }

    #[fuchsia::test]
    fn test_missing_config_returns_indeterminate_ttf() {
        let mut polisher =
            Polisher::new_with_battery_manager_config(crate::BatteryManagerConfig::default());
        let mut info = new_info(50.0, fpower::ChargeStatus::Charging);
        info.average_charging_current_ua = Some(500_000);
        polisher.calculate_time_to_full(
            info.level_percent,
            info.level_percent,
            info.charge_status,
            &mut info,
        );
        assert_eq!(info.time_remaining, Some(fpower::TimeRemaining::Indeterminate(0)));
    }

    #[fuchsia::test]
    fn test_actual_capacity() {
        let mut estimator = ChargeTimeEstimator::new(false);
        // Design capacity is 420,000 uAh. The base time for 99%->100% is 92s.
        let implied_99_design = estimator.get_implied_ref_current_ua(99).unwrap();

        // Time to full using design capacity (at exactly its own implied reference current)
        let duration_design = estimator
            .time_to_full(99.0, 100.0, Some(implied_99_design), None)
            .unwrap()
            .into_seconds();
        // Since current matches the implied reference, ratio is 1.0, so time is just base_elap (92s).
        assert_eq!(duration_design, 92);

        // Now set actual capacity to 450,000 uAh. Since the capacity is larger,
        // charging at the SAME current (implied_99_design) should take proportionally longer.
        // 450 / 420 * 92 = 98.57 -> 98 seconds.
        estimator.use_actual_capacity = true;
        estimator.set_actual_capacity(Some(450_000));

        let duration_actual = estimator
            .time_to_full(99.0, 100.0, Some(implied_99_design), None)
            .unwrap()
            .into_seconds();

        assert_eq!(duration_actual, 98);

        // Finally check fallback: if use_actual_capacity is true but actual_capacity_uah is None,
        // it should fall back to the design capacity implicitly and yield 92s again.
        estimator.set_actual_capacity(None);
        let duration_fallback = estimator
            .time_to_full(99.0, 100.0, Some(implied_99_design), None)
            .unwrap()
            .into_seconds();

        assert_eq!(duration_fallback, 92);
    }

    #[fuchsia::test]
    fn test_curve_mapper_direction_change_smoothness() {
        let mut polisher = Polisher::new();

        // Initial State: Full (triggers Spoofing)
        let info = polisher.polish_info(new_info(100.0, fpower::ChargeStatus::Full));
        assert_eq!(info.level_percent.unwrap(), 100.0);

        // Discharge down to 95% (Spoofing phase).
        let mut expected_ui = 100.0;
        for level in (95..100).rev() {
            let lvl = level as f32;
            let info = polisher.polish_info(new_info(lvl, fpower::ChargeStatus::Discharging));
            let curr_ui = info.level_percent.unwrap();
            assert!(curr_ui <= expected_ui);
            expected_ui = curr_ui;
        }

        // Drop to 94%
        let info_disch_res =
            polisher.polish_info(new_info(94.0, fpower::ChargeStatus::Discharging));

        // UI level should be higher than raw level during discharge from full
        let ui_level_discharging = info_disch_res.level_percent.unwrap();
        // Since we dropped 4% from 98%, UI interpolates between 98->100
        assert!(ui_level_discharging > 94.0, "UI level was {}", ui_level_discharging);

        // Switch back to Charging at 94%
        let info_charging_res =
            polisher.polish_info(new_info(94.0, fpower::ChargeStatus::Charging));

        let ui_level_charging = info_charging_res.level_percent.unwrap();

        // Now with splicing on direction change, it maintains continuity and doesn't snap to 94.0.
        // It should be equal to the level before direction change (ui_level_discharging).
        assert_eq!(ui_level_charging, ui_level_discharging);
    }

    #[fuchsia::test]
    fn test_average_current_smoothing_reduces_ttf_swings() {
        let mut polisher = Polisher::new();

        let mut info = fpower::BatteryInfo {
            level_percent: Some(50.0),
            charge_status: Some(fpower::ChargeStatus::Charging),
            charge_source: Some(fpower::ChargeSource::AcAdapter),
            average_charging_current_ua: Some(500_000),
            timestamp: Some(0),
            ..Default::default()
        };

        // At t = 0s
        polisher.polish_info(info.clone());

        // At t = 60s, stable current
        info.timestamp = Some(60 * NANOS_PER_SEC);
        polisher.polish_info(info.clone());

        // At t = 120s, stable current
        info.timestamp = Some(120 * NANOS_PER_SEC);
        let info3 = polisher.polish_info(info.clone());

        // At t = 180s, current suddenly drops to near zero
        info.timestamp = Some(180 * NANOS_PER_SEC);
        info.average_charging_current_ua = Some(100);
        let info4 = polisher.polish_info(info.clone());

        // Extract TTF estimates or fail the test if the enum is wrong
        let ttf3 = match info3.time_remaining {
            Some(fpower::TimeRemaining::FullCharge(t)) => t,
            _ => panic!("Expected FullCharge for info3, got {:?}", info3.time_remaining),
        };

        let ttf4 = match info4.time_remaining {
            Some(fpower::TimeRemaining::FullCharge(t)) => t,
            _ => panic!("Expected FullCharge for info4, got {:?}", info4.time_remaining),
        };

        assert!(ttf3 > 0, "TTF should be positive");
        assert!(ttf4 > 0, "TTF should be positive");

        // Without smoothing, dipping from 500,000uA to 100uA would make TTF spike by 5000x.
        // With 3 minutes of smoothing, the localized drop only increases the average slightly.
        // So the new TTF should be less than double the previous stable TTF.
        assert!(
            ttf4 < ttf3 * 2,
            "TTF spiked drastically despite smoothing! ttf3: {}, ttf4: {}",
            ttf3,
            ttf4
        );
    }

    #[fuchsia::test]
    fn test_state_transition_resumption_spike() {
        let mut polisher = Polisher::new();

        let mut info = fpower::BatteryInfo {
            level_percent: Some(50.0),
            charge_status: Some(fpower::ChargeStatus::NotCharging),
            charge_source: Some(fpower::ChargeSource::AcAdapter),
            average_charging_current_ua: Some(0),
            timestamp: Some(0),
            ..Default::default()
        };

        // At t = 0s, plugged in but NotCharging
        polisher.polish_info(info.clone());

        // Device sits idle for 1 hour (3600s)
        info.timestamp = Some(3600 * NANOS_PER_SEC);
        polisher.polish_info(info.clone());

        // After 1 hour, suddenly starts Charging
        // To test if the previous 3600s period of NotCharging is accumulated or dropped.
        info.timestamp = Some(3605 * NANOS_PER_SEC);
        info.charge_status = Some(fpower::ChargeStatus::Charging);
        info.average_charging_current_ua = Some(500_000);
        polisher.polish_info(info.clone());

        // Assert that the accumulator discarded the 3600s gap and only accumulated the time since
        // the transition. Since only 0 elapsed time has been legally accumulated (it just started),
        // the average time should be far below 60s, NO calculated average is available yet.
        assert!(
            polisher.estimator.tier_accumulated_time_ms < 60000, // 60s
            "Accumulator erroneously included the idle duration across the state transition!"
        );
    }

    #[fuchsia::test]
    fn test_charger_flap_detector_reports_repeated_flaps() {
        let mut detector = ChargerFlapDetector::default();

        // Three disconnects, each followed by a connect 20 ms later. The third flap starts
        // flapping.
        for cycle in 0..3 {
            let disconnect_ns = cycle * 2 * NANOS_PER_SEC;
            assert_eq!(
                detector.update(PlugTransition::Unplugged, disconnect_ns),
                ChargerFlapEvent::default()
            );
            assert!(!detector.flapping);
            assert_eq!(
                detector.update(PlugTransition::PluggedIn, disconnect_ns + 20_000_000),
                ChargerFlapEvent { flapped: true, started_flapping: cycle == 2 }
            );
        }
        assert_eq!(detector.flap_count, 3);
        assert!(detector.flapping);
        assert_eq!(
            detector.describe(Some(4 * NANOS_PER_SEC + 520_000_000)),
            "0.5s since charger connect, charger flapping"
        );

        // Flapping ends once a whole window passes without a flap.
        let window_ns = CHARGER_FLAP_REPORTING_WINDOW.into_nanos();
        detector.update(PlugTransition::None, 4 * NANOS_PER_SEC + window_ns);
        assert!(detector.flapping);
        detector.update(PlugTransition::None, 5 * NANOS_PER_SEC + window_ns);
        assert!(!detector.flapping);
        assert_eq!(detector.flap_count, 3);
    }

    #[fuchsia::test]
    fn test_charger_flap_detector_ignores_single_replug_and_slow_reconnect() {
        let mut detector = ChargerFlapDetector::default();
        assert_eq!(detector.describe(Some(0)), "charger connect time unknown");

        // A connect that follows no disconnect is not a flap.
        detector.update(PlugTransition::PluggedIn, 5 * NANOS_PER_SEC);
        assert_eq!(detector.flap_count, 0);

        // One quick replug is a flap, but is not reported as flapping.
        detector.update(PlugTransition::Unplugged, 10 * NANOS_PER_SEC);
        detector.update(PlugTransition::PluggedIn, 10 * NANOS_PER_SEC + 500_000_000);
        assert_eq!(detector.flap_count, 1);
        assert!(!detector.flapping);

        // A connect later than the maximum reconnect delay after the disconnect is not a flap.
        detector.update(PlugTransition::Unplugged, 20 * NANOS_PER_SEC);
        detector.update(
            PlugTransition::PluggedIn,
            20 * NANOS_PER_SEC + CHARGER_FLAP_MAX_RECONNECT_DELAY.into_nanos() + 1,
        );
        assert_eq!(detector.flap_count, 1);
        assert!(!detector.flapping);
        assert_eq!(detector.describe(Some(30 * NANOS_PER_SEC)), "9.0s since charger connect");
    }

    /// Flaps the charger three times, starting at `start_ns`, so that it counts as flapping.
    fn flap_three_times(detector: &mut ChargerFlapDetector, start_ns: i64) {
        for cycle in 0..3 {
            let disconnect_ns = start_ns + cycle * 2 * NANOS_PER_SEC;
            detector.update(PlugTransition::Unplugged, disconnect_ns);
            detector.update(PlugTransition::PluggedIn, disconnect_ns + 20_000_000);
        }
        assert!(detector.flapping);
    }

    #[fuchsia::test]
    fn test_charger_flap_detector_unplug_ends_flapping() {
        let mut detector = ChargerFlapDetector::default();
        let max_reconnect_delay_ns = CHARGER_FLAP_MAX_RECONNECT_DELAY.into_nanos();

        // A connect later than the maximum reconnect delay after a disconnect is a new charging
        // session, possibly on another charger: it is not flapping, well within the reporting
        // window of the earlier flaps.
        flap_three_times(&mut detector, 0);
        detector.update(PlugTransition::Unplugged, 10 * NANOS_PER_SEC);
        assert!(detector.flapping);
        assert_eq!(
            detector.update(PlugTransition::PluggedIn, 12 * NANOS_PER_SEC),
            ChargerFlapEvent::default()
        );
        assert!(!detector.flapping);
        assert_eq!(detector.describe(Some(12 * NANOS_PER_SEC)), "0.0s since charger connect");

        // One flap in the new session does not bring the earlier flaps back.
        detector.update(PlugTransition::Unplugged, 13 * NANOS_PER_SEC);
        assert_eq!(
            detector.update(PlugTransition::PluggedIn, 13 * NANOS_PER_SEC + 20_000_000),
            ChargerFlapEvent { flapped: true, started_flapping: false }
        );
        assert!(!detector.flapping);

        // Staying unplugged for longer than the maximum reconnect delay ends flapping too, on the
        // next update.
        flap_three_times(&mut detector, 20 * NANOS_PER_SEC);
        detector.update(PlugTransition::Unplugged, 30 * NANOS_PER_SEC);
        detector.update(PlugTransition::None, 30 * NANOS_PER_SEC + max_reconnect_delay_ns);
        assert!(detector.flapping);
        detector.update(PlugTransition::None, 30 * NANOS_PER_SEC + max_reconnect_delay_ns + 1);
        assert!(!detector.flapping);
        assert_eq!(detector.flap_count, 7);
    }

    #[fuchsia::test]
    fn test_charger_flap_detector_describes_charger_plugged_in_at_start() {
        let mut detector = ChargerFlapDetector::default();
        detector.record_plugged_in_at_start(5 * NANOS_PER_SEC);
        assert_eq!(detector.update(PlugTransition::None, 5 * NANOS_PER_SEC), Default::default());
        assert_eq!(detector.describe(Some(17 * NANOS_PER_SEC)), "plugged in since start 12.0s ago");
        assert_eq!(detector.describe(None), "charger connect time unknown");

        // A connect that battery-manager sees replaces it.
        detector.update(PlugTransition::Unplugged, 20 * NANOS_PER_SEC);
        detector.update(PlugTransition::PluggedIn, 25 * NANOS_PER_SEC);
        assert_eq!(detector.describe(Some(26 * NANOS_PER_SEC)), "1.0s since charger connect");
    }

    #[fuchsia::test]
    fn test_charger_flap_detector_tolerates_extreme_timestamps() {
        let mut detector = ChargerFlapDetector::default();

        // The elapsed times between these timestamps do not fit in an `i64`.
        detector.update(PlugTransition::Unplugged, i64::MIN);
        detector.update(PlugTransition::PluggedIn, i64::MAX);
        assert_eq!(detector.flap_count, 0);
        detector.update(PlugTransition::Unplugged, i64::MAX);
        detector.update(PlugTransition::PluggedIn, i64::MIN);
        assert_eq!(detector.flap_count, 0);
        assert!(!detector.flapping);
        assert_eq!(detector.describe(Some(i64::MAX)), "9223372036.9s since charger connect");
    }

    #[fuchsia::test]
    fn test_polish_info_counts_charger_flaps() {
        let mut polisher = Polisher::new();
        let plugged = fpower::BatteryInfo {
            level_percent: Some(50.0),
            charge_status: Some(fpower::ChargeStatus::Charging),
            charge_source: Some(fpower::ChargeSource::AcAdapter),
            present_charging_current_ua: Some(500_000),
            timestamp: Some(0),
            ..Default::default()
        };
        let unplugged = fpower::BatteryInfo {
            charge_status: Some(fpower::ChargeStatus::Discharging),
            charge_source: Some(fpower::ChargeSource::None),
            present_charging_current_ua: Some(-500_000),
            ..plugged.clone()
        };

        // The charger is plugged in on the first update.
        polisher.polish_info(plugged.clone());
        assert_eq!(polisher.charger_flap_event(), ChargerFlapEvent::default());
        assert_eq!(
            polisher.flap_detector.describe(Some(NANOS_PER_SEC / 2)),
            "plugged in since start 0.5s ago"
        );

        for cycle in 1..=3 {
            let disconnect_ns = cycle * NANOS_PER_SEC;
            polisher.polish_info(fpower::BatteryInfo {
                timestamp: Some(disconnect_ns),
                ..unplugged.clone()
            });
            assert_eq!(polisher.charger_flap_event(), ChargerFlapEvent::default());
            polisher.polish_info(fpower::BatteryInfo {
                timestamp: Some(disconnect_ns + 10_000_000),
                ..plugged.clone()
            });
            assert_eq!(
                polisher.charger_flap_event(),
                ChargerFlapEvent { flapped: true, started_flapping: cycle == 3 }
            );
            assert_eq!(polisher.flap_detector.flap_count, cycle as u64);
        }

        // The event is that of the last update only.
        polisher.polish_info(fpower::BatteryInfo {
            timestamp: Some(4 * NANOS_PER_SEC),
            ..plugged.clone()
        });
        assert_eq!(polisher.charger_flap_event(), ChargerFlapEvent::default());
        assert!(polisher.flap_detector.flapping);
    }

    /// Verifies that a custom `full_soc_threshold_percent` drives the discharge curve full
    /// latch and unplug splicing around the configured threshold instead of the 95% default.
    #[fuchsia::test]
    fn test_custom_full_soc_threshold_drives_discharge_curve_and_latch() {
        const CUSTOM_THRESHOLD: u8 = 90;
        const CUSTOM_SSOC_DELTA: f32 = 2.0;
        const ZERO_SHUTDOWN_OFFSET: f32 = 0.0;
        const ONLINE_FULL_SOC: f32 = 91.0;
        const BELOW_CUSTOM_THRESHOLD_SOC: f32 = 89.0;
        const PRE_UNPLUG_FULL_SOC: f32 = 92.0;
        const WITHIN_SPLICE_HOLD_SOC: f32 = 88.5;
        const RELEASED_LEVEL: f32 = 99.0;

        let custom_threshold_f32 = f32::from(CUSTOM_THRESHOLD);
        let make_custom_polisher = || {
            Polisher::new_with_battery_manager_config(crate::BatteryManagerConfig {
                shutdown_offset_percent: ZERO_SHUTDOWN_OFFSET,
                full_soc_threshold_percent: Some(CUSTOM_THRESHOLD),
                ssoc_delta: Some(CUSTOM_SSOC_DELTA),
                ..Default::default()
            })
        };

        // Verify online Full latch uses the custom discharge curve midpoint (90%).
        let mut polisher = make_custom_polisher();
        let mut full = new_info(ONLINE_FULL_SOC, fpower::ChargeStatus::Full);
        full.timestamp = Some(NANOS_PER_SEC);
        let full = polisher.polish_info(full);
        assert_eq!(full.charge_status, Some(fpower::ChargeStatus::Full));
        assert_eq!(full.level_percent, Some(CurveMapper::SSOC_FULL));
        assert_eq!(polisher.curve_mapper.current_curve[1].real, custom_threshold_f32);
        assert_eq!(polisher.curve_mapper.current_curve[1].ui, CurveMapper::SSOC_FULL);

        // Holding at the 90% threshold retains Full and 100%, then dropping below 100% UI releases.
        let mut hold = new_info(custom_threshold_f32, fpower::ChargeStatus::NotCharging);
        hold.charge_source = Some(fpower::ChargeSource::Usb);
        hold.timestamp = Some(2 * NANOS_PER_SEC);
        let hold = polisher.polish_info(hold);
        assert_eq!(hold.charge_status, Some(fpower::ChargeStatus::Full));
        assert_eq!(hold.level_percent, Some(CurveMapper::SSOC_FULL));

        let mut released = new_info(BELOW_CUSTOM_THRESHOLD_SOC, fpower::ChargeStatus::NotCharging);
        released.charge_source = Some(fpower::ChargeSource::Usb);
        released.timestamp = Some(3 * NANOS_PER_SEC);
        let released = polisher.polish_info(released);
        assert!(!polisher.full_latched);
        assert_eq!(released.charge_status, Some(fpower::ChargeStatus::NotCharging));
        assert_eq!(released.level_percent, Some(RELEASED_LEVEL));

        // Verify unplug while Full splices around custom threshold (90 - ssoc_delta = 88).
        let mut unplug_polisher = make_custom_polisher();
        let mut full_before_unplug = new_info(PRE_UNPLUG_FULL_SOC, fpower::ChargeStatus::Full);
        full_before_unplug.timestamp = Some(NANOS_PER_SEC);
        assert_eq!(
            unplug_polisher.polish_info(full_before_unplug).level_percent,
            Some(CurveMapper::SSOC_FULL)
        );

        let mut unplugged = new_info(custom_threshold_f32, fpower::ChargeStatus::Discharging);
        unplugged.timestamp = Some(2 * NANOS_PER_SEC);
        assert_eq!(
            unplug_polisher.polish_info(unplugged).level_percent,
            Some(CurveMapper::SSOC_FULL)
        );
        assert_eq!(
            unplug_polisher.curve_mapper.current_curve[1].real,
            custom_threshold_f32 - CUSTOM_SSOC_DELTA
        );

        let mut discharging_at_hold =
            new_info(WITHIN_SPLICE_HOLD_SOC, fpower::ChargeStatus::Discharging);
        discharging_at_hold.timestamp = Some(3 * NANOS_PER_SEC);
        assert_eq!(
            unplug_polisher.polish_info(discharging_at_hold).level_percent,
            Some(CurveMapper::SSOC_FULL)
        );
    }

    /// Verifies that when `level_percent` is `None`, `Full` still latches on the discharge curve,
    /// holds across online `NotCharging`, and releases when unplugged (`ChargeSource::None`).
    #[fuchsia::test]
    fn test_full_latch_with_missing_battery_level() {
        let mut polisher = Polisher::new();
        let missing_level_info =
            |status: fpower::ChargeStatus, source: fpower::ChargeSource| fpower::BatteryInfo {
                status: Some(fpower::BatteryStatus::Ok),
                charge_status: Some(status),
                charge_source: Some(source),
                level_percent: None,
                ..Default::default()
            };

        let unlatched = polisher.polish_info(missing_level_info(
            fpower::ChargeStatus::NotCharging,
            fpower::ChargeSource::Usb,
        ));
        assert_eq!(unlatched.charge_status, Some(fpower::ChargeStatus::NotCharging));
        assert_eq!(unlatched.level_percent, None);
        assert!(!polisher.full_latched);

        let entered = polisher
            .polish_info(missing_level_info(fpower::ChargeStatus::Full, fpower::ChargeSource::Usb));
        assert_eq!(entered.charge_status, Some(fpower::ChargeStatus::Full));
        assert_eq!(entered.level_percent, None);
        assert!(polisher.full_latched);
        assert_eq!(
            polisher.curve_mapper.current_curve,
            polisher.curve_mapper.discharge_curve_default()
        );

        let held = polisher.polish_info(missing_level_info(
            fpower::ChargeStatus::NotCharging,
            fpower::ChargeSource::Usb,
        ));
        assert_eq!(held.charge_status, Some(fpower::ChargeStatus::Full));
        assert_eq!(held.level_percent, None);
        assert!(polisher.full_latched);

        let released = polisher.polish_info(missing_level_info(
            fpower::ChargeStatus::Discharging,
            fpower::ChargeSource::None,
        ));
        assert_eq!(released.charge_status, Some(fpower::ChargeStatus::Discharging));
        assert_eq!(released.level_percent, None);
        assert!(!polisher.full_latched);
    }

    /// Verifies that when `Full` arrives while the rate-limited UI level is still below 100%,
    /// `Polisher` keeps reporting `Charging` (without poisoning TTF current averaging during
    /// `Done`/`NotCharging` rest) until rounded UI reaches 100%, and releases if the target drops
    /// out of the 100% band before the ramp finishes.
    #[fuchsia::test]
    fn test_full_latch_ramps_as_charging_until_reported_100() {
        const RAW_DONE_LEVEL: f32 = 96.0;
        const HEAVY_LOAD_DIP_LEVEL: f32 = 90.0;
        const RAMP_STEP_S: TimeStampNs = 15;
        const DIP_STEP_S: TimeStampNs = 45;
        const INITIAL_CHARGING_CURRENT_UA: i32 = 500_000;
        const RAMP_PASSTHROUGH_CURRENT_UA: i32 = -50_000;

        let default_cfg = crate::BatteryManagerConfig::default_for_test();
        let ramp_step_delta = default_cfg.rl_max_delta_soc.unwrap()
            / default_cfg.rl_max_time_s.unwrap()
            * RAMP_STEP_S as f32;
        let expected_ramp_level = Polisher::round_reported_level(RAW_DONE_LEVEL + ramp_step_delta);

        let mut timestamp = 0;
        let step = |polisher: &mut Polisher,
                    ts: &mut TimeStampNs,
                    dt_s: TimeStampNs,
                    level: f32,
                    status: fpower::ChargeStatus,
                    current_ua: Option<i32>| {
            *ts += seconds_to_nanoseconds(dt_s);
            let mut info = new_info(level, status);
            info.timestamp = Some(*ts);
            info.charge_source = Some(fpower::ChargeSource::Usb);
            info.present_charging_current_ua = current_ua;
            info.average_charging_current_ua = current_ua;
            polisher.polish_info(info)
        };

        let mut polisher = Polisher::new();
        let initial = step(
            &mut polisher,
            &mut timestamp,
            RAMP_STEP_S,
            RAW_DONE_LEVEL,
            fpower::ChargeStatus::Charging,
            Some(INITIAL_CHARGING_CURRENT_UA),
        );
        assert_eq!(initial.level_percent, Some(RAW_DONE_LEVEL));

        // Done at 96% latches the 100% discharge target and reports Charging while ramping, but
        // non-positive current on Done must not poison TTF averaging or emit TTF estimates.
        let done_ramp = step(
            &mut polisher,
            &mut timestamp,
            RAMP_STEP_S,
            RAW_DONE_LEVEL,
            fpower::ChargeStatus::Full,
            Some(RAMP_PASSTHROUGH_CURRENT_UA),
        );
        assert!(polisher.is_full_latched());
        assert_eq!(done_ramp.charge_status, Some(fpower::ChargeStatus::Charging));
        assert_eq!(done_ramp.level_percent, Some(expected_ramp_level));
        assert_eq!(done_ramp.time_remaining, Some(fpower::TimeRemaining::Indeterminate(0)));
        assert_eq!(polisher.estimator.tier_accumulated_time_ms, 0);

        // Passthrough rest (NotCharging) with negative current continues ramping to 100% without
        // accumulating into TTF.
        let rest_reach_100 = step(
            &mut polisher,
            &mut timestamp,
            RAMP_STEP_S,
            RAW_DONE_LEVEL,
            fpower::ChargeStatus::NotCharging,
            Some(RAMP_PASSTHROUGH_CURRENT_UA),
        );
        assert!(polisher.is_full_latched());
        assert_eq!(rest_reach_100.charge_status, Some(fpower::ChargeStatus::Full));
        assert_eq!(rest_reach_100.level_percent, Some(CurveMapper::SSOC_FULL));
        assert_eq!(rest_reach_100.time_remaining, Some(fpower::TimeRemaining::FullCharge(0)));
        assert_eq!(polisher.estimator.tier_accumulated_time_ms, 0);

        // If load drops the curve target out of 100% before ramp finishes, release while < 100%.
        let mut abort_ts = 0;
        let mut abort_polisher = Polisher::new();
        let _ = step(
            &mut abort_polisher,
            &mut abort_ts,
            RAMP_STEP_S,
            RAW_DONE_LEVEL,
            fpower::ChargeStatus::Charging,
            Some(INITIAL_CHARGING_CURRENT_UA),
        );
        let ramp_1 = step(
            &mut abort_polisher,
            &mut abort_ts,
            RAMP_STEP_S,
            RAW_DONE_LEVEL,
            fpower::ChargeStatus::Full,
            Some(RAMP_PASSTHROUGH_CURRENT_UA),
        );
        assert!(abort_polisher.is_full_latched());
        assert_eq!(ramp_1.charge_status, Some(fpower::ChargeStatus::Charging));
        let dipped = step(
            &mut abort_polisher,
            &mut abort_ts,
            DIP_STEP_S,
            HEAVY_LOAD_DIP_LEVEL,
            fpower::ChargeStatus::NotCharging,
            Some(RAMP_PASSTHROUGH_CURRENT_UA),
        );
        assert!(!abort_polisher.is_full_latched());
        assert_eq!(dipped.charge_status, Some(fpower::ChargeStatus::NotCharging));
        assert!(dipped.level_percent.unwrap() < CurveMapper::SSOC_FULL);
    }

    /// Verifies that once latched at 100% UI, a raw SOC dip keeps `Full` latched as long as the
    /// rate-limited output still rounds to 100%, and releases once `reported_soc` drops below 100%.
    #[fuchsia::test]
    fn test_full_latch_holds_until_rate_limited_level_drops_below_100() {
        const FULL_LEVEL: f32 = 100.0;
        const DIP_LEVEL: f32 = 90.0;
        const RELEASED_LEVEL: f32 = 99.0;
        const SHORT_STEP_S: TimeStampNs = 3;
        const LONG_STEP_S: TimeStampNs = 60;

        let mut polisher = Polisher::new();
        let mut timestamp = 0;
        let mut step = |polisher: &mut Polisher,
                        dt_s: TimeStampNs,
                        level: f32,
                        status: fpower::ChargeStatus| {
            timestamp += seconds_to_nanoseconds(dt_s);
            let mut info = new_info(level, status);
            info.timestamp = Some(timestamp);
            info.charge_source = Some(fpower::ChargeSource::Usb);
            polisher.polish_info(info)
        };

        let at_full = step(&mut polisher, LONG_STEP_S, FULL_LEVEL, fpower::ChargeStatus::Full);
        assert_eq!(at_full.charge_status, Some(fpower::ChargeStatus::Full));
        assert_eq!(at_full.level_percent, Some(CurveMapper::SSOC_FULL));

        // 3s step with default rate (2%/15s) drops RL by 0.4% to 99.6%, still rounding to 100%.
        let held = step(&mut polisher, SHORT_STEP_S, DIP_LEVEL, fpower::ChargeStatus::NotCharging);
        assert!(polisher.is_full_latched());
        assert_eq!(held.charge_status, Some(fpower::ChargeStatus::Full));
        assert_eq!(held.level_percent, Some(CurveMapper::SSOC_FULL));

        // Next 3s step drops RL to 99.2%, rounding to 99% -> latch releases.
        let released =
            step(&mut polisher, SHORT_STEP_S, DIP_LEVEL, fpower::ChargeStatus::NotCharging);
        assert!(!polisher.is_full_latched());
        assert_eq!(released.charge_status, Some(fpower::ChargeStatus::NotCharging));
        assert_eq!(released.level_percent, Some(RELEASED_LEVEL));
    }
}
