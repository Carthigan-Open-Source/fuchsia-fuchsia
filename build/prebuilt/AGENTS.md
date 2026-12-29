# Developing `//build/prebuilt` (`AGENTS.md`)

This guide is for **coding agents developing `//build/prebuilt/`** (adding or
maintaining centralized prebuilt packages, `cipd_prebuilt` rules, and the
direct-prebuilt SHAC ratchet). For consumer how-tos, see
[`docs/users/build_targets.md`](docs/users/build_targets.md) and
[`docs/users/scripts_and_tools.md`](docs/users/scripts_and_tools.md).

-   **Issue Tracker Component**: Buganizer `1477671` (recorded in
    [`METADATA.textproto`](METADATA.textproto)).
-   **Ownership**: [`OWNERS`](OWNERS)
    (`include /build/GIT_CLONE_FUCHSIA_OWNERS`).

## Engineering Principles

1.  **Mirrored centralized packages & narrow visibility**:
    -   Place every reusable prebuilt target in `//build/prebuilt/<path>`
        mirroring its `//prebuilt/<path>` directory rather than scattering
        duplicate `cipd_prebuilt*()` rules across `//src/` or `//tools/`.
    -   Scope target `visibility` to the narrowest package(s) or subtree that
        actually consume the prebuilt. Never use `"//visibility:public"`.
    -   Dependencies flow strictly inward toward `//build/prebuilt/...`:
        consumer packages under `//src/`, `//tools/`, and `//boards/` depend on
        `//build/prebuilt/...`, never the reverse. Do not `load()` `.bzl` files
        from `//src/` inside `//build/prebuilt/`.
2.  **Explicit DAMP targets & licensing discipline**:
    -   Every `BUILD.bazel` under `//build/prebuilt/` must include
        `package(default_applicable_licenses = ["//:license"])` to satisfy
        SHAC's `bazel_no_missing_default_licenses` check.
    -   When a prebuilt ships its own license file, fetch it with a dedicated
        `cipd_prebuilt_file()` target (for example, `name = "license_text"`)
        that sets `applicable_licenses = []` (so it does not inherit the
        package's `default_applicable_licenses = ["//:license"]`), define
        `license(name = "license", license_text = ":license_text", ...)` loaded
        from `@rules_license//rules:license.bzl`, and set
        `applicable_licenses = [":license"]` on the prebuilt asset targets.
    -   In GN (`BUILD.gn`), when a prebuilt ships its own license file (or
        nested `.spdx.json`), use `cipd_prebuilt_license()` from
        `//build/prebuilt/cipd_prebuilt.gni` and attach
        `applicable_licenses = [ ":<license>" ]` to the `cipd_prebuilt()` asset
        targets (using separate per-architecture license targets for multi-arch
        packages). If you wire a custom `license()` target manually with `deps`
        pointing at a `cipd_prebuilt()` or other generator target, that
        generator target must set
        `applicable_licenses = [ "//build/licenses:no_license" ]`: SPDX
        metadata collection walks `license()` `deps`, and file-scoped
        `applicable_licenses` applies to sibling targets, so omitting
        `no_license` causes recursive license lookup errors or GN dependency
        cycles.
    -   Declare targets explicitly rather than generating them with top-level
        `[... for ...]` list comprehensions so `bazel query` and static checks
        remain straightforward.
    -   Match host platform availability accurately against `platforms="..."`
        in `//manifests/`: use `HOST_OS_CONSTRAINTS` (from
        `//build/bazel/platforms:constraints.bzl`) or `["@platforms//os:linux"]`
        for multi-arch Linux (`linux-amd64,linux-arm64`) prebuilts, and
        `["@platforms//cpu:x86_64", "@platforms//os:linux"]` (alongside
        `host_os == "linux" && host_cpu == "x64"` guards in GN) for
        `linux-amd64`-only prebuilts so `linux-arm64` host builds remain green.
3.  **Staged outputs & source-tree isolation**:
    -   GN `cipd_prebuilt()` always fetches and stages in `default_toolchain`
        under `${cipd_prebuilt_root}/prebuilt/...` and redirects non-default
        toolchains via a `group()` so each prebuilt is staged at most once per
        build with fresh mtimes for Ninja convergence.
    -   Bazel `cipd_prebuilt_file()` and `cipd_prebuilt_directory()` fetch and
        materialize outputs inside `bazel-out/` and emit `CipdPrebuiltInfo`.
    -   Downstream targets and scripts must consume staged build outputs or
        bundled `runtime_tools` (never raw `//prebuilt/...` checkout paths).
4.  **One-way ratchet & synchronized scanners**:
    -   Never increase baseline counts in
        [`on_demand_migration/shac/direct_prebuilt_allowlist.json`](on_demand_migration/shac/direct_prebuilt_allowlist.json).
    -   When migrating callers away from direct `//prebuilt/...` paths, run
        `ratchet.py --update-allowlists` to ratchet down stale counts.
    -   Keep exclusion lists and checked extensions synchronized between
        [`on_demand_migration/scripts/ratchet/languages.py`](on_demand_migration/scripts/ratchet/languages.py)
        and [`//scripts/shac/prebuilts.star`](/scripts/shac/prebuilts.star).
5.  **Open-source & consumer neutrality**:
    -   `//build/prebuilt` lives in public `fuchsia.git`. Never include
        non-public or restricted terms, internal URLs, or private vendor
        subpaths in source files, tests, docs, or commit messages.
    -   Private allowlists live outside public `fuchsia.git`, while public
        baselines live in
        [`on_demand_migration/shac/direct_prebuilt_allowlist.json`](on_demand_migration/shac/direct_prebuilt_allowlist.json).
6.  **Documentation & design doc discipline**:
    -   Keep end-user guides (`docs/users/`), conceptual and system docs
        (`docs/ontology.md`, `docs/architecture.md`, `docs/designs/`), and
        coding-agent instructions (`AGENTS.md`) strictly separate.
    -   Design documents (`docs/designs/NNNN-<slug>.md`) explain **what** the
        mechanism does and **why** (context, goals, non-goals, conceptual
        model, invariants, trade-offs). Omit code snippets and multi-CL plans.
    -   Keep [`README.md`](README.md), [`docs/ontology.md`](docs/ontology.md),
        [`docs/architecture.md`](docs/architecture.md),
        [`docs/users/build_targets.md`](docs/users/build_targets.md),
        [`docs/users/scripts_and_tools.md`](docs/users/scripts_and_tools.md),
        the Documentation Index below, and remediation guidance in
        [`on_demand_migration/scripts/ratchet/languages.py`](on_demand_migration/scripts/ratchet/languages.py)
        synchronized whenever rules, layouts, or conventions change.
    -   **Never use Markdown tables** (`|` pipe tables or grid tables) anywhere
        under `//build/prebuilt/`; use nested or bold lead-in bullet lists so
        diffs remain clean and reviewable. Use plain ASCII punctuation (avoid
        Unicode dashes such as em-dash) to satisfy SHAC's
        `confusing_characters` check.

## Build, Lint & Test

-   **Include GN tests in the build graph** if not already configured (use
    `fx add-host-test //build/prebuilt/on_demand_migration/scripts/ratchet:tests`
    if adding only the ratchet tests, since `ratchet/BUILD.gn` asserts
    `is_host`):

    ```bash
    fx add-test //build/prebuilt:tests
    ```

-   **Run build-time GN staging and allowlist schema checks** (also builds the
    `python_host_test` targets without executing them):

    ```bash
    fx build //build/prebuilt:tests
    ```

-   **Run ratchet Python unit tests** (omit `:tests` so `fx test` matches both
    `:languages_test` and `:ratchet_test`):

    ```bash
    fx test //build/prebuilt/on_demand_migration/scripts/ratchet
    ```

    Or invoke `unittest` directly without a GN build:

    ```bash
    ./scripts/fuchsia-vendored-python -m unittest discover \
      -s build/prebuilt/on_demand_migration/scripts/ratchet -p '*_test.py' -v
    ```

-   **Run prebuilt pin probe Python unit tests**:

    ```bash
    fx test //build/prebuilt/on_demand_migration/scripts/prebuilt_metrics
    ```

    Or invoke `unittest` directly without a GN build:

    ```bash
    ./scripts/fuchsia-vendored-python -m unittest discover \
      -s build/prebuilt/on_demand_migration/scripts/prebuilt_metrics \
      -p '*_test.py' -v
    ```

-   **Run Bazel prebuilt fetch script unit tests**:

    ```bash
    fx bazel test --config=host //build/bazel/scripts:fetch_cipd_prebuilt_test
    ```

-   **Run SHAC Starlark tests and ratchet checks**:

    ```bash
    fx bazel test --config=host //scripts/shac/tests:prebuilts_test
    fx lint --only check_no_new_direct_prebuilts --all
    ```

-   **Regenerate allowlists after migrating direct prebuilt callers**:

    ```bash
    ./scripts/fuchsia-vendored-python \
      build/prebuilt/on_demand_migration/scripts/ratchet/ratchet.py \
      --update-allowlists
    ```

-   **Format and lint** before committing:

    ```bash
    fx format-code
    fx lint
    ```

## Documentation Index

Maintain this list of all documentation files under `//build/prebuilt/`:

-   **Top-Level & Architecture**:
    -   [`README.md`](README.md): Entry point and quickstart router.
    -   [`AGENTS.md`](AGENTS.md): Coding-agent engineering principles, build
        and test workflow, and documentation index.
    -   [`docs/ontology.md`](docs/ontology.md): Authoritative conceptual model
        (`CIPD Prebuilt Package`, `Manifest Entry`,
        `Centralized Prebuilt Package`, `Prebuilt Rule Target`,
        `Staged Prebuilt Output`, `Runtime Tool Bundle`,
        `Direct-Prebuilt Ratchet`, `Baseline Allowlist`).
    -   [`docs/architecture.md`](docs/architecture.md): Dependency boundaries,
        package inventory, GN/Bazel staging mechanics, `fx` runtime tool
        bundles, SHAC ratchet flow, and concern ownership.
-   **User Guides (`docs/users/`)**:
    -   [`docs/users/build_targets.md`](docs/users/build_targets.md):
        Declaring and consuming centralized `//build/prebuilt/...` targets in
        Bazel and GN.
    -   [`docs/users/scripts_and_tools.md`](docs/users/scripts_and_tools.md):
        Using prebuilt binaries from build scripts, host tests,
        `fx_script_host_tool` commands, legacy devshell scripts, and standalone
        helpers.
-   **Design Documents (`docs/designs/`)**:
    -   [`docs/designs/README.md`](docs/designs/README.md): Authoring rules and
        naming convention (`NNNN-<slug>.md`) for design documents.
    -   [`docs/designs/0001-on-demand-cipd-prebuilts.md`](docs/designs/0001-on-demand-cipd-prebuilts.md):
        Conceptual design for on-demand CIPD prebuilt fetching and the
        direct-prebuilt SHAC ratchet.
-   **On-Demand Migration & Ratchet Docs (`on_demand_migration/`)**:
    -   [`on_demand_migration/scripts/prebuilt_metrics/README.md`](on_demand_migration/scripts/prebuilt_metrics/README.md):
        CIPD prebuilt pin audit and cache invalidation probe CLI.
    -   [`on_demand_migration/scripts/ratchet/README.md`](on_demand_migration/scripts/ratchet/README.md):
        Direct-prebuilt language scanners, CLI usage, and testing.
    -   [`on_demand_migration/shac/README.md`](on_demand_migration/shac/README.md):
        Baseline allowlist format and update workflow.
    -   [`on_demand_migration/schemas/README.md`](on_demand_migration/schemas/README.md):
        JSON Schema definitions and build-time validation.
-   **External Touchpoints**:
    -   [`//build/bazel/rules/cipd_prebuilt.bzl`](/build/bazel/rules/cipd_prebuilt.bzl):
        Bazel `cipd_prebuilt_file()` and `cipd_prebuilt_directory()` rules.
    -   [`//build/bazel/scripts/fetch_cipd_prebuilt.py`](/build/bazel/scripts/fetch_cipd_prebuilt.py):
        Bazel fetch helper invoked by `cipd_prebuilt_*` actions.
    -   [`//scripts/shac/prebuilts.star`](/scripts/shac/prebuilts.star):
        SHAC check registering `check_no_new_direct_prebuilts`.
    -   [`//tools/devshell/.agents/skills/fx-host-tool/SKILL.md`](/tools/devshell/.agents/skills/fx-host-tool/SKILL.md):
        Authoring guide for Bazel-packaged `fx` host tools and scripts with
        `runtime_tools`.
    -   [`//tools/devshell/README.md`](/tools/devshell/README.md):
        Legacy devshell `#### PREBUILTS=` and `#### EXECUTABLE=` metadata
        reference.
