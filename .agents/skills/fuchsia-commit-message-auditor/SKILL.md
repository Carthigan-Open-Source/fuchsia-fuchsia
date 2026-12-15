---
name: fuchsia-commit-message-auditor
description: >
  Drafts, audits, validates, and commits Fuchsia Git commit messages following
  the Fuchsia commit message style guide. Use when writing, editing, or
  auditing commit messages or preparing a Git commit. Do NOT use for reviewing
  code logic or diffs (use /review instead).
---

# Commit message auditor and diff matcher

The canonical content and formatting rules live in
[`docs/contribute/commit-message-style-guide.md`][style-guide] (and presubmit
options in [`docs/development/source_code/commit_message_options.md`][options]).
Read `docs/contribute/commit-message-style-guide.md` before drafting or
auditing a commit message.

Follow this 5-step workflow to prepare, audit, and commit changes.

## Step 1: Code Formatting & Diff Hygiene

1.  **Format Code**: Run from the repository root (or pass explicit files)
    before staging:

    ```bash
    fx format-code
    # Or: fx format-code --files=path/to/file1.cc,path/to/file2.rs
    ```

2.  **Lint Code**: Run static analysis linters across modified files and apply
    automated fixes before staging:

    ```bash
    fx lint --fix
    # Or: fx lint --fix --files=path/to/file1.cc,path/to/file2.rs
    ```

3.  **Explicit Staging**: Stage only the intended files explicitly by path:

    ```bash
    git add path/to/file1.cc path/to/file2.rs
    ```

    - **NEVER** use catch-all staging (`git add .`, `git add -A`, `git add -u`,
      `git commit -a`).
    - In multi-repo workspaces, execute git commands in the target repository
      root (e.g., `//` or `//vendor/google`).
4.  **Diff Hygiene**: Inspect `git diff --staged` and `git status --short`
    (without `-uno`, which hides untracked files) to ensure only intended
    changes are staged and no temporary files remain in the working tree:
    - **Accidentally Staged Files**: If scratch scripts, temporary files
      (`.tmp`, `.log`), or unrelated files were staged, unstage them (and remove
      any temporary files):

     ```bash
     git restore --staged path/to/unwanted_file
     rm -f path/to/temporary_file
     ```

    - **No Debug Code**: Strip debug prints (e.g., `printf("DEBUG_PRINT_TRAP")`)
      and temporary logging from staged code.
    - **No Gratuitous Churn**: Avoid unrelated comment/docstring rewording or
      purely stylistic variable renames.

## Step 2: Draft Commit Message to Scratch File

Important: Always draft and edit commit messages in a scratch file in your
designated scratch directory (e.g., `/tmp/commit_msg_<workspace_or_id>.txt`,
never inside the repository or a shared `/tmp/commit_msg.txt` on multi-session
hosts) using native file tools (e.g., `write_to_file`). NEVER use shell commands
(`echo`, `cat << 'EOF'`, heredocs, redirection) or CLI flags (`-m`, `--text`).

### Formatting & Content Rules

Follow [`docs/contribute/commit-message-style-guide.md`][style-guide] for
subject, body, and footer style. In addition:

```none
[component] Imperative summary line under 50 chars

Summarize the resulting behavior and why it is needed in concise, direct
engineering prose. Wrap body lines at 72 characters.

Bug: 123456
Test: fx test commit_msg_checker_test
```

- **Summary ceiling:** Stay within 50 characters if possible and 65 characters
  hard limit (`Revert`, `Reland`, `fixup!`, `squash!`, and `amend!` prefixes are
  exempt). Never end line 1 with a period or include issue tags on line 1.
- **Tone & net state:** Use direct, professional engineering prose without
  robotic buzzwords, nominalization bloat, or parallelism breaks. Narrate the
  net change relative to the parent commit (`<commit>^`), using `add`/`create`
  for newly introduced files (`status A`) rather than `update`. Omit procedural
  commentary (such as "Ran fx lint" or "All files staged") and never include `DO
  NOT SUBMIT`.
- **Command output and code blocks:** If including sample command output or code
  blocks in the body, indent by 4 spaces and copy output verbatim from an actual
  command execution rather than fabricating it.
- **Footers (unwrapped lines; follow `AGENTS.md` for issue footers and
  `Change-Id:` preservation):**
  - `Test:` (optional, human-only): Include only concrete automated test targets
    or manual verification genuinely performed in this session (formatting and
    diagnostics like `--list` or `git status` are not tests; never fabricate or
    write `Test: None` / `TODO`). Keep each `Test:` line unwrapped and use
    multiple `Test:` lines for multiple suites.
  - `Multiply:` (optional): Do not add unsolicited `Multiply:` footers unless
    requested or needed to deflake a flaky test.
  - `Change-Id:` (new commits): Omit on new commits so Gerrit's commit hook adds
    it (never pass `--no-verify`).

## Step 3: Semantic Intent-to-Diff Audit

Inspect state efficiently in a single tool call:

- **For uncommitted / staged changes**: Run `git diff --staged --stat -p` to
  inspect the touched files summary and code diff at once.
- **For an existing commit on HEAD**: Run `git show --stat HEAD` to inspect the
  commit message, metadata footers, touched file summary, and code diff at once.

Cross-check the diff against your draft scratch file:

1.  **Diff → Narrative (Conciseness & Scope)**:
    - Does the message succinctly summarize the resulting behavior and intent of
      the staged diff rather than narrating prior state, unchanged behavior, or
      enumerating individual hunks or test cases?
    - Are touched files described with verbs matching git status (`add`/`create`
      for `A`, `update`/`modify` for `M`)?
    - Is the patch cleanly scoped to a single logical change without unrelated
      refactors?
2.  **Narrative -> Diff (Factual Support & Veracity)**:
    - Is every factual claim, bug fix, and behavioral explanation backed by the
      staged code?
    - Does the prose stay in plain language without reciting internal
      implementation details or symbols outside external/user-facing interfaces?
    - No ghost claims (unhandled edge cases or unadded features mentioned in
      text).
    - Component names match touched files in `git diff --stat` (no
      overgeneralized subsystem claims).
    - Any `Test:` line describes actual automated, manual, or ad-hoc
      verification performed in this session. Diagnostic queries (like `--list`
      or `status`) and formatting tools are not tests.

## Step 4: Mechanical Lint Check (Pre-Commit)

Warning: Mechanical commit-message linters are line-length and footer checkers
only, NOT semantic reviewers. Passing the linter (`exit code 0`) only proves
lines are wrapped and tags are not duplicated. It CANNOT verify whether your
claims match the diff, whether tests actually ran, or whether debug noise was
staged. You MUST complete the Semantic Intent Audit in Step 3 before running
`git commit`.

Validate your draft scratch file before committing (`commit_msg_checker.py` is
registered in `fx lint` as the `commit_msg` SHAC check for committed changes via
`fx lint --only=commit_msg`, but pre-commit validation of an uncommitted
`<scratch_file>` invokes `scripts/shac/commit_msg_checker.py` directly because
SHAC's `commit_msg` check inspects committed git history and `fx lint` treats
arguments after `--` as file path filters):

```bash
./scripts/fuchsia-vendored-python scripts/shac/commit_msg_checker.py \
  --strict --message-file <scratch_file>
```

Note: For a read-only audit of a pre-existing commit on `HEAD` without amending,
run `fx lint --only=commit_msg` (or `./scripts/fuchsia-vendored-python
scripts/shac/commit_msg_checker.py --strict` to exit non-zero on warnings).

`fx lint --only=commit_msg` / `commit_msg_checker.py --strict` validates:

- First line summary length (<= 65 characters)
- Body line wrapping (<= 72 characters)
- No duplicate `Change-Id` footers
- No duplicate `TAG` or `CONV` metadata tags

If the linter reports warnings or errors, edit your draft scratch file and
re-run Step 4 until clean.

## Step 5: Execute Commit or Amend

### Initial Commit

```bash
git commit -F <scratch_file> && rm -f <scratch_file>
```

### Amending Existing Commit / Rebase

1.  **Inspect & Preserve Metadata**: Run `git show --stat HEAD` to inspect the
    existing commit message and diff. Retain existing `Change-Id: I...` (must
    remain the final line) and existing `Bug:` tags in `<scratch_file>`.
2.  **Lint Draft**:

    ```bash
    ./scripts/fuchsia-vendored-python scripts/shac/commit_msg_checker.py \
      --strict --message-file <scratch_file>
    ```

3.  **Stage & Amend**:

    ```bash
    git add <explicit_modified_files>
    git commit --amend -F <scratch_file> && rm -f <scratch_file>
    ```

    (If currently in an interactive rebase: `GIT_EDITOR=true git rebase
    --continue`)

4.  **Completion**: Once `git commit` or `git commit --amend` succeeds, the task
    is finished. Do not re-run `fx lint`, `fx format-code`, or redundant log
    queries post-commit.

[options]: /docs/development/source_code/commit_message_options.md
[style-guide]: /docs/contribute/commit-message-style-guide.md
