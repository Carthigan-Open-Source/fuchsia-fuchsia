---
name: fuchsia-gerrit-cli
description: >
  Guide for using the `fx gh` command-line interface to interact with Fuchsia
  Gerrit changes (CLs). Use when reading open changes, posting inline
  comments, replying to reviewer threads, managing draft comments, checking CI
  status with `pr checks`, triggering presubmit, updating CQ labels, managing
  automated Gerrit Flows (`pr flow`), or landing/merging CLs and patch stacks
  from the terminal. Do NOT use for performing automated code reviews (use
  /review instead).
---

# Fuchsia Gerrit CLI (fx gh)

## Overview

The `fx gh` tool provides a command-line interface for managing Gerrit code
reviews that matches the GitHub CLI (`gh`). Coding agents can leverage their
parametric knowledge of the `gh` tool to use `fx gh`.

`fx gh` provides Fuchsia specific logic for interacting with Gerrit code
reviews, and it is highly preferred to raw REST API calls. However, if `fx gh`
is NOT available in your environment (e.g., for external contributors), you may
safely fall back to using the Gerrit REST API via `curl`.

## Key Concepts and Differences

While the interface is the same as `gh`, it interacts with Gerrit. Here are the
key mappings and differences you need to know:

### 1. Pull Requests are Gerrit Changes (CLs)

- In `fx gh`, a "Pull Request" (PR) corresponds to a Gerrit Change (commonly
  referred to as a CL in Fuchsia).
- Commands like `fx gh pr list`, `fx gh pr view`, and `fx gh pr comment` work on
  Gerrit changes.

### 2. Identifying Changes

- `fx gh` works with Gerrit change IDs.
- You can use the numeric ID from the URL (e.g., `1569017` from
  `https://fuchsia-review.git.corp.google.com/c/fuchsia/+/1569017`).
- You can also use the `Change-Id` value from the commit message (e.g.,
  `Id102da53bb4ebe08aa599f1479650553fb3f118d`).
- **Important**: The `Change-Id` line in the commit message is critical for
  Gerrit to link subsequent commits back to the same code review. Do not remove
  or alter it unless intentionally creating a new change.

### 3. Gerrit Host Routing (Working Directory)

- `fx gh` infers the Gerrit host from the Git remote (or Cog repository)
  enclosing your current working directory. Running `fx gh` from the wrong
  repository routes to the wrong Gerrit host and returns `404 Not Found` (for
  example, running from `//` in a Jiri checkout hits
  `fuchsia-review.googlesource.com` for `tqr/` CLs, while running from the
  workspace root in a `fuchsia-cog-superproject` Cog workspace hits
  `turquoise-internal-review.googlesource.com` for `fxr/` CLs).
- Always run `fx gh` from the repository that owns the CL so both Gerrit host
  routing and Git-local commands (`pr create`, `pr checkout`, `pr cherry-pick`)
  work as expected (use relative `scripts/fx` paths if `fx` is not on `$PATH`):
  - **`fxr/` (`fuchsia.git`)**: run from `//` in a Jiri checkout (`./scripts/fx
    gh ...`), or from `fuchsia/` in a `fuchsia-cog-superproject` Cog workspace
    (`./scripts/fx gh ...`).
  - **`tqr/` (`vendor/google`)**: run from `vendor/google` (`../../scripts/fx gh
    ...` in Jiri, or `../../fuchsia/scripts/fx gh ...` in Cog).
  - **`tqr/` (`integration`)**: run from `integration` (`../scripts/fx gh ...`).

### 4. Command Specifics

#### `pr list`

- **Assignee vs Reviewer**: Gerrit does not have a direct equivalent to GitHub's
  "assignee". The `-a, --assignee` flag is mapped to filter by **reviewer** in
  Gerrit.
- To filter by author/owner, use the `--author` flag.
- **Advanced Searching**: The `--search` flag allows access to all of Gerrit's
  advanced search functionality.
  - **Search Operators**: Common and useful Gerrit operators include:
    - `message:` / `subject:`: Match keywords or patterns (e.g.,
      `message:"fixing a bug"` or `message:^.*regex.*`) in the commit message or
      subject.
    - `file:` / `path:`: Match affected files by exact path or regex (e.g.,
      `file:src/main.rs` or `file:^.*\.rs`).
    - `owner:`, `reviewer:`, `cc:`: Match based on users involved in the CL.
    - `age:`: Filter by the time since the last update (e.g., `age:2d`,
      `-age:1w`).
    - `has:`: Filter by properties like `has:unresolved`, `has:draft`.
    - `is:`: Filter by state or properties like `is:open`, `is:wip`,
      `is:mergeable`.
    - `label:`: Match by label votes (e.g., `label:Code-Review+2`).
    - See https://gerrit-review.googlesource.com/Documentation/user-search.html
      for complete documentation.
  - **Direct Query Pass-Through**: The search string is appended directly to the
    Gerrit REST API query, fully supporting explicit boolean operations (`AND`,
    `OR`, `NOT`), grouping parentheses, and negation (e.g., `-is:wip`).
  - **Combination With Flags**: Any flags supplied alongside `--search` (like
    `--author` or `--label`) are joined with a space (implicitly acting as an
    `AND` in Gerrit search syntax).
  - **Important Caveat (`--state`)**: By default, `status:open` is prepended to
    the search query. If you use custom status operators (e.g., `status:merged`
    or `status:abandoned`) within `--search`, they will conflict and yield no
    results. **Workaround**: Pass `--state=all` along with `--search` to take
    full control over the status filter.

#### `pr comment`

- **Threading and Replying to Comments**: When posting a comment with `--path`
  and `--line`, the tool automatically detects existing threads on that line and
  replies to the latest comment. You do **not** need to manage thread IDs
  manually.
- If there are multiple independent threads on the same line, the tool replies
  to the one with the most recent activity.
- **Example**: To reply to a review comment on line 42 of `src/foo.cc`:

  ```bash
  fx gh pr comment 1569017 --path src/foo.cc --line 42 -m "Done. Fixed as suggested." --resolved
  ```

- **Draft Comments**: You can use the `--draft` flag to save a comment as a
  draft on Gerrit without immediately publishing it:

  ```bash
  fx gh pr comment 1569017 --path src/foo.cc --line 42 -m "WIP fix coming" --draft
  ```

  If you need to post multiple comments, you must use the `--draft` flag for
  each comment, and then publish them all at once.

- **Comment Scope & Flag Requirements (`--path` / `--line`)**:
  - **Inline comments & thread replies**: Require **both** `--path <file>` and
    `--line <N>` (`--line` without `--path` fails client-side). Sets `side:
    REVISION`, enables automatic thread matching, and stages as a draft by
    default unless `--publish` is passed.
  - **File-level comments**: `--path <file>` without `--line` stages a
    file-level draft by default (unless `--publish` is passed) and matches
    existing file-level threads on that file.
  - **Patchset-level comments & drafts**: Omitting **both** `--path` and
    `--line` publishes a change-level comment immediately unless `--draft` is
    passed. Passing `--draft` without `--path`/`--line` (or `--path
    "/PATCHSET_LEVEL"` without `--line`) saves a patchset-level draft. Never
    combine `--path "/PATCHSET_LEVEL"` with `--line` (Gerrit rejects this with
    `400 Bad Request`).

- **Debugging `400 Bad Request` Errors on Drafts**:
  - `fx gh` prints Gerrit's HTTP error response body (up to 2 KiB) on failed
    requests; check the returned message before retrying. Common causes on
    `/revisions/<rev>/drafts` include:
    - **Comment validation on public Gerrit**: `fuchsia-review.googlesource.com`
      rejects draft bodies containing restricted internal terms. Run `fx
      lint-terms --message-file <body_file>` (when available) before staging
      drafts on `fxr/` CLs.
    - **Invalid location**: Passing `--path "/PATCHSET_LEVEL"` with `--line` (or
      `--line` without `--path`, which fails client-side).
    - **Patchset mismatch**: Ensure `--patchset <N>` matches the thread's
      patchset when replying.

- **Draft Behavior & Accumulation**:
  - Gerrit treats each `fx gh pr comment ... --draft` invocation as creating a
    new draft comment entity. It does not overwrite previous drafts on that
    thread.
  - **Never post placeholder text** (e.g., `-m "test"`) with `--draft`, as it
    creates a real draft on the reviewer's thread that persists until manually
    deleted in the Gerrit Web UI.

- **Patchset Targeting When Replying (CRITICAL)**:
  - By default, `--patchset current` is assumed.
  - If a reviewer commented on an earlier patchset (e.g., comments left on
    Patchset 16, but the CL has advanced to Patchset 19), attempting to create
    an in-thread draft with `--patchset current` will fail with **`400 Bad
    Request`** because the thread exists on the earlier revision.
  - **Always pass `--patchset <N>`** matching the patchset where the reviewer's
    comment was posted when replying:

    ```bash
    fx gh pr comment 1822933 --patchset 16 --path src/tests/foo.py --line 97 -F /tmp/reply.txt --draft --resolved
    ```

- **Multiline & Formatted Comments (`-F`)**:
  - For comments containing markdown formatting, code snippets, backticks, or
    newlines, always write the response to a temporary file and pass `-F
    <body_file_path>` instead of `-m "..."` to prevent shell quoting bugs and
    argument truncation.

- **CRITICAL**: When responding to comments on a Gerrit code review, you MUST
  reply within the specific comment thread using the `--path` and `--line` flags
  of `fx gh pr comment`. Do NOT leave a top-level unthreaded comment unless
  explicitly requested.

#### `pr edit` and `pr review`

- **Approving a Change**: To add a `Code-Review+2` vote, use `fx gh pr review
  <id> --approve`.
- **Triggering CQ (Commit Queue) and Landing Changes**: To set Gerrit labels
  like `Commit-Queue+1`, `Commit-Queue+2`, or `Fuchsia-Auto-Submit+1`, use the
  `edit` subcommand with the `--add-label` flag.
  - **Example**: `fx gh pr edit <id> --add-label Commit-Queue+1`
  - **Do NOT start `Commit-Queue+1` automatically on upload** unless explicitly
    requested by the user.
  - **Patch Stacks (`Commit-Queue+1`)**: For a stack of dependent CLs, **only
    trigger `Commit-Queue+1` on the first and last CLs in the stack**, rather
    than on every intermediate CL. Because each commit in a stack includes its
    parent commits in its Git tree, testing the first and last patches validates
    the stack without putting excessive load on CQ or exhausting per-user LUCI
    CV run quota.
  - **Landing Changes (Never Force-Submit)**: **NEVER** call the Gerrit
    `/submit` REST endpoint (`POST /a/changes/<id>/submit`) directly to merge
    changes; always land via `Commit-Queue+2` or `Fuchsia-Auto-Submit+1`.
    Calling `/submit` directly bypasses CQ and force-submits the CL under the
    user's account. In the rare event that a force submit is necessary, it
    **always** requires explicit user approval first.

#### `pr flow` (Gerrit Flows)

- Use Gerrit Flows to automate follow-up actions on a CL when a condition is met
  (for example, adding reviewers or setting `Fuchsia-Auto-Submit+1` once
  `label:Presubmit-Verified+1` passes). See the `gerrit-flows` skill for full
  details, including `gob-curl` REST API usage for working outside a Fuchsia
  checkout or creating sequential multi-stage pipelines.
- **Do NOT start `Commit-Queue+1` on upload** when attaching flows unless the
  user explicitly asks to start CQ.
- **Inline flags on `pr create` and `pr edit`**:
  - `--reviewer-on-presubmit <email[,email...]>` (`pr create`) /
    `--add-reviewer-on-presubmit <email[,email...]>` (`pr edit`)
    (comma-separated or repeatable): Adds reviewer(s) once
    `label:Presubmit-Verified+1` is satisfied.
  - `--autosubmit-on-presubmit`: Votes `Fuchsia-Auto-Submit+1` once
    `label:Presubmit-Verified+1` is satisfied.
  - `--autosubmit-on-submittable`: Votes `Fuchsia-Auto-Submit+1` once
    `is:submittable` is satisfied.
  - `--dryrun-at <time>`: Schedules a `Commit-Queue+1` dry run at the specified
    time (for example, `--dryrun-at "Today at 20:00"`, defaulting to
    `America/Los_Angeles` unless `in <timezone>` is specified).
  - `--flow-when <cond>`, `--flow-add-reviewer <email[,email...]>`, `--flow-vote
    <Label+Score[,Label+Score...]>` (comma-separated or repeatable): Configures
    custom flow stages (`--flow-when` defaults to `label:Presubmit-Verified+1`
    when omitted).
- **Dedicated `pr flow` subcommands** (`fx gh pr flow create`, `list`, and
  `delete`): Use the `gerrit-flows` skill, which is the canonical reference for
  these subcommands and their options.

#### `pr checks`

- **Viewing Check Status**: To see the status of CI checks and failing bots for
  a Gerrit change, use `fx gh pr checks <id>`. This command provides the
  detailed logs and failure reasons needed to debug failing checks.

#### `pr cherry-pick`

- **Cherry-picking a CL**: To fetch and apply a Gerrit change to your current
  local Git branch, use `fx gh pr cherry-pick <id>`.

### 5. Uploading Changes

- In Cog workspaces, use `fx gh pr create --title "[title]"` (optionally with
  `--reviewer-on-presubmit <email>` / `--autosubmit-on-presubmit`).
- In standard Git checkouts, you can use `fx gh pr create` or normal `git push`
  commands (`git push origin HEAD:refs/for/main`). `fx gh pr create` pushes to
  `refs/for/<current branch>`, so run it from a detached `HEAD` (the default in
  a Jiri checkout) or a branch named after the target branch (`main`). From a
  local feature branch, use `git push origin HEAD:refs/for/main` instead.
- With `--title`, `fx gh pr create` commits your uncommitted changes as a new
  commit; without it, it uploads the current `HEAD` commit.
- Do **not** set `Commit-Queue+1` automatically on upload unless requested.

## Usage Examples

- View a change: `fx gh pr view 1569017`
- List open changes: `fx gh pr list --author me`
- Comment on a specific line: `fx gh pr comment 1569017 --path src/foo.cc --line
  42 -m "Looks good"`
- Mark a CL for CQ dry-run: `fx gh pr edit 1569017 --add-label Commit-Queue+1`
- Add reviewer after presubmit passes and auto-submit once submittable: `fx gh
  pr edit 1569017 --add-reviewer-on-presubmit user@google.com
  --autosubmit-on-submittable`
- Cherry-pick a change locally: `fx gh pr cherry-pick 1569017`
- View check status: `fx gh pr checks 1569017`
