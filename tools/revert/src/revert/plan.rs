// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Revert plan computation: maps discovered Gerrit changes to local repositories, builds the
//! dependency graph and topological waves, and iterates with in-memory conflict simulation.

use anyhow::{Context, Result, anyhow};
use chrono::Utc;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use super::discovery::{ActiveRevert, Discovery, DiscoveryState, HostedChange, Origin};
use super::local_scan::LocalScan;
use super::simulate::{BaseTips, SimulationOutcome, simulate_plan};
use super::{
    RevertOptions, RevertPlan, STATUS_MERGED, change_branch, change_ref, current_commit_message,
    format_gerrit_revert_reason, guards, latest_revision,
};
use crate::gerrit::{GerritFetcher, GerritUrl};
use crate::git::GitRepo;
use crate::graph::{DependencyNode, PlannedRevert, RevertGraphBuilder};
use crate::jiri::JiriProjectMap;
use crate::message::ParsedCommitMessage;

/// Maximum number of dependency/conflict discovery passes before giving up.
const MAX_DISCOVERY_PASSES: usize = 15;

#[derive(Debug)]
pub struct RevertPlanner<'a, F: GerritFetcher> {
    fetcher: &'a F,
    jiri_map: &'a JiriProjectMap,
}

impl<'a, F: GerritFetcher> RevertPlanner<'a, F> {
    pub fn new(fetcher: &'a F, jiri_map: &'a JiriProjectMap) -> Self {
        Self { fetcher, jiri_map }
    }

    pub fn compute_plan(&self, opts: &RevertOptions) -> Result<RevertPlan> {
        if opts.whole_stack && opts.no_whole_stack {
            return Err(anyhow!("Cannot specify both --whole-stack and --no-whole-stack"));
        }
        let discovery = Discovery::new(self.fetcher);
        let parsed_url = GerritUrl::parse(&opts.gerrit_url)?;
        let reason = format_gerrit_revert_reason(
            opts.reason.as_deref(),
            opts.failure_link.as_deref(),
            opts.bug.as_deref(),
        );

        println!(
            "==> Querying Gerrit for change {} on {}",
            parsed_url.change_id_or_number, parsed_url.host
        );
        let target_change = self
            .fetcher
            .fetch_change_detail(&parsed_url.host, &parsed_url.change_id_or_number)
            .with_context(|| {
                format!("Failed to fetch details for change {}", parsed_url.change_id_or_number)
            })?;
        if target_change.status != STATUS_MERGED {
            return Err(anyhow!(
                "Change {} on {} has status '{}' (must be MERGED to revert)",
                change_ref(&target_change),
                parsed_url.host,
                target_change.status
            ));
        }

        let mut state = DiscoveryState::default();
        if discovery.is_actively_reverted(
            &parsed_url.host,
            &target_change,
            &mut state.reverted_cache,
        ) {
            return Err(anyhow!(
                "Change {} on {} has already been reverted on Gerrit",
                change_ref(&target_change),
                parsed_url.host
            ));
        }
        state.add(parsed_url.host.clone(), target_change.clone(), None, Origin::Explicit);
        discovery.seed_included_changes(&opts.include, &parsed_url.host, &mut state)?;
        // Commit each repository's and branch's simulations run against (the up-to-date remote
        // branch tip when reachable), resolved once and shared by all discovery passes.
        let mut base_tips = BaseTips::new();
        let mut local_scan = LocalScan::new(opts.depends_on_scan_depth);
        let mut discovered_count = 0usize;

        for pass_count in 1..=MAX_DISCOVERY_PASSES {
            // Expand dependencies (submitted_together, Depends-on, and optionally whole-stack)
            discovery.expand_dependencies(&mut state, opts.whole_stack)?;

            println!(
                "==> [Discovery Pass #{pass_count}] Change set has {} change(s):",
                state.changes.len()
            );
            for hc in &state.changes {
                println!(
                    "    - [{}] {} ({} on {})",
                    hc.detail.project, hc.detail.subject, hc.detail.change_id, hc.host
                );
            }

            // Map changes to local git repositories and extract commit SHAs
            let (nodes, repos_map) = self.build_nodes(&state.changes, &mut base_tips)?;

            if local_scan.discover(&discovery, self.jiri_map, &mut state, &nodes, &base_tips)? {
                continue;
            }

            // Build Dependency Graph
            let mut builder = RevertGraphBuilder::new();
            for node in &nodes {
                builder.add_node(node.clone());
            }

            // Add intra-repo ancestry relations:
            // For any two nodes u and v in the same repo, if u is ancestor of v (v landed after u),
            // then v was committed after u -> Revert(v) must be applied before Revert(u).
            for (i, ni) in nodes.iter().enumerate() {
                for (j, nj) in nodes.iter().enumerate() {
                    if i != j && ni.repo_path == nj.repo_path && ni.branch == nj.branch {
                        let repo = &repos_map[&ni.repo_path];
                        if repo.is_ancestor(&ni.commit_sha, &nj.commit_sha) {
                            builder.add_parent_relation(&nj.commit_sha, &ni.commit_sha);
                        }
                    }
                }
            }

            let mut planned = builder.compute_revert_plan()?;
            split_unrevertible_submissions(&mut planned, state.unrevertible_submissions());
            // Reject dependency cycles before spending time on (meaningless) merge simulations
            // of an arbitrarily ordered plan.
            let mut waves = builder.compute_revert_waves(&planned)?;

            let remaining_budget = opts.max_discovered_cls.saturating_sub(discovered_count);
            match simulate_plan(&planned, &repos_map, &base_tips, remaining_budget)? {
                SimulationOutcome::Clean => {
                    println!(
                        "==> Simulation succeeded with 0 conflicts! Revert plan is complete ({} total commits).",
                        planned.len()
                    );
                    let guards = guards::collect(&discovery, &mut state, &planned)?;
                    if split_unrevertible_submissions(
                        &mut planned,
                        state.unrevertible_submissions(),
                    ) {
                        waves = builder.compute_revert_waves(&planned)?;
                    }
                    let excluded_related_changes = if opts.whole_stack {
                        Vec::new()
                    } else {
                        discovery.collect_excluded_related_changes(
                            &state.changes,
                            &mut state.reverted_cache,
                        )?
                    };
                    let timestamp = Utc::now().format("%Y%m%d-%H%M%S");
                    let topic = format!("revert-{}-{}", target_change.number, timestamp);
                    return Ok(RevertPlan {
                        topic,
                        reason,
                        reverts: planned,
                        waves,
                        excluded_related_changes,
                        guards,
                    });
                }
                SimulationOutcome::Conflict {
                    repo_path,
                    branch,
                    host,
                    project,
                    unmerged_files,
                    needed_shas,
                } => {
                    println!(
                        "==> Discovered {} downstream commit(s) causing conflicts. Fetching Gerrit metadata...",
                        needed_shas.len()
                    );
                    let repo = &repos_map[&repo_path];
                    let repo_key = (repo_path.clone(), branch.clone());
                    let base_tip = base_tips
                        .get(&repo_key)
                        .map(String::as_str)
                        .unwrap_or_else(|| repo.base_ref());
                    let mut downstream = Vec::new();
                    let mut refreshed_tip = None;
                    for dsha in needed_shas {
                        let detail =
                            discovery.fetch_commit_change(repo, &dsha, &host, &project, &branch)?;
                        let Some(revert) = discovery.active_revert(
                            &host,
                            detail.number,
                            &mut state.reverted_cache,
                        ) else {
                            downstream.push((dsha, detail));
                            continue;
                        };
                        if base_contains_revert(repo, &revert, &dsha, base_tip)? {
                            println!(
                                "    ~ Downstream CL already reverted on Gerrit and in the simulation base: [{}] {} ({})",
                                detail.project, detail.subject, detail.change_id
                            );
                            continue;
                        }
                        println!(
                            "    ~ Downstream CL already reverted on Gerrit: [{}] {} ({}); refreshing simulation base",
                            detail.project, detail.subject, detail.change_id
                        );
                        refreshed_tip =
                            Some(refresh_base_for_revert(repo, &branch, &revert, &dsha)?);
                        break;
                    }
                    if let Some(tip) = refreshed_tip {
                        base_tips.insert(repo_key, tip);
                        continue;
                    }
                    let mut made_progress = false;
                    for (dsha, detail) in downstream {
                        if discovered_count + 1 > opts.max_discovered_cls {
                            return Err(anyhow!(
                                "Resolving conflicts on {:?} in {:?} would require reverting more than {} additional downstream CL(s) (--max-discovered-cls). Please revert manually or raise the limit.",
                                unmerged_files,
                                repo_path,
                                opts.max_discovered_cls
                            ));
                        }
                        println!(
                            "    + Discovered downstream CL: [{}] {} ({})",
                            detail.project, detail.subject, detail.change_id
                        );
                        if state.add(host.clone(), detail, Some(dsha), Origin::Conflict) {
                            discovered_count += 1;
                            made_progress = true;
                        }
                    }
                    if !made_progress {
                        return Err(anyhow!(
                            "Merge conflict on {:?} in {:?} could not be resolved: all conflicting downstream commits are already part of the revert plan or already reverted on Gerrit. Please revert manually.",
                            unmerged_files,
                            repo_path
                        ));
                    }
                }
            }
        }

        Err(anyhow!(
            "Exceeded maximum discovery passes ({MAX_DISCOVERY_PASSES}) while resolving downstream revert conflicts."
        ))
    }

    /// Maps changes to dependency graph nodes backed by local git repositories.
    ///
    /// The simulation base commit of each repository and branch is resolved (and its objects
    /// invisibly fetched) on first use and cached in `base_tips` for subsequent passes. Every
    /// node's commit is verified to be contained in its simulation base.
    fn build_nodes(
        &self,
        changes: &[HostedChange],
        base_tips: &mut BaseTips,
    ) -> Result<(Vec<DependencyNode>, HashMap<PathBuf, GitRepo>)> {
        let mut nodes = Vec::new();
        let mut repos_map: HashMap<PathBuf, GitRepo> = HashMap::new();

        for hc in changes {
            let ch = &hc.detail;
            let repo_path =
                self.jiri_map.resolve_project_path(&ch.project, &hc.host).ok_or_else(|| {
                    anyhow!(
                        "Could not resolve local path for project '{}' ({})",
                        ch.project,
                        hc.host
                    )
                })?;

            let repo: &GitRepo =
                repos_map.entry(repo_path.clone()).or_insert_with(|| GitRepo::new(&repo_path));

            let mut commit_sha = match &hc.commit_sha {
                Some(sha) => sha.clone(),
                None => latest_revision(ch)?,
            };
            let branch = change_branch(ch).to_string();
            let key = (repo_path.clone(), branch.clone());
            let (mut base_tip, mut fresh) = match base_tips.get(&key) {
                Some(tip) => (tip.clone(), false),
                None => (repo.resolve_remote_base_tip(&branch, &[&commit_sha])?, true),
            };
            // A change may have landed after a cached tip was resolved: re-resolve the tip
            // (fetching any missing objects) before relying on it.
            let mut refresh = |commit_sha: &str, base_tip: &mut String| -> Result<()> {
                if !fresh {
                    *base_tip = repo.resolve_remote_base_tip(&branch, &[commit_sha])?;
                    fresh = true;
                }
                Ok(())
            };

            if !repo.has_commit(&commit_sha) {
                refresh(&commit_sha, &mut base_tip)?;
            }
            // The Gerrit revision may differ from the landed commit (e.g. rebased on submit):
            // find the landed commit on the base tip by Change-Id.
            if !repo.has_commit(&commit_sha) {
                commit_sha = select_landed_commit(repo, &ch.change_id, &base_tip, ch.number)?
                    .ok_or_else(|| {
                        anyhow!(
                            "Commit {} for '{}' was not found in local git history at {:?}.\nPlease run `jiri update` to sync local repository history.",
                            commit_sha,
                            ch.subject,
                            repo_path
                        )
                    })?;
            }
            // Simulating against a base that does not contain the commit would run a
            // backwards merge and report bogus conflicts.
            if !repo.is_ancestor(&commit_sha, &base_tip) {
                refresh(&commit_sha, &mut base_tip)?;
                if !repo.is_ancestor(&commit_sha, &base_tip) {
                    return Err(anyhow!(
                        "Commit {} for '{}' is not an ancestor of the simulation base {} (branch '{}') in {:?}. The local branch tip is behind this change; run `jiri update` or `git fetch origin {}` and retry.",
                        commit_sha,
                        ch.subject,
                        base_tip,
                        branch,
                        repo_path,
                        branch
                    ));
                }
            }
            base_tips.insert(key, base_tip);

            let raw_msg = current_commit_message(ch);
            let parsed_msg = ParsedCommitMessage::parse(&raw_msg);
            let timestamp = repo.commit_timestamp(&commit_sha).unwrap_or(0);

            nodes.push(DependencyNode {
                change_id: ch.change_id.clone(),
                change_number: ch.number,
                submission_id: ch.submission_id.clone(),
                commit_sha,
                project: ch.project.clone(),
                host: hc.host.clone(),
                repo_path,
                branch,
                subject: ch.subject.clone(),
                raw_message: raw_msg,
                original_depends_on: parsed_msg.depends_on,
                timestamp,
            });
        }

        Ok((nodes, repos_map))
    }
}

/// Returns the change number named by the last `Reviewed-on:` footer of `message`, if any.
fn reviewed_on_change_number(message: &str) -> Option<u64> {
    let url = message.lines().rev().find_map(|l| l.trim().strip_prefix("Reviewed-on:"))?;
    GerritUrl::parse(url.trim()).ok()?.change_id_or_number.parse().ok()
}

/// Returns the newest commit on `base_tip` that landed `change_id` as change `number`.
///
/// Commits whose `Reviewed-on:` footer names a different change are skipped: relands and
/// cherry-picks reuse the Change-Id of the original change.
fn select_landed_commit(
    repo: &GitRepo,
    change_id: &str,
    base_tip: &str,
    number: u64,
) -> Result<Option<String>> {
    for sha in repo.find_commits_by_change_id(change_id, base_tip)? {
        if number == 0 {
            return Ok(Some(sha));
        }
        match reviewed_on_change_number(&repo.commit_message(&sha)?) {
            Some(n) if n != number => continue,
            _ => return Ok(Some(sha)),
        }
    }
    Ok(None)
}

/// Returns true if `base_tip` already contains the commit of `revert`, which reverts
/// `reverted_sha`.
///
/// Gerrit's revision is checked first. It can be missing, or differ from the landed commit
/// (e.g. when the revert was rebased on submit), so the landed commit is then searched for by
/// Change-Id among the commits after `reverted_sha`.
fn base_contains_revert(
    repo: &GitRepo,
    revert: &ActiveRevert,
    reverted_sha: &str,
    base_tip: &str,
) -> Result<bool> {
    if revert.commit_sha.as_deref().is_some_and(|sha| repo.is_ancestor(sha, base_tip)) {
        return Ok(true);
    }
    if !crate::git::is_valid_change_id(&revert.change_id) {
        return Ok(false);
    }
    let range = format!("{reverted_sha}..{base_tip}");
    Ok(select_landed_commit(repo, &revert.change_id, &range, revert.number)?.is_some())
}

/// Refreshes the simulation base of `branch` in `repo` once after discovering that conflicting
/// downstream commit `reverted_sha` already has a merged `revert` on Gerrit absent from the
/// cached base. Fails with a stale-base error if the refreshed tip still does not contain the
/// revert.
fn refresh_base_for_revert(
    repo: &GitRepo,
    branch: &str,
    revert: &ActiveRevert,
    reverted_sha: &str,
) -> Result<String> {
    let tip = repo.resolve_remote_base_tip(branch, &[])?;
    if base_contains_revert(repo, revert, reverted_sha, &tip)? {
        Ok(tip)
    } else {
        Err(anyhow!(
            "Downstream commit {reverted_sha} conflicts with this revert and was already reverted on Gerrit by change {} ({}), but that revert is not in the simulation base {tip} (branch '{branch}') in {:?}. The local branch tip is behind the revert; run `jiri update` or `git fetch origin {branch}` and retry.",
            revert.number,
            revert.change_id,
            repo.path
        ))
    }
}

/// Clears the submission of every change in `planned` whose submission cannot be reverted
/// as a unit via `revert_submission`, so that its changes are reverted individually (via
/// `revert`, in dependency order):
/// - submissions in `unrevertible`, which contain a change that already has a merged or
///   open revert on Gerrit (`revert_submission` would revert the whole submission blindly), and
/// - submissions with a change that has atomic partners (the `Depends-on` footers that
///   link the reverts of atomic partners are added to individually created reverts).
fn split_unrevertible_submissions(
    planned: &mut [PlannedRevert],
    mut unrevertible: HashSet<(String, String)>,
) -> bool {
    let submission = |p: &PlannedRevert| Some((p.host.clone(), p.submission_id.clone()?));
    unrevertible
        .extend(planned.iter().filter(|p| !p.atomic_partners.is_empty()).filter_map(submission));
    let mut changed = false;
    for p in planned.iter_mut() {
        if submission(p).is_some_and(|s| unrevertible.contains(&s)) {
            p.submission_id = None;
            changed = true;
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::test_util::{commit_files, require_git};
    use crate::revert::test_util::{
        FUCHSIA_HOST, INTERNAL_HOST, MockFetcher, TARGET_URL, change, commit_reviewed,
        compute_plan, conflict_setup, init_checkout, options, plan_ids, plan_numbers,
        planned_revert, reland_setup, revert_change, single_change_setup,
    };
    use crate::revert::{RevertExecutor, STATUS_NEW};
    use std::time::Duration;

    #[fuchsia::test]
    fn test_single_change_plan_is_one_wave() {
        require_git!();
        let (temp_dir, fetcher, sha) = single_change_setup();
        let plan = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap();
        assert_eq!(plan_ids(&plan), vec![vec!["I_t".to_string()]]);
        assert_eq!(plan.reverts.len(), 1);
        let item = &plan.reverts[0];
        assert_eq!(item.original_commit_sha, sha);
        assert_eq!(item.repo_path, temp_dir.path());
        assert_eq!(item.host, FUCHSIA_HOST);
        assert_eq!(item.branch, "main");
        assert!(plan.topic.starts_with("revert-123456-"), "{}", plan.topic);
    }

    #[fuchsia::test]
    fn test_rejects_non_merged_target() {
        require_git!();
        let (temp_dir, mut fetcher, sha) = single_change_setup();
        let mut detail = change("fuchsia", 123456, "I_t", &sha, "[core] Test commit", "sub_t");
        detail.status = "NEW".into();
        fetcher.add_change(FUCHSIA_HOST, detail);
        let err = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("has status 'NEW' (must be MERGED to revert)"), "{msg}");
    }

    #[fuchsia::test]
    fn test_rejects_commit_missing_from_local_history() {
        require_git!();
        let (temp_dir, mut fetcher, _) = single_change_setup();
        let missing = "0123456789abcdef0123456789abcdef01234567";
        let msg = "[core] Elsewhere\n\nChange-Id: I_missing";
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 123456, "I_missing", missing, msg, "s"));
        let err = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap_err();
        assert!(format!("{err}").contains("was not found in local git history"), "{err:#}");
    }

    #[fuchsia::test]
    fn test_reland_prefers_commit_matching_reviewed_on() {
        require_git!();
        let (temp_dir, fetcher, original, reland) = reland_setup();
        let url = "https://fuchsia-review.googlesource.com/c/fuchsia/+";
        // Change 100 maps to its own (older) commit, not to the newer reland sharing its
        // Change-Id.
        let plan = compute_plan(&fetcher, &options(temp_dir.path(), &format!("{url}/100"), false))
            .unwrap();
        assert_eq!(plan.reverts[0].original_commit_sha, original);
        let plan = compute_plan(&fetcher, &options(temp_dir.path(), &format!("{url}/200"), false))
            .unwrap();
        assert_eq!(plan.reverts[0].original_commit_sha, reland);

        let repo = GitRepo::new(temp_dir.path());
        assert_eq!(select_landed_commit(&repo, "I_r", "HEAD", 0).unwrap(), Some(reland));
        assert_eq!(select_landed_commit(&repo, "I_r", "HEAD", 300).unwrap(), None);
    }

    #[fuchsia::test]
    fn test_reviewed_on_change_number() {
        let url = "https://fuchsia-review.googlesource.com/c/fuchsia/+";
        assert_eq!(reviewed_on_change_number(&format!("x\n\nReviewed-on: {url}/42\n")), Some(42));
        assert_eq!(
            reviewed_on_change_number(&format!(
                "x\n\nOriginal-Reviewed-on: {url}/1\nReviewed-on: {url}/2\nChange-Id: I_x"
            )),
            Some(2)
        );
        assert_eq!(reviewed_on_change_number("x\n\nChange-Id: I_x"), None);
    }

    #[fuchsia::test]
    fn test_rejects_commit_not_on_base_tip() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        let main_tip = commit_files(&repo, &[("a.txt", "a\n")], "Initial");
        repo.run_git(&["checkout", "-q", "-b", "side"]).unwrap();
        let msg = "[core] Side\n\nChange-Id: I_s";
        let side = commit_files(&repo, &[("b.txt", "b\n")], msg);
        repo.run_git(&["checkout", "-q", "main"]).unwrap();
        // The simulation base (`jiri/head`) lags behind the change.
        repo.run_git(&["update-ref", "refs/remotes/jiri/head", &main_tip]).unwrap();
        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 123456, "I_s", &side, msg, "s"));

        let err = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap_err();
        assert!(format!("{err}").contains("is not an ancestor of the simulation base"), "{err:#}");
    }

    #[fuchsia::test]
    fn test_conflict_discovery_pulls_in_downstream_change() {
        require_git!();
        let (temp_dir, fetcher) = conflict_setup();
        let plan = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap();
        let order: Vec<&str> = plan.reverts.iter().map(|p| p.original_change_id.as_str()).collect();
        assert_eq!(order, vec!["I_l", "I_t"]);
        assert_eq!(plan_ids(&plan), vec![vec!["I_l".to_string()], vec!["I_t".to_string()]]);
    }

    #[fuchsia::test]
    fn test_conflict_discovery_respects_limit() {
        require_git!();
        let (temp_dir, fetcher) = conflict_setup();
        let mut opts = options(temp_dir.path(), TARGET_URL, false);
        opts.max_discovered_cls = 0;
        let err = compute_plan(&fetcher, &opts).unwrap_err();
        assert!(format!("{err}").contains("--max-discovered-cls"), "{err:#}");
    }

    #[fuchsia::test]
    fn test_conflict_discovery_default_limit() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        commit_files(&repo, &[("a.txt", "l1\nl2\nl3\n")], "Initial");
        let t_msg = "[core] Target\n\nChange-Id: I_t";
        let t_sha = commit_files(&repo, &[("a.txt", "l1\nT\nl3\n")], t_msg);

        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 123456, "I_t", &t_sha, t_msg, "st"));
        for i in 1..=3u64 {
            let num = 300 + i;
            let cid = format!("I_c{i}");
            let (sha, msg) = commit_reviewed(
                &repo,
                &format!("l1\nC{i}\nl3\n"),
                &format!("[core] C{i}\n\nChange-Id: {cid}"),
                num,
            );
            fetcher.add_change(
                FUCHSIA_HOST,
                change("fuchsia", num, &cid, &sha, &msg, &format!("s{num}")),
            );
        }

        let plan = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap();
        assert_eq!(plan_numbers(&plan), vec![303, 302, 301, 123456]);

        let (sha4, msg4) =
            commit_reviewed(&repo, "l1\nC4\nl3\n", "[core] C4\n\nChange-Id: I_c4", 304);
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 304, "I_c4", &sha4, &msg4, "s304"));
        let err = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap_err();
        assert!(format!("{err}").contains("more than 3 additional downstream CL(s)"), "{err:#}");
    }

    #[fuchsia::test]
    fn test_unresolvable_conflict_fails_fast() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        commit_files(&repo, &[("a.txt", "l1\nl2\nl3\n")], "Initial");
        let t_msg = "[core] Target\n\nChange-Id: I_t";
        let t_sha = commit_files(&repo, &[("a.txt", "l1\nX\nl3\n")], t_msg);
        // Downstream conflicting commit without a Change-Id cannot be reverted via Gerrit.
        commit_files(&repo, &[("a.txt", "l1\nY\nl3\n")], "Manual push");

        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 123456, "I_t", &t_sha, t_msg, "st"));
        let err = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap_err();
        assert!(format!("{err}").contains("has no Change-Id footer"), "{err:#}");
    }

    #[fuchsia::test]
    fn test_conflicting_whole_stack_and_no_whole_stack_flags_rejected() {
        require_git!();
        let (temp_dir, fetcher, _) = single_change_setup();
        let mut opts = options(temp_dir.path(), TARGET_URL, false);
        opts.whole_stack = true;
        opts.no_whole_stack = true;
        let err = compute_plan(&fetcher, &opts).unwrap_err();
        assert!(
            format!("{err}").contains("Cannot specify both --whole-stack and --no-whole-stack"),
            "{err:#}"
        );
    }

    #[fuchsia::test]
    fn test_conflict_with_reverted_downstream_refreshes_stale_base() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let origin_path = temp_dir.path().join("origin");
        let origin = init_checkout(&origin_path);
        commit_files(&origin, &[("a.txt", "l1\nl2\nl3\n")], "Initial");
        let t_msg = "[core] Target\n\nChange-Id: I_t";
        let t_sha = commit_files(&origin, &[("a.txt", "l1\nX\nl3\n")], t_msg);
        let (c_sha, c_msg) =
            commit_reviewed(&origin, "l1\nY\nl3\n", "[core] C\n\nChange-Id: I_c", 302);

        let local_path = temp_dir.path().join("local");
        GitRepo::new(temp_dir.path())
            .run_git(&["clone", "-q", "--end-of-options", "origin", "local"])
            .unwrap();

        // Commit the exact revert of C on origin, then rewind `refs/heads/main` to C so pass 1
        // observes the pre-revert tip and the mid-plan hook advances origin when Gerrit reports
        // the active revert.
        let (rev_c_sha, rev_c_msg) = commit_reviewed(
            &origin,
            "l1\nX\nl3\n",
            &format!("Revert \"[core] C\"\n\nThis reverts commit {c_sha}.\n\nChange-Id: I_revc"),
            303,
        );
        origin.run_git(&["update-ref", "refs/heads/main", &c_sha]).unwrap();

        let mut rev_c = change("fuchsia", 303, "I_revc", "1111", &rev_c_msg, "s303");
        rev_c.revert_of = Some(302);

        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 123456, "I_t", &t_sha, t_msg, "st"));
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 302, "I_c", &c_sha, &c_msg, "s302"));
        fetcher.add_change(FUCHSIA_HOST, rev_c.clone());
        fetcher.searchable.insert(FUCHSIA_HOST.into(), vec![rev_c]);
        fetcher
            .land_on_query
            .lock()
            .unwrap()
            .insert("revertof:302".into(), (origin, "refs/heads/main".into(), rev_c_sha));

        let plan = compute_plan(&fetcher, &options(&local_path, TARGET_URL, false)).unwrap();
        assert_eq!(plan_numbers(&plan), vec![123456]);
        assert!(fetcher.land_on_query.lock().unwrap().is_empty());
    }

    #[fuchsia::test]
    fn test_conflict_with_reverted_downstream_fails_on_stale_base() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        commit_files(&repo, &[("README.md", "line1\n")], "Initial");
        let t_msg = "Target\n\nChange-Id: Itarget\nReviewed-on: https://fuchsia-review.googlesource.com/c/fuchsia/+/101";
        let c_msg = "Child conflict\n\nChange-Id: Ichild\nReviewed-on: https://fuchsia-review.googlesource.com/c/fuchsia/+/102";
        let sha1 = commit_files(&repo, &[("README.md", "line1\nflag1\n")], t_msg);
        let sha2 = commit_files(&repo, &[("README.md", "line1\nflag2\n")], c_msg);

        // Local git repo has no `origin` and lacks the revert commit of 102.
        let ch1 = change("fuchsia", 101, "Itarget", &sha1, t_msg, "s101");
        let ch2 = change("fuchsia", 102, "Ichild", &sha2, c_msg, "s102");
        let mut rev_of_2 = change(
            "fuchsia",
            202,
            "Irev202",
            "2020202020202020202020202020202020202020",
            "Revert \"Child conflict\"\n\nChange-Id: Irev202",
            "s202",
        );
        rev_of_2.revert_of = Some(102);

        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, ch1);
        fetcher.add_change(FUCHSIA_HOST, ch2);
        fetcher.searchable.insert(FUCHSIA_HOST.into(), vec![rev_of_2]);

        let url = "https://fuchsia-review.googlesource.com/c/fuchsia/+/101";
        let err = compute_plan(&fetcher, &options(temp_dir.path(), url, false)).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("is not in the simulation base"), "{msg}");
        assert!(msg.contains("jiri update"), "{msg}");
    }

    #[fuchsia::test]
    fn test_conflict_needing_commit_already_reverted_in_base_fails() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        commit_files(&repo, &[("a.txt", "l1\nl2\nl3\n")], "Initial");
        let t_msg = "[core] Target\n\nChange-Id: I_t";
        let t_sha = commit_files(&repo, &[("a.txt", "l1\nX\nl3\n")], t_msg);
        let (d_sha, d_msg) =
            commit_reviewed(&repo, "l1\nY\nl3\n", "[core] D\n\nChange-Id: I_d", 302);
        // Impure revert of D already present in base, recorded as `revert_of = 302` on Gerrit.
        let (rev_d_sha, rev_d_msg) = commit_reviewed(
            &repo,
            "l1\nZ\nl3\n",
            &format!("Revert \"[core] D\"\n\nThis reverts commit {d_sha}.\n\nChange-Id: I_revd"),
            303,
        );

        let mut rev_d = change("fuchsia", 303, "I_revd", &rev_d_sha, &rev_d_msg, "s303");
        rev_d.revert_of = Some(302);
        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 123456, "I_t", &t_sha, t_msg, "st"));
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 302, "I_d", &d_sha, &d_msg, "s302"));
        fetcher.add_change(FUCHSIA_HOST, rev_d.clone());
        fetcher.searchable.insert(FUCHSIA_HOST.into(), vec![rev_d]);

        let err = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap_err();
        assert!(format!("{err:#}").contains("or already reverted on Gerrit"), "{err:#}");
    }

    #[fuchsia::test]
    fn test_base_contains_revert() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        let c = commit_files(&repo, &[("a.txt", "c\n")], "[core] C\n\nChange-Id: I_c");
        let landed = commit_files(
            &repo,
            &[("a.txt", "readme\n")],
            "Revert \"[core] C\"\n\nChange-Id: I_rev\nReviewed-on: https://fuchsia-review.googlesource.com/c/fuchsia/+/202",
        );
        let revert = |change_id: &str, number: u64, commit_sha: Option<&str>| ActiveRevert {
            change_id: change_id.into(),
            number,
            commit_sha: commit_sha.map(String::from),
        };
        let contains = |r: ActiveRevert| base_contains_revert(&repo, &r, &c, &landed).unwrap();

        // Gerrit sent no revision, or a revision that is not the landed commit (e.g. the revert
        // was rebased on submit): the landed commit is found by Change-Id.
        assert!(contains(revert("I_rev", 202, None)));
        assert!(contains(revert("I_rev", 202, Some(&"f".repeat(40)))));
        assert!(contains(revert("I_rev", 202, Some(&landed))));
        // A commit with the same Change-Id that landed a different change does not count.
        assert!(!contains(revert("I_rev", 203, None)));
        assert!(!contains(revert("I_missing", 202, None)));
        assert!(!contains(revert("not-a-change-id", 202, None)));
    }

    #[fuchsia::test]
    fn test_split_unrevertible_submissions() {
        let mut planned = vec![
            planned_revert(FUCHSIA_HOST, 100, Some("s1"), Vec::new()),
            planned_revert(FUCHSIA_HOST, 101, Some("s1"), Vec::new()),
            planned_revert(INTERNAL_HOST, 200, Some("s1"), Vec::new()),
            planned_revert(FUCHSIA_HOST, 300, Some("s2"), Vec::new()),
            planned_revert(
                FUCHSIA_HOST,
                301,
                Some("s2"),
                vec![("turquoise-internal".into(), "I_v".into())],
            ),
            planned_revert(FUCHSIA_HOST, 400, Some("s3"), Vec::new()),
        ];
        let partial = HashSet::from([(FUCHSIA_HOST.to_string(), "s1".to_string())]);
        split_unrevertible_submissions(&mut planned, partial);

        assert_eq!(planned[0].submission_id, None);
        assert_eq!(planned[1].submission_id, None);
        assert_eq!(planned[2].submission_id.as_deref(), Some("s1"));
        assert_eq!(planned[3].submission_id, None);
        assert_eq!(planned[4].submission_id, None);
        assert_eq!(planned[5].submission_id.as_deref(), Some("s3"));
    }

    #[fuchsia::test]
    fn test_open_reverted_submission_splits_into_individual_reverts() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        let base_msg = "Base\n\nChange-Id: I_base";
        let mid_msg = "Mid\n\nChange-Id: I_mid";
        let top_msg = "Top\n\nChange-Id: I_top";
        let base_sha = commit_files(&repo, &[("base.txt", "base\n")], base_msg);
        let mid_sha = commit_files(&repo, &[("mid.txt", "mid\n")], mid_msg);
        let top_sha = commit_files(&repo, &[("top.txt", "top\n")], top_msg);

        let base = change("fuchsia", 100, "I_base", &base_sha, base_msg, "sub");
        let mid = change("fuchsia", 101, "I_mid", &mid_sha, mid_msg, "sub");
        let top = change("fuchsia", 102, "I_top", &top_sha, top_msg, "sub");
        let mut open_rev = revert_change(901, 101);
        open_rev.status = STATUS_NEW.into();

        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, base.clone());
        fetcher.add_change(FUCHSIA_HOST, mid.clone());
        fetcher.add_change(FUCHSIA_HOST, top.clone());
        fetcher.searchable.insert(FUCHSIA_HOST.into(), vec![open_rev]);
        fetcher
            .submitted_together
            .insert((FUCHSIA_HOST.into(), "100".into()), vec![top, mid, base]);

        let url = "https://fuchsia-review.googlesource.com/c/fuchsia/+/100";
        let opts = options(temp_dir.path(), url, true);
        let plan = compute_plan(&fetcher, &opts).unwrap();
        assert_eq!(plan_numbers(&plan), vec![102, 101, 100]);
        assert!(plan.reverts.iter().all(|p| p.submission_id.is_none()));
        assert_eq!(plan.guards.open_reverts.len(), 1);
        assert_eq!(plan.guards.open_reverts[0].change.change_number, 101);

        // Blocked without `--allow-duplicate-revert`.
        let err = RevertExecutor::new(&fetcher).execute(&plan, &opts).unwrap_err();
        assert!(format!("{err}").contains("--allow-duplicate-revert"), "{err}");
        assert!(fetcher.call_log.lock().unwrap().is_empty());

        // Allowed with `--allow-duplicate-revert`: reverts each change individually.
        let mut allow_opts = opts;
        allow_opts.allow_duplicate_revert = true;
        RevertExecutor::new(&fetcher)
            .with_poll_interval(Duration::ZERO)
            .execute(&plan, &allow_opts)
            .unwrap();
        assert!(fetcher.revert_submission_calls.lock().unwrap().is_empty());
        let refs: Vec<String> =
            fetcher.revert_single_calls.lock().unwrap().iter().map(|c| c.1.clone()).collect();
        assert_eq!(refs, vec!["102", "101", "100"]);
    }

    #[fuchsia::test]
    fn test_transient_revert_lookup_failure_retried_in_guards_catches_merged_revert() {
        require_git!();
        let (temp_dir, mut fetcher, _) = single_change_setup();
        fetcher.searchable.insert(FUCHSIA_HOST.into(), vec![revert_change(800, 123456)]);
        fetcher.failing_queries_once.lock().unwrap().insert("revertof:123456".into());

        let err = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("already been reverted on Gerrit by 800"), "{msg}");
    }

    #[fuchsia::test]
    fn test_persistent_revert_lookup_failure_records_unverified_and_dry_run_succeeds() {
        require_git!();
        let (temp_dir, mut fetcher, _) = single_change_setup();
        fetcher.failing_queries.insert("revertof:123456".into());

        let plan = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap();
        assert_eq!(plan_numbers(&plan), vec![123456]);
        assert_eq!(plan.guards.unverified_reverts.len(), 1);
        assert_eq!(plan.guards.unverified_reverts[0].change.change_number, 123456);
    }

    #[fuchsia::test]
    fn test_transient_revert_lookup_failure_retried_in_guards_splits_open_reverted_submission() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        let base_msg = "Base\n\nChange-Id: I_base";
        let top_msg = "Top\n\nChange-Id: I_top";
        let base_sha = commit_files(&repo, &[("base.txt", "base\n")], base_msg);
        let top_sha = commit_files(&repo, &[("top.txt", "top\n")], top_msg);

        let base = change("fuchsia", 100, "I_base", &base_sha, base_msg, "sub");
        let top = change("fuchsia", 101, "I_top", &top_sha, top_msg, "sub");
        let mut open_rev = revert_change(901, 101);
        open_rev.status = STATUS_NEW.into();

        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, base.clone());
        fetcher.add_change(FUCHSIA_HOST, top.clone());
        fetcher.searchable.insert(FUCHSIA_HOST.into(), vec![open_rev]);
        fetcher.submitted_together.insert((FUCHSIA_HOST.into(), "100".into()), vec![top, base]);
        // Fail the first lookup during `expand_dependencies`, so the open revert is only
        // discovered on retry inside `guards::collect` and waves must be recomputed in place.
        fetcher.failing_queries_once.lock().unwrap().insert("revertof:101".into());

        let url = "https://fuchsia-review.googlesource.com/c/fuchsia/+/100";
        let plan = compute_plan(&fetcher, &options(temp_dir.path(), url, false)).unwrap();
        assert_eq!(plan_numbers(&plan), vec![101, 100]);
        assert!(plan.reverts.iter().all(|p| p.submission_id.is_none()));
        assert_eq!(plan_ids(&plan), vec![vec!["I_top".to_string()], vec!["I_base".to_string()]]);
        assert_eq!(plan.guards.open_reverts.len(), 1);
    }
}
