// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Pre-upload safety guards: `[NoRollback]` detection, open-revert deduplication, unverified
//! revert lookup tracking, unintended reland detection, and unified warning/refusal formatting.

use anyhow::{Result, anyhow};

use super::discovery::{Discovery, DiscoveryState, Origin};
use super::{ChangeRef, RevertOptions, RevertPlan};
use crate::gerrit::GerritFetcher;
use crate::git::extract_reverted_commit_sha;
use crate::graph::PlannedRevert;
use crate::message::NoRollback;

/// Maximum number of characters printed for a single `[NoRollback]` justification line.
const MAX_JUSTIFICATION_DISPLAY_CHARS: usize = 500;

/// Sanitizes untrusted commit or server text for terminal display by replacing control characters
/// (such as ESC or CR), Unicode bidirectional formatting controls, and Unicode line/paragraph
/// separators with spaces, and optionally capping length.
fn sanitize_display_text(text: &str, max_chars: Option<usize>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut truncated = false;
    for (count, ch) in text.chars().enumerate() {
        if let Some(limit) = max_chars
            && count >= limit
        {
            truncated = true;
            break;
        }
        let replace = ch.is_control()
            || matches!(
                ch,
                '\u{061C}'
                    | '\u{200E}'
                    | '\u{200F}'
                    | '\u{2028}'
                    | '\u{2029}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2066}'..='\u{2069}'
            );
        out.push(if replace { ' ' } else { ch });
    }
    if truncated {
        out.push_str("...");
    }
    out
}

fn format_change_bullet(ch: &ChangeRef) -> String {
    format!(
        "  - {} : [{}] \"{}\"",
        ch.gerrit_url(),
        ch.project,
        sanitize_display_text(&ch.subject, None)
    )
}

/// Safety findings attached to a computed [`RevertPlan`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlanGuards {
    /// Planned CLs marked `[NoRollback]` (gated by `--allow-no-rollback`).
    pub no_rollback: Vec<NoRollbackChange>,
    /// Planned CLs that already have one or more open (`NEW`) revert CLs on Gerrit
    /// (gated by `--allow-duplicate-revert`).
    pub open_reverts: Vec<OpenRevertedChange>,
    /// Planned CLs whose Gerrit revert status could not be checked
    /// (gated by `--allow-duplicate-revert`).
    pub unverified_reverts: Vec<UnverifiedChange>,
    /// Revert CLs pulled into the plan automatically rather than explicitly requested
    /// (gated by `--allow-reland`).
    pub pulled_in_reverts: Vec<PulledInRevert>,
}

/// A planned CL carrying a `[NoRollback]` subject tag and/or `NoRollback:` footer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoRollbackChange {
    pub change: ChangeRef,
    pub subject_tag: bool,
    pub justifications: Vec<String>,
}

/// A planned CL that already has one or more open (`NEW`) revert CLs on Gerrit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenRevertedChange {
    pub change: ChangeRef,
    pub open_reverts: Vec<ChangeRef>,
}

/// A planned CL whose existing-revert check on Gerrit failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnverifiedChange {
    pub change: ChangeRef,
    pub error: String,
}

/// A revert CL that was pulled into the plan (so reverting it would re-land the change it
/// reverted).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PulledInRevert {
    pub change: ChangeRef,
    pub pulled_in_by: &'static str,
    pub reverts: String,
}

/// A rendered safety-guard section shared between dry-run warnings and `--upload` refusal errors.
#[derive(Debug, Clone)]
struct GuardSection {
    summary: String,
    details: Vec<String>,
    remedy: &'static str,
    acknowledged_by: Option<&'static str>,
    required_flag: &'static str,
}

/// Evaluates safety guards across every change in `planned`.
///
/// Reuses cached Gerrit revert lookups from `state.reverted_cache` (retrying only lookups that
/// previously failed). Returns an error immediately if a retried lookup discovers a merged active
/// revert for a planned change.
pub(super) fn collect<F: GerritFetcher>(
    discovery: &Discovery<'_, F>,
    state: &mut DiscoveryState,
    planned: &[PlannedRevert],
) -> Result<PlanGuards> {
    let mut guards = PlanGuards::default();

    for p in planned {
        if let Some(nr) = NoRollback::parse(&p.raw_message) {
            guards.no_rollback.push(NoRollbackChange {
                change: ChangeRef::from(p),
                subject_tag: nr.subject_tag,
                justifications: nr.justifications,
            });
        }

        let status = if p.original_change_number == 0 {
            // Fail closed if a planned change lacks a Gerrit change number.
            Err(anyhow!("missing Gerrit change number"))
        } else {
            discovery.revert_status(&p.host, p.original_change_number, &mut state.reverted_cache)
        };
        match status {
            Ok(mut status) => {
                if let Some(active) = status.active {
                    return Err(anyhow!(
                        "Change {} on {} has already been reverted on Gerrit by {}; re-run to recompute the revert plan",
                        p.original_change_number,
                        p.host,
                        active.number
                    ));
                }
                if !status.open.is_empty() {
                    for r in &mut status.open {
                        if r.project.is_empty() {
                            r.project = p.project.clone();
                        }
                    }
                    guards.open_reverts.push(OpenRevertedChange {
                        change: ChangeRef::from(p),
                        open_reverts: status.open,
                    });
                }
            }
            Err(e) => {
                guards
                    .unverified_reverts
                    .push(UnverifiedChange { change: ChangeRef::from(p), error: format!("{e:#}") });
            }
        }

        let hosted = state.hosted(p);
        let is_explicit = hosted.is_some_and(|hc| hc.origin == Origin::Explicit);
        if !is_explicit {
            let revert_of = hosted.and_then(|hc| hc.detail.revert_of).filter(|&n| n != 0);
            let reverted_sha = extract_reverted_commit_sha(&p.raw_message);
            let reverts = match (revert_of, reverted_sha) {
                (Some(n), Some(sha)) => Some(format!("change {n} (commit {sha})")),
                (Some(n), None) => Some(format!("change {n}")),
                (None, Some(sha)) => Some(format!("commit {sha}")),
                (None, None) => None,
            };
            if let Some(reverts) = reverts {
                guards.pulled_in_reverts.push(PulledInRevert {
                    change: ChangeRef::from(p),
                    pulled_in_by: hosted
                        .map_or("unknown discovery path", |hc| hc.origin.describe()),
                    reverts,
                });
            }
        }
    }

    Ok(guards)
}

/// Builds the ordered list of active safety-guard sections for `plan` under `opts`.
fn sections(plan: &RevertPlan, opts: &RevertOptions) -> Vec<GuardSection> {
    let mut out = Vec::new();

    if !plan.excluded_related_changes.is_empty() {
        let details = plan.excluded_related_changes.iter().map(format_change_bullet).collect();
        let acknowledged_by = if opts.whole_stack {
            Some("--whole-stack")
        } else if opts.no_whole_stack {
            Some("--no-whole-stack")
        } else {
            None
        };
        out.push(GuardSection {
            summary: format!(
                "{} merged descendant CL(s) in the Gerrit relation chain (stack) do not physically conflict with this revert and were NOT included:",
                plan.excluded_related_changes.len()
            ),
            details,
            remedy: "Inspect these CLs for semantic dependencies on the reverted change(s), then re-run with:\n  - `--whole-stack` to revert the entire stack, OR\n  - `--include <cl1>,<cl2> --no-whole-stack` to include specific stack CLs, OR\n  - `--no-whole-stack` to revert only the planned CL(s) above.",
            acknowledged_by,
            required_flag: "--whole-stack or --no-whole-stack",
        });
    }

    if !plan.guards.no_rollback.is_empty() {
        let mut details = Vec::new();
        for item in &plan.guards.no_rollback {
            details.push(format_change_bullet(&item.change));
            if item.justifications.is_empty() {
                details.push(if item.subject_tag {
                    "    Justification: (none given; subject tag only)".to_string()
                } else {
                    "    Justification: (none given)".to_string()
                });
            } else {
                for j in &item.justifications {
                    details.push(format!(
                        "    Justification: {}",
                        sanitize_display_text(j, Some(MAX_JUSTIFICATION_DISPLAY_CHARS))
                    ));
                }
            }
        }
        out.push(GuardSection {
            summary: format!(
                "{} planned CL(s) are marked [NoRollback] (rollback may be unsafe or cause data/version incompatibility):",
                plan.guards.no_rollback.len()
            ),
            details,
            remedy: "Prefer fixing forward or confirming with the change owner. Re-run with `--allow-no-rollback` only after verifying rollback safety.",
            acknowledged_by: opts.allow_no_rollback.then_some("--allow-no-rollback"),
            required_flag: "--allow-no-rollback",
        });
    }

    if !plan.guards.open_reverts.is_empty() {
        let mut details = Vec::new();
        for item in &plan.guards.open_reverts {
            details.push(format_change_bullet(&item.change));
            for open in &item.open_reverts {
                details.push(format!(
                    "    Open revert: {} : \"{}\"",
                    open.gerrit_url(),
                    sanitize_display_text(&open.subject, None)
                ));
            }
        }
        out.push(GuardSection {
            summary: format!(
                "{} planned CL(s) already have an open (unmerged) revert CL on Gerrit:",
                plan.guards.open_reverts.len()
            ),
            details,
            remedy: "Submit or abandon the existing open revert CL(s) and re-run, or pass `--allow-duplicate-revert` to create another revert.",
            acknowledged_by: opts.allow_duplicate_revert.then_some("--allow-duplicate-revert"),
            required_flag: "--allow-duplicate-revert",
        });
    }

    if !plan.guards.unverified_reverts.is_empty() {
        let details = plan
            .guards
            .unverified_reverts
            .iter()
            .map(|item| {
                format!(
                    "{} ({})",
                    format_change_bullet(&item.change),
                    sanitize_display_text(&item.error, None)
                )
            })
            .collect();
        out.push(GuardSection {
            summary: format!(
                "Could not verify whether {} planned CL(s) already have a revert on Gerrit:",
                plan.guards.unverified_reverts.len()
            ),
            details,
            remedy: "Check Gerrit manually for existing reverts and retry, or pass `--allow-duplicate-revert` to upload without this check.",
            acknowledged_by: opts.allow_duplicate_revert.then_some("--allow-duplicate-revert"),
            required_flag: "--allow-duplicate-revert",
        });
    }

    if !plan.guards.pulled_in_reverts.is_empty() {
        let details = plan
            .guards
            .pulled_in_reverts
            .iter()
            .map(|item| {
                format!(
                    "{} (pulled in by {}; reverts {})",
                    format_change_bullet(&item.change),
                    item.pulled_in_by,
                    item.reverts
                )
            })
            .collect();
        out.push(GuardSection {
            summary: format!(
                "{} CL(s) pulled into the revert plan are themselves reverts (reverting them would re-land the original change):",
                plan.guards.pulled_in_reverts.len()
            ),
            details,
            remedy: "Inspect these CLs to confirm re-landing the original change(s) is intended, then pass `--allow-reland` or name the CL(s) explicitly with `--include`.",
            acknowledged_by: opts.allow_reland.then_some("--allow-reland"),
            required_flag: "--allow-reland",
        });
    }

    out
}

/// Formats safety-guard warning sections for plan summary output.
pub(super) fn format_warnings(plan: &RevertPlan, opts: &RevertOptions, dry_run: bool) -> String {
    let sections = sections(plan, opts);
    let mut out = String::new();
    let mut missing_flags: Vec<&'static str> = Vec::new();

    for section in &sections {
        out.push_str("\n--------------------------------------------------------\n");
        out.push_str(&format!("WARNING: {}\n", section.summary));
        for line in &section.details {
            out.push_str(line);
            out.push('\n');
        }
        out.push('\n');
        if let Some(flag) = section.acknowledged_by {
            out.push_str(&format!("Proceeding because {flag} was specified.\n"));
        } else {
            out.push_str(section.remedy);
            out.push('\n');
            if !missing_flags.contains(&section.required_flag) {
                missing_flags.push(section.required_flag);
            }
        }
    }

    if dry_run && !missing_flags.is_empty() {
        out.push_str(&format!(
            "\n--upload will be refused until you pass: {}\n",
            missing_flags.join(", ")
        ));
    }

    out
}

/// Rejects `--upload` with a single error listing every unacknowledged safety guard.
pub(super) fn check_upload(plan: &RevertPlan, opts: &RevertOptions) -> Result<()> {
    let unacknowledged: Vec<GuardSection> =
        sections(plan, opts).into_iter().filter(|s| s.acknowledged_by.is_none()).collect();
    if unacknowledged.is_empty() {
        return Ok(());
    }

    let mut msg = format!(
        "Refusing to upload: {} safety check(s) need explicit confirmation:\n",
        unacknowledged.len()
    );
    for (idx, section) in unacknowledged.iter().enumerate() {
        msg.push_str(&format!("\n[{}] {}\n", idx + 1, section.summary));
        for line in &section.details {
            msg.push_str(line);
            msg.push('\n');
        }
        msg.push_str(&format!("  {}\n", section.remedy));
    }
    msg.push_str("\nNo revert CLs were created.");
    Err(anyhow!("{msg}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::revert::RevertExecutor;
    use crate::revert::test_util::{
        FUCHSIA_HOST, MockFetcher, TARGET_URL, options, planned_revert,
    };
    use std::path::Path;

    fn change_ref(number: u64, subject: &str) -> ChangeRef {
        ChangeRef {
            host: FUCHSIA_HOST.into(),
            project: "fuchsia".into(),
            change_id: format!("I_{number}"),
            change_number: number,
            subject: subject.into(),
        }
    }

    fn empty_plan(guards: PlanGuards, excluded: Vec<ChangeRef>) -> RevertPlan {
        RevertPlan {
            topic: "revert-123456".into(),
            reason: "Reason for revert: test".into(),
            reverts: vec![planned_revert(FUCHSIA_HOST, 123456, None, Vec::new())],
            waves: Vec::new(),
            excluded_related_changes: excluded,
            guards,
        }
    }

    #[fuchsia::test]
    fn test_each_guard_blocks_upload_and_passes_with_its_flag() {
        let fetcher = MockFetcher::default();
        let base_opts = options(Path::new("/fuchsia"), TARGET_URL, true);

        // 1. [NoRollback]
        let plan = empty_plan(
            PlanGuards {
                no_rollback: vec![NoRollbackChange {
                    change: change_ref(101, "[NoRollback] Bump version"),
                    subject_tag: true,
                    justifications: vec!["Data format change".into()],
                }],
                ..Default::default()
            },
            Vec::new(),
        );
        let err = RevertExecutor::new(&fetcher).execute(&plan, &base_opts).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("--allow-no-rollback"), "{msg}");
        assert!(msg.contains("Data format change"), "{msg}");
        assert!(fetcher.call_log.lock().unwrap().is_empty());
        let mut opts = base_opts.clone();
        opts.allow_no_rollback = true;
        RevertExecutor::new(&fetcher).execute(&plan, &opts).unwrap();

        // 2. Open revert
        let plan = empty_plan(
            PlanGuards {
                open_reverts: vec![OpenRevertedChange {
                    change: change_ref(102, "Original"),
                    open_reverts: vec![change_ref(902, "Revert \"Original\"")],
                }],
                ..Default::default()
            },
            Vec::new(),
        );
        let err = RevertExecutor::new(&fetcher).execute(&plan, &base_opts).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("--allow-duplicate-revert"), "{msg}");
        assert!(msg.contains("/+/902"), "{msg}");
        assert!(fetcher.call_log.lock().unwrap().is_empty());
        let mut opts = base_opts.clone();
        opts.allow_duplicate_revert = true;
        RevertExecutor::new(&fetcher).execute(&plan, &opts).unwrap();

        // 3. Unverified revert lookup
        let plan = empty_plan(
            PlanGuards {
                unverified_reverts: vec![UnverifiedChange {
                    change: change_ref(103, "Unchecked"),
                    error: "HTTP 503".into(),
                }],
                ..Default::default()
            },
            Vec::new(),
        );
        let err = RevertExecutor::new(&fetcher).execute(&plan, &base_opts).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("--allow-duplicate-revert"), "{msg}");
        assert!(msg.contains("HTTP 503"), "{msg}");
        assert!(fetcher.call_log.lock().unwrap().is_empty());
        let mut opts = base_opts.clone();
        opts.allow_duplicate_revert = true;
        RevertExecutor::new(&fetcher).execute(&plan, &opts).unwrap();

        // 4. Pulled-in revert
        let plan = empty_plan(
            PlanGuards {
                pulled_in_reverts: vec![PulledInRevert {
                    change: change_ref(104, "Revert \"X\""),
                    pulled_in_by: "downstream conflict resolution",
                    reverts: "change 50".into(),
                }],
                ..Default::default()
            },
            Vec::new(),
        );
        let err = RevertExecutor::new(&fetcher).execute(&plan, &base_opts).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("--allow-reland"), "{msg}");
        assert!(msg.contains("--include"), "{msg}");
        assert!(fetcher.call_log.lock().unwrap().is_empty());
        let mut opts = base_opts;
        opts.allow_reland = true;
        RevertExecutor::new(&fetcher).execute(&plan, &opts).unwrap();
    }

    #[fuchsia::test]
    fn test_four_findings_at_once_reported_in_one_error_and_partial_overrides_narrow_it() {
        let plan = empty_plan(
            PlanGuards {
                no_rollback: vec![
                    NoRollbackChange {
                        change: change_ref(201, "[NoRollback] A"),
                        subject_tag: true,
                        justifications: Vec::new(),
                    },
                    NoRollbackChange {
                        change: change_ref(205, "Empty footer"),
                        subject_tag: false,
                        justifications: Vec::new(),
                    },
                ],
                open_reverts: vec![OpenRevertedChange {
                    change: change_ref(202, "B"),
                    open_reverts: vec![change_ref(902, "Revert B")],
                }],
                unverified_reverts: Vec::new(),
                pulled_in_reverts: vec![PulledInRevert {
                    change: change_ref(203, "Revert C"),
                    pulled_in_by: "downstream conflict resolution",
                    reverts: "change 99".into(),
                }],
            },
            vec![change_ref(204, "Stack child")],
        );
        let fetcher = MockFetcher::default();
        let opts = options(Path::new("/fuchsia"), TARGET_URL, true);

        // Dry-run warnings include all four sections and the combined refusal hint.
        let warn = format_warnings(&plan, &opts, true);
        assert!(warn.contains("(none given; subject tag only)"), "{warn}");
        assert!(warn.contains("Justification: (none given)\n"), "{warn}");
        assert!(warn.contains("--upload will be refused until you pass:"), "{warn}");
        assert!(warn.contains("--allow-no-rollback"), "{warn}");
        assert!(warn.contains("--allow-duplicate-revert"), "{warn}");
        assert!(warn.contains("--allow-reland"), "{warn}");
        assert!(warn.contains("--no-whole-stack"), "{warn}");

        // Without any flags: single error lists all 4 findings.
        let err = RevertExecutor::new(&fetcher).execute(&plan, &opts).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("4 safety check(s)"), "{msg}");
        assert!(msg.contains("[1]") && msg.contains("[4]"), "{msg}");
        assert!(msg.contains("No revert CLs were created."), "{msg}");

        // Passing a subset leaves only the unacknowledged checks.
        let mut partial = opts.clone();
        partial.no_whole_stack = true;
        partial.allow_no_rollback = true;
        let err = RevertExecutor::new(&fetcher).execute(&plan, &partial).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("2 safety check(s)"), "{msg}");
        assert!(!msg.contains("--allow-no-rollback"), "{msg}");
        assert!(msg.contains("--allow-duplicate-revert"), "{msg}");
        assert!(msg.contains("--allow-reland"), "{msg}");

        // Passing all flags succeeds and format_warnings shows acknowledgment lines.
        let mut all = partial;
        all.allow_duplicate_revert = true;
        all.allow_reland = true;
        let warn_all = format_warnings(&plan, &all, true);
        assert!(!warn_all.contains("--upload will be refused"), "{warn_all}");
        assert!(
            warn_all.contains("Proceeding because --allow-no-rollback was specified."),
            "{warn_all}"
        );
        RevertExecutor::new(&fetcher).execute(&plan, &all).unwrap();
    }

    #[fuchsia::test]
    fn test_sanitize_display_text_strips_control_chars_and_truncates() {
        assert_eq!(sanitize_display_text("safe\x1b[31mtext\rhidden", None), "safe [31mtext hidden");
        let long = "a".repeat(MAX_JUSTIFICATION_DISPLAY_CHARS + 25);
        let capped = sanitize_display_text(&long, Some(MAX_JUSTIFICATION_DISPLAY_CHARS));
        assert_eq!(capped.len(), MAX_JUSTIFICATION_DISPLAY_CHARS + 3);
        assert!(capped.ends_with("..."));
    }

    #[fuchsia::test]
    fn test_sanitize_display_text_replaces_bidi_and_line_separators() {
        for ch in [
            '\u{061C}', '\u{200E}', '\u{200F}', '\u{2028}', '\u{2029}', '\u{202A}', '\u{202B}',
            '\u{202C}', '\u{202D}', '\u{202E}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
        ] {
            let input = format!("a{ch}b");
            assert_eq!(sanitize_display_text(&input, None), "a b", "U+{:04X}", ch as u32);
        }
        assert_eq!(sanitize_display_text("naïve 日本", None), "naïve 日本");
    }

    #[fuchsia::test]
    fn test_collect_fails_closed_for_unnumbered_and_untracked_planned_reverts() {
        let fetcher = MockFetcher::default();
        let discovery = Discovery::new(&fetcher);
        let mut state = DiscoveryState::default();
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let mut p = planned_revert(FUCHSIA_HOST, 0, None, Vec::new());
        p.raw_message = format!("Revert \"X\"\n\nThis reverts commit {sha}.");

        let guards = collect(&discovery, &mut state, &[p]).unwrap();
        assert_eq!(guards.unverified_reverts.len(), 1);
        assert_eq!(guards.unverified_reverts[0].error, "missing Gerrit change number");
        assert_eq!(guards.pulled_in_reverts.len(), 1);
        assert_eq!(guards.pulled_in_reverts[0].pulled_in_by, "unknown discovery path");
    }
}
