// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::task::Task;
use crate::task::pid_table::Pid;
use fidl_fuchsia_scheduler::{
    RoleManagerGetProfileForRoleRequest, RoleManagerMarker, RoleManagerSetRoleRequest,
    RoleManagerSynchronousProxy, RoleName, RoleTarget, RoleType,
};
use fuchsia_component::client::connect_to_protocol_sync;
use fuchsia_rcu::{RcuBox, RcuReadScope};
use role_overrides::RoleOverrides;
use starnix_logging::{impossible_error, log_debug, log_error, log_warn, track_stub};
use starnix_rcu::RcuHashMap;
use starnix_sync::{
    LockDepMutex, ProfileHandleCacheLock, SystemModeDependentTasksLock, SystemModeLock,
};
use starnix_task_command::TaskCommand;
use starnix_uapi::errors::Errno;
use starnix_uapi::{
    SCHED_BATCH, SCHED_DEADLINE, SCHED_FIFO, SCHED_IDLE, SCHED_NORMAL, SCHED_RESET_ON_FORK,
    SCHED_RR, errno, error, sched_param,
};
use std::collections::HashSet;
use std::sync::{Arc, LazyLock};

/// Maximum Linux utilization clamp value (`SCHED_CAPACITY_SCALE`, 1024 = 100% capacity).
pub const SCHED_CAPACITY_SCALE: u32 = 1024;

/// Default system power/scheduling mode active before any mode transition occurs.
pub const DEFAULT_SYSTEM_MODE: &str = "NOMINAL";

/// Bounded timeout for synchronous `fuchsia.scheduler.RoleManager` FIDL calls.
const ROLE_MANAGER_TIMEOUT: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(5);

/// `zx::Profile` handles for the roles that have been applied so far, keyed by role name.
///
/// Lookups are lock-free, so threads changing roles do not serialize on this cache. Entries are
/// only ever added: a role's profile does not change once `RoleManager` has returned it.
type ProfileHandleCache = RcuHashMap<String, Arc<zx::Profile>, ProfileHandleCacheLock>;

/// Minimum tracked-set size before registration triggers a lazy sweep of exited tasks.
const MIN_SYSTEM_MODE_TRACKED_TASKS_GC_THRESHOLD: usize = 64;

/// Tracks tasks whose resolved role override depends on `system_mode`, lazily pruning exited
/// entries on mode transitions and when registrations cross a growth watermark.
struct SystemModeDependentTasks {
    tasks: HashSet<Pid>,
    gc_threshold: usize,
}

impl Default for SystemModeDependentTasks {
    fn default() -> Self {
        Self { tasks: HashSet::new(), gc_threshold: MIN_SYSTEM_MODE_TRACKED_TASKS_GC_THRESHOLD }
    }
}

impl SystemModeDependentTasks {
    fn update_gc_threshold(&mut self) {
        self.gc_threshold =
            self.tasks.len().saturating_mul(2).max(MIN_SYSTEM_MODE_TRACKED_TASKS_GC_THRESHOLD);
    }

    fn insert(&mut self, task: &Task) {
        let swept = if self.tasks.len() >= self.gc_threshold {
            let scope = RcuReadScope::new();
            // Check liveness via `has_task` instead of `get_task` so we never upgrade and drop
            // a final `Arc<Task>` while holding `Terminal(SystemModeDependentTasksLock)`.
            self.tasks.retain(|pid| pid.has_task(&scope));
            true
        } else {
            false
        };
        self.tasks.insert(task.tid.clone());
        if swept {
            self.update_gc_threshold();
        }
    }

    fn remove(&mut self, task: &Task) {
        self.tasks.remove(&task.tid);
    }

    fn collect_live(&mut self) -> Vec<Arc<Task>> {
        let _scope = RcuReadScope::new();
        let mut tasks = Vec::new();
        self.tasks.retain(|pid| {
            if let Ok(task) = pid.get_task() {
                tasks.push(task);
                true
            } else {
                false
            }
        });
        self.update_gc_threshold();
        tasks
    }
}

pub struct SchedulerManager {
    role_manager: Option<RoleManagerSynchronousProxy>,
    role_overrides: RoleOverrides,
    profile_handle_cache: ProfileHandleCache,
    system_mode: RcuBox<String>,
    system_mode_update_lock: LockDepMutex<(), SystemModeLock>,
    /// Tracks only tasks whose resolved role override depends on `system_mode`.
    /// Avoids scanning every running task in `kernel.pids` on each `set_system_mode` transition.
    system_mode_dependent_tasks:
        LockDepMutex<SystemModeDependentTasks, SystemModeDependentTasksLock>,
}

impl Default for SchedulerManager {
    fn default() -> Self {
        Self {
            role_manager: None,
            role_overrides: RoleOverrides::default(),
            profile_handle_cache: ProfileHandleCache::new(),
            system_mode: RcuBox::new(DEFAULT_SYSTEM_MODE.to_string()),
            system_mode_update_lock: Default::default(),
            system_mode_dependent_tasks: Default::default(),
        }
    }
}

impl SchedulerManager {
    /// Create a new SchedulerManager which will apply any provided `role_overrides` before
    /// computing a role name based on a Task's scheduler state.
    pub fn new(role_overrides: RoleOverrides) -> SchedulerManager {
        let profile_handle_cache = ProfileHandleCache::new();
        let role_manager = fuchsia_runtime::with_thread_self(|thread| {
            let role_manager = connect_to_protocol_sync::<RoleManagerMarker>().unwrap();
            if let Err(e) = Self::set_zx_thread_role(
                &role_manager,
                thread,
                SchedulerState::default().role_name(),
                &profile_handle_cache,
            ) {
                log_debug!("Setting thread role failed ({e:?}), will not set thread priority.");
                None
            } else {
                log_debug!("Thread role set successfully, scheduler manager initialized.");
                Some(role_manager)
            }
        });

        SchedulerManager {
            role_manager,
            role_overrides,
            profile_handle_cache,
            ..Default::default()
        }
    }

    /// Create a new empty SchedulerManager for testing.
    pub(crate) fn empty_for_tests() -> Self {
        Self::default()
    }

    /// Create a new SchedulerManager with a custom role manager and overrides for testing.
    pub fn new_for_tests(
        role_manager: Option<RoleManagerSynchronousProxy>,
        role_overrides: RoleOverrides,
    ) -> Self {
        Self { role_manager, role_overrides, ..Default::default() }
    }

    /// Returns the currently active system power mode.
    pub fn system_mode(&self) -> String {
        self.system_mode.cloned()
    }

    /// Sets the active system power mode and re-evaluates roles for running tasks whose role
    /// overrides depend on the changed system mode.
    ///
    /// Pre-resolves `zx::Profile` handles for all override rules matching `mode` before mutating
    /// `self.system_mode`, and rolls back `self.system_mode` and any already-updated tasks if a
    /// task fails to sync its role.
    // TODO(https://fxbug.dev/576068113): Delegate system_mode transitions to
    // fuchsia.scheduler.RoleManager once the 2D profile matrix mode API
    // (https://fxbug.dev/323263024) lands.
    pub fn set_system_mode(&self, mode: impl Into<String>) -> Result<(), Errno> {
        let new_mode = mode.into();
        let _update_guard = self.system_mode_update_lock.lock();
        let previous_mode = self.system_mode.cloned();
        if previous_mode == new_mode {
            return Ok(());
        }
        let Some(role_manager) = self.role_manager.as_ref() else {
            self.system_mode.update(new_mode);
            return Ok(());
        };
        if !self.role_overrides.has_system_mode_transition(&previous_mode, &new_mode) {
            self.system_mode.update(new_mode);
            return Ok(());
        }

        for role_name in self.role_overrides.role_names_for_system_mode(&new_mode) {
            Self::prewarm_role_profile(role_manager, role_name, &self.profile_handle_cache)?;
        }

        self.system_mode.update(new_mode);
        let tasks = self.collect_system_mode_dependent_tasks();
        for task in &tasks {
            if let Err(err) = self.sync_system_mode_dependent_task(task) {
                log_warn!(
                    tid:% = task.tid,
                    err:?,
                    previous_mode:%;
                    "Failed to update thread role on system mode change, rolling back"
                );
                self.system_mode.update(previous_mode);
                let rollback_tasks = self.collect_system_mode_dependent_tasks();
                for updated_task in &rollback_tasks {
                    if let Err(rollback_err) = self.sync_system_mode_dependent_task(updated_task) {
                        log_error!(
                            tid:% = updated_task.tid,
                            rollback_err:?;
                            "Failed to roll back thread role after system mode transition failure"
                        );
                    }
                }
                return Err(err);
            }
        }
        Ok(())
    }

    fn sync_system_mode_dependent_task(&self, task: &Task) -> Result<(), Errno> {
        let mut scheduler_state = task.scheduler_state.lock();
        // Re-check under the task lock in case the task switched to a mode-independent role or
        // exited since `collect_system_mode_dependent_tasks` snapshotted it.
        if !scheduler_state.is_system_mode_dependent {
            return Ok(());
        }
        self.commit_thread_role(task, &mut scheduler_state)
    }

    /// Collects live tasks currently tracked as system-mode-dependent and prunes exited entries.
    fn collect_system_mode_dependent_tasks(&self) -> Vec<Arc<Task>> {
        self.system_mode_dependent_tasks.lock().collect_live()
    }

    fn mark_system_mode_dependent(&self, task: &Task, scheduler_state: &mut SchedulerState) {
        if !scheduler_state.is_system_mode_dependent {
            self.system_mode_dependent_tasks.lock().insert(task);
            scheduler_state.is_system_mode_dependent = true;
        }
    }

    fn clear_system_mode_dependent(&self, task: &Task, scheduler_state: &mut SchedulerState) {
        if scheduler_state.is_system_mode_dependent {
            self.system_mode_dependent_tasks.lock().remove(task);
            scheduler_state.is_system_mode_dependent = false;
        }
    }

    /// Return the currently active role name for this task. Requires read access to `task`'s state,
    /// should only be called by code which is not already modifying the provided `task`.
    pub fn role_name(&self, task: &Task, scheduler_state: &SchedulerState) -> &str {
        self.resolve_task_role(task, scheduler_state).0
    }

    fn resolve_task_role(&self, task: &Task, scheduler_state: &SchedulerState) -> (&str, bool) {
        let is_leader = task.is_leader();
        let thread_name = task.explicit_command();
        let process_name = if is_leader {
            thread_name.clone()
        } else {
            task.pid.get_task().ok().and_then(|leader| leader.explicit_command())
        };

        self.resolve_role_name(
            process_name.as_ref(),
            thread_name.as_ref(),
            &task.read().cpuset_path,
            is_leader,
            scheduler_state,
        )
    }

    /// Resolves `(role_name, is_system_mode_dependent)` for offline role-override tests without a
    /// running `Kernel` or `SchedulerManager` instance.
    ///
    /// Returns an error if `is_leader` is `true` while `process_name != thread_name`, since at
    /// runtime in Starnix a thread-group leader (`tid == pid`) always shares a single
    /// [`TaskCommand`] for both `process_name` and `thread_name`.
    pub fn resolve_role_name_for_tests<'a>(
        role_overrides: &'a RoleOverrides,
        process_name: &str,
        thread_name: &str,
        cgroup_path: &str,
        is_leader: bool,
        scheduler_state: &SchedulerState,
        system_mode: &str,
    ) -> Result<(&'a str, bool), anyhow::Error> {
        anyhow::ensure!(
            !is_leader || process_name == thread_name,
            "is_leader=true requires matching process_name ({process_name:?}) and thread_name ({thread_name:?})"
        );
        let process_command = TaskCommand::new(process_name.as_bytes());
        let thread_command = TaskCommand::new(thread_name.as_bytes());
        Ok(Self::resolve_role_name_with_overrides(
            role_overrides,
            Some(&process_command),
            Some(&thread_command),
            cgroup_path,
            is_leader,
            scheduler_state,
            system_mode,
        ))
    }

    fn resolve_role_name(
        &self,
        process_name: Option<&TaskCommand>,
        thread_name: Option<&TaskCommand>,
        cgroup_path: &str,
        is_leader: bool,
        scheduler_state: &SchedulerState,
    ) -> (&str, bool) {
        // Always prioritize SCHED_FIFO / SCHED_RR over static role overrides, so that overrides
        // with wildcards don't clobber them
        if scheduler_state.is_realtime() {
            return (scheduler_state.role_name(), false);
        }
        let scope = RcuReadScope::new();
        Self::resolve_role_name_with_overrides(
            &self.role_overrides,
            process_name,
            thread_name,
            cgroup_path,
            is_leader,
            scheduler_state,
            self.system_mode.as_ref(&scope),
        )
    }

    fn resolve_role_name_with_overrides<'a>(
        role_overrides: &'a RoleOverrides,
        process_name: Option<&TaskCommand>,
        thread_name: Option<&TaskCommand>,
        cgroup_path: &str,
        is_leader: bool,
        scheduler_state: &SchedulerState,
        system_mode: &str,
    ) -> (&'a str, bool) {
        let (override_name, is_system_mode_dependent) = role_overrides.get_role_name_with_filters(
            process_name,
            thread_name,
            cgroup_path,
            is_leader,
            scheduler_state.normal_priority().as_nice(),
            scheduler_state.uclamp_min,
            system_mode,
        );
        (override_name.unwrap_or_else(|| scheduler_state.role_name()), is_system_mode_dependent)
    }

    /// Resolves the target scheduler role for `task` and commits the corresponding profile to its
    /// Zircon thread if it differs from the previously committed role.
    pub(crate) fn commit_thread_role(
        &self,
        task: &Task,
        scheduler_state: &mut SchedulerState,
    ) -> Result<(), Errno> {
        self.commit_thread_role_with_before_register_hook(task, scheduler_state, || {})
    }

    fn commit_thread_role_with_before_register_hook(
        &self,
        task: &Task,
        scheduler_state: &mut SchedulerState,
        before_register: impl FnOnce(),
    ) -> Result<(), Errno> {
        let Some(role_manager) = self.role_manager.as_ref() else {
            log_debug!("no role manager for setting role");
            return Ok(());
        };

        let Some(zircon_thread) =
            task.running_state().ok().and_then(|running_state| running_state.thread.get().cloned())
        else {
            self.clear_system_mode_dependent(task, scheduler_state);
            log_debug!("thread role update requested for task without live thread, skipping");
            return Ok(());
        };

        let (mut role_name, mut is_system_mode_dependent) =
            self.resolve_task_role(task, scheduler_state);
        let newly_registered =
            is_system_mode_dependent && !scheduler_state.is_system_mode_dependent;
        if newly_registered {
            before_register();
            self.mark_system_mode_dependent(task, scheduler_state);
            // Re-resolve after insertion: a `set_system_mode` that collected before the insert
            // has already published its new mode, and any later one will observe this task.
            (role_name, is_system_mode_dependent) = self.resolve_task_role(task, scheduler_state);
        }

        if scheduler_state.committed_role_name.as_deref() != Some(role_name) {
            Self::set_zx_thread_role(
                role_manager,
                &zircon_thread.thread,
                role_name,
                &self.profile_handle_cache,
            )
            .inspect_err(|_| {
                if newly_registered {
                    self.clear_system_mode_dependent(task, scheduler_state);
                }
            })?;
            scheduler_state.committed_role_name = Some(role_name.to_string());
        }

        if !is_system_mode_dependent {
            self.clear_system_mode_dependent(task, scheduler_state);
        }

        Ok(())
    }

    fn set_zx_thread_role(
        role_manager: &RoleManagerSynchronousProxy,
        thread: &zx::Thread,
        role_name: &str,
        cache: &ProfileHandleCache,
    ) -> Result<(), Errno> {
        Self::set_zx_thread_role_with_profile_setter(
            role_manager,
            thread,
            role_name,
            cache,
            |profile| thread.set_profile(profile, 0),
        )
    }

    fn set_zx_thread_role_with_profile_setter(
        role_manager: &RoleManagerSynchronousProxy,
        thread: &zx::Thread,
        role_name: &str,
        cache: &ProfileHandleCache,
        set_profile: impl FnOnce(&zx::Profile) -> Result<(), zx::Status>,
    ) -> Result<(), Errno> {
        log_debug!(role_name; "setting thread role");

        if let Some(profile) = Self::get_cached_profile(cache, role_name) {
            return Self::set_zx_thread_profile(role_name, &profile, set_profile);
        }

        let request = RoleManagerGetProfileForRoleRequest {
            role: Some(RoleName { role: role_name.to_string() }),
            target: Some(RoleType::Task),
            ..Default::default()
        };
        match role_manager
            .get_profile_for_role(request, zx::MonotonicInstant::after(ROLE_MANAGER_TIMEOUT))
        {
            Ok(Ok(response)) => {
                let Some(profile) = response.profile else {
                    log_warn!("GetRole returned success but no profile handle");
                    return error!(EINVAL);
                };

                let profile = Self::cache_profile(cache, role_name, profile);
                Self::set_zx_thread_profile(role_name, &profile, set_profile)
            }
            Ok(Err(status)) if status == zx::Status::TIMED_OUT.into_raw() => {
                log_warn!(status:%; "GetRole returned TIMED_OUT");
                error!(ETIMEDOUT)
            }
            Ok(Err(e)) => {
                log_warn!(e:%; "GetRole returned error");
                Self::set_zx_thread_role_legacy(role_manager, thread, role_name)
            }
            Err(err) if Self::is_fidl_timeout(&err) => {
                log_warn!(err:%; "GetRole FIDL call timed out");
                error!(ETIMEDOUT)
            }
            Err(e) => {
                log_warn!(e:%; "GetRole FIDL call failed");
                Self::set_zx_thread_role_legacy(role_manager, thread, role_name)
            }
        }
    }

    fn is_fidl_timeout(err: &fidl::Error) -> bool {
        matches!(
            err,
            fidl::Error::ClientCall(zx::Status::TIMED_OUT)
                | fidl::Error::ClientRead(fidl::TransportError::Status(zx::Status::TIMED_OUT))
                | fidl::Error::ClientWrite(fidl::TransportError::Status(zx::Status::TIMED_OUT))
        )
    }

    fn map_role_manager_fidl_error(err: &fidl::Error) -> Errno {
        if Self::is_fidl_timeout(err) { errno!(ETIMEDOUT) } else { errno!(EINVAL) }
    }

    fn map_role_manager_status(status: i32) -> Errno {
        if status == zx::Status::TIMED_OUT.into_raw() { errno!(ETIMEDOUT) } else { errno!(EINVAL) }
    }

    /// Returns the cached profile for `role_name`, if any.
    fn get_cached_profile(cache: &ProfileHandleCache, role_name: &str) -> Option<Arc<zx::Profile>> {
        let scope = RcuReadScope::new();
        cache.get(&scope, role_name).cloned()
    }

    /// Caches `profile` for `role_name`, unless another thread cached one first, and returns the
    /// cached profile.
    fn cache_profile(
        cache: &ProfileHandleCache,
        role_name: &str,
        profile: zx::Profile,
    ) -> Arc<zx::Profile> {
        cache.lock().entry(role_name.to_string()).or_insert_with(|| Arc::new(profile)).get()
    }

    /// Applies `profile` to the target thread via `set_profile`.
    ///
    /// Returns:
    /// - `Ok(())` if the profile was applied to the thread, or if the thread was in
    ///   `zx::Status::BAD_STATE` (`INITIAL`, `DYING`, or `DEAD`). For a `zx::Thread`, Zircon only
    ///   returns `BAD_STATE` due to the thread's lifecycle state; profile parameters are validated
    ///   when the `zx::Profile` is created.
    /// - `Err(EINVAL)` if `profile` is invalid (`BAD_HANDLE`, `WRONG_TYPE`, `ACCESS_DENIED`) or
    ///   another error occurred.
    fn set_zx_thread_profile(
        role_name: &str,
        profile: &zx::Profile,
        set_profile: impl FnOnce(&zx::Profile) -> Result<(), zx::Status>,
    ) -> Result<(), Errno> {
        match set_profile(profile) {
            Ok(()) => Ok(()),
            // A task's underlying Zircon thread can transition to DYING or DEAD concurrently
            // after we snapshot its handle from `task.running_state()`. Ignore `BAD_STATE` just
            // as `commit_thread_role` ignores tasks whose live state has already been cleared.
            Err(zx::Status::BAD_STATE) => {
                log_debug!(
                    role_name;
                    "thread role update requested for dead or dying thread, skipping"
                );
                Ok(())
            }
            Err(e) => {
                log_warn!(role_name, e:%; "Failed to set thread profile from handle");
                error!(EINVAL)
            }
        }
    }

    /// Pre-resolves and caches the `zx::Profile` handle for `role_name` if not already cached.
    ///
    /// If `RoleManager` returns `ZX_ERR_NOT_SUPPORTED` (indicating a legacy `SetRole`-only test
    /// server), returns `Ok(())` so per-task updates can proceed through
    /// `set_zx_thread_role_legacy`.
    fn prewarm_role_profile(
        role_manager: &RoleManagerSynchronousProxy,
        role_name: &str,
        cache: &ProfileHandleCache,
    ) -> Result<(), Errno> {
        if Self::get_cached_profile(cache, role_name).is_some() {
            return Ok(());
        }
        let request = RoleManagerGetProfileForRoleRequest {
            role: Some(RoleName { role: role_name.to_string() }),
            target: Some(RoleType::Task),
            ..Default::default()
        };
        match role_manager
            .get_profile_for_role(request, zx::MonotonicInstant::after(ROLE_MANAGER_TIMEOUT))
        {
            Ok(Ok(response)) => {
                let Some(profile) = response.profile else {
                    log_warn!(role_name; "GetRole returned success but no profile handle");
                    return error!(EINVAL);
                };
                Self::cache_profile(cache, role_name, profile);
                Ok(())
            }
            Ok(Err(status)) if status == zx::Status::NOT_SUPPORTED.into_raw() => Ok(()),
            Ok(Err(status)) => {
                log_warn!(role_name, status:%; "GetRole returned error during system mode prewarm");
                Err(Self::map_role_manager_status(status))
            }
            Err(err) => {
                log_warn!(role_name, err:%; "GetRole FIDL call failed during system mode prewarm");
                Err(Self::map_role_manager_fidl_error(&err))
            }
        }
    }

    fn set_zx_thread_role_legacy(
        role_manager: &RoleManagerSynchronousProxy,
        thread: &zx::Thread,
        role_name: &str,
    ) -> Result<(), Errno> {
        let thread = thread.duplicate_handle(zx::Rights::SAME_RIGHTS).map_err(impossible_error)?;
        let request = RoleManagerSetRoleRequest {
            target: Some(RoleTarget::Thread(thread)),
            role: Some(RoleName { role: role_name.to_string() }),
            ..Default::default()
        };
        match role_manager
            .set_role(request, zx::MonotonicInstant::after(ROLE_MANAGER_TIMEOUT))
            .map_err(|err| {
                log_warn!(err:%; "Unable to set thread role.");
                Self::map_role_manager_fidl_error(&err)
            })? {
            Ok(_) => Ok(()),
            // Ignore `BAD_STATE` for dead or dying threads, and ignore `NOT_FOUND` so
            // board-specific `RoleOverrides` do not fail `setpriority(2)` or `sched_setattr(2)` on
            // emulator configurations where board `.profiles` are not loaded into `RoleManager`.
            Err(status)
                if status == zx::Status::BAD_STATE.into_raw()
                    || status == zx::Status::NOT_FOUND.into_raw() =>
            {
                log_debug!(
                    role_name,
                    status:%;
                    "SetRole skipped for thread"
                );
                Ok(())
            }
            Err(status) => {
                log_warn!(status:%; "Unable to set thread role.");
                Err(Self::map_role_manager_status(status))
            }
        }
    }
}

/// The task normal priority, used for favoring or disfavoring a task running
/// with some non-real-time scheduling policies. Ranges from -20 to +19 in
/// "user-space" representation and +1 to +40 in "kernel-internal"
/// representation. See "The nice value" at sched(7) for full specification.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct NormalPriority {
    /// 1 (weakest) to 40 (strongest) (in "kernel-internal" representation),
    /// from setpriority()
    value: u8,
}

impl NormalPriority {
    const MIN_VALUE: u8 = 1;
    const DEFAULT_VALUE: u8 = 20;
    const MAX_VALUE: u8 = 40;

    /// Creates a normal priority from a value to be interpreted according
    /// to the "user-space nice" (-20..=19) scale, clamping values outside
    /// that scale.
    ///
    /// It would be strange for this to be called from anywhere outside of
    /// the setpriority system call.
    pub fn from_setpriority_syscall(user_nice: i32) -> Self {
        Self {
            value: (Self::DEFAULT_VALUE as i32)
                .saturating_sub(user_nice)
                .clamp(Self::MIN_VALUE as i32, Self::MAX_VALUE as i32) as u8,
        }
    }

    /// Returns this normal priority's integer representation according
    /// to the "user-space nice" (-20..=19) scale.
    pub fn as_nice(&self) -> i8 {
        (Self::DEFAULT_VALUE as i8) - (self.value as i8)
    }

    /// Returns this normal priority's integer representation according
    /// to the "kernel space nice" (1..=40) scale.
    pub fn raw_priority(&self) -> u8 {
        self.value
    }

    /// Returns whether this normal priority exceeds the given limit.
    pub fn exceeds(&self, limit: u64) -> bool {
        limit < (self.value as u64)
    }
}

impl std::default::Default for NormalPriority {
    fn default() -> Self {
        Self { value: Self::DEFAULT_VALUE }
    }
}

/// The task real-time priority, used for favoring or disfavoring a task
/// running with real-time scheduling policies. See "Scheduling policies"
/// at sched(7) for full specification.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct RealtimePriority {
    /// 1 (weakest) to 99 (strongest), from sched_setscheduler() and
    /// sched_setparam(). Only meaningfully used for Fifo and
    /// Round-Robin; set to 0 for other policies.
    value: u8,
}

impl RealtimePriority {
    const NON_REAL_TIME_VALUE: u8 = 0;
    const MIN_VALUE: u8 = 1;
    const MAX_VALUE: u8 = 99;

    const NON_REAL_TIME: RealtimePriority = RealtimePriority { value: Self::NON_REAL_TIME_VALUE };

    pub fn exceeds(&self, limit: u64) -> bool {
        limit < (self.value as u64)
    }
}

/// The scheduling policies described in "Scheduling policies" at sched(7).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SchedulingPolicy {
    Normal,
    Batch,
    Idle,
    Fifo,
    RoundRobin,
}

impl SchedulingPolicy {
    fn realtime_priority_min(&self) -> u8 {
        match self {
            Self::Normal | Self::Batch | Self::Idle => RealtimePriority::NON_REAL_TIME_VALUE,
            Self::Fifo | Self::RoundRobin => RealtimePriority::MIN_VALUE,
        }
    }

    fn realtime_priority_max(&self) -> u8 {
        match self {
            Self::Normal | Self::Batch | Self::Idle => RealtimePriority::NON_REAL_TIME_VALUE,
            Self::Fifo | Self::RoundRobin => RealtimePriority::MAX_VALUE,
        }
    }

    pub(crate) fn is_valid_priority(&self, priority: RealtimePriority) -> bool {
        (self.realtime_priority_min()..=self.realtime_priority_max()).contains(&priority.value)
    }

    pub fn realtime_priority_from(&self, priority: i32) -> Result<RealtimePriority, Errno> {
        let priority =
            RealtimePriority { value: u8::try_from(priority).map_err(|_| errno!(EINVAL))? };
        if !self.is_valid_priority(priority) {
            return error!(EINVAL);
        }
        Ok(priority)
    }
}

impl TryFrom<u32> for SchedulingPolicy {
    type Error = Errno;

    fn try_from(value: u32) -> Result<Self, Errno> {
        Ok(match value {
            SCHED_NORMAL => Self::Normal,
            SCHED_BATCH => Self::Batch,
            SCHED_IDLE => Self::Idle,
            SCHED_FIFO => Self::Fifo,
            SCHED_RR => Self::RoundRobin,
            _ => {
                return error!(EINVAL);
            }
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SchedulerState {
    pub policy: SchedulingPolicy,
    /// Although nice is only used for Normal and Batch, normal priority
    /// ("nice") is still maintained, observable, and alterable when a
    /// task is using Idle, Fifo, and RoundRobin.
    pub normal_priority: NormalPriority,
    /// 1 (weakest) to 99 (strongest), from sched_setscheduler() and
    /// sched_setparam(). Only used for Fifo and Round-Robin.
    pub realtime_priority: RealtimePriority,
    pub reset_on_fork: bool,
    /// Per-thread utilization clamp minimum (`0..=1024`), set via `sched_setattr(2)`.
    pub uclamp_min: u32,
    /// Per-thread utilization clamp maximum (`0..=1024`), set via `sched_setattr(2)`.
    ///
    /// Note: Starnix and Zircon do not currently support `uclamp_max` clamping when
    /// assigning scheduler roles; this value is only stored and reported for
    /// `sched_setattr(2)` and `sched_getattr(2)` fidelity.
    pub uclamp_max: u32,
    /// The last committed scheduler role name.
    committed_role_name: Option<String>,
    /// Whether the task's resolved role override depends on the active `system_mode`.
    is_system_mode_dependent: bool,
}

impl SchedulerState {
    /// Constructs a [`SchedulerState`] from Linux scheduler attributes (`policy`, `nice`,
    /// `realtime_priority`, and `uclamp_min`) for role-resolution tests.
    pub fn for_tests(
        policy: &str,
        nice: i32,
        realtime_priority: i32,
        uclamp_min: u32,
    ) -> Result<Self, anyhow::Error> {
        anyhow::ensure!(
            (-20..=19).contains(&nice),
            "nice={nice} outside valid Linux range [-20, 19]"
        );
        anyhow::ensure!(
            uclamp_min <= SCHED_CAPACITY_SCALE,
            "uclamp_min={uclamp_min} exceeds SCHED_CAPACITY_SCALE ({SCHED_CAPACITY_SCALE})"
        );
        let raw_policy = match policy {
            "SCHED_NORMAL" | "SCHED_OTHER" => SCHED_NORMAL,
            "SCHED_BATCH" => SCHED_BATCH,
            "SCHED_IDLE" => SCHED_IDLE,
            "SCHED_FIFO" => SCHED_FIFO,
            "SCHED_RR" => SCHED_RR,
            other => anyhow::bail!("unsupported Linux scheduling policy {other:?}"),
        };
        let policy = SchedulingPolicy::try_from(raw_policy)
            .map_err(|e| anyhow::anyhow!("invalid scheduling policy: {e:?}"))?;
        let realtime_priority = policy.realtime_priority_from(realtime_priority).map_err(|e| {
            anyhow::anyhow!("invalid realtime_priority={realtime_priority} for {policy:?}: {e:?}")
        })?;
        let normal_priority = NormalPriority::from_setpriority_syscall(nice);
        Ok(Self { policy, normal_priority, realtime_priority, uclamp_min, ..Self::default() })
    }

    pub(crate) fn is_default(&self) -> bool {
        let default = Self::default();
        self.policy == default.policy
            && self.normal_priority == default.normal_priority
            && self.realtime_priority == default.realtime_priority
            && self.reset_on_fork == default.reset_on_fork
            && self.uclamp_min == default.uclamp_min
            && self.uclamp_max == default.uclamp_max
            && self.committed_role_name.as_deref().is_none_or(|role| role == default.role_name())
    }

    pub(crate) fn fork(&self) -> Self {
        if self.reset_on_fork {
            let (policy, normal_priority, realtime_priority) = if self.is_realtime() {
                // If the calling task has a real-time scheduling policy, the
                // policy given to child processes is SCHED_OTHER and the nice is
                // NormalPriority::default() (in all such cases and without caring
                // about whether the caller's nice had been stronger or weaker than
                // NormalPriority::default()).
                (
                    SchedulingPolicy::Normal,
                    NormalPriority::default(),
                    RealtimePriority::NON_REAL_TIME,
                )
            } else {
                // If the calling task has a non-real-time scheduling policy, the
                // state given to child processes is the same as that of the
                // caller except with the caller's nice clamped to
                // NormalPriority::default() at the strongest.
                (
                    self.policy,
                    std::cmp::min(self.normal_priority, NormalPriority::default()),
                    RealtimePriority::NON_REAL_TIME,
                )
            };
            // reset_on_fork and utilization clamps revert to their defaults in the child.
            Self { policy, normal_priority, realtime_priority, ..Self::default() }
        } else {
            Self { committed_role_name: None, is_system_mode_dependent: false, ..*self }
        }
    }

    /// Return the policy as an integer (SCHED_NORMAL, SCHED_BATCH, &c) bitwise-ored
    /// with the current reset-on-fork status (SCHED_RESET_ON_FORK or 0, depending).
    ///
    /// It would be strange for this to need to be called anywhere outside the
    /// implementation of the sched_getscheduler system call.
    pub fn policy_for_sched_getscheduler(&self) -> u32 {
        let mut base = match self.policy {
            SchedulingPolicy::Normal => SCHED_NORMAL,
            SchedulingPolicy::Batch => SCHED_BATCH,
            SchedulingPolicy::Idle => SCHED_IDLE,
            SchedulingPolicy::Fifo => SCHED_FIFO,
            SchedulingPolicy::RoundRobin => SCHED_RR,
        };
        if self.reset_on_fork {
            base |= SCHED_RESET_ON_FORK;
        }
        base
    }

    /// Return the priority as a field in a sched_param struct.
    ///
    /// It would be strange for this to need to be called anywhere outside the
    /// implementation of the sched_getparam system call.
    pub fn get_sched_param(&self) -> sched_param {
        sched_param {
            sched_priority: (if self.is_realtime() {
                self.realtime_priority.value
            } else {
                RealtimePriority::NON_REAL_TIME_VALUE
            }) as i32,
        }
    }

    pub fn normal_priority(&self) -> NormalPriority {
        self.normal_priority
    }

    /// Returns whether a scheduler role has been committed to the task's Zircon thread.
    pub(crate) fn has_committed_role(&self) -> bool {
        self.committed_role_name.is_some()
    }

    /// Returns a monotonic priority key (`0..=139`) for ordering `FUTEX_WAIT` waiters:
    /// - `0`: `SCHED_IDLE`
    /// - `1..=40`: `SCHED_NORMAL` / `SCHED_BATCH` (`20` is default nice `0`)
    /// - `41..=139`: `SCHED_FIFO` / `SCHED_RR` (`40 + realtime_priority`)
    pub(crate) fn futex_priority(&self) -> u8 {
        match self.policy {
            SchedulingPolicy::Idle => 0,
            SchedulingPolicy::Normal | SchedulingPolicy::Batch => {
                self.normal_priority.raw_priority()
            }
            SchedulingPolicy::Fifo | SchedulingPolicy::RoundRobin => {
                NormalPriority::MAX_VALUE.saturating_add(self.realtime_priority.value)
            }
        }
    }

    /// Returns the task priority value as reported in `/proc/<pid>/stat` (see `task_prio` in
    /// Linux `kernel/sched/core.c` and `proc_pid_stat(5)`).
    ///
    /// For non-real-time scheduling policies (`SCHED_NORMAL`, `SCHED_BATCH`, `SCHED_IDLE`),
    /// this is `20 + nice` in the range `0..=39` (corresponding to nice `-20..=19`).
    /// For real-time scheduling policies (`SCHED_FIFO`, `SCHED_RR`), this is
    /// `-1 - rt_priority` in the range `-100..=-2` (corresponding to real-time priorities
    /// `1..=99`).
    pub fn task_priority(&self) -> i64 {
        match self.policy {
            SchedulingPolicy::Normal | SchedulingPolicy::Batch | SchedulingPolicy::Idle => {
                (NormalPriority::DEFAULT_VALUE as i64) + (self.normal_priority.as_nice() as i64)
            }
            SchedulingPolicy::Fifo | SchedulingPolicy::RoundRobin => {
                -1 - (self.realtime_priority.value as i64)
            }
        }
    }

    pub fn is_realtime(&self) -> bool {
        match self.policy {
            SchedulingPolicy::Normal | SchedulingPolicy::Batch | SchedulingPolicy::Idle => false,
            SchedulingPolicy::Fifo | SchedulingPolicy::RoundRobin => true,
        }
    }

    /// Returns a number 0-31 (inclusive) mapping Linux scheduler priority to a Zircon priority
    /// level for the fair scheduler.
    ///
    /// The range of 32 Zircon priorities is divided into a region for each flavor of Linux
    /// scheduling:
    ///
    /// 1. 0 is used for SCHED_IDLE, the lowest priority Linux tasks.
    /// 2. 6-15 (inclusive) is used for lower-than-default-priority SCHED_OTHER/SCHED_BATCH tasks.
    /// 3. 16 is used for the default priority SCHED_OTHER/SCHED_BATCH, the same as Zircon's
    ///    default for Fuchsia processes.
    /// 4. 17-26 (inclusive) is used for higher-than-default-priority SCHED_OTHER/SCHED_BATCH tasks.
    /// 5. Realtime tasks receive their own profile name.
    fn role_name(&self) -> &'static str {
        match self.policy {
            // Mapped to 0; see "the [...] nice value has no influence for [the SCHED_IDLE] policy"
            // at sched(7).
            SchedulingPolicy::Idle => FAIR_PRIORITY_ROLE_NAMES[0],

            // Configured with nice 0-40 and mapped to 6-26. 20 is the default nice which we want to
            // map to 16.
            SchedulingPolicy::Normal => {
                FAIR_PRIORITY_ROLE_NAMES[(self.normal_priority.value as usize / 2) + 6]
            }
            SchedulingPolicy::Batch => {
                track_stub!(TODO("https://fxbug.dev/308055542"), "SCHED_BATCH hinting");
                FAIR_PRIORITY_ROLE_NAMES[(self.normal_priority.value as usize / 2) + 6]
            }

            // Configured with priority 1-99, mapped to a constant bandwidth profile.
            // We map the Linux realtime priority (1-99) to a corresponding Fuchsia profile
            // which has a FIFO priority set.
            SchedulingPolicy::Fifo | SchedulingPolicy::RoundRobin => {
                let index = (self.realtime_priority.value as usize).clamp(1, 99) - 1;
                REALTIME_ROLE_NAMES[index]
            }
        }
    }
}

impl std::default::Default for SchedulerState {
    fn default() -> Self {
        Self {
            policy: SchedulingPolicy::Normal,
            normal_priority: NormalPriority::default(),
            realtime_priority: RealtimePriority::NON_REAL_TIME,
            reset_on_fork: false,
            uclamp_min: 0,
            uclamp_max: SCHED_CAPACITY_SCALE,
            committed_role_name: None,
            is_system_mode_dependent: false,
        }
    }
}

pub fn min_priority_for_sched_policy(policy: u32) -> Result<u8, Errno> {
    Ok(match policy {
        SCHED_DEADLINE => RealtimePriority::NON_REAL_TIME_VALUE,
        _ => SchedulingPolicy::try_from(policy)?.realtime_priority_min(),
    })
}

pub fn max_priority_for_sched_policy(policy: u32) -> Result<u8, Errno> {
    Ok(match policy {
        SCHED_DEADLINE => RealtimePriority::NON_REAL_TIME_VALUE,
        _ => SchedulingPolicy::try_from(policy)?.realtime_priority_max(),
    })
}

/// Names of RoleManager roles for each static Zircon priority in the fair scheduler.
/// The index in the array is equal to the static priority.
// LINT.IfChange
// Each default role in `starnix.profiles` sets `"affinity": "all"` so reverting from an
// affinity-restricted `RoleOverrides` profile clears the thread's Zircon soft affinity mask.
const FAIR_PRIORITY_ROLE_NAMES: [&str; 32] = [
    "fuchsia.starnix.fair.0",
    "fuchsia.starnix.fair.1",
    "fuchsia.starnix.fair.2",
    "fuchsia.starnix.fair.3",
    "fuchsia.starnix.fair.4",
    "fuchsia.starnix.fair.5",
    "fuchsia.starnix.fair.6",
    "fuchsia.starnix.fair.7",
    "fuchsia.starnix.fair.8",
    "fuchsia.starnix.fair.9",
    "fuchsia.starnix.fair.10",
    "fuchsia.starnix.fair.11",
    "fuchsia.starnix.fair.12",
    "fuchsia.starnix.fair.13",
    "fuchsia.starnix.fair.14",
    "fuchsia.starnix.fair.15",
    "fuchsia.starnix.fair.16",
    "fuchsia.starnix.fair.17",
    "fuchsia.starnix.fair.18",
    "fuchsia.starnix.fair.19",
    "fuchsia.starnix.fair.20",
    "fuchsia.starnix.fair.21",
    "fuchsia.starnix.fair.22",
    "fuchsia.starnix.fair.23",
    "fuchsia.starnix.fair.24",
    "fuchsia.starnix.fair.25",
    "fuchsia.starnix.fair.26",
    "fuchsia.starnix.fair.27",
    "fuchsia.starnix.fair.28",
    "fuchsia.starnix.fair.29",
    "fuchsia.starnix.fair.30",
    "fuchsia.starnix.fair.31",
];
static REALTIME_ROLE_NAMES: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
    (1..=99)
        .map(|i| {
            Box::leak(format!("fuchsia.starnix.realtime.{}", i).into_boxed_str()) as &'static str
        })
        .collect()
});
// LINT.ThenChange(//src/starnix/config/starnix.profiles)

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::CurrentTask;
    use crate::testing::{
        AutoReleasableTask, spawn_kernel_and_run_sync, spawn_kernel_with_scheduler_and_run_sync,
    };
    use fidl_fuchsia_scheduler::{
        RoleManagerGetProfileForRoleResponse, RoleManagerRequest, RoleManagerSetRoleResponse,
    };
    use fuchsia_async::LocalExecutor;
    use futures::StreamExt;
    use futures::channel::oneshot;
    use starnix_sync::Mutex;
    use starnix_uapi::signals::{SIGCHLD, Signal};
    use starnix_uapi::{CLONE_SIGHAND, CLONE_THREAD, CLONE_VM};
    use std::sync::{Arc, Barrier, mpsc};
    use std::thread;

    #[fuchsia::test]
    fn default_role_name() {
        assert_eq!(SchedulerState::default().role_name(), "fuchsia.starnix.fair.16");
    }

    #[fuchsia::test]
    fn scheduler_state_is_default() {
        assert!(SchedulerState::default().is_default());
        assert!(
            SchedulerState {
                committed_role_name: Some("fuchsia.starnix.fair.16".to_string()),
                ..SchedulerState::default()
            }
            .is_default()
        );
        assert!(
            SchedulerState {
                committed_role_name: Some("fuchsia.starnix.fair.16".to_string()),
                is_system_mode_dependent: true,
                ..SchedulerState::default()
            }
            .is_default()
        );
        assert!(
            !SchedulerState {
                committed_role_name: Some("overridden_role".to_string()),
                ..SchedulerState::default()
            }
            .is_default()
        );
        assert!(
            !SchedulerState { policy: SchedulingPolicy::Idle, ..SchedulerState::default() }
                .is_default()
        );
        assert!(
            !SchedulerState {
                normal_priority: NormalPriority { value: 10 },
                ..SchedulerState::default()
            }
            .is_default()
        );
        assert!(!SchedulerState { reset_on_fork: true, ..SchedulerState::default() }.is_default());
        assert!(!SchedulerState { uclamp_min: 128, ..SchedulerState::default() }.is_default());
        assert!(!SchedulerState { uclamp_max: 512, ..SchedulerState::default() }.is_default());
    }

    #[fuchsia::test]
    fn scheduler_state_fork_clears_committed_role_name() {
        let state = SchedulerState {
            policy: SchedulingPolicy::Fifo,
            normal_priority: NormalPriority { value: 30 },
            realtime_priority: RealtimePriority { value: 50 },
            reset_on_fork: false,
            uclamp_min: 256,
            uclamp_max: 768,
            committed_role_name: Some("fuchsia.starnix.realtime".to_string()),
            is_system_mode_dependent: true,
        };
        assert_eq!(
            state.fork(),
            SchedulerState {
                policy: SchedulingPolicy::Fifo,
                normal_priority: NormalPriority { value: 30 },
                realtime_priority: RealtimePriority { value: 50 },
                reset_on_fork: false,
                uclamp_min: 256,
                uclamp_max: 768,
                committed_role_name: None,
                is_system_mode_dependent: false,
            }
        );

        let reset_realtime_state = SchedulerState { reset_on_fork: true, ..state };
        assert_eq!(
            reset_realtime_state.fork(),
            SchedulerState {
                policy: SchedulingPolicy::Normal,
                normal_priority: NormalPriority::default(),
                realtime_priority: RealtimePriority::NON_REAL_TIME,
                reset_on_fork: false,
                uclamp_min: 0,
                uclamp_max: SCHED_CAPACITY_SCALE,
                committed_role_name: None,
                is_system_mode_dependent: false,
            }
        );

        let reset_normal_state = SchedulerState {
            policy: SchedulingPolicy::Normal,
            normal_priority: NormalPriority { value: 30 },
            realtime_priority: RealtimePriority::NON_REAL_TIME,
            reset_on_fork: true,
            uclamp_min: 512,
            uclamp_max: 512,
            committed_role_name: Some("fuchsia.starnix.fair.21".to_string()),
            is_system_mode_dependent: true,
        };
        assert_eq!(
            reset_normal_state.fork(),
            SchedulerState {
                policy: SchedulingPolicy::Normal,
                normal_priority: NormalPriority::default(),
                realtime_priority: RealtimePriority::NON_REAL_TIME,
                reset_on_fork: false,
                uclamp_min: 0,
                uclamp_max: SCHED_CAPACITY_SCALE,
                committed_role_name: None,
                is_system_mode_dependent: false,
            }
        );
    }

    #[fuchsia::test]
    fn normal_with_non_default_nice_role_name() {
        assert_eq!(
            SchedulerState {
                policy: SchedulingPolicy::Normal,
                normal_priority: NormalPriority { value: 10 },
                ..SchedulerState::default()
            }
            .role_name(),
            "fuchsia.starnix.fair.11"
        );
        assert_eq!(
            SchedulerState {
                policy: SchedulingPolicy::Normal,
                normal_priority: NormalPriority { value: 27 },
                ..SchedulerState::default()
            }
            .role_name(),
            "fuchsia.starnix.fair.19"
        );
    }

    #[fuchsia::test]
    fn fifo_role_name() {
        assert_eq!(
            SchedulerState {
                policy: SchedulingPolicy::Fifo,
                realtime_priority: RealtimePriority { value: 1 },
                ..SchedulerState::default()
            }
            .role_name(),
            "fuchsia.starnix.realtime.1",
        );
        assert_eq!(
            SchedulerState {
                policy: SchedulingPolicy::Fifo,
                realtime_priority: RealtimePriority { value: 2 },
                ..SchedulerState::default()
            }
            .role_name(),
            "fuchsia.starnix.realtime.2",
        );
        assert_eq!(
            SchedulerState {
                policy: SchedulingPolicy::Fifo,
                realtime_priority: RealtimePriority { value: 99 },
                ..SchedulerState::default()
            }
            .role_name(),
            "fuchsia.starnix.realtime.99",
        );
    }

    #[fuchsia::test]
    fn idle_role_name() {
        assert_eq!(
            SchedulerState {
                policy: SchedulingPolicy::Idle,
                normal_priority: NormalPriority { value: 1 },
                ..SchedulerState::default()
            }
            .role_name(),
            "fuchsia.starnix.fair.0"
        );
        assert_eq!(
            SchedulerState { policy: SchedulingPolicy::Idle, ..SchedulerState::default() }
                .role_name(),
            "fuchsia.starnix.fair.0"
        );
        assert_eq!(
            SchedulerState {
                policy: SchedulingPolicy::Idle,
                normal_priority: NormalPriority { value: 40 },
                ..SchedulerState::default()
            }
            .role_name(),
            "fuchsia.starnix.fair.0"
        );
    }

    #[fuchsia::test]
    async fn role_overrides_non_realtime() {
        spawn_kernel_and_run_sync(|current_task| {
            let mut builder = RoleOverrides::new();
            builder.add("overridden_role").processes(["my_task"]).threads(["my_task"]);
            let overrides = builder.build().unwrap();
            let manager = SchedulerManager::new_for_tests(None, overrides);

            current_task.set_command_name(TaskCommand::new(b"my_task"));

            let mut state = SchedulerState::default();
            state.policy = SchedulingPolicy::Normal;

            let role = manager.role_name(current_task, &state);
            assert_eq!(role, "overridden_role");

            state.policy = SchedulingPolicy::Fifo;
            state.realtime_priority = RealtimePriority { value: 2 };
            let role = manager.role_name(current_task, &state).expect("role_name");
            assert_eq!(role, "fuchsia.starnix.realtime.2");
        })
        .await;
    }

    #[track_caller]
    fn assert_tracked_system_mode_tasks(scheduler: &SchedulerManager, expected: &[&Task]) {
        let tracked = scheduler.system_mode_dependent_tasks.lock();
        assert_eq!(tracked.tasks.len(), expected.len());
        for task in expected {
            assert!(tracked.tasks.contains(&task.tid), "tid {} not tracked", task.tid);
        }
    }

    #[fuchsia::test]
    async fn set_system_mode_updates_matching_task_roles() {
        let mut builder = RoleOverrides::new();
        builder
            .add("launch_boost_role")
            .processes(["app_proc"])
            .threads(["app_proc"])
            .system_modes(["LAUNCH", "LAUNCH_EXTEND"]);
        builder.add("default_app_role").processes(["app_proc"]).threads(["app_proc"]);
        builder.add("default_app_role").processes(["static_proc"]).threads(["static_proc"]);

        run_with_recording_role_manager(
            builder.build().unwrap(),
            None,
            |current_task, committed_roles| {
                current_task.set_command_name(TaskCommand::new(b"app_proc"));

                let kernel = current_task.kernel();
                let current_role = || {
                    let state = current_task.scheduler_state.lock().clone();
                    kernel.scheduler.role_name(current_task, &state)
                };
                assert_eq!(kernel.scheduler.system_mode(), DEFAULT_SYSTEM_MODE);
                assert_eq!(current_role(), "default_app_role");
                assert!(current_task.scheduler_state.lock().is_system_mode_dependent);
                assert_tracked_system_mode_tasks(&kernel.scheduler, &[current_task]);
                assert_eq!(
                    current_task.scheduler_state.lock().committed_role_name.as_deref(),
                    Some("default_app_role")
                );
                assert_eq!(
                    committed_roles.lock().last().map(String::as_str),
                    Some("default_app_role")
                );
                let baseline_calls = committed_roles.lock().len();

                kernel.scheduler.set_system_mode("LAUNCH").expect("set LAUNCH");
                assert_eq!(kernel.scheduler.system_mode(), "LAUNCH");
                assert_eq!(current_role(), "launch_boost_role");
                assert!(current_task.scheduler_state.lock().is_system_mode_dependent);
                assert_eq!(
                    current_task.scheduler_state.lock().committed_role_name.as_deref(),
                    Some("launch_boost_role")
                );
                assert_eq!(committed_roles.lock().len(), baseline_calls + 1);
                assert_eq!(
                    committed_roles.lock().last().map(String::as_str),
                    Some("launch_boost_role")
                );

                // Transitioning between two modes that match the same rule ("LAUNCH" ->
                // "LAUNCH_EXTEND") updates system_mode without re-committing task roles.
                kernel.scheduler.set_system_mode("LAUNCH_EXTEND").expect("set LAUNCH_EXTEND");
                assert_eq!(kernel.scheduler.system_mode(), "LAUNCH_EXTEND");
                assert_eq!(
                    current_task.scheduler_state.lock().committed_role_name.as_deref(),
                    Some("launch_boost_role")
                );
                assert_eq!(committed_roles.lock().len(), baseline_calls + 1);

                kernel
                    .scheduler
                    .set_system_mode(DEFAULT_SYSTEM_MODE)
                    .expect("set DEFAULT_SYSTEM_MODE");
                assert_eq!(kernel.scheduler.system_mode(), DEFAULT_SYSTEM_MODE);
                assert_eq!(
                    current_task.scheduler_state.lock().committed_role_name.as_deref(),
                    Some("default_app_role")
                );
                assert_eq!(committed_roles.lock().len(), baseline_calls + 2);
                assert_eq!(
                    committed_roles.lock().last().map(String::as_str),
                    Some("default_app_role")
                );

                // Renaming to a task that only matches an unconditional rule with the same role
                // clears `is_system_mode_dependent` even when `committed_role_name` is unchanged,
                // so subsequent system_mode transitions skip the task.
                current_task.set_command_name(TaskCommand::new(b"static_proc"));
                assert!(!current_task.scheduler_state.lock().is_system_mode_dependent);
                assert_tracked_system_mode_tasks(&kernel.scheduler, &[]);
                assert_eq!(
                    current_task.scheduler_state.lock().committed_role_name.as_deref(),
                    Some("default_app_role")
                );
                kernel.scheduler.set_system_mode("LAUNCH").expect("set LAUNCH");
                assert_eq!(
                    current_task.scheduler_state.lock().committed_role_name.as_deref(),
                    Some("default_app_role")
                );
                assert_eq!(committed_roles.lock().len(), baseline_calls + 2);
                kernel
                    .scheduler
                    .set_system_mode(DEFAULT_SYSTEM_MODE)
                    .expect("set DEFAULT_SYSTEM_MODE");

                current_task.set_command_name(TaskCommand::new(b"app_proc"));
                assert!(current_task.scheduler_state.lock().is_system_mode_dependent);
                assert_tracked_system_mode_tasks(&kernel.scheduler, &[current_task]);

                // Renaming to a mode-independent rule whose role differs from the currently
                // committed role must commit the new role and unregister afterward.
                kernel.scheduler.set_system_mode("LAUNCH").expect("set LAUNCH");
                assert_eq!(
                    current_task.scheduler_state.lock().committed_role_name.as_deref(),
                    Some("launch_boost_role")
                );
                current_task.set_command_name(TaskCommand::new(b"static_proc"));
                assert_eq!(
                    current_task.scheduler_state.lock().committed_role_name.as_deref(),
                    Some("default_app_role")
                );
                assert!(!current_task.scheduler_state.lock().is_system_mode_dependent);
                assert_tracked_system_mode_tasks(&kernel.scheduler, &[]);
                let calls_after_unregister = committed_roles.lock().len();
                kernel
                    .scheduler
                    .set_system_mode(DEFAULT_SYSTEM_MODE)
                    .expect("set DEFAULT_SYSTEM_MODE");
                assert_eq!(committed_roles.lock().len(), calls_after_unregister);

                current_task.set_command_name(TaskCommand::new(b"app_proc"));
                assert!(current_task.scheduler_state.lock().is_system_mode_dependent);
                assert_tracked_system_mode_tasks(&kernel.scheduler, &[current_task]);

                // Verify rapid transitions (ending on distinct modes DEFAULT_SYSTEM_MODE vs
                // "LAUNCH_EXTEND") are serialized so committed_role_name and the RoleManager server
                // always match the winning final system_mode.
                let barrier = Barrier::new(3);
                let barrier_ref = &barrier;
                thread::scope(|scope| {
                    scope.spawn(move || {
                        barrier_ref.wait();
                        for mode in ["LAUNCH", "LAUNCH_EXTEND", DEFAULT_SYSTEM_MODE] {
                            kernel.scheduler.set_system_mode(mode).expect("set_system_mode");
                        }
                    });
                    scope.spawn(move || {
                        barrier_ref.wait();
                        for mode in [DEFAULT_SYSTEM_MODE, "LAUNCH", "LAUNCH_EXTEND"] {
                            kernel.scheduler.set_system_mode(mode).expect("set_system_mode");
                        }
                    });
                    barrier_ref.wait();
                });

                let final_mode = kernel.scheduler.system_mode();
                let expected_role = if final_mode == DEFAULT_SYSTEM_MODE {
                    "default_app_role"
                } else {
                    "launch_boost_role"
                };
                assert_eq!(
                    current_task.scheduler_state.lock().committed_role_name.as_deref(),
                    Some(expected_role)
                );
                assert_eq!(committed_roles.lock().last().map(String::as_str), Some(expected_role));
            },
        )
        .await;
    }

    #[fuchsia::test]
    async fn set_system_mode_concurrent_registration_commits_winning_mode_role() {
        let mut builder = RoleOverrides::new();
        builder.add("launch_boost_role").cgroups(["/app"]).system_modes(["LAUNCH"]);
        builder.add("default_app_role").cgroups(["/app"]);

        run_with_recording_role_manager(
            builder.build().unwrap(),
            None,
            |current_task, committed_roles| {
                let kernel = current_task.kernel();
                assert!(!current_task.scheduler_state.lock().is_system_mode_dependent);
                assert_tracked_system_mode_tasks(&kernel.scheduler, &[]);

                // Move into the mode-dependent cgroup without syncing yet, then pause right before
                // registration while another thread transitions to `"LAUNCH"` with an empty
                // tracking set so the post-insert re-resolve must observe `"LAUNCH"`.
                current_task.write().cpuset_path = "/app".to_string();
                kernel
                    .scheduler
                    .commit_thread_role_with_before_register_hook(
                        current_task,
                        &mut current_task.scheduler_state.lock(),
                        || {
                            thread::scope(|scope| {
                                scope.spawn(|| {
                                    kernel.scheduler.set_system_mode("LAUNCH").expect("set LAUNCH");
                                });
                            });
                        },
                    )
                    .expect("commit_thread_role");

                assert_eq!(kernel.scheduler.system_mode(), "LAUNCH");
                assert!(current_task.scheduler_state.lock().is_system_mode_dependent);
                assert_tracked_system_mode_tasks(&kernel.scheduler, &[current_task]);
                assert_eq!(
                    current_task.scheduler_state.lock().committed_role_name.as_deref(),
                    Some("launch_boost_role")
                );
                assert_eq!(
                    committed_roles.lock().last().map(String::as_str),
                    Some("launch_boost_role")
                );
            },
        )
        .await;
    }

    #[fuchsia::test]
    async fn system_mode_dependent_task_tracks_sibling_lifecycle() {
        let mut builder = RoleOverrides::new();
        builder
            .add("launch_boost_role")
            .processes(["app_proc"])
            .threads(["app_proc"])
            .system_modes(["LAUNCH"]);
        builder.add("default_app_role").processes(["app_proc"]).threads(["app_proc"]);

        run_with_recording_role_manager(
            builder.build().unwrap(),
            None,
            |current_task, committed_roles| {
                current_task.set_command_name(TaskCommand::new(b"app_proc"));
                let kernel = current_task.kernel();
                assert!(current_task.scheduler_state.lock().is_system_mode_dependent);
                assert_tracked_system_mode_tasks(&kernel.scheduler, &[current_task]);
                let calls_before_threadless = committed_roles.lock().len();

                // A newly cloned sibling without a Zircon thread must skip registration and role
                // commits until its thread is attached.
                let sibling = current_task.clone_task_for_test(
                    (CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64,
                    Some(SIGCHLD),
                );
                assert!(sibling.running_state().thread.get().is_none());
                sibling.set_command_name(TaskCommand::new(b"app_proc"));

                assert!(!sibling.scheduler_state.lock().is_system_mode_dependent);
                assert_eq!(sibling.scheduler_state.lock().committed_role_name, None);
                assert_tracked_system_mode_tasks(&kernel.scheduler, &[current_task]);
                assert_eq!(committed_roles.lock().len(), calls_before_threadless);

                // Once the Zircon thread is attached, syncing registers and commits the role.
                let leader_thread = current_task.running_state().thread.get().unwrap().clone();
                sibling.running_state().thread.set(leader_thread).unwrap();
                sibling.sync_scheduler_state_to_role().expect("sync role");

                assert!(sibling.scheduler_state.lock().is_system_mode_dependent);
                assert_eq!(
                    sibling.scheduler_state.lock().committed_role_name.as_deref(),
                    Some("default_app_role")
                );
                assert_tracked_system_mode_tasks(&kernel.scheduler, &[current_task, &sibling]);
                assert_eq!(
                    &committed_roles.lock()[calls_before_threadless..],
                    &["default_app_role".to_string()]
                );

                kernel.scheduler.set_system_mode("LAUNCH").expect("set LAUNCH");
                assert_eq!(
                    current_task.scheduler_state.lock().committed_role_name.as_deref(),
                    Some("launch_boost_role")
                );
                assert_eq!(
                    sibling.scheduler_state.lock().committed_role_name.as_deref(),
                    Some("launch_boost_role")
                );

                // Task exit does not lock `system_mode_dependent_tasks`; the stale entry remains
                // until lazily pruned on the next mode transition (or registration GC sweep).
                let sibling_task = sibling.task.clone();
                drop(sibling);
                assert_tracked_system_mode_tasks(&kernel.scheduler, &[current_task, &sibling_task]);

                let calls_before_transition = committed_roles.lock().len();
                kernel
                    .scheduler
                    .set_system_mode(DEFAULT_SYSTEM_MODE)
                    .expect("set DEFAULT_SYSTEM_MODE");
                assert_tracked_system_mode_tasks(&kernel.scheduler, &[current_task]);
                assert_eq!(
                    &committed_roles.lock()[calls_before_transition..],
                    &["default_app_role".to_string()]
                );
                assert_eq!(
                    current_task.scheduler_state.lock().committed_role_name.as_deref(),
                    Some("default_app_role")
                );

                let calls_before_post_exit_commit = committed_roles.lock().len();
                assert_eq!(
                    kernel.scheduler.commit_thread_role(
                        &sibling_task,
                        &mut sibling_task.scheduler_state.lock()
                    ),
                    Ok(())
                );
                assert_eq!(committed_roles.lock().len(), calls_before_post_exit_commit);
                assert!(!sibling_task.scheduler_state.lock().is_system_mode_dependent);
                assert_tracked_system_mode_tasks(&kernel.scheduler, &[current_task]);
            },
        )
        .await;
    }

    #[fuchsia::test]
    async fn system_mode_dependent_tasks_prunes_exited_entries_at_gc_threshold() {
        spawn_kernel_and_run_sync(|current_task| {
            let clone_sibling = || {
                current_task.clone_task_for_test(
                    (CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64,
                    Some(SIGCHLD),
                )
            };

            let mut tracked = SystemModeDependentTasks::default();
            tracked.insert(current_task);

            // Keep one exited `Arc<Task>` alive across the sweep to cover pruning while a task
            // reference outlives exit.
            let held_exited = clone_sibling();
            tracked.insert(&held_exited);
            let held_exited_task = held_exited.task.clone();
            drop(held_exited);

            for _ in 0..(MIN_SYSTEM_MODE_TRACKED_TASKS_GC_THRESHOLD - tracked.tasks.len()) {
                let exited = clone_sibling();
                tracked.insert(&exited);
                drop(exited);
            }
            assert_eq!(tracked.tasks.len(), MIN_SYSTEM_MODE_TRACKED_TASKS_GC_THRESHOLD);

            // Crossing the watermark sweeps exited tasks and keeps the threshold at the floor.
            let survivor = clone_sibling();
            tracked.insert(&survivor);
            assert_eq!(tracked.tasks.len(), 2);
            assert!(tracked.tasks.contains(&current_task.tid));
            assert!(tracked.tasks.contains(&survivor.tid));
            assert!(!tracked.tasks.contains(&held_exited_task.tid));
            drop(held_exited_task);
            assert_eq!(tracked.gc_threshold, MIN_SYSTEM_MODE_TRACKED_TASKS_GC_THRESHOLD);

            // When live tasks exceed half the minimum threshold, the next sweep raises the
            // watermark to `2 * live` and `collect_live` lowers it back when they exit.
            let extra_live_count = MIN_SYSTEM_MODE_TRACKED_TASKS_GC_THRESHOLD / 2 - 1;
            let mut extra_live = Vec::with_capacity(extra_live_count);
            for _ in 0..extra_live_count {
                let live = clone_sibling();
                tracked.insert(&live);
                extra_live.push(live);
            }
            for _ in 0..(MIN_SYSTEM_MODE_TRACKED_TASKS_GC_THRESHOLD - tracked.tasks.len()) {
                let exited = clone_sibling();
                tracked.insert(&exited);
                drop(exited);
            }
            assert_eq!(tracked.tasks.len(), MIN_SYSTEM_MODE_TRACKED_TASKS_GC_THRESHOLD);

            let trigger = clone_sibling();
            tracked.insert(&trigger);
            let expected_live = 2 + extra_live.len() + 1;
            assert_eq!(tracked.tasks.len(), expected_live);
            assert_eq!(tracked.gc_threshold, expected_live * 2);

            drop(extra_live);
            drop(trigger);
            let live_tasks = tracked.collect_live();
            assert_eq!(live_tasks.len(), 2);
            assert_eq!(tracked.tasks.len(), 2);
            assert_eq!(tracked.gc_threshold, MIN_SYSTEM_MODE_TRACKED_TASKS_GC_THRESHOLD);
        })
        .await;
    }

    #[fuchsia::test]
    async fn set_system_mode_prewarm_failure_rejects_without_mutating_mode_or_tasks() {
        let get_profile_calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let get_profile_calls_server = get_profile_calls.clone();
        let set_role_calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let set_role_calls_server = set_role_calls.clone();
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let (role_manager, server_end) = fidl::endpoints::create_sync_proxy::<RoleManagerMarker>();
        let server_thread = thread::spawn(move || {
            let mut executor = LocalExecutor::default();
            executor.run_singlethreaded(async move {
                let mut stream = server_end.into_stream().take_until(stop_rx);
                while let Some(Ok(request)) = stream.next().await {
                    match request {
                        RoleManagerRequest::GetProfileForRole { payload, responder } => {
                            let role = payload.role.as_ref().map(|r| r.role.as_str()).unwrap_or("");
                            get_profile_calls_server.lock().push(role.to_string());
                            if role == "missing_launch_role" {
                                let _ = responder.send(Err(zx::Status::NOT_FOUND.into_raw()));
                            } else {
                                let _ = responder.send(Err(zx::Status::NOT_SUPPORTED.into_raw()));
                            }
                        }
                        RoleManagerRequest::SetRole { payload, responder } => {
                            if let Some(role) = payload.role {
                                set_role_calls_server.lock().push(role.role);
                            }
                            let _ = responder.send(Ok(RoleManagerSetRoleResponse::default()));
                        }
                        _ => panic!("unexpected RoleManagerRequest"),
                    }
                }
            });
        });

        let mut builder = RoleOverrides::new();
        builder
            .add("missing_launch_role")
            .processes(["app_proc"])
            .threads(["app_proc"])
            .system_modes(["LAUNCH"]);
        builder.add("default_app_role").processes(["app_proc"]).threads(["app_proc"]);
        let overrides = builder.build().unwrap();
        let scheduler_manager = SchedulerManager::new_for_tests(Some(role_manager), overrides);

        spawn_kernel_with_scheduler_and_run_sync(scheduler_manager, move |current_task| {
            current_task.set_command_name(TaskCommand::new(b"app_proc"));

            let kernel = current_task.kernel();
            assert_eq!(kernel.scheduler.system_mode(), DEFAULT_SYSTEM_MODE);
            assert_eq!(
                current_task.scheduler_state.lock().committed_role_name.as_deref(),
                Some("default_app_role")
            );
            get_profile_calls.lock().clear();
            let baseline_set_role_calls = set_role_calls.lock().len();

            assert_eq!(kernel.scheduler.set_system_mode("LAUNCH"), error!(EINVAL));
            assert_eq!(kernel.scheduler.system_mode(), DEFAULT_SYSTEM_MODE);
            assert_eq!(
                current_task.scheduler_state.lock().committed_role_name.as_deref(),
                Some("default_app_role")
            );
            assert_eq!(get_profile_calls.lock().as_slice(), &["missing_launch_role".to_string()]);
            assert_eq!(set_role_calls.lock().len(), baseline_set_role_calls);
        })
        .await;
        let _ = stop_tx.send(());
        server_thread.join().unwrap();
    }

    #[fuchsia::test]
    fn prewarm_role_profile_caches_handle_and_maps_errors() {
        let get_profile_calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let get_profile_calls_server = get_profile_calls.clone();
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let (role_manager, server_end) = fidl::endpoints::create_sync_proxy::<RoleManagerMarker>();
        let server_thread = thread::spawn(move || {
            let mut executor = LocalExecutor::default();
            executor.run_singlethreaded(async move {
                let mut stream = server_end.into_stream().take_until(stop_rx);
                while let Some(Ok(request)) = stream.next().await {
                    match request {
                        RoleManagerRequest::GetProfileForRole { payload, responder } => {
                            let role = payload.role.as_ref().map(|r| r.role.as_str()).unwrap_or("");
                            get_profile_calls_server.lock().push(role.to_string());
                            match role {
                                "legacy_role" => {
                                    let _ =
                                        responder.send(Err(zx::Status::NOT_SUPPORTED.into_raw()));
                                }
                                "empty_profile_role" => {
                                    let _ = responder
                                        .send(Ok(RoleManagerGetProfileForRoleResponse::default()));
                                }
                                "timed_out_role" => {
                                    let _ = responder.send(Err(zx::Status::TIMED_OUT.into_raw()));
                                }
                                _ => {
                                    let _ = responder.send(Err(zx::Status::NOT_FOUND.into_raw()));
                                }
                            }
                        }
                        _ => panic!("unexpected RoleManagerRequest"),
                    }
                }
            });
        });

        let cache = cache_with_profile_for_test("cached_role");
        // Roles already present in `cache` short-circuit without issuing a FIDL RPC.
        assert_eq!(
            SchedulerManager::prewarm_role_profile(&role_manager, "cached_role", &cache),
            Ok(())
        );
        assert!(get_profile_calls.lock().is_empty());

        assert_eq!(
            SchedulerManager::prewarm_role_profile(&role_manager, "legacy_role", &cache),
            Ok(())
        );
        assert_eq!(
            SchedulerManager::prewarm_role_profile(&role_manager, "empty_profile_role", &cache),
            error!(EINVAL)
        );
        assert_eq!(
            SchedulerManager::prewarm_role_profile(&role_manager, "missing_role", &cache),
            error!(EINVAL)
        );
        assert_eq!(
            SchedulerManager::prewarm_role_profile(&role_manager, "timed_out_role", &cache),
            error!(ETIMEDOUT)
        );
        assert_eq!(
            get_profile_calls.lock().as_slice(),
            &[
                "legacy_role".to_string(),
                "empty_profile_role".to_string(),
                "missing_role".to_string(),
                "timed_out_role".to_string(),
            ]
        );

        let _ = stop_tx.send(());
        server_thread.join().unwrap();
    }

    #[fuchsia::test]
    fn prewarm_role_profile_cached_role_does_not_wait_for_cache_lock() {
        let (role_manager, server_end) = fidl::endpoints::create_sync_proxy::<RoleManagerMarker>();
        // Drop the server endpoint so any fallback FIDL call would fail with PEER_CLOSED.
        drop(server_end);

        let cache = cache_with_profile_for_test("cached_role");

        run_while_holding_cache_lock(&cache, || {
            assert_eq!(
                SchedulerManager::prewarm_role_profile(&role_manager, "cached_role", &cache),
                Ok(())
            );
        });
    }

    #[fuchsia::test]
    async fn set_system_mode_task_failure_rolls_back_mode_and_updated_tasks() {
        let committed_roles = Arc::new(Mutex::new(Vec::<String>::new()));
        let committed_roles_server = committed_roles.clone();
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let (second_launch_tx, second_launch_rx) = mpsc::channel::<()>();
        let second_launch_rx = Mutex::new(second_launch_rx);
        let (role_manager, server_end) = fidl::endpoints::create_sync_proxy::<RoleManagerMarker>();
        let server_thread = thread::spawn(move || {
            let mut executor = LocalExecutor::default();
            executor.run_singlethreaded(async move {
                let mut launch_attempts = 0usize;
                let mut parked_responder = None;
                let mut stream = server_end.into_stream().take_until(stop_rx);
                while let Some(Ok(request)) = stream.next().await {
                    match request {
                        RoleManagerRequest::GetProfileForRole { responder, .. } => {
                            let _ = responder.send(Err(zx::Status::NOT_SUPPORTED.into_raw()));
                        }
                        RoleManagerRequest::SetRole { payload, responder } => {
                            let role = payload.role.map(|r| r.role).unwrap_or_default();
                            if role == "launch_boost_role" {
                                launch_attempts += 1;
                                if launch_attempts == 2 {
                                    parked_responder = Some(responder);
                                    let _ = second_launch_tx.send(());
                                    continue;
                                }
                                if launch_attempts == 3 {
                                    committed_roles_server.lock().push(role);
                                    let _ =
                                        responder.send(Ok(RoleManagerSetRoleResponse::default()));
                                    let _ = parked_responder
                                        .take()
                                        .expect("second launch responder parked")
                                        .send(Err(zx::Status::INTERNAL.into_raw()));
                                    continue;
                                }
                            }
                            committed_roles_server.lock().push(role);
                            let _ = responder.send(Ok(RoleManagerSetRoleResponse::default()));
                        }
                        _ => panic!("unexpected RoleManagerRequest"),
                    }
                }
            });
        });

        let mut builder = RoleOverrides::new();
        builder.add("launch_boost_role").processes(["app_proc"]).system_modes(["LAUNCH"]);
        builder.add("default_app_role").processes(["app_proc"]);
        let overrides = builder.build().unwrap();
        let scheduler_manager = SchedulerManager::new_for_tests(Some(role_manager), overrides);

        spawn_kernel_with_scheduler_and_run_sync(scheduler_manager, move |current_task| {
            // Fork a separate thread-backed task before renaming `current_task` so it starts
            // untracked and registers concurrently while the second `"LAUNCH"` update is parked.
            let late_task = clone_task_with_thread_for_test(current_task, 0, Some(SIGCHLD));
            let sibling = clone_task_with_thread_for_test(
                current_task,
                (CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64,
                Some(SIGCHLD),
            );
            sibling.set_command_name(TaskCommand::new(b"worker"));
            current_task.set_command_name(TaskCommand::new(b"app_proc"));

            let kernel = current_task.kernel();
            assert_eq!(
                current_task.scheduler_state.lock().committed_role_name.as_deref(),
                Some("default_app_role")
            );
            assert_eq!(
                sibling.scheduler_state.lock().committed_role_name.as_deref(),
                Some("default_app_role")
            );
            assert!(!late_task.scheduler_state.lock().is_system_mode_dependent);
            assert_tracked_system_mode_tasks(&kernel.scheduler, &[current_task, &sibling]);
            committed_roles.lock().clear();

            let late_task_ref = &late_task.task;
            let second_launch_rx = &second_launch_rx;
            thread::scope(|scope| {
                scope.spawn(move || {
                    second_launch_rx
                        .lock()
                        .recv_timeout(std::time::Duration::from_secs(5))
                        .expect("second launch SetRole signal");
                    late_task_ref.set_command_name(TaskCommand::new(b"app_proc"));
                });
                assert_eq!(kernel.scheduler.set_system_mode("LAUNCH"), error!(EINVAL));
            });

            assert_eq!(kernel.scheduler.system_mode(), DEFAULT_SYSTEM_MODE);
            assert_eq!(
                current_task.scheduler_state.lock().committed_role_name.as_deref(),
                Some("default_app_role")
            );
            assert_eq!(
                sibling.scheduler_state.lock().committed_role_name.as_deref(),
                Some("default_app_role")
            );
            assert_eq!(
                late_task.scheduler_state.lock().committed_role_name.as_deref(),
                Some("default_app_role")
            );
            assert!(late_task.scheduler_state.lock().is_system_mode_dependent);
            assert_tracked_system_mode_tasks(
                &kernel.scheduler,
                &[current_task, &sibling, &late_task],
            );
            assert_eq!(
                committed_roles.lock().as_slice(),
                &[
                    "launch_boost_role".to_string(),
                    "launch_boost_role".to_string(),
                    "default_app_role".to_string(),
                    "default_app_role".to_string(),
                ]
            );
        })
        .await;
        let _ = stop_tx.send(());
        server_thread.join().unwrap();
    }

    /// Creates a `zx::Profile` wrapping a `zx::Socket` handle.
    ///
    /// Creating a real `zx::Profile` requires the root `ProfileResource`, which is not available in
    /// unit tests. When passed to the real `zx::Thread::set_profile` syscall, Zircon rejects this
    /// handle with `zx::Status::WRONG_TYPE`, exercising the invalid-profile error path; tests for
    /// `Ok(())` and `zx::Status::BAD_STATE` use `set_zx_thread_role_with_profile_setter`.
    fn invalid_profile_for_test() -> zx::Profile {
        let (client, _server) = zx::Socket::create_stream();
        zx::Profile::from(zx::NullableHandle::from(client))
    }

    fn cache_with_profile_for_test(role_name: &str) -> ProfileHandleCache {
        let cache = ProfileHandleCache::new();
        cache.insert(role_name.to_string(), Arc::new(invalid_profile_for_test()));
        cache
    }

    /// Runs `f` on another thread while the current thread holds `cache`'s lock.
    ///
    /// If `f` waits for the cache lock, it never returns and the test times out.
    fn run_while_holding_cache_lock(cache: &ProfileHandleCache, f: impl FnOnce() + Send) {
        let _guard = cache.lock();
        thread::scope(|scope| {
            scope.spawn(f);
        });
    }

    #[fuchsia::test]
    async fn commit_thread_role_failure_does_not_update_committed_role_name() {
        spawn_kernel_and_run_sync(|current_task| {
            let mut builder = RoleOverrides::new();
            builder
                .add("launch_boost_role")
                .processes(["app_proc"])
                .threads(["app_proc"])
                .system_modes(["LAUNCH"]);
            builder.add("default_app_role").processes(["app_proc"]).threads(["app_proc"]);
            let overrides = builder.build().unwrap();
            let (role_manager, server_end) =
                fidl::endpoints::create_sync_proxy::<RoleManagerMarker>();
            drop(server_end);

            let profile_handle_cache = cache_with_profile_for_test("fuchsia.starnix.fair.16");
            profile_handle_cache
                .insert("default_app_role".to_string(), Arc::new(invalid_profile_for_test()));
            let manager = SchedulerManager {
                role_manager: Some(role_manager),
                role_overrides: overrides,
                profile_handle_cache,
                ..Default::default()
            };

            assert_eq!(current_task.scheduler_state.lock().committed_role_name, None);
            assert_eq!(
                manager.commit_thread_role(current_task, &mut current_task.scheduler_state.lock()),
                error!(EINVAL)
            );
            assert_eq!(current_task.scheduler_state.lock().committed_role_name, None);

            // Failing a first-time commit for a mode-dependent override must leave
            // `committed_role_name` unchanged and roll back the newly added tracking entry.
            current_task.set_command_name(TaskCommand::new(b"app_proc"));
            assert_eq!(
                manager.resolve_task_role(current_task, &current_task.scheduler_state.lock()),
                ("default_app_role", true)
            );
            current_task.scheduler_state.lock().committed_role_name =
                Some("previous_role".to_string());
            assert_eq!(
                manager.commit_thread_role(current_task, &mut current_task.scheduler_state.lock()),
                error!(EINVAL)
            );
            assert_eq!(
                current_task.scheduler_state.lock().committed_role_name.as_deref(),
                Some("previous_role")
            );
            assert!(!current_task.scheduler_state.lock().is_system_mode_dependent);
            assert_tracked_system_mode_tasks(&manager, &[]);
        })
        .await;
    }

    #[fuchsia::test]
    async fn commit_thread_role_failure_retains_existing_mode_dependent_registration() {
        let mut builder = RoleOverrides::new();
        builder.add("bg_app_role").processes(["app_proc"]).threads(["app_proc"]).min_nice(1);
        builder
            .add("launch_boost_role")
            .processes(["app_proc"])
            .threads(["app_proc"])
            .system_modes(["LAUNCH"]);
        builder.add("default_app_role").processes(["app_proc"]).threads(["app_proc"]);

        run_with_recording_role_manager(
            builder.build().unwrap(),
            Some("bg_app_role"),
            |current_task, committed_roles| {
                current_task.set_command_name(TaskCommand::new(b"app_proc"));
                let kernel = current_task.kernel();
                assert_eq!(
                    current_task.scheduler_state.lock().committed_role_name.as_deref(),
                    Some("default_app_role")
                );
                assert!(current_task.scheduler_state.lock().is_system_mode_dependent);
                assert_tracked_system_mode_tasks(&kernel.scheduler, &[current_task]);

                // Failing a transition to a mode-independent role (`bg_app_role`) rolls back the
                // scheduler state and preserves the existing mode-dependent tracking registration.
                assert_eq!(
                    current_task.set_scheduler_nice(NormalPriority::from_setpriority_syscall(10)),
                    error!(EINVAL)
                );
                assert_eq!(
                    current_task.scheduler_state.lock().normal_priority,
                    NormalPriority::default()
                );
                assert_eq!(
                    current_task.scheduler_state.lock().committed_role_name.as_deref(),
                    Some("default_app_role")
                );
                assert!(current_task.scheduler_state.lock().is_system_mode_dependent);
                assert_tracked_system_mode_tasks(&kernel.scheduler, &[current_task]);

                kernel.scheduler.set_system_mode("LAUNCH").expect("set LAUNCH");
                assert_eq!(
                    current_task.scheduler_state.lock().committed_role_name.as_deref(),
                    Some("launch_boost_role")
                );
                assert_eq!(
                    committed_roles.lock().last().map(String::as_str),
                    Some("launch_boost_role")
                );
            },
        )
        .await;
    }

    #[fuchsia::test]
    fn set_zx_thread_role_cached_profile_ok() {
        let (role_manager, server_end) = fidl::endpoints::create_sync_proxy::<RoleManagerMarker>();
        // Drop the server endpoint so any fallback FIDL call would fail with PEER_CLOSED.
        drop(server_end);

        let cache = cache_with_profile_for_test("fuchsia.starnix.fair.16");

        fuchsia_runtime::with_thread_self(|thread| {
            let mut called = false;
            let result = SchedulerManager::set_zx_thread_role_with_profile_setter(
                &role_manager,
                thread,
                "fuchsia.starnix.fair.16",
                &cache,
                |_| {
                    called = true;
                    Ok(())
                },
            );
            assert_eq!(result, Ok(()));
            assert!(called);
        });
    }

    #[fuchsia::test]
    fn set_zx_thread_role_cached_profile_does_not_wait_for_cache_lock() {
        let (role_manager, server_end) = fidl::endpoints::create_sync_proxy::<RoleManagerMarker>();
        // Drop the server endpoint so any fallback FIDL call would fail with PEER_CLOSED.
        drop(server_end);

        let cache = cache_with_profile_for_test("fuchsia.starnix.fair.16");

        run_while_holding_cache_lock(&cache, || {
            fuchsia_runtime::with_thread_self(|thread| {
                let mut called = false;
                let result = SchedulerManager::set_zx_thread_role_with_profile_setter(
                    &role_manager,
                    thread,
                    "fuchsia.starnix.fair.16",
                    &cache,
                    |_| {
                        called = true;
                        Ok(())
                    },
                );
                assert_eq!(result, Ok(()));
                assert!(called);
            });
        });
    }

    #[fuchsia::test]
    fn set_zx_thread_role_cached_profile_bad_state_is_ignored() {
        let (role_manager, server_end) = fidl::endpoints::create_sync_proxy::<RoleManagerMarker>();
        // Drop the server endpoint so any fallback FIDL call to RoleManager would fail.
        drop(server_end);

        let cache = cache_with_profile_for_test("fuchsia.starnix.fair.16");

        fuchsia_runtime::with_thread_self(|thread| {
            let result = SchedulerManager::set_zx_thread_role_with_profile_setter(
                &role_manager,
                thread,
                "fuchsia.starnix.fair.16",
                &cache,
                |_| Err(zx::Status::BAD_STATE),
            );
            assert_eq!(result, Ok(()));
        });
    }

    #[fuchsia::test]
    fn set_zx_thread_role_cached_invalid_profile_does_not_call_role_manager() {
        let (role_manager, server_end) = fidl::endpoints::create_sync_proxy::<RoleManagerMarker>();
        let server_channel = server_end.into_channel();
        let watcher = std::thread::spawn(move || {
            let signals = server_channel
                .wait_one(
                    zx::Signals::CHANNEL_READABLE | zx::Signals::CHANNEL_PEER_CLOSED,
                    zx::MonotonicInstant::INFINITE,
                )
                .to_result()
                .expect("wait_one");
            signals.contains(zx::Signals::CHANNEL_READABLE)
        });

        let cache = cache_with_profile_for_test("fuchsia.starnix.fair.16");

        fuchsia_runtime::with_thread_self(|thread| {
            let result = SchedulerManager::set_zx_thread_role(
                &role_manager,
                thread,
                "fuchsia.starnix.fair.16",
                &cache,
            );
            assert_eq!(result, error!(EINVAL));
        });

        drop(role_manager);
        let received_fidl_request = watcher.join().expect("watcher thread");
        assert!(!received_fidl_request);
    }

    #[fuchsia::test]
    fn set_zx_thread_profile_handles_outcomes() {
        let profile = invalid_profile_for_test();
        assert_eq!(
            SchedulerManager::set_zx_thread_profile(
                "fuchsia.starnix.fair.16",
                &profile,
                |_| Ok(())
            ),
            Ok(())
        );
        assert_eq!(
            SchedulerManager::set_zx_thread_profile("fuchsia.starnix.fair.16", &profile, |_| Err(
                zx::Status::BAD_STATE
            )),
            Ok(())
        );
        assert_eq!(
            SchedulerManager::set_zx_thread_profile("fuchsia.starnix.fair.16", &profile, |_| Err(
                zx::Status::WRONG_TYPE
            )),
            error!(EINVAL)
        );
    }

    #[fuchsia::test]
    fn set_zx_thread_role_legacy_handles_not_found_and_errors() {
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let (role_manager, server_end) = fidl::endpoints::create_sync_proxy::<RoleManagerMarker>();
        let server_thread = thread::spawn(move || {
            let mut executor = LocalExecutor::default();
            executor.run_singlethreaded(async move {
                let mut stream = server_end.into_stream().take_until(stop_rx);
                while let Some(Ok(request)) = stream.next().await {
                    match request {
                        RoleManagerRequest::SetRole { payload, responder } => {
                            let role = payload.role.map(|r| r.role).unwrap_or_default();
                            match role.as_str() {
                                "missing_board_role" => {
                                    let _ = responder.send(Err(zx::Status::NOT_FOUND.into_raw()));
                                }
                                "dead_thread_role" => {
                                    let _ = responder.send(Err(zx::Status::BAD_STATE.into_raw()));
                                }
                                "timed_out_role" => {
                                    let _ = responder.send(Err(zx::Status::TIMED_OUT.into_raw()));
                                }
                                "internal_err_role" => {
                                    let _ = responder.send(Err(zx::Status::INTERNAL.into_raw()));
                                }
                                _ => {
                                    let _ =
                                        responder.send(Ok(RoleManagerSetRoleResponse::default()));
                                }
                            }
                        }
                        _ => panic!("unexpected RoleManagerRequest"),
                    }
                }
            });
        });

        fuchsia_runtime::with_thread_self(|thread| {
            assert_eq!(
                SchedulerManager::set_zx_thread_role_legacy(
                    &role_manager,
                    thread,
                    "missing_board_role"
                ),
                Ok(())
            );
            assert_eq!(
                SchedulerManager::set_zx_thread_role_legacy(
                    &role_manager,
                    thread,
                    "dead_thread_role"
                ),
                Ok(())
            );
            assert_eq!(
                SchedulerManager::set_zx_thread_role_legacy(
                    &role_manager,
                    thread,
                    "timed_out_role"
                ),
                error!(ETIMEDOUT)
            );
            assert_eq!(
                SchedulerManager::set_zx_thread_role_legacy(
                    &role_manager,
                    thread,
                    "internal_err_role"
                ),
                error!(EINVAL)
            );
        });

        let _ = stop_tx.send(());
        server_thread.join().unwrap();
    }

    #[fuchsia::test]
    fn futex_priority_orders_policies_and_priorities() {
        let idle = SchedulerState {
            policy: SchedulingPolicy::Idle,
            normal_priority: NormalPriority::from_setpriority_syscall(-20),
            ..SchedulerState::default()
        };
        let normal_low = SchedulerState {
            policy: SchedulingPolicy::Normal,
            normal_priority: NormalPriority::from_setpriority_syscall(19),
            ..SchedulerState::default()
        };
        let normal_default = SchedulerState::default();
        let batch_high = SchedulerState {
            policy: SchedulingPolicy::Batch,
            normal_priority: NormalPriority::from_setpriority_syscall(-20),
            ..SchedulerState::default()
        };
        let fifo_min = SchedulerState {
            policy: SchedulingPolicy::Fifo,
            realtime_priority: RealtimePriority { value: 1 },
            ..SchedulerState::default()
        };
        let rr_max = SchedulerState {
            policy: SchedulingPolicy::RoundRobin,
            realtime_priority: RealtimePriority { value: 99 },
            ..SchedulerState::default()
        };

        assert_eq!(idle.futex_priority(), 0);
        assert_eq!(normal_low.futex_priority(), 1);
        assert_eq!(normal_default.futex_priority(), 20);
        assert_eq!(batch_high.futex_priority(), 40);
        assert_eq!(fifo_min.futex_priority(), 41);
        assert_eq!(rr_max.futex_priority(), 139);
    }

    #[fuchsia::test]
    fn task_priority_values() {
        assert_eq!(SchedulerState::default().task_priority(), 20);
        assert_eq!(
            SchedulerState {
                normal_priority: NormalPriority::from_setpriority_syscall(1),
                ..SchedulerState::default()
            }
            .task_priority(),
            21
        );
        assert_eq!(
            SchedulerState {
                normal_priority: NormalPriority::from_setpriority_syscall(-20),
                ..SchedulerState::default()
            }
            .task_priority(),
            0
        );
        assert_eq!(
            SchedulerState {
                normal_priority: NormalPriority::from_setpriority_syscall(19),
                ..SchedulerState::default()
            }
            .task_priority(),
            39
        );
        assert_eq!(
            SchedulerState {
                policy: SchedulingPolicy::Batch,
                normal_priority: NormalPriority::from_setpriority_syscall(-20),
                ..SchedulerState::default()
            }
            .task_priority(),
            0
        );
        assert_eq!(
            SchedulerState {
                policy: SchedulingPolicy::Idle,
                normal_priority: NormalPriority::from_setpriority_syscall(-20),
                ..SchedulerState::default()
            }
            .task_priority(),
            0
        );
        assert_eq!(
            SchedulerState {
                policy: SchedulingPolicy::Idle,
                normal_priority: NormalPriority::from_setpriority_syscall(5),
                ..SchedulerState::default()
            }
            .task_priority(),
            25
        );
        assert_eq!(
            SchedulerState {
                policy: SchedulingPolicy::Fifo,
                realtime_priority: RealtimePriority { value: 1 },
                ..SchedulerState::default()
            }
            .task_priority(),
            -2
        );
        assert_eq!(
            SchedulerState {
                policy: SchedulingPolicy::RoundRobin,
                realtime_priority: RealtimePriority { value: 99 },
                ..SchedulerState::default()
            }
            .task_priority(),
            -100
        );
    }

    #[fuchsia::test]
    fn scheduler_state_for_tests_validates_inputs() {
        let normal = SchedulerState::for_tests("SCHED_NORMAL", -20, 0, 0).expect("SCHED_NORMAL");
        assert_eq!(normal.role_name(), "fuchsia.starnix.fair.26");

        let other = SchedulerState::for_tests("SCHED_OTHER", 0, 0, 1024).expect("SCHED_OTHER");
        assert_eq!(other.role_name(), "fuchsia.starnix.fair.16");
        assert_eq!(other.uclamp_min, 1024);

        let batch = SchedulerState::for_tests("SCHED_BATCH", 19, 0, 0).expect("SCHED_BATCH");
        assert_eq!(batch.role_name(), "fuchsia.starnix.fair.6");

        let idle = SchedulerState::for_tests("SCHED_IDLE", 0, 0, 0).expect("SCHED_IDLE");
        assert_eq!(idle.role_name(), "fuchsia.starnix.fair.0");

        let fifo = SchedulerState::for_tests("SCHED_FIFO", 0, 1, 0).expect("SCHED_FIFO");
        assert_eq!(fifo.role_name(), "fuchsia.starnix.realtime");

        let rr = SchedulerState::for_tests("SCHED_RR", 0, 99, 0).expect("SCHED_RR");
        assert_eq!(rr.role_name(), "fuchsia.starnix.realtime");

        // Out-of-range nice values.
        assert!(SchedulerState::for_tests("SCHED_NORMAL", -21, 0, 0).is_err());
        assert!(SchedulerState::for_tests("SCHED_NORMAL", 20, 0, 0).is_err());

        // Out-of-range uclamp_min (> SCHED_CAPACITY_SCALE).
        assert!(SchedulerState::for_tests("SCHED_NORMAL", 0, 0, 1025).is_err());

        // Unsupported scheduling policies.
        assert!(SchedulerState::for_tests("SCHED_DEADLINE", 0, 0, 0).is_err());
        assert!(SchedulerState::for_tests("SCHED_UNKNOWN", 0, 0, 0).is_err());

        // Invalid (policy, realtime_priority) pairs.
        assert!(SchedulerState::for_tests("SCHED_NORMAL", 0, 1, 0).is_err());
        assert!(SchedulerState::for_tests("SCHED_OTHER", 0, -1, 0).is_err());
        assert!(SchedulerState::for_tests("SCHED_BATCH", 0, 1, 0).is_err());
        assert!(SchedulerState::for_tests("SCHED_IDLE", 0, 1, 0).is_err());
        assert!(SchedulerState::for_tests("SCHED_FIFO", 0, 0, 0).is_err());
        assert!(SchedulerState::for_tests("SCHED_FIFO", 0, 100, 0).is_err());
        assert!(SchedulerState::for_tests("SCHED_RR", 0, 0, 0).is_err());
        assert!(SchedulerState::for_tests("SCHED_RR", 0, -1, 0).is_err());
    }

    #[fuchsia::test]
    fn resolve_role_name_for_tests_enforces_leader_name_invariant() {
        let mut builder = RoleOverrides::new();
        builder.add("app.leader").processes(["app"]).threads(["app"]).is_leader(true);
        let overrides = builder.build().expect("valid patterns");
        let state = SchedulerState::for_tests("SCHED_NORMAL", 0, 0, 0).expect("valid state");

        assert_eq!(
            SchedulerManager::resolve_role_name_for_tests(
                &overrides,
                "app",
                "app",
                "/",
                true,
                &state,
                DEFAULT_SYSTEM_MODE,
            )
            .expect("leader with matching process and thread names"),
            ("app.leader", false)
        );
        assert_eq!(
            SchedulerManager::resolve_role_name_for_tests(
                &overrides,
                "app",
                "worker",
                "/",
                false,
                &state,
                DEFAULT_SYSTEM_MODE,
            )
            .expect("non-leader with distinct process and thread names"),
            ("fuchsia.starnix.fair.16", false)
        );

        let err = SchedulerManager::resolve_role_name_for_tests(
            &overrides,
            "app",
            "main",
            "/",
            true,
            &state,
            DEFAULT_SYSTEM_MODE,
        )
        .expect_err("leader with process != thread must fail");
        assert!(
            format!("{err:#}").contains("is_leader=true requires matching process_name"),
            "{err:#}"
        );
    }

    async fn run_with_recording_role_manager(
        overrides: RoleOverrides,
        failing_role: Option<&'static str>,
        callback: impl FnOnce(&mut CurrentTask, &Arc<Mutex<Vec<String>>>) + Send + Sync + 'static,
    ) {
        let committed_roles = Arc::new(Mutex::new(Vec::<String>::new()));
        let committed_roles_server = committed_roles.clone();
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let (role_manager, server_end) = fidl::endpoints::create_sync_proxy::<RoleManagerMarker>();
        let server_thread = thread::spawn(move || {
            let mut executor = LocalExecutor::default();
            executor.run_singlethreaded(async move {
                let mut stream = server_end.into_stream().take_until(stop_rx);
                while let Some(Ok(request)) = stream.next().await {
                    match request {
                        RoleManagerRequest::GetProfileForRole { responder, .. } => {
                            let _ = responder.send(Err(zx::Status::NOT_SUPPORTED.into_raw()));
                        }
                        RoleManagerRequest::SetRole { payload, responder } => {
                            let role = payload.role.map(|r| r.role).unwrap_or_default();
                            if failing_role == Some(role.as_str()) {
                                let _ = responder.send(Err(zx::Status::INTERNAL.into_raw()));
                            } else {
                                committed_roles_server.lock().push(role);
                                let _ = responder.send(Ok(RoleManagerSetRoleResponse::default()));
                            }
                        }
                        _ => panic!("unexpected RoleManagerRequest"),
                    }
                }
            });
        });

        let manager = SchedulerManager::new_for_tests(Some(role_manager), overrides);
        spawn_kernel_with_scheduler_and_run_sync(manager, move |current_task| {
            callback(current_task, &committed_roles);
        })
        .await;
        let _ = stop_tx.send(());
        server_thread.join().unwrap();
    }

    async fn run_with_fake_role_manager(
        overrides: RoleOverrides,
        callback: impl FnOnce(&mut CurrentTask) + Send + Sync + 'static,
    ) {
        run_with_recording_role_manager(overrides, None, |current_task, _| callback(current_task))
            .await;
    }

    fn clone_task_with_thread_for_test(
        creator: &CurrentTask,
        flags: u64,
        exit_signal: Option<Signal>,
    ) -> AutoReleasableTask {
        let task = creator.clone_task_for_test(flags, exit_signal);
        let thread = creator.running_state().thread.get().unwrap().clone();
        task.running_state().thread.set(thread).unwrap();
        task
    }

    #[fuchsia::test]
    async fn forked_process_without_exec_does_not_inherit_parent_deadline_role() {
        let mut builder = RoleOverrides::new();
        builder
            .add("phone.surfaceflinger.main")
            .processes(["surfaceflinger"])
            .threads(["surfaceflinger"]);

        run_with_fake_role_manager(builder.build().unwrap(), |current_task| {
            current_task.set_command_name(TaskCommand::new(b"surfaceflinger"));
            assert_eq!(
                current_task.scheduler_state.lock().committed_role_name.as_deref(),
                Some("phone.surfaceflinger.main")
            );

            // Set a non-default Linux priority on the parent before forking. The parent keeps its
            // name-based override while the forked child inherits the Linux nice priority.
            let parent_nice = NormalPriority::from_setpriority_syscall(10);
            current_task.set_scheduler_nice(parent_nice).expect("set nice");
            assert_eq!(
                current_task.scheduler_state.lock().committed_role_name.as_deref(),
                Some("phone.surfaceflinger.main")
            );

            // Fork a new child process (without CLONE_THREAD). The child has not called execve()
            // or PR_SET_NAME, so it should inherit the parent's Linux nice priority
            // ("fuchsia.starnix.fair.11") instead of the parent's name-based deadline role.
            let forked_child = clone_task_with_thread_for_test(current_task, 0, Some(SIGCHLD));

            // Simulate execute_task() syncing the newly created child's scheduler role.
            forked_child.sync_scheduler_state_to_role().expect("sync role");

            assert_eq!(
                forked_child.scheduler_state.lock().committed_role_name.as_deref(),
                Some("fuchsia.starnix.fair.11"),
                "Forked child process should inherit parent's nice priority instead of parent's deadline role"
            );
        })
        .await;
    }

    #[fuchsia::test]
    async fn cloned_thread_without_rename_does_not_inherit_creator_deadline_role() {
        let mut builder = RoleOverrides::new();
        builder.add("phone.render_thread").threads(["RenderThread"]);

        run_with_fake_role_manager(builder.build().unwrap(), |current_task| {
            current_task.set_command_name(TaskCommand::new(b"com.android.chrome"));
            assert_eq!(
                current_task.scheduler_state.lock().committed_role_name.as_deref(),
                Some(SchedulerState::default().role_name())
            );

            let clone_thread_flags = (CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64;

            // Spawn the real RenderThread and explicitly name it via set_command_name (PR_SET_NAME).
            let render_thread =
                clone_task_with_thread_for_test(current_task, clone_thread_flags, None);
            render_thread.sync_scheduler_state_to_role().expect("sync role");
            render_thread.set_command_name(TaskCommand::new(b"RenderThread"));
            assert_eq!(
                render_thread.scheduler_state.lock().committed_role_name.as_deref(),
                Some("phone.render_thread")
            );

            // Now RenderThread spawns an unnamed background worker thread via pthread_create
            // (CLONE_THREAD) that never calls PR_SET_NAME, and even lowers its nice priority.
            let unnamed_worker =
                clone_task_with_thread_for_test(&render_thread, clone_thread_flags, None);
            unnamed_worker.sync_scheduler_state_to_role().expect("sync role");
            let bg_nice = NormalPriority::from_setpriority_syscall(10);
            unnamed_worker.set_scheduler_nice(bg_nice).expect("set nice");
            let expected_bg_role = unnamed_worker.scheduler_state.lock().role_name();

            assert_eq!(
                unnamed_worker.scheduler_state.lock().committed_role_name.as_deref(),
                Some(expected_bg_role),
                "Unnamed child thread cloned from RenderThread was pinned to RenderThread's deadline role"
            );

            // Explicitly setting the same name it inherited transitions it to the deadline role.
            unnamed_worker.set_command_name(TaskCommand::new(b"RenderThread"));
            assert_eq!(
                unnamed_worker.scheduler_state.lock().committed_role_name.as_deref(),
                Some("phone.render_thread")
            );
        })
        .await;
    }

    #[fuchsia::test]
    async fn cloned_thread_from_main_thread_without_rename_does_not_inherit_main_deadline_role() {
        let mut builder = RoleOverrides::new();
        builder
            .add("phone.surfaceflinger.main")
            .processes(["surfaceflinger"])
            .threads(["surfaceflinger"]);

        run_with_fake_role_manager(builder.build().unwrap(), |current_task| {
            current_task.set_command_name(TaskCommand::new(b"surfaceflinger"));
            assert_eq!(
                current_task.scheduler_state.lock().committed_role_name.as_deref(),
                Some("phone.surfaceflinger.main")
            );

            let clone_thread_flags = (CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64;

            // Main thread ("surfaceflinger") spawns an unnamed worker thread via CLONE_THREAD
            // that never calls PR_SET_NAME.
            let unnamed_worker =
                clone_task_with_thread_for_test(current_task, clone_thread_flags, None);
            unnamed_worker.sync_scheduler_state_to_role().expect("sync role");

            assert_eq!(
                unnamed_worker.scheduler_state.lock().committed_role_name.as_deref(),
                Some(SchedulerState::default().role_name()),
                "Unnamed worker thread cloned from main thread was pinned to main thread's deadline role"
            );
        })
        .await;
    }

    #[fuchsia::test]
    async fn cloned_unnamed_thread_still_matches_cgroup_and_process_wildcard_overrides() {
        let mut builder = RoleOverrides::new();
        builder.add("phone.render_thread").threads(["RenderThread"]);
        builder.add("phone.foreground").processes(["system_server"]);
        builder.add("phone.top_app.bg").cgroups(["/top-app"]).min_nice(1);
        builder.add("phone.top_app").cgroups(["/top-app"]);
        builder.add("phone.background").cgroups(["/background"]);

        run_with_fake_role_manager(builder.build().unwrap(), |current_task| {
            current_task.write().cpuset_path = "/top-app".to_string();
            current_task.set_command_name(TaskCommand::new(b"com.android.chrome"));
            assert_eq!(
                current_task.scheduler_state.lock().committed_role_name.as_deref(),
                Some("phone.top_app")
            );

            let clone_thread_flags = (CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64;

            // Spawn RenderThread in /top-app; it matches the specific thread rule.
            let render_thread =
                clone_task_with_thread_for_test(current_task, clone_thread_flags, None);
            render_thread.set_command_name(TaskCommand::new(b"RenderThread"));
            assert_eq!(
                render_thread.scheduler_state.lock().committed_role_name.as_deref(),
                Some("phone.render_thread")
            );

            // RenderThread spawns an unnamed worker thread in /top-app. It must not inherit
            // "phone.render_thread", but must still match the cgroup wildcard rule "phone.top_app".
            let unnamed_worker =
                clone_task_with_thread_for_test(&render_thread, clone_thread_flags, None);
            unnamed_worker.sync_scheduler_state_to_role().expect("sync role");
            assert_eq!(
                unnamed_worker.scheduler_state.lock().committed_role_name.as_deref(),
                Some("phone.top_app")
            );

            // Lowering nice on the unnamed worker in /top-app matches "phone.top_app.bg".
            let bg_nice = NormalPriority::from_setpriority_syscall(10);
            unnamed_worker.set_scheduler_nice(bg_nice).expect("set nice");
            assert_eq!(
                unnamed_worker.scheduler_state.lock().committed_role_name.as_deref(),
                Some("phone.top_app.bg")
            );

            // Moving the unnamed worker to /background demotes it to "phone.background".
            unnamed_worker.write().cpuset_path = "/background".to_string();
            unnamed_worker.sync_scheduler_state_to_role().expect("sync role");
            assert_eq!(
                unnamed_worker.scheduler_state.lock().committed_role_name.as_deref(),
                Some("phone.background")
            );

            // Process-wide rule (`processes: ["system_server"]`, no thread filter) applies to
            // unnamed worker threads in that process.
            let system_server = clone_task_with_thread_for_test(current_task, 0, Some(SIGCHLD));
            system_server.write().cpuset_path = "/".to_string();
            system_server.set_command_name(TaskCommand::new(b"system_server"));
            let ss_unnamed_worker =
                clone_task_with_thread_for_test(&system_server, clone_thread_flags, None);
            ss_unnamed_worker.sync_scheduler_state_to_role().expect("sync role");
            assert_eq!(
                ss_unnamed_worker.scheduler_state.lock().committed_role_name.as_deref(),
                Some("phone.foreground")
            );
        })
        .await;
    }

    #[fuchsia::test]
    async fn named_thread_in_forked_child_does_not_match_parent_process_override_before_leader_rename()
     {
        let mut builder = RoleOverrides::new();
        builder
            .add("phone.surfaceflinger.main")
            .processes(["surfaceflinger"])
            .threads(["surfaceflinger"]);
        builder
            .add("phone.surfaceflinger.binder")
            .processes(["surfaceflinger"])
            .thread_prefix("binder:");

        run_with_fake_role_manager(builder.build().unwrap(), |current_task| {
            current_task.set_command_name(TaskCommand::new(b"surfaceflinger"));
            assert_eq!(
                current_task.scheduler_state.lock().committed_role_name.as_deref(),
                Some("phone.surfaceflinger.main")
            );

            // Fork a child process that has not called execve or renamed its leader.
            let forked_child = clone_task_with_thread_for_test(current_task, 0, Some(SIGCHLD));
            assert_eq!(forked_child.explicit_command(), None);
            // Simulate execute_task() committing the child's initial default role.
            forked_child.sync_scheduler_state_to_role().expect("sync role");
            assert_eq!(
                forked_child.scheduler_state.lock().committed_role_name.as_deref(),
                Some(SchedulerState::default().role_name())
            );

            let clone_thread_flags = (CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64;

            // Spawn a thread inside the forked child and explicitly name it "binder:123".
            // Because the child's leader has not explicitly set its process name, the thread must
            // not match the parent's `processes: ["surfaceflinger"]` override.
            let child_binder_thread =
                clone_task_with_thread_for_test(&forked_child, clone_thread_flags, None);
            child_binder_thread.set_command_name(TaskCommand::new(b"binder:123"));
            assert_eq!(
                child_binder_thread.scheduler_state.lock().committed_role_name.as_deref(),
                Some(SchedulerState::default().role_name())
            );

            // Once the child process leader explicitly sets its name (even to the same name it
            // inherited), both the leader and its sibling binder thread match the process-scoped
            // overrides.
            forked_child.set_command_name(TaskCommand::new(b"surfaceflinger"));
            assert_eq!(
                forked_child.scheduler_state.lock().committed_role_name.as_deref(),
                Some("phone.surfaceflinger.main")
            );
            assert_eq!(
                child_binder_thread.scheduler_state.lock().committed_role_name.as_deref(),
                Some("phone.surfaceflinger.binder")
            );
        })
        .await;
    }
}
