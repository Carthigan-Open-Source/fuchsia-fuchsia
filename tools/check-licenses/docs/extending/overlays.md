# Vendor & Repository Asset Overlays

Fuchsia keeps open-source compliance assets in `//tools/check-licenses/assets/`
and merges optional repository-scoped overlays from
`vendor/<name>/tools/check-licenses/assets/`. This keeps public `fuchsia.git`
self-contained and free of proprietary license snippets, internal paths, or
restricted terms.

## Directory Layout for an Overlay

A companion overlay only needs the subdirectories it actively uses (no Go code,
no `BUILD.bazel`, and no `config.json` required):

```text
vendor/<name>/tools/check-licenses/
  METADATA.textproto
  OWNERS
  README.md
  AGENTS.md
  assets/
    configs/
      allowed_licenses/<Category>/<SPDXID>/<project>.json
      policy_exceptions/<CheckName>/<project>.json
      barriers/*.json            # optional
      skips/*.json               # optional
      target_extensions/*.json   # optional
      copyright_extensions/*.json # optional
    patterns/<MatchType>/<SPDXID>/<variant>.txt
    readmes/<logical-path>/README.fuchsia
```

Include a lightweight scoped `AGENTS.md` and `README.md` at the overlay root
documenting repository-specific ownership, verification commands (running
`fx format-code` and `fx lint` inside that git repo), and restricted-term rules
instead of duplicating `docs/ontology.md` or `docs/architecture.md`.

## How Overlays Are Discovered & Merged

1.  **Explicit `config.json` includes**: `//tools/check-licenses/config.json`
    lists overlay roots under `"includes"` in merge order. Missing directories
    are silently skipped so open-source checkouts without vendor repositories
    assemble cleanly.
2.  **JSON config union & upsert**: Every `.json` file under an included
    overlay's `configs/` subtree (excluding `template.json` and `config.json`)
    is strictly decoded into `ConfigFile` (rejecting unknown JSON fields and
    trailing tokens; `.json` files outside `configs/` are ignored):
    -   `skips`, `barriers`, `target_extensions`, `copyright_extensions`: merged
        by set union.
    -   `allowed_licenses` and `policy_exceptions`: normalized paths merged by
        map upsert (later overlays win on identical `(key, path)`).
3.  **Virtual README precedence**: Every `readmes/<logical-path>/README.fuchsia`
    populates `Boundary.OutOfTreeReadmes[logicalPath]`. Later includes override
    earlier ones, and any Virtual README takes precedence over an in-place
    `README.fuchsia` at the same logical path.
4.  **Un-included `vendor/*/tools/check-licenses/assets` scan**: After walking
    `config.json` includes, `config/builder.go` scans any remaining
    `vendor/<name>/tools/check-licenses/assets` directories to record license
    categories and fill in missing Virtual READMEs. It does **not** parse JSON
    configs from un-included directories; add the overlay to `config.json` if it
    carries allowlists, exceptions, skips, or barriers.
5.  **Skip rule for the overlay itself**: Ensure the overlay's `assets/`
    directory is skipped in `assets/configs/skips/` so its `patterns/*.txt`
    files are not scanned as project licenses during full workspace runs.
6.  **Classifier pattern directories**: `config.NewMasterConfig` currently adds
    `tools/check-licenses/assets/patterns` and the configured default private
    overlay's `patterns/` directory to `Classify.PatternDirs`. If a new vendor
    overlay ships custom `.txt` patterns, wire its `patterns/` directory into
    `Classify.PatternDirs` in `config/types.go` (and verify missing-directory
    handling in open-source checkouts).

## Automatic Write Routing (`AssetRootFor`)

Mutating commands (`allowlist add`, `policy add`, `fix`, `project update`) call
`MasterConfig.AssetRootFor(projectPath)` so private entries are never written
into public `fuchsia.git`:

1.  If `projectPath` is under `vendor/<name>/...` and
    `vendor/<name>/tools/check-licenses/assets` exists on disk, write there.
2.  Otherwise, if `projectPath` is under `vendor/` or is marked private via Jiri
    manifest metadata (manifest file path containing `/internal`, or manifest
    name prefixed with `fuchsia_internal/` or `vendor/`), route to the default
    private overlay (`vendor/google/tools/check-licenses/assets`).
3.  Otherwise, write to `//tools/check-licenses/assets`.

## Sibling `readme_fuchsia` SHAC Allowlist

Because vendor repositories symlink `scripts/shac` to `//scripts/shac` and SHAC
reads `tools/readme_fuchsia/assets/allowlist.json` relative to the active git
repository root, a vendor repository can also provide its own
`vendor/<name>/tools/readme_fuchsia/assets/allowlist.json` to exclude internal
paths from `readme_fuchsia_required_fields`.

## Related Consumers to Check

-   `//tools/readme_fuchsia/validate.go` globs
    `vendor/*/tools/check-licenses/assets/configs/policy_exceptions/AllProjectsMustHaveALicense`
    during standalone CLI validation without an injected config callback.
-   `//build/licenses/python/readme_fuchsia.py` checks
    `vendor/google/tools/check-licenses/assets/readmes/` before
    `tools/check-licenses/assets/readmes/` when resolving Virtual READMEs for GN
    SPDX generation. Update that lookup list if a new vendor overlay holds
    Virtual READMEs needed by GN builds.
