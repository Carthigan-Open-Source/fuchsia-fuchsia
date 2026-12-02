// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! In-memory revert simulation and minimal downstream conflict resolution using `git merge-tree`.

use anyhow::{Result, anyhow};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use crate::git::{GitRepo, MergeTreeResult, extract_reverted_commit_sha};
use crate::graph::PlannedRevert;

/// Maximum number of most-recent downstream commits touching conflicting files examined per
/// conflict. Bounding this keeps conflict resolution fast on busy files while still resolving
/// recent conflicts.
const MAX_CONFLICT_CANDIDATES: usize = 50;

/// Maximum number of `git merge-tree` replays permitted while pruning a conflict candidate set.
const MAX_PRUNE_REPLAYS: usize = 256;

/// Simulation base commit of each `(repository, branch)` (the up-to-date remote branch tip
/// when reachable).
pub(super) type BaseTips = HashMap<(PathBuf, String), String>;

/// Result of simulating a revert plan in memory.
#[derive(Debug)]
pub(super) enum SimulationOutcome {
    Clean,
    Conflict {
        repo_path: PathBuf,
        branch: String,
        host: String,
        /// Gerrit project of the repository.
        project: String,
        unmerged_files: Vec<String>,
        /// Downstream commits that must also be reverted to resolve the conflict.
        needed_shas: Vec<String>,
    },
}

/// Simulates `planned` in memory with `git merge-tree` (zero filesystem writes). On the first
/// conflict, determines the downstream commits that must also be reverted.
///
/// Each repository and branch is simulated on top of its commit in `base_tips` (falling back to
/// the local `base_ref()`).
pub(super) fn simulate_plan(
    planned: &[PlannedRevert],
    repos_map: &HashMap<PathBuf, GitRepo>,
    base_tips: &BaseTips,
    max_needed: usize,
) -> Result<SimulationOutcome> {
    println!(
        "==> Simulating planned revert order ({} commits) in-memory to verify conflict-free execution...",
        planned.len()
    );
    let skip_shas: HashSet<&str> = planned.iter().map(|p| p.original_commit_sha.as_str()).collect();
    let mut sim_trees: HashMap<(PathBuf, String), String> = HashMap::new();

    for (idx, item) in planned.iter().enumerate() {
        let repo = &repos_map[&item.repo_path];
        let short_sha = item.original_commit_sha.get(..8).unwrap_or(&item.original_commit_sha);
        println!(
            "    [{}/{}] Simulating revert [{}] '{}' ({})",
            idx + 1,
            planned.len(),
            item.project,
            item.subject,
            short_sha
        );

        let key = (item.repo_path.clone(), item.branch.clone());
        let base_ref: &str =
            base_tips.get(&key).map(String::as_str).unwrap_or_else(|| repo.base_ref());
        let current_tree = sim_trees.get(&key).cloned().unwrap_or_else(|| base_ref.to_string());

        match repo.simulate_revert_merge_tree(&item.original_commit_sha, &current_tree)? {
            MergeTreeResult::Success { tree_sha } => {
                sim_trees.insert(key, tree_sha);
            }
            MergeTreeResult::Conflict { unmerged_files, details: _ } => {
                println!(
                    "    [Conflict] Reverting [{}] '{}' ({}) encountered conflict on {} file(s): {}",
                    item.project,
                    item.subject,
                    short_sha,
                    unmerged_files.len(),
                    unmerged_files.join(", ")
                );
                let touching = repo.find_commits_touching_files_since(
                    &item.original_commit_sha,
                    base_ref,
                    &unmerged_files,
                    MAX_CONFLICT_CANDIDATES + 1,
                )?;
                let truncated = touching.len() > MAX_CONFLICT_CANDIDATES;
                let recent = if truncated {
                    &touching[touching.len() - MAX_CONFLICT_CANDIDATES..]
                } else {
                    &touching[..]
                };
                let candidates: Vec<String> = filter_self_canceling_reverts(repo, recent)?
                    .into_iter()
                    .filter(|sha| !skip_shas.contains(sha.as_str()))
                    .collect();
                let needed_shas = minimal_conflict_resolution(
                    repo,
                    &item.original_commit_sha,
                    &current_tree,
                    &candidates,
                    max_needed,
                )?;
                if needed_shas.is_empty() {
                    return if truncated {
                        Err(anyhow!(
                            "Merge conflict on {:?} in {:?}: reverting the {MAX_CONFLICT_CANDIDATES} most recent downstream commits touching those files does not resolve it (older ones were not examined). Please revert manually.",
                            unmerged_files,
                            item.repo_path
                        ))
                    } else {
                        Err(anyhow!(
                            "Merge conflict on {:?} in {:?} could not be automatically resolved with downstream commits. Please revert manually.",
                            unmerged_files,
                            item.repo_path
                        ))
                    };
                }
                return Ok(SimulationOutcome::Conflict {
                    repo_path: item.repo_path.clone(),
                    branch: item.branch.clone(),
                    host: item.host.clone(),
                    project: item.project.clone(),
                    unmerged_files,
                    needed_shas,
                });
            }
        }
    }
    Ok(SimulationOutcome::Clean)
}

/// Removes self-canceling `(D, Revert(D))` pairs from `candidates` (downstream commits after the
/// commit being reverted, ordered oldest first): when both `D` and a later commit that is an
/// exact pure revert of `D` are in `candidates`, their net effect is nil, so neither needs to be
/// reverted.
///
/// Reverts of commits that are not themselves in `candidates` (e.g. `Revert(X)` where `X` landed
/// before the commit being reverted), and impure or conflict-resolved reverts, are genuine net
/// changes and are kept.
fn filter_self_canceling_reverts(repo: &GitRepo, candidates: &[String]) -> Result<Vec<String>> {
    let mut active: Vec<String> = Vec::new();
    for cand in candidates {
        let reverted = repo.commit_message(cand).ok().and_then(|m| extract_reverted_commit_sha(&m));
        if let Some(prior) = reverted
            && let Some(pos) = active.iter().position(|a| a.eq_ignore_ascii_case(&prior))
            && repo.is_pure_revert(cand, &active[pos])?
        {
            let prior = active.remove(pos);
            println!(
                "    ~ Ignoring self-canceling downstream pair {} and its revert {}",
                prior.get(..8).unwrap_or(&prior),
                cand.get(..8).unwrap_or(cand)
            );
            continue;
        }
        active.push(cand.clone());
    }
    Ok(active)
}

/// Reverts `commits` in order on top of `tree`. Returns the resulting tree, or `None` if any of
/// the reverts conflicts.
fn revert_all<'a>(
    repo: &GitRepo,
    tree: &str,
    commits: impl IntoIterator<Item = &'a str>,
) -> Result<Option<String>> {
    let mut tree = tree.to_string();
    for commit in commits {
        match repo.simulate_revert_merge_tree(commit, &tree)? {
            MergeTreeResult::Success { tree_sha } => tree = tree_sha,
            MergeTreeResult::Conflict { .. } => return Ok(None),
        }
    }
    Ok(Some(tree))
}

/// Determines a minimal set of `candidates` (ordered oldest first) whose reverts, applied newest
/// first on top of `tree`, allow `sha` to be reverted cleanly (assuming `sha` conflicts on
/// `tree`). The result is ordered newest first.
///
/// Candidates are reverted newest first until `sha` reverts cleanly, skipping any candidate
/// whose own revert conflicts. Every candidate that `sha` then turns out not to need is dropped,
/// stopping early once more than `max_needed` commits are proven needed (so the caller can still
/// check for already-reverted commits before enforcing `--max-discovered-cls`).
///
/// If no cleanly revertible subset is found, only the newest candidate whose own revert
/// conflicts is returned, so that a later discovery pass can resolve that conflict (and then
/// prune the remaining candidates again). If none conflicts, an empty vector is returned so the
/// caller fails cleanly instead of pulling in unrelated commits.
fn minimal_conflict_resolution(
    repo: &GitRepo,
    sha: &str,
    tree: &str,
    candidates: &[String],
    max_needed: usize,
) -> Result<Vec<String>> {
    // Reverted candidates, newest first, each with the tree it was reverted on.
    let mut applied: Vec<(&String, String)> = Vec::new();
    let mut first_conflict: Option<&String> = None;
    let mut current_tree = tree.to_string();
    let mut resolved = false;
    for cand in candidates.iter().rev() {
        let Some(next_tree) = revert_all(repo, &current_tree, [cand.as_str()])? else {
            first_conflict.get_or_insert(cand);
            continue;
        };
        applied.push((cand, std::mem::replace(&mut current_tree, next_tree)));
        if revert_all(repo, &current_tree, [sha])?.is_some() {
            resolved = true;
            break;
        }
    }
    if !resolved {
        return Ok(first_conflict.map(|cand| vec![cand.clone()]).unwrap_or_default());
    }

    // Drop every candidate that is not needed, oldest first. `tree_before` already has all newer
    // candidates reverted, so only the older candidates that were kept are replayed. Going
    // oldest first lets a chain of unrelated commits that build on each other be dropped in one
    // pass. The oldest applied commit is always needed because Phase 1 proved `sha` conflicted on
    // its `tree_before`.
    let mut iter = applied.iter().rev();
    let Some((oldest, _)) = iter.next() else {
        return Ok(Vec::new());
    };
    let mut kept: Vec<&String> = vec![*oldest]; // oldest first
    let mut replays = 0usize;
    for (cand, tree_before) in iter {
        if kept.len() > max_needed {
            break;
        }
        replays += kept.len() + 1;
        if replays > MAX_PRUNE_REPLAYS {
            return Err(anyhow!(
                "Resolving conflict required more than {MAX_PRUNE_REPLAYS} simulated reverts; please revert manually"
            ));
        }
        let rest = kept.iter().rev().map(|c| c.as_str()).chain([sha]);
        if revert_all(repo, tree_before, rest)?.is_none() {
            kept.push(*cand);
        }
    }
    Ok(kept.into_iter().rev().cloned().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::test_util::{commit_files, require_git};
    use crate::revert::test_util::{
        FUCHSIA_HOST, MockFetcher, TARGET_URL, change, commit_reviewed, compute_plan,
        init_checkout, options, plan_ids,
    };
    use assert_matches::assert_matches;

    #[fuchsia::test]
    fn test_simulate_plan_keys_by_branch() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        commit_files(&repo, &[("a.txt", "base\n")], "Initial");
        repo.run_git(&["branch", "releases/f30"]).unwrap();
        let main_change = commit_files(&repo, &[("a.txt", "main\n")], "Main change");
        let main_tip = main_change.clone();
        repo.run_git(&["checkout", "-q", "releases/f30"]).unwrap();
        let release_change = commit_files(&repo, &[("a.txt", "release\n")], "Release change");
        repo.run_git(&["checkout", "-q", "main"]).unwrap();

        let planned_revert = |sha: &str, branch: &str| PlannedRevert {
            original_change_id: format!("I_{branch}"),
            original_change_number: 0,
            submission_id: None,
            original_commit_sha: sha.to_string(),
            project: "fuchsia".into(),
            host: FUCHSIA_HOST.into(),
            repo_path: temp_dir.path().to_path_buf(),
            branch: branch.into(),
            subject: "Change".into(),
            raw_message: "Change".into(),
            original_depends_on: Vec::new(),
            atomic_partners: Vec::new(),
        };
        let planned = vec![
            planned_revert(&main_change, "main"),
            planned_revert(&release_change, "releases/f30"),
        ];
        let repos_map = HashMap::from([(temp_dir.path().to_path_buf(), repo)]);
        let mut base_tips = BaseTips::new();
        base_tips.insert((temp_dir.path().to_path_buf(), "main".into()), main_tip);
        base_tips
            .insert((temp_dir.path().to_path_buf(), "releases/f30".into()), release_change.clone());
        // Each branch is simulated on its own tip; sharing one simulated tree would conflict.
        assert_matches!(
            simulate_plan(&planned, &repos_map, &base_tips, usize::MAX).unwrap(),
            SimulationOutcome::Clean
        );
    }

    #[fuchsia::test]
    fn test_filter_self_canceling_reverts() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        commit_files(&repo, &[("a.txt", "0\n")], "Initial");
        let x = commit_files(&repo, &[("a.txt", "x\n")], "X");
        let _t = commit_files(&repo, &[("a.txt", "t\n")], "T");
        let e = commit_files(&repo, &[("a.txt", "e\n")], "E");
        let d = commit_files(&repo, &[("a.txt", "d\n")], "D");
        let rev_d = commit_files(
            &repo,
            &[("a.txt", "e\n")],
            &format!("Revert \"D\"\n\nThis reverts commit {d}."),
        );
        let rev_rev_d = commit_files(
            &repo,
            &[("a.txt", "d\n")],
            &format!(
                "Revert \"Revert \\\"D\\\"\"\n\nThis reverts commit {rev_d}.\n\n> This reverts commit {d}."
            ),
        );
        let rev_x = commit_files(
            &repo,
            &[("a.txt", "rx\n")],
            &format!("Revert \"X\"\n\nThis reverts commit {x}."),
        );

        // Case 3: (D, Revert(D)) both after the target cancel out.
        assert_eq!(
            filter_self_canceling_reverts(&repo, &[e.clone(), d.clone(), rev_d.clone()]).unwrap(),
            vec![e.clone()]
        );
        // A revert of a canceled revert is a genuine net change (it re-lands D).
        assert_eq!(
            filter_self_canceling_reverts(
                &repo,
                &[e.clone(), d.clone(), rev_d.clone(), rev_rev_d.clone()]
            )
            .unwrap(),
            vec![e.clone(), rev_rev_d.clone()]
        );
        // Case 2: Revert(X) of a commit X before the target is kept.
        assert_eq!(
            filter_self_canceling_reverts(&repo, &[e.clone(), rev_x.clone()]).unwrap(),
            vec![e.clone(), rev_x.clone()]
        );
        // A revert whose reverted commit is not among the candidates is kept.
        assert_eq!(
            filter_self_canceling_reverts(&repo, std::slice::from_ref(&rev_d)).unwrap(),
            vec![rev_d.clone()]
        );
        // An impure revert (e.g. leaves different content) does not cancel out and both commits
        // are kept.
        let d2 = commit_files(&repo, &[("a.txt", "d2\n")], "D2");
        let impure_rev_d2 = commit_files(
            &repo,
            &[("a.txt", "impure\n")],
            &format!("Revert \"D2\"\n\nThis reverts commit {d2}."),
        );
        assert_eq!(
            filter_self_canceling_reverts(&repo, &[e.clone(), d2.clone(), impure_rev_d2.clone()])
                .unwrap(),
            vec![e, d2, impure_rev_d2]
        );
    }

    #[fuchsia::test]
    fn test_impure_downstream_revert_pair_is_not_ignored() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        commit_files(&repo, &[("a.txt", "l1\nl2\nl3\n")], "Initial");
        let t_msg = "[core] Target\n\nChange-Id: I_t";
        let t_sha = commit_files(&repo, &[("a.txt", "l1\nX\nl3\n")], t_msg);
        let (d_sha, d_msg) =
            commit_reviewed(&repo, "l1\nY\nl3\n", "[core] D\n\nChange-Id: I_d", 302);
        // Impure revert: claims to revert D, but writes Z instead of restoring X.
        let (rev_d_sha, rev_d_msg) = commit_reviewed(
            &repo,
            "l1\nZ\nl3\n",
            &format!("Revert \"[core] D\"\n\nThis reverts commit {d_sha}.\n\nChange-Id: I_revd"),
            303,
        );

        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 123456, "I_t", &t_sha, t_msg, "st"));
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 302, "I_d", &d_sha, &d_msg, "s302"));
        fetcher.add_change(
            FUCHSIA_HOST,
            change("fuchsia", 303, "I_revd", &rev_d_sha, &rev_d_msg, "s303"),
        );

        let plan = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap();
        let order: Vec<&str> = plan.reverts.iter().map(|p| p.original_change_id.as_str()).collect();
        assert_eq!(order, vec!["I_revd", "I_d", "I_t"]);
    }

    /// Case 3 (`T -> E -> D -> Revert(D)`): the self-canceling `(D, Revert(D))` pair after the
    /// target is ignored, so only `E` and `T` are reverted (never `Revert(D)`).
    #[fuchsia::test]
    fn test_self_canceling_downstream_revert_pair_is_not_reverted() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        commit_files(&repo, &[("a.txt", "l1\nl2\nl3\nl4\nl5\nl6\nl7\n")], "Initial");
        let t_msg = "[core] Target\n\nChange-Id: I_t";
        let t_sha = commit_files(&repo, &[("a.txt", "l1\nX\nl3\nl4\nl5\nl6\nl7\n")], t_msg);
        let (e_sha, e_msg) = commit_reviewed(
            &repo,
            "l1\nY\nl3\nl4\nl5\nl6\nl7\n",
            "[core] E\n\nChange-Id: I_e",
            301,
        );
        let (d_sha, d_msg) =
            commit_reviewed(&repo, "l1\nY\nl3\nl4\nl5\nD\nl7\n", "[core] D\n\nChange-Id: I_d", 302);
        let (rev_d_sha, rev_d_msg) = commit_reviewed(
            &repo,
            "l1\nY\nl3\nl4\nl5\nl6\nl7\n",
            &format!("Revert \"[core] D\"\n\nThis reverts commit {d_sha}.\n\nChange-Id: I_revd"),
            303,
        );

        let d = change("fuchsia", 302, "I_d", &d_sha, &d_msg, "s302");
        let mut rev_d = change("fuchsia", 303, "I_revd", &rev_d_sha, &rev_d_msg, "s303");
        rev_d.revert_of = Some(302);
        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 123456, "I_t", &t_sha, t_msg, "st"));
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 301, "I_e", &e_sha, &e_msg, "s301"));
        fetcher.add_change(FUCHSIA_HOST, d);
        fetcher.add_change(FUCHSIA_HOST, rev_d.clone());
        fetcher.searchable.insert(FUCHSIA_HOST.into(), vec![rev_d]);

        let plan = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap();
        let order: Vec<&str> = plan.reverts.iter().map(|p| p.original_change_id.as_str()).collect();
        assert_eq!(order, vec!["I_e", "I_t"]);
        assert_eq!(plan_ids(&plan), vec![vec!["I_e".to_string()], vec!["I_t".to_string()]]);
    }

    /// Case 2 (`X -> T -> Revert(X)`): `Revert(X)` is a genuine net change after the target, so
    /// when it conflicts with reverting `T` it is included in the plan (reverted first).
    #[fuchsia::test]
    fn test_revert_of_pre_target_commit_is_not_skipped() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        commit_files(&repo, &[("a.txt", "l1\nl2\nl3\nl4\nl5\n")], "Initial");
        let (x_sha, x_msg) =
            commit_reviewed(&repo, "l1\nl2\nx3\nl4\nl5\n", "[core] X\n\nChange-Id: I_x", 401);
        let t_msg = "[core] Target\n\nChange-Id: I_t";
        let t_sha = commit_files(&repo, &[("a.txt", "l1\nt2\nx3\nl4\nl5\n")], t_msg);
        let (rev_x_sha, rev_x_msg) = commit_reviewed(
            &repo,
            "l1\nt2\nl3\nl4\nl5\n",
            &format!("Revert \"[core] X\"\n\nThis reverts commit {x_sha}.\n\nChange-Id: I_revx"),
            402,
        );

        let mut rev_x = change("fuchsia", 402, "I_revx", &rev_x_sha, &rev_x_msg, "s402");
        rev_x.revert_of = Some(401);
        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 401, "I_x", &x_sha, &x_msg, "s401"));
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 123456, "I_t", &t_sha, t_msg, "st"));
        fetcher.add_change(FUCHSIA_HOST, rev_x.clone());
        fetcher.searchable.insert(FUCHSIA_HOST.into(), vec![rev_x]);

        let plan = compute_plan(&fetcher, &options(temp_dir.path(), TARGET_URL, false)).unwrap();
        let order: Vec<&str> = plan.reverts.iter().map(|p| p.original_change_id.as_str()).collect();
        assert_eq!(order, vec!["I_revx", "I_t"]);
        assert_eq!(plan_ids(&plan), vec![vec!["I_revx".to_string()], vec!["I_t".to_string()]]);
    }

    /// Returns the content of a 12-line file with the given lines (1-based) replaced.
    fn twelve_lines(replacements: &[(usize, &str)]) -> String {
        (1..=12)
            .map(|i| {
                let line = replacements
                    .iter()
                    .find(|(n, _)| *n == i)
                    .map_or_else(|| format!("l{i}"), |(_, s)| s.to_string());
                format!("{line}\n")
            })
            .collect()
    }

    #[fuchsia::test]
    fn test_conflict_discovery_ignores_unrelated_changes_to_same_file() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        commit_files(&repo, &[("a.txt", twelve_lines(&[]).as_str())], "Initial");
        let t_msg = "[core] Target\n\nChange-Id: I_t";
        let t_sha = commit_files(&repo, &[("a.txt", twelve_lines(&[(2, "X")]).as_str())], t_msg);
        let (c1_sha, c1_msg) =
            commit_reviewed(&repo, &twelve_lines(&[(2, "Y")]), "[core] C1\n\nChange-Id: I_c1", 301);
        // Unrelated later changes to other lines of the same file, including a chain.
        let c2 =
            commit_files(&repo, &[("a.txt", twelve_lines(&[(2, "Y"), (7, "U")]).as_str())], "C2");
        let c3 =
            commit_files(&repo, &[("a.txt", twelve_lines(&[(2, "Y"), (7, "V")]).as_str())], "C3");
        let c4 = commit_files(
            &repo,
            &[("a.txt", twelve_lines(&[(2, "Y"), (7, "V"), (11, "W")]).as_str())],
            "C4",
        );

        let candidates = vec![c1_sha.clone(), c2, c3, c4];
        assert_eq!(
            minimal_conflict_resolution(&repo, &t_sha, "HEAD", &candidates, usize::MAX).unwrap(),
            vec![c1_sha.clone()]
        );

        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 123456, "I_t", &t_sha, t_msg, "st"));
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 301, "I_c1", &c1_sha, &c1_msg, "s301"));
        let mut opts = options(temp_dir.path(), TARGET_URL, false);
        opts.max_discovered_cls = 1;
        let plan = compute_plan(&fetcher, &opts).unwrap();
        let order: Vec<&str> = plan.reverts.iter().map(|p| p.original_change_id.as_str()).collect();
        assert_eq!(order, vec!["I_c1", "I_t"]);
    }

    #[fuchsia::test]
    fn test_minimal_conflict_resolution_skips_conflicting_candidates() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        commit_files(&repo, &[("a.txt", twelve_lines(&[]).as_str()), ("b.txt", "b\n")], "Initial");
        let t = commit_files(&repo, &[("a.txt", twelve_lines(&[(2, "X")]).as_str())], "T");
        let c1 = commit_files(&repo, &[("a.txt", twelve_lines(&[(2, "Y")]).as_str())], "C1");
        // `K` touches the conflicting file but is unrelated, and its own revert conflicts.
        let k = commit_files(
            &repo,
            &[("a.txt", twelve_lines(&[(2, "Y"), (11, "K")]).as_str()), ("b.txt", "b1\n")],
            "K",
        );
        commit_files(&repo, &[("b.txt", "b2\n")], "K1");

        assert_eq!(
            minimal_conflict_resolution(&repo, &t, "HEAD", &[c1.clone(), k], usize::MAX).unwrap(),
            vec![c1]
        );
    }

    #[fuchsia::test]
    fn test_minimal_conflict_resolution_falls_back_to_first_conflict() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        commit_files(&repo, &[("a.txt", twelve_lines(&[]).as_str()), ("b.txt", "b\n")], "Initial");
        let t = commit_files(&repo, &[("a.txt", twelve_lines(&[(2, "X")]).as_str())], "T");
        let c1 = commit_files(
            &repo,
            &[("a.txt", twelve_lines(&[(2, "Y")]).as_str()), ("b.txt", "b1\n")],
            "C1",
        );
        commit_files(&repo, &[("b.txt", "b2\n")], "Z");
        let u =
            commit_files(&repo, &[("a.txt", twelve_lines(&[(2, "Y"), (11, "U")]).as_str())], "U");

        // `C1` is needed but its own revert conflicts: return only `C1`, not the unrelated `U`.
        assert_eq!(
            minimal_conflict_resolution(&repo, &t, "HEAD", &[c1.clone(), u.clone()], usize::MAX)
                .unwrap(),
            vec![c1]
        );
        // No candidate conflicts and none resolves the conflict: return empty (do not pull in
        // unrelated candidates).
        assert_eq!(
            minimal_conflict_resolution(&repo, &t, "HEAD", std::slice::from_ref(&u), usize::MAX)
                .unwrap(),
            Vec::<String>::new()
        );
    }

    #[fuchsia::test]
    fn test_minimal_conflict_resolution_stops_once_budget_is_exceeded() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        commit_files(&repo, &[("a.txt", twelve_lines(&[]).as_str())], "Initial");
        let t = commit_files(&repo, &[("a.txt", twelve_lines(&[(2, "T")]).as_str())], "T");
        let mut commits = Vec::new();
        for i in 1..=25 {
            let v = format!("C{i}");
            let sha = commit_files(
                &repo,
                &[("a.txt", twelve_lines(&[(2, &v)]).as_str())],
                &format!("C{i}"),
            );
            commits.push(sha);
        }

        // Budget of 3 stops once 4 commits (max_needed + 1) are proven needed.
        assert_eq!(
            minimal_conflict_resolution(&repo, &t, "HEAD", &commits, 3).unwrap(),
            vec![commits[3].clone(), commits[2].clone(), commits[1].clone(), commits[0].clone()]
        );

        // Unbounded budget hits MAX_PRUNE_REPLAYS rather than performing quadratic replays.
        let err = minimal_conflict_resolution(&repo, &t, "HEAD", &commits, usize::MAX).unwrap_err();
        assert!(format!("{err:#}").contains("simulated reverts"), "{err:#}");
    }

    #[fuchsia::test]
    fn test_conflict_candidates_are_capped_to_most_recent() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        commit_files(&repo, &[("a.txt", twelve_lines(&[]).as_str())], "Initial");
        let t = commit_files(&repo, &[("a.txt", twelve_lines(&[(2, "X")]).as_str())], "T");
        let c1 = commit_files(&repo, &[("a.txt", twelve_lines(&[(2, "Y")]).as_str())], "C1");
        for i in 1..MAX_CONFLICT_CANDIDATES {
            let v = format!("U{i}");
            commit_files(
                &repo,
                &[("a.txt", twelve_lines(&[(2, "Y"), (11, &v)]).as_str())],
                &format!("U{i}"),
            );
        }

        let planned = vec![PlannedRevert {
            original_change_id: "I_t".into(),
            original_change_number: 123456,
            submission_id: None,
            original_commit_sha: t,
            project: "fuchsia".into(),
            host: FUCHSIA_HOST.into(),
            repo_path: temp_dir.path().to_path_buf(),
            branch: "main".into(),
            subject: "T".into(),
            raw_message: "T".into(),
            original_depends_on: Vec::new(),
            atomic_partners: Vec::new(),
        }];
        let head = repo.run_git(&["rev-parse", "HEAD"]).unwrap().trim().to_string();
        let mut base_tips =
            BaseTips::from([((temp_dir.path().to_path_buf(), "main".into()), head)]);
        let repos_map = HashMap::from([(temp_dir.path().to_path_buf(), repo)]);

        // With `C1` + `MAX_CONFLICT_CANDIDATES - 1` unrelated edits, `C1` is still within the
        // window and is identified cleanly.
        assert_matches!(
            simulate_plan(&planned, &repos_map, &base_tips, 3).unwrap(),
            SimulationOutcome::Conflict { needed_shas, .. } if needed_shas == vec![c1]
        );

        // One more unrelated edit pushes `C1` outside the `MAX_CONFLICT_CANDIDATES` window.
        let repo = &repos_map[temp_dir.path()];
        let tip = commit_files(
            repo,
            &[("a.txt", twelve_lines(&[(2, "Y"), (11, "U_overflow")]).as_str())],
            "U_overflow",
        );
        base_tips.insert((temp_dir.path().to_path_buf(), "main".into()), tip);
        let err = simulate_plan(&planned, &repos_map, &base_tips, 3).unwrap_err();
        assert!(format!("{err:#}").contains("most recent downstream commits"), "{err:#}");
    }
}
