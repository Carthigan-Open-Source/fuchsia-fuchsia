// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Gerrit change discovery: dependency expansion, active-revert detection, relation-chain
//! inspection, and local-commit metadata lookup.

use anyhow::{Context, Result, anyhow};
use std::collections::{HashMap, HashSet};

use super::{
    ChangeRef, STATUS_MERGED, STATUS_NEW, change_branch, change_ref, current_commit_message,
    latest_revision,
};
use crate::gerrit::{ChangeDetail, GerritFetcher, GerritUrl, RelatedChangeAndCommitInfo};
use crate::git::GitRepo;
use crate::graph::{DependsOnHost, DependsOnId, PlannedRevert, parse_depends_on};
use crate::message::ParsedCommitMessage;

/// Gerrit hosts that are always searched for reverse `Depends-on` references.
const REVERSE_DEPENDENCY_HOSTS: &[&str] =
    &["fuchsia-review.googlesource.com", "turquoise-internal-review.googlesource.com"];

/// Identity of a Gerrit change during planning. A Change-Id alone does not identify a change:
/// relands, cherry-picks to other branches, and mirrors on other hosts share it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ChangeKey {
    /// A change with a Gerrit change number, which is unique per host.
    Numbered { host: String, number: u64 },
    /// A change without a change number.
    Unnumbered { host: String, project: String, branch: String, change_id: String },
}

impl ChangeKey {
    fn new(host: &str, ch: &ChangeDetail) -> Self {
        Self::from_parts(host, ch.number, &ch.project, change_branch(ch), &ch.change_id)
    }

    fn from_parts(host: &str, number: u64, project: &str, branch: &str, change_id: &str) -> Self {
        if number != 0 {
            Self::Numbered { host: host.to_string(), number }
        } else {
            Self::Unnumbered {
                host: host.to_string(),
                project: project.to_string(),
                branch: branch.to_string(),
                change_id: change_id.to_string(),
            }
        }
    }

    /// Key of `rel`, an entry of the relation chain of `anchor` (hosted on `host`). The related
    /// endpoint reports no branch and may omit the project: both default to those of `anchor`.
    fn of_related(host: &str, rel: &RelatedChangeAndCommitInfo, anchor: &ChangeDetail) -> Self {
        let project = if rel.project.is_empty() { &anchor.project } else { &rel.project };
        Self::from_parts(host, rel.change_number, project, change_branch(anchor), &rel.change_id)
    }
}

/// How a change entered the revert plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Origin {
    Explicit,
    SubmittedTogether,
    DependsOn,
    ReverseDependsOn,
    LocalDependsOn,
    StackDescendant,
    Conflict,
}

impl Origin {
    pub(super) fn describe(self) -> &'static str {
        match self {
            Self::Explicit => "explicitly requested",
            Self::SubmittedTogether => "submitted_together peer",
            Self::DependsOn => "Depends-on atomic partner / submission peer",
            Self::ReverseDependsOn => "reverse Depends-on (Gerrit search)",
            Self::LocalDependsOn => "reverse Depends-on (local git history)",
            Self::StackDescendant => "relation-chain descendant (--whole-stack)",
            Self::Conflict => "downstream conflict resolution",
        }
    }
}

/// A Gerrit change together with the host it lives on.
#[derive(Debug, Clone)]
pub(super) struct HostedChange {
    pub(super) host: String,
    pub(super) detail: ChangeDetail,
    /// Local commit that landed the change, when it was discovered from local git history
    /// (downstream conflict discovery or local `Depends-on` scan) rather than from Gerrit.
    pub(super) commit_sha: Option<String>,
    pub(super) origin: Origin,
}

impl HostedChange {
    fn key(&self) -> ChangeKey {
        ChangeKey::new(&self.host, &self.detail)
    }
}

/// The merged revert that actively reverts a change (one that has not itself been reverted).
#[derive(Debug, Clone)]
pub(super) struct ActiveRevert {
    pub(super) change_id: String,
    pub(super) number: u64,
    /// Latest revision reported by Gerrit, if any. The landed commit can differ (e.g. when the
    /// revert was rebased on submit).
    pub(super) commit_sha: Option<String>,
}

/// Cached revert state for a `(host, change_number)` on Gerrit.
#[derive(Debug, Clone, Default)]
pub(super) struct RevertStatus {
    /// Active `MERGED` revert (whose own revert chain has not undone it), if any.
    pub(super) active: Option<ActiveRevert>,
    /// Open (`NEW`) reverts pointing at this change, sorted by change number.
    pub(super) open: Vec<ChangeRef>,
}

/// `(host, change_number)` -> revert status of that change on Gerrit.
pub(super) type RevertedCache = HashMap<(String, u64), RevertStatus>;

/// Resolved `(host, id)` target of a `Depends-on` footer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DepTarget {
    pub(super) host: String,
    pub(super) id: DependsOnId,
}

impl DepTarget {
    /// Parses a `Depends-on` footer value relative to `default_host`.
    pub(super) fn parse(dep: &str, default_host: &str) -> Option<Self> {
        let (dep_host, id) = parse_depends_on(dep)?;
        let host = match dep_host {
            DependsOnHost::Same => default_host.to_string(),
            DependsOnHost::Host(h) => h,
        };
        Some(Self { host, id })
    }

    /// Returns true if this target names `ch` on `host`.
    pub(super) fn names(&self, host: &str, ch: &ChangeDetail) -> bool {
        if self.host != host {
            return false;
        }
        match &self.id {
            DependsOnId::ChangeId(cid) => ch.change_id == *cid,
            DependsOnId::Number(num) => ch.number != 0 && ch.number == *num,
        }
    }
}

/// Mutable state accumulated while discovering the set of changes to revert.
#[derive(Debug, Default)]
pub(super) struct DiscoveryState {
    pub(super) changes: Vec<HostedChange>,
    /// Keys of every change in `changes`.
    visited: HashSet<ChangeKey>,
    /// Keys of changes whose dependencies have already been expanded.
    expanded: HashSet<ChangeKey>,
    /// Secondary hosts that could not be searched for reverse dependencies.
    unreachable_hosts: HashSet<String>,
    /// Cached active revert lookups.
    pub(super) reverted_cache: RevertedCache,
    /// `(host, submission_id)` of submissions with a change that is already reverted on
    /// Gerrit. `revert_submission` would revert that change again, so the remaining changes
    /// of these submissions are reverted individually.
    partial_submissions: HashSet<(String, String)>,
}

impl DiscoveryState {
    fn is_visited(&self, key: &ChangeKey) -> bool {
        self.visited.contains(key)
    }

    /// Adds `detail` (hosted on `host`) unless that change is already present. `commit_sha` is
    /// the local commit known to have landed it, if any.
    pub(super) fn add(
        &mut self,
        host: String,
        detail: ChangeDetail,
        commit_sha: Option<String>,
        origin: Origin,
    ) -> bool {
        if !self.visited.insert(ChangeKey::new(&host, &detail)) {
            return false;
        }
        self.changes.push(HostedChange { host, detail, commit_sha, origin });
        true
    }

    pub(super) fn contains(&self, host: &str, detail: &ChangeDetail) -> bool {
        self.visited.contains(&ChangeKey::new(host, detail))
    }

    pub(super) fn hosted(&self, planned: &PlannedRevert) -> Option<&HostedChange> {
        let key = ChangeKey::from_parts(
            &planned.host,
            planned.original_change_number,
            &planned.project,
            &planned.branch,
            &planned.original_change_id,
        );
        self.changes.iter().find(|hc| hc.key() == key)
    }

    /// Returns `(host, submission_id)` for every submission that must be reverted individually:
    /// submissions with a skipped merged-reverted peer (`partial_submissions`) plus submissions
    /// whose cached revert status reports at least one open (`NEW`) revert. Reads only the cache
    /// (performs no RPCs).
    pub(super) fn unrevertible_submissions(&self) -> HashSet<(String, String)> {
        let mut out = self.partial_submissions.clone();
        for hc in &self.changes {
            if hc.detail.number != 0
                && let Some(sid) = &hc.detail.submission_id
                && self
                    .reverted_cache
                    .get(&(hc.host.clone(), hc.detail.number))
                    .is_some_and(|status| !status.open.is_empty())
            {
                out.insert((hc.host.clone(), sid.clone()));
            }
        }
        out
    }
}

/// Gerrit-only discovery helper that expands dependency graphs, checks active reverts, and
/// resolves local commits back to Gerrit changes.
#[derive(Debug)]
pub(super) struct Discovery<'a, F: GerritFetcher> {
    fetcher: &'a F,
}

impl<'a, F: GerritFetcher> Discovery<'a, F> {
    pub(super) fn new(fetcher: &'a F) -> Self {
        Self { fetcher }
    }

    /// Resolves the Gerrit change for a local commit (on `branch` of the repository of Gerrit
    /// `project` on `host`) discovered during conflict resolution.
    pub(super) fn fetch_commit_change(
        &self,
        repo: &GitRepo,
        sha: &str,
        host: &str,
        project: &str,
        branch: &str,
    ) -> Result<ChangeDetail> {
        let (cid_opt, url_opt) = repo.extract_change_id_and_url(sha)?;
        let cid = cid_opt.ok_or_else(|| {
            anyhow!(
                "Conflicting downstream commit {sha} in {:?} has no Change-Id footer and cannot be reverted via Gerrit.",
                repo.path
            )
        })?;
        // Prefer the change number from a verified same-host `Reviewed-on` footer, since a
        // Change-Id can name several changes. Fall back to a strict `(host, project, branch,
        // Change-Id)` lookup if the hint is absent, points to another host/project/branch, or
        // cannot be fetched.
        let reviewed_on_detail = url_opt
            .as_deref()
            .and_then(|u| GerritUrl::parse(u).ok())
            .filter(|u| {
                u.host == host
                    && u.change_id_or_number.bytes().all(|b| b.is_ascii_digit())
                    && u.change_id_or_number.parse::<u64>().is_ok()
            })
            .and_then(|u| match self.fetcher.fetch_change_detail(host, &u.change_id_or_number) {
                Ok(d)
                    if d.project == project
                        && change_branch(&d) == branch
                        && d.change_id == cid
                        && d.status == STATUS_MERGED =>
                {
                    Some(d)
                }
                Ok(_) => None,
                Err(e) => {
                    eprintln!(
                        "Warning: Could not fetch Reviewed-on change {} on {host} for commit {sha}; falling back to Change-Id lookup: {e:#}",
                        u.change_id_or_number
                    );
                    None
                }
            });
        let detail = match reviewed_on_detail {
            Some(d) => d,
            None => self.landed_change(host, project, &cid, branch).with_context(|| {
                format!(
                    "Failed to fetch Gerrit metadata for downstream commit {sha} ({cid}) on {host}"
                )
            })?,
        };
        if detail.change_id != cid || detail.status != STATUS_MERGED {
            return Err(anyhow!(
                "Gerrit change {} on {host} (Change-Id {}, status '{}') does not match merged commit {sha} ({cid})",
                change_ref(&detail),
                detail.change_id,
                detail.status
            ));
        }
        Ok(detail)
    }

    /// Resolves a local commit found by local `Depends-on` scanning to its merged Gerrit change on
    /// `branch`, or `Ok(None)` when no merged change matches on that branch (e.g. a commit
    /// inherited from another branch or never uploaded to Gerrit).
    ///
    /// A Gerrit query failure or ambiguous Change-Id (without a disambiguating same-host
    /// `reviewed_on`) is returned as an error.
    pub(super) fn resolve_local_dependent(
        &self,
        host: &str,
        project: &str,
        branch: &str,
        change_id: Option<&str>,
        reviewed_on: Option<u64>,
    ) -> Result<Option<ChangeDetail>> {
        let Some(cid) = change_id.filter(|c| crate::git::is_valid_change_id(c)) else {
            return Ok(None);
        };
        let mut merged = self.merged_changes_by_change_id(host, cid, branch)?;
        merged.retain(|c| c.project == project);
        if let Some(num) = reviewed_on {
            merged.retain(|c| c.number == num);
            return match merged.into_iter().next() {
                Some(ch) => Ok(Some(self.with_revisions(host, ch)?)),
                None => Ok(None),
            };
        }
        match merged.len() {
            0 => Ok(None),
            1 => Ok(Some(self.with_revisions(host, merged.remove(0))?)),
            n => Err(anyhow!(
                "Change-Id {cid} names {n} merged changes in project '{project}' on branch '{branch}' of {host}"
            )),
        }
    }

    /// Returns the single merged change on `host` that landed Change-Id `change_id` in
    /// `project` on `branch`, with its revisions.
    fn landed_change(
        &self,
        host: &str,
        project: &str,
        change_id: &str,
        branch: &str,
    ) -> Result<ChangeDetail> {
        if !crate::git::is_valid_change_id(change_id) {
            return Err(anyhow!("Invalid Change-Id '{change_id}'"));
        }
        let mut merged = self.merged_changes_by_change_id(host, change_id, branch)?;
        merged.retain(|c| c.project == project);
        match merged.len() {
            1 => self.with_revisions(host, merged.remove(0)),
            0 => Err(anyhow!(
                "No merged change with Change-Id {change_id} found in project '{project}' on branch '{branch}' of {host}"
            )),
            n => Err(anyhow!(
                "Change-Id {change_id} names {n} merged changes in project '{project}' on branch '{branch}' of {host}; revert manually"
            )),
        }
    }

    /// Hosts to search for reverse `Depends-on` references to a change on `host`.
    fn reverse_dependency_hosts(state: &DiscoveryState, host: &str) -> Vec<String> {
        let mut hosts = vec![host.to_string()];
        let candidates = REVERSE_DEPENDENCY_HOSTS
            .iter()
            .map(|h| h.to_string())
            .chain(state.changes.iter().map(|hc| hc.host.clone()));
        for h in candidates {
            if !hosts.contains(&h) {
                hosts.push(h);
            }
        }
        hosts
    }

    /// Seeds any additional CLs passed via `--include` into the discovery state.
    pub(super) fn seed_included_changes(
        &self,
        raw_includes: &[String],
        default_host: &str,
        state: &mut DiscoveryState,
    ) -> Result<()> {
        for entry in raw_includes {
            for item in entry.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                let (host, lookup) = if item.starts_with("http://")
                    || item.starts_with("https://")
                    || item.contains("/+/")
                {
                    let parsed = GerritUrl::parse(item)?;
                    (parsed.host, parsed.change_id_or_number)
                } else {
                    let (host, cid) = parse_dep_target(default_host, item).ok_or_else(|| {
                        anyhow!(
                            "Invalid --include change identifier '{item}': unknown host prefix (expected `fuchsia:`, `turquoise-internal:` or `partner-fuchsia:`)"
                        )
                    })?;
                    if cid.is_empty() || !cid.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                    {
                        return Err(anyhow!(
                            "Invalid --include change identifier '{item}': expected a Gerrit URL, change number, or Change-Id"
                        ));
                    }
                    (host, cid)
                };

                let detail =
                    self.fetcher.fetch_change_detail(&host, &lookup).with_context(|| {
                        format!("Failed to fetch --include change {lookup} on {host}")
                    })?;
                if detail.status != STATUS_MERGED {
                    return Err(anyhow!(
                        "Included change {} on {} has status '{}' (must be MERGED to revert)",
                        change_ref(&detail),
                        host,
                        detail.status
                    ));
                }
                if self.is_actively_reverted(&host, &detail, &mut state.reverted_cache) {
                    return Err(anyhow!(
                        "Included change {} on {} has already been reverted on Gerrit",
                        change_ref(&detail),
                        host
                    ));
                }
                if state.add(host.clone(), detail.clone(), None, Origin::Explicit) {
                    println!(
                        "    + Including user-specified CL: [{}] {} ({} on {})",
                        detail.project, detail.subject, detail.change_id, host
                    );
                }
            }
        }
        Ok(())
    }

    /// Returns true if `ch` has already been reverted by a `MERGED` CL on `host` (whose revert
    /// has not itself been reverted).
    pub(super) fn is_actively_reverted(
        &self,
        host: &str,
        ch: &ChangeDetail,
        cache: &mut RevertedCache,
    ) -> bool {
        self.active_revert(host, ch.number, cache).is_some()
    }

    /// Returns the `MERGED` CL on `host` that actively reverts change `change_number`, if any.
    ///
    /// A failed Gerrit lookup is reported and treated as "not reverted". It is not cached, so
    /// later lookups ask Gerrit again.
    pub(super) fn active_revert(
        &self,
        host: &str,
        change_number: u64,
        cache: &mut RevertedCache,
    ) -> Option<ActiveRevert> {
        match self.revert_status(host, change_number, cache) {
            Ok(status) => status.active,
            Err(e) => {
                eprintln!(
                    "Warning: Could not determine whether change {change_number} on {host} has already been reverted; assuming it has not: {e:#}"
                );
                None
            }
        }
    }

    /// Returns the active merged revert and any open (`NEW`) reverts of `change_number` on `host`.
    ///
    /// Only complete answers are cached: a failed query or an uncached revert chain of at least
    /// `MAX_REVERT_CHAIN_DEPTH` reverts caches nothing along the failed path and returns an error.
    pub(super) fn revert_status(
        &self,
        host: &str,
        change_number: u64,
        cache: &mut RevertedCache,
    ) -> Result<RevertStatus> {
        self.lookup_revert_status(host, change_number, cache, 0)
    }

    fn lookup_revert_status(
        &self,
        host: &str,
        change_number: u64,
        cache: &mut RevertedCache,
        depth: usize,
    ) -> Result<RevertStatus> {
        const MAX_REVERT_CHAIN_DEPTH: usize = 4;
        if change_number == 0 {
            return Ok(RevertStatus::default());
        }
        let key = (host.to_string(), change_number);
        if let Some(cached) = cache.get(&key) {
            return Ok(cached.clone());
        }
        if depth >= MAX_REVERT_CHAIN_DEPTH {
            return Err(anyhow!(
                "revert chain on {host} has at least {MAX_REVERT_CHAIN_DEPTH} reverts at change {change_number}; cannot tell whether the original change is still reverted"
            ));
        }
        // No recursion guard is needed: a revert always has a higher change number than the
        // change it reverts, so the chain cannot cycle, and the depth cap bounds it.
        let query = format!("revertof:{change_number}");
        let mut status = RevertStatus::default();
        for rev in self.fetcher.query_changes(host, &query)? {
            if rev.revert_of != Some(change_number) || rev.number == change_number {
                continue;
            }
            if rev.status == STATUS_MERGED {
                if status.active.is_none()
                    && self
                        .lookup_revert_status(host, rev.number, cache, depth + 1)?
                        .active
                        .is_none()
                {
                    status.active = Some(ActiveRevert {
                        commit_sha: latest_revision(&rev).ok(),
                        change_id: rev.change_id,
                        number: rev.number,
                    });
                }
            } else if rev.status == STATUS_NEW {
                status.open.push(ChangeRef {
                    host: host.to_string(),
                    project: rev.project,
                    change_id: rev.change_id,
                    change_number: rev.number,
                    subject: rev.subject,
                });
            }
        }
        status.open.sort_by_key(|r| r.change_number);
        status.open.dedup_by_key(|r| r.change_number);
        cache.insert(key, status.clone());
        Ok(status)
    }

    /// Returns the merged changes on `target.host` named by `target` on `branch`.
    fn merged_changes_named(&self, target: &DepTarget, branch: &str) -> Result<Vec<ChangeDetail>> {
        Ok(self
            .fetcher
            .query_changes(&target.host, &format!("change:{}", target.id))?
            .into_iter()
            .filter(|c| {
                c.status == STATUS_MERGED
                    && change_branch(c) == branch
                    && target.names(&target.host, c)
            })
            .collect())
    }

    /// Returns the changes on `host` named by `change_id` (validated by the caller) that merged
    /// on `branch`.
    ///
    /// A Change-Id can name several changes (cherry-picks to other branches, relands, abandoned
    /// uploads). Copies on other branches are never returned: they would pull changes of another
    /// branch into the plan.
    fn merged_changes_by_change_id(
        &self,
        host: &str,
        change_id: &str,
        branch: &str,
    ) -> Result<Vec<ChangeDetail>> {
        let target =
            DepTarget { host: host.to_string(), id: DependsOnId::ChangeId(change_id.to_string()) };
        self.merged_changes_named(&target, branch)
    }

    /// Returns `ch` with its revisions (and so its commit message), fetching them from `host` when
    /// a Gerrit list response omitted them.
    fn with_revisions(&self, host: &str, ch: ChangeDetail) -> Result<ChangeDetail> {
        if !ch.revisions.is_empty() && ch.current_revision.is_some() {
            return Ok(ch);
        }
        let ch_ref = change_ref(&ch);
        self.fetcher
            .fetch_change_detail(host, &ch_ref)
            .with_context(|| format!("Failed to fetch details for change {ch_ref} on {host}"))
    }

    /// Collects merged descendant CLs in the Gerrit relation chain (stack) of any change in
    /// `changes` (the planned changes) that are not themselves planned.
    pub(super) fn collect_excluded_related_changes(
        &self,
        changes: &[HostedChange],
        reverted_cache: &mut RevertedCache,
    ) -> Result<Vec<ChangeRef>> {
        let planned: HashSet<ChangeKey> = changes.iter().map(HostedChange::key).collect();
        let mut excluded = Vec::new();
        let mut seen: HashSet<ChangeKey> = HashSet::new();

        for hc in changes {
            let current_ref = change_ref(&hc.detail);
            let related =
                self.fetcher.fetch_related_changes(&hc.host, &current_ref).with_context(|| {
                    format!("Failed to query related changes for {current_ref} on {}", hc.host)
                })?;
            for rel in related_stack_descendants(&related, &hc.detail) {
                let key = ChangeKey::of_related(&hc.host, &rel, &hc.detail);
                if planned.contains(&key)
                    || !seen.insert(key)
                    || self.active_revert(&hc.host, rel.change_number, reverted_cache).is_some()
                {
                    continue;
                }
                let project =
                    if !rel.project.is_empty() { rel.project } else { hc.detail.project.clone() };
                excluded.push(ChangeRef {
                    host: hc.host.clone(),
                    project,
                    change_id: rel.change_id,
                    change_number: rel.change_number,
                    subject: rel.commit.subject,
                });
            }
        }
        Ok(excluded)
    }

    /// Expands the change set with changes that must be reverted together with the changes
    /// already in it:
    /// 1. Changes submitted together with a change.
    /// 2. `Depends-on` targets that are either in the same submission or form an atomic pair
    ///    (the target also depends on the change). One-way prerequisites are not reverted.
    /// 3. Merged changes that declare a `Depends-on` on a change (reverse dependencies).
    /// 4. When `whole_stack` is true, all merged descendant CLs in the Gerrit relation chain.
    pub(super) fn expand_dependencies(
        &self,
        state: &mut DiscoveryState,
        whole_stack: bool,
    ) -> Result<()> {
        let mut idx = 0;
        while idx < state.changes.len() {
            let HostedChange { host, detail: current, .. } = state.changes[idx].clone();
            idx += 1;
            if !state.expanded.insert(ChangeKey::new(&host, &current)) {
                continue;
            }
            let current_ref = change_ref(&current);

            // 1. Check submitted_together
            let submitted_list =
                self.fetcher.fetch_submitted_together(&host, &current_ref).with_context(|| {
                    format!("Failed to query submitted_together for change {current_ref} on {host}")
                })?;
            for ch in submitted_list {
                if state.is_visited(&ChangeKey::new(&host, &ch)) {
                    continue;
                }
                let ch = self.with_revisions(&host, ch)?;
                if self.is_actively_reverted(&host, &ch, &mut state.reverted_cache) {
                    // `revert_submission` would revert `ch` again, so the remaining changes of this
                    // submission are reverted individually. Already-reverted changes skipped
                    // elsewhere need no such handling: if one shares a submission with a planned
                    // change, that change's `submitted_together` query returns it here too.
                    for sid in [&ch.submission_id, &current.submission_id].into_iter().flatten() {
                        state.partial_submissions.insert((host.clone(), sid.clone()));
                    }
                    println!(
                        "    - Skipping submitted_together peer [{}] {} ({}): already reverted on Gerrit; the other changes of its submission will be reverted individually",
                        ch.project, ch.subject, ch.change_id
                    );
                    continue;
                }
                state.add(host.clone(), ch, None, Origin::SubmittedTogether);
            }

            // 2. Check forward Depends-on references (Change-Id, change number, or Gerrit URL).
            let parsed_msg = ParsedCommitMessage::parse(&current_commit_message(&current));
            for dep in &parsed_msg.depends_on {
                let Some(target) = DepTarget::parse(dep, &host) else {
                    eprintln!(
                        "Warning: Ignoring malformed Depends-on footer '{dep}' of change {current_ref} on {host}"
                    );
                    continue;
                };
                let candidates = self
                    .merged_changes_named(&target, change_branch(&current))
                    .with_context(|| {
                        format!(
                            "Failed to resolve Depends-on target {} on {} (referenced by {})",
                            target.id, target.host, current.change_id
                        )
                    })?;
                if candidates.is_empty() {
                    eprintln!(
                        "Warning: Depends-on target {} on {} (referenced by {}) has no visible merged change on branch '{}'; if it is an atomic partner it will not be reverted",
                        target.id,
                        target.host,
                        current.change_id,
                        change_branch(&current)
                    );
                    continue;
                }
                for dep_change in candidates {
                    if state.is_visited(&ChangeKey::new(&target.host, &dep_change)) {
                        continue;
                    }
                    let dep_change = self.with_revisions(&target.host, dep_change)?;
                    let same_submission = target.host == host
                        && current.submission_id.is_some()
                        && dep_change.submission_id == current.submission_id;
                    let dep_parsed =
                        ParsedCommitMessage::parse(&current_commit_message(&dep_change));
                    let points_back = depends_on_targets(&dep_parsed, &target.host)
                        .iter()
                        .any(|t| t.names(&host, &current));
                    if same_submission || points_back {
                        if self.is_actively_reverted(
                            &target.host,
                            &dep_change,
                            &mut state.reverted_cache,
                        ) {
                            println!(
                                "    - Skipping Depends-on [{}] {} ({}): already reverted on Gerrit",
                                dep_change.project, dep_change.subject, dep_change.change_id
                            );
                            continue;
                        }
                        println!(
                            "    + Including Depends-on {} [{}] {} ({})",
                            if points_back { "atomic partner" } else { "submission peer" },
                            dep_change.project,
                            dep_change.subject,
                            dep_change.change_id
                        );
                        state.add(target.host.clone(), dep_change, None, Origin::DependsOn);
                    } else {
                        println!(
                            "    - Not reverting one-way prerequisite [{}] {} ({})",
                            dep_change.project, dep_change.subject, dep_change.change_id
                        );
                    }
                }
            }

            // 3. Find merged changes that depend on the current change.
            let query = format!("status:merged message:{}", current.change_id);
            for q_host in Self::reverse_dependency_hosts(state, &host) {
                if q_host != host && state.unreachable_hosts.contains(&q_host) {
                    continue;
                }
                let results = match self.fetcher.query_changes(&q_host, &query) {
                    Ok(results) => results,
                    Err(e) if q_host == host => {
                        return Err(e.context(format!(
                            "Failed to search {host} for changes depending on {}",
                            current.change_id
                        )));
                    }
                    Err(e) => {
                        eprintln!(
                            "Warning: Could not search {q_host} for changes depending on {}; reverse dependencies on that host will not be detected: {e:#}",
                            current.change_id
                        );
                        state.unreachable_hosts.insert(q_host);
                        continue;
                    }
                };
                for ch in results {
                    // `current` matches its own query (its message has its Change-Id) and is
                    // already visited.
                    if ch.status != STATUS_MERGED
                        || change_branch(&ch) != change_branch(&current)
                        || state.is_visited(&ChangeKey::new(&q_host, &ch))
                    {
                        continue;
                    }
                    // The commit message is needed to check roller footers and `Depends-on`.
                    let ch = self.with_revisions(&q_host, ch)?;
                    let parsed = ParsedCommitMessage::parse(&current_commit_message(&ch));
                    if parsed.is_roller
                        || !depends_on_targets(&parsed, &q_host)
                            .iter()
                            .any(|t| t.names(&host, &current))
                    {
                        continue;
                    }
                    if self.is_actively_reverted(&q_host, &ch, &mut state.reverted_cache) {
                        println!(
                            "    - Skipping reverse dependency [{}] {} ({}): already reverted on Gerrit",
                            ch.project, ch.subject, ch.change_id
                        );
                        continue;
                    }
                    println!(
                        "    + Including reverse dependency [{}] {} ({}) which depends on {}",
                        ch.project, ch.subject, ch.change_id, current.change_id
                    );
                    state.add(q_host.clone(), ch, None, Origin::ReverseDependsOn);
                }
            }

            // 4. When `--whole-stack` is set, include all merged descendants in the Gerrit
            // relation chain.
            if whole_stack {
                let related =
                    self.fetcher.fetch_related_changes(&host, &current_ref).with_context(|| {
                        format!(
                            "Failed to query related changes for change {current_ref} on {host}"
                        )
                    })?;
                for rel in related_stack_descendants(&related, &current) {
                    if state.is_visited(&ChangeKey::of_related(&host, &rel, &current)) {
                        continue;
                    }
                    let rel_ref = if rel.change_number != 0 {
                        rel.change_number.to_string()
                    } else {
                        rel.change_id
                    };
                    let ch =
                        self.fetcher.fetch_change_detail(&host, &rel_ref).with_context(|| {
                            format!("Failed to fetch details for stack change {rel_ref} on {host}")
                        })?;
                    if ch.status != STATUS_MERGED {
                        continue;
                    }
                    if self.is_actively_reverted(&host, &ch, &mut state.reverted_cache) {
                        println!(
                            "    - Skipping stack descendant [{}] {} ({}): already reverted on Gerrit",
                            ch.project, ch.subject, ch.change_id
                        );
                        continue;
                    }
                    println!(
                        "    + Including stack descendant [{}] {} ({})",
                        ch.project, ch.subject, ch.change_id
                    );
                    state.add(host.clone(), ch, None, Origin::StackDescendant);
                }
            }
        }
        Ok(())
    }
}

/// Returns the merged changes in `related` (ordered top-down from stack tip to stack base by
/// Gerrit's `/revisions/current/related` endpoint) that are descendants stacked on top of
/// `target`. Ancestors below `target` and sibling branches are excluded.
fn related_stack_descendants(
    related: &[RelatedChangeAndCommitInfo],
    target: &ChangeDetail,
) -> Vec<RelatedChangeAndCommitInfo> {
    // Changes that share `target`'s Change-Id (relands, cherry-picks) are distinct changes, so
    // the target is matched by number when both sides have one.
    let Some(target_idx) = related.iter().position(|c| {
        if c.change_number != 0 && target.number != 0 {
            c.change_number == target.number
        } else {
            c.change_id == target.change_id
        }
    }) else {
        return Vec::new();
    };

    let all_commits: HashSet<&str> =
        related.iter().map(|c| c.commit.commit.as_str()).filter(|s| !s.is_empty()).collect();
    let mut descendant_commits: HashSet<&str> = HashSet::new();
    let target_commit = related[target_idx].commit.commit.as_str();
    if !target_commit.is_empty() {
        descendant_commits.insert(target_commit);
    }

    let mut descendants = Vec::new();
    // Walk from immediately above `target` up toward the stack tip (index 0).
    for item in related[..target_idx].iter().rev() {
        let parents_in_chain: Vec<&str> = item
            .commit
            .parents
            .iter()
            .map(|p| p.commit.as_str())
            .filter(|p| all_commits.contains(p))
            .collect();
        let is_descendant = if parents_in_chain.is_empty() {
            // When patchsets were rebased across submit groups (so parent SHAs in `related` point
            // to older patchsets not in `related`), Gerrit's top-down relation chain order still
            // places stack descendants before `target`.
            true
        } else {
            parents_in_chain.iter().any(|p| descendant_commits.contains(p))
        };

        if is_descendant {
            if !item.commit.commit.is_empty() {
                descendant_commits.insert(item.commit.commit.as_str());
            }
            if item.status == STATUS_MERGED {
                descendants.push(item.clone());
            }
        }
    }
    // Preserve Gerrit's top-down (newest-first) order.
    descendants.reverse();
    descendants
}

/// Parses `[<host-prefix>:]<id>` (an `--include` item) into `(Gerrit host, id)`. Without a
/// prefix the change is on `default_host`. Returns `None` for an unknown host prefix.
fn parse_dep_target(default_host: &str, dep_value: &str) -> Option<(String, String)> {
    match dep_value.split_once(':') {
        Some((prefix, id)) => Some((
            crate::graph::depends_on_prefix_host(prefix.trim())?.to_string(),
            id.trim().to_string(),
        )),
        None => Some((default_host.to_string(), dep_value.trim().to_string())),
    }
}

/// Returns the resolved targets of the `Depends-on` footers in `parsed` (for a change hosted on
/// `host`). Malformed footers or footers with unknown host prefixes are ignored.
pub(super) fn depends_on_targets(parsed: &ParsedCommitMessage, host: &str) -> Vec<DepTarget> {
    parsed.depends_on.iter().filter_map(|dep| DepTarget::parse(dep, host)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::test_util::{commit_files, require_git};
    use crate::revert::RevertExecutor;
    use crate::revert::test_util::{
        Call, FUCHSIA_HOST, INTERNAL_HOST, MockFetcher, TARGET_URL, atomic_pair_setup, change,
        commit_reviewed, compute_plan, init_checkout, options, plan_ids, plan_numbers,
        plan_numbers_and_shas, reland_setup, related_entry, reverse_dependency_setup,
        revert_change, separate_submission_stack_setup, single_change_setup,
    };
    use std::time::Duration;

    #[fuchsia::test]
    fn test_parse_dep_target() {
        let target = |host: &str, id: &str| Some((host.to_string(), id.to_string()));
        assert_eq!(
            parse_dep_target(FUCHSIA_HOST, "turquoise-internal:I1"),
            target(INTERNAL_HOST, "I1")
        );
        assert_eq!(parse_dep_target(INTERNAL_HOST, "fuchsia:I2"), target(FUCHSIA_HOST, "I2"));
        assert_eq!(parse_dep_target(INTERNAL_HOST, "I3"), target(INTERNAL_HOST, "I3"));
        assert_eq!(
            parse_dep_target(FUCHSIA_HOST, "partner-fuchsia:I4"),
            target("partner-fuchsia-review.googlesource.com", "I4")
        );
        assert_eq!(
            parse_dep_target(FUCHSIA_HOST, " turquoise-internal : I5 "),
            target(INTERNAL_HOST, "I5")
        );
        // Unknown or empty host prefixes are rejected rather than mapped to a default host.
        assert_eq!(parse_dep_target(FUCHSIA_HOST, "internal:I1"), None);
        assert_eq!(parse_dep_target(FUCHSIA_HOST, "vendor:I1"), None);
        assert_eq!(parse_dep_target(FUCHSIA_HOST, ":I1"), None);
    }

    #[fuchsia::test]
    fn test_cross_host_atomic_depends_on() {
        require_git!();
        let (temp_dir, fetcher) = atomic_pair_setup();
        let url = "https://fuchsia-review.googlesource.com/c/fuchsia/+/200";
        let opts = options(temp_dir.path(), url, true);

        let plan = compute_plan(&fetcher, &opts).unwrap();
        assert_eq!(plan.reverts.len(), 2);
        let a = plan.reverts.iter().find(|p| p.original_change_id == "I_a").unwrap();
        let b = plan.reverts.iter().find(|p| p.original_change_id == "I_b").unwrap();
        assert_eq!(a.host, FUCHSIA_HOST);
        assert_eq!(b.host, INTERNAL_HOST);
        assert_eq!(b.repo_path, temp_dir.path().join("vendor/google"));
        assert_eq!(plan.waves.len(), 1, "{:?}", plan_ids(&plan));
        assert_eq!(plan.waves[0].clusters.len(), 2);

        // Each change's dependencies were expanded on its own host.
        let st_calls = fetcher.submitted_together_calls.lock().unwrap().clone();
        assert!(st_calls.contains(&(FUCHSIA_HOST.to_string(), "200".to_string())), "{st_calls:?}");
        assert!(st_calls.contains(&(INTERNAL_HOST.to_string(), "300".to_string())), "{st_calls:?}");
        assert_eq!(a.atomic_partners, vec![("turquoise-internal".to_string(), "I_b".to_string())]);
        assert_eq!(b.atomic_partners, vec![("fuchsia".to_string(), "I_a".to_string())]);

        RevertExecutor::new(&fetcher).execute(&plan, &opts).unwrap();
        let calls = fetcher.revert_single_calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        let hosts: HashSet<&str> = calls.iter().map(|c| c.0.as_str()).collect();
        assert_eq!(hosts, HashSet::from([FUCHSIA_HOST, INTERNAL_HOST]));
        assert!(calls.iter().all(|(h, r, _, _)| (h == FUCHSIA_HOST) == (r == "200")));
        let first_prefix =
            if calls[0].0 == FUCHSIA_HOST { "fuchsia" } else { "turquoise-internal" };
        let second_prefix =
            if calls[1].0 == FUCHSIA_HOST { "fuchsia" } else { "turquoise-internal" };
        assert!(
            calls[1].2.contains(&format!("\nDepends-on: {first_prefix}:Irevert90000")),
            "{}",
            calls[1].2
        );

        let updates = fetcher.set_commit_message_calls.lock().unwrap();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].0, calls[0].0);
        assert_eq!(updates[0].1, "90000");
        assert!(
            updates[0].2.ends_with(&format!(
                "\nBug: 789\nDepends-on: {second_prefix}:Irevert90001\nChange-Id: Irevert90000\n"
            )),
            "{}",
            updates[0].2
        );
        assert_eq!(
            *fetcher.call_log.lock().unwrap(),
            vec![
                Call::Create,
                Call::Create,
                Call::SetCommitMessage,
                Call::PostReview,
                Call::PostReview,
            ]
        );
    }

    #[fuchsia::test]
    fn test_reverse_depends_on_discovery_skips_one_way_prerequisites() {
        require_git!();
        let (temp_dir, fetcher) = reverse_dependency_setup();
        let plan = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap();

        let ids: HashSet<&str> =
            plan.reverts.iter().map(|p| p.original_change_id.as_str()).collect();
        assert_eq!(ids, HashSet::from(["I_t", "I_r"]));
        // The reverse dependency must be reverted first, in its own wave.
        assert_eq!(plan_ids(&plan), vec![vec!["I_r".to_string()], vec!["I_t".to_string()]]);
        let r = plan.reverts.iter().find(|p| p.original_change_id == "I_r").unwrap();
        assert_eq!(r.host, INTERNAL_HOST);
    }

    #[fuchsia::test]
    fn test_reverse_dependency_query_failure_on_secondary_host_is_warning() {
        require_git!();
        let (temp_dir, mut fetcher, _) = single_change_setup();
        fetcher.failing_query_hosts.insert(INTERNAL_HOST.into());
        let plan = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap();
        assert_eq!(plan_ids(&plan), vec![vec!["I_t".to_string()]]);

        // Failure to query the target's own host is fatal.
        let (temp_dir, mut fetcher, _) = single_change_setup();
        fetcher.failing_query_hosts.insert(FUCHSIA_HOST.into());
        assert!(compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).is_err());
    }

    #[fuchsia::test]
    fn test_forward_depends_on_submission_is_scoped_to_host() {
        require_git!();
        // Cross-host prerequisite sharing the same submission_id string is NOT a submission peer.
        let (temp_dir, mut fetcher) = reverse_dependency_setup();
        let mut p = fetcher.changes[&(INTERNAL_HOST.to_string(), "400".to_string())].clone();
        p.submission_id = Some("sub_t".into());
        fetcher.add_change(INTERNAL_HOST, p);
        let plan = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap();
        let ids: HashSet<&str> =
            plan.reverts.iter().map(|p| p.original_change_id.as_str()).collect();
        assert_eq!(ids, HashSet::from(["I_t", "I_r"]));

        // Same-host prerequisite sharing the same submission_id IS included.
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        let p_msg = "[core] Same-host peer\n\nChange-Id: I_p";
        let t_msg = "[core] Target\n\nDepends-on: I_p\nChange-Id: I_t";
        let p_sha = commit_files(&repo, &[("p.txt", "p\n")], p_msg);
        let t_sha = commit_files(&repo, &[("t.txt", "t\n")], t_msg);
        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 123455, "I_p", &p_sha, p_msg, "sub_t"));
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 123456, "I_t", &t_sha, t_msg, "sub_t"));
        let plan = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap();
        let ids: HashSet<&str> =
            plan.reverts.iter().map(|p| p.original_change_id.as_str()).collect();
        assert_eq!(ids, HashSet::from(["I_t", "I_p"]));
    }

    #[fuchsia::test]
    fn test_unreachable_secondary_host_is_still_searched_as_own_host() {
        require_git!();
        let (temp_dir, mut fetcher, _) = single_change_setup();
        let v_msg = "[vendor] Included\n\nChange-Id: I_v";
        fetcher.add_change(
            INTERNAL_HOST,
            change("vendor/google", 300, "I_v", &"v".repeat(40), v_msg, "sub_v"),
        );
        fetcher.failing_query_hosts.insert(INTERNAL_HOST.into());

        let mut opts = options(temp_dir.path(), TARGET_URL, false);
        opts.include = vec!["turquoise-internal:300".into()];
        let err = compute_plan(&fetcher, &opts).unwrap_err();
        assert!(
            format!("{err:#}").contains(
                "Failed to search turquoise-internal-review.googlesource.com for changes depending on I_v"
            ),
            "{err:#}"
        );
    }

    #[fuchsia::test]
    fn test_reverse_dependency_discovery_ignores_roller_changes() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let fuchsia = init_checkout(temp_dir.path());
        let integration_path = temp_dir.path().join("integration");
        std::fs::create_dir_all(&integration_path).unwrap();
        let integration = init_checkout(&integration_path);

        let t_msg = "[core] Target\n\nChange-Id: I_t";
        let d_msg = "[core] Dependent\n\nDepends-on: I_t\nChange-Id: I_d";
        let m_msg = "[roll] Manual integration edit\n\nDepends-on: fuchsia:I_t\nChange-Id: I_m";
        let t_sha = commit_files(&fuchsia, &[("t.txt", "t\n")], t_msg);
        let d_sha = commit_files(&fuchsia, &[("d.txt", "d\n")], d_msg);
        let m_sha = commit_files(&integration, &[("m.txt", "m\n")], m_msg);

        // (i) Automated roll in a non-hardcoded project (`manifests`) whose own footer block has
        // `Rolled-*`/`Roller-URL` followed by `Depends-on: fuchsia:I_t` (ignored only via
        // `is_roller`).
        let footer_roll_msg = "Roll manifest\n\n\
            Rolled-Repo: https://fuchsia.googlesource.com/fuchsia\n\
            Rolled-Commits: a..b\n\
            Roller-URL: https://cr-buildbucket.appspot.com/build/1\n\
            Depends-on: fuchsia:I_t\n\
            Change-Id: I_roll";
        // (ii) Marker-only roll with `Depends-on: fuchsia:I_t` below `---PRIVATE---`.
        let marker_roll_msg =
            "Roll manifest\n\n---PRIVATE---\n\nDepends-on: fuchsia:I_t\nChange-Id: I_marker_roll";

        let t = change("fuchsia", 123456, "I_t", &t_sha, t_msg, "sub_t");
        let d = change("fuchsia", 123457, "I_d", &d_sha, d_msg, "sub_d");
        let m = change("integration", 700, "I_m", &m_sha, m_msg, "sub_m");
        let footer_roll = change("manifests", 500, "I_roll", "1111", footer_roll_msg, "sub_roll");
        let marker_roll =
            change("manifests", 600, "I_marker_roll", "2222", marker_roll_msg, "sub_marker");

        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, t.clone());
        fetcher.add_change(FUCHSIA_HOST, d.clone());
        fetcher.add_change(FUCHSIA_HOST, m.clone());
        fetcher.add_change(FUCHSIA_HOST, footer_roll.clone());
        fetcher.add_change(INTERNAL_HOST, marker_roll.clone());

        // (iii) Strip revisions from searchable entries so the roller check must happen after
        // hydration (`with_revisions`).
        let strip = |mut ch: ChangeDetail| {
            ch.revisions.clear();
            ch.current_revision = None;
            ch
        };
        fetcher
            .searchable
            .insert(FUCHSIA_HOST.into(), vec![strip(t), strip(footer_roll), strip(d), strip(m)]);
        fetcher.searchable.insert(INTERNAL_HOST.into(), vec![strip(marker_roll)]);

        let plan = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap();
        let ids: HashSet<&str> =
            plan.reverts.iter().map(|p| p.original_change_id.as_str()).collect();
        // Both automated rolls are ignored; human `[roll]` change in `integration` IS planned.
        assert_eq!(ids, HashSet::from(["I_t", "I_d", "I_m"]));
    }

    #[fuchsia::test]
    fn test_skips_already_reverted_reverse_dependency() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        let t_msg = "Target\n\nChange-Id: Itarget\nReviewed-on: https://fuchsia-review.googlesource.com/c/fuchsia/+/101";
        let r_msg = "Reverse dep\n\nDepends-on: Itarget\nChange-Id: Irevdep\nReviewed-on: https://fuchsia-review.googlesource.com/c/fuchsia/+/103";
        let sha1 = commit_files(&repo, &[("a.txt", "a\n")], t_msg);
        let sha3 = commit_files(&repo, &[("other.md", "dep\n")], r_msg);

        let ch1 = change("fuchsia", 101, "Itarget", &sha1, t_msg, "s101");
        let ch3 = change("fuchsia", 103, "Irevdep", &sha3, r_msg, "s103");
        let rev_of_3 = revert_change(203, 103);

        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, ch1);
        fetcher.add_change(FUCHSIA_HOST, ch3.clone());
        fetcher.searchable.insert(FUCHSIA_HOST.into(), vec![ch3, rev_of_3]);

        let url = "https://fuchsia-review.googlesource.com/c/fuchsia/+/101";
        let plan = compute_plan(&fetcher, &options(temp_dir.path(), url, false)).unwrap();
        assert_eq!(plan_numbers(&plan), vec![101]);
    }

    #[fuchsia::test]
    fn test_fetch_commit_change_validates_reviewed_on() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        let target_sha = commit_files(&repo, &[("t.txt", "t\n")], "Base");

        let foreign_sha = commit_files(
            &repo,
            &[("f1.txt", "1\n")],
            "Foreign host\n\nReviewed-on: https://turquoise-internal-review.googlesource.com/c/fuchsia/+/255\nChange-Id: I_c",
        );
        let foreign_colliding_num_sha = commit_files(
            &repo,
            &[("f1b.txt", "1b\n")],
            "Foreign host colliding num\n\nReviewed-on: https://turquoise-internal-review.googlesource.com/c/fuchsia/+/250\nChange-Id: I_c",
        );
        let other_proj_sha = commit_files(
            &repo,
            &[("f2.txt", "2\n")],
            "Other project\n\nReviewed-on: https://fuchsia-review.googlesource.com/c/other/+/251\nChange-Id: I_c",
        );
        let other_branch_sha = commit_files(
            &repo,
            &[("f3.txt", "3\n")],
            "Other branch\n\nReviewed-on: https://fuchsia-review.googlesource.com/c/fuchsia/+/252\nChange-Id: I_c",
        );
        let other_cid_sha = commit_files(
            &repo,
            &[("f4.txt", "4\n")],
            "Other Change-Id\n\nReviewed-on: https://fuchsia-review.googlesource.com/c/fuchsia/+/253\nChange-Id: I_c",
        );
        let abandoned_sha = commit_files(
            &repo,
            &[("f5.txt", "5\n")],
            "Abandoned change\n\nReviewed-on: https://fuchsia-review.googlesource.com/c/fuchsia/+/254\nChange-Id: I_c",
        );
        let unknown_num_sha = commit_files(
            &repo,
            &[("f6.txt", "6\n")],
            "Unknown number\n\nReviewed-on: https://fuchsia-review.googlesource.com/c/fuchsia/+/999\nChange-Id: I_c",
        );

        let mut fetcher = MockFetcher::default();
        let real = change("fuchsia", 250, "I_c", &target_sha, "Real", "s_real");
        let foreign_decoy = change("fuchsia", 255, "I_c", &"a".repeat(40), "Foreign decoy", "s_f");
        let other_proj = change("other", 251, "I_c", &"b".repeat(40), "Other proj", "s_p");
        let mut other_branch = change("fuchsia", 252, "I_c", &"c".repeat(40), "Other br", "s_b");
        other_branch.branch = "releases/f30".into();
        let other_cid = change("fuchsia", 253, "I_other", &"d".repeat(40), "Other cid", "s_c");
        let mut abandoned = change("fuchsia", 254, "I_c", &"e".repeat(40), "Abandoned", "s_ab");
        abandoned.status = "ABANDONED".into();

        fetcher.add_change(FUCHSIA_HOST, real);
        fetcher.add_change(INTERNAL_HOST, foreign_decoy);
        fetcher.add_change(FUCHSIA_HOST, other_proj);
        fetcher.add_change(FUCHSIA_HOST, other_branch);
        fetcher.add_change(FUCHSIA_HOST, other_cid);
        fetcher.add_change(FUCHSIA_HOST, abandoned);

        let discovery = Discovery::new(&fetcher);
        for sha in [
            &foreign_sha,
            &other_proj_sha,
            &other_branch_sha,
            &other_cid_sha,
            &abandoned_sha,
            &unknown_num_sha,
        ] {
            let detail =
                discovery.fetch_commit_change(&repo, sha, FUCHSIA_HOST, "fuchsia", "main").unwrap();
            assert_eq!(detail.number, 250, "sha={sha}");
            assert_eq!(detail.subject, "Real", "sha={sha}");
            assert_eq!(detail.project, "fuchsia");
            assert_eq!(change_branch(&detail), "main");
        }

        // Foreign-host `Reviewed-on` must NOT be used to disambiguate a Change-Id that has
        // multiple merged changes on the target host, even when its number collides with one.
        fetcher.add_change(
            FUCHSIA_HOST,
            change("fuchsia", 260, "I_c", &"f".repeat(40), "Reland", "s_reland"),
        );
        let err = Discovery::new(&fetcher)
            .fetch_commit_change(&repo, &foreign_colliding_num_sha, FUCHSIA_HOST, "fuchsia", "main")
            .unwrap_err();
        assert!(format!("{err:#}").contains("names 2 merged changes"), "{err:#}");

        // Nothing matching `(host, project, branch, Change-Id)` -> error.
        let empty = MockFetcher::default();
        assert!(
            Discovery::new(&empty)
                .fetch_commit_change(&repo, &foreign_sha, FUCHSIA_HOST, "fuchsia", "main")
                .is_err()
        );
    }

    #[fuchsia::test]
    fn test_conflict_discovery_ignores_foreign_reviewed_on() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        commit_files(&repo, &[("a.txt", "l1\nl2\nl3\n")], "Initial");
        let t_msg = "[core] Target\n\nChange-Id: I_t";
        let t_sha = commit_files(&repo, &[("a.txt", "l1\nX\nl3\n")], t_msg);
        // Downstream commit carries a `Reviewed-on` pointing at another host (e.g. an imported
        // change); conflict discovery must ignore the foreign URL and resolve on `FUCHSIA_HOST`.
        let l_msg = "[core] Later\n\nReviewed-on: https://turquoise-internal-review.googlesource.com/c/fuchsia/+/777\nChange-Id: I_l";
        let l_sha = commit_files(&repo, &[("a.txt", "l1\nY\nl3\n")], l_msg);

        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 123456, "I_t", &t_sha, t_msg, "st"));
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 250, "I_l", &l_sha, l_msg, "s250"));
        fetcher.add_change(INTERNAL_HOST, change("fuchsia", 777, "I_l", &l_sha, l_msg, "s777"));

        let plan = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap();
        let hosts_and_numbers: Vec<(&str, u64)> =
            plan.reverts.iter().map(|p| (p.host.as_str(), p.original_change_number)).collect();
        assert_eq!(hosts_and_numbers, vec![(FUCHSIA_HOST, 250), (FUCHSIA_HOST, 123456)]);
    }

    #[fuchsia::test]
    fn test_whole_stack_includes_merged_descendants_and_ignores_ancestors() {
        require_git!();
        let (temp_dir, fetcher) = separate_submission_stack_setup();
        let mut opts = options(temp_dir.path(), TARGET_URL, true);
        opts.whole_stack = true;

        let plan = compute_plan(&fetcher, &opts).unwrap();
        assert!(plan.excluded_related_changes.is_empty());
        // `I_parent` is NOT included; `I_c2`, `I_c1`, `I_t` ARE included (newest first).
        let ids: Vec<&str> = plan.reverts.iter().map(|r| r.original_change_id.as_str()).collect();
        assert_eq!(ids, vec!["I_c2", "I_c1", "I_t"]);

        RevertExecutor::new(&fetcher)
            .with_poll_interval(Duration::ZERO)
            .execute(&plan, &opts)
            .unwrap();
        assert_eq!(fetcher.revert_single_calls.lock().unwrap().len(), 3);
    }

    #[fuchsia::test]
    fn test_include_flag_adds_subset_of_stack_changes() {
        require_git!();
        let (temp_dir, fetcher) = separate_submission_stack_setup();
        let mut opts = options(temp_dir.path(), TARGET_URL, true);
        // Include CL 1 (123457), leaving CL 2 (123458) excluded, and confirm with --no-whole-stack.
        opts.include = vec!["123457".into()];
        opts.no_whole_stack = true;

        let plan = compute_plan(&fetcher, &opts).unwrap();
        let ids: Vec<&str> = plan.reverts.iter().map(|r| r.original_change_id.as_str()).collect();
        assert_eq!(ids, vec!["I_c1", "I_t"]);
        assert_eq!(plan.excluded_related_changes.len(), 1);
        assert_eq!(plan.excluded_related_changes[0].change_number, 123458);

        RevertExecutor::new(&fetcher)
            .with_poll_interval(Duration::ZERO)
            .execute(&plan, &opts)
            .unwrap();
        assert_eq!(fetcher.revert_single_calls.lock().unwrap().len(), 2);
    }

    #[fuchsia::test]
    fn test_rejects_already_reverted_target_and_include() {
        require_git!();
        let (temp_dir, mut fetcher, _) = single_change_setup();
        fetcher.searchable.insert(FUCHSIA_HOST.into(), vec![revert_change(800, 123456)]);
        let err = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap_err();
        assert!(format!("{err}").contains("has already been reverted on Gerrit"), "{err:#}");

        let (temp_dir, mut fetcher) = separate_submission_stack_setup();
        fetcher.searchable.insert(FUCHSIA_HOST.into(), vec![revert_change(800, 123457)]);
        let mut opts = options(temp_dir.path(), TARGET_URL, false);
        opts.include = vec!["123457".into()];
        let err = compute_plan(&fetcher, &opts).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("Included change 123457"), "{msg}");
        assert!(msg.contains("already been reverted"), "{msg}");
    }

    #[fuchsia::test]
    fn test_revert_of_revert_makes_change_revertible_again() {
        require_git!();
        let (temp_dir, mut fetcher, _) = single_change_setup();
        // The revert of the target was itself reverted, so the target is live again.
        fetcher
            .searchable
            .insert(FUCHSIA_HOST.into(), vec![revert_change(800, 123456), revert_change(801, 800)]);
        let plan = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap();
        assert_eq!(plan_ids(&plan), vec![vec!["I_t".to_string()]]);

        // Reverting the revert of the revert reverts the target again.
        fetcher.searchable.get_mut(FUCHSIA_HOST).unwrap().push(revert_change(802, 801));
        let err = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap_err();
        assert!(format!("{err}").contains("has already been reverted on Gerrit"), "{err:#}");
    }

    #[fuchsia::test]
    fn test_failed_revert_lookup_is_not_cached() {
        let target = change("fuchsia", 123456, "I_t", "1111", "[core] Target", "sub_t");
        let key = (FUCHSIA_HOST.to_string(), 123456);
        for failing_query in ["revertof:800", "revertof:123456"] {
            let mut fetcher = MockFetcher::default();
            fetcher.searchable.insert(FUCHSIA_HOST.into(), vec![revert_change(800, 123456)]);
            fetcher.failing_queries.insert(failing_query.into());
            let mut cache = RevertedCache::new();
            let discovery = Discovery::new(&fetcher);
            assert!(!discovery.is_actively_reverted(FUCHSIA_HOST, &target, &mut cache));
            assert!(!cache.contains_key(&key), "{failing_query}: {cache:?}");

            fetcher.failing_queries.clear();
            let discovery = Discovery::new(&fetcher);
            assert!(discovery.is_actively_reverted(FUCHSIA_HOST, &target, &mut cache));
            assert!(cache[&key].active.is_some(), "{failing_query}: {cache:?}");
        }
    }

    #[fuchsia::test]
    fn test_include_rejects_unknown_host_prefix() {
        require_git!();
        let (temp_dir, fetcher, _) = single_change_setup();
        for include in ["internal:850000", "vendor:850000"] {
            let mut opts = options(temp_dir.path(), TARGET_URL, false);
            opts.include = vec![include.into()];
            let err = compute_plan(&fetcher, &opts).unwrap_err();
            assert!(format!("{err}").contains("unknown host prefix"), "{include}: {err:#}");
        }
    }

    #[fuchsia::test]
    fn test_include_distinguishes_changes_sharing_change_id() {
        require_git!();
        let (temp_dir, fetcher, original, reland) = reland_setup();
        let url = "https://fuchsia-review.googlesource.com/c/fuchsia/+/200";
        let mut opts = options(temp_dir.path(), url, false);
        opts.include = vec!["100".into()];
        let plan = compute_plan(&fetcher, &opts).unwrap();
        assert_eq!(plan_numbers_and_shas(&plan), vec![(200, reland), (100, original)]);
    }

    #[fuchsia::test]
    fn test_conflict_discovery_distinguishes_changes_sharing_change_id() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        commit_files(&repo, &[("a.txt", "l1\nl2\nl3\n")], "Initial");
        let t_msg = "[core] Target\n\nChange-Id: I_t";
        let t_sha = commit_files(&repo, &[("a.txt", "l1\nX\nl3\n")], t_msg);
        // A reland (or cherry-pick) reusing the Change-Id of the previous change.
        let (a_sha, a_msg) =
            commit_reviewed(&repo, "l1\nY\nl3\n", "[core] A\n\nChange-Id: I_r", 100);
        let (b_sha, b_msg) =
            commit_reviewed(&repo, "l1\nZ\nl3\n", "[core] B\n\nChange-Id: I_r", 200);

        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 123456, "I_t", &t_sha, t_msg, "st"));
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 100, "I_r", &a_sha, &a_msg, "s100"));
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 200, "I_r", &b_sha, &b_msg, "s200"));

        let plan = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap();
        assert_eq!(plan_numbers_and_shas(&plan), vec![(200, b_sha), (100, a_sha), (123456, t_sha)]);
    }

    #[fuchsia::test]
    fn test_related_stack_descendants_skips_siblings_and_unmerged() {
        let with_status = |number: u64, change_id: &str, status: &str| {
            let mut ch = change("fuchsia", number, change_id, "1111", "[stack] Change", "sub");
            ch.status = status.into();
            ch
        };
        let p = with_status(1, "I_p", STATUS_MERGED);
        let t = with_status(2, "I_t", STATUS_MERGED);
        let n1 = with_status(3, "I_n1", "NEW");
        let d1 = with_status(4, "I_d1", STATUS_MERGED);
        let d2 = with_status(5, "I_d2", "ABANDONED");
        let d3 = with_status(6, "I_d3", STATUS_MERGED);
        let s1 = with_status(7, "I_s1", STATUS_MERGED);
        let s2 = with_status(8, "I_s2", STATUS_MERGED);
        // A different change sharing the Change-Id of the target (e.g. a reland).
        let x = with_status(999, "I_t", STATUS_MERGED);

        // Top-down: a sibling branch `S1 -> S2` on `P`, and `D1 -> D2 -> D3` and `N1` on `T`.
        let chain = vec![
            related_entry(&s2, "s2", Some("s1")),
            related_entry(&s1, "s1", Some("p")),
            related_entry(&d3, "d3", Some("d2")),
            related_entry(&d2, "d2", Some("d1")),
            related_entry(&d1, "d1", Some("t")),
            related_entry(&n1, "n1", Some("t")),
            related_entry(&t, "t", Some("p")),
            related_entry(&p, "p", None),
        ];
        let numbers = |related: &[RelatedChangeAndCommitInfo]| -> Vec<u64> {
            related_stack_descendants(related, &t).iter().map(|r| r.change_number).collect()
        };
        assert_eq!(numbers(&chain), vec![6, 4]);

        let chain = vec![
            related_entry(&x, "x", Some("d1")),
            related_entry(&d1, "d1", Some("t")),
            related_entry(&t, "t", Some("p")),
            related_entry(&p, "p", None),
        ];
        assert_eq!(numbers(&chain), vec![999, 4]);
    }

    #[fuchsia::test]
    fn test_excluded_related_changes_are_matched_by_number() {
        require_git!();
        let (temp_dir, mut fetcher, sha) = single_change_setup();
        let t = fetcher.changes[&(FUCHSIA_HOST.to_string(), "123456".to_string())].clone();
        // A merged change stacked on the target that reuses its Change-Id.
        let x = change("fuchsia", 999, "I_t", &"9".repeat(40), "[core] Reland", "s999");
        fetcher.related_changes.insert(
            (FUCHSIA_HOST.into(), "123456".into()),
            vec![related_entry(&x, &"9".repeat(40), Some(&sha)), related_entry(&t, &sha, None)],
        );
        let plan = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap();
        assert_eq!(plan_ids(&plan), vec![vec!["I_t".to_string()]]);
        let excluded: Vec<u64> =
            plan.excluded_related_changes.iter().map(|r| r.change_number).collect();
        assert_eq!(excluded, vec![999]);
    }

    #[fuchsia::test]
    fn test_forward_depends_on_is_scoped_to_branch() {
        require_git!();
        // The one-way prerequisite `I_p` was cherry-picked to a release branch.
        let (temp_dir, mut fetcher) = reverse_dependency_setup();
        let mut p_f30 = fetcher.changes[&(INTERNAL_HOST.to_string(), "400".to_string())].clone();
        p_f30.number = 410;
        p_f30.branch = "releases/f30".into();
        p_f30.submission_id = Some("sub_t".into());
        fetcher.add_change(INTERNAL_HOST, p_f30);
        let plan = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap();
        let ids: HashSet<&str> =
            plan.reverts.iter().map(|p| p.original_change_id.as_str()).collect();
        assert_eq!(ids, HashSet::from(["I_t", "I_r"]));

        // The atomic partner `I_b` was cherry-picked to a release branch, and an upload of its
        // Change-Id was abandoned.
        let (temp_dir, mut fetcher) = atomic_pair_setup();
        let b = fetcher.changes[&(INTERNAL_HOST.to_string(), "300".to_string())].clone();
        let mut b_f30 = b.clone();
        b_f30.number = 301;
        b_f30.branch = "releases/f30".into();
        b_f30.current_revision = Some("b".repeat(40));
        let mut b_abandoned = b.clone();
        b_abandoned.number = 302;
        b_abandoned.status = "ABANDONED".into();
        fetcher.add_change(INTERNAL_HOST, b_f30);
        fetcher.add_change(INTERNAL_HOST, b_abandoned);
        let url = "https://fuchsia-review.googlesource.com/c/fuchsia/+/200";
        let plan = compute_plan(&fetcher, &options(temp_dir.path(), url, false)).unwrap();
        let numbers: HashSet<u64> = plan_numbers(&plan).into_iter().collect();
        assert_eq!(numbers, HashSet::from([200, 300]));
        assert_eq!(plan.waves.len(), 1, "{:?}", plan_ids(&plan));

        // A release branch cherry-pick of `I_a` whose partner `I_b` merged only on `main`: the
        // `main` partner (and through it the `main` copy of `I_a`) is not pulled in.
        let (temp_dir, mut fetcher) = atomic_pair_setup();
        let fuchsia = GitRepo::new(temp_dir.path());
        fuchsia.run_git(&["checkout", "-q", "-b", "releases/f30"]).unwrap();
        let a = fetcher.changes[&(FUCHSIA_HOST.to_string(), "200".to_string())].clone();
        let a_msg = current_commit_message(&a);
        let a_f30_sha = commit_files(&fuchsia, &[("a_f30.txt", "a\n")], &a_msg);
        fuchsia.run_git(&["checkout", "-q", "main"]).unwrap();
        let mut a_f30 = change("fuchsia", 500, "I_a", &a_f30_sha, &a_msg, "sub_a_f30");
        a_f30.branch = "releases/f30".into();
        fetcher.add_change(FUCHSIA_HOST, a_f30);
        let url = "https://fuchsia-review.googlesource.com/c/fuchsia/+/500";
        let plan = compute_plan(&fetcher, &options(temp_dir.path(), url, false)).unwrap();
        assert_eq!(plan_numbers(&plan), vec![500]);
    }

    #[fuchsia::test]
    fn test_malformed_depends_on_footers_are_ignored() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        let msg = "[core] Target\n\n\
            Depends-on: internal:I_p\n\
            Depends-on: turquoise-internal:not/a/change-id\n\
            Depends-on: https://chromium-review.googlesource.com/c/x/+/1\n\
            Change-Id: I_t";
        let sha = commit_files(&repo, &[("a.txt", "a\n")], msg);
        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 123456, "I_t", &sha, msg, "sub_t"));
        // Any attempt to resolve any of these footers would fail the plan.
        fetcher.failing_query_hosts.insert(INTERNAL_HOST.into());
        fetcher.failing_query_hosts.insert("chromium-review.googlesource.com".into());
        fetcher.failing_queries.insert("change:I_p".into());
        fetcher.failing_queries.insert("change:1".into());
        let plan = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap();
        assert_eq!(plan_ids(&plan), vec![vec!["I_t".to_string()]]);
    }

    #[fuchsia::test]
    fn test_forward_depends_on_query_failure_is_fatal() {
        require_git!();
        let (temp_dir, mut fetcher) = reverse_dependency_setup();
        fetcher.failing_query_hosts.insert(INTERNAL_HOST.into());
        let err = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap_err();
        assert!(format!("{err:#}").contains("Failed to resolve Depends-on target I_p"), "{err:#}");
    }

    #[fuchsia::test]
    fn test_reverse_dependencies_are_scoped_to_branch() {
        require_git!();
        let t_msg = "[core] Target\n\nChange-Id: I_t";
        let r_msg = "[core] Dependent\n\nDepends-on: I_t\nChange-Id: I_r";

        // A cherry-pick of the dependent to another branch is not a dependent of the target.
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        let t_sha = commit_files(&repo, &[("t.txt", "t\n")], t_msg);
        let r_sha = commit_files(&repo, &[("r.txt", "r\n")], r_msg);
        let t = change("fuchsia", 123456, "I_t", &t_sha, t_msg, "sub_t");
        let r_main = change("fuchsia", 401, "I_r", &r_sha, r_msg, "sub_r");
        let mut r_f30 = change("fuchsia", 402, "I_r", &"e".repeat(40), r_msg, "sub_r_f30");
        r_f30.branch = "releases/f30".into();
        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, t);
        fetcher.add_change(FUCHSIA_HOST, r_main.clone());
        fetcher.add_change(FUCHSIA_HOST, r_f30.clone());
        fetcher.searchable.insert(FUCHSIA_HOST.into(), vec![r_f30, r_main.clone()]);
        let plan = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap();
        assert_eq!(plan_numbers(&plan), vec![401, 123456]);

        // A dependent on `main` is not a dependent of a release branch cherry-pick of the target.
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        repo.run_git(&["checkout", "-q", "-b", "releases/f30"]).unwrap();
        let t_f30_sha = commit_files(&repo, &[("t.txt", "t\n")], t_msg);
        repo.run_git(&["checkout", "-q", "main"]).unwrap();
        let mut t_f30 = change("fuchsia", 500, "I_t", &t_f30_sha, t_msg, "sub_t_f30");
        t_f30.branch = "releases/f30".into();
        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, t_f30);
        fetcher.searchable.insert(FUCHSIA_HOST.into(), vec![r_main]);
        let url = "https://fuchsia-review.googlesource.com/c/fuchsia/+/500";
        let plan = compute_plan(&fetcher, &options(temp_dir.path(), url, false)).unwrap();
        assert_eq!(plan_numbers(&plan), vec![500]);
    }

    #[fuchsia::test]
    fn test_reverse_dependency_sharing_change_id_on_other_host() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let fuchsia = init_checkout(temp_dir.path());
        let vendor_path = temp_dir.path().join("vendor/google");
        std::fs::create_dir_all(&vendor_path).unwrap();
        let vendor = init_checkout(&vendor_path);
        // The vendor/google change reuses the Change-Id of the fuchsia change it depends on.
        let t_msg = "[core] Target\n\nChange-Id: I_x";
        let v_msg = "[vendor] Dependent\n\nDepends-on: fuchsia:I_x\nChange-Id: I_x";
        let t_sha = commit_files(&fuchsia, &[("t.txt", "t\n")], t_msg);
        let v_sha = commit_files(&vendor, &[("v.txt", "v\n")], v_msg);
        let t = change("fuchsia", 123456, "I_x", &t_sha, t_msg, "sub_t");
        let v = change("vendor/google", 300, "I_x", &v_sha, v_msg, "sub_v");
        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, t.clone());
        fetcher.add_change(INTERNAL_HOST, v.clone());
        fetcher.searchable.insert(FUCHSIA_HOST.into(), vec![t]);
        fetcher.searchable.insert(INTERNAL_HOST.into(), vec![v]);

        let plan = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap();
        let hosts_and_numbers: Vec<(&str, u64)> =
            plan.reverts.iter().map(|p| (p.host.as_str(), p.original_change_number)).collect();
        assert_eq!(hosts_and_numbers, vec![(INTERNAL_HOST, 300), (FUCHSIA_HOST, 123456)]);
    }

    #[fuchsia::test]
    fn test_reverse_dependency_without_revisions_is_hydrated() {
        require_git!();
        let (temp_dir, mut fetcher) = reverse_dependency_setup();
        // Gerrit list responses can omit revisions (and so the commit message).
        for ch in fetcher.searchable.get_mut(INTERNAL_HOST).unwrap() {
            ch.revisions.clear();
            ch.current_revision = None;
        }
        let plan = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap();
        let ids: HashSet<&str> =
            plan.reverts.iter().map(|p| p.original_change_id.as_str()).collect();
        assert_eq!(ids, HashSet::from(["I_t", "I_r"]));
    }

    #[fuchsia::test]
    fn test_conflict_discovery_without_reviewed_on_resolves_ambiguous_change_id() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        commit_files(&repo, &[("a.txt", "l1\nl2\nl3\n")], "Initial");
        let t_msg = "[core] Target\n\nChange-Id: I_t";
        let t_sha = commit_files(&repo, &[("a.txt", "l1\nX\nl3\n")], t_msg);
        // The conflicting commit has no Reviewed-on footer.
        let l_msg = "[core] Later\n\nChange-Id: I_l";
        let l_sha = commit_files(&repo, &[("a.txt", "l1\nY\nl3\n")], l_msg);

        let l = change("fuchsia", 202, "I_l", &l_sha, l_msg, "sl");
        // A cherry-pick of the conflicting change to a release branch shares its Change-Id.
        let mut l_f30 = change("fuchsia", 203, "I_l", &"c".repeat(40), l_msg, "sl_f30");
        l_f30.branch = "releases/f30".into();
        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 123456, "I_t", &t_sha, t_msg, "st"));
        fetcher.add_change(FUCHSIA_HOST, l);
        fetcher.add_change(FUCHSIA_HOST, l_f30.clone());
        // So does a change of another project on the same branch.
        let l_other = change("other", 204, "I_l", &"e".repeat(40), l_msg, "sl_other");
        fetcher.add_change(FUCHSIA_HOST, l_other);

        let plan = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap();
        let order: Vec<&str> = plan.reverts.iter().map(|p| p.original_change_id.as_str()).collect();
        assert_eq!(order, vec!["I_l", "I_t"]);
        assert_eq!(plan_numbers(&plan), vec![202, 123456]);

        // A change merged only on another branch did not land the conflicting commit.
        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 123456, "I_t", &t_sha, t_msg, "st"));
        fetcher.add_change(FUCHSIA_HOST, l_f30);
        let err = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap_err();
        assert!(
            format!("{err:#}").contains(
                "No merged change with Change-Id I_l found in project 'fuchsia' on branch 'main'"
            ),
            "{err:#}"
        );
    }

    #[fuchsia::test]
    fn test_open_revert_recorded_and_change_still_planned() {
        require_git!();
        let (temp_dir, mut fetcher, _) = single_change_setup();
        let mut open1 = revert_change(901, 123456);
        open1.status = STATUS_NEW.into();
        let mut open2 = revert_change(902, 123456);
        open2.status = STATUS_NEW.into();
        let mut abandoned = revert_change(903, 123456);
        abandoned.status = "ABANDONED".into();
        fetcher.searchable.insert(FUCHSIA_HOST.into(), vec![open2, abandoned, open1]);

        let plan = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap();
        assert_eq!(plan_numbers(&plan), vec![123456]);
        assert_eq!(plan.guards.open_reverts.len(), 1);
        let open_nums: Vec<u64> =
            plan.guards.open_reverts[0].open_reverts.iter().map(|r| r.change_number).collect();
        // Both open reverts are listed (sorted by number); the abandoned one is ignored.
        assert_eq!(open_nums, vec![901, 902]);
    }

    #[fuchsia::test]
    fn test_abandoned_revert_is_ignored() {
        require_git!();
        let (temp_dir, mut fetcher, _) = single_change_setup();
        let mut abandoned = revert_change(903, 123456);
        abandoned.status = "ABANDONED".into();
        fetcher.searchable.insert(FUCHSIA_HOST.into(), vec![abandoned]);

        let plan = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap();
        assert_eq!(plan_numbers(&plan), vec![123456]);
        assert!(plan.guards.open_reverts.is_empty());
    }

    #[fuchsia::test]
    fn test_merged_revert_with_open_revert_of_revert_is_still_already_reverted() {
        require_git!();
        let (temp_dir, mut fetcher, _) = single_change_setup();
        let merged_rev = revert_change(800, 123456);
        let mut open_reland = revert_change(801, 800);
        open_reland.status = STATUS_NEW.into();
        fetcher.searchable.insert(FUCHSIA_HOST.into(), vec![merged_rev, open_reland]);

        let err = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap_err();
        assert!(format!("{err}").contains("has already been reverted on Gerrit"), "{err:#}");
    }

    #[fuchsia::test]
    fn test_open_reverted_reverse_dependency_is_planned_and_ordered_first() {
        require_git!();
        let (temp_dir, mut fetcher) = reverse_dependency_setup();
        let mut open_rev = revert_change(950, 401);
        open_rev.project = "vendor/google".into();
        open_rev.status = STATUS_NEW.into();
        fetcher.searchable.get_mut(INTERNAL_HOST).unwrap().push(open_rev);

        let plan = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap();
        assert_eq!(plan_ids(&plan), vec![vec!["I_r".to_string()], vec!["I_t".to_string()]]);
        assert_eq!(plan.guards.open_reverts.len(), 1);
        assert_eq!(plan.guards.open_reverts[0].change.change_number, 401);
        assert_eq!(plan.guards.open_reverts[0].open_reverts[0].change_number, 950);
    }

    #[fuchsia::test]
    fn test_atomic_partner_by_number_and_url() {
        require_git!();
        for (a_dep, b_dep) in [
            ("turquoise-internal:300", "fuchsia:200"),
            (
                "https://turquoise-internal-review.googlesource.com/c/vendor/google/+/300",
                "https://fuchsia-review.googlesource.com/c/fuchsia/+/200/2",
            ),
        ] {
            let temp_dir = tempfile::tempdir().unwrap();
            let fuchsia = init_checkout(temp_dir.path());
            let vendor_path = temp_dir.path().join("vendor/google");
            std::fs::create_dir_all(&vendor_path).unwrap();
            let vendor = init_checkout(&vendor_path);

            let a_msg = format!("[fidl] A\n\nDepends-on: {a_dep}\nChange-Id: I_a");
            let b_msg = format!("[vendor] B\n\nDepends-on: {b_dep}\nChange-Id: I_b");
            let a_sha = commit_files(&fuchsia, &[("a.txt", "a\n")], &a_msg);
            let b_sha = commit_files(&vendor, &[("b.txt", "b\n")], &b_msg);

            let mut fetcher = MockFetcher::default();
            fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 200, "I_a", &a_sha, &a_msg, "sa"));
            fetcher.add_change(
                INTERNAL_HOST,
                change("vendor/google", 300, "I_b", &b_sha, &b_msg, "sb"),
            );

            let url = "https://fuchsia-review.googlesource.com/c/fuchsia/+/200";
            let plan = compute_plan(&fetcher, &options(temp_dir.path(), url, false)).unwrap();
            assert_eq!(plan.waves.len(), 1, "{a_dep} <-> {b_dep}: {:?}", plan_ids(&plan));
            let ids: HashSet<&str> =
                plan.reverts.iter().map(|p| p.original_change_id.as_str()).collect();
            assert_eq!(ids, HashSet::from(["I_a", "I_b"]));
            let a = plan.reverts.iter().find(|p| p.original_change_id == "I_a").unwrap();
            assert_eq!(a.atomic_partners, vec![("turquoise-internal".into(), "I_b".into())]);
        }
    }

    #[fuchsia::test]
    fn test_included_submission_peer_keeps_explicit_origin() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        let base_msg = "Base\n\nChange-Id: I_base";
        let peer_msg = "Revert \"Old\"\n\nChange-Id: I_peer";
        let base_sha = commit_files(&repo, &[("base.txt", "base\n")], base_msg);
        let peer_sha = commit_files(&repo, &[("peer.txt", "peer\n")], peer_msg);

        let base = change("fuchsia", 100, "I_base", &base_sha, base_msg, "sub");
        let mut peer = change("fuchsia", 101, "I_peer", &peer_sha, peer_msg, "sub");
        peer.revert_of = Some(50);

        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, base.clone());
        fetcher.add_change(FUCHSIA_HOST, peer.clone());
        fetcher
            .submitted_together
            .insert((FUCHSIA_HOST.into(), "100".into()), vec![peer.clone(), base.clone()]);
        fetcher.submitted_together.insert((FUCHSIA_HOST.into(), "101".into()), vec![peer, base]);

        let url = "https://fuchsia-review.googlesource.com/c/fuchsia/+/100";
        // Without --include, peer is pulled in by submitted_together -> flagged as reland.
        let plan = compute_plan(&fetcher, &options(temp_dir.path(), url, false)).unwrap();
        assert_eq!(plan.guards.pulled_in_reverts.len(), 1);
        assert_eq!(plan.guards.pulled_in_reverts[0].change.change_number, 101);

        // With --include 101, peer keeps Origin::Explicit -> NOT flagged as reland.
        let mut opts = options(temp_dir.path(), url, false);
        opts.include = vec!["101".into()];
        let plan = compute_plan(&fetcher, &opts).unwrap();
        assert!(plan.guards.pulled_in_reverts.is_empty(), "{:?}", plan.guards.pulled_in_reverts);
    }

    #[fuchsia::test]
    fn test_revert_chain_beyond_depth_cap_fails_closed_and_is_not_cached() {
        let mut fetcher = MockFetcher::default();
        fetcher.searchable.insert(
            FUCHSIA_HOST.into(),
            vec![
                revert_change(201, 100),
                revert_change(202, 201),
                revert_change(203, 202),
                revert_change(204, 203),
            ],
        );
        let discovery = Discovery::new(&fetcher);
        let mut cache = RevertedCache::new();

        // Exact 4-revert boundary: 100 -> 201 -> 202 -> 203 -> 204 hits depth 4 and caches
        // nothing along the failed path.
        let err = discovery.revert_status(FUCHSIA_HOST, 100, &mut cache).unwrap_err();
        assert!(format!("{err:#}").contains("at least 4 reverts"), "{err:#}");
        assert!(cache.is_empty(), "{cache:?}");

        // Caching the boundary change 204 first allows 100 to resolve via the cache hit at depth 4
        // (4 reverts = even = relanded, so no active revert).
        let status_204 = discovery.revert_status(FUCHSIA_HOST, 204, &mut cache).unwrap();
        assert!(status_204.active.is_none());
        let status_100 = discovery.revert_status(FUCHSIA_HOST, 100, &mut cache).unwrap();
        assert!(status_100.active.is_none());

        // A 3-revert chain (201 -> 202 -> 203 -> 204) resolves directly on a fresh cache.
        let mut fresh_cache = RevertedCache::new();
        let status_201 = discovery.revert_status(FUCHSIA_HOST, 201, &mut fresh_cache).unwrap();
        assert_eq!(status_201.active.as_ref().map(|a| a.number), Some(202));

        // Depth-5 chain from 100 fails uncached, then succeeds once 202 is cached.
        fetcher.searchable.get_mut(FUCHSIA_HOST).unwrap().push(revert_change(205, 204));
        let discovery = Discovery::new(&fetcher);
        let mut cache = RevertedCache::new();
        let err = discovery.revert_status(FUCHSIA_HOST, 100, &mut cache).unwrap_err();
        assert!(format!("{err:#}").contains("at least 4 reverts"), "{err:#}");
        assert!(cache.is_empty(), "{cache:?}");

        let status_202 = discovery.revert_status(FUCHSIA_HOST, 202, &mut cache).unwrap();
        assert_eq!(status_202.active.as_ref().map(|a| a.number), Some(203));
        let status_100 = discovery.revert_status(FUCHSIA_HOST, 100, &mut cache).unwrap();
        assert_eq!(status_100.active.as_ref().map(|a| a.number), Some(201));
    }

    fn duplicate_change_id_fetcher() -> MockFetcher {
        let mut fetcher = MockFetcher::default();
        fetcher.add_change(
            FUCHSIA_HOST,
            change("fuchsia", 100, "I_r", &"1".repeat(40), "Original\n\nChange-Id: I_r", "s100"),
        );
        fetcher.add_change(
            FUCHSIA_HOST,
            change("fuchsia", 200, "I_r", &"2".repeat(40), "Reland\n\nChange-Id: I_r", "s200"),
        );
        fetcher
    }

    #[fuchsia::test]
    fn test_resolve_local_dependent_reviewed_on_disambiguates_reland() {
        let fetcher = duplicate_change_id_fetcher();
        let discovery = Discovery::new(&fetcher);
        for num in [100, 200] {
            let resolved = discovery
                .resolve_local_dependent(FUCHSIA_HOST, "fuchsia", "main", Some("I_r"), Some(num))
                .unwrap()
                .unwrap();
            assert_eq!(resolved.number, num);
        }
    }

    #[fuchsia::test]
    fn test_resolve_local_dependent_unmatched_reviewed_on_is_none() {
        let fetcher = duplicate_change_id_fetcher();
        let discovery = Discovery::new(&fetcher);
        let resolved = discovery
            .resolve_local_dependent(FUCHSIA_HOST, "fuchsia", "main", Some("I_r"), Some(999))
            .unwrap();
        assert!(resolved.is_none(), "{resolved:?}");
    }

    #[fuchsia::test]
    fn test_resolve_local_dependent_ambiguous_change_id_is_error() {
        let fetcher = duplicate_change_id_fetcher();
        let discovery = Discovery::new(&fetcher);
        let err = discovery
            .resolve_local_dependent(FUCHSIA_HOST, "fuchsia", "main", Some("I_r"), None)
            .unwrap_err();
        assert!(format!("{err:#}").contains("names 2 merged changes"), "{err:#}");
    }
}
