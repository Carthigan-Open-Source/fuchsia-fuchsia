# `check-licenses` System Architecture & Package Guide

`//tools/check-licenses` implements Fuchsia's six-stage open-source compliance
pipeline and host CLI. For enduring domain definitions (`Project`, `Barrier`,
`Skip Rule`, `Metadata Source`, `Virtual README`, `License Pattern`,
`License Match`, `License Allowlist`, `Policy Exception`, `Compliance Error`,
`Asset Overlay`), see [Ontology & Conceptual Model](ontology.md).

## 1. System Overview & Dependency Boundaries

`check-licenses` operates across the source tree (not just a single build
target's metadata). All internal subpackages sit beneath `cmd/` and depend
inward on `pipeline`, `metrics`, and `//tools/readme_fuchsia:readme_fuchsia_lib`.

-   **Directed package dependency graph**:
    -   `//tools/check-licenses:check-licenses` (`go_binary_host_tool`,
        embedded from `//tools/check-licenses/cmd:main`) exposed to GN/`fx` via
        `bazel_host_tool("check-licenses")` in [`BUILD.gn`](../BUILD.gn).
    -   `cmd/` ([`cmd/README.md`](../cmd/README.md)): Depends on `config`,
        `pipeline`, `readme`, all six `stages/*`, `metrics`, `util`, and
        `github.com/google/subcommands`. Nothing in the repo imports `cmd/`.
    -   `config/` ([`config/README.md`](../config/README.md)): Depends on
        `stages/discover`, `stages/boundary`, `stages/classify`,
        `stages/validate`, and `readme`.
    -   `stages/report`: Depends on `pipeline`, `config`, `readme`,
        `stages/validate`, and `metrics`.
    -   `stages/discover`, `stages/boundary`, `stages/prune`, `stages/classify`,
        `stages/validate` ([`stages/README.md`](../stages/README.md)): Depend on
        `pipeline` (and `metrics`; `boundary` also depends on `readme`). Stages
        do not depend on `cmd/` or `config/`.
    -   `readme/` ([`readme/README.md`](../readme/README.md)): Depends on
        `pipeline` and `//tools/readme_fuchsia:readme_fuchsia_lib`, plus
        `github.com/BurntSushi/toml` and `gopkg.in/yaml.v2`.
    -   `pipeline/` ([`pipeline/README.md`](../pipeline/README.md)): Depends on
        `metrics` and `//tools/readme_fuchsia:readme_fuchsia_lib`.
    -   `metrics/` ([`metrics/README.md`](../metrics/README.md)): Go stdlib
        only.
    -   `util/` ([`util/README.md`](../util/README.md)): Standalone GN/Git
        helpers; no dependencies on pipeline stages.
    -   `testutil/`: `testonly` helper (`DumpTestData`) materializing embedded
        `fs.FS` fixtures to disk.
-   **Non-stdlib third-party Go dependencies**:
    -   `github.com/google/subcommands` (`cmd`)
    -   `github.com/google/licenseclassifier/v2` (`stages/classify`)
    -   `github.com/BurntSushi/toml` (`readme` Cargo.toml parser)
    -   `gopkg.in/yaml.v2` (`readme` pubspec.yaml parser)
    -   `github.com/google/go-cmp/cmp` (`util` tests; also listed in `util` deps)

## 2. Package & Directory Inventory

-   **`cmd/`** ([`cmd/README.md`](../cmd/README.md)): `package main` CLI
    subcommands (`generate`, `validate`, `fix`, `classify`, `project`, `readme`,
    `copyright`, `policy`, `allowlist`), default `validate` fallback, path
    confinement (`ResolveAndValidatePath`), and `docs_contract_test.go`.
-   **`config/`** ([`config/README.md`](../config/README.md)): `MasterConfig`,
    `ConfigFile`, `Builder.Assemble()`, Jiri manifest privacy detection, overlay
    routing (`AssetRootFor`), and JSON mutators (`AddAllowlistEntry`,
    `AddPolicyException`).
-   **`pipeline/`** ([`pipeline/README.md`](../pipeline/README.md)): Stage
    interfaces (`Discoverer`, `Grouper`, `Pruner`, `Classifier`, `Validator`,
    `Renderer`), shared data structs (`Project`, `ClassifiedFile`,
    `ComplianceError`), `Orchestrator`, and `golden_tree_test.go`.
-   **`stages/`** ([`stages/README.md`](../stages/README.md)): The six concrete
    pipeline stages (`discover`, `boundary`, `prune`, `classify`, `validate`,
    `report`).
-   **`readme/`** ([`readme/README.md`](../readme/README.md)): Integration
    wrapper over `//tools/readme_fuchsia`, project boundary resolution,
    `NOTICE.fuchsia` consolidation, and synthetic ecosystem generators
    (`rust.go`, `dart.go`, `golib.go`).
-   **`metrics/`** ([`metrics/README.md`](../metrics/README.md)): Global
    thread-safe dimensional counters, timers, and JSON snapshot export.
-   **`util/`** ([`util/README.md`](../util/README.md)): GN `project.json`
    loader/traversal (`gen.go`, `gn.go`, `target.go`), Git URL helper
    (`git.go`), and standalone helper binaries under `util/cmd/gn/`.
-   **`build/`** ([`build/README.md`](../build/README.md)): `project_json.gni`
    GN template wrapping `check-licenses-gen-project-json`.
-   **`testutil/`**: Single `DumpTestData` test fixture helper.
-   **`config.json`**: Root include manifest listing asset overlay directories
    in merge order.
-   **`assets/`**: Public asset overlay containing `configs/` (JSON allowlists,
    policy exceptions, barriers, skips, and extension lists), `patterns/`
    (classifier `.txt` snippets), `readmes/` (virtual `README.fuchsia` /
    `NOTICE.fuchsia` files), and `sdk/NOTICE.fuchsia` (shipped by
    `//sdk:sdk_notice`).

## 3. Cross-Cutting Flows

### 3.1 Six-Stage Pipeline Topology

`pipeline.Orchestrator.Run(ctx, rootDirs)` executes all six stages in strict
order (all stages must be non-nil):

1.  **Discover** (`stages/discover`): Single-goroutine `filepath.WalkDir`
    emitting `RawPath` on a buffered channel (cap 1000). Skips dot-prefixed
    paths, `SkipAnywhere` basenames, `SkipPaths` prefixes, broken symlinks, and
    directory symlinks; emits symlinks to regular files (such as prebuilt
    `LICENSE` files).
2.  **Boundary** (`stages/boundary`): Buffers all non-directory paths, resolves
    `OutOfTreeReadmes` (taking precedence over in-place `README.fuchsia`),
    applies `BarrierPaths` and `BarrierExceptions`, parses metadata via
    `readme.ParseAnyMetadata`, and emits `Project`s sorted by `RootPath`. The
    orchestrator materializes all `Project`s into `allProjects` and
    `projectsByRoot` before Stage 3 begins.
3.  **Prune** (`stages/prune`): Filters projects to those intersecting
    `TargetFiles` (incremental mode) and/or `ValidFiles` (GN transitive target
    graph in `generate`), and in `FilesInReadmeOnly` fast mode drops non-target
    source files while keeping license files and manifests.
4.  **Classify** (`stages/classify`): Runs `runtime.NumCPU()` worker goroutines
    invoking `google/licenseclassifier/v2` (default threshold `0.8`). Reads
    license files in full (chunking multi-license notices via `notice.go`) and
    scans up to 150 leading comment lines of source files matching
    `TargetExtensions`.
5.  **Validate** (`stages/validate`): A tee goroutine appends every
    `ClassifiedFile` to `projectsByRoot[f.ProjectRoot].ClassifiedFiles` while
    forwarding it to `Validator`. Checks recognized license texts, approved
    license categories / `AllowedLicenses`, project license & README presence,
    and first-party copyright headers (`copyright.go`), emitting
    `ComplianceError`s.
6.  **Report** (`stages/report`): Runs synchronously after Stage 5 closes.
    `MultiRenderer` runs each configured `Renderer` in sequence (notice, SPDX,
    findings JSON, console errors, metrics, fixer, README writer/verifier, or
    target compliance verifier) and returns the first non-nil error.

### 3.2 Config & Overlay Assembly

`config.Builder.Assemble()` loads Jiri XML manifests under `manifests/` and
`integration/` (marking `/internal` manifests private), then parses
`tools/check-licenses/config.json`. It walks each listed overlay directory in
order (silently skipping missing optional overlays), skipping `patterns/` subdirs
(loaded by `stages/classify`), collecting license categories from
`allowed_licenses/<Category>/<SPDXID>/...`, recording `OutOfTreeReadmes` (later
overlays override earlier ones), and strictly decoding `.json` files under
`configs/` (except `template.json` and `config.json`, rejecting unknown JSON
fields and trailing tokens, and ignoring `.json` files outside `configs/`).
Finally, it scans any un-included `vendor/*/tools/check-licenses/assets`
directories to fill in missing virtual READMEs and license categories without
parsing their JSON configs.

### 3.3 SHAC Presubmit Integration

`//bundles/buildbot/static_checks` builds `//tools/check-licenses`, and
`//scripts/shac/check_licenses.star` (registered in `//scripts/shac/main.star`)
runs the `check_licenses` check:

-   **Full mode (`validate`)**: Triggers when `affected_files` is `None`, more
    than 100 files changed, any changed file touches `manifests/`, `jiri.lock`,
    or `tools/check-licenses/assets/`, or any deleted file touches
    `third_party/`, `vendor/`, `*README.fuchsia`, or `*LICENSE*`.
-   **Incremental mode (`project check --fast --format=json`)**: Runs on all
    other CLs, passing non-deleted affected files via `-file-list` and reading
    structured findings from `-findings_file`.
-   **Git hook note**: `//tools/agents/lib/githooks/adapters.py` skips
    `check_licenses` in local human git hooks (`HUMAN_SKIPPED_LINTERS`) due to
    latency; run `fx check-licenses` or `fx lint --only check_licenses`
    explicitly.

### 3.4 Relationship to Sibling Licensing Tooling

-   **`//tools/readme_fuchsia`**: Shared Go library for single-file
    `README.fuchsia` syntax, canonical formatting, and schema validation. Also
    powers the standalone `fx readme_fuchsia` CLI and SHAC's
    `readme_fuchsia_required_fields` check.
-   **`//build/licenses`**: Build-time GN SPDX generator (`license.gni`,
    `generated_licenses_spdx.gni`, and Python collector). Reads `applicable_licenses`
    GN metadata with a lightweight independent Python `README.fuchsia` parser
    (`//build/licenses/python/readme_fuchsia.py`) that looks up virtual READMEs
    in vendor overlays before `tools/check-licenses/assets/readmes/`.
-   **`//build/bazel/licenses/BUILD.gn`**: Aggregates `//sdk:fuchsia_collection`
    GN licenses into a Bazel input file (`legacy_ninja_build_outputs_licenses_spdx`).
-   **`//build/bazel_sdk/bazel_rules_fuchsia/fuchsia/licenses.bzl`**: Bazel SDK
    rules (`fuchsia_licenses_collection`, `fuchsia_licenses_spdx`,
    `fuchsia_licenses_classification`, `fuchsia_licenses_notice`,
    `fuchsia_licenses_review`) built on `@rules_license` aspects.

## 4. Which Concerns Live Here vs. Elsewhere

-   **`//tools/check-licenses` owns**:
    -   Whole-tree file discovery, skip rules, barrier-based project grouping,
        and incremental target pruning.
    -   License text classification (`google/licenseclassifier/v2`), notice
        chunking, and `NOTICE.fuchsia` consolidation.
    -   Policy compliance validation (approved license categories, allowlists,
        policy exceptions, first-party copyright headers) and CLI mutators
        (`policy add`, `allowlist add`, `fix`, `project update`).
    -   Ecosystem synthetic metadata generators (`Cargo.toml`, `go.mod`,
        `pubspec.yaml`).
    -   Public license patterns, configs, virtual READMEs, and pre-generated
        `assets/sdk/NOTICE.fuchsia`.
-   **Vendor overlays (`vendor/<name>/tools/check-licenses/assets/`) own**:
    -   Private/proprietary license patterns, allowlists, policy exceptions, and
        virtual READMEs for internal or partner packages.
-   **`//tools/readme_fuchsia` owns**:
    -   `README.fuchsia` file syntax, canonical field ordering, directive
        aliases, single-file schema validation, and `fx readme_fuchsia`.
-   **`//build/licenses` owns**:
    -   GN `license()` / `generated_licenses_spdx()` templates and build-time
        target-graph SPDX collection.
-   **`//build/bazel_sdk/bazel_rules_fuchsia/fuchsia/licenses.bzl` owns**:
    -   Bazel build-time license collection, SPDX, classification, notice, and
        review rules.

## 5. Testing

-   **Root package tests (`//tools/check-licenses`)**: `config_test`,
    `pipeline_test` (includes `golden_tree_test.go`), `readme_test`,
    `stages_boundary_test`, `stages_classify_test`, `stages_discover_test`,
    `stages_prune_test`, `stages_report_test`, `stages_validate_test`.
-   **Subpackage tests**: `//tools/check-licenses/cmd:cmd_test`,
    `//tools/check-licenses/cmd:docs_contract_test`,
    `//tools/check-licenses/metrics:metrics_test`,
    `//tools/check-licenses/util:util_test`.
-   **Test discovery**: All `host_go_test` targets are discovered automatically
    by `bazel_test_suite("bazel_tests")` in `//tools/BUILD.gn`
    (`tests = [ "//tools/..." ]`), feeding `//tools:tests_no_e2e` and
    `//tools:tests`. Do not add rollup `test_suite()` targets.

Run all tests locally with:

```bash
fx bazel test --config=host //tools/check-licenses/...
```

When `//tools:tests` (or `//tools:tests_no_e2e`) is included in your build graph,
these targets also appear in `tests.json` and can be run with `fx test --host`.
