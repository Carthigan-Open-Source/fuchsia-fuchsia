// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Context, Result, anyhow};
use chrono::Utc;
use std::collections::HashMap;

use crate::gerrit::{ChangeDetail, CurlGerritFetcher, GerritFetcher, GerritUrl};
use crate::message::{ParsedCommitMessage, format_pure_revert_message};

pub const RUBBER_STAMPER_REVIEWER: &str = "rubber-stamper@appspot.gserviceaccount.com";
pub const DEFAULT_REASON: &str = "Reverting to unblock tree";
/// Gerrit label voted +1 when `--auto-submit` is passed.
pub const AUTO_SUBMIT_LABEL: &str = "Fuchsia-Auto-Submit";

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

/// A merged change that is planned to be reverted.
#[derive(Debug, Clone)]
pub struct PlannedRevert {
    pub host: String,
    pub project: String,
    pub original_change_id: String,
    pub original_change_number: u64,
    pub original_commit_sha: String,
    pub subject: String,
    /// Pure revert commit message passed to Gerrit when creating the revert CL.
    pub generated_message: String,
}

#[derive(Debug, Clone)]
pub struct RevertPlan {
    /// Gerrit topic applied to the created revert CL.
    pub topic: String,
    /// Formatted "Reason for revert:" block.
    pub reason: String,
    pub revert: PlannedRevert,
}

/// Returns the identifier used to address `ch` in Gerrit REST calls (number preferred, since
/// a Change-Id can be ambiguous across branches).
fn change_ref(ch: &ChangeDetail) -> String {
    if ch.number != 0 { ch.number.to_string() } else { ch.change_id.clone() }
}

#[derive(Debug)]
pub struct RevertPlanner<'a, F: GerritFetcher> {
    fetcher: &'a F,
}

impl<'a, F: GerritFetcher> RevertPlanner<'a, F> {
    pub fn new(fetcher: &'a F) -> Self {
        Self { fetcher }
    }

    pub fn compute_plan(&self, opts: &RevertOptions) -> Result<RevertPlan> {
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

        let commit_sha = latest_revision(&target_change)?;
        let raw_message = current_commit_message(&target_change);
        let parsed_msg = ParsedCommitMessage::parse(&raw_message);
        if !parsed_msg.depends_on.is_empty() {
            eprintln!(
                "Warning: Change {} declares Depends-on footer(s) ({}); related changes are not reverted automatically.",
                change_ref(&target_change),
                parsed_msg.depends_on.join(", ")
            );
        }

        let generated_message = format_pure_revert_message(
            &commit_sha,
            &target_change.subject,
            &raw_message,
            &reason,
            &[],
            None,
        );
        let timestamp = Utc::now().format("%Y%m%d-%H%M%S");
        let topic = format!("revert-{}-{}", target_change.number, timestamp);
        Ok(RevertPlan {
            topic,
            reason,
            revert: PlannedRevert {
                host: parsed_url.host,
                project: target_change.project,
                original_change_id: target_change.change_id,
                original_change_number: target_change.number,
                original_commit_sha: commit_sha,
                subject: target_change.subject,
                generated_message,
            },
        })
    }
}

#[derive(Debug)]
pub struct RevertExecutor<'a, F: GerritFetcher> {
    fetcher: &'a F,
}

impl<'a, F: GerritFetcher> RevertExecutor<'a, F> {
    pub fn new(fetcher: &'a F) -> Self {
        Self { fetcher }
    }

    pub fn execute(&self, plan: &RevertPlan, opts: &RevertOptions) -> Result<()> {
        let item = &plan.revert;
        let change_ref = if item.original_change_number != 0 {
            item.original_change_number.to_string()
        } else {
            item.original_change_id.clone()
        };

        println!("\n==> Creating revert of change {} on {}...", change_ref, item.host);
        let rev_cl = self
            .fetcher
            .revert_single(
                &item.host,
                &change_ref,
                Some(&item.generated_message),
                Some(&plan.topic),
            )
            .with_context(|| format!("Failed to revert change {} on {}", change_ref, item.host))?;

        let project = if !rev_cl.project.is_empty() { &rev_cl.project } else { &item.project };
        let cl_url = if rev_cl.number != 0 {
            format!("https://{}/c/{}/+/{}", item.host, project, rev_cl.number)
        } else {
            format!("https://{}/q/{}", item.host, rev_cl.change_id)
        };
        println!("    + Created Revert CL: {} ({})", cl_url, rev_cl.subject);

        if rev_cl.number == 0 {
            eprintln!(
                "    Warning: Gerrit did not return a change number for revert {}; skipping reviewer assignment.",
                rev_cl.change_id
            );
        } else {
            let mut labels = HashMap::new();
            if opts.auto_submit {
                labels.insert(AUTO_SUBMIT_LABEL.to_string(), 1);
            }
            match self.fetcher.post_review(
                &item.host,
                &rev_cl.number.to_string(),
                &[RUBBER_STAMPER_REVIEWER],
                &labels,
            ) {
                Err(e) => eprintln!(
                    "    Warning: Failed to set Rubber Stamper / labels on CL {}: {:#}",
                    rev_cl.number, e
                ),
                Ok(()) if opts.auto_submit => {
                    println!("      [+] Added Rubber Stamper reviewer and {AUTO_SUBMIT_LABEL} +1")
                }
                Ok(()) => println!("      [+] Added Rubber Stamper reviewer"),
            }
        }

        println!("\n========================================================");
        println!("               REVERT ORCHESTRATION COMPLETE            ");
        println!("========================================================");
        println!("Generated Revert CL: {cl_url}");
        if !opts.auto_submit {
            println!(
                "\nNote: {AUTO_SUBMIT_LABEL} was not set. Ensure Rubber Stamper approves, then click Submit or pass --auto-submit."
            );
        }
        println!("========================================================\n");

        Ok(())
    }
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
        let planner = RevertPlanner::new(&self.fetcher);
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
    let item = &plan.revert;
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
    println!("--------------------------------------------------------");

    let orig_url = if item.original_change_number != 0 {
        format!("https://{}/c/{}/+/{}", item.host, item.project, item.original_change_number)
    } else {
        format!("https://{}/q/{}", item.host, item.original_change_id)
    };
    let short_sha = item.original_commit_sha.get(..8).unwrap_or(&item.original_commit_sha);
    println!(
        "  - Reverting [{}] \"{}\" ({})\n    Original Change: {}",
        item.project, item.subject, short_sha, orig_url
    );
    println!("    Revert commit message:");
    println!("{}", indent_lines(item.generated_message.trim(), "    | "));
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
    use super::*;
    use crate::gerrit::{CommitDetail, RevisionDetail};
    use std::sync::Mutex;

    const FUCHSIA_HOST: &str = "fuchsia-review.googlesource.com";
    const TARGET_URL: &str = "https://fuchsia-review.googlesource.com/c/fuchsia/+/123456";
    const TARGET_SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    /// Recorded (host, change ref, labels) of a `post_review` call.
    type ReviewCall = (String, String, HashMap<String, i32>);

    #[derive(Debug, Default)]
    struct MockFetcher {
        /// (host, number or Change-Id) -> change.
        changes: HashMap<(String, String), ChangeDetail>,
        revert_single_calls: Mutex<Vec<(String, String, String, String)>>,
        post_review_calls: Mutex<Vec<ReviewCall>>,
    }

    impl MockFetcher {
        fn add_change(&mut self, host: &str, detail: ChangeDetail) {
            self.changes.insert((host.into(), detail.number.to_string()), detail.clone());
            self.changes.insert((host.into(), detail.change_id.clone()), detail);
        }
    }

    impl GerritFetcher for MockFetcher {
        fn fetch_change_detail(&self, host: &str, change_id: &str) -> Result<ChangeDetail> {
            self.changes
                .get(&(host.into(), change_id.into()))
                .cloned()
                .ok_or_else(|| anyhow!("HTTP 404: change {change_id} not found on {host}"))
        }

        fn revert_single(
            &self,
            host: &str,
            change_id: &str,
            message: Option<&str>,
            topic: Option<&str>,
        ) -> Result<ChangeDetail> {
            self.revert_single_calls.lock().unwrap().push((
                host.into(),
                change_id.into(),
                message.unwrap_or_default().into(),
                topic.unwrap_or_default().into(),
            ));
            let original = self.fetch_change_detail(host, change_id)?;
            Ok(ChangeDetail {
                id: format!("{}~main~Irevert", original.project),
                project: original.project.clone(),
                branch: original.branch.clone(),
                change_id: "Irevert".into(),
                number: 90000,
                subject: format!("Revert \"{}\"", original.subject),
                status: "NEW".into(),
                current_revision: None,
                revisions: HashMap::new(),
                submitted: None,
                topic: topic.map(String::from),
                submission_id: None,
                revert_of: Some(original.number),
            })
        }

        fn post_review(
            &self,
            host: &str,
            change_id: &str,
            _reviewers: &[&str],
            labels: &HashMap<String, i32>,
        ) -> Result<()> {
            self.post_review_calls.lock().unwrap().push((
                host.into(),
                change_id.into(),
                labels.clone(),
            ));
            Ok(())
        }
    }

    fn change(
        project: &str,
        number: u64,
        change_id: &str,
        sha: &str,
        message: &str,
        submission_id: &str,
    ) -> ChangeDetail {
        let mut revisions = HashMap::new();
        revisions.insert(
            sha.to_string(),
            RevisionDetail {
                number: 1,
                commit: Some(CommitDetail {
                    commit: Some(sha.to_string()),
                    subject: message.lines().next().map(String::from),
                    message: message.to_string(),
                    parents: Vec::new(),
                }),
            },
        );
        ChangeDetail {
            id: format!("{project}~main~{change_id}"),
            project: project.into(),
            branch: "main".into(),
            change_id: change_id.into(),
            number,
            subject: message.lines().next().unwrap_or_default().into(),
            status: STATUS_MERGED.into(),
            current_revision: Some(sha.to_string()),
            revisions,
            submitted: Some("2026-08-18 12:00:00.000000000".into()),
            topic: None,
            submission_id: Some(submission_id.into()),
            revert_of: None,
        }
    }

    fn options(url: &str, upload: bool) -> RevertOptions {
        RevertOptions {
            gerrit_url: url.into(),
            reason: Some("Flaky tests".into()),
            failure_link: Some("go/bbid/123456".into()),
            bug: Some("789".into()),
            upload,
            auto_submit: true,
            dry_run: !upload,
        }
    }

    /// Returns a fetcher knowing a single merged change `I_t` (number 123456).
    fn single_change_fetcher() -> MockFetcher {
        let msg = "[core] Test commit\n\nChange-Id: I_t";
        let mut fetcher = MockFetcher::default();
        fetcher
            .add_change(FUCHSIA_HOST, change("fuchsia", 123456, "I_t", TARGET_SHA, msg, "sub_t"));
        fetcher
    }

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
    fn test_compute_plan_single_change() {
        let fetcher = single_change_fetcher();
        let plan = RevertPlanner::new(&fetcher).compute_plan(&options(TARGET_URL, false)).unwrap();
        assert!(plan.topic.starts_with("revert-123456-"), "{}", plan.topic);
        assert_eq!(plan.revert.host, FUCHSIA_HOST);
        assert_eq!(plan.revert.project, "fuchsia");
        assert_eq!(plan.revert.original_change_id, "I_t");
        assert_eq!(plan.revert.original_change_number, 123456);
        assert_eq!(plan.revert.original_commit_sha, TARGET_SHA);
        let message = &plan.revert.generated_message;
        assert!(message.starts_with("Revert \"[core] Test commit\"\n\n"), "{message}");
        assert!(message.contains(&format!("This reverts commit {TARGET_SHA}.")), "{message}");
    }

    #[fuchsia::test]
    fn test_revert_engine_dry_run() {
        let engine = RevertEngine::with_fetcher(single_change_fetcher());
        engine.run(options(TARGET_URL, false)).unwrap();
        assert!(engine.fetcher.revert_single_calls.lock().unwrap().is_empty());
        assert!(engine.fetcher.post_review_calls.lock().unwrap().is_empty());

        // `--dry-run` wins over `--upload`.
        let mut opts = options(TARGET_URL, true);
        opts.dry_run = true;
        engine.run(opts).unwrap();
        assert!(engine.fetcher.revert_single_calls.lock().unwrap().is_empty());
    }

    #[fuchsia::test]
    fn test_rejects_non_merged_target() {
        let mut fetcher = single_change_fetcher();
        let mut detail =
            change("fuchsia", 123456, "I_t", TARGET_SHA, "[core] Test commit", "sub_t");
        detail.status = "NEW".into();
        fetcher.add_change(FUCHSIA_HOST, detail);
        let err =
            RevertPlanner::new(&fetcher).compute_plan(&options(TARGET_URL, false)).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("has status 'NEW' (must be MERGED to revert)"), "{msg}");
    }

    #[fuchsia::test]
    fn test_rejects_untrusted_and_unknown_changes() {
        let fetcher = single_change_fetcher();
        let planner = RevertPlanner::new(&fetcher);
        assert!(planner.compute_plan(&options("https://evil.example.com/c/f/+/1", false)).is_err());
        let err = planner
            .compute_plan(&options("https://fuchsia-review.googlesource.com/c/fuchsia/+/1", false))
            .unwrap_err();
        assert!(format!("{err:#}").contains("not found"), "{err:#}");
    }

    #[fuchsia::test]
    fn test_revert_engine_execution_single_change_uses_revert() {
        let engine = RevertEngine::with_fetcher(single_change_fetcher());
        engine.run(options(TARGET_URL, true)).unwrap();

        let calls = engine.fetcher.revert_single_calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let (host, change_ref, message, topic) = &calls[0];
        assert_eq!(host, FUCHSIA_HOST);
        assert_eq!(change_ref, "123456");
        assert!(topic.starts_with("revert-123456-"), "{topic}");
        assert!(message.starts_with("Revert \"[core] Test commit\"\n\n"), "{message}");
        assert!(message.contains(&format!("This reverts commit {TARGET_SHA}.")), "{message}");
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
        assert_eq!(reviews[0].1, "90000");
        assert_eq!(reviews[0].2.get(AUTO_SUBMIT_LABEL), Some(&1));
        assert_eq!(reviews[0].2.get("Auto-Submit"), None);
    }

    #[fuchsia::test]
    fn test_execution_without_auto_submit_sets_no_labels() {
        let engine = RevertEngine::with_fetcher(single_change_fetcher());
        let mut opts = options(TARGET_URL, true);
        opts.auto_submit = false;
        engine.run(opts).unwrap();
        let reviews = engine.fetcher.post_review_calls.lock().unwrap();
        assert_eq!(reviews.len(), 1);
        assert!(reviews[0].2.is_empty(), "{:?}", reviews[0].2);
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
