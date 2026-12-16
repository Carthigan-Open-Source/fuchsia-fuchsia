// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Bounded local git history scanning for reverse `Depends-on` references.

use anyhow::{Context, Result};
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use super::change_branch;
use super::discovery::{DepTarget, Discovery, DiscoveryState, Origin, depends_on_targets};
use super::simulate::BaseTips;
use crate::gerrit::{GerritFetcher, GerritUrl};
use crate::git::{GitRepo, is_valid_full_commit_sha};
use crate::graph::DependencyNode;
use crate::jiri::JiriProjectMap;
use crate::message::ParsedCommitMessage;

/// Well-known cross-repository `Depends-on` peer repositories scanned at their local branch tips
/// (without network fetches) when present in the Jiri checkout.
const PEER_REPOS: &[(&str, &str)] = &[
    ("fuchsia-review.googlesource.com", "fuchsia"),
    ("turquoise-internal-review.googlesource.com", "vendor/google"),
];

/// Upper bound on `--depends-on-scan-depth` to avoid loading unbounded git history into memory.
const MAX_DEPENDS_ON_SCAN_DEPTH: usize = 100_000;

#[derive(Debug)]
struct Dependent {
    sha: String,
    change_id: Option<String>,
    reviewed_on: Option<u64>,
    targets: Vec<DepTarget>,
}

#[derive(Debug, Default)]
struct BranchScan {
    tip: String,
    commit_count: usize,
    shas: HashSet<String>,
    dependents: Vec<Dependent>,
    handled: HashSet<String>,
    warned_truncated: bool,
}

#[derive(Debug)]
struct ScanSource {
    repo_path: PathBuf,
    branch: String,
    host: String,
    project: String,
    tip: String,
    is_planned_repo: bool,
}

/// Returns the change number from the last `Reviewed-on` footer in `parsed` whose Gerrit host
/// equals `host`.
fn same_host_reviewed_on(parsed: &ParsedCommitMessage, host: &str) -> Option<u64> {
    parsed.footers.iter().rev().find_map(|(k, v)| {
        if !k.eq_ignore_ascii_case("Reviewed-on") {
            return None;
        }
        let url = GerritUrl::parse(v).ok()?;
        if url.host != host {
            return None;
        }
        url.change_id_or_number.parse::<u64>().ok().filter(|&n| n != 0)
    })
}

fn truncation_note(repo_path: &Path, branch: &str, depth: usize) -> String {
    let suffix = if depth >= MAX_DEPENDS_ON_SCAN_DEPTH {
        "that is the maximum scan depth, so check for older reverse dependencies manually."
    } else {
        "raise --depends-on-scan-depth if older reverse dependencies may exist."
    };
    format!(
        "Note: Local Depends-on scan in {repo_path:?} (branch '{branch}') covers only the most recent {depth} commits and does not reach all planned change(s); {suffix}"
    )
}

/// Scans recent local git commits across planned repositories and known cross-repo peers to find
/// reverse `Depends-on` dependents that Gerrit search may have missed (unreachable secondary host,
/// numeric/URL `Depends-on`, lagging index, or host outside `REVERSE_DEPENDENCY_HOSTS`).
#[derive(Debug)]
pub(super) struct LocalScan {
    depth: usize,
    scans: HashMap<(PathBuf, String), BranchScan>,
}

impl LocalScan {
    pub(super) fn new(depth: usize) -> Self {
        if depth > MAX_DEPENDS_ON_SCAN_DEPTH {
            eprintln!(
                "Warning: --depends-on-scan-depth {depth} exceeds the maximum of {MAX_DEPENDS_ON_SCAN_DEPTH}; scanning at most {MAX_DEPENDS_ON_SCAN_DEPTH} commits per repository."
            );
        }
        Self { depth: depth.min(MAX_DEPENDS_ON_SCAN_DEPTH), scans: HashMap::new() }
    }

    /// Scans up to `self.depth` most recent commits per planned `(repo, branch)` and peer repo,
    /// adding any newly discovered reverse `Depends-on` dependents (and transitive chains within
    /// already-scanned repos) to `state`.
    ///
    /// Returns `Ok(true)` if at least one new change was added to `state`.
    pub(super) fn discover<F: GerritFetcher>(
        &mut self,
        discovery: &Discovery<'_, F>,
        jiri_map: &JiriProjectMap,
        state: &mut DiscoveryState,
        nodes: &[DependencyNode],
        base_tips: &BaseTips,
    ) -> Result<bool> {
        if self.depth == 0 || nodes.is_empty() {
            return Ok(false);
        }

        let sources = build_sources(jiri_map, nodes, base_tips)?;
        self.populate_scans(&sources, nodes)?;

        let planned_shas: HashSet<&str> = nodes.iter().map(|n| n.commit_sha.as_str()).collect();
        let mut added_any = false;
        loop {
            let mut added_in_round = false;
            for src in &sources {
                let scan_key = (src.repo_path.clone(), src.branch.clone());
                let Some(scan) = self.scans.get_mut(&scan_key) else {
                    continue;
                };
                for dep in &scan.dependents {
                    if planned_shas.contains(dep.sha.as_str()) {
                        continue;
                    }
                    if scan.handled.contains(&dep.sha) {
                        continue;
                    }
                    let matched_cid = state
                        .changes
                        .iter()
                        .find(|hc| {
                            change_branch(&hc.detail) == src.branch
                                && dep.targets.iter().any(|t| t.names(&hc.host, &hc.detail))
                        })
                        .map(|hc| hc.detail.change_id.clone());
                    let Some(matched_cid) = matched_cid else {
                        continue;
                    };

                    scan.handled.insert(dep.sha.clone());

                    let resolved = discovery
                        .resolve_local_dependent(
                            &src.host,
                            &src.project,
                            &src.branch,
                            dep.change_id.as_deref(),
                            dep.reviewed_on,
                        )
                        .with_context(|| {
                            format!(
                                "Failed to resolve local Depends-on dependent commit {} in '{}' on {} (pass --depends-on-scan-depth 0 to disable local Depends-on scanning)",
                                dep.sha, src.project, src.host
                            )
                        })?;
                    let Some(detail) = resolved else {
                        let short_sha = dep.sha.get(..8).unwrap_or(&dep.sha);
                        println!(
                            "    ~ Ignoring local Depends-on commit {short_sha} in '{}' (branch '{}'): no matching merged change on {}",
                            src.project, src.branch, src.host
                        );
                        continue;
                    };
                    if state.contains(&src.host, &detail) {
                        continue;
                    }
                    if discovery.is_actively_reverted(&src.host, &detail, &mut state.reverted_cache)
                    {
                        println!(
                            "    - Skipping reverse dependency (local history) [{}] {} ({}): already reverted on Gerrit",
                            detail.project, detail.subject, detail.change_id
                        );
                        continue;
                    }
                    println!(
                        "    + Including reverse dependency (local history) [{}] {} ({}) which depends on {}",
                        detail.project, detail.subject, detail.change_id, matched_cid
                    );
                    if state.add(
                        src.host.clone(),
                        detail,
                        Some(dep.sha.clone()),
                        Origin::LocalDependsOn,
                    ) {
                        added_in_round = true;
                        added_any = true;
                    }
                }
            }
            if !added_in_round {
                break;
            }
        }

        Ok(added_any)
    }

    fn populate_scans(&mut self, sources: &[ScanSource], nodes: &[DependencyNode]) -> Result<()> {
        for src in sources {
            let key = (src.repo_path.clone(), src.branch.clone());
            let scan = match self.scans.entry(key) {
                Entry::Occupied(entry) if entry.get().tip == src.tip => entry.into_mut(),
                entry => {
                    let repo = GitRepo::new(&src.repo_path);
                    let commits = repo.recent_commits(&src.tip, self.depth)?;
                    let commit_count = commits.len();
                    let mut shas = HashSet::with_capacity(commit_count);
                    let mut dependents = Vec::new();
                    for (sha, raw_msg) in commits {
                        shas.insert(sha.clone());
                        let parsed = ParsedCommitMessage::parse(&raw_msg);
                        if !parsed.is_roller && !parsed.depends_on.is_empty() {
                            let targets = depends_on_targets(&parsed, &src.host);
                            if !targets.is_empty() {
                                let reviewed_on = same_host_reviewed_on(&parsed, &src.host);
                                dependents.push(Dependent {
                                    sha,
                                    change_id: parsed.change_id,
                                    reviewed_on,
                                    targets,
                                });
                            }
                        }
                    }
                    let scan = entry.or_default();
                    scan.tip = src.tip.clone();
                    scan.commit_count = commit_count;
                    scan.shas = shas;
                    scan.dependents = dependents;
                    scan
                }
            };

            if src.is_planned_repo {
                let reached_all_planned = nodes
                    .iter()
                    .filter(|n| n.repo_path == src.repo_path && n.branch == src.branch)
                    .all(|n| scan.shas.contains(&n.commit_sha));
                if scan.commit_count == self.depth && !reached_all_planned && !scan.warned_truncated
                {
                    scan.warned_truncated = true;
                    eprintln!("{}", truncation_note(&src.repo_path, &src.branch, self.depth));
                }
            }
        }
        Ok(())
    }
}

fn build_sources(
    jiri_map: &JiriProjectMap,
    nodes: &[DependencyNode],
    base_tips: &BaseTips,
) -> Result<Vec<ScanSource>> {
    let mut sources = Vec::new();
    let mut seen: HashSet<(PathBuf, String)> = HashSet::new();
    let mut branches: Vec<String> = Vec::new();

    for node in nodes {
        if !branches.contains(&node.branch) {
            branches.push(node.branch.clone());
        }
        let key = (node.repo_path.clone(), node.branch.clone());
        if !seen.insert(key.clone()) {
            continue;
        }
        let tip = match base_tips.get(&key) {
            Some(t) => t.clone(),
            None => GitRepo::new(&node.repo_path).local_base_tip_for_branch(&node.branch)?,
        };
        sources.push(ScanSource {
            repo_path: node.repo_path.clone(),
            branch: node.branch.clone(),
            host: node.host.clone(),
            project: node.project.clone(),
            tip,
            is_planned_repo: true,
        });
    }

    for &(peer_host, peer_project) in PEER_REPOS {
        let Some(peer_path) = jiri_map.resolve_project_path(peer_project, peer_host) else {
            continue;
        };
        let peer_repo = GitRepo::new(&peer_path);
        for branch in &branches {
            let key = (peer_path.clone(), branch.clone());
            if seen.contains(&key) {
                continue;
            }
            if let Ok(tip) = peer_repo.local_base_tip_for_branch(branch)
                && is_valid_full_commit_sha(&tip)
            {
                seen.insert(key);
                sources.push(ScanSource {
                    repo_path: peer_path.clone(),
                    branch: branch.clone(),
                    host: peer_host.to_string(),
                    project: peer_project.to_string(),
                    tip,
                    is_planned_repo: false,
                });
            }
        }
    }

    Ok(sources)
}

#[cfg(test)]
mod tests {
    use crate::git::GitRepo;
    use crate::git::test_util::{commit_files, require_git};
    use crate::revert::test_util::{
        FUCHSIA_HOST, INTERNAL_HOST, MockFetcher, TARGET_URL, change, compute_plan, init_checkout,
        options, plan_ids, plan_numbers, revert_change,
    };

    #[fuchsia::test]
    fn test_local_scan_finds_same_repo_dependent_with_empty_gerrit_search() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        let t_msg = "[core] Target\n\nChange-Id: I_t";
        let a_msg = "[core] Dependent\n\nDepends-on: I_t\nChange-Id: I_a";
        let t_sha = commit_files(&repo, &[("t.txt", "t\n")], t_msg);
        // No textual conflict with target (different file).
        let a_sha = commit_files(&repo, &[("a.txt", "a\n")], a_msg);

        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 123456, "I_t", &t_sha, t_msg, "sub_t"));
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 123457, "I_a", &a_sha, a_msg, "sub_a"));
        // Note: `fetcher.searchable` is empty, so Gerrit reverse search finds nothing.

        let plan = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap();
        // A must be scheduled strictly before T in separate waves.
        assert_eq!(plan_ids(&plan), vec![vec!["I_a".to_string()], vec!["I_t".to_string()]]);
    }

    #[fuchsia::test]
    fn test_local_scan_finds_cross_repo_dependent_missing_from_gerrit_search() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let fuchsia = init_checkout(temp_dir.path());
        let vendor_path = temp_dir.path().join("vendor/google");
        std::fs::create_dir_all(&vendor_path).unwrap();
        let vendor = init_checkout(&vendor_path);

        let t_msg = "[core] Target\n\nChange-Id: I_t";
        let r_msg = "[vendor] Dependent\n\nDepends-on: fuchsia:I_t\nChange-Id: I_r";
        let t_sha = commit_files(&fuchsia, &[("t.txt", "t\n")], t_msg);
        let r_sha = commit_files(&vendor, &[("r.txt", "r\n")], r_msg);

        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 123456, "I_t", &t_sha, t_msg, "sub_t"));
        fetcher
            .add_change(INTERNAL_HOST, change("vendor/google", 401, "I_r", &r_sha, r_msg, "sub_r"));

        let plan = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap();
        assert_eq!(plan_ids(&plan), vec![vec!["I_r".to_string()], vec!["I_t".to_string()]]);
    }

    #[fuchsia::test]
    fn test_local_scan_transitive_chain_three_waves() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        let t_msg = "[core] Target\n\nChange-Id: I_t";
        let a_msg = "[core] Middle\n\nDepends-on: I_t\nChange-Id: I_a";
        let c_msg = "[core] Tip\n\nDepends-on: I_a\nChange-Id: I_c";
        let t_sha = commit_files(&repo, &[("t.txt", "t\n")], t_msg);
        let a_sha = commit_files(&repo, &[("a.txt", "a\n")], a_msg);
        let c_sha = commit_files(&repo, &[("c.txt", "c\n")], c_msg);

        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 123456, "I_t", &t_sha, t_msg, "sub_t"));
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 123457, "I_a", &a_sha, a_msg, "sub_a"));
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 123458, "I_c", &c_sha, c_msg, "sub_c"));

        let plan = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap();
        assert_eq!(
            plan_ids(&plan),
            vec![vec!["I_c".to_string()], vec!["I_a".to_string()], vec!["I_t".to_string()]]
        );
    }

    #[fuchsia::test]
    fn test_local_scan_supports_number_and_url_depends_on() {
        require_git!();
        for dep in [
            "123456",
            "fuchsia:123456",
            "https://fuchsia-review.googlesource.com/c/fuchsia/+/123456",
            "https://fuchsia-review.googlesource.com/c/fuchsia/+/123456/2",
        ] {
            let temp_dir = tempfile::tempdir().unwrap();
            let repo = init_checkout(temp_dir.path());
            let t_msg = "[core] Target\n\nChange-Id: I_t";
            let a_msg = format!("[core] Dep\n\nDepends-on: {dep}\nChange-Id: I_a");
            let t_sha = commit_files(&repo, &[("t.txt", "t\n")], t_msg);
            let a_sha = commit_files(&repo, &[("a.txt", "a\n")], &a_msg);

            let mut fetcher = MockFetcher::default();
            fetcher
                .add_change(FUCHSIA_HOST, change("fuchsia", 123456, "I_t", &t_sha, t_msg, "sub_t"));
            fetcher.add_change(
                FUCHSIA_HOST,
                change("fuchsia", 123457, "I_a", &a_sha, &a_msg, "sub_a"),
            );

            let plan =
                compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap();
            assert_eq!(
                plan_ids(&plan),
                vec![vec!["I_a".to_string()], vec!["I_t".to_string()]],
                "dep={dep}"
            );
        }
    }

    #[fuchsia::test]
    fn test_local_scan_respects_scan_depth() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        let t_msg = "[core] Target\n\nChange-Id: I_t";
        let a_msg = "[core] Dep\n\nDepends-on: I_t\nChange-Id: I_a";
        let t_sha = commit_files(&repo, &[("t.txt", "t\n")], t_msg);
        let a_sha = commit_files(&repo, &[("a.txt", "a\n")], a_msg);
        // Push `a` three commits back from HEAD.
        commit_files(&repo, &[("u1.txt", "1\n")], "Unrelated 1");
        commit_files(&repo, &[("u2.txt", "2\n")], "Unrelated 2");

        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 123456, "I_t", &t_sha, t_msg, "sub_t"));
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 123457, "I_a", &a_sha, a_msg, "sub_a"));

        let mut shallow = options(temp_dir.path(), TARGET_URL, false);
        shallow.depends_on_scan_depth = 2;
        let plan = compute_plan(&fetcher, &shallow).unwrap();
        assert_eq!(plan_ids(&plan), vec![vec!["I_t".to_string()]]);

        let mut deep = options(temp_dir.path(), TARGET_URL, false);
        deep.depends_on_scan_depth = 10;
        let plan = compute_plan(&fetcher, &deep).unwrap();
        assert_eq!(plan_ids(&plan), vec![vec!["I_a".to_string()], vec!["I_t".to_string()]]);
    }

    #[fuchsia::test]
    fn test_local_scan_skips_roller_merged_reverted_and_already_planned() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        let t_msg = "[core] Target\n\nChange-Id: I_t";
        let roller_msg = "[roll] Roll foo\n\n\
            Rolled-Repo: https://fuchsia.googlesource.com/foo\n\
            Depends-on: I_t\n\
            Change-Id: I_roll";
        let rev_msg = "[core] Already reverted dep\n\nDepends-on: I_t\nChange-Id: I_revdep";
        let keep_msg = "[core] Live dep\n\nDepends-on: I_t\nChange-Id: I_live";

        let t_sha = commit_files(&repo, &[("t.txt", "t\n")], t_msg);
        let roll_sha = commit_files(&repo, &[("r.txt", "r\n")], roller_msg);
        let rev_sha = commit_files(&repo, &[("d.txt", "d\n")], rev_msg);
        let keep_sha = commit_files(&repo, &[("k.txt", "k\n")], keep_msg);

        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 123456, "I_t", &t_sha, t_msg, "sub_t"));
        fetcher.add_change(
            FUCHSIA_HOST,
            change("fuchsia", 500, "I_roll", &roll_sha, roller_msg, "sub_roll"),
        );
        fetcher.add_change(
            FUCHSIA_HOST,
            change("fuchsia", 501, "I_revdep", &rev_sha, rev_msg, "sub_revdep"),
        );
        fetcher.add_change(
            FUCHSIA_HOST,
            change("fuchsia", 502, "I_live", &keep_sha, keep_msg, "sub_live"),
        );
        fetcher.searchable.insert(FUCHSIA_HOST.into(), vec![revert_change(900, 501)]);

        let plan = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap();
        assert_eq!(plan_ids(&plan), vec![vec!["I_live".to_string()], vec!["I_t".to_string()]]);
    }

    #[fuchsia::test]
    fn test_local_scan_release_branch_ignores_inherited_main_commit() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        let main_dep_msg = "[core] Main dep\n\nDepends-on: I_t\nChange-Id: I_main_dep";
        let main_dep_sha = commit_files(&repo, &[("m.txt", "m\n")], main_dep_msg);
        // Branch `releases/f30` inherits `main_dep_sha` from `main`, then lands cherry-pick `I_t`.
        repo.run_git(&["checkout", "-q", "-b", "releases/f30"]).unwrap();
        let t_msg = "[core] Target\n\nChange-Id: I_t";
        let t_f30_sha = commit_files(&repo, &[("t.txt", "t\n")], t_msg);
        repo.run_git(&["checkout", "-q", "main"]).unwrap();

        let mut t_f30 = change("fuchsia", 500, "I_t", &t_f30_sha, t_msg, "sub_t_f30");
        t_f30.branch = "releases/f30".into();
        let main_dep = change("fuchsia", 401, "I_main_dep", &main_dep_sha, main_dep_msg, "sub_m");

        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, t_f30);
        fetcher.add_change(FUCHSIA_HOST, main_dep);

        let url = "https://fuchsia-review.googlesource.com/c/fuchsia/+/500";
        let plan = compute_plan(&fetcher, &options(temp_dir.path(), url, false)).unwrap();
        assert_eq!(plan_numbers(&plan), vec![500]);
    }

    #[fuchsia::test]
    fn test_local_scan_is_not_capped_by_max_discovered_cls() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        let t_msg = "[core] Target\n\nChange-Id: I_t";
        let a_msg = "[core] Dep\n\nDepends-on: I_t\nChange-Id: I_a";
        let t_sha = commit_files(&repo, &[("t.txt", "t\n")], t_msg);
        let a_sha = commit_files(&repo, &[("a.txt", "a\n")], a_msg);

        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 123456, "I_t", &t_sha, t_msg, "sub_t"));
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 123457, "I_a", &a_sha, a_msg, "sub_a"));

        let mut opts = options(temp_dir.path(), TARGET_URL, false);
        opts.max_discovered_cls = 0;
        let plan = compute_plan(&fetcher, &opts).unwrap();
        assert_eq!(plan_ids(&plan), vec![vec!["I_a".to_string()], vec!["I_t".to_string()]]);
    }

    #[fuchsia::test]
    fn test_local_scan_peer_query_failure_names_flag_and_depth_zero_disables() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let fuchsia = init_checkout(temp_dir.path());
        let vendor_path = temp_dir.path().join("vendor/google");
        std::fs::create_dir_all(&vendor_path).unwrap();
        let vendor = GitRepo::new(&vendor_path);
        init_checkout(&vendor_path);

        let t_msg = "[core] Target\n\nChange-Id: I_t";
        let r_msg = "[vendor] Dep\n\nDepends-on: fuchsia:I_t\nChange-Id: I_r";
        let t_sha = commit_files(&fuchsia, &[("t.txt", "t\n")], t_msg);
        let _r_sha = commit_files(&vendor, &[("r.txt", "r\n")], r_msg);

        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 123456, "I_t", &t_sha, t_msg, "sub_t"));
        fetcher.failing_query_hosts.insert(INTERNAL_HOST.into());

        let err = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("--depends-on-scan-depth 0"), "{msg}");

        let mut disabled = options(temp_dir.path(), TARGET_URL, false);
        disabled.depends_on_scan_depth = 0;
        let plan = compute_plan(&fetcher, &disabled).unwrap();
        assert_eq!(plan_ids(&plan), vec![vec!["I_t".to_string()]]);
    }

    #[fuchsia::test]
    fn test_local_scan_warns_when_only_some_planned_commits_are_in_window() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        let old_msg = "[core] Old planned\n\nChange-Id: I_old";
        let new_msg = "[core] New planned\n\nChange-Id: I_new";
        let old_sha = commit_files(&repo, &[("old.txt", "1\n")], old_msg);
        commit_files(&repo, &[("u1.txt", "1\n")], "Unrelated 1");
        commit_files(&repo, &[("u2.txt", "2\n")], "Unrelated 2");
        let new_sha = commit_files(&repo, &[("new.txt", "1\n")], new_msg);

        let repo_path = temp_dir.path().to_path_buf();
        let mut fetcher = MockFetcher::default();
        let old_ch = change("fuchsia", 100, "I_old", &old_sha, old_msg, "s100");
        let new_ch = change("fuchsia", 101, "I_new", &new_sha, new_msg, "s101");
        fetcher.add_change(FUCHSIA_HOST, old_ch.clone());
        fetcher.add_change(FUCHSIA_HOST, new_ch.clone());

        let discovery = super::Discovery::new(&fetcher);
        let jiri_map =
            crate::jiri::JiriProjectMap { projects: Vec::new(), fuchsia_dir: repo_path.clone() };
        let mut state = super::DiscoveryState::default();
        state.add(FUCHSIA_HOST.into(), old_ch, Some(old_sha.clone()), super::Origin::Explicit);
        state.add(FUCHSIA_HOST.into(), new_ch, Some(new_sha.clone()), super::Origin::Explicit);

        let mk_node = |cid: &str, num: u64, sha: &str| crate::graph::DependencyNode {
            change_id: cid.into(),
            change_number: num,
            submission_id: None,
            commit_sha: sha.into(),
            project: "fuchsia".into(),
            host: FUCHSIA_HOST.into(),
            repo_path: repo_path.clone(),
            branch: "main".into(),
            subject: cid.into(),
            raw_message: cid.into(),
            original_depends_on: Vec::new(),
            timestamp: num as i64,
        };
        let nodes = vec![mk_node("I_old", 100, &old_sha), mk_node("I_new", 101, &new_sha)];
        let base_tips =
            super::BaseTips::from([((repo_path.clone(), "main".into()), new_sha.clone())]);

        // Depth 2 covers `new_sha` + `u2`, but misses `old_sha` -> truncation warning must fire.
        let mut shallow = super::LocalScan::new(2);
        shallow.discover(&discovery, &jiri_map, &mut state, &nodes, &base_tips).unwrap();
        assert!(shallow.scans[&(repo_path.clone(), "main".to_string())].warned_truncated);

        // Depth 10 covers all planned commits -> no truncation warning.
        let mut deep = super::LocalScan::new(10);
        deep.discover(&discovery, &jiri_map, &mut state, &nodes, &base_tips).unwrap();
        assert!(deep.scans.values().all(|s| !s.warned_truncated));
    }

    #[fuchsia::test]
    fn test_scan_depth_is_capped() {
        assert_eq!(super::LocalScan::new(5).depth, 5);
        assert_eq!(
            super::LocalScan::new(super::MAX_DEPENDS_ON_SCAN_DEPTH + 1).depth,
            super::MAX_DEPENDS_ON_SCAN_DEPTH
        );
    }

    #[fuchsia::test]
    fn test_truncation_note_omits_raise_hint_at_cap() {
        let repo_path = std::path::Path::new("/fuchsia");
        let under_cap = super::truncation_note(repo_path, "main", 2000);
        assert!(under_cap.contains("raise --depends-on-scan-depth"), "{under_cap}");

        let at_cap = super::truncation_note(repo_path, "main", super::MAX_DEPENDS_ON_SCAN_DEPTH);
        assert!(!at_cap.contains("raise"), "{at_cap}");
        assert!(at_cap.contains("maximum scan depth"), "{at_cap}");
    }

    #[fuchsia::test]
    fn test_same_host_reviewed_on_ignores_foreign_host() {
        let foreign_only = super::ParsedCommitMessage::parse(
            "Commit\n\nReviewed-on: https://turquoise-internal-review.googlesource.com/c/vendor/google/+/777",
        );
        assert_eq!(super::same_host_reviewed_on(&foreign_only, FUCHSIA_HOST), None);
        assert_eq!(super::same_host_reviewed_on(&foreign_only, INTERNAL_HOST), Some(777));

        let both = super::ParsedCommitMessage::parse(
            "Commit\n\n\
            Reviewed-on: https://fuchsia-review.googlesource.com/c/fuchsia/+/301\n\
            Reviewed-on: https://turquoise-internal-review.googlesource.com/c/vendor/google/+/777",
        );
        assert_eq!(super::same_host_reviewed_on(&both, FUCHSIA_HOST), Some(301));
    }
}
