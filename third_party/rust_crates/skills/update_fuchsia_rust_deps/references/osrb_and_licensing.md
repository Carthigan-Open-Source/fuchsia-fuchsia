# OSRB approval and license compliance reference

Use this reference from Step 6 of
[`update-fuchsia-rust-deps`](../SKILL.md) whenever an update introduces a
brand-new transitive crate (`vendor/<new_crate>-<ver>` with no prior version) or
changes an existing crate's declared license. Any declared license change, even
between approved licenses such as `MIT` to `BSD-3-Clause`, requires OSRB
approval per `//docs/development/languages/rust/external_crates.md` and
`//docs/contribute/governance/policy/osrb-process.md`. **Do not upload to Gerrit
until OSRB approval is obtained (or the new crate is cleanly avoided).**

## 1. Check whether a new dependency can be avoided without OSRB

- **Unused optional or target-OS feature:** Check if `<new_crate>` is optional
  and only pulled in by an obsolete or unused feature enabled on the parent
  crate in `third_party/rust_crates/Cargo.toml` (for example, a macOS-only
  feature on a Linux/Fuchsia-only crate). Dropping the unused feature avoids
  pulling in `<new_crate>`.
- **Unused `[build-dependencies]` crate:** If `<new_crate>` is strictly in
  `[build-dependencies]` (never `[dependencies]`) on a crate whose `build.rs`
  does not execute in GN or Bazel (`[gn.package.<crate>]` plus
  `gen_build_script = False` in `crate_annotation_overwrites.bzl`), stub it out
  instead of vendoring it:
  1.  Create `third_party/rust_crates/empty/<new_crate>/` containing
      `Cargo.toml`, `src/lib.rs`, and `OWNERS`.
  2.  Add `<new_crate> = { path = "empty/<new_crate>" }` under
      `[patch.crates-io]` in `third_party/rust_crates/Cargo.toml`.
  3.  Re-run `./scripts/fx update-rustc-third-party` (passing
      `--no-min-publish-age` if needed per Step 5).
  4.  Add the required `AllProjectsMustHaveALicense` exception under
      `tools/check-licenses/assets/configs/policy_exceptions/AllProjectsMustHaveALicense/`
      (in `rust_crates.json` or a crate-specific JSON file, since
      `tools/check-licenses` treats each `empty/` subdirectory without license
      files as an unlicensed project).
  5.  Verify compliance with scoped checks (see Section 4 below):
      `./scripts/fx check-licenses project check
      third_party/rust_crates/empty/<new_crate>` and `./scripts/fx lint
      --skip=check_licenses --include-untracked` (or scoped `--files=...`).

## 2. Collect OSRB metadata first, then reset the working tree

1.  **Before resetting the working tree** (while updated `Cargo.lock` and
    `vendor/<new_crate>-<ver>/.cargo_vcs_info.json` are still present):
    - Determine the usage scope from `third_party/rust_crates/Cargo.toml`:
      `Production Use` if reachable from `[dependencies]`,
      `[target.'cfg(target_os = "fuchsia")'.dependencies]`, or
      `[target.'cfg(kernel)'.dependencies]`; `Development Use` if reachable only
      from `[target.'cfg(not(target_os = "fuchsia"))'.dependencies]`.
    - Compare the vendored `.crate` archive against the upstream Git tree at
      `.cargo_vcs_info.json`'s `sha1` to note whether any upstream files are
      excluded when vendoring (per
      `//docs/development/languages/rust/external_crates.md`).
2.  **Reset cleanly without uploading:** Comment on the tracking bug, check
    `git status --short` to ensure no unrelated files are present, reset the
    dirty working tree and untracked `vendor/` files (`git reset --hard
    JIRI_HEAD && git clean -fd`), and **do not** push a CL or WIP change to
    Gerrit prior to OSRB approval.
3.  **Generate the OSRB request body:**
    - For new crates, run `./scripts/fx host-tool cargo-osrb` (see
      `//tools/cargo-osrb/README.md`) against the clean `JIRI_HEAD` `Cargo.lock`
      (or pass `--approved-lockfile` pointing to `JIRI_HEAD`'s `Cargo.lock`,
      since `cargo-osrb` treats every crate present in
      `third_party/rust_crates/Cargo.lock` as already approved): pass `-u
      "Production Use"` when applicable, match the parent crate's feature flags
      (`--no-default-features` / `--features`, since `--crate
      <crate>@<new_version>` otherwise evaluates default features in a synthetic
      manifest without `[patch.crates-io]`), and add
      `--include-build-dependencies` if checking build deps.
    - For license changes on a crate already in `Cargo.lock`, draft the OSRB
      block directly from the crate's `Cargo.toml` and upstream license URLs.
4.  **Provide a pre-filled IssueTracker URL:** Because component `1477857`
    (`Public Trackers > Fuchsia > OSRB`, template `1911599`) is a public tracker
    where non-OSRB contributors lack `Edit Issues` permission for CLI creation
    (`issues mutate create`) and external-visibility issues are redacted in CLI
    reads (`issues readonly`), generate a pre-filled IssueTracker URL
    (`https://issuetracker.google.com/issues/new?component=1477857&template=1911599&title=...&description=...`
    with `Assignee` left blank) alongside the raw text block for the user to
    submit, and ask the user for the resulting OSRB Bug ID and approval comments
    once reviewed.

## 3. Apply OSRB approval and placement rules

Do not alter existing copyright notices or license file texts (per
`//docs/contribute/governance/policy/open-source-licensing-policies.md`).

- **Standard or single-license-selected unmodified crate (`vendor/`):** Create
  `third_party/rust_crates/vendor/<new_crate>-<ver>/OWNERS` directly (bare
  `fx update-3p-owners` updates nothing without `--rust-metadata
  <FUCHSIA_BUILD_DIR>/rustlang/3p-crates-metadata.json --skip-rustc-3p-update`,
  and still skips brand-new crates lacking an override in
  `//third_party/owners.toml`). If OSRB selects one license from a
  multi-licensed crate without requiring file removal, keep the unmodified crate
  in `vendor/` and set `license_files = ["<chosen_license_file>"]` under
  `[gn.package.<new_crate>."<ver>"]` in `third_party/rust_crates/Cargo.toml`.
- **Upstream patching restriction (`ask2patch/`):** If OSRB directs placing a
  byte-for-byte **unmodified** crate in
  `third_party/rust_crates/ask2patch/<new_crate>/` (outside Google's upstream
  patching policy; do not delete license files or modify upstream files beyond
  adding `#![allow(warnings)]` in `lib.rs`, per
  `//third_party/rust_crates/ask2patch/README.md`), add `OWNERS` and
  `README.fuchsia` (`shac.textproto` ignores only `vendor/`, not `ask2patch/` or
  `forks/`), and register `<new_crate> = { path = "ask2patch/<new_crate>" }`
  under `[patch.crates-io]`. Note that `postprocess_crates_vendor.py` skips
  `ask2patch/`, so `license_files` overrides are not auto-applied to
  `ask2patch/<new_crate>/BUILD.bazel`.
- **Local edits, license removal, or subset imports (`forks/`):** If OSRB
  requires deleting unapproved license files, editing `Cargo.toml` (and
  `Cargo.toml.orig`) to narrow `license`, importing a subset of files, or making
  local edits (even if the crate also has an upstream patching restriction), it
  is no longer unmodified upstream and **must** go in
  `third_party/rust_crates/forks/<new_crate>/` (omitting `.cargo-checksum.json`
  when upstream files change; see
  `//docs/development/languages/rust/external_crates.md` and
  `//third_party/rust_crates/forks/README.md`). Add `OWNERS` and
  `README.fuchsia` (noting any upstream patching restriction), register under
  `[patch.crates-io]`, and set `license_files` under
  `[gn.package.<new_crate>."<ver>"]` if selecting one license.

## 4. `README.fuchsia` rules and scoped verification

For every crate in `ask2patch/` or `forks/`:

- Populate `Name`, `URL`, `Version`, `Revision` (`sha1` from
  `.cargo_vcs_info.json`), `Security Critical` (`yes` for target/production,
  `no` for host-only), `License`, and `License File` (one line per file).
- Always use `URL` + `Revision` rather than the deprecated `Upstream Git:`
  field.
- **Avoid `fx check-licenses project update`:**
  - Never run `project update` *before* `README.fuchsia` exists:
    `IsProjectBoundary` (`tools/check-licenses/readme/locator.go`) falls back to
    `Cargo.toml` as the boundary manifest, causing `ReadmeWriter` to overwrite
    `Cargo.toml` with `README.fuchsia` text.
  - On an existing `README.fuchsia`, `UpdateWithClassifiedFiles`
    (`tools/check-licenses/readme/update.go`) preserves `Security Critical`, but
    (unless `--fast` is passed) clears and re-derives `License`, `License File`,
    and `Generated Notice File`, which can undo OSRB single-license selections.
    Edit `README.fuchsia` directly instead.
- After re-running `./scripts/fx update-rustc-third-party` (with
  `--no-min-publish-age` if needed), verify with scoped `check-licenses`
  commands instead of repo-wide `fx check-licenses validate` (which can fail on
  unrelated pre-existing `prebuilt/` errors):

```posix-terminal
./scripts/fx check-licenses readme check <path/to/README.fuchsia>
./scripts/fx check-licenses project check <crate_dir>
```

- **SHAC `fx lint` caveats:** `_should_run_full_validate` in
  `scripts/shac/check_licenses.star` falls back to repo-wide `validate` whenever
  `tools/check-licenses/assets/` is modified, any `third_party/`/`vendor/`/
  `README.fuchsia`/`LICENSE` file is deleted, or more than 100 files are
  affected. Also, `fx lint` passes `--no-untracked` by default
  (`tools/devshell/lib/shac_runner.py`), skipping newly created unstaged
  `README.fuchsia` files. Scope SHAC checks with `--files=...
  --include-untracked` for new files, or pass `--skip=check_licenses` when
  relying on the scoped `fx check-licenses` commands above.
