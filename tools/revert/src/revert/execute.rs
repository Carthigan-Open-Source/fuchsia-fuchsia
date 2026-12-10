// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Multi-wave revert plan execution against the Gerrit REST API (creating reverts, linking atomic
//! cross-repo partners, setting reviewers/labels, and polling for merges between waves).

use anyhow::{Context, Result, anyhow};
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use super::{
    AUTO_SUBMIT_LABEL, RUBBER_STAMPER_REVIEWER, RevertOptions, RevertPlan, STATUS_MERGED,
    change_ref, guards,
};
use crate::gerrit::{ChangeDetail, GerritFetcher};
use crate::graph::{DependsOnKey, PlannedRevert, RevertWave, SubmissionCluster};

/// Interval between polls while waiting for a wave of revert CLs to merge.
const WAVE_POLL_INTERVAL_SECS: u64 = 15;
/// Maximum number of polls while waiting for a wave of revert CLs to merge.
const MAX_WAVE_POLLS: usize = 120;
/// Number of consecutive transient polling errors tolerated before aborting.
const MAX_CONSECUTIVE_POLL_ERRORS: usize = 3;
const STATUS_ABANDONED: &str = "ABANDONED";

/// (`Depends-on` key, branch) of a reverted change -> `Depends-on` footer value naming its
/// revert CL. The branch is part of the key because a cherry-pick to another branch shares
/// the Change-Id of the change it copies.
type RevertFooters = HashMap<(DependsOnKey, String), String>;

/// A revert CL created in the current wave.
#[derive(Debug)]
struct WaveRevert<'a> {
    host: &'a str,
    revert: ChangeDetail,
    /// The planned change it reverts, if it was created via `revert`. Reverts created via
    /// `revert_submission` are never linked to other reverts.
    original: Option<&'a PlannedRevert>,
    /// `Depends-on` footers its commit message was created with.
    depends_on: Vec<String>,
}

/// Returns the Gerrit identifier used to address `planned` (change number preferred).
fn planned_change_ref(planned: &PlannedRevert) -> String {
    if planned.original_change_number != 0 {
        planned.original_change_number.to_string()
    } else {
        planned.original_change_id.clone()
    }
}

/// Logs a newly created revert CL and appends its Gerrit URL to `created_cls`.
fn record_created_revert(
    host: &str,
    fallback_project: &str,
    revert: &ChangeDetail,
    created_cls: &mut Vec<String>,
) {
    let project = if !revert.project.is_empty() { &revert.project } else { fallback_project };
    let cl_url = if revert.number != 0 {
        format!("https://{host}/c/{project}/+/{}", revert.number)
    } else {
        format!("https://{host}/q/{}", revert.change_id)
    };
    println!("    + Created Revert CL: {} ({})", cl_url, revert.subject);
    created_cls.push(cl_url);
}

/// Returns the `Depends-on` footer value naming the revert of each atomic partner of
/// `original`, or `None` for a partner whose revert has not been created. Partners are
/// looked up on the branch of `original`.
fn partner_revert_footers(
    original: &PlannedRevert,
    created: &RevertFooters,
) -> Vec<Option<String>> {
    original
        .atomic_partners
        .iter()
        .map(|partner| created.get(&(partner.clone(), original.branch.clone())).cloned())
        .collect()
}

/// Returns true if `cluster` should be reverted via `revert_submission` (it contains several
/// changes, or its submission spans several clusters) rather than a single `revert`.
pub(super) fn uses_revert_submission(
    cluster: &SubmissionCluster,
    submission_cluster_counts: &HashMap<(String, String), usize>,
) -> bool {
    cluster.changes.len() > 1
        || cluster.submission_id.as_ref().is_some_and(|sid| {
            submission_cluster_counts
                .get(&(cluster.host.clone(), sid.clone()))
                .copied()
                .unwrap_or(0)
                > 1
        })
}

/// Counts the clusters belonging to each (host, submission_id) across all waves.
pub(super) fn count_submission_clusters(waves: &[RevertWave]) -> HashMap<(String, String), usize> {
    let mut counts = HashMap::new();
    for cluster in waves.iter().flat_map(|w| &w.clusters) {
        if let Some(sid) = &cluster.submission_id {
            *counts.entry((cluster.host.clone(), sid.clone())).or_insert(0) += 1;
        }
    }
    counts
}

#[derive(Debug)]
pub struct RevertExecutor<'a, F: GerritFetcher> {
    fetcher: &'a F,
    poll_interval: Duration,
}

impl<'a, F: GerritFetcher> RevertExecutor<'a, F> {
    pub fn new(fetcher: &'a F) -> Self {
        Self { fetcher, poll_interval: Duration::from_secs(WAVE_POLL_INTERVAL_SECS) }
    }

    #[cfg(test)]
    pub(super) fn with_poll_interval(mut self, poll_interval: Duration) -> Self {
        self.poll_interval = poll_interval;
        self
    }

    pub fn execute(&self, plan: &RevertPlan, opts: &RevertOptions) -> Result<()> {
        if opts.whole_stack && opts.no_whole_stack {
            return Err(anyhow!("Cannot specify both --whole-stack and --no-whole-stack"));
        }
        guards::check_upload(plan, opts)?;

        if plan.waves.is_empty() {
            println!("==> No reverts to execute.");
            return Ok(());
        }

        let mut created_cls: Vec<String> = Vec::new();
        if let Err(e) = self.execute_waves(plan, opts, &mut created_cls) {
            if !created_cls.is_empty() {
                eprintln!(
                    "\n==> Revert execution failed after creating {} revert CL(s):",
                    created_cls.len()
                );
                for cl in &created_cls {
                    eprintln!("  - {cl}");
                }
                eprintln!("Please inspect these CLs and submit or abandon them as appropriate.");
            }
            return Err(e);
        }

        println!("\n========================================================");
        println!("               REVERT ORCHESTRATION COMPLETE            ");
        println!("========================================================");
        println!("Generated {} Revert CL(s):", created_cls.len());
        for cl in &created_cls {
            println!("  - {cl}");
        }
        if !opts.auto_submit {
            println!(
                "\nNote: {AUTO_SUBMIT_LABEL} was not set. Ensure Rubber Stamper approves, then click Submit or pass --auto-submit."
            );
        }
        println!("========================================================\n");

        Ok(())
    }

    fn execute_waves(
        &self,
        plan: &RevertPlan,
        opts: &RevertOptions,
        created_cls: &mut Vec<String>,
    ) -> Result<()> {
        let total_waves = plan.waves.len();
        println!(
            "\n==> Beginning API execution of Revert Plan ({} wave(s), {} change(s) total)...",
            total_waves,
            plan.reverts.len()
        );

        let submission_cluster_counts = count_submission_clusters(&plan.waves);
        let mut revert_footers = RevertFooters::new();
        let mut reverted_submissions: HashSet<(String, String)> = HashSet::new();

        for (w_idx, wave) in plan.waves.iter().enumerate() {
            println!("\n========================================================");
            println!(
                "  Executing Wave {}/{} ({} cluster(s))",
                w_idx + 1,
                total_waves,
                wave.clusters.len()
            );
            println!("========================================================");

            // 1. Create every revert CL of the wave. Reviews are requested (step 3) only once all
            //    of them exist and atomic partners are linked (step 2): a revert must never be
            //    approved or submitted without its partner.
            let mut wave_reverts: Vec<WaveRevert<'_>> = Vec::new();
            for cluster in &wave.clusters {
                if let Some(sid) = &cluster.submission_id
                    && reverted_submissions.contains(&(cluster.host.clone(), sid.clone()))
                {
                    println!(
                        "--> Skipping project '{}': submission {} was already reverted via revert_submission.",
                        cluster.project, sid
                    );
                    continue;
                }
                println!(
                    "--> Dispatching revert for project '{}' on {} (submission: {:?}, {} change(s))...",
                    cluster.project,
                    cluster.host,
                    cluster.submission_id,
                    cluster.changes.len()
                );

                let host = cluster.host.as_str();
                if uses_revert_submission(cluster, &submission_cluster_counts) {
                    let reverts =
                        self.revert_submission_cluster(cluster, wave, plan, created_cls)?;
                    if let Some(sid) = &cluster.submission_id {
                        reverted_submissions.insert((cluster.host.clone(), sid.clone()));
                    }
                    wave_reverts.extend(reverts.into_iter().map(|revert| WaveRevert {
                        host,
                        revert,
                        original: None,
                        depends_on: Vec::new(),
                    }));
                } else {
                    let wave_revert =
                        self.revert_single_cluster(cluster, plan, &revert_footers, created_cls)?;
                    let original = &cluster.changes[0];
                    if !wave_revert.revert.change_id.is_empty() {
                        let key = original.depends_on_key();
                        let footer = format!("{}:{}", key.0, wave_revert.revert.change_id);
                        revert_footers.insert((key, original.branch.clone()), footer);
                    }
                    wave_reverts.push(wave_revert);
                }
            }

            // 2. Link the reverts of atomic partners with mutual `Depends-on` footers.
            self.link_atomic_partners(&wave_reverts, plan, &revert_footers)?;

            // 3. Request reviews (and auto-submit) on the final patch sets.
            let wave_change_refs = self.request_reviews(&wave_reverts, opts);

            // 4. Wait for the wave to merge before starting the next one.
            if w_idx + 1 < total_waves {
                println!(
                    "\n==> Wave {}/{} dispatched. Waiting for CLs to merge into ToT before starting Wave {}...",
                    w_idx + 1,
                    total_waves,
                    w_idx + 2
                );
                if !opts.auto_submit {
                    println!(
                        "    Note: {AUTO_SUBMIT_LABEL} was not set. Submit the CL(s) in this wave manually to proceed (or pass --auto-submit)."
                    );
                }
                self.wait_for_wave_to_merge(&wave_change_refs)?;
            }
        }
        Ok(())
    }

    /// Reverts a single-change cluster via Gerrit's `/revert` endpoint.
    fn revert_single_cluster<'p>(
        &self,
        cluster: &'p SubmissionCluster,
        plan: &RevertPlan,
        created: &RevertFooters,
        created_cls: &mut Vec<String>,
    ) -> Result<WaveRevert<'p>> {
        let original = &cluster.changes[0];
        let original_ref = planned_change_ref(original);
        // Partners created later in this wave are linked by `link_atomic_partners`.
        let depends_on: Vec<String> =
            partner_revert_footers(original, created).into_iter().flatten().collect();
        let message = original.revert_message(&plan.reason, &depends_on, None);
        let revert = self
            .fetcher
            .revert_single(&cluster.host, &original_ref, Some(&message), Some(&plan.topic))
            .with_context(|| {
                format!("Failed to revert change {original_ref} on {}", cluster.host)
            })?;
        record_created_revert(&cluster.host, &cluster.project, &revert, created_cls);
        Ok(WaveRevert { host: &cluster.host, revert, original: Some(original), depends_on })
    }

    /// Reverts a multi-change or multi-cluster submission via Gerrit's `/revert_submission`
    /// endpoint and verifies that Gerrit created one revert per planned change.
    fn revert_submission_cluster(
        &self,
        cluster: &SubmissionCluster,
        wave: &RevertWave,
        plan: &RevertPlan,
        created_cls: &mut Vec<String>,
    ) -> Result<Vec<ChangeDetail>> {
        // All clusters of a submission share a wave.
        let members: Vec<&PlannedRevert> = wave
            .clusters
            .iter()
            .filter(|c| c.host == cluster.host && c.submission_id == cluster.submission_id)
            .flat_map(|c| &c.changes)
            .collect();
        // Reverts created via `revert_submission` cannot be linked to the reverts of atomic
        // partners. The planner never clusters such changes (`split_unrevertible_submissions`).
        if members.iter().any(|p| !p.atomic_partners.is_empty()) {
            return Err(anyhow!(
                "Submission {:?} on {} contains changes with atomic partners and cannot be reverted via revert_submission",
                cluster.submission_id,
                cluster.host
            ));
        }
        let original_ref = planned_change_ref(&cluster.changes[0]);
        let reverts = self
            .fetcher
            .revert_submission(&cluster.host, &original_ref, Some(&plan.reason), Some(&plan.topic))
            .with_context(|| {
                format!("Failed to revert submission for change {original_ref} on {}", cluster.host)
            })?;
        // Record every created CL before validating, so that all of them are reported on failure.
        for revert in &reverts {
            record_created_revert(&cluster.host, &cluster.project, revert, created_cls);
        }
        // Gerrit creates one revert for every change of the submission, planned or not.
        if reverts.len() != members.len() {
            return Err(anyhow!(
                "revert_submission for change {original_ref} on {} created {} revert CL(s) for a submission with {} planned change(s)",
                cluster.host,
                reverts.len(),
                members.len()
            ));
        }
        Ok(reverts)
    }

    /// Updates the commit message of any revert CL in `wave_reverts` whose atomic partners were
    /// created after it, so every atomic pair carries mutual `Depends-on` footers.
    fn link_atomic_partners(
        &self,
        wave_reverts: &[WaveRevert<'_>],
        plan: &RevertPlan,
        created: &RevertFooters,
    ) -> Result<()> {
        for wave_revert in wave_reverts {
            let Some(original) = wave_revert.original.filter(|o| !o.atomic_partners.is_empty())
            else {
                continue;
            };
            let rev_ref = change_ref(&wave_revert.revert);
            // Atomic partners share a wave, so all of their reverts exist by now.
            let depends_on: Vec<String> = partner_revert_footers(original, created)
                .into_iter()
                .collect::<Option<_>>()
                .ok_or_else(|| {
                    anyhow!(
                        "Revert CL {rev_ref} on {} has an atomic partner (on branch '{}') whose revert was not created; cannot link them with Depends-on footers",
                        wave_revert.host,
                        original.branch
                    )
                })?;
            if depends_on == wave_revert.depends_on {
                continue;
            }
            if wave_revert.revert.change_id.is_empty() {
                return Err(anyhow!(
                    "Revert CL {rev_ref} on {} has an empty Change-Id; cannot add Depends-on footers",
                    wave_revert.host
                ));
            }
            let message = original.revert_message(
                &plan.reason,
                &depends_on,
                Some(&wave_revert.revert.change_id),
            );
            self.fetcher.set_commit_message(wave_revert.host, &rev_ref, &message).with_context(
                || {
                    format!(
                        "Failed to add Depends-on footers to revert CL {rev_ref} on {}",
                        wave_revert.host
                    )
                },
            )?;
            println!("      [+] Linked revert CL {rev_ref} to: {}", depends_on.join(", "));
        }
        Ok(())
    }

    /// Adds Rubber Stamper (and optionally `Fuchsia-Auto-Submit +1`) to every pollable revert CL
    /// in `wave_reverts` and returns their `(host, change_number)` pairs for merge polling.
    fn request_reviews(
        &self,
        wave_reverts: &[WaveRevert<'_>],
        opts: &RevertOptions,
    ) -> Vec<(String, String)> {
        let mut wave_change_refs = Vec::new();
        for wave_revert in wave_reverts {
            if wave_revert.revert.number == 0 {
                eprintln!(
                    "    Warning: Gerrit did not return a change number for revert {}; skipping reviewer assignment and merge polling.",
                    wave_revert.revert.change_id
                );
                continue;
            }
            let rev_ref = wave_revert.revert.number.to_string();
            wave_change_refs.push((wave_revert.host.to_string(), rev_ref.clone()));

            let mut labels = HashMap::new();
            if opts.auto_submit {
                labels.insert(AUTO_SUBMIT_LABEL.to_string(), 1);
            }
            match self.fetcher.post_review(
                wave_revert.host,
                &rev_ref,
                &[RUBBER_STAMPER_REVIEWER],
                &labels,
            ) {
                Err(e) => eprintln!(
                    "    Warning: Failed to set Rubber Stamper / labels on CL {}: {:#}",
                    wave_revert.revert.number, e
                ),
                Ok(()) if opts.auto_submit => {
                    println!(
                        "      [+] Added Rubber Stamper reviewer and {AUTO_SUBMIT_LABEL} +1 on CL {rev_ref}"
                    )
                }
                Ok(()) => println!("      [+] Added Rubber Stamper reviewer on CL {rev_ref}"),
            }
        }
        wave_change_refs
    }

    fn wait_for_wave_to_merge(&self, change_refs: &[(String, String)]) -> Result<()> {
        if change_refs.is_empty() {
            return Err(anyhow!(
                "No pollable revert CLs were created in this wave; refusing to start the next wave."
            ));
        }

        let mut consecutive_errors = 0usize;
        'poll: for poll_count in 1..=MAX_WAVE_POLLS {
            std::thread::sleep(self.poll_interval);

            let mut all_merged = true;
            for (host, change_id) in change_refs {
                let detail = match self.fetcher.fetch_change_detail(host, change_id) {
                    Ok(detail) => detail,
                    Err(e) => {
                        consecutive_errors += 1;
                        if consecutive_errors > MAX_CONSECUTIVE_POLL_ERRORS {
                            return Err(e.context(format!(
                                "Failed to poll change {change_id} on {host} ({consecutive_errors} consecutive errors)"
                            )));
                        }
                        eprintln!(
                            "    Warning: Transient error polling change {change_id} on {host} ({consecutive_errors}/{MAX_CONSECUTIVE_POLL_ERRORS} tolerated): {e:#}"
                        );
                        continue 'poll;
                    }
                };
                if detail.status == STATUS_ABANDONED {
                    return Err(anyhow!("Revert CL {} on {} was ABANDONED.", change_id, host));
                }
                if detail.status != STATUS_MERGED {
                    all_merged = false;
                }
            }
            consecutive_errors = 0;

            if all_merged {
                println!("==> All CLs in wave have successfully merged into ToT!");
                return Ok(());
            }

            if poll_count % 4 == 0 {
                println!(
                    "    ... still waiting for wave CLs to merge ({}/{} polls)...",
                    poll_count, MAX_WAVE_POLLS
                );
            }
        }

        Err(anyhow!(
            "Timed out waiting for wave CLs to merge after {} polls ({}s interval).",
            MAX_WAVE_POLLS,
            self.poll_interval.as_secs()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::test_util::{commit_files, require_git};
    use crate::revert::test_util::{
        Call, FUCHSIA_HOST, INTERNAL_HOST, MockFetcher, Poll, TARGET_URL, atomic_pair_setup,
        change, commit_reviewed, compute_plan, init_checkout, options, plan_ids, planned_revert,
        reverse_dependency_setup, revert_change, separate_submission_stack_setup,
    };
    use crate::revert::{PlanGuards, RevertEngine};
    use std::collections::VecDeque;
    use std::path::{Path, PathBuf};

    #[fuchsia::test]
    fn test_multi_change_submission_uses_revert_submission() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        let base_msg = "Base\n\nChange-Id: I_base";
        let top_msg = "Top\n\nChange-Id: I_top";
        let base_sha = commit_files(&repo, &[("base.txt", "base\n")], base_msg);
        let top_sha = commit_files(&repo, &[("top.txt", "top\n")], top_msg);

        let base = change("fuchsia", 100, "I_base", &base_sha, base_msg, "sub");
        let top = change("fuchsia", 101, "I_top", &top_sha, top_msg, "sub");
        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, base.clone());
        fetcher.add_change(FUCHSIA_HOST, top.clone());
        fetcher
            .submitted_together
            .insert((FUCHSIA_HOST.into(), "100".into()), vec![top.clone(), base.clone()]);

        let url = "https://fuchsia-review.googlesource.com/c/fuchsia/+/100";
        let engine = RevertEngine::with_fetcher(fetcher);
        engine.run(options(temp_dir.path(), url, true)).unwrap();

        assert!(engine.fetcher.revert_single_calls.lock().unwrap().is_empty());
        let calls = engine.fetcher.revert_submission_calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, FUCHSIA_HOST);
        assert!(calls[0].2.starts_with("Reason for revert: Flaky tests"), "{}", calls[0].2);
        assert!(calls[0].3.starts_with("revert-100-"), "{}", calls[0].3);
        assert_eq!(engine.fetcher.post_review_calls.lock().unwrap().len(), 2);
        assert_eq!(
            *engine.fetcher.call_log.lock().unwrap(),
            vec![Call::Create, Call::PostReview, Call::PostReview]
        );
    }

    #[fuchsia::test]
    fn test_related_stack_descendants_blocks_upload_until_whole_stack_or_no_whole_stack() {
        require_git!();
        let (temp_dir, fetcher) = separate_submission_stack_setup();
        let opts = options(temp_dir.path(), TARGET_URL, true);
        let plan = compute_plan(&fetcher, &opts).unwrap();

        // Only the target CL is in the minimal plan; the two child CLs are reported as excluded
        // related stack changes (while the parent below `I_t` is ignored).
        assert_eq!(plan_ids(&plan), vec![vec!["I_t".to_string()]]);
        let excluded_urls: Vec<String> =
            plan.excluded_related_changes.iter().map(|r| r.gerrit_url()).collect();
        assert_eq!(
            excluded_urls,
            vec![
                "https://fuchsia-review.googlesource.com/c/fuchsia/+/123458".to_string(),
                "https://fuchsia-review.googlesource.com/c/fuchsia/+/123457".to_string(),
            ]
        );

        // Uploading without --whole-stack or --no-whole-stack is rejected before any API call.
        let err = RevertExecutor::new(&fetcher).execute(&plan, &opts).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("Refusing to upload"), "{msg}");
        assert!(
            msg.contains("https://fuchsia-review.googlesource.com/c/fuchsia/+/123457"),
            "{msg}"
        );
        assert!(msg.contains("Child CL 1"), "{msg}");
        assert!(msg.contains("--whole-stack"), "{msg}");
        assert!(msg.contains("--no-whole-stack"), "{msg}");
        assert!(fetcher.revert_single_calls.lock().unwrap().is_empty());

        // Passing --no-whole-stack allows uploading only the minimal plan (`I_t`).
        let mut no_stack_opts = opts;
        no_stack_opts.no_whole_stack = true;
        RevertExecutor::new(&fetcher).execute(&plan, &no_stack_opts).unwrap();
        let calls = fetcher.revert_single_calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1, "123456");
    }

    #[fuchsia::test]
    fn test_multi_wave_execution_tolerates_transient_poll_errors() {
        require_git!();
        let (temp_dir, fetcher) = reverse_dependency_setup();
        *fetcher.polls.lock().unwrap() =
            VecDeque::from(vec![Poll::Error; MAX_CONSECUTIVE_POLL_ERRORS]);
        let opts = options(temp_dir.path(), TARGET_URL, true);
        let plan = compute_plan(&fetcher, &opts).unwrap();

        RevertExecutor::new(&fetcher)
            .with_poll_interval(Duration::ZERO)
            .execute(&plan, &opts)
            .unwrap();
        let calls = fetcher.revert_single_calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!((calls[0].0.as_str(), calls[0].1.as_str()), (INTERNAL_HOST, "401"));
        assert_eq!((calls[1].0.as_str(), calls[1].1.as_str()), (FUCHSIA_HOST, "123456"));
    }

    #[fuchsia::test]
    fn test_multi_wave_execution_aborts_after_repeated_poll_errors() {
        require_git!();
        let (temp_dir, fetcher) = reverse_dependency_setup();
        *fetcher.polls.lock().unwrap() =
            VecDeque::from(vec![Poll::Error; MAX_CONSECUTIVE_POLL_ERRORS + 1]);
        let opts = options(temp_dir.path(), TARGET_URL, true);
        let plan = compute_plan(&fetcher, &opts).unwrap();

        let err = RevertExecutor::new(&fetcher)
            .with_poll_interval(Duration::ZERO)
            .execute(&plan, &opts)
            .unwrap_err();
        assert!(format!("{err}").contains("consecutive errors"), "{err:#}");
        // Only the first wave was dispatched.
        assert_eq!(fetcher.revert_single_calls.lock().unwrap().len(), 1);
    }

    #[fuchsia::test]
    fn test_partial_submission_reverts_remaining_changes_individually() {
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
        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, base.clone());
        fetcher.add_change(FUCHSIA_HOST, mid.clone());
        fetcher.add_change(FUCHSIA_HOST, top.clone());
        fetcher.searchable.insert(FUCHSIA_HOST.into(), vec![revert_change(800, 101)]);
        fetcher
            .submitted_together
            .insert((FUCHSIA_HOST.into(), "100".into()), vec![top, mid, base]);

        let url = "https://fuchsia-review.googlesource.com/c/fuchsia/+/100";
        let opts = options(temp_dir.path(), url, true);
        let plan = compute_plan(&fetcher, &opts).unwrap();
        assert_eq!(plan.reverts.len(), 2);
        assert!(plan.reverts.iter().all(|p| p.submission_id.is_none()));
        assert_eq!(plan_ids(&plan), vec![vec!["I_top".to_string()], vec!["I_base".to_string()]]);

        RevertExecutor::new(&fetcher)
            .with_poll_interval(Duration::ZERO)
            .execute(&plan, &opts)
            .unwrap();
        assert!(fetcher.revert_submission_calls.lock().unwrap().is_empty());
        let refs: Vec<String> =
            fetcher.revert_single_calls.lock().unwrap().iter().map(|c| c.1.clone()).collect();
        assert_eq!(refs, vec!["102", "100"]);
    }

    #[fuchsia::test]
    fn test_partial_multi_project_submission_uses_revert() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let fuchsia = init_checkout(temp_dir.path());
        let foo_path = temp_dir.path().join("third_party/foo");
        std::fs::create_dir_all(&foo_path).unwrap();
        let foo = init_checkout(&foo_path);

        let a_msg = "A\n\nChange-Id: I_a";
        let b_msg = "B\n\nChange-Id: I_b";
        let r_msg = "R\n\nChange-Id: I_r";
        let a_sha = commit_files(&fuchsia, &[("a.txt", "a\n")], a_msg);
        let r_sha = commit_files(&fuchsia, &[("r.txt", "r\n")], r_msg);
        let b_sha = commit_files(&foo, &[("b.txt", "b\n")], b_msg);

        let a = change("fuchsia", 100, "I_a", &a_sha, a_msg, "sub");
        let b = change("third_party/foo", 101, "I_b", &b_sha, b_msg, "sub");
        let r = change("fuchsia", 102, "I_r", &r_sha, r_msg, "sub");
        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, a.clone());
        fetcher.add_change(FUCHSIA_HOST, b.clone());
        fetcher.add_change(FUCHSIA_HOST, r.clone());
        fetcher.searchable.insert(FUCHSIA_HOST.into(), vec![revert_change(800, 102)]);
        fetcher.submitted_together.insert((FUCHSIA_HOST.into(), "100".into()), vec![a, b, r]);

        let url = "https://fuchsia-review.googlesource.com/c/fuchsia/+/100";
        let opts = options(temp_dir.path(), url, true);
        let plan = compute_plan(&fetcher, &opts).unwrap();
        assert_eq!(plan.waves.len(), 1);
        assert_eq!(plan.waves[0].clusters.len(), 2);
        assert!(plan.waves[0].clusters.iter().all(|c| c.changes.len() == 1));
        assert!(plan.waves[0].clusters.iter().all(|c| c.submission_id.is_none()));

        RevertExecutor::new(&fetcher)
            .with_poll_interval(Duration::ZERO)
            .execute(&plan, &opts)
            .unwrap();
        assert!(fetcher.revert_submission_calls.lock().unwrap().is_empty());
        let refs: HashSet<String> =
            fetcher.revert_single_calls.lock().unwrap().iter().map(|c| c.1.clone()).collect();
        assert_eq!(refs, HashSet::from(["100".to_string(), "101".to_string()]));
    }

    #[fuchsia::test]
    fn test_submission_with_atomic_partner_is_reverted_individually() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let fuchsia = init_checkout(temp_dir.path());
        let vendor_path = temp_dir.path().join("vendor/google");
        std::fs::create_dir_all(&vendor_path).unwrap();
        let vendor = init_checkout(&vendor_path);

        let base_msg = "Base\n\nChange-Id: I_base";
        let top_msg = "Top\n\nDepends-on: turquoise-internal:I_v\nChange-Id: I_top";
        let v_msg = "Vendor\n\nDepends-on: fuchsia:I_top\nChange-Id: I_v";
        let base_sha = commit_files(&fuchsia, &[("base.txt", "base\n")], base_msg);
        let top_sha = commit_files(&fuchsia, &[("top.txt", "top\n")], top_msg);
        let v_sha = commit_files(&vendor, &[("v.txt", "v\n")], v_msg);

        let base = change("fuchsia", 100, "I_base", &base_sha, base_msg, "sub");
        let top = change("fuchsia", 101, "I_top", &top_sha, top_msg, "sub");
        let v = change("vendor/google", 300, "I_v", &v_sha, v_msg, "sub_v");
        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, base.clone());
        fetcher.add_change(FUCHSIA_HOST, top.clone());
        fetcher.add_change(INTERNAL_HOST, v);
        fetcher.submitted_together.insert((FUCHSIA_HOST.into(), "100".into()), vec![top, base]);

        let url = "https://fuchsia-review.googlesource.com/c/fuchsia/+/100";
        let opts = options(temp_dir.path(), url, true);
        let plan = compute_plan(&fetcher, &opts).unwrap();
        assert_eq!(plan.waves.len(), 2, "{:?}", plan_ids(&plan));
        let wave0: HashSet<String> = plan_ids(&plan)[0].iter().cloned().collect();
        assert_eq!(wave0, HashSet::from(["I_top".to_string(), "I_v".to_string()]));
        assert_eq!(plan_ids(&plan)[1], vec!["I_base".to_string()]);
        assert!(plan.reverts.iter().all(|p| p.submission_id.is_none()));

        RevertExecutor::new(&fetcher)
            .with_poll_interval(Duration::ZERO)
            .execute(&plan, &opts)
            .unwrap();
        assert!(fetcher.revert_submission_calls.lock().unwrap().is_empty());
        assert_eq!(
            *fetcher.call_log.lock().unwrap(),
            vec![
                Call::Create,
                Call::Create,
                Call::SetCommitMessage,
                Call::PostReview,
                Call::PostReview,
                Call::Create,
                Call::PostReview,
            ]
        );
    }

    #[fuchsia::test]
    fn test_atomic_pair_failure_requests_no_review() {
        require_git!();
        let url = "https://fuchsia-review.googlesource.com/c/fuchsia/+/200";

        let (temp_dir, mut fetcher) = atomic_pair_setup();
        let opts = options(temp_dir.path(), url, true);
        let plan = compute_plan(&fetcher, &opts).unwrap();
        let second = &plan.waves[0].clusters[1].changes[0];
        fetcher.failing_reverts.insert((second.host.clone(), planned_change_ref(second)));
        assert!(RevertExecutor::new(&fetcher).execute(&plan, &opts).is_err());
        assert_eq!(fetcher.revert_single_calls.lock().unwrap().len(), 2);
        assert_eq!(fetcher.created.lock().unwrap().len(), 1);
        assert!(fetcher.post_review_calls.lock().unwrap().is_empty());
        assert!(fetcher.set_commit_message_calls.lock().unwrap().is_empty());

        let (temp_dir, mut fetcher) = atomic_pair_setup();
        fetcher.fail_set_commit_message = true;
        let opts = options(temp_dir.path(), url, true);
        let plan = compute_plan(&fetcher, &opts).unwrap();
        let err = RevertExecutor::new(&fetcher).execute(&plan, &opts).unwrap_err();
        assert!(format!("{err:#}").contains("Depends-on"), "{err:#}");
        assert_eq!(fetcher.revert_single_calls.lock().unwrap().len(), 2);
        assert!(fetcher.post_review_calls.lock().unwrap().is_empty());
    }

    #[fuchsia::test]
    fn test_partner_revert_footers_are_branch_scoped() {
        let partner_key = ("turquoise-internal".to_string(), "I_partner".to_string());
        let original = planned_revert(FUCHSIA_HOST, 100, None, vec![partner_key.clone()]);
        let mut footers = RevertFooters::new();
        footers.insert(
            (partner_key.clone(), "releases/f30".to_string()),
            "turquoise-internal:Irevert_rel".to_string(),
        );
        assert_eq!(partner_revert_footers(&original, &footers), vec![None]);

        footers.insert(
            (partner_key, "main".to_string()),
            "turquoise-internal:Irevert_main".to_string(),
        );
        assert_eq!(
            partner_revert_footers(&original, &footers),
            vec![Some("turquoise-internal:Irevert_main".to_string())]
        );
    }

    #[fuchsia::test]
    fn test_multi_cluster_submission_is_reverted_once() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let fuchsia = init_checkout(temp_dir.path());
        let foo_path = temp_dir.path().join("third_party/foo");
        std::fs::create_dir_all(&foo_path).unwrap();
        let foo = init_checkout(&foo_path);

        let a_msg = "A\n\nChange-Id: I_a";
        let b_msg = "B\n\nChange-Id: I_b";
        let a_sha = commit_files(&fuchsia, &[("a.txt", "a\n")], a_msg);
        let b_sha = commit_files(&foo, &[("b.txt", "b\n")], b_msg);

        let a = change("fuchsia", 100, "I_a", &a_sha, a_msg, "sub");
        let b = change("third_party/foo", 101, "I_b", &b_sha, b_msg, "sub");
        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, a.clone());
        fetcher.add_change(FUCHSIA_HOST, b.clone());
        fetcher.submitted_together.insert((FUCHSIA_HOST.into(), "100".into()), vec![a, b]);

        let url = "https://fuchsia-review.googlesource.com/c/fuchsia/+/100";
        let opts = options(temp_dir.path(), url, true);
        let plan = compute_plan(&fetcher, &opts).unwrap();
        assert_eq!(plan.waves.len(), 1);
        assert_eq!(plan.waves[0].clusters.len(), 2);

        RevertExecutor::new(&fetcher).execute(&plan, &opts).unwrap();
        let calls = fetcher.revert_submission_calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].3, plan.topic);
        assert!(fetcher.revert_single_calls.lock().unwrap().is_empty());
        assert_eq!(fetcher.post_review_calls.lock().unwrap().len(), 2);
    }

    #[fuchsia::test]
    fn test_revert_submission_rejects_unplanned_revert() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        let base_msg = "Base\n\nChange-Id: I_base";
        let top_msg = "Top\n\nChange-Id: I_top";
        let base_sha = commit_files(&repo, &[("base.txt", "base\n")], base_msg);
        let top_sha = commit_files(&repo, &[("top.txt", "top\n")], top_msg);

        let base = change("fuchsia", 100, "I_base", &base_sha, base_msg, "sub");
        let top = change("fuchsia", 101, "I_top", &top_sha, top_msg, "sub");
        // Present in the submission on Gerrit, but omitted from submitted_together.
        let extra = change("fuchsia", 102, "I_extra", &"e".repeat(40), "Extra", "sub");
        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, base.clone());
        fetcher.add_change(FUCHSIA_HOST, top.clone());
        fetcher.add_change(FUCHSIA_HOST, extra);
        fetcher.submitted_together.insert((FUCHSIA_HOST.into(), "100".into()), vec![top, base]);

        let url = "https://fuchsia-review.googlesource.com/c/fuchsia/+/100";
        let opts = options(temp_dir.path(), url, true);
        let plan = compute_plan(&fetcher, &opts).unwrap();
        let err = RevertExecutor::new(&fetcher).execute(&plan, &opts).unwrap_err();
        assert!(
            format!("{err:#}")
                .contains("created 3 revert CL(s) for a submission with 2 planned change(s)"),
            "{err:#}"
        );
        assert!(fetcher.post_review_calls.lock().unwrap().is_empty());
    }

    #[fuchsia::test]
    fn test_empty_revert_submission_is_error() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        let base_msg = "Base\n\nChange-Id: I_base";
        let top_msg = "Top\n\nChange-Id: I_top";
        let base_sha = commit_files(&repo, &[("base.txt", "base\n")], base_msg);
        let top_sha = commit_files(&repo, &[("top.txt", "top\n")], top_msg);

        let base = change("fuchsia", 100, "I_base", &base_sha, base_msg, "sub");
        let top = change("fuchsia", 101, "I_top", &top_sha, top_msg, "sub");
        let mut fetcher = MockFetcher::default();
        fetcher.empty_revert_submission = true;
        fetcher.add_change(FUCHSIA_HOST, base.clone());
        fetcher.add_change(FUCHSIA_HOST, top.clone());
        fetcher.submitted_together.insert((FUCHSIA_HOST.into(), "100".into()), vec![top, base]);

        let url = "https://fuchsia-review.googlesource.com/c/fuchsia/+/100";
        let opts = options(temp_dir.path(), url, true);
        let plan = compute_plan(&fetcher, &opts).unwrap();
        let err = RevertExecutor::new(&fetcher).execute(&plan, &opts).unwrap_err();
        assert!(format!("{err:#}").contains("created 0 revert CL(s)"), "{err:#}");
        assert!(fetcher.post_review_calls.lock().unwrap().is_empty());
    }

    #[fuchsia::test]
    fn test_revert_submission_refuses_atomic_partners() {
        let p1 = planned_revert(FUCHSIA_HOST, 100, Some("sub"), Vec::new());
        let p2 = planned_revert(
            FUCHSIA_HOST,
            101,
            Some("sub"),
            vec![("turquoise-internal".into(), "I_v".into())],
        );
        let plan = RevertPlan {
            topic: "revert-100".into(),
            reason: "Reason for revert: test".into(),
            reverts: vec![p1.clone(), p2.clone()],
            waves: vec![RevertWave {
                wave_index: 0,
                clusters: vec![SubmissionCluster {
                    repo_path: PathBuf::from("/fuchsia"),
                    project: "fuchsia".into(),
                    host: FUCHSIA_HOST.into(),
                    submission_id: Some("sub".into()),
                    changes: vec![p1, p2],
                }],
            }],
            excluded_related_changes: Vec::new(),
            guards: PlanGuards::default(),
        };
        let fetcher = MockFetcher::default();
        let opts = options(Path::new("/fuchsia"), TARGET_URL, true);
        let err = RevertExecutor::new(&fetcher).execute(&plan, &opts).unwrap_err();
        assert!(format!("{err:#}").contains("atomic partners"), "{err:#}");
        assert!(fetcher.call_log.lock().unwrap().is_empty());
    }

    #[fuchsia::test]
    fn test_link_atomic_partners_rejects_empty_change_id() {
        let partner_key = ("turquoise-internal".to_string(), "I_partner".to_string());
        let original = planned_revert(FUCHSIA_HOST, 100, None, vec![partner_key.clone()]);
        let plan = RevertPlan {
            topic: "revert-100".into(),
            reason: "Reason for revert: test".into(),
            reverts: vec![original.clone()],
            waves: Vec::new(),
            excluded_related_changes: Vec::new(),
            guards: PlanGuards::default(),
        };
        let mut revert = change("fuchsia", 90000, "", &"a".repeat(40), "Revert", "s");
        revert.change_id.clear();
        let wave_reverts = vec![WaveRevert {
            host: FUCHSIA_HOST,
            revert,
            original: Some(&original),
            depends_on: Vec::new(),
        }];
        let footers = RevertFooters::from([(
            (partner_key, "main".to_string()),
            "turquoise-internal:Irevert90001".to_string(),
        )]);
        let fetcher = MockFetcher::default();
        let err = RevertExecutor::new(&fetcher)
            .link_atomic_partners(&wave_reverts, &plan, &footers)
            .unwrap_err();
        assert!(format!("{err:#}").contains("empty Change-Id"), "{err:#}");
        assert!(fetcher.set_commit_message_calls.lock().unwrap().is_empty());
    }

    #[fuchsia::test]
    fn test_wave_polling_waits_until_merged() {
        require_git!();
        let (temp_dir, fetcher) = reverse_dependency_setup();
        *fetcher.polls.lock().unwrap() = VecDeque::from(vec![Poll::Status("NEW"); 2]);
        let opts = options(temp_dir.path(), TARGET_URL, true);
        let plan = compute_plan(&fetcher, &opts).unwrap();

        RevertExecutor::new(&fetcher)
            .with_poll_interval(Duration::ZERO)
            .execute(&plan, &opts)
            .unwrap();
        assert!(fetcher.polls.lock().unwrap().is_empty());
        assert_eq!(fetcher.revert_single_calls.lock().unwrap().len(), 2);
    }

    #[fuchsia::test]
    fn test_wave_polling_aborts_on_abandoned_revert() {
        require_git!();
        let (temp_dir, fetcher) = reverse_dependency_setup();
        *fetcher.polls.lock().unwrap() = VecDeque::from(vec![Poll::Status(STATUS_ABANDONED)]);
        let opts = options(temp_dir.path(), TARGET_URL, true);
        let plan = compute_plan(&fetcher, &opts).unwrap();

        let err = RevertExecutor::new(&fetcher)
            .with_poll_interval(Duration::ZERO)
            .execute(&plan, &opts)
            .unwrap_err();
        assert!(format!("{err:#}").contains("was ABANDONED"), "{err:#}");
        assert_eq!(fetcher.revert_single_calls.lock().unwrap().len(), 1);
    }

    #[fuchsia::test]
    fn test_wave_polling_times_out() {
        require_git!();
        let (temp_dir, fetcher) = reverse_dependency_setup();
        *fetcher.polls.lock().unwrap() = VecDeque::from(vec![Poll::Status("NEW"); MAX_WAVE_POLLS]);
        let opts = options(temp_dir.path(), TARGET_URL, true);
        let plan = compute_plan(&fetcher, &opts).unwrap();

        let err = RevertExecutor::new(&fetcher)
            .with_poll_interval(Duration::ZERO)
            .execute(&plan, &opts)
            .unwrap_err();
        assert!(format!("{err:#}").contains("Timed out"), "{err:#}");
        assert_eq!(fetcher.revert_single_calls.lock().unwrap().len(), 1);
    }

    #[fuchsia::test]
    fn test_wave_polling_resets_error_count_after_successful_poll() {
        require_git!();
        let (temp_dir, fetcher) = reverse_dependency_setup();
        let mut polls = vec![Poll::Error; MAX_CONSECUTIVE_POLL_ERRORS];
        polls.push(Poll::Status("NEW"));
        polls.extend(vec![Poll::Error; MAX_CONSECUTIVE_POLL_ERRORS]);
        *fetcher.polls.lock().unwrap() = VecDeque::from(polls);
        let opts = options(temp_dir.path(), TARGET_URL, true);
        let plan = compute_plan(&fetcher, &opts).unwrap();

        RevertExecutor::new(&fetcher)
            .with_poll_interval(Duration::ZERO)
            .execute(&plan, &opts)
            .unwrap();
        assert_eq!(fetcher.revert_single_calls.lock().unwrap().len(), 2);
    }

    #[fuchsia::test]
    fn test_wait_for_wave_to_merge_rejects_empty_wave() {
        let fetcher = MockFetcher::default();
        let err = RevertExecutor::new(&fetcher)
            .with_poll_interval(Duration::ZERO)
            .wait_for_wave_to_merge(&[])
            .unwrap_err();
        assert!(format!("{err:#}").contains("No pollable revert CLs"), "{err:#}");
    }

    #[fuchsia::test]
    fn test_no_rollback_inside_revert_submission_cluster_blocks_and_surfaces_justification() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        let base_msg = "Base\n\nChange-Id: I_base";
        let top_msg = "[NoRollback][fxfs] Bump format\n\n\
            NoRollback: On-disk format version bump\n\
            cannot be rolled back safely.\n\
            Change-Id: I_top";
        let base_sha = commit_files(&repo, &[("base.txt", "base\n")], base_msg);
        let top_sha = commit_files(&repo, &[("top.txt", "top\n")], top_msg);

        let base = change("fuchsia", 100, "I_base", &base_sha, base_msg, "sub");
        let top = change("fuchsia", 101, "I_top", &top_sha, top_msg, "sub");
        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, base.clone());
        fetcher.add_change(FUCHSIA_HOST, top.clone());
        fetcher.submitted_together.insert((FUCHSIA_HOST.into(), "100".into()), vec![top, base]);

        let url = "https://fuchsia-review.googlesource.com/c/fuchsia/+/100";
        let opts = options(temp_dir.path(), url, true);
        let plan = compute_plan(&fetcher, &opts).unwrap();
        assert_eq!(plan.guards.no_rollback.len(), 1);
        let warn = guards::format_warnings(&plan, &opts, true);
        assert!(
            warn.contains("On-disk format version bump cannot be rolled back safely."),
            "{warn}"
        );

        // Blocked without `--allow-no-rollback`.
        let err = RevertExecutor::new(&fetcher).execute(&plan, &opts).unwrap_err();
        assert!(format!("{err}").contains("--allow-no-rollback"), "{err}");
        assert!(fetcher.call_log.lock().unwrap().is_empty());

        // Succeeds via `revert_submission` with `--allow-no-rollback`.
        let mut allow_opts = opts;
        allow_opts.allow_no_rollback = true;
        RevertExecutor::new(&fetcher).execute(&plan, &allow_opts).unwrap();
        assert_eq!(fetcher.revert_submission_calls.lock().unwrap().len(), 1);
    }

    #[fuchsia::test]
    fn test_conflict_pulled_no_rollback_cl_blocks_upload() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        commit_files(&repo, &[("a.txt", "l1\nl2\nl3\n")], "Initial");
        let t_msg = "[core] Target\n\nChange-Id: I_t";
        let t_sha = commit_files(&repo, &[("a.txt", "l1\nX\nl3\n")], t_msg);
        let (l_sha, l_msg) =
            commit_reviewed(&repo, "l1\nY\nl3\n", "[NoRollback] Later\n\nChange-Id: I_l", 202);

        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 123456, "I_t", &t_sha, t_msg, "st"));
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 202, "I_l", &l_sha, &l_msg, "sl"));

        let opts = options(temp_dir.path(), TARGET_URL, true);
        let plan = compute_plan(&fetcher, &opts).unwrap();
        assert_eq!(plan.guards.no_rollback.len(), 1);
        assert_eq!(plan.guards.no_rollback[0].change.change_number, 202);

        let err = RevertExecutor::new(&fetcher).execute(&plan, &opts).unwrap_err();
        assert!(format!("{err}").contains("--allow-no-rollback"), "{err}");
        assert!(fetcher.call_log.lock().unwrap().is_empty());
    }

    #[fuchsia::test]
    fn test_pulled_in_revert_requires_allow_reland_while_explicit_revert_does_not() {
        require_git!();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = init_checkout(temp_dir.path());
        commit_files(&repo, &[("a.txt", "l1\nl2\nl3\nl4\nl5\n")], "Initial");
        let (x_sha, x_msg) =
            commit_reviewed(&repo, "l1\nl2\nx3\nl4\nl5\n", "[core] X\n\nChange-Id: I_x", 401);
        let t_msg = "[core] Target\n\nChange-Id: I_t";
        let t_sha = commit_files(&repo, &[("a.txt", "l1\nt2\nx3\nl4\nl5\n")], t_msg);
        // Merge-revert style message (`<sha>, reversing`) with `revert_of = None` is also detected.
        let (rev_x_sha, rev_x_msg) = commit_reviewed(
            &repo,
            "l1\nt2\nl3\nl4\nl5\n",
            &format!(
                "Revert \"[core] X\"\n\nThis reverts commit {x_sha}, reversing\nchanges.\n\nChange-Id: I_revx"
            ),
            402,
        );

        let mut fetcher = MockFetcher::default();
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 401, "I_x", &x_sha, &x_msg, "s401"));
        fetcher.add_change(FUCHSIA_HOST, change("fuchsia", 123456, "I_t", &t_sha, t_msg, "st"));
        fetcher.add_change(
            FUCHSIA_HOST,
            change("fuchsia", 402, "I_revx", &rev_x_sha, &rev_x_msg, "s402"),
        );

        // Pulled in via conflict -> gated by `--allow-reland`.
        let opts = options(temp_dir.path(), TARGET_URL, true);
        let plan = compute_plan(&fetcher, &opts).unwrap();
        assert_eq!(plan.guards.pulled_in_reverts.len(), 1);
        assert_eq!(plan.guards.pulled_in_reverts[0].change.change_number, 402);
        assert!(plan.guards.pulled_in_reverts[0].reverts.contains(&x_sha));

        let err = RevertExecutor::new(&fetcher).execute(&plan, &opts).unwrap_err();
        assert!(format!("{err}").contains("--allow-reland"), "{err}");
        assert!(fetcher.call_log.lock().unwrap().is_empty());

        let mut allow_opts = opts;
        allow_opts.allow_reland = true;
        RevertExecutor::new(&fetcher)
            .with_poll_interval(Duration::ZERO)
            .execute(&plan, &allow_opts)
            .unwrap();
        assert_eq!(fetcher.revert_single_calls.lock().unwrap().len(), 2);

        // Explicit target (402) is NOT gated by `--allow-reland`.
        let explicit_url = "https://fuchsia-review.googlesource.com/c/fuchsia/+/402";
        let explicit_opts = options(temp_dir.path(), explicit_url, true);
        let explicit_plan = compute_plan(&fetcher, &explicit_opts).unwrap();
        assert!(explicit_plan.guards.pulled_in_reverts.is_empty());
        RevertExecutor::new(&fetcher)
            .with_poll_interval(Duration::ZERO)
            .execute(&explicit_plan, &explicit_opts)
            .unwrap();

        // Explicit `--include 402` is also NOT gated by `--allow-reland`.
        let mut include_opts = options(temp_dir.path(), TARGET_URL, true);
        include_opts.include = vec!["402".into()];
        let include_plan = compute_plan(&fetcher, &include_opts).unwrap();
        assert!(include_plan.guards.pulled_in_reverts.is_empty());
    }
}
