// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

mod discovery;
mod execute;
mod plan;
mod simulate;
#[cfg(test)]
mod test_util;

pub use execute::RevertExecutor;
pub use plan::RevertPlanner;

use anyhow::{Context, Result, anyhow};
use std::path::{Path, PathBuf};

use crate::gerrit::{ChangeDetail, CurlGerritFetcher, GerritFetcher};
use crate::git::normalize_branch;
use crate::graph::{PlannedRevert, RevertWave};
use crate::jiri::JiriProjectMap;

pub const RUBBER_STAMPER_REVIEWER: &str = "rubber-stamper@appspot.gserviceaccount.com";
pub const DEFAULT_REASON: &str = "Reverting to unblock tree";
/// Gerrit label voted +1 when `--auto-submit` is passed.
pub const AUTO_SUBMIT_LABEL: &str = "Fuchsia-Auto-Submit";
/// Default cap on the number of extra CLs pulled in by downstream conflict discovery.
pub const DEFAULT_MAX_DISCOVERED_CLS: usize = 3;

const STATUS_MERGED: &str = "MERGED";

#[derive(Debug, Clone)]
pub struct RevertOptions {
    pub gerrit_url: String,
    pub reason: Option<String>,
    pub failure_link: Option<String>,
    pub bug: Option<String>,
    pub upload: bool,
    pub auto_submit: bool,
    pub dry_run: bool,
    pub whole_stack: bool,
    pub no_whole_stack: bool,
    pub include: Vec<String>,
    pub max_discovered_cls: usize,
    pub fuchsia_dir: Option<PathBuf>,
}

/// Prefix of the reason line in a Gerrit revert reason.
const REASON_PREFIX: &str = "Reason for revert:";
/// Variant of `REASON_PREFIX` with a space before the colon, also accepted as already formatted.
const REASON_SPACED_PREFIX: &str = "Reason for revert :";
/// Prefix of the failure link line in a Gerrit revert reason.
const FAILURE_LINK_PREFIX: &str = "Failure Link:";
/// Prefix of the bug line in a Gerrit revert reason.
const BUG_PREFIX: &str = "Bug:";

/// Formats the revert reason payload for Gerrit REST API, ensuring standard "Reason for revert:"
/// and "Failure Link:" / "Bug:" sections are formatted consistently.
/// Note: `Bug:` lines in the reason are emitted in the bottom git trailer block by
/// `format_pure_revert_message` (while remaining in the reason body for `revert_submission`).
pub fn format_gerrit_revert_reason(
    reason: Option<&str>,
    failure_link: Option<&str>,
    bug: Option<&str>,
) -> String {
    let raw_reason = reason.unwrap_or(DEFAULT_REASON).trim();
    let mut parts = Vec::new();

    if raw_reason.starts_with(REASON_PREFIX) || raw_reason.starts_with(REASON_SPACED_PREFIX) {
        parts.push(raw_reason.to_string());
    } else {
        parts.push(format!("{REASON_PREFIX} {raw_reason}"));
    }

    if let Some(link) = failure_link {
        let link = link.trim();
        if !link.is_empty() && !parts[0].contains(FAILURE_LINK_PREFIX) {
            parts.push(format!("{FAILURE_LINK_PREFIX} {link}"));
        }
    }

    if let Some(b) = bug {
        let b = b.trim();
        if !b.is_empty() && !parts[0].contains(BUG_PREFIX) {
            parts.push(format!("{BUG_PREFIX} {b}"));
        }
    }

    parts.join("\n\n")
}

/// A merged descendant CL in the Gerrit relation chain (stack) that was not included in the
/// revert plan because it does not physically conflict with the reverted changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelatedStackChange {
    pub host: String,
    pub project: String,
    pub change_id: String,
    pub change_number: u64,
    pub subject: String,
}

impl RelatedStackChange {
    pub fn gerrit_url(&self) -> String {
        if self.change_number != 0 {
            format!("https://{}/c/{}/+/{}", self.host, self.project, self.change_number)
        } else {
            format!("https://{}/q/{}", self.host, self.change_id)
        }
    }
}

#[derive(Debug, Clone)]
pub struct RevertPlan {
    /// Gerrit topic applied to all created revert CLs.
    pub topic: String,
    /// Formatted "Reason for revert:" block.
    pub reason: String,
    pub reverts: Vec<PlannedRevert>,
    pub waves: Vec<RevertWave>,
    /// Merged descendant CLs in the Gerrit relation chain that were excluded from `reverts`.
    pub excluded_related_changes: Vec<RelatedStackChange>,
}

/// Returns the identifier used to address `ch` in Gerrit REST calls (number preferred, since
/// a Change-Id can be ambiguous across branches).
fn change_ref(ch: &ChangeDetail) -> String {
    if ch.number != 0 { ch.number.to_string() } else { ch.change_id.clone() }
}

#[derive(Debug)]
pub struct RevertEngine<F: GerritFetcher> {
    fetcher: F,
}

impl RevertEngine<CurlGerritFetcher> {
    pub fn new() -> Self {
        Self::with_fetcher(CurlGerritFetcher)
    }
}

impl Default for RevertEngine<CurlGerritFetcher> {
    fn default() -> Self {
        Self::new()
    }
}

impl<F: GerritFetcher> RevertEngine<F> {
    pub fn with_fetcher(fetcher: F) -> Self {
        Self { fetcher }
    }

    pub fn run(&self, opts: RevertOptions) -> Result<()> {
        let fuchsia_dir = match &opts.fuchsia_dir {
            Some(d) => d.clone(),
            None => detect_fuchsia_dir()?,
        };

        let jiri_map = JiriProjectMap::load(&fuchsia_dir)
            .with_context(|| "Failed to load Jiri workspace project map")?;

        let planner = RevertPlanner::new(&self.fetcher, &jiri_map);
        let plan = planner.compute_plan(&opts)?;

        let dry_run = opts.dry_run || !opts.upload;
        print_plan_summary(&plan, &opts, dry_run);
        if dry_run {
            if !opts.upload && !opts.dry_run {
                println!("Run with --upload to execute the revert plan on Gerrit.");
            }
            return Ok(());
        }

        let executor = RevertExecutor::new(&self.fetcher);
        executor.execute(&plan, &opts)
    }
}

fn detect_fuchsia_dir() -> Result<PathBuf> {
    if let Ok(dir) = std::env::var("FUCHSIA_DIR") {
        let p = PathBuf::from(dir);
        if p.exists() {
            return Ok(p);
        }
    }
    let current = std::env::current_dir()?;
    let mut curr_opt: Option<&Path> = Some(current.as_path());
    while let Some(dir) = curr_opt {
        if dir.join(".jiri_manifest").exists() || dir.join(".jiri_root").exists() {
            return Ok(dir.to_path_buf());
        }
        curr_opt = dir.parent();
    }
    Err(anyhow!(
        "Could not locate Fuchsia root directory. Please ensure $FUCHSIA_DIR is set or run from within the Fuchsia tree."
    ))
}

/// Returns the SHA of the latest revision of `ch`.
fn latest_revision(ch: &ChangeDetail) -> Result<String> {
    if let Some(r) = &ch.current_revision {
        return Ok(r.clone());
    }
    ch.revisions
        .iter()
        .max_by_key(|(_, d)| d.number)
        .map(|(sha, _)| sha.clone())
        .ok_or_else(|| anyhow!("Change {} has no revisions", ch.change_id))
}

/// Returns the short name of the branch `ch` landed on (`main` if Gerrit did not report one).
fn change_branch(ch: &ChangeDetail) -> &str {
    normalize_branch(&ch.branch)
}

fn current_commit_message(ch: &ChangeDetail) -> String {
    if let Ok(rev) = latest_revision(ch)
        && let Some(rev_detail) = ch.revisions.get(&rev)
        && let Some(commit) = &rev_detail.commit
    {
        return commit.message.clone();
    }
    // Fall back to subject
    ch.subject.clone()
}

fn print_plan_summary(plan: &RevertPlan, opts: &RevertOptions, dry_run: bool) {
    let submission_cluster_counts = execute::count_submission_clusters(&plan.waves);
    println!("\n========================================================");
    if dry_run {
        println!("                   DRY RUN EXECUTION PLAN               ");
    } else {
        println!("                  REVERT EXECUTION PLAN                 ");
    }
    println!("========================================================");
    println!("Topic Name         : {}", plan.topic);
    println!("Input Gerrit Change: {}", opts.gerrit_url);
    println!("Revert Reason Msg  :\n{}", indent_lines(&plan.reason, "  | "));
    println!(
        "Auto-Submit        : {}",
        if opts.auto_submit {
            format!("Enabled ({AUTO_SUBMIT_LABEL} +1)")
        } else {
            "Disabled (Manual)".to_string()
        }
    );
    println!("Reviewer           : {}", RUBBER_STAMPER_REVIEWER);
    println!("Total Waves        : {}", plan.waves.len());
    println!("Total CLs to Revert: {}", plan.reverts.len());
    println!("--------------------------------------------------------");

    for wave in &plan.waves {
        println!("\n[Wave {}] ({} cluster(s)):", wave.wave_index + 1, wave.clusters.len());
        for (c_idx, cluster) in wave.clusters.iter().enumerate() {
            let use_submission =
                execute::uses_revert_submission(cluster, &submission_cluster_counts);
            println!(
                "  Cluster {}.{} - Project: '{}' on {} (Submission: {:?}, {} change(s), via {}):",
                wave.wave_index + 1,
                c_idx + 1,
                cluster.project,
                cluster.host,
                cluster.submission_id,
                cluster.changes.len(),
                if use_submission { "revert_submission" } else { "revert" }
            );
            println!("      Local repository: {}", cluster.repo_path.display());
            for item in &cluster.changes {
                let orig_url = if item.original_change_number != 0 {
                    format!(
                        "https://{}/c/{}/+/{}",
                        item.host, item.project, item.original_change_number
                    )
                } else {
                    format!("https://{}/q/{}", item.host, item.original_change_id)
                };
                println!(
                    "    - Reverting [{}] \"{}\"\n      Original Change: {}",
                    item.project, item.subject, orig_url
                );
                for (prefix, change_id) in &item.atomic_partners {
                    println!(
                        "      Depends-on (resolved at upload): revert of {prefix}:{change_id}"
                    );
                }
            }
            if !use_submission {
                println!("      Revert commit message:");
                let message = cluster.changes[0].revert_message(&plan.reason, &[], None);
                println!("{}", indent_lines(message.trim(), "      | "));
            }
        }
    }
    if !plan.excluded_related_changes.is_empty() {
        println!("\n--------------------------------------------------------");
        println!(
            "WARNING: {} merged descendant CL(s) in the Gerrit relation chain (stack)\ndo not physically conflict with this revert and were NOT included:",
            plan.excluded_related_changes.len()
        );
        for rel in &plan.excluded_related_changes {
            println!("  - {} : [{}] \"{}\"", rel.gerrit_url(), rel.project, rel.subject);
        }
        if opts.no_whole_stack {
            println!(
                "\nProceeding without these stack descendants because --no-whole-stack was specified."
            );
        } else {
            println!(
                "\nInspect these CLs for semantic dependencies on the reverted change(s), then re-run with:\n  - `--whole-stack` to revert the entire stack, OR\n  - `--include <cl1>,<cl2> --no-whole-stack` to include specific stack CLs, OR\n  - `--no-whole-stack` to revert only the planned CL(s) above."
            );
        }
    }
    if dry_run {
        println!("\nNote: This was a dry run. No revert CLs have been created on Gerrit.");
    }
    println!("========================================================\n");
}

fn indent_lines(s: &str, prefix: &str) -> String {
    s.lines().map(|l| format!("{prefix}{l}")).collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use super::test_util::{FUCHSIA_HOST, TARGET_URL, change, options, single_change_setup};
    use super::*;
    use crate::git::test_util::require_git;

    #[fuchsia::test]
    fn test_format_gerrit_revert_reason() {
        // Plain string
        let r1 = format_gerrit_revert_reason(Some("DNS, try 3"), None, None);
        assert_eq!(r1, "Reason for revert: DNS, try 3");

        // With failure link and bug
        let r2 = format_gerrit_revert_reason(
            Some("Suspect CL broke core.arm64-debug"),
            Some("go/bbid/8672361213915190673"),
            Some("12345"),
        );
        assert_eq!(
            r2,
            "Reason for revert: Suspect CL broke core.arm64-debug\n\nFailure Link: go/bbid/8672361213915190673\n\nBug: 12345"
        );

        // Already formatted with Reason for revert:
        let r3 = format_gerrit_revert_reason(
            Some("Reason for revert: Custom formatted reason\n\nFailure Link: http://example.com"),
            None,
            None,
        );
        assert_eq!(
            r3,
            "Reason for revert: Custom formatted reason\n\nFailure Link: http://example.com"
        );

        // Default reason
        assert_eq!(
            format_gerrit_revert_reason(None, None, None),
            format!("Reason for revert: {DEFAULT_REASON}")
        );
    }

    #[fuchsia::test]
    fn test_revert_engine_dry_run() {
        require_git!();
        let (temp_dir, fetcher, _) = single_change_setup();
        let engine = RevertEngine::with_fetcher(fetcher);
        engine.run(options(temp_dir.path(), TARGET_URL, false)).unwrap();
        assert!(engine.fetcher.revert_single_calls.lock().unwrap().is_empty());
        assert!(engine.fetcher.revert_submission_calls.lock().unwrap().is_empty());
        assert!(engine.fetcher.post_review_calls.lock().unwrap().is_empty());

        // `--dry-run` overrides `--upload`.
        let mut opts = options(temp_dir.path(), TARGET_URL, true);
        opts.dry_run = true;
        engine.run(opts).unwrap();
        assert!(engine.fetcher.revert_single_calls.lock().unwrap().is_empty());
        assert!(engine.fetcher.post_review_calls.lock().unwrap().is_empty());
    }

    #[fuchsia::test]
    fn test_revert_engine_execution_single_change_uses_revert() {
        require_git!();
        let (temp_dir, fetcher, sha) = single_change_setup();
        let engine = RevertEngine::with_fetcher(fetcher);
        engine.run(options(temp_dir.path(), TARGET_URL, true)).unwrap();

        assert!(engine.fetcher.revert_submission_calls.lock().unwrap().is_empty());
        let calls = engine.fetcher.revert_single_calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let (host, change_ref, message, topic) = &calls[0];
        assert_eq!(host, FUCHSIA_HOST);
        assert_eq!(change_ref, "123456");
        assert!(topic.starts_with("revert-123456-"), "{topic}");
        assert!(message.starts_with("Revert \"[core] Test commit\"\n\n"), "{message}");
        assert!(message.contains(&format!("This reverts commit {sha}.")), "{message}");
        assert!(message.contains("Reason for revert: Flaky tests"), "{message}");
        assert!(message.contains("Failure Link: go/bbid/123456"), "{message}");
        assert!(message.contains("> [core] Test commit"), "{message}");
        assert!(
            message.ends_with("\nBug: 789\n"),
            "Bug: should be placed at the very end of footers (no Change-Id in dry-run)"
        );
        assert!(!message.contains("\nChange-Id: "), "{message}");

        let reviews = engine.fetcher.post_review_calls.lock().unwrap();
        assert_eq!(reviews.len(), 1);
        let (host, change_ref, reviewers, labels) = &reviews[0];
        assert_eq!(host, FUCHSIA_HOST);
        // The review targets the created revert CL, not the original change.
        assert_eq!(change_ref, "90000");
        assert_eq!(reviewers, &vec![RUBBER_STAMPER_REVIEWER.to_string()]);
        assert_eq!(labels.get(AUTO_SUBMIT_LABEL), Some(&1));
        assert_eq!(labels.get("Auto-Submit"), None);
    }

    #[fuchsia::test]
    fn test_execution_without_auto_submit_sets_no_labels() {
        require_git!();
        let (temp_dir, fetcher, _) = single_change_setup();
        let engine = RevertEngine::with_fetcher(fetcher);
        let mut opts = options(temp_dir.path(), TARGET_URL, true);
        opts.auto_submit = false;
        engine.run(opts).unwrap();

        assert_eq!(engine.fetcher.revert_single_calls.lock().unwrap().len(), 1);
        let reviews = engine.fetcher.post_review_calls.lock().unwrap();
        assert_eq!(reviews.len(), 1);
        let (_, change_ref, reviewers, labels) = &reviews[0];
        assert_eq!(change_ref, "90000");
        assert_eq!(reviewers, &vec![RUBBER_STAMPER_REVIEWER.to_string()]);
        assert!(labels.is_empty(), "{labels:?}");
    }

    #[fuchsia::test]
    fn test_change_branch() {
        let mut ch = change("fuchsia", 1, "I_1", "1111", "[core] Change", "sub");
        assert_eq!(change_branch(&ch), "main");
        ch.branch = "refs/heads/releases/f30".into();
        assert_eq!(change_branch(&ch), "releases/f30");
        ch.branch = String::new();
        assert_eq!(change_branch(&ch), "main");
    }

    #[fuchsia::test]
    fn test_current_commit_message_without_current_revision() {
        let mut ch = change("fuchsia", 1, "I_1", "1111", "[core] Old commit", "sub");
        ch.current_revision = None;
        ch.revisions.insert(
            "2222".to_string(),
            crate::gerrit::RevisionDetail {
                number: 2,
                commit: Some(crate::gerrit::CommitDetail {
                    commit: None,
                    subject: None,
                    parents: vec![],
                    message: "[core] New commit".into(),
                }),
            },
        );
        let msg = current_commit_message(&ch);
        assert_eq!(msg, "[core] New commit");
    }
}
