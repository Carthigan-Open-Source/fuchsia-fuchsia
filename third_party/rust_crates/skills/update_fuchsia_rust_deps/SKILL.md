---
name: update-fuchsia-rust-deps
description: >
  Audits and updates third-party Rust crate dependencies in
  //third_party/rust_crates with fx rust-3p-outdated and fx update-rustc-
  third-party, including mandatory default supply-chain security, safety, and
  temporal/concurrency-bug audits, Buganizer tracking bugs, gn.package/Bazel/
  license metadata updates, OSRB dependency checks, clippy and fx build
  verification, and multi-repository migrations. Use when upgrading outdated
  Rust crates or vendoring updated //third_party/rust_crates versions. Don't
  use for reviewing existing Gerrit dependency CLs (use review-fuchsia-rust-
  dep-updates) or splitting a finished commit in isolation (use split-fuchsia-
  rust-dep-updates).
---

# Updating Fuchsia Rust Dependencies

This top-level skill describes the end-to-end workflow for upgrading third-party
Rust crate dependencies under `third_party/rust_crates/`, auditing every crate
diff by default for supply-chain security, memory-safety, and temporal or
concurrency risks, verifying that the tree compiles and lints cleanly,
gracefully handling out-of-tree or multi-repository dependents, and structuring
commits for Gerrit code review.

**Note**: Do **not** spawn parallel subagents to update multiple crates or
switch branches concurrently in a single Fuchsia checkout, and never run more
than one `fx update-rustc-third-party` or `fx build` at a time. Process crate
updates strictly one by one. For splitting large diffs or reviewing dependency
update CLs, see
[`split-fuchsia-rust-dep-updates`](../split_fuchsia_rust_dep_updates/SKILL.md)
and
[`review-fuchsia-rust-dep-updates`](../review_fuchsia_rust_dep_updates/SKILL.md).

---

## 1. Planning & Performing the Update

### Discover and Filter Outdated Crates (`fx rust-3p-outdated`)

1.  **Sync and prune prior local branches:** Start each round with
    `./.jiri_root/bin/jiri update`. Check the Gerrit status of any existing
    local `update-*` branches: delete branches whose CLs are `MERGED` and
    present in `JIRI_HEAD`, and identify any open CLs that are `Mergeable:
    false` so they can be rebased (see Section 4).

2.  **Run `fx rust-3p-outdated`:**

    ```posix-terminal
    ./scripts/fx rust-3p-outdated
    ```

3.  **Cross-reference with `//third_party/rust_crates/Cargo.toml`:** Classify
    each outdated crate along two axes:

    - **Dependency type:**

      - **Direct:** Listed in `[dependencies]` or `[target.'...'.dependencies]`
        in `third_party/rust_crates/Cargo.toml`.
      - **Transitive-only:** Present in `Cargo.lock` and `vendor/`, but only
        pulled in by another third-party crate.

    - **Patch or location status (`[patch.crates-io]`):**

      - **Standard vendored (`vendor/`):** No `[patch.crates-io]` override.
      - **Empty stub (`empty/<crate>`):** Stub crate used to satisfy Cargo
        resolution for unused platform or build dependencies (such as
        `windows-*`, `cc`, `pkg-config`, `wasi`, or `portable-atomic`).
      - **Fork (`forks/<crate>`):** In-tree patched copy whose code diverges
        from upstream, usually because of Fuchsia-specific patches or pull
        requests that have not been included in an upstream release yet.
      - **Ask-to-patch (`ask2patch/<crate>`):** Crates outside Google's upstream
        patching policy (contributing patches upstream requires OSRB approval;
        kept unmodified locally; see
        `//third_party/rust_crates/ask2patch/README.md`).

4.  **Apply standard filtering rules:**

    - **Skip yanked and recent releases (< 14 days old):** `Cargo.toml` enforces
      `min_publish_age = 14` unless overridden for critical security fixes
      (check RUSTSEC at https://rustsec.org/). Although `fx rust-3p-outdated`
      filters yanked candidate releases and checks the exact UTC
      `min_publish_age` window, it caches crates.io responses locally for
      `min_publish_age` (14 days by default), retains a yanked
      currently-vendored version without flagging it, and prints only calendar
      dates in its summary. Query the crates.io API directly
      (`https://crates.io/api/v1/crates/<crate>/<version>`) to confirm current
      `yanked` status and exact UTC `created_at` before filing bugs or editing
      `Cargo.toml`. If a candidate (or the currently vendored version) is
      yanked, inspect upstream `CHANGELOG.md` and RUSTSEC to decide whether to
      wait 14 days for the fix release or override `min_publish_age` for a
      critical security issue.
    - **Batch high-churn data crates (`psl`):** `psl` auto-publishes nearly
      daily on any Public Suffix List diff and is only a transitive dep
      (`valico` -> `addr`) for JSON schema validation. Only update it when more
      than 30 days behind (or for a bug/security fix) to avoid daily churn.
    - **Prioritize non-`empty/` and non-`forks/` crates first:** Keep outdated
      `empty/` crates handy, as normal updates often need an `empty/` stub bump
      (e.g., `windows-*`, `cc`, `rustversion`, `wasi`). For `forks/`, check
      `forks/<crate>*/README.fuchsia` to see if upstream now carries the local
      patch and can be unforked.
    - **Group coupled crates:** Update tightly coupled workspace families in one
      CL (e.g., `pest*`, `schemars*`, `askama*`, or
      `toml`/`toml_parser`/`toml_writer`/`toml_datetime`/`serde_spanned`).

### Separate into Independent Stacks

Before starting a large upgrade, break independent crate families onto distinct
branches to keep CLs manageable (for example, block ciphers `cipher`/`aes`/
`chacha20`/`cbc`, digests `digest`/`sha2`/`hmac`/`hkdf`, and ECC `p256`/
`elliptic-curve`/`ecdsa`).

### Per-Crate Update Workflow (One by One)

Perform the following steps sequentially for each crate, coupled crate group, or
stack. Once all updates are complete, always switch the local checkout back to
`JIRI_HEAD` (`git checkout JIRI_HEAD`) rather than leaving it on the last
`update-<crate>` branch.

#### Step 1: Create a clean branch from `JIRI_HEAD`

Avoid long CL chains by branching directly from `JIRI_HEAD` for each independent
update:

```posix-terminal
git checkout -b update-<crate> JIRI_HEAD
```

#### Step 2: File a tracking bug in Buganizer

File a `TASK` issue in component `1488711` (`Public Trackers > Fuchsia >
Language Platforms > Rust > Third Party`) assigned to the user (template:
`b/573552760`):

```posix-terminal
/google/bin/releases/issues-cli/issues mutate create \
  --component_id 1488711 \
  --type TASK \
  --priority P2 \
  --severity S2 \
  --status ASSIGNED \
  --assignee <user_ldap>@google.com \
  --title "Outdated rust-3p crate: <crate>" \
  --description "Update <crate> from <old_version> to <new_version>."
```

Record the returned `<bug_id>` for the commit message `Fixed: <bug_id>` footer.

#### Step 3: Bump the crate version & update metadata

- **For direct dependencies:**

  1.  Update crate version requirements or add legacy package aliases in
      `third_party/rust_crates/Cargo.toml` under `[dependencies]` and/or
      `[target.'...'.dependencies]` (normalizing shortened caret specs such as
      `"1.2"` to `"1.2.0"` to match surrounding entries).
  2.  Check if `[gn.package.<crate>."<old_version>"]` exists in
      `third_party/rust_crates/Cargo.toml`:

      - Update the version key to `"<new_version>"`.
      - If `env_vars` hardcodes `CARGO_PKG_VERSION*` (such as
        `CARGO_PKG_VERSION`, `CARGO_PKG_VERSION_MINOR`, or
        `CARGO_PKG_VERSION_PATCH`) or paths with the version number, update
        those values to match `<new_version>`.
      - Check if any other `[gn.package.*]` entries list `:<crate>-v<old_ver>`
        in their `deps` or `visibility` lists and update them if needed.

  3.  Check
      `build/bazel/update-rustc-third-party/crate_annotation_overwrites.bzl` for
      any version-pinned `crate.annotation(version = "<old_version>", ...)` or
      versioned dependency paths
      (`//third_party/rust_crates/vendor/<crate>-<ver>`).
  4.  Check `tools/check-licenses/assets/configs/policy_exceptions/` (for
      example, `AllLicenseTextsMustBeRecognized/rust_crates.json` and
      `readme_fuchsia_missing_fields_burndown/`) and grep `//` and
      `//vendor/google` (excluding `third_party/rust_crates/vendor/`) for any
      hardcoded path referencing
      `third_party/rust_crates/vendor/<crate>-<old_version>/...` or a removed
      fork, and update manual references so `check_licenses` and sub-repo builds
      pass. (`third_party/rust_crates/forks/*/BUILD.bazel` references to
      `vendor/<crate>-<old_version>` are auto-regenerated in Step 5.)

- **Lock the target version in `Cargo.lock` first:**

  Whether updating a direct or transitive dependency, lock the exact target
  version in `Cargo.lock` with the prebuilt Cargo binary *before* running `fx
  update-rustc-third-party --no-min-publish-age`. This prevents `:crates_vendor`
  from jumping to an even newer release published within the last 14 days when
  `--no-min-publish-age` is passed. If multiple versions of `<crate>` exist in
  `Cargo.lock`, disambiguate with `<crate>@<old_version>`:

  ```posix-terminal
  CARGO_REGISTRY_GLOBAL_MIN_PUBLISH_AGE="14 days" \
    prebuilt/third_party/rust/linux-x64/bin/cargo update \
    --manifest-path third_party/rust_crates/Cargo.toml \
    -p <crate>@<old_version> --precise <new_version>
  ```

  Watch the `cargo update` output and `git diff
  third_party/rust_crates/Cargo.lock` to verify all coupled sibling crates
  pinned as expected and check for any `Downgrading <other_crate> ...` lines
  (for example, an upstream point release that pins an older version of a
  transitive dependency). Note that `cargo update` (and `cargo tree`) may
  harmlessly remove an extra blank line before `[[patch.unused]]` in
  `Cargo.lock`. If an update downgrades another crate that was already updated
  in tree, abort the update, comment on the tracking bug, and reset the working
  tree (`git reset --hard JIRI_HEAD`).

- **If an `empty/` stub crate needs updating:**

  If Cargo resolution fails because a new version requires a newer version of an
  `empty/<stub>` crate, update `version = "<new_stub_version>"` in
  `third_party/rust_crates/empty/<stub>/Cargo.toml` (or add a new stub per [OSRB
  and licensing reference](references/osrb_and_licensing.md) if multiple major
  versions coexist).

- **Unforking a `forks/` crate back to `vendor/`:**

  Check `forks/<crate>*/README.fuchsia` to confirm that (1) no ongoing OSRB
  subsetting or license-removal requirement keeps the crate in `forks/` (see
  [OSRB and licensing reference](references/osrb_and_licensing.md)), and (2) the
  new upstream release includes all local patches. Then:

  1.  Remove its `[patch.crates-io]` entry in
      `third_party/rust_crates/Cargo.toml` and update or remove any stale
      `forks/` references in `[dependencies]`, `[gn.package]`, and
      `build/bazel/update-rustc-third-party/crate_annotation_overwrites.bzl`.
  2.  Resolve the upstream version into `Cargo.lock` (if `cargo update -p
      <crate>` fails with `did not match any packages`, run
      `CARGO_REGISTRY_GLOBAL_MIN_PUBLISH_AGE="14 days"
      prebuilt/third_party/rust/linux-x64/bin/cargo tree --manifest-path
      third_party/rust_crates/Cargo.toml -i <crate>`, then pin with `--precise`
      if needed).
  3.  Audit the diff against `forks/<crate>*` (Step 4), then delete
      `third_party/rust_crates/forks/<crate>*` (preserving any `OWNERS` for
      `vendor/<crate>-<new_version>/OWNERS` after Step 5) and any stale
      `forks/<crate>*` entries in
      `tools/check-licenses/assets/configs/policy_exceptions/` before Step 5.

#### Step 4: Audit crate diffs for supply-chain, safety, and temporal bugs (Mandatory)

You **must** audit and review every added or updated crate for supply-chain
security, memory-safety, and temporal or concurrency implications **by default**
on every update; do not wait for the user to ask. Perform this audit **right
after `cargo update` (Step 3) and before running `fx update-rustc-third-party`
(Step 5), `fx clippy`, or `fx build`**, because `cargo-gnaw`, procedural macros,
and Bazel's `cargo_build_script` targets execute crate/build-script code on the
host.

Read and follow [audit reference](references/supply_chain_audit.md) to:

1.  Fetch `.crate` archives with `cargo fetch` (without compiling), diff each
    added or updated crate from `git diff third_party/rust_crates/Cargo.lock`
    against `vendor/` (skipping generated/stripped files and `Cargo.lock`), and
    scan for hidden Unicode (`Cf` format and `U+E0000`..`U+E007F` tag
    characters).
2.  Verify `.cargo_vcs_info.json` and `Cargo.toml` provenance (plus crates.io
    `/owners` and `trustpub_data` if `repository` or the upstream org changed).
3.  Review 100% of changed lines in `proc-macro` crates and `build.rs` scripts,
    plus all production source changes (using `rustfmt`-normalized diffs for
    reformatting commits) for unexplained capabilities/payloads, unsound
    `unsafe` changes, and newly introduced temporal or concurrency bugs
    (deadlocks, livelocks, TOCTOU/atomicity races, weakened memory ordering, or
    async polling/cancellation regressions).
4.  Include a concise per-crate audit summary in your final report. **Stop
    immediately** before running `fx update-rustc-third-party`, `fx clippy`, `fx
    build`, or uploading if anything suspicious appears **or** if you uncover a
    concrete temporal, concurrency, or soundness regression in the new upstream
    release (hold off, reset the checkout with `git reset --hard JIRI_HEAD`, and
    report the finding instead of vendoring or uploading).

#### Step 5: Regenerate vendored crates and build files

Once the Step 4 audit passes, run `fx update-rustc-third-party` (if an existing
crate already on `main` in `Cargo.toml` was published within the last 14 days,
pass `--no-min-publish-age` so `cargo-gnaw` does not reject the existing crate):

```posix-terminal
./scripts/fx update-rustc-third-party --no-min-publish-age
```

This script preserves existing `vendor/` `OWNERS` and custom `LICENSE` files,
syncs `build/bazel/update-rustc-third-party/crate_annotations.bzl`, runs Bazel
`:crates_vendor` and `postprocess_crates_vendor.py` (`Cargo.lock`, `vendor/`,
`vendor/BUILD.bazel`, `crates.bzl`), runs `check_rust_licenses.py`, and invokes
`cargo-gnaw` to regenerate `third_party/rust_crates/BUILD.gn`.

**Handling `cargo-gnaw` build script errors:** If `cargo-gnaw` fails because the
new version added or modified a `build.rs` script, inspect the already-audited
`third_party/rust_crates/vendor/<crate>-<new_version>/build.rs` and add or
update the appropriate `[gn.package.<crate>."<new_version>"]` section in
`third_party/rust_crates/Cargo.toml` (and, if needed,
`crate_annotation_overwrites.bzl`), then re-run `fx update-rustc-third-party`.

#### Step 6: Check for new dependencies or license changes requiring OSRB

Inspect `git status --short`:

```posix-terminal
git status --short
```

- **Upgraded crate (`D` old version + `??` new version):**
  `third_party/rust_crates/vendor/<crate>-<old>/` is deleted and
  `third_party/rust_crates/vendor/<crate>-<new>/` is untracked, with its
  `OWNERS` file automatically copied from `<crate>-<old>/OWNERS`.
- **Brand-new transitive dependency (`??` new crate with no prior version) or
  any declared license change:** **Do not upload to Gerrit yet.** Read and
  follow [OSRB and licensing reference](references/osrb_and_licensing.md) to:
  1.  Check whether the new crate can be avoided cleanly (unused feature or
      `empty/` build-dependency stub).
  2.  Collect usage-scope and VCS-exclusion metadata before resetting the dirty
      working tree, generate the `cargo-osrb` request and pre-filled
      IssueTracker URL (`1477857`), and wait for OSRB approval.
  3.  Apply OSRB placement (`vendor/`, `ask2patch/`, or `forks/`), author
      `README.fuchsia` manually (avoiding `fx check-licenses project update`),
      and verify with scoped `fx check-licenses` and `fx lint` commands.

---

## 2. Verifying the Update

### 1. Compilation, Clippy & Full Build

Run `fx clippy --all` first (faster Rust type-checking and linting), then run
`fx build` to verify non-Rust targets, linking, and FFI bindings:

```posix-terminal
./scripts/fx clippy --all
./scripts/fx build
```

Common build-tool caveats:

- **Stale `rust_target_mapping.json` after `jiri update`:** Run `./scripts/fx
  gen` or a targeted `./scripts/fx build //third_party/rust_crates:<crate>`
  before the first `fx clippy --all` in a round to avoid `ninja: error: unknown
  target '...clippy'` on moved or deleted targets.
- **Ninja persistent-mode errors:** If `fx clippy` or `fx build` fails with
  `Error contacting persistent mode server: ... Resource temporarily
  unavailable`, prefix the command with `NINJA_PERSISTENT_MODE=0`.
- **Unrelated `JIRI_HEAD` breakages:** If an unrelated target breaks unscoped
  `fx build`, build all GN reverse dependencies and `.clippy` targets for the
  updated crate (from `<build_dir>/project.json`) plus the targeted `fx bazel
  build` checks below, and document the unrelated failure.

Update affected in-tree targets for any API changes. If a schema/codegen crate
(such as `schemars`) changes golden host outputs (for example,
`//src/developer/ffx/tests/mw-goldens:ffx-golden-mw-list`), run the test or
generator script to update the goldens.

### 2. Verifying Host-Only Targets

Some host-only components (such as `partitions_config`) are outside the default
target-toolchain build graph; build them with an explicit host toolchain label:

```posix-terminal
./scripts/fx build "//src/lib/assembly/partitions_config:partitions_config(//build/toolchain:host_x64)"
```

### 3. Verifying Bazel Crate Targets (`fx bazel build`)

`fx build` only builds Bazel targets reachable from the GN graph. Verify updated
crates directly with `--config=fuchsia_platform` (target) and/or `--config=host`
(host); avoid `--config=fuchsia_x64` or bare `--platforms=...`, which fail under
Fuchsia's Bazel config:

```posix-terminal
./scripts/fx bazel build --config=fuchsia_platform //third_party/rust_crates/vendor:<crate>
./scripts/fx bazel build --config=host //third_party/rust_crates/vendor:<crate>
```

For transitive crates, build
`//third_party/rust_crates/vendor/<crate>-<ver>:<lib>`. When editing
`crate_annotation_overwrites.bzl`, also run `./scripts/fx lint
--files=build/bazel/update-rustc-third-party/crate_annotation_overwrites.bzl`.

### 4. Pre-Upload Policy Checks (`fx lint-terms`)

In checkouts with `vendor/google`, run `./scripts/fx lint-terms` before
committing or pushing to `fuchsia.git` (and `--message-file <scratch_file>` on
draft commit messages); `fx lint`, `fx format-code`, and `commit_msg_checker.py`
do not run this Gerrit push-blocking check.

---

## 3. Multi-Repository Migration Workflow

When a crate upgrade requires changes in another `jiri`-managed repository (such
as `//vendor/google`), read and follow [multi-repository rollout
reference](references/multi_repo_rollout.md):

- **Preferred:** Update `fuchsia.git` and `vendor/google` simultaneously with
  cross-repository `Depends-On` footers so Fuchsia CQ tests and lands them
  atomically.
- **Alternative (5-CL staged rollout):** Define legacy major-version GN `groups`
  in `fuchsia.git`, pin sub-repositories to that group, upgrade with a legacy
  alias, migrate sub-repositories, and remove the legacy crate.

---

## 4. Breaking Up Changes for Code Review

### Commit Message Formatting

Use a `[rust-3p]` prefix and bullet every added, updated, or renamed crate:

```text
[rust-3p] Update ecc crates and dependencies

This patch:

* Updates p256 from 0.11.1 to 0.13.2
* Renames p256 0.11.1 to p256-0_11
* Adds primeorder 0.13.6
```

For single-crate updates (following `fxr/1909814`), include `Fixed: <bug_id>`
and `Test: fx build`. For any OSRB-approved new crate or license change,
**always** record the OSRB Bug ID in both the body bullet (for example, `* Adds
<new_crate> <ver> (OSRB https://fxbug.dev/<osrb_bug_id>)`) and a `Bug:
<osrb_bug_id>` footer alongside `Fixed: <bug_id>` (using `Bug:` so Gerrit does
not close the OSRB issue). Validate with `commit_msg_checker.py` (and `fx
lint-terms` in checkouts with `vendor/google`):

```posix-terminal
./scripts/fuchsia-vendored-python scripts/shac/commit_msg_checker.py \
  --strict --message-file <scratch_file>
if [ -d vendor/google ]; then ./scripts/fx lint-terms --message-file <scratch_file>; fi
git commit -F <scratch_file> && rm -f <scratch_file>
```

### Splitting Commits

Delegate splitting large vendored updates into pure-move + actual-diff commits
to
[`split-fuchsia-rust-dep-updates`](../split_fuchsia_rust_dep_updates/SKILL.md).

### Uploading & Rebasing When Multiple CLs Are in Flight

1.  **Upload to Gerrit (only after the Step 4 audit passed and any new OSRB
    dependency or license change has received OSRB approval):**

    ```posix-terminal
    git push origin HEAD:refs/for/main%l=Commit-Queue+1
    ```

    To inspect mergeability, submit requirements, and Checks UI / AI review
    findings on large `[rust-3p]` CLs (where `fx gh pr checks` can hit the 33 MB
    gRPC message-size limit and `fx gh pr view --comments` omits Checks UI
    findings), use:

    ```posix-terminal
    /google/bin/releases/gemini-agents-gerrit/gerrit \
      --host=https://fuchsia-review.googlesource.com checksubmit <cl_number>
    ```

    (along with `info <cl_number>` and `findings --all --change <cl_number>`).

2.  **Rebasing and Avoiding Concurrent Auto-Submit Breakages:**
    - Every `[rust-3p]` CL modifies `Cargo.lock`, `BUILD.gn`, `crates.bzl`, and
      `vendor/<crate>-<ver>/BUILD.bazel`. When one `[rust-3p]` CL lands on
      `main`, other open `[rust-3p]` CLs frequently become non-mergeable
      (`mergeable: false`).
    - Worse, if two `[rust-3p]` CLs where one depends on the other (for example,
      `askama` and `syn`) are in `Commit-Queue+2` / `Fuchsia-Auto-Submit+1`
      simultaneously, Gerrit's text-based `REBASE_ALWAYS` strategy can submit
      the second CL without regenerating `BUILD.bazel` and `BUILD.gn` for the
      newly landed crate, breaking `main`.
    - To rebase cleanly after another `[rust-3p]` CL lands: fetch `origin/main`,
      reset to `origin/main` (or `JIRI_HEAD`), re-apply `Cargo.toml` and caller
      edits, re-run `cargo update` pinned to the **same** crate version (never
      bump to a newer crate version when rebasing an already-approved
      `Code-Review+2` CL, to preserve sticky approval and prior review/audit),
      re-audit any newly resolved crate versions (Step 4), run `fx
      update-rustc-third-party`, verify with `fx build`, and push a new patchset
      preserving the original `Change-Id`.

3.  **Restore the Local Checkout to `JIRI_HEAD` When Finished:** Always run `git
    checkout JIRI_HEAD` once all updates, uploads, or rebases are complete so
    subsequent work never accidentally builds on top of the last
    `update-<crate>` branch.
