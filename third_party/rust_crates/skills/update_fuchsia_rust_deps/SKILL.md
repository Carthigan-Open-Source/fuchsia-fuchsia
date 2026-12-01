---
name: update-fuchsia-rust-deps
description: >
  Audits and updates third-party Rust crate dependencies in
  //third_party/rust_crates with fx rust-3p-outdated and fx update-rustc-
  third-party, including mandatory default supply-chain security audits,
  Buganizer tracking bugs, gn.package/Bazel/license metadata updates, OSRB
  dependency checks, clippy and fx build verification, and multi-repository
  migrations. Use when upgrading outdated Rust crates or vendoring updated
  //third_party/rust_crates versions. Don't use for reviewing existing Gerrit
  dependency CLs (use review-fuchsia-rust-dep-updates) or splitting a finished
  commit in isolation (use split-fuchsia-rust-dep-updates).
---

# Updating Fuchsia Rust Dependencies

This top-level skill describes the end-to-end workflow for upgrading third-party
Rust crate dependencies under `third_party/rust_crates/`, auditing every crate
diff by default for supply-chain security risks, verifying that the tree
compiles and lints cleanly, gracefully handling out-of-tree or multi-repository
dependents, and structuring commits for Gerrit code review.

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

1.  **Run `fx rust-3p-outdated`:**

    ```posix-terminal
    ./scripts/fx rust-3p-outdated
    ```

2.  **Cross-reference with `//third_party/rust_crates/Cargo.toml`:** Classify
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

3.  **Apply standard filtering rules:**

    - **Skip recent releases (less than 14 days old):** `Cargo.toml` enforces
      `min_publish_age = 14` unless overridden for security fixes.
      * Critical security updates that might qualify can be identified by
        searching for the crate at RUSTSEC (https://rustsec.org/).
    - **Prioritize non-`empty/` and non-`forks/` crates first:** Keep the list
      of outdated `empty/` crates handy, as updating a normal crate often
      requires bumping a corresponding `empty/<crate>/Cargo.toml` stub (such as
      `windows-*`, `cc`, `rustversion`, or `wasi`). For outdated `forks/`
      crates, check `forks/<crate>*/README.fuchsia` to see whether the new
      upstream release already includes the local patch and can be unforked.
    - **Group coupled crates:** Update tightly coupled workspace families
      together in a single CL (for example, `pest` + `pest_derive` +
      `pest_generator` + `pest_meta`, `schemars` + `schemars_derive`, `askama` +
      `askama_derive` + `askama_macros` + `askama_parser`, or `toml`
      + `toml_parser` + `toml_writer` + `toml_datetime` + `serde_spanned`).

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
      `[target.'...'.dependencies]`.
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
      `readme_fuchsia_missing_fields_burndown/`) for any hardcoded path
      referencing `third_party/rust_crates/vendor/<crate>-<old_version>/...` or
      a removed fork, and update it so `check_licenses` passes in CQ.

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

  Watch the `cargo update` output for any `Downgrading <other_crate> ...` lines
  (for example, an upstream point release that pins an older version of a
  transitive dependency). If an update downgrades another crate that was already
  updated in tree, abort the update, comment on the tracking bug, and reset the
  working tree (`git reset --hard JIRI_HEAD`).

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

#### Step 4: Audit crate diffs for supply-chain security risks (Mandatory)

You **must** audit and review every added or updated crate for supply-chain
security implications **by default** on every update; do not wait for the user
to ask.

Perform this audit **right after `cargo update` (Step 3) and before running `fx
update-rustc-third-party` (Step 5), `fx clippy`, or `fx build`**:

- `fx update-rustc-third-party` builds and runs
  `//tools/cargo-gnaw:cargo-gnaw-bin`, compiling any updated crates in
  `cargo-gnaw`'s dependency closure (including procedural macros such as
  `serde_derive` and `argh_derive`), and invokes `cargo check`
  (`BuildScript::execute`) on host `build.rs` scripts whenever `[gn.package]` is
  not yet populated.
- Procedural macro crates (`proc-macro = true` / `rustc_macro`) execute
  arbitrary code on the host during `fx clippy` and `fx build`.
- Unlike GN (`cargo-gnaw`), Bazel's `crates_vendor` (`rules_rust`) generates
  `cargo_build_script` targets and **executes upstream `build.rs` on the host by
  default** during Bazel builds / `fx build` unless `gen_build_script = False`
  is explicitly set in
  `build/bazel/update-rustc-third-party/crate_annotation_overwrites.bzl`.

First inspect `git diff third_party/rust_crates/Cargo.lock` to list every added
or updated crate. Fetch the `.crate` archive(s) without compiling anything, diff
against the in-tree `vendor/` directory, and run a programmatic check for
invisible Unicode characters (which terminal `git diff` hides or visually
reorders):

```posix-terminal
prebuilt/third_party/rust/linux-x64/bin/cargo fetch \
  --manifest-path third_party/rust_crates/Cargo.toml

(
  CRATE="<crate>"
  OLD_VER="<old_version>"
  NEW_VER="<new_version>"
  TMP_NEW=$(mktemp -d)
  trap 'rm -rf "$TMP_NEW"' EXIT
  CRATE_TAR=$(ls -t "${CARGO_HOME:-$HOME/.cargo}"/registry/cache/*/"${CRATE}-${NEW_VER}.crate" | head -n 1)
  tar -xzf "$CRATE_TAR" -C "$TMP_NEW"
  OLD_DIR="third_party/rust_crates/vendor/${CRATE}-${OLD_VER/+/-}"
  git diff --no-index "$OLD_DIR" "$TMP_NEW/${CRATE}-${NEW_VER}" || true
  ./scripts/fuchsia-vendored-python -c '
import pathlib, sys
BAD = {0x200B, 0x200C, 0x200D, 0x200E, 0x200F, 0xFEFF, *range(0x202A, 0x202F), *range(0x2066, 0x206A)}
hits = [f"{p}:{i}: U+{ord(c):04X}" for p in pathlib.Path(sys.argv[1]).rglob("*") if p.is_file()
        for i, l in enumerate(p.read_bytes().decode("utf-8", "ignore").splitlines(), 1) for c in l if ord(c) in BAD]
if hits: sys.exit("Suspicious Unicode:\n" + "\n".join(hits))
' "$TMP_NEW/${CRATE}-${NEW_VER}"
)
```

Edge cases when running the diff above:

- **SemVer build metadata (`+`):** `update-rustc-third-party` replaces `+` with
  `-` in `vendor/` directory names (for example,
  `vendor/wasi-0.11.0-wasi-snapshot-preview1`), whereas `.crate` archives retain
  `+`.
- **Brand-new crates:** If no prior `vendor/<crate>-*` directory exists (a new
  transitive crate or OSRB-approved addition), inspect all files under
  `$TMP_NEW/${CRATE}-${NEW_VER}` directly instead of running `git diff`.
- **Patched or unforked crates (`forks/` or `ask2patch/`):** Point `OLD_DIR` at
  `third_party/rust_crates/forks/<dir>` or
  `third_party/rust_crates/ask2patch/<crate>` when auditing updates or unforks.
- **Auditing after `fx update-rustc-third-party` has already removed `<old>`:**
  Extract `JIRI_HEAD:third_party/rust_crates/vendor/<crate>-<old_dir_ver>` with
  `git archive` into a temporary directory and `git diff --no-index` against
  `third_party/rust_crates/vendor/<crate>-<new_dir_ver>`.

Audit **all** changed crates in the update against this checklist:

1.  **Provenance & manifest metadata (`.cargo_vcs_info.json`, `Cargo.toml`):**
    Verify `.cargo_vcs_info.json` contains a clean upstream commit `sha1` (flag
    missing VCS info or `"dirty": true` tarballs). Inspect `Cargo.toml` for
    unexpected changes to `authors`, `repository`, `links`, `proc-macro = true`,
    custom target paths (`[lib] path`, `[[bin]] path`, `build = "..."`), default
    features, `[dependencies]`, `[build-dependencies]`, or target-specific
    dependencies.
2.  **Host execution surface (`proc-macro` & `build.rs`):** Read 100% of changed
    lines in procedural macro crates (`rustc_macro`) and in any added or
    modified `build.rs`, `build/`, or custom `build = "..."` scripts before
    running `fx update-rustc-third-party` or building. Even when
    `gen_build_script = False` disables Bazel host execution, tampered build
    scripts remain a primary indicator of a compromised crates.io release.
3.  **Full crate source & red-flag scan (all `.rs` and build-script files):**
    Review all production source changes across the entire crate (not only
    `src/`, as crates may place entry points at the crate root or custom paths,
    and never rely solely on `CHANGELOG.md` or `--stat`) for:
    - **Trojan Source / hidden Unicode:** Bidirectional control characters
      (`U+202A`..`U+202E`, `U+2066`..`U+2069`) or zero-width characters
      (`U+200B`..`U+200F`, `U+FEFF`), verified via the Python scan above.
    - **Unexplained capabilities or payloads:** Unexpected network, process,
      environment, or filesystem calls (`std::net`, `std::process::Command`,
      `std::env`, `std::fs`, dynamic library loading), obfuscated string/byte
      literals, or binary blobs via `include_bytes!` / `include_str!`.
    - **Memory-safety changes:** New or expanded `unsafe` blocks, inline
      assembly (`asm!`, `global_asm!`), `mem::transmute`, or raw pointer
      arithmetic, confirming safety invariants remain sound.
4.  **Default reporting & stop-on-suspicion:** Always include a concise
    per-crate supply-chain audit summary when reporting update results to the
    user. If anything suspicious, obfuscated, or unexplainable appears, **stop
    immediately** (do **not** run `fx update-rustc-third-party`, `fx clippy`,
    `fx build`, or upload to Gerrit) and report the exact file and lines to the
    user.

#### Step 5: Regenerate vendored crates and build files

Once the Step 4 supply-chain audit passes, run `fx update-rustc-third-party` (if
an existing crate already on `main` in `Cargo.toml` was published within the
last 14 days, pass `--no-min-publish-age` so `cargo-gnaw` does not reject the
existing crate):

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

1.  **Upload to Gerrit (only after the Step 4 supply-chain audit passed and any
    new OSRB dependency or license change has received OSRB approval):**

    ```posix-terminal
    git push origin HEAD:refs/for/main%l=Commit-Queue+1
    ```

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
      edits, re-run `cargo update`, re-audit any newly resolved crate versions
      (Step 4), run `fx update-rustc-third-party`, verify with `fx build`, and
      push a new patchset preserving the original `Change-Id`.

3.  **Restore the Local Checkout to `JIRI_HEAD` When Finished:** Always run `git
    checkout JIRI_HEAD` once all updates, uploads, or rebases are complete so
    subsequent work never accidentally builds on top of the last
    `update-<crate>` branch.
