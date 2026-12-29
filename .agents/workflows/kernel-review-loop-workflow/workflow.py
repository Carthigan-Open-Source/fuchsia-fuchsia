# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Jetski Dynamic Workflow: Gated /kernel-review -> fix -> review loop.

Runs zircon/skills/kernel-review/SKILL.md in default `gated` short-circuiting
mode against HEAD, feeds any blocking or invasive findings into a persistent
fixer agent (which updates code, runs formatting/tests, and amends HEAD), and
repeats with a fresh reviewer each round until either:
  1. A full (non-short-circuited) review completes with READY,
  2. A full (non-short-circuited) review completes with zero [INVASIVE]
     findings (when `stop_on_local_only` is true, the default),
  3. Oscillation, a rubric conflict, or a stalled repeat finding is detected
     (via exact Git tree-hash cycle checks, structured finding-key overlap,
     fixer conflict reporting, and a cheap `flash` Loop Monitor), or
  4. `max_rounds` is reached (escalating remaining findings to the caller).
"""

import os
import subprocess

MAX_DIFF_CHARS = 4000

REVIEW_SCHEMA = {
    "type": "object",
    "properties": {
        "verdict": {
            "type": "string",
            "enum": [
                "READY",
                "NEEDS_FIXES_SHORT_CIRCUITED",
                "NEEDS_FIXES_FULL",
            ],
        },
        "stopped_after_tier": {
            "anyOf": [
                {"type": "string"},
                {"type": "integer"},
            ],
            "description": (
                "1, 2, 3 (or '1', '2', '3'), or 'complete' matching "
                "kernel_review_gate.json."
            ),
        },
        "steps_run": {
            "type": "array",
            "items": {"type": "string"},
        },
        "steps_skipped_short_circuit": {
            "type": "array",
            "items": {"type": "string"},
        },
        "invasive_count": {"type": "integer", "minimum": 0},
        "local_count": {"type": "integer", "minimum": 0},
        "finding_keys": {
            "type": "array",
            "items": {
                "type": "object",
                "properties": {
                    "step": {
                        "type": "string",
                        "description": (
                            "Originating step ID (e.g. '1', '2', '3a', '3b', "
                            "'4a', '4b', '5', '6', '7', '8')."
                        ),
                    },
                    "file": {"type": "string"},
                    "symbol": {
                        "type": "string",
                        "description": (
                            "Function, type, section, or line anchor."
                        ),
                    },
                    "severity": {
                        "type": "string",
                        "enum": ["INVASIVE", "LOCAL"],
                    },
                    "summary": {"type": "string"},
                },
                "required": ["step", "file", "symbol", "severity", "summary"],
            },
            "description": (
                "Structured key per surviving actionable finding for repeat "
                "and cross-step oscillation detection (exclude items from the "
                "trailing Step 9 chain-filter audit section)."
            ),
        },
        "findings_markdown": {
            "type": "string",
            "description": (
                "Deduplicated surviving actionable findings tagged [INVASIVE] "
                "/ [LOCAL] with file paths, line numbers, and concrete "
                "remediation steps (exclude items from the trailing Step 9 "
                "chain-filter audit section)."
            ),
        },
        "gate_json_path": {
            "type": "string",
            "description": "Path to scratch/kernel_review_gate.json if written.",
        },
        "chain_index_path": {
            "type": "string",
            "description": (
                "Concrete absolute path to scratch/chain_index.json if written."
            ),
        },
    },
    "required": [
        "verdict",
        "stopped_after_tier",
        "invasive_count",
        "local_count",
        "finding_keys",
        "findings_markdown",
    ],
}

FIX_SCHEMA = {
    "type": "object",
    "properties": {
        "summary": {
            "type": "string",
            "description": "Concise summary of fixes applied and tests run.",
        },
        "new_head": {
            "type": "string",
            "description": "Resulting git rev-parse HEAD after amending.",
        },
        "conflicts": {
            "type": "array",
            "items": {"type": "string"},
            "description": (
                "Any findings that directly contradict an earlier round's fix "
                "(do not flip-flop; record the rubric conflict here instead)."
            ),
        },
        "deferred_items": {
            "type": "array",
            "items": {"type": "string"},
            "description": "Any findings intentionally deferred with rationale.",
        },
    },
    "required": ["summary", "new_head"],
}

MONITOR_SCHEMA = {
    "type": "object",
    "properties": {
        "status": {
            "type": "string",
            "enum": [
                "progressing",
                "oscillating",
                "conflicting_rubrics",
                "stalled",
            ],
        },
        "conflicting_steps": {
            "type": "array",
            "items": {"type": "string"},
            "description": (
                "Step IDs in tension (e.g. ['3b', '5'] or ['3b', '4a'])."
            ),
        },
        "evidence": {
            "type": "string",
            "description": (
                "Concrete evidence from the round ledger and inter-round diffs."
            ),
        },
        "recommended_resolution": {
            "type": "string",
            "description": (
                "Actionable tie-break question or next step for the human."
            ),
        },
    },
    "required": ["status", "evidence", "recommended_resolution"],
}


def _git_output(repo_root, *git_args):
    return subprocess.check_output(
        ["git", "-C", repo_root, *git_args],
        text=True,
    ).strip()


def _resolve_workspace_root(wf_args):
    root = wf_args.get("workspace_root")
    if root:
        return os.path.abspath(root)
    workspaces = globals().get("WORKSPACES") or ()
    if workspaces:
        return os.path.abspath(workspaces[0])
    return os.getcwd()


def _build_knobs_text(wf_args, chain_index_path=None):
    lines = ["- Review mode: `gated` (short-circuit at Gates 1-3)."]
    if wf_args.get("skip_build", False):
        lines.append("- Build and test (Step 2): skip build/test.")
    else:
        arches = wf_args.get("extra_arches") or []
        arch_note = f" (also include: {', '.join(arches)})" if arches else ""
        lines.append(f"- Build and test (Step 2): enabled{arch_note}.")
    effort = wf_args.get("upstream_effort", "standard")
    lines.append(f"- Upstream Fuchsia review effort (Step 4a): `{effort}`.")
    perf = wf_args.get("perf", "none")
    lines.append(f"- Performance and codegen (Step 5): `{perf}`.")
    chain = wf_args.get("chain", "auto")
    if chain == "none":
        lines.append('- Chain awareness (Step 9): `"no chain"` (disabled).')
    elif chain_index_path:
        lines.append(
            "- Chain awareness (Step 9): reuse pre-fetched chain index at "
            f"`{chain_index_path}` (do not re-run discover after amending HEAD)."
        )
    elif chain == "local":
        lines.append('- Chain awareness (Step 9): `"local chain only"`.')
    else:
        lines.append("- Chain awareness (Step 9): `auto`.")
    return "\n".join(lines)


def _norm_key(item):
    return (
        str(item.get("step", "")).strip().lower(),
        str(item.get("file", "")).strip(),
        str(item.get("symbol", "")).strip().lower(),
    )


def _analyze_overlaps(ledger, current_keys):
    """Detects exact repeat findings and cross-step tug-of-war on a symbol."""
    prior_same = {}
    prior_loc = {}
    for entry in ledger:
        r_idx = entry["round"]
        for fk in entry.get("finding_keys") or []:
            step, path, sym = _norm_key(fk)
            if not path:
                continue
            prior_same.setdefault((step, path, sym), []).append(
                (r_idx, fk.get("summary", ""))
            )
            prior_loc.setdefault((path, sym), []).append(
                (r_idx, step, fk.get("summary", ""))
            )

    repeated = []
    cross_step = []
    for fk in current_keys or []:
        step, path, sym = _norm_key(fk)
        if not path:
            continue
        if (step, path, sym) in prior_same:
            prev = prior_same[(step, path, sym)]
            repeated.append(
                f"Step {step} on `{path}` ({sym}) reappeared "
                f"(previously in round(s) {[p[0] for p in prev]}): "
                f"{fk.get('summary', '')}"
            )
        elif (path, sym) in prior_loc:
            other_steps = [
                (r, s, msg)
                for (r, s, msg) in prior_loc[(path, sym)]
                if s != step
            ]
            if other_steps:
                cross_step.append(
                    f"Cross-step overlap on `{path}` ({sym}): Step {step} now "
                    f"flags '{fk.get('summary', '')}' after earlier "
                    + ", ".join(
                        f"Round {r} Step {s} ('{msg}')"
                        for (r, s, msg) in other_steps
                    )
                )
    return repeated, cross_step


def _format_round_ledger(ledger):
    if not ledger:
        return ""
    lines = [
        "Cumulative prior round ledger (do NOT flip-flop against prior fixes):"
    ]
    for entry in ledger:
        lines.append(
            f"- Round {entry['round']} (`{entry['head'][:12]}`, "
            f"tree `{entry['tree'][:12]}`): `{entry['verdict']}` "
            f"(stopped after `{entry['stopped_after_tier']}`)"
        )
        for fk in entry.get("finding_keys") or []:
            lines.append(
                f"  * [{fk.get('severity', '?')}][Step {fk.get('step', '?')}] "
                f"`{fk.get('file', '')}` ({fk.get('symbol', '')}): "
                f"{fk.get('summary', '')}"
            )
        if entry.get("fix_summary"):
            lines.append(
                f"  * Fix -> `{entry['fix_head'][:12]}`: {entry['fix_summary']}"
            )
        if entry.get("conflicts"):
            lines.append(f"  * Conflicts noted: {entry['conflicts']}")
    return "\n".join(lines)


def _format_summary_markdown(
    history, stop_reason, final_review, repo_root, escalation_notes
):
    lines = [
        "# Kernel Review Loop Summary",
        "",
        f"- **Repository**: `{repo_root}`",
        f"- **Outcome**: `{stop_reason}`",
        f"- **Final verdict**: `{final_review['verdict']}` "
        f"(stopped after: `{final_review['stopped_after_tier']}`, "
        f"invasive: `{final_review['invasive_count']}`, "
        f"local: `{final_review['local_count']}`)",
        "",
        "| Round | Commit | Tree | Verdict | Stopped After | Invasive | Local |",
        "| :--- | :--- | :--- | :--- | :--- | ---: | ---: |",
    ]
    for item in history:
        lines.append(
            f"| {item['round']} | `{item['head'][:12]}` | "
            f"`{item['tree'][:12]}` | `{item['verdict']}` | "
            f"`{item['stopped_after_tier']}` | "
            f"{item['invasive_count']} | {item['local_count']} |"
        )
    if escalation_notes:
        lines.extend(["", "## Loop Monitor / Escalation Details", ""])
        lines.extend(escalation_notes)
    if final_review.get("findings_markdown"):
        lines.extend(
            [
                "",
                "## Final Review Findings",
                "",
                final_review["findings_markdown"].strip(),
            ]
        )
    return "\n".join(lines)


def _create_coder_agent(workspace_root, repo_root, agents_md_path, coder_type):
    fx_bin = os.path.join(workspace_root, "scripts", "fx")
    return agent(
        prompt=(
            f"You are the persistent Zircon code fixer operating in "
            f"`{workspace_root}` (owning repo: `{repo_root}`).\n"
            f"Before editing, read `{agents_md_path}` (and "
            f"`{workspace_root}/zircon/skills/cpp-to-rust-rubric/SKILL.md` "
            "when working on C++-to-Rust ports) so fixes follow all Zircon "
            "authoring invariants.\n"
            "For every fix round:\n"
            "1. Apply surgical, in-tree fixes for the reported findings.\n"
            "2. Anti-oscillation rule: If a new finding directly contradicts "
            "a fix you applied in an earlier round (for example, Step 5 "
            "codegen vs. Step 3b babeldiff parity or Step 4a simplification), "
            "do NOT flip-flop back; record the tension in `conflicts` instead "
            "so the loop can escalate to the human.\n"
            "3. Wrap all added .rs/.cc/.h lines to <= 100 chars (including "
            f"comments, strings, and macro bodies), then run `{fx_bin} "
            f"format-code` and `{fx_bin} lint` from the owning repo root "
            f"(`{repo_root}`).\n"
            f"4. Run targeted build/test verification (and `{fx_bin} bazel "
            "shutdown` when builds finish).\n"
            "5. Amend HEAD cleanly (`git commit --amend`, not a new stacked "
            "commit, preserving any existing `Change-Id:` footer; update the "
            "commit message only if Step 1 flagged commit message issues) and "
            "confirm `git status --porcelain` is empty.\n"
            "6. NEVER upload to Gerrit or modify files outside the active "
            "checkout."
        ),
        role="Zircon Fixer",
        type_name=coder_type,
        workspace="inherit",
    )


async def _run_workflow(wf_args):
    workspace_root = _resolve_workspace_root(wf_args)
    repo_rel = wf_args.get("repo") or "."
    repo_root = (
        workspace_root
        if repo_rel == "."
        else os.path.abspath(os.path.join(workspace_root, repo_rel))
    )
    max_rounds = int(wf_args.get("max_rounds", 3))
    coder_type = wf_args.get("coder_type") or "self"
    stop_on_local_only = bool(wf_args.get("stop_on_local_only", True))
    saved_chain_index_path = None
    skill_path = os.path.join(
        workspace_root, "zircon", "skills", "kernel-review", "SKILL.md"
    )
    agents_md_path = os.path.join(workspace_root, "zircon", "AGENTS.md")

    phase("Pre-flight Check")
    if not os.path.isfile(skill_path):
        raise RuntimeError(f"kernel-review skill not found at {skill_path}")

    dirty = _git_output(repo_root, "status", "--porcelain")
    if dirty:
        raise RuntimeError(
            f"Working tree at {repo_root} is dirty before Round 1. "
            "Commit or stash uncommitted changes first so /kernel-review can "
            "evaluate HEAD cleanly:\n" + dirty
        )

    head = _git_output(repo_root, "rev-parse", "HEAD")
    tree = _git_output(repo_root, "rev-parse", "HEAD^{tree}")
    commit_msg = _git_output(repo_root, "log", "-1", "--format=%B", "HEAD")
    seen_trees = {tree: 1}
    seen_states = {(tree, commit_msg): 1}
    log(
        f"Starting kernel-review-loop-workflow on {repo_root} @ {head[:12]} "
        f"(tree={tree[:12]}, max_rounds={max_rounds}, coder_type={coder_type}, "
        f"stop_on_local_only={stop_on_local_only})"
    )

    coder = None
    history = []
    ledger = []
    round_diffs = []
    escalation_notes = []
    stop_reason = "max_rounds_reached"
    final_review = None

    for round_idx in range(1, max_rounds + 1):
        head = _git_output(repo_root, "rev-parse", "HEAD")
        head_parents = _git_output(
            repo_root, "show", "-s", "--format=%P", "HEAD"
        )
        tree = _git_output(repo_root, "rev-parse", "HEAD^{tree}")
        commit_msg = _git_output(repo_root, "log", "-1", "--format=%B", "HEAD")
        phase(f"Round {round_idx}: Gated /kernel-review ({head[:12]})")

        ledger_text = _format_round_ledger(ledger)
        ledger_block = (
            f"\n{ledger_text}\n\n"
            "Important anti-oscillation rule for re-reviews: inspect the "
            "cumulative prior round ledger above. Do NOT ask to revert a fix "
            "made in an earlier round unless it introduced a correctness or "
            "soundness bug; if two rubrics genuinely conflict (e.g. codegen "
            "vs. babeldiff parity), explicitly note the rubric tension in "
            "your finding summary.\n"
            if ledger_text
            else ""
        )

        knobs_text = _build_knobs_text(wf_args, saved_chain_index_path)
        review_prompt = (
            f"Run `/kernel-review` against commit `{head}` in `{repo_root}` "
            f"(Fuchsia checkout root: `{workspace_root}`).\n\n"
            f"Read and follow `{skill_path}` end-to-end with these knobs:\n"
            f"{knobs_text}\n"
            f"{ledger_block}\n"
            "Do NOT modify files or leave the working tree dirty. Return the "
            "structured result matching `scratch/kernel_review_gate.json` "
            "(verdict, stopped_after_tier, steps_run, "
            "steps_skipped_short_circuit, invasive_count, local_count, "
            "finding_keys, findings_markdown, gate_json_path, and the concrete "
            "absolute chain_index_path if written). Populate `finding_keys` "
            "and `findings_markdown` strictly from surviving actionable "
            "findings (never include items from the trailing Step 9 "
            "chain-filter audit section)."
        )
        review = await agent(
            review_prompt,
            schema=REVIEW_SCHEMA,
            role=f"Kernel Reviewer (Round {round_idx})",
            type_name="self",
            workspace="inherit",
        )
        final_review = review
        if saved_chain_index_path is None and (
            candidate_chain_path := review.get("chain_index_path")
        ):
            if (
                isinstance(candidate_chain_path, str)
                and os.path.isabs(candidate_chain_path)
                and os.path.isfile(candidate_chain_path)
            ):
                saved_chain_index_path = candidate_chain_path
            else:
                log(
                    f"Ignoring invalid chain_index_path from Round {round_idx}: "
                    f"{candidate_chain_path!r}"
                )

        verdict = review["verdict"]
        stopped_tier = str(review["stopped_after_tier"]).strip().lower()
        inv_count = int(review["invasive_count"])
        loc_count = int(review["local_count"])
        finding_keys = review.get("finding_keys") or []
        history.append(
            {
                "round": round_idx,
                "head": head,
                "tree": tree,
                "verdict": verdict,
                "stopped_after_tier": stopped_tier,
                "invasive_count": inv_count,
                "local_count": loc_count,
            }
        )
        log(
            f"Round {round_idx} result: verdict={verdict}, "
            f"stopped_after={stopped_tier}, invasive={inv_count}, "
            f"local={loc_count}, keys={len(finding_keys)}"
        )

        review_dirty = _git_output(repo_root, "status", "--porcelain")
        review_head = _git_output(repo_root, "rev-parse", "HEAD")
        if review_dirty or review_head != head:
            stop_reason = "reviewer_mutated_repo"
            escalation_notes.extend(
                [
                    f"- **Reviewer left repository modified after Round "
                    f"{round_idx}**: expected clean `HEAD` `{head[:12]}`, "
                    f"found `{review_head[:12]}` "
                    f"(dirty={bool(review_dirty)}).",
                    *(
                        [
                            f"  * `git status --porcelain`:\n"
                            f"```\n{review_dirty}\n```"
                        ]
                        if review_dirty
                        else []
                    ),
                ]
            )
            log(
                f"Stopping loop: reviewer mutated {repo_root} after Round "
                f"{round_idx} (expected clean {head[:12]}, got "
                f"{review_head[:12]}, dirty={bool(review_dirty)})"
            )
            break

        is_full = (
            verdict != "NEEDS_FIXES_SHORT_CIRCUITED"
            and stopped_tier == "complete"
        )
        if is_full and verdict == "READY" and inv_count == 0:
            stop_reason = "converged_ready"
            break
        if is_full and stop_on_local_only and inv_count == 0:
            stop_reason = "converged_local_only"
            break
        if round_idx == max_rounds:
            stop_reason = "max_rounds_reached"
            break

        # Layer 2 & 3: Overlap analysis + cheap `flash` Loop Monitor on Round >= 2.
        repeated, cross_step = _analyze_overlaps(ledger, finding_keys)
        if repeated or cross_step:
            log(
                f"Overlap signals detected in Round {round_idx}: "
                f"repeated={len(repeated)}, cross_step={len(cross_step)}"
            )
        if round_idx >= 2:
            phase(f"Round {round_idx}: Loop Monitor (oscillation check)")
            monitor_prompt = (
                "You are a lightweight Loop Monitor checking whether an "
                "iterative `/kernel-review` -> fix -> review loop is making "
                "forward progress or oscillating/conflicting between rubrics.\n\n"
                f"### Prior Round Ledger\n{ledger_text}\n\n"
                f"### Inter-Round Diffs\n"
                + ("\n\n".join(round_diffs) or "(none)")
                + f"\n\n### Current Round ({round_idx}) Review\n"
                f"- Verdict: `{verdict}`, stopped_after: `{stopped_tier}`\n"
                f"- Deterministic repeat signals: {repeated or 'none'}\n"
                f"- Deterministic cross-step overlap signals: "
                f"{cross_step or 'none'}\n"
                f"- Findings:\n{review['findings_markdown']}\n\n"
                "Classify status as:\n"
                "- `progressing`: New findings are distinct and moving the "
                "commit forward.\n"
                "- `oscillating`: The loop is alternating back and forth "
                "between two versions or undoing earlier fixes.\n"
                "- `conflicting_rubrics`: Two different review steps (e.g. "
                "Step 3b babeldiff parity vs. Step 5 codegen or Step 4a "
                "simplification) are making contradictory demands on the same "
                "code.\n"
                "- `stalled`: The exact same unresolved issue keeps recurring "
                "without meaningful progress."
            )
            monitor = await agent(
                monitor_prompt,
                schema=MONITOR_SCHEMA,
                role=f"Loop Monitor (Round {round_idx})",
                type_name="self",
                workspace="inherit",
                model="flash",
            )
            log(
                f"Loop Monitor Round {round_idx}: status={monitor['status']} "
                f"conflicting_steps={monitor.get('conflicting_steps') or []}"
            )
            if monitor["status"] != "progressing":
                stop_reason = f"monitor_{monitor['status']}"
                escalation_notes.extend(
                    [
                        f"- **Monitor status**: `{monitor['status']}` "
                        f"(Round {round_idx})",
                        f"- **Conflicting steps**: "
                        f"{monitor.get('conflicting_steps') or 'n/a'}",
                        f"- **Evidence**: {monitor['evidence']}",
                        f"- **Recommended resolution**: "
                        f"{monitor['recommended_resolution']}",
                    ]
                )
                break

        phase(f"Round {round_idx}: Fix findings & amend HEAD")
        gate3_deferred_perf = (
            (wf_args.get("perf", "none") != "none")
            and not is_full
            and stopped_tier == "3"
        )
        if not stop_on_local_only:
            fix_scope = (
                "Address all [INVASIVE] and [LOCAL] findings reported in this "
                "round."
            )
        elif gate3_deferred_perf:
            fix_scope = (
                "Address all [INVASIVE] findings and all code-modifying "
                "[LOCAL] findings reported in this round so Gate 3 can clear "
                "and Step 5 performance analysis can run."
            )
        else:
            fix_scope = (
                "Address all [INVASIVE] findings and any straightforward "
                "[LOCAL] findings reported in this round."
            )
        fix_prompt = (
            f"Round {round_idx} `/kernel-review` of commit `{head}` returned "
            f"`{verdict}` (stopped after: `{stopped_tier}`, "
            f"invasive={inv_count}, local={loc_count}).\n\n"
            f"{fix_scope}\n"
            "If any finding contradicts a fix you applied in an earlier round, "
            "do NOT revert it blindly; record it in `conflicts` instead.\n\n"
            f"### Findings\n\n{review['findings_markdown']}\n\n"
            "After fixing, formatting, and verifying builds/tests, amend HEAD "
            "so `git status --porcelain` is clean and return `summary`, "
            "`new_head`, and any `conflicts`."
        )
        if coder is None:
            coder = _create_coder_agent(
                workspace_root, repo_root, agents_md_path, coder_type
            )
        fix_result = await coder(fix_prompt, schema=FIX_SCHEMA)
        conflicts = fix_result.get("conflicts") or []

        # Deterministic Git Verification Gate before starting the next review.
        post_dirty = _git_output(repo_root, "status", "--porcelain")
        new_head = _git_output(repo_root, "rev-parse", "HEAD")
        new_parents = _git_output(
            repo_root, "show", "-s", "--format=%P", "HEAD"
        )
        parents_changed = new_parents != head_parents
        if (
            post_dirty
            or parents_changed
            or (new_head == head and not conflicts)
        ):
            log(
                f"Git verification gate triggered after Round {round_idx}: "
                f"dirty={bool(post_dirty)}, head_changed={new_head != head}, "
                f"parents_changed={parents_changed}"
            )
            repair_prompt = (
                "Git verification gate failed after your fix turn:\n"
                f"- Previous HEAD: `{head}` (parents: `{head_parents}`)\n"
                f"- Current HEAD: `{new_head}` (parents: `{new_parents}`)\n"
                f"- `git status --porcelain`:\n{post_dirty or '(clean)'}\n\n"
                "Please ensure your edits are applied, formatted, and amended "
                "into HEAD cleanly (using `git commit --amend`, not a stacked "
                "commit, so HEAD parents remain unchanged and the working tree "
                "is clean), or clean up any partial edits and record why no "
                "edit was made in `conflicts`."
            )
            fix_result = await coder(repair_prompt, schema=FIX_SCHEMA)
            conflicts = fix_result.get("conflicts") or conflicts
            post_dirty = _git_output(repo_root, "status", "--porcelain")
            new_head = _git_output(repo_root, "rev-parse", "HEAD")
            new_parents = _git_output(
                repo_root, "show", "-s", "--format=%P", "HEAD"
            )
            parents_changed = new_parents != head_parents

        gate_failed = (
            bool(post_dirty)
            or parents_changed
            or (new_head == head and not conflicts)
        )
        new_tree = _git_output(repo_root, "rev-parse", "HEAD^{tree}")
        new_msg = _git_output(repo_root, "log", "-1", "--format=%B", "HEAD")
        ledger.append(
            {
                "round": round_idx,
                "head": head,
                "tree": tree,
                "verdict": verdict,
                "stopped_after_tier": stopped_tier,
                "finding_keys": finding_keys,
                "fix_head": new_head,
                "fix_summary": fix_result["summary"],
                "conflicts": conflicts,
            }
        )

        if conflicts:
            stop_reason = "fixer_reported_rubric_conflict"
            escalation_notes.extend(
                [
                    f"- **Fixer reported rubric conflict in Round {round_idx}** "
                    "(refused to flip-flop):",
                    *[f"  * {c}" for c in conflicts],
                ]
            )
            if gate_failed:
                escalation_notes.append(
                    "- **Warning**: working tree was left dirty or HEAD "
                    "parents changed during conflict exit "
                    f"(dirty={bool(post_dirty)}, "
                    f"parents_changed={parents_changed})."
                )
            log(f"Stopping loop: fixer reported conflicts: {conflicts}")
            break

        if gate_failed:
            stop_reason = "fixer_did_not_update_head"
            escalation_notes.append(
                f"- **Git verification gate failed in Round {round_idx}**: "
                f"dirty={bool(post_dirty)}, head_changed={new_head != head}, "
                f"parents_changed={parents_changed}."
            )
            log(
                "Stopping loop: fixer left working tree dirty, created a "
                "stacked commit instead of amending, or left HEAD unchanged."
            )
            break

        # Layer 1: Exact Git tree / commit-state cycle detection (zero tokens).
        state_key = (new_tree, new_msg)
        if state_key in seen_states:
            prev_round = seen_states[state_key]
            if new_tree == tree:
                stop_reason = (
                    f"oscillation_exact_state_repeat_round_{prev_round}"
                )
                escalation_notes.append(
                    f"- **Exact commit-state cycle detected**: Round "
                    f"{round_idx} fix produced tree `{new_tree[:12]}` and an "
                    f"identical commit message already seen in Round "
                    f"{prev_round}. Stopping before re-running review."
                )
            else:
                stop_reason = (
                    f"oscillation_exact_tree_repeat_round_{prev_round}"
                )
                escalation_notes.append(
                    f"- **Exact tree-hash cycle detected**: Round {round_idx} "
                    f"fix produced tree `{new_tree[:12]}`, which is "
                    f"byte-for-byte identical to Round {prev_round}'s tree. "
                    "Stopping before re-running review."
                )
            log(
                f"Exact commit-state oscillation detected: {new_tree[:12]} "
                f"already seen in Round {prev_round}."
            )
            break
        if new_tree != tree and new_tree in seen_trees:
            prev_round = seen_trees[new_tree]
            stop_reason = f"oscillation_exact_tree_repeat_round_{prev_round}"
            escalation_notes.append(
                f"- **Exact tree-hash cycle detected**: Round {round_idx} fix "
                f"reverted tree to `{new_tree[:12]}`, which is byte-for-byte "
                f"identical to Round {prev_round}'s tree. Stopping before "
                "re-running review."
            )
            log(
                f"Exact tree oscillation detected: {new_tree[:12]} already "
                f"seen in Round {prev_round}."
            )
            break
        seen_trees.setdefault(new_tree, round_idx + 1)
        seen_states[state_key] = round_idx + 1

        inter_diff = _git_output(repo_root, "diff", head, new_head)
        if not inter_diff and new_msg != commit_msg:
            inter_diff = "(commit-message-only amend; tree unchanged)"
        elif len(inter_diff) > MAX_DIFF_CHARS:
            inter_diff = (
                inter_diff[:MAX_DIFF_CHARS] + "\n... (diff truncated) ..."
            )
        round_diffs.append(
            f"#### Round {round_idx} Fix Diff (`{head[:12]}` -> "
            f"`{new_head[:12]}`)\n```diff\n{inter_diff}\n```"
        )
        log(
            f"Round {round_idx} fix amended HEAD: {head[:12]} -> "
            f"{new_head[:12]} (tree {tree[:12]} -> {new_tree[:12]})"
        )

    phase("Summary Report")
    summary_md = _format_summary_markdown(
        history, stop_reason, final_review, repo_root, escalation_notes
    )
    log(summary_md)
    print(summary_md)


await _run_workflow(globals().get("args") or {})
