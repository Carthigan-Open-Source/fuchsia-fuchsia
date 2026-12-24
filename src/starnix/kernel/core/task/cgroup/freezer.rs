// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum FreezerState {
    Thawed,
    Frozen,
}

impl Default for FreezerState {
    fn default() -> Self {
        FreezerState::Thawed
    }
}

impl std::fmt::Display for FreezerState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FreezerState::Frozen => write!(f, "1"),
            FreezerState::Thawed => write!(f, "0"),
        }
    }
}

#[derive(Default)]
pub struct CgroupFreezerState {
    /// Cgroups's own freezer state as set by the `cgroup.freeze` file.
    pub self_freezer_state: FreezerState,
    /// Considers both the cgroup's self freezer state as set by the `cgroup.freeze` file and
    /// the freezer state of its ancestors. A cgroup is considered frozen if either itself or any
    /// of its ancestors is frozen.
    pub effective_freezer_state: FreezerState,
    /// Total monotonic duration this cgroup has spent in the frozen state.
    pub frozen_duration: zx::MonotonicDuration,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FreezerControllerState {
    pub(super) self_freezer_state: FreezerState,
    pub(super) inherited_freezer_state: FreezerState,
    /// Start of the current frozen interval, if the cgroup is effectively frozen. The interval is
    /// open until the cgroup becomes effectively thawed.
    pub(super) frozen_start_time: Option<zx::MonotonicInstant>,
    /// Frozen time accumulated so far, exact as of the last `refresh_frozen_duration()` call.
    /// Does not include the portion of the current interval since that call.
    pub(super) total_frozen_duration: zx::MonotonicDuration,
}

impl FreezerControllerState {
    /// Folds the elapsed portion of the current frozen interval (if any) into
    /// `total_frozen_duration`, restarts the interval from now, and returns the updated total.
    ///
    /// Safe to call at any point: mid-freeze it refreshes the running total; at thaw time the
    /// caller clears `frozen_start_time` afterwards to close the interval.
    pub(super) fn refresh_frozen_duration(&mut self) -> zx::MonotonicDuration {
        if let Some(start) = self.frozen_start_time {
            let now = zx::MonotonicInstant::get();
            self.total_frozen_duration += (now - start).max(zx::MonotonicDuration::ZERO);
            self.frozen_start_time = Some(now);
        }
        self.total_frozen_duration
    }
}

pub trait FreezerOps: Send + Sync + 'static {
    /// Get the freezer `self state` and `effective state`.
    fn get_freezer_state(&self) -> CgroupFreezerState;

    /// Freeze all tasks in the cgroup.
    fn freeze(&self);

    /// Thaw all tasks in the cgroup.
    fn thaw(&self);
}
