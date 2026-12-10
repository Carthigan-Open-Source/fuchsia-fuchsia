// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

mod gerrit;
mod git;
mod graph;
mod jiri;
mod message;
mod revert;

use anyhow::Result;
use argh::FromArgs;
use revert::{RevertEngine, RevertOptions};

/// Revert a submitted Gerrit change and its dependent stack across Fuchsia repositories.
#[derive(FromArgs, Debug)]
struct Args {
    /// full Gerrit URL to the change (e.g. https://fuchsia-review.googlesource.com/c/fuchsia/+/123456)
    #[argh(positional)]
    gerrit_url: String,

    /// custom reason for revert in commit message
    #[argh(option, short = 'm')]
    reason: Option<String>,

    /// link to builder failure / test failure (e.g. go/bbid/... or https://ci.chromium.org/...)
    #[argh(option, short = 'f')]
    failure_link: Option<String>,

    /// associated bug / issue ID (e.g. 12345 or b/12345)
    #[argh(option, short = 'b')]
    bug: Option<String>,

    /// upload generated revert commits to Gerrit via Gerrit REST API with Rubber Stamper reviewer
    /// (without this flag, only the plan is printed)
    #[argh(switch)]
    upload: bool,

    /// preview the planned revert stack without calling the Gerrit revert API
    #[argh(switch)]
    dry_run: bool,

    /// apply Fuchsia-Auto-Submit +1 vote to created revert CLs (default: off)
    #[argh(switch)]
    auto_submit: bool,

    /// revert all merged descendant CLs in the Gerrit relation chain (stack), even if they
    /// do not physically conflict
    #[argh(switch)]
    whole_stack: bool,

    /// proceed with reverting only the planned CLs when other merged descendant CLs in the
    /// Gerrit relation chain are excluded
    #[argh(switch)]
    no_whole_stack: bool,

    /// additional Gerrit CL(s) (URL, change number, or Change-Id, optionally prefixed with
    /// `fuchsia:`, `turquoise-internal:` or `partner-fuchsia:`; repeatable or comma-separated)
    /// to include in the revert plan
    #[argh(option)]
    include: Vec<String>,

    /// maximum number of additional downstream CLs that conflict discovery may add to the
    /// revert plan (default: 3)
    #[argh(option, default = "revert::DEFAULT_MAX_DISCOVERED_CLS")]
    max_discovered_cls: usize,

    /// proceed with reverting planned CLs marked `[NoRollback]` (subject tag or `NoRollback:`
    /// footer)
    #[argh(switch)]
    allow_no_rollback: bool,

    /// proceed when a planned CL already has an open (unmerged) revert CL on Gerrit, or when that
    /// could not be checked, creating another revert
    #[argh(switch)]
    allow_duplicate_revert: bool,

    /// proceed when a CL pulled into the plan is itself a revert (reverting it re-lands the change
    /// it reverted)
    #[argh(switch)]
    allow_reland: bool,

    /// number of most recent local commits per repository scanned for `Depends-on` footers naming
    /// a planned CL (default: 2000; 0 disables the local scan; capped at 100,000)
    #[argh(option, default = "revert::DEFAULT_DEPENDS_ON_SCAN_DEPTH")]
    depends_on_scan_depth: usize,
}

fn main() -> Result<()> {
    let args: Args = argh::from_env();
    let engine = RevertEngine::new();
    let opts = RevertOptions {
        gerrit_url: args.gerrit_url,
        reason: args.reason,
        failure_link: args.failure_link,
        bug: args.bug,
        upload: args.upload,
        dry_run: args.dry_run,
        auto_submit: args.auto_submit,
        whole_stack: args.whole_stack,
        no_whole_stack: args.no_whole_stack,
        include: args.include,
        max_discovered_cls: args.max_discovered_cls,
        allow_no_rollback: args.allow_no_rollback,
        allow_duplicate_revert: args.allow_duplicate_revert,
        allow_reland: args.allow_reland,
        depends_on_scan_depth: args.depends_on_scan_depth,
        fuchsia_dir: None,
    };
    engine.run(opts)
}
