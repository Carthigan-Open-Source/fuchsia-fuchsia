# `fx revert`

`fx revert` is a host tool that automatically orchestrates pure reverts of
submitted Gerrit changes and multi-CL / cross-repository stacks across Fuchsia
repositories (e.g. `fuchsia.git` and `vendor/google`).

It generates authentic Gerrit server-side reverts via Gerrit's REST API,
ensuring that **Rubber Stamper** (`rubber-stamper@appspot.gserviceaccount.com`)
automatically recognizes the reverts and approves them with `Bot-Commit +1` /
`Code-Review +2`.

---

## Features

- **Multi-CL & Cross-Repo Dependency Resolution**: Traces `submitted_together`
  submission groups, cross-repo and same-repo `Depends-on` footers (by
  `Change-Id`, change number, or Gerrit URL), and intra-repo git ancestry to
  build a complete dependency graph. Changes that depend on the reverted change
  (reverse `Depends-on`, discovered via both Gerrit search and a bounded local
  `git log` scan) and atomic cross-repo pairs are reverted with it; one-way
  prerequisites that landed earlier are not. Changes that already have a
  **merged** active revert on Gerrit are skipped (open/unmerged reverts are
  never skipped).
- **Local Jiri Workspace Mapping**: Maps each Gerrit project and host to its
  local repository in the Jiri checkout (including `fx-worktree` checkouts),
  rejecting projects from mismatched hosts and paths outside the checkout.
- **State-Invisible Remote Fetching**: Queries the current tip of the change's
  branch on `origin` and fetches any missing objects by SHA without a refmap,
  so no refs, reflogs, `FETCH_HEAD`, or other user-visible repository state is
  modified. Falls back to the local copy of the change's branch when the
  remote is unreachable.
- **In-Memory Conflict Simulation**: Simulates the planned revert stack
  in-memory using `git merge-tree` (no working-tree, index, or ref
  modifications) on top of the up-to-date branch tip to verify conflict-free
  execution before making any API calls.
- **Automatic Downstream Conflict Discovery**: Detects later commits (within
  the 50 most recent commits touching the conflicting files) and pulls in the
  minimal set needed to make the revert apply cleanly (bounded by
  `--max-discovered-cls`). Self-canceling pairs of a later commit and its exact
  revert are ignored.
- **Pre-Upload Safety Gates**: Evaluates every planned CL before any mutating
  Gerrit call, printing all findings as warnings in `--dry-run` and refusing
  `--upload` in a single consolidated error until each active gate is
  explicitly acknowledged:
  - **Relation Chain (Stack) Gate**: Queries Gerrit's `/related` chain to
    detect merged descendant CLs that landed in separate submissions without
    physical conflicts (`--whole-stack`, `--no-whole-stack`, or
    `--include <cls> --no-whole-stack`).
  - **`[NoRollback]` Guard**: Scans commit subjects (with `Revert`/`Reland`
    wrapper parity) and `NoRollback:` / `No-Rollback-Justification:` footers
    across the full revert plan, surfacing justifications and blocking
    `--upload` unless `--allow-no-rollback` is passed. (Note: batched roll
    commits can still hide a `[NoRollback]` change.)
  - **Open-Revert Deduplication**: Checks for existing open (`NEW`) reverts on
    Gerrit (and flags failed lookups as unverified), blocking `--upload` unless
    `--allow-duplicate-revert` is passed. (Note: an open revert created between
    planning and upload is not caught.)
  - **Unintended Reland Guard**: Detects revert CLs pulled into the plan
    automatically (by conflict discovery, `submitted_together`, `Depends-on`, or
    `--whole-stack`) whose revert would re-land an earlier change, blocking
    `--upload` unless `--allow-reland` is passed or the CL is named explicitly
    via `--include`.
- **Topological Wave Sequencing**: For multi-repository or multi-submission
  stacks, partitions reverts into topological waves ($W_0, W_1, \dots$) and
  waits for preceding waves to merge before triggering dependent waves.
  Transient Gerrit errors while polling are tolerated; abandoned reverts abort
  execution. Without `--auto-submit`, the tool prints a reminder and waits for
  each preceding wave's CLs to be submitted manually.
- **`revert_submission` vs. `revert`**: Submission clusters containing several
  changes (or submissions spanning several clusters) are reverted atomically
  via Gerrit's `/revert_submission` endpoint; all other changes are reverted
  individually via `/revert`. A submission is also reverted change by change,
  in dependency order, when one of its changes is part of an atomic cross-repo
  pair or already has a revert on Gerrit that `/revert_submission` would
  duplicate. A peer with a merged revert is skipped (only the remaining
  changes are reverted). A peer with an open (unmerged) revert stays in the
  plan: `--upload` is refused unless `--allow-duplicate-revert` is passed, in
  which case every change of the submission, including that peer, is reverted
  individually via `/revert`.
- **Atomic Pair Linking**: The reverts of atomic cross-repo `Depends-on` pairs
  are created in the same wave and linked with `Depends-on` footers
  referencing each other (the revert created first is updated once its
  partner exists). Rubber Stamper and `Fuchsia-Auto-Submit` are only requested
  once every revert CL of the wave has been created and linked.
- **Rubber Stamper & Auto-Submit Integration**: Adds Rubber Stamper as a
  reviewer and optionally applies `Fuchsia-Auto-Submit +1` for hands-off tree
  unblocking.
- **Structured Commit Messages**: Properly formats standard Gerrit revert
  metadata including `Reason for revert:`, `Failure Link:`, and `Bug:`
  references.

---

## Installation & Setup

`fx revert` is a Bazel-only `fx` host tool: it is registered in
`//tools/devshell/fx_host_tools.json` and built on demand the first time it is
run (and whenever its sources change), so no `fx set` or `fx build` step is
required.

To build the tool explicitly:

```bash
fx bazel build --config=host //tools/revert:fx_revert
```

---

## Repository Impact & Requirements

`fx revert` reads local Git repositories to plan and simulate reverts, while
the reverts themselves are created through Gerrit's REST API. It never
modifies any user-visible repository state:

- **Running from a Fuchsia checkout**: `fx revert` must be run from within a
  Fuchsia checkout or `fx-worktree`. It locates the checkout via
  `$FUCHSIA_DIR` (or by searching upward from the current directory for
  `.jiri_manifest` / `.jiri_root`) and uses `jiri project` to locate the local
  Git repository for each Gerrit project.
- **Branch, working tree, and local commits**: You do **not** need to be on
  `origin/main`, and uncommitted edits, staged changes, local branches, a
  detached `HEAD`, or local commits have no effect on the tool. All
  simulations run in memory against the target branch tip using
  `git merge-tree --write-tree`.
- **Up-to-date vs. lagging checkouts**: You do **not** need to run
  `jiri update` or `git fetch` beforehand. `fx revert` queries `origin`
  (`git ls-remote`) for the current tip of the change's target branch and
  fetches any missing commit objects directly by SHA with an empty refmap
  (`--refmap=` and `--no-write-fetch-head`). If `origin` cannot be reached
  (e.g. offline), it prints a warning and falls back to the local copy of the
  change's branch: `origin/main`, `jiri/head`, or `HEAD` for `main`, and
  `origin/<branch>` or the local `<branch>` for any other branch (e.g.
  `releases/f30`). If the branch is not available locally, the tool fails
  instead of simulating against `main`. In that case, `jiri update` is only
  required if the reverted commit itself is missing from local history (or
  is newer than the local branch). When offline, conflict simulation and
  downstream conflict discovery only see commits present in the local
  fallback ref.
- **Local `Depends-on` history scan**: In addition to Gerrit search, `fx revert`
  runs a read-only `git log --max-count=<N>` scan over recent commits in each
  planned repository (at its resolved branch tip) and known cross-repo peers
  (`fuchsia`, `vendor/google` at their local branch tips without network
  fetches) to catch reverse `Depends-on` references (including numeric and URL
  forms). Reverse dependents that reference a CL only by change number or URL
  and lie outside the scan window (`--depends-on-scan-depth`, default 2000) are
  not found automatically.
- **Root commits and shallow clones**: Reverting an initial (root) commit, or
  a commit whose parent is missing from a shallow clone, is rejected. Run
  `git fetch --unshallow` or `jiri update` to fetch the missing history.
- **Gerrit credentials**: Gerrit requests are authenticated with `gob-curl`
  when it is installed. Otherwise `fx revert` prints a warning and falls back
  to plain `curl` with `~/.netrc` and `~/.gitcookies`; requests to internal
  hosts or authenticated endpoints may fail without valid cookies.
- **Repository state after running**: User-visible repository state is
  completely untouched. Fetching by SHA with `--refmap=`,
  `--no-write-fetch-head`, and automatic maintenance disabled never modifies
  `HEAD`, `FETCH_HEAD`, local or remote-tracking refs (`refs/heads/*`,
  `refs/remotes/*`, `refs/tags/*`), reflogs, `packed-refs`, the Git index, or
  the working tree, and never triggers `jj` colocation imports. Only
  content-addressed Git objects are added under `.git/objects/`.

---

## Usage

### 1. Dry Run (Preview Plan)
Always preview the revert plan and dependency waves before executing. Running
without `--upload` only prints the plan (dry-run mode is the default):

```bash
fx revert <gerrit_url> --dry-run
```

Example:
```bash
fx revert https://fuchsia-review.googlesource.com/c/fuchsia/+/1783117 \
  -m "Reverting suspect CL due to builder failure of core.arm64-debug" \
  -f "go/bbid/8672361213915190673" \
  -b "12345" \
  --dry-run
```

### 2. Execute Pure Reverts via REST API
Upload the revert stack to Gerrit with Rubber Stamper reviewer:

```bash
fx revert <gerrit_url> \
  -m "<reason>" \
  -f "<failure_link>" \
  -b "<bug_id>" \
  --upload
```

The full plan summary is always printed before any Gerrit API calls are made.
If execution fails part way through (e.g. a revert is abandoned or a wave does
not merge in time), the URLs of any revert CLs that were already created are
printed so they can be inspected, submitted, or abandoned manually before
re-running `fx revert`.

If the plan reports merged descendant CLs in the change's relation chain that
were excluded because they do not physically conflict, inspect them for
semantic dependencies and re-run with one of:

```bash
fx revert <gerrit_url> --whole-stack --upload
fx revert <gerrit_url> --include <cl1>,<cl2> --no-whole-stack --upload
fx revert <gerrit_url> --no-whole-stack --upload
```

### Safety Gates

When `--dry-run` (or `--upload`) detects a potentially unsafe condition,
`fx revert` prints every finding as a `WARNING` section and refuses `--upload`
before creating any Gerrit CL until each active check is explicitly resolved:

- **Excluded stack descendants**: pass `--whole-stack`, `--no-whole-stack`, or
  `--include <cl1>,<cl2> --no-whole-stack`.
- **`[NoRollback]` CL in plan**: prefer fixing forward or confirming with the
  change owner, then pass `--allow-no-rollback` only if rollback is verified
  safe.
- **Open (`NEW`) revert on Gerrit (or unverified revert check)**: submit or
  abandon the existing revert CL and re-run, or pass `--allow-duplicate-revert`.
- **Pulled-in revert CL (unintended reland)**: inspect the reverted change, then
  pass `--allow-reland` or name the CL explicitly with `--include`.

### 3. Auto-Submit (+1)
To automatically set `Fuchsia-Auto-Submit +1` on the created revert CLs:

```bash
fx revert <gerrit_url> \
  -m "Reverting broken build" \
  -f "go/bbid/..." \
  --upload \
  --auto-submit
```

---

## Options & Arguments

- `<gerrit_url>`: **Positional (Required)**. Full Gerrit URL to the change
  (e.g. `https://fuchsia-review.googlesource.com/c/fuchsia/+/123456`).
- `-m, --reason`: Custom reason for the revert in the commit message.
- `-f, --failure-link`: Link to builder failure, log, or test failure (e.g.
  `go/bbid/...` or `https://ci.chromium.org/...`).
- `-b, --bug`: Associated Buganizer issue tracker ID (e.g. `12345` or
  `b/12345`).
- `--upload`: Create and upload the revert CLs via Gerrit REST API with Rubber
  Stamper reviewer. Without this flag, the tool runs in dry-run mode.
- `--dry-run`: Preview the planned revert stack and topological waves without
  executing API calls.
- `--auto-submit`: Apply `Fuchsia-Auto-Submit +1` vote to created revert CLs
  (default: off).
- `--whole-stack`: Revert all merged descendant CLs in the Gerrit relation
  chain (stack), even if they do not physically conflict.
- `--no-whole-stack`: Proceed with reverting only the planned CLs when other
  merged descendant CLs in the Gerrit relation chain are excluded.
- `--include`: Additional Gerrit CL(s) (URL, change number, or `Change-Id`,
  optionally prefixed with `fuchsia:`, `turquoise-internal:` or
  `partner-fuchsia:`; repeatable or comma-separated) to include in the revert
  plan.
- `--max-discovered-cls`: Maximum number of additional downstream CLs that
  conflict discovery may add to the plan (default: 3).
- `--allow-no-rollback`: Proceed with reverting planned CLs marked
  `[NoRollback]` (subject tag or `NoRollback:` / `No-Rollback-Justification:`
  footer).
- `--allow-duplicate-revert`: Proceed when a planned CL already has an open
  (unmerged) revert CL on Gerrit, or when that could not be checked, creating
  another revert.
- `--allow-reland`: Proceed when a CL pulled into the plan is itself a revert
  (reverting it re-lands the change it reverted).
- `--depends-on-scan-depth`: Number of most recent local commits per repository
  scanned for `Depends-on` footers naming a planned CL (default: 2000; `0`
  disables the local scan; larger values are capped at 100,000 with a warning).
- `-h, --help`: Display usage and help information.

---

## Running Unit Tests

Run unit tests via `fx bazel test`:

```bash
fx bazel test --config=host //tools/revert/...
```
