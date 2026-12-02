// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Revert plan execution against the Gerrit REST API (creating reverts and setting reviewers and
//! labels).

use anyhow::{Context, Result, anyhow};
use std::collections::HashMap;

use super::{AUTO_SUBMIT_LABEL, RUBBER_STAMPER_REVIEWER, RevertOptions, RevertPlan};
use crate::gerrit::GerritFetcher;

#[derive(Debug)]
pub struct RevertExecutor<'a, F: GerritFetcher> {
    fetcher: &'a F,
}

impl<'a, F: GerritFetcher> RevertExecutor<'a, F> {
    pub fn new(fetcher: &'a F) -> Self {
        Self { fetcher }
    }

    pub fn execute(&self, plan: &RevertPlan, opts: &RevertOptions) -> Result<()> {
        if opts.whole_stack && opts.no_whole_stack {
            return Err(anyhow!("Cannot specify both --whole-stack and --no-whole-stack"));
        }
        if !plan.excluded_related_changes.is_empty() && !opts.whole_stack && !opts.no_whole_stack {
            let mut msg = format!(
                "Refusing to upload: {} merged descendant CL(s) in the Gerrit relation chain (stack) were excluded because they do not physically conflict:\n",
                plan.excluded_related_changes.len()
            );
            for rel in &plan.excluded_related_changes {
                msg.push_str(&format!(
                    "  - {} : [{}] \"{}\"\n",
                    rel.gerrit_url(),
                    rel.project,
                    rel.subject
                ));
            }
            msg.push_str(
                "Inspect these CLs for semantic dependencies, then re-run with `--whole-stack`, `--include <cl1>,<cl2> --no-whole-stack`, or `--no-whole-stack`.",
            );
            return Err(anyhow!("{msg}"));
        }

        if plan.reverts.is_empty() {
            println!("==> No reverts to execute.");
            return Ok(());
        }
        let [item] = plan.reverts.as_slice() else {
            return Err(anyhow!(
                "Uploading a revert plan with {} changes is not supported yet. Please revert these changes manually.",
                plan.reverts.len()
            ));
        };

        let change_ref = if item.original_change_number != 0 {
            item.original_change_number.to_string()
        } else {
            item.original_change_id.clone()
        };

        println!("\n==> Creating revert of change {} on {}...", change_ref, item.host);
        let message = item.revert_message(&plan.reason, &[]);
        let rev_cl = self
            .fetcher
            .revert_single(&item.host, &change_ref, Some(&message), Some(&plan.topic))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::test_util::{commit_files, require_git};
    use crate::revert::test_util::{
        FUCHSIA_HOST, MockFetcher, TARGET_URL, change, compute_plan, init_checkout, options,
        plan_ids, separate_submission_stack_setup,
    };

    #[fuchsia::test]
    fn test_multi_change_submission_is_planned_as_one_cluster() {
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
        let opts = options(temp_dir.path(), url, true);
        let plan = compute_plan(&fetcher, &opts).unwrap();
        assert_eq!(plan_ids(&plan), vec![vec!["I_top".to_string(), "I_base".to_string()]]);
        assert_eq!(plan.waves[0].clusters.len(), 1);

        // Uploading multi-change plans is not supported yet.
        let err = RevertExecutor::new(&fetcher).execute(&plan, &opts).unwrap_err();
        assert!(format!("{err}").contains("not supported yet"), "{err:#}");
        assert!(fetcher.revert_single_calls.lock().unwrap().is_empty());
        assert!(fetcher.post_review_calls.lock().unwrap().is_empty());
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
}
