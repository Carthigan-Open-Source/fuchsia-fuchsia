---
name: fx-revert
description: >
  Orchestrates pure server-side reverts of submitted Fuchsia Gerrit CLs and
  multi-CL or cross-repository stacks using `fx revert`. Use when asked to
  revert a submitted CL, unblock a broken build or test regression, or audit a
  revert for hidden semantic or cross-repo dependencies. Don't use for local
  uncommitted edits, cherry-picks, or code reviews.
---

# Revert submitted CLs with fx revert

Always revert submitted Gerrit CLs using `fx revert <gerrit_url>` (or
`./scripts/fx revert` inside a worktree) -- never local `git revert` + `jiri
upload`, which omits Gerrit's server-side `revert_of` metadata and prevents
Rubber Stamper approval. If the target URL is an automated roll commit, resolve
its `Original-Reviewed-on` (or `Original-Original-Reviewed-on`) footer to the
underlying CL first; `fx revert` does not unwrap roll commits.

## Workflow

1.  **Preview first (`--dry-run` is the default):**

    ```posix-terminal
    fx revert <gerrit_url> --dry-run
    ```

    `fx revert` reads local Git history in memory (no `jiri update` or clean
    working tree needed) and automatically discovers `submitted_together` peers,
    physically conflicting later CLs, and cross-repository `Depends-on`
    dependents, planning topological waves.

2.  **Triage relation-chain warnings (do not guess):** If `fx revert` warns
    about excluded merged descendant CLs in the Gerrit relation chain, inspect
    each listed CL (`git show <sha>` or `fx gh pr view`) to check for semantic
    coupling (imports, helpers, types, configs):

    - All descendants depend on the culprit: pass `--whole-stack`.
    - Only a subset depend on the culprit: pass `--include <cl1>,<cl2>
      --no-whole-stack`.
    - Descendants are independent (e.g. docs/unrelated): pass
      `--no-whole-stack`.

3.  **Static semantic check outside the relation chain (no local build
    needed):** Inspect the culprit CL's diff (`git show <sha>`) for
    added/changed symbols, functions, classes, FIDL/manifest entries, or
    defaults. Search across repositories (`rg` / `jiri grep`) for later commits
    outside the stack that depend on them:

    - For coupled later CLs in the **same** repository, pass `--include
      <cl_number>`.
    - For coupled later CLs in a **different** repository without a `Depends-on`
      footer, do not pass them via `--include` (they would land in Wave 1 with
      no ordering edge); revert them first and wait for them to merge before
      reverting the culprit.

4.  **Re-verify expanded plans, then upload:** Whenever you add `--whole-stack`
    or `--include`, re-run `--dry-run` (without `--no-whole-stack` if adding
    `--include`) to check for newly expanded conflicts, waves, or excluded
    descendants before uploading. Confirm before uploading unless the caller
    already authorized uploading and submitting.

    ```posix-terminal
    fx revert <gerrit_url> \
      -m "<reason>" -f "<failure_link>" -b "<bug_id>" \
      --upload --auto-submit [stack/include flags]
    ```

    Pass `--auto-submit` when authorized to submit immediately -- especially for
    multi-wave or cross-repository reverts, where Wave 1 must merge before Wave
    2 is created. Multi-wave `--upload` polls Gerrit every 15s (up to 30 min per
    wave), so run it with a long command timeout. If it times out or fails while
    earlier-wave revert CLs are still open, do **not** blindly re-run `fx revert
    --upload` (open reverts are not skipped and retrying creates duplicates);
    inspect the printed CL URLs and wait for them to merge or abandon them
    first.
