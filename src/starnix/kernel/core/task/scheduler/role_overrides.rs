// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#[cfg(test)]
use super::manager::DEFAULT_SYSTEM_MODE;
use crate::task::SCHED_CAPACITY_SCALE;
use anyhow::{Error, ensure};
use bstr::ByteSlice;
use starnix_task_command::TaskCommand;

/// String filter specification for a role-override field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StringFilter {
    /// Matches a single literal string by exact equality. This is an optimization for heap and
    /// comparison purposes. In the many cases where `AnyOf(Vec<String>)` contains only a single
    /// string, we flatten it into a singular `Exact(String)` reference.
    Exact(String),
    /// Matches any of a non-empty list of literal strings by exact equality.
    AnyOf(Vec<String>),
    /// Matches strings starting with a non-empty literal prefix.
    Prefix(String),
}

/// Characters indicating regular-expression syntax that are rejected in literal string filters so
/// legacy regex patterns (e.g. from rebase/merge conflicts) fail fast at container startup instead
/// of silently failing to match at runtime.
const DISALLOWED_REGEX_CHARS: &[char] = &['^', '$', '*', '+', '?', '|', '\\'];

impl StringFilter {
    /// Matches any of the provided literal strings by exact equality, flattening single-element
    /// iterators into [`Self::Exact`].
    pub fn any_of<I, S>(options: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut iter = options.into_iter().map(Into::into);
        match (iter.next(), iter.next()) {
            (Some(single), None) => Self::Exact(single),
            (Some(first), Some(second)) => {
                let mut items = Vec::with_capacity(2 + iter.size_hint().0);
                items.push(first);
                items.push(second);
                items.extend(iter);
                Self::AnyOf(items)
            }
            (None, _) => Self::AnyOf(Vec::new()),
        }
    }

    fn ensure_no_regex_syntax(value: &str, field_name: &str) -> Result<(), Error> {
        ensure!(
            !value.contains(DISALLOWED_REGEX_CHARS),
            "{field_name} filter {value:?} contains unsupported regex syntax; use literal strings, lists, or `*_prefix` fields instead"
        );
        Ok(())
    }

    fn validate(&self, field_name: &str) -> Result<(), Error> {
        match self {
            Self::Exact(s) => Self::ensure_no_regex_syntax(s, field_name),
            Self::AnyOf(items) => {
                ensure!(!items.is_empty(), "{field_name} filter list must not be empty");
                for item in items {
                    Self::ensure_no_regex_syntax(item, field_name)?;
                }
                Ok(())
            }
            Self::Prefix(prefix) => {
                ensure!(!prefix.is_empty(), "{field_name} prefix must not be empty");
                Self::ensure_no_regex_syntax(prefix, field_name)
            }
        }
    }

    #[inline]
    fn is_match(&self, candidate: &str) -> bool {
        match self {
            Self::Exact(expected) => candidate == expected,
            Self::AnyOf(options) => options.iter().any(|opt| candidate == opt),
            Self::Prefix(prefix) => candidate.starts_with(prefix.as_str()),
        }
    }
}

/// Task identity specificity layer in the role-override waterfall.
///
/// Rules are evaluated from the most specific `(process, thread)` identity to the most general:
/// 1. `ProcessAndThread`: explicit process and thread command filters.
/// 2. `Thread`: explicit thread command filter across any process.
/// 3. `Process`: explicit process command filter across any thread.
/// 4. `Unidentified`: no process or thread command filter (matched purely by state modifiers).
#[derive(Debug)]
enum IdentityLayer {
    ProcessAndThread { process: StringFilter, thread: StringFilter },
    Thread { thread: StringFilter },
    Process { process: StringFilter },
    Unidentified,
}

impl IdentityLayer {
    fn new(process: Option<StringFilter>, thread: Option<StringFilter>) -> Self {
        match (process, thread) {
            (Some(process), Some(thread)) => Self::ProcessAndThread { process, thread },
            (None, Some(thread)) => Self::Thread { thread },
            (Some(process), None) => Self::Process { process },
            (None, None) => Self::Unidentified,
        }
    }

    /// Returns the waterfall evaluation rank (`1..=4`), where lower ranks have higher precedence.
    #[inline]
    fn rank(&self) -> u8 {
        match self {
            Self::ProcessAndThread { .. } => 1,
            Self::Thread { .. } => 2,
            Self::Process { .. } => 3,
            Self::Unidentified => 4,
        }
    }

    #[inline]
    fn matches(&self, process_name: Option<&str>, thread_name: Option<&str>) -> bool {
        match self {
            Self::ProcessAndThread { process, thread } => {
                process_name.is_some_and(|p| process.is_match(p))
                    && thread_name.is_some_and(|t| thread.is_match(t))
            }
            Self::Thread { thread } => thread_name.is_some_and(|t| thread.is_match(t)),
            Self::Process { process } => process_name.is_some_and(|p| process.is_match(p)),
            Self::Unidentified => true,
        }
    }
}

/// Dynamic state predicates that qualify a rule within an [`IdentityLayer`].
///
/// Within the same [`IdentityLayer`], rules that constrain `cgroup` are evaluated before rules
/// that leave `cgroup` unconstrained, and within each of those buckets, rules with additional
/// state modifiers (`is_leader`, `min_nice`, `max_nice`, `uclamp_min`, `system_mode`) are
/// evaluated before unqualified baseline rules. If a rule's state modifiers do not match the
/// task's current runtime state, evaluation falls through to subsequent rules.
#[derive(Debug, Default)]
struct StateModifiers {
    cgroup: Option<StringFilter>,
    is_leader: Option<bool>,
    min_nice: Option<i8>,
    max_nice: Option<i8>,
    uclamp_min: Option<(u32, u32)>,
    system_mode: Option<StringFilter>,
}

impl StateModifiers {
    #[inline]
    fn has_non_cgroup_modifiers(&self) -> bool {
        self.is_leader.is_some()
            || self.min_nice.is_some()
            || self.max_nice.is_some()
            || self.uclamp_min.is_some()
            || self.system_mode.is_some()
    }

    /// Returns `(is_cgroup_unconstrained, has_no_other_modifiers)` for waterfall sorting, where
    /// lower values (`false` before `true`) have higher precedence.
    #[inline]
    fn specificity_key(&self) -> (bool, bool) {
        (self.cgroup.is_none(), !self.has_non_cgroup_modifiers())
    }

    #[inline]
    fn matches_without_system_mode(
        &self,
        cgroup_path: &str,
        is_leader: bool,
        nice: i8,
        uclamp_min: u32,
    ) -> bool {
        self.is_leader.is_none_or(|expected| expected == is_leader)
            && self.uclamp_min.is_none_or(|(min, max)| uclamp_min >= min && uclamp_min <= max)
            && self.min_nice.is_none_or(|min| nice >= min)
            && self.max_nice.is_none_or(|max| nice <= max)
            && self.cgroup.as_ref().is_none_or(|f| f.is_match(cgroup_path))
    }
}

#[derive(Debug)]
struct RoleOverrideRule {
    identity: IdentityLayer,
    state: StateModifiers,
    role_name: String,
}

/// Per-container overrides for thread roles, ordered by [`IdentityLayer`] and [`StateModifiers`]
/// precedence.
#[derive(Debug, Default)]
pub struct RoleOverrides {
    rules: Vec<RoleOverrideRule>,
}

impl RoleOverrides {
    /// Create a new builder for role overrides.
    pub fn new() -> RoleOverridesBuilder {
        RoleOverridesBuilder::default()
    }

    /// Returns true if transitioning from `previous_mode` to `new_mode` changes the match outcome
    /// of at least one `system_mode` filter rule.
    pub(super) fn has_system_mode_transition(&self, previous_mode: &str, new_mode: &str) -> bool {
        if previous_mode == new_mode {
            return false;
        }
        self.rules
            .iter()
            .filter_map(|rule| rule.state.system_mode.as_ref())
            .any(|filter| filter.is_match(previous_mode) != filter.is_match(new_mode))
    }

    /// Returns the role names of all override rules that can match in `mode` (both
    /// `system_mode`-filtered rules matching `mode` and unconditional fallback rules).
    pub(super) fn role_names_for_system_mode<'a>(
        &'a self,
        mode: &'a str,
    ) -> impl Iterator<Item = &'a str> + 'a {
        self.rules.iter().filter_map(move |rule| {
            rule.state
                .system_mode
                .as_ref()
                .is_none_or(|filter| filter.is_match(mode))
                .then_some(rule.role_name.as_str())
        })
    }

    /// Get the overridden role name (if any) for provided process, thread, and cgroup names using
    /// default task attributes (`is_leader = false`, `nice = 0`, `uclamp_min = 0`, and
    /// `DEFAULT_SYSTEM_MODE`).
    #[cfg(test)]
    fn get_role_name(
        &self,
        process_name: &TaskCommand,
        thread_name: &TaskCommand,
        cgroup_path: &str,
    ) -> Option<&str> {
        self.get_role_name_with_filters(
            Some(process_name),
            Some(thread_name),
            cgroup_path,
            false,
            0,
            0,
            DEFAULT_SYSTEM_MODE,
        )
        .0
    }

    /// Returns `(role_name, is_system_mode_dependent)` for the provided task attributes and active
    /// `system_mode` in a single pass.
    ///
    /// A `None` `process_name` or `thread_name` represents an inherited command name that has not
    /// been explicitly set (e.g. after `fork` or `clone` before `execve` or `PR_SET_NAME`), and
    /// will not match rules that filter on that name while still matching rules that leave it
    /// unconstrained.
    ///
    /// `is_system_mode_dependent` is `true` if the task's attributes (`is_leader`, `uclamp_min`,
    /// `nice`, `cgroup_path`, `process_name`, `thread_name`) match at least one `system_mode`-gated
    /// rule before any unconditional rule match.
    pub(super) fn get_role_name_with_filters(
        &self,
        process_name: Option<&TaskCommand>,
        thread_name: Option<&TaskCommand>,
        cgroup_path: &str,
        is_leader: bool,
        nice: i8,
        uclamp_min: u32,
        system_mode: &str,
    ) -> (Option<&str>, bool) {
        if self.rules.is_empty() {
            return (None, false);
        }
        let process_name = process_name.and_then(|name| name.as_bytes().to_str().ok());
        let thread_name = thread_name.and_then(|name| name.as_bytes().to_str().ok());
        let mut is_system_mode_dependent = false;
        for rule in &self.rules {
            if rule.identity.matches(process_name, thread_name)
                && rule.state.matches_without_system_mode(cgroup_path, is_leader, nice, uclamp_min)
            {
                if let Some(mode_filter) = rule.state.system_mode.as_ref() {
                    is_system_mode_dependent = true;
                    if mode_filter.is_match(system_mode) {
                        return (Some(rule.role_name.as_str()), true);
                    }
                } else {
                    return (Some(rule.role_name.as_str()), is_system_mode_dependent);
                }
            }
        }
        (None, is_system_mode_dependent)
    }
}

#[derive(Debug, Default)]
struct RuleSpec {
    role_name: String,
    process: Option<StringFilter>,
    thread: Option<StringFilter>,
    cgroup: Option<StringFilter>,
    is_leader: Option<bool>,
    min_nice: Option<i8>,
    max_nice: Option<i8>,
    uclamp_min: Option<(u32, u32)>,
    system_mode: Option<StringFilter>,
}

/// Fluent builder for configuring a single role override rule.
#[derive(Debug)]
pub struct RuleBuilder<'a> {
    spec: &'a mut RuleSpec,
}

/// Generates the shared list, prefix, and optional filter setters for each string dimension.
macro_rules! impl_string_filter_setters {
    ($field:ident, $plural:ident, $prefix:ident, $with:ident) => {
        /// Filter by a non-empty list of exact string matches.
        pub fn $plural<I, S>(&mut self, options: I) -> &mut Self
        where
            I: IntoIterator<Item = S>,
            S: Into<String>,
        {
            self.spec.$field = Some(StringFilter::any_of(options));
            self
        }

        /// Filter by a non-empty string prefix.
        pub fn $prefix(&mut self, prefix: impl Into<String>) -> &mut Self {
            self.spec.$field = Some(StringFilter::Prefix(prefix.into()));
            self
        }

        /// Filter by an optional [`StringFilter`].
        pub fn $with(&mut self, filter: Option<StringFilter>) -> &mut Self {
            self.spec.$field = filter;
            self
        }
    };
}

impl<'a> RuleBuilder<'a> {
    impl_string_filter_setters!(process, processes, process_prefix, with_process);
    impl_string_filter_setters!(thread, threads, thread_prefix, with_thread);
    impl_string_filter_setters!(cgroup, cgroups, cgroup_prefix, with_cgroup);
    impl_string_filter_setters!(system_mode, system_modes, system_mode_prefix, with_system_mode);

    /// Filter by whether the task is the thread-group leader (`tid == pid`).
    pub fn is_leader(&mut self, is_leader: bool) -> &mut Self {
        self.spec.is_leader = Some(is_leader);
        self
    }

    /// Filter by optional thread-group leader status.
    pub fn with_is_leader(&mut self, is_leader: Option<bool>) -> &mut Self {
        self.spec.is_leader = is_leader;
        self
    }

    /// Filter by minimum Linux nice value (`-20..=19`, inclusive).
    pub fn min_nice(&mut self, min_nice: i8) -> &mut Self {
        self.spec.min_nice = Some(min_nice);
        self
    }

    /// Filter by optional minimum Linux nice value.
    pub fn with_min_nice(&mut self, min_nice: Option<i8>) -> &mut Self {
        self.spec.min_nice = min_nice;
        self
    }

    /// Filter by maximum Linux nice value (`-20..=19`, inclusive).
    pub fn max_nice(&mut self, max_nice: i8) -> &mut Self {
        self.spec.max_nice = Some(max_nice);
        self
    }

    /// Filter by optional maximum Linux nice value.
    pub fn with_max_nice(&mut self, max_nice: Option<i8>) -> &mut Self {
        self.spec.max_nice = max_nice;
        self
    }

    /// Filter by inclusive `[min, max]` range (`0..=1024`) for `uclamp.min`.
    pub fn uclamp_min(&mut self, range: (u32, u32)) -> &mut Self {
        self.spec.uclamp_min = Some(range);
        self
    }

    /// Filter by optional inclusive `[min, max]` range for `uclamp.min`.
    pub fn with_uclamp_min(&mut self, range: Option<(u32, u32)>) -> &mut Self {
        self.spec.uclamp_min = range;
        self
    }
}

/// Builder for [`RoleOverrides`].
#[derive(Debug, Default)]
pub struct RoleOverridesBuilder {
    rules: Vec<RuleSpec>,
}

impl RoleOverridesBuilder {
    /// Begin adding a new role override rule for `role_name`.
    pub fn add(&mut self, role_name: impl Into<String>) -> RuleBuilder<'_> {
        let index = self.rules.len();
        self.rules.push(RuleSpec { role_name: role_name.into(), ..Default::default() });
        RuleBuilder { spec: &mut self.rules[index] }
    }

    /// Validate all filters and return a [`RoleOverrides`] sorted by waterfall specificity.
    pub fn build(self) -> Result<RoleOverrides, Error> {
        const MIN_NICE: i8 = -20;
        const MAX_NICE: i8 = 19;

        let mut rules = Vec::with_capacity(self.rules.len());
        for spec in self.rules {
            if let Some(min_nice) = spec.min_nice {
                ensure!(
                    (MIN_NICE..=MAX_NICE).contains(&min_nice),
                    "min_nice={min_nice} outside valid Linux range [{MIN_NICE}, {MAX_NICE}]"
                );
            }
            if let Some(max_nice) = spec.max_nice {
                ensure!(
                    (MIN_NICE..=MAX_NICE).contains(&max_nice),
                    "max_nice={max_nice} outside valid Linux range [{MIN_NICE}, {MAX_NICE}]"
                );
            }
            if let (Some(min_nice), Some(max_nice)) = (spec.min_nice, spec.max_nice) {
                ensure!(
                    min_nice <= max_nice,
                    "nice range [{min_nice}, {max_nice}] must satisfy min_nice <= max_nice"
                );
            }
            if let Some((min, max)) = spec.uclamp_min {
                ensure!(
                    min <= max && max <= SCHED_CAPACITY_SCALE,
                    "uclamp_min range [{min}, {max}] must satisfy min <= max <= {SCHED_CAPACITY_SCALE}"
                );
            }
            for (filter, name) in [
                (&spec.process, "process"),
                (&spec.thread, "thread"),
                (&spec.cgroup, "cgroup"),
                (&spec.system_mode, "system_mode"),
            ] {
                if let Some(f) = filter {
                    f.validate(name)?;
                }
            }

            let identity = IdentityLayer::new(spec.process, spec.thread);
            let state = StateModifiers {
                cgroup: spec.cgroup,
                is_leader: spec.is_leader,
                min_nice: spec.min_nice,
                max_nice: spec.max_nice,
                uclamp_min: spec.uclamp_min,
                system_mode: spec.system_mode,
            };
            rules.push(RoleOverrideRule { identity, state, role_name: spec.role_name });
        }

        // Stable sort by identity layer first, then cgroup-constrained rules before cgroup-agnostic
        // rules, then state-modified rules before baseline rules, preserving declaration order
        // within each bucket.
        rules.sort_by_key(|rule| (rule.identity.rank(), rule.state.specificity_key()));

        Ok(RoleOverrides { rules })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn str_role_name<'a>(
        mappings: &'a RoleOverrides,
        process_name: &str,
        thread_name: &str,
        cpuset_path: &str,
    ) -> Option<&'a str> {
        mappings.get_role_name(
            &TaskCommand::new(process_name.as_bytes()),
            &TaskCommand::new(thread_name.as_bytes()),
            cpuset_path,
        )
    }

    #[fuchsia::test]
    fn exact_list_and_prefix_filters() {
        assert_eq!(
            StringFilter::any_of(["surfaceflinger"]),
            StringFilter::Exact("surfaceflinger".to_string())
        );
        assert_eq!(
            StringFilter::any_of(["a", "b"]),
            StringFilter::AnyOf(vec!["a".to_string(), "b".to_string()])
        );

        let mut builder = RoleOverrides::new();
        builder.add("sf_main").processes(["surfaceflinger"]).threads(["surfaceflinger"]);
        builder.add("sys_critical").processes(["system_server"]).threads([
            "ActivityManager",
            "android.ui",
            "PackageManager",
        ]);
        builder.add("sys_binder").processes(["system_server"]).thread_prefix("binder:");
        builder.add("composer").process_prefix("android.hardware.graphics.compo");
        builder.add("bg_cgroup").cgroups(["/background", "/system-background", "/restricted"]);
        builder.add("bg_subtree").cgroup_prefix("/background/");
        let mappings = builder.build().unwrap();

        assert_eq!(
            str_role_name(&mappings, "surfaceflinger", "surfaceflinger", "/"),
            Some("sf_main")
        );
        // Exact match must not match substrings.
        assert_eq!(str_role_name(&mappings, "surfaceflinger_extra", "surfaceflinger", "/"), None);

        assert_eq!(
            str_role_name(&mappings, "system_server", "android.ui", "/"),
            Some("sys_critical")
        );
        // Exact list treats `.` literally.
        assert_eq!(str_role_name(&mappings, "system_server", "androidXui", "/"), None);

        assert_eq!(
            str_role_name(&mappings, "system_server", "binder:1024_2", "/"),
            Some("sys_binder")
        );
        // Prefix match requires the prefix at the start of the string.
        assert_eq!(str_role_name(&mappings, "system_server", "binder", "/"), None);
        assert_eq!(str_role_name(&mappings, "system_server", "my_binder:1024_2", "/"), None);

        assert_eq!(
            str_role_name(&mappings, "android.hardware.graphics.composer3", "worker", "/"),
            Some("composer")
        );
        assert_eq!(
            str_role_name(&mappings, "other", "worker", "/system-background"),
            Some("bg_cgroup")
        );
        assert_eq!(
            str_role_name(&mappings, "other", "worker", "/background/child"),
            Some("bg_subtree")
        );
        assert_eq!(str_role_name(&mappings, "other", "worker", "/foreground"), None);
    }

    #[fuchsia::test]
    fn cgroup_patterns() {
        let mut builder = RoleOverrides::new();
        builder.add("bg_role").processes(["proc"]).threads(["thread"]).cgroups(["/background"]);
        builder.add("fg_role").processes(["proc"]).threads(["thread"]).cgroups(["/foreground"]);
        builder.add("default_role").processes(["proc"]).threads(["thread"]);
        let mappings = builder.build().unwrap();

        assert_eq!(str_role_name(&mappings, "proc", "thread", "/background"), Some("bg_role"));
        assert_eq!(str_role_name(&mappings, "proc", "thread", "/foreground"), Some("fg_role"));
        assert_eq!(str_role_name(&mappings, "proc", "thread", "/other"), Some("default_role"));
        assert_eq!(str_role_name(&mappings, "proc", "thread", "/"), Some("default_role"));
    }

    #[fuchsia::test]
    fn leader_and_nice_filters() {
        let mut builder = RoleOverrides::new();
        builder.add("leader_role").cgroups(["/active"]).is_leader(true);
        builder.add("low_prio_worker_role").cgroups(["/active"]).min_nice(1);
        builder.add("boosted_worker_role").cgroups(["/active"]).max_nice(-1);
        builder.add("default_worker_role").cgroups(["/active"]);
        let mappings = builder.build().unwrap();

        let proc_cmd = TaskCommand::new(b"app");
        let worker_cmd = TaskCommand::new(b"worker");

        assert_eq!(
            mappings.get_role_name_with_filters(
                Some(&proc_cmd),
                Some(&proc_cmd),
                "/active",
                true,
                0,
                0,
                "NOMINAL",
            ),
            (Some("leader_role"), false)
        );
        assert_eq!(
            mappings.get_role_name_with_filters(
                Some(&proc_cmd),
                Some(&worker_cmd),
                "/active",
                false,
                0,
                0,
                "NOMINAL",
            ),
            (Some("default_worker_role"), false)
        );
        assert_eq!(
            mappings.get_role_name_with_filters(
                Some(&proc_cmd),
                Some(&worker_cmd),
                "/active",
                false,
                10,
                0,
                "NOMINAL",
            ),
            (Some("low_prio_worker_role"), false)
        );
        assert_eq!(
            mappings.get_role_name_with_filters(
                Some(&proc_cmd),
                Some(&worker_cmd),
                "/active",
                false,
                -2,
                0,
                "NOMINAL",
            ),
            (Some("boosted_worker_role"), false)
        );
    }

    #[fuchsia::test]
    fn uclamp_min_and_system_mode_patterns() {
        let mut builder = RoleOverrides::new();
        builder
            .add("render_thread_high_boost")
            .thread_prefix("RenderThread")
            .cgroups(["/top-app"])
            .uclamp_min((512, 1024));
        builder
            .add("render_thread_low_boost")
            .thread_prefix("RenderThread")
            .cgroups(["/top-app"])
            .uclamp_min((1, 511));
        builder
            .add("render_thread_launch")
            .thread_prefix("RenderThread")
            .system_modes(["LAUNCH", "LAUNCH_EXTEND"]);
        builder.add("render_thread_default").thread_prefix("RenderThread");
        builder
            .add("launch_only_worker_role")
            .threads(["LaunchOnlyWorker"])
            .system_mode_prefix("LAUNCH");
        let mappings = builder.build().unwrap();

        let proc = TaskCommand::new(b"com.example.app");
        let thread = TaskCommand::new(b"RenderThread");
        let launch_only_thread = TaskCommand::new(b"LaunchOnlyWorker");
        let other_thread = TaskCommand::new(b"WorkerThread");

        assert_eq!(
            mappings.get_role_name_with_filters(
                Some(&proc),
                Some(&launch_only_thread),
                "/top-app",
                false,
                0,
                0,
                "NOMINAL",
            ),
            (None, true)
        );
        assert_eq!(
            mappings.get_role_name_with_filters(
                Some(&proc),
                Some(&launch_only_thread),
                "/top-app",
                false,
                0,
                0,
                "LAUNCH",
            ),
            (Some("launch_only_worker_role"), true)
        );

        assert_eq!(
            mappings.get_role_name_with_filters(
                Some(&proc),
                Some(&thread),
                "/top-app",
                false,
                0,
                0,
                "NOMINAL",
            ),
            (Some("render_thread_default"), true)
        );
        assert_eq!(
            mappings.get_role_name_with_filters(
                Some(&proc),
                Some(&thread),
                "/top-app",
                false,
                0,
                0,
                "LAUNCH",
            ),
            (Some("render_thread_launch"), true)
        );
        assert_eq!(
            mappings.get_role_name_with_filters(
                Some(&proc),
                Some(&thread),
                "/top-app",
                false,
                0,
                1,
                "NOMINAL",
            ),
            (Some("render_thread_low_boost"), false)
        );
        assert_eq!(
            mappings.get_role_name_with_filters(
                Some(&proc),
                Some(&thread),
                "/top-app",
                false,
                0,
                256,
                "NOMINAL",
            ),
            (Some("render_thread_low_boost"), false)
        );
        assert_eq!(
            mappings.get_role_name_with_filters(
                Some(&proc),
                Some(&thread),
                "/top-app",
                false,
                0,
                511,
                "NOMINAL",
            ),
            (Some("render_thread_low_boost"), false)
        );
        assert_eq!(
            mappings.get_role_name_with_filters(
                Some(&proc),
                Some(&thread),
                "/top-app",
                false,
                0,
                512,
                "NOMINAL",
            ),
            (Some("render_thread_high_boost"), false)
        );
        assert_eq!(
            mappings.get_role_name_with_filters(
                Some(&proc),
                Some(&thread),
                "/top-app",
                false,
                0,
                768,
                "NOMINAL",
            ),
            (Some("render_thread_high_boost"), false)
        );
        assert_eq!(
            mappings.get_role_name_with_filters(
                Some(&proc),
                Some(&thread),
                "/top-app",
                false,
                0,
                1024,
                "NOMINAL",
            ),
            (Some("render_thread_high_boost"), false)
        );
        assert_eq!(
            mappings.get_role_name_with_filters(
                Some(&proc),
                Some(&thread),
                "/background",
                false,
                0,
                768,
                "NOMINAL",
            ),
            (Some("render_thread_default"), true)
        );
        assert_eq!(
            mappings.get_role_name_with_filters(
                Some(&proc),
                Some(&other_thread),
                "/top-app",
                false,
                0,
                0,
                "NOMINAL",
            ),
            (None, false)
        );

        assert!(!mappings.has_system_mode_transition("NOMINAL", "NOMINAL"));
        assert!(!mappings.has_system_mode_transition("NOMINAL", "DISPLAY_INACTIVE"));
        assert!(!mappings.has_system_mode_transition("LAUNCH", "LAUNCH_EXTEND"));
        assert!(mappings.has_system_mode_transition("NOMINAL", "LAUNCH"));
        assert!(mappings.has_system_mode_transition("LAUNCH_EXTEND", "NOMINAL"));
        assert_eq!(
            mappings.role_names_for_system_mode("LAUNCH").collect::<Vec<_>>(),
            vec![
                "render_thread_high_boost",
                "render_thread_low_boost",
                "render_thread_launch",
                "launch_only_worker_role",
                "render_thread_default",
            ]
        );
        assert_eq!(
            mappings.role_names_for_system_mode("LAUNCH_EXTEND").collect::<Vec<_>>(),
            vec![
                "render_thread_high_boost",
                "render_thread_low_boost",
                "render_thread_launch",
                "launch_only_worker_role",
                "render_thread_default",
            ]
        );
        assert_eq!(
            mappings.role_names_for_system_mode("NOMINAL").collect::<Vec<_>>(),
            vec!["render_thread_high_boost", "render_thread_low_boost", "render_thread_default"]
        );
    }

    #[fuchsia::test]
    fn waterfall_layer_and_modifier_precedence_independent_of_declaration_order() {
        let mut builder = RoleOverrides::new();
        // Declare from least specific to most specific and baseline before state-modified to
        // verify build-time waterfall sorting.
        builder.add("cgroup_default").cgroups(["/top-app"]);
        builder.add("cgroup_leader").cgroups(["/top-app"]).is_leader(true);
        builder.add("process_default").processes(["app"]);
        builder.add("process_boosted").processes(["app"]).uclamp_min((1, 1024));
        builder.add("process_in_bg").processes(["app"]).cgroups(["/background"]);
        builder.add("any_shared_worker").threads(["SharedWorker"]);
        builder.add("any_render_thread").threads(["RenderThread"]);
        builder.add("render_thread_bg").threads(["RenderThread"]).cgroups(["/background"]);
        builder.add("app_render_thread").processes(["app"]).threads(["RenderThread"]);
        builder
            .add("app_render_thread_launch")
            .processes(["app"])
            .threads(["RenderThread"])
            .system_modes(["LAUNCH"]);
        let mappings = builder.build().unwrap();

        let app = TaskCommand::new(b"app");
        let other_proc = TaskCommand::new(b"other");
        let render = TaskCommand::new(b"RenderThread");
        let shared_worker = TaskCommand::new(b"SharedWorker");
        let worker = TaskCommand::new(b"worker");

        // Layer 1 (ProcessAndThread): state-modified beats unqualified, and beats Layer 2 (Thread).
        assert_eq!(
            mappings.get_role_name_with_filters(
                Some(&app),
                Some(&render),
                "/top-app",
                false,
                0,
                0,
                "LAUNCH",
            ),
            (Some("app_render_thread_launch"), true)
        );
        assert_eq!(
            mappings.get_role_name_with_filters(
                Some(&app),
                Some(&render),
                "/top-app",
                false,
                0,
                0,
                "NOMINAL",
            ),
            (Some("app_render_thread"), true)
        );

        // Layer 2 (Thread): cgroup-constrained beats cgroup-agnostic, and beats Layer 3 (Process)
        // when no Layer 1 rule matches `(app, SharedWorker)`.
        assert_eq!(
            mappings.get_role_name_with_filters(
                Some(&app),
                Some(&shared_worker),
                "/background",
                false,
                0,
                512,
                "NOMINAL",
            ),
            (Some("any_shared_worker"), false)
        );
        assert_eq!(
            mappings.get_role_name_with_filters(
                Some(&other_proc),
                Some(&render),
                "/background",
                false,
                0,
                0,
                "NOMINAL",
            ),
            (Some("render_thread_bg"), false)
        );
        assert_eq!(
            mappings.get_role_name_with_filters(
                Some(&other_proc),
                Some(&render),
                "/top-app",
                false,
                0,
                0,
                "NOMINAL",
            ),
            (Some("any_render_thread"), false)
        );

        // Layer 3 (Process): cgroup-constrained beats state-modified (`uclamp_min = 512`), which
        // beats baseline, and all beat Layer 4 (Unidentified).
        assert_eq!(
            mappings.get_role_name_with_filters(
                Some(&app),
                Some(&worker),
                "/background",
                false,
                0,
                512,
                "NOMINAL",
            ),
            (Some("process_in_bg"), false)
        );
        assert_eq!(
            mappings.get_role_name_with_filters(
                Some(&app),
                Some(&worker),
                "/top-app",
                false,
                0,
                512,
                "NOMINAL",
            ),
            (Some("process_boosted"), false)
        );
        assert_eq!(
            mappings.get_role_name_with_filters(
                Some(&app),
                Some(&worker),
                "/top-app",
                false,
                0,
                0,
                "NOMINAL",
            ),
            (Some("process_default"), false)
        );

        // Layer 4 (Unidentified): state-modified (is_leader) beats unqualified cgroup baseline.
        assert_eq!(
            mappings.get_role_name_with_filters(
                Some(&other_proc),
                Some(&other_proc),
                "/top-app",
                true,
                0,
                0,
                "NOMINAL",
            ),
            (Some("cgroup_leader"), false)
        );
        assert_eq!(
            mappings.get_role_name_with_filters(
                Some(&other_proc),
                Some(&worker),
                "/top-app",
                false,
                0,
                0,
                "NOMINAL",
            ),
            (Some("cgroup_default"), false)
        );
    }

    #[fuchsia::test]
    fn waterfall_cross_layer_fallthrough() {
        let mut builder = RoleOverrides::new();
        builder.add("layer4_cgroup").cgroups(["/top-app"]);
        builder.add("layer3_proc_boosted").processes(["app"]).uclamp_min((512, 1024));
        builder.add("layer2_thread_launch").threads(["Worker"]).system_modes(["LAUNCH"]);
        builder
            .add("layer1_proc_thread_bg")
            .processes(["app"])
            .threads(["Worker"])
            .cgroups(["/background"]);
        let mappings = builder.build().unwrap();

        let app = TaskCommand::new(b"app");
        let worker = TaskCommand::new(b"Worker");
        let other_thread = TaskCommand::new(b"OtherThread");

        // Layer 1 matches when in `/background`.
        assert_eq!(
            mappings.get_role_name_with_filters(
                Some(&app),
                Some(&worker),
                "/background",
                false,
                0,
                0,
                "NOMINAL",
            ),
            (Some("layer1_proc_thread_bg"), false)
        );

        // Layer 1 (`cgroup`) fails -> falls through to Layer 2 (`system_mode == LAUNCH`).
        assert_eq!(
            mappings.get_role_name_with_filters(
                Some(&app),
                Some(&worker),
                "/top-app",
                false,
                0,
                0,
                "LAUNCH",
            ),
            (Some("layer2_thread_launch"), true)
        );

        // Layer 1 (`cgroup`) and Layer 2 (`system_mode`) fail -> falls through to Layer 3
        // (`uclamp_min`), preserving `is_system_mode_dependent = true`.
        assert_eq!(
            mappings.get_role_name_with_filters(
                Some(&app),
                Some(&worker),
                "/top-app",
                false,
                0,
                768,
                "NOMINAL",
            ),
            (Some("layer3_proc_boosted"), true)
        );

        // Layers 1, 2 (`system_mode`), and 3 (`uclamp_min`) all fail -> falls through to Layer 4
        // (`cgroup`), preserving `is_system_mode_dependent = true`.
        assert_eq!(
            mappings.get_role_name_with_filters(
                Some(&app),
                Some(&worker),
                "/top-app",
                false,
                0,
                0,
                "NOMINAL",
            ),
            (Some("layer4_cgroup"), true)
        );

        // Non-`system_mode` modifier failure in Layer 3 (`uclamp_min`) without matching any
        // `system_mode`-gated rule falls through to Layer 4 with `is_system_mode_dependent = false`.
        assert_eq!(
            mappings.get_role_name_with_filters(
                Some(&app),
                Some(&other_thread),
                "/top-app",
                false,
                0,
                0,
                "NOMINAL",
            ),
            (Some("layer4_cgroup"), false)
        );
    }

    #[fuchsia::test]
    fn optional_process_and_thread_names_by_layer() {
        let mut builder = RoleOverrides::new();
        builder.add("layer1_sf_binder").processes(["surfaceflinger"]).thread_prefix("binder:");
        builder.add("layer2_render_bg").threads(["RenderThread"]).cgroups(["/background"]);
        builder.add("layer2_render").threads(["RenderThread"]);
        builder.add("layer3_system_server").processes(["system_server"]);
        builder.add("layer4_top_app").cgroups(["/top-app"]);
        let mappings = builder.build().unwrap();

        let ss_cmd = TaskCommand::new(b"system_server");
        let render_cmd = TaskCommand::new(b"RenderThread");
        let binder_cmd = TaskCommand::new(b"binder:123");

        // Unnamed process and unnamed thread (e.g., forked child before execve/prctl):
        // skips Layers 1-3, matches Layer 4 (Unidentified).
        assert_eq!(
            mappings.get_role_name_with_filters(None, None, "/top-app", false, 0, 0, "NOMINAL"),
            (Some("layer4_top_app"), false)
        );
        assert_eq!(
            mappings.get_role_name_with_filters(None, None, "/other", false, 0, 0, "NOMINAL"),
            (None, false)
        );

        // Named process with unnamed worker thread (e.g., clone(CLONE_THREAD) without prctl):
        // skips Layers 1-2, matches Layer 3 (Process).
        assert_eq!(
            mappings.get_role_name_with_filters(
                Some(&ss_cmd),
                None,
                "/top-app",
                false,
                0,
                0,
                "NOMINAL",
            ),
            (Some("layer3_system_server"), false)
        );

        // Unnamed process with named thread:
        // matches Layer 2 (Thread) rules, but does NOT match Layer 1 (ProcessAndThread) rules
        // that require an explicit process name.
        assert_eq!(
            mappings.get_role_name_with_filters(
                None,
                Some(&render_cmd),
                "/background",
                false,
                0,
                0,
                "NOMINAL",
            ),
            (Some("layer2_render_bg"), false)
        );
        assert_eq!(
            mappings.get_role_name_with_filters(
                None,
                Some(&render_cmd),
                "/other",
                false,
                0,
                0,
                "NOMINAL",
            ),
            (Some("layer2_render"), false)
        );
        assert_eq!(
            mappings.get_role_name_with_filters(
                None,
                Some(&binder_cmd),
                "/other",
                false,
                0,
                0,
                "NOMINAL",
            ),
            (None, false)
        );
    }

    #[fuchsia::test]
    fn invalid_uclamp_range_rejected() {
        for (range, expected_err) in [
            ((600, 500), "uclamp_min range [600, 500] must satisfy min <= max <= 1024"),
            ((0, 1025), "uclamp_min range [0, 1025] must satisfy min <= max <= 1024"),
            ((1025, 2048), "uclamp_min range [1025, 2048] must satisfy min <= max <= 1024"),
        ] {
            let mut builder = RoleOverrides::new();
            builder.add("bad_range").uclamp_min(range);
            let err = builder.build().expect_err("expected invalid uclamp_min range to fail");
            let err_msg = format!("{err:#}");
            assert!(
                err_msg.contains(expected_err),
                "expected error containing {expected_err:?}, got {err_msg:?}"
            );
        }
    }

    #[fuchsia::test]
    fn invalid_nice_bounds_rejected() {
        for (min_nice, max_nice, expected_err) in [
            (Some(-21), None, "min_nice=-21 outside valid Linux range [-20, 19]"),
            (Some(20), None, "min_nice=20 outside valid Linux range [-20, 19]"),
            (None, Some(-21), "max_nice=-21 outside valid Linux range [-20, 19]"),
            (None, Some(20), "max_nice=20 outside valid Linux range [-20, 19]"),
            (Some(5), Some(-5), "nice range [5, -5] must satisfy min_nice <= max_nice"),
        ] {
            let mut builder = RoleOverrides::new();
            builder.add("bad_nice").with_min_nice(min_nice).with_max_nice(max_nice);
            let err = builder.build().expect_err("expected invalid nice bounds to fail");
            let err_msg = format!("{err:#}");
            assert!(
                err_msg.contains(expected_err),
                "expected error containing {expected_err:?}, got {err_msg:?}"
            );
        }

        // Valid inclusive boundaries must build cleanly.
        let mut valid = RoleOverrides::new();
        valid.add("full_range").min_nice(-20).max_nice(19);
        valid.add("exact_zero").min_nice(0).max_nice(0);
        valid.build().expect("valid nice bounds should succeed");
    }

    #[fuchsia::test]
    fn invalid_string_filters_rejected() {
        for ch in ['^', '$', '*', '+', '?', '|', '\\'] {
            let value = format!("app{ch}name");
            let mut builder = RoleOverrides::new();
            builder.add("r").processes([value.as_str()]);
            let err = builder.build().expect_err("expected regex syntax in filter to be rejected");
            let err_msg = format!("{err:#}");
            let expected_err =
                format!("process filter {value:?} contains unsupported regex syntax");
            assert!(
                err_msg.contains(&expected_err),
                "expected error containing {expected_err:?}, got {err_msg:?}"
            );
        }

        let cases: &[(&str, fn(&mut RoleOverridesBuilder))] = &[
            ("process filter list must not be empty", |b| {
                b.add("r").processes(std::iter::empty::<&str>());
            }),
            ("system_mode prefix must not be empty", |b| {
                b.add("r").system_mode_prefix("");
            }),
            ("thread filter \"worker+\" contains unsupported regex syntax", |b| {
                b.add("r").threads(["RenderThread", "worker+"]);
            }),
            ("cgroup filter \"^/foreground(_window)?$\" contains unsupported regex syntax", |b| {
                b.add("r").cgroups(["^/foreground(_window)?$"]);
            }),
            ("system_mode filter \"LAUNCH|BOOST\" contains unsupported regex syntax", |b| {
                b.add("r").system_modes(["LAUNCH|BOOST"]);
            }),
            ("thread filter \"binder:*\" contains unsupported regex syntax", |b| {
                b.add("r").thread_prefix("binder:*");
            }),
        ];

        for (expected_err, configure) in cases {
            let mut builder = RoleOverrides::new();
            configure(&mut builder);
            let err = builder.build().expect_err("expected invalid filter to be rejected");
            let err_msg = format!("{err:#}");
            assert!(
                err_msg.contains(expected_err),
                "expected error containing {expected_err:?}, got {err_msg:?}"
            );
        }

        // Literal punctuation commonly present in real task, cgroup, and HAL names must still pass.
        let mut valid_builder = RoleOverrides::new();
        valid_builder
            .add("valid_punctuation_role")
            .processes(["com.android.systemui", "<pre-initialized>", "provider@2.7-se"])
            .thread_prefix("binder:")
            .cgroups(["/top-app"])
            .system_modes(["DISPLAY_UPDATE_IMMINENT"]);
        valid_builder.build().expect("valid non-regex punctuation should succeed");
    }
}
