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
Read `docs/contribute/commit-message-style-guide.md` before drafting or auditing
a commit message.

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

State the motivating context, resulting behavior, and any non-obvious
rationale in concise, direct engineering prose. Wrap body lines at
72 characters.

Bug: 123456
Test: fx test commit_msg_checker_test
```

- **Summary ceiling & specificity:** Stay within 50 characters if possible and
  65 characters hard limit (`Revert`, `Reland`, `fixup!`, `squash!`, and
  `amend!` prefixes are exempt). Avoid vague verbs (`Align`, `Update`,
  `Improve`, `Refactor`, `Clean up`, bare `Fix`) unless paired with the specific
  behavior changed. Never end line 1 with a period or include issue tags on line
  1.
- **Body targets & inline readability:** Keep the body proportional to the
  change: omitted or `0 to 25` words (trivial), `~40 to 100` words in 1 to 2
  paragraphs (standard), or longer with brief bullets for complex changes (do
  not drop motivating context, behavioral edge cases, or testing caveats just to
  hit a word target). Apply readability inline while drafting (no separate
  rewrite pass): `<= 20` words per sentence, Flesch-Kincaid grade `<= 10` on
  prose (excluding domain nouns and footers), imperative mood in the subject,
  present tense in the body (`"Evicts stale entries"`, not `"will evict"` or
  `"entries are now evicted"`), active voice, positive framing, and no
  first-person pronouns (`I`, `we`, `our`).
- **Banned filler, Markdown & code tokens:** Narrate the net change relative to
  the parent commit (`<commit>^`), using `add`/`create` for new files (`status
  A`). Omit procedural commentary (`"Ran fx lint"`, `"All files staged"`) and
  never include `DO NOT SUBMIT`. Ban meta-openers (`This CL...`, `In this
  commit...`, `Previously...`), weak hedges (`should properly`, `helps ensure`,
  `attempts to`), vague adverbs (`properly`, `cleanly`, `appropriately`,
  `seamlessly`, `robustly`), polite fluff, rhetorical questions, exclamation
  marks, em or en dashes as clause connectors, raw Markdown (`#` headings,
  `**bold**` headers, tables), boilerplate headers (`Effect:`, `before ->
  after`, `Unchanged:`, `Follow-ups:`, `Remaining gaps:`), and external roadmap
  phases (`Phase 1`, `Phase 2`). Cap inline code spans at `<= 2` per sentence.
- **Writing mechanics:** Use parentheses only for acronym definitions or brief
  references; spell out `and` (no `&`; use `+` only in numeric deltas like `+41
  ms`); write `for example`, `that is`, and `and so on` instead of `e.g.`,
  `i.e.`, and `etc.`; put a space between numerals and units (`5 s`, `10 MB`,
  except `%` as in `17%`); use the serial comma, sentence case for labels,
  `might` for possibility, and `may` only for permission.
- **Grounding, revisions & confidentiality:** Ground motivation in the task,
  linked bug, or code (ask rather than inventing it). On public `fuchsia`
  changes, keep internal URLs, private repository paths, and confidential
  codenames out of the message. Update the message when revisions change the
  approach, keeping edits minimal on existing CLs unless a reviewer asks or code
  changes invalidate a claim.
- **Command output and code blocks:** Indent by 4 spaces and copy verbatim from
  an actual command execution rather than fabricating output.
- **Footers (follow the style guide and `AGENTS.md` for contiguous unwrapped
  colon trailers, `NO_IFTTT=` placement, issue footers, and `Change-Id:`
  preservation):**
  - `Test:` (optional, human-only): Include only concrete automated tests or
    manual verification actually executed in this session (formatting and
    diagnostics like `--list` or `git status` are not tests). Omit `Test:`
    completely when no verification command was executed in this session; never
    invent or guess `Test:` commands, and never write `Test: None` or `TODO`. On
    message-only amends (when no code changed), preserve existing `Test:` lines
    instead of dropping them.
  - `Multiply:` (optional): Omit unsolicited `Multiply:` footers unless
    requested or needed to deflake a flaky test.
  - `Change-Id:`: Omit on new commits so Gerrit's commit hook adds it (never
    pass `--no-verify`).

## Step 3: Semantic Intent-to-Diff Audit

Inspect state in a single tool call: `git diff --staged --stat -p` (uncommitted
or staged) or `git show --stat -p HEAD` (existing commit on `HEAD`).

Cross-check the diff against your draft scratch file:

1.  **Diff -> Narrative (Conciseness, Style & Scope)**:
    - Satisfies [`docs/contribute/commit-message-style-guide.md`][style-guide]
      and Step 2's formatting, content, and readability rules (concrete
      imperative subject verb, upfront motivation and resulting behavior,
      high-bar rationale only, no banned filler or boilerplate, prose default).
    - Verbs match git status (`add`/`create` for `A`, `update`/`modify` for `M`)
      and scope stays on one logical change.
2.  **Narrative -> Diff (Factual Support, Trailers & Confidentiality)**:
    - Every factual claim, bug fix, and behavioral explanation is backed by the
      diff, with no ghost claims and component names matching `git diff --stat`.
    - Follows Step 2's plain-language, inline-code, and public-host
      confidentiality rules, and the style guide's trailer placement rules
      (preserving `Change-Id:` last on existing or amended commits).
    - When authoring or amending commits with code changes, every `Test:` line
      matches a verification command actually executed in this session (omit
      `Test:` otherwise; see Step 2). On message-only amends (when no code
      changed), existing `Test:` lines may be preserved.
3.  **Review Severity Calibration (`COMMIT_MSG` findings)**:
    - Report **blocking** findings only for materially false claims, undisclosed
      behavioral changes, diff-narration walls hiding intent, broken footer
      parsing or a missing `Change-Id:` on existing or amended commits, or
      public-host confidential leaks.
    - Treat style, brevity, and wording refinements as non-blocking suggestions.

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
