// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::task::Task;
use starnix_logging::log_warn;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CpusetControllerState {
    pub cpus: Option<Vec<u32>>,
}

pub trait CpusetOps: Send + Sync + 'static {
    /// Returns the cpuset cpus of the cgroup.
    fn cpuset_cpus(&self) -> Vec<u32>;

    /// Sets the cpuset cpus of the cgroup.
    fn set_cpuset_cpus(&self, cpus: Vec<u32>);
}

/// Updates `cpuset_path` on `task` and returns `true` if `cpuset_path` changed.
pub(super) fn set_task_cpuset_path(task: &Task, cpuset_path: &str) -> bool {
    let mut state = task.write();
    let changed = state.cpuset_path != cpuset_path;
    if changed {
        state.cpuset_path = cpuset_path.to_string();
    }
    changed
}

pub(super) fn sync_task_scheduler_role(task: &Task) {
    if let Err(e) = task.sync_scheduler_state_to_role() {
        log_warn!("Failed to set thread role for task {}: {:?}", task.tid, e);
    }
}
