---
name: fuchsia-bazel-guidelines
description: >
  Fuchsia Bazel formatting, target visibility, platform-SDK dependency
  boundaries, language wrapper rules, host constraints, and test discovery
  conventions. Use for authoring, modifying, or code-reviewing BUILD.bazel,
  .bazel, and .bzl files except as noted below. Do NOT use for vendored or
  upstream third-party Bazel files, or as a standalone review orchestrator
  (use /review). For //build/bazel_sdk/, see
  build/bazel_sdk/.agents/skills/fuchsia-bazel-sdk-guidelines/SKILL.md.
---

# Fuchsia Bazel guidelines

Apply these rules when authoring, modifying, or reviewing `BUILD.bazel`,
`.bazel`, and `.bzl` files (outside `//build/bazel_sdk/` and vendored or
generated `third_party/` directories). These conventions distill the [Fuchsia
Bazel style guide][bazel-style] ([common][bazel-common], [BUILD.bazel
files][bazel-build], and [tests and test suites][bazel-tests]).

- When authoring or reviewing `.bzl` files, also apply
  [fuchsia-bzl-file-guidelines](/build/bazel/.agents/skills/fuchsia-bzl-file-guidelines/SKILL.md),
  and apply
  [fuchsia-bazel-rules-and-macros-guidelines](/build/bazel/rules/.agents/skills/fuchsia-bazel-rules-and-macros-guidelines/SKILL.md)
  when defining or modifying Starlark rules, macros, providers, or functions.
- Files under `//build/bazel_sdk/` follow separate SDK conventions covered by
  [fuchsia-bazel-sdk-guidelines](/build/bazel_sdk/.agents/skills/fuchsia-bazel-sdk-guidelines/SKILL.md).

## File structure, source lists, and globs

- **Standard `BUILD.bazel` layout:** Order sections as:
  1.  Copyright header (and optional package overview comment)
  2.  `load()` statements
  3.  `package(default_applicable_licenses = ["//:license"])` (required per
      [build_bazel_header_template.md][header-template])
  4.  Production and package-private `*_test` target declarations
- **Keep `BUILD.bazel` DAMP and avoid target-generating comprehensions:**
  Declare targets explicitly with literal `name` and label strings rather than
  generating targets with `[... for ...]` list comprehensions or computed
  name/label expressions so engineers, `bazel query`, and `bazel2gn` can inspect
  targets directly (see [avoid list comprehensions for generating
  targets][bazel-list-comprehensions], [prefer literal strings for target names
  and labels][bazel-literal-strings], and [prefer literal strings for
  labels][bazel-common-literal-strings]). List comprehensions are still allowed
  when computing values for local variables or non-label target attributes.
  Never modify shared `.bzl` rules or macros inside a target migration CL; land
  `.bzl` rule/macro changes in a separate `[bazel][<area>]` CL reviewed by
  `//build/bazel/BAZEL_OWNERS`.
- **Never use `glob()` or recursive globs (`**`):** List source and data files
  explicitly (SHAC error). Because `fx build` invokes Bazel from Ninja actions,
  Ninja cannot detect newly added files that match an existing `glob()`, causing
  stale incremental builds and `fx test` runs. Do not edit `glob_allowlist.json`
  files (such as `build/bazel/shac/*glob_allowlist.json`) without Build team
  approval.
- **Shared list variables:** Local variables are permitted in `BUILD.bazel` for
  large, substantially similar `srcs`, `deps`, or `visibility` lists. Never
  remove or subtract items from a list variable.
- **String quoting:** Use double quotes (`"..."`) by default; use single quotes
  only when doing so avoids escaping embedded double quotes (`\"`).

## Target visibility in BUILD.bazel

- **Never use public visibility:** Do not use `"//visibility:public"` outside
  `//build/bazel_sdk/*rules*/...` (SHAC error).
- **Describe the target's audience, not a caller allowlist:** Follow
  [common.md][bazel-visibility] when scoping `visibility`:
  - If 5+ packages within a subsystem consume a target, group to that
    subsystem's lowest common ancestor (such as
    `["//src/storage:__subpackages__"]`) rather than enumerating individual
    `:__pkg__` callers -- without collapsing all the way to
    `//src:__subpackages__` or a repository root `:__subpackages__` (such as
    `//:__subpackages__`) unless genuinely tree-wide or repo-wide.
  - Define a `package_group()` when several packages share the same multi-tree
    audience (such as driver or IDK history packages). Note that negative
    package specs work in target `visibility` but not in `.bzl` load
    `visibility()`.
  - **Deprecated targets** are the exception: list exact current `:__pkg__`
    consumers so new usages are blocked.
  - Use `"//:__pkg__"` (never `"//:__subpackages__"`) when granting access to
    targets defined in the workspace root package (`//`).
  - Preserve architectural boundaries enforced in GN via `assert_no_deps` (for
    example, do not expose internal runtime `bin/` targets broadly when callers
    must depend on a public `//sdk/lib/...` wrapper).
- **Avoid package `default_visibility`:** Specify `visibility` per exported
  target instead of setting `package(default_visibility = [...])`. Broad
  `default_visibility` (`"//visibility:public"`, `"//:__subpackages__"`,
  `"//src:__subpackages__"`, or a repository root `:__subpackages__`) is
  disallowed.
- **Omit `visibility` on package-private targets:** Targets in `BUILD.bazel` are
  package-private (`:__pkg__`) by default, unlike GN where targets default to
  public. Exceptions:
  - Targets instantiated inside legacy `def` macros must explicitly set
    `visibility = ["//visibility:private"]`.
  - Dual-built `bazel2gn` files with intra-package dependencies may include
    `":__pkg__"` in `visibility` when needed by GN, accompanied by a comment
    referencing `bazel2gn`.
- **Mandatory `visibility` on public-by-default rules:** Always specify explicit
  `visibility` on `config_setting()` and `exports_files()` (SHAC error), which
  Bazel otherwise defaults to public.
- **Vendor visibility restrictions:** Public `fuchsia.git` `BUILD.bazel` files
  (outside `//vendor/`) must never name vendor subpaths or partner names in
  visibility lists (SHAC error); consult
  `//scripts/shac/bazel_lint/checks/visibility_utils.py` if you need vendor
  visibility in `fuchsia.git`. Files under `//vendor/` may reference
  `//vendor/...` subpaths in `visibility`.

## Platform boundaries, language wrappers, constraints, and labels

- **Do not mix platform and Bazel SDK symbols or repositories:**
  - **Platform targets** (including AIBs and IDK inputs) must never reference
    `bazel_sdk` paths or load/depend on `@fuchsia_sdk//`, `@internal_sdk//`, or
    `@rules_fuchsia//fuchsia` (SHAC error). `@fuchsia_rules_common//` is
    reserved for Build-team rules that share implementation with the SDK.
  - **SDK-based targets** (such as drivers, components, packages, boards, and
    products built with `@rules_fuchsia//` and `@fuchsia_sdk//`, including via
    `@rules_cc//`) must not load or depend on platform `//build/bazel/rules/...`
    wrappers outside intentional build-graph bridges (such as prebuilt or
    product configuration bridges).
- **Avoid the `fuchsia_` prefix for platform rules and macros:** Do not name
  platform `.bzl` files, rules, or macros `fuchsia_*`; that prefix belongs to
  the Fuchsia Bazel SDK. Platform wrappers around common rules use `fx_*`
  (`fx_cc_library()`, `fx_package()`).
- **Use Fuchsia language wrappers for platform targets (SHAC error):**
  - **C/C++:** Load `fx_cc_*()` from `//build/bazel/rules/cc/...` (and
    `fx_cc_*_library_zx()` for Zircon libraries), never `cc_*` from
    `@rules_cc//`. (SDK-based targets use `@rules_fuchsia//` or `@rules_cc//`
    instead.)
  - **Rust:** Load `rustc_*()` from `//build/bazel/rules/rust/...`, never
    `rust_*` from `@rules_rust//`.
  - **Host tests:** Load `host_go_test()`, `host_py_test()`, and `host_test()`
    from `//build/bazel/rules/host_tests/...`, never `go_test()`, `py_test()`,
    or `sh_test()`.
  - **Non-test Go and Python rules:** Fuchsia has no custom wrappers; load
    directly from `@io_bazel_rules_go//go...` and `@rules_python//python...`.
- **Python Pyrefly checks (`no-pyrefly` policy):** `pyrefly_aspect`
  (`//build/bazel/aspects/pyrefly.bzl`) automatically type-checks first-party
  Bazel Python targets against `//:pyproject.toml`. Declare direct Python
  imports in `deps`; when updating `.py` files, follow
  [fuchsia-python-best-practices](/.agents/skills/fuchsia-python-best-practices/SKILL.md).
  Restrict `tags = ["no-pyrefly"]` as follows:
  - **New targets:** Do not add `tags = ["no-pyrefly"]`, except for generated
    untyped files (such as `*_pb2.py` paired with `.pyi` stubs) or third-party
    prebuilt wheel targets under `//build/prebuilt/third_party/...`.
  - **GN-to-Bazel migrations:** Fix Pyrefly errors directly when small. If
    pre-existing errors (for example, from GN `enable_mypy = false`) would bloat
    the migration CL, temporarily add `tags = ["no-pyrefly"]` with a tracking
    bug comment (for example, `TODO(https://fxbug.dev/575968075)`), to be
    removed in a follow-up CL. On dual-built `bazel2gn` `py_library()` and
    `py_binary()` targets that previously ran mypy in GN, add `#
    @bazel2gn:raw_attribute:enable_mypy = true` to avoid dropping type checking
    in both builds ([Python mypy][bazel2gn-mypy]).
  - **Missing imports:** Until https://fxbug.dev/584035303 is fixed,
    `//:pyproject.toml` sets `ignore-missing-imports = ["*"]`, so a passing
    build doesn't prove that imports resolve. Depend on the target that provides
    each imported module, and set `imports` where needed (such as `imports =
    [".."]` for package roots, or `imports = ["."]` for bare sibling imports).
    Never set `imports` on `bazel2gn`-synced `py_binary()` targets
    (`pyrefly_aspect` already searches their `main` directory); for exported
    `py_library()` targets in flat directories, use package-qualified imports
    (`from <pkg> import ...`) instead of `imports = ["."]` so their directory
    doesn't leak onto `sys.path`. To check, comment out that `pyproject.toml`
    line locally (don't commit it) and run `fx bazel build --config=host
    <target>`. Leave imports that can't resolve in Bazel (for example, locally
    generated modules) as they are: Pyrefly rejects unused `# pyrefly:
    ignore[missing-import]` comments while the wildcard is set.
- **Platform and CPU constraints (`target_compatible_with`):** See [BUILD.bazel
  files][bazel-target-compat] for full details:
  - **Host targets:** Host tools, host tests, and host-only libraries must set
    `target_compatible_with = HOST_OS_CONSTRAINTS` from
    `//build/bazel/platforms:constraints.bzl`. Never use `HOST_CONSTRAINTS` from
    `@platforms//host:constraints.bzl` (SHAC error; pins the host CPU and breaks
    cross-CPU host builds) and never substitute `["@platforms//os:linux"]`.
  - **Fuchsia-only and CPU-specific targets:** Use `["@platforms//os:fuchsia"]`
    for Fuchsia-only targets and `@platforms//cpu:<arch>` (`x86_64`, `arm64`,
    `riscv64`) for architecture restrictions rather than `select()` + `#
    @bazel2gn:raw_overwrite:`.
  - **Constraint values, `alias()`, and `select()`:** Pass `constraint_value`
    labels (not `config_setting` labels) to `target_compatible_with`, repeat the
    same `target_compatible_with` on any `alias()` to a constrained target, and
    ensure every label in every branch of a `select()` exists in the build graph
    (because `bazel query` traverses unselected branches).
- **Permitted and prohibited label forms:**
  - Use `:target` only for targets/files in the same package, and `//path:name`
    (or `@platforms//...`, `@bazel_skylib//...`) across packages.
  - `//:` labels are valid for targets and files defined directly in the
    workspace root package (`//`), such as `package(default_applicable_licenses
    = ["//:license"])`. Never use workspace-root-relative package or
    subdirectory labels (`//:dir/foo`) -- except `"//:prebuilt/..."` for CIPD
    prebuilts -- and never place slashes after the colon (`//pkg:subdir/name`)
    (SHAC error).

## Tests and test discovery

For platform packages (excluding SDK test packages such as
`fuchsia_unittest_package()`), Fuchsia finds Bazel tests from patterns, not from
hand-maintained `test_suite()` rollups:

- **Package (`BUILD.bazel`):** Name test targets ending in `_test` and keep them
  **package-private** (omit `visibility`). `fx gen` builds discovered tests as
  top-level targets, so tests never need `visibility` to be selected. Don't
  define package or area `test_suite()` targets for `tests.json`, and don't put
  tests in a `filegroup()`. Avoid per-CPU test targets.
- **Area (`BUILD.gn`):** Each area has one `bazel_test_suite("bazel_tests")` in
  its root `BUILD.gn` with `tests = [ "//<area>/..." ]`, **added to `deps` of a
  reachable `group("tests")` in the same `BUILD.gn`**. A `bazel_test_suite()`
  that no reachable GN test group depends on silently omits its tests from
  `tests.json`. Host and device tests mix freely: `fx gen` sorts `host_test()`
  and `fx_test()` targets by rule kind. A new test in a package under an
  existing pattern needs no other wiring.
- **Entries:** `tests` and `exclude_tests` accept only recursive patterns
  (`"//pkg/..."`) and full test labels (`"//pkg:name"`). Listing a
  `test_suite()` label is an error, and `fx gen` fails if any entry matches no
  tests. Patterns skip tests tagged `"manual"`; listing a manual test by label
  includes it. `host_rustc_test()` and `host_cc_test()` don't forward `tags` to
  their `host_test()`, so use `exclude_tests` for them. Use `exclude_tests`
  (with a comment) for tests an area shouldn't run, such as tests that still run
  from their GN twin.
- **Product bundle groups:** A `product_bundle_test_group()` finds
  `bazel_test_suite()`s through its `target_tests` (device tests) and
  `host_tests` (host tests).
- **Running locally:** Use patterns, such as `fx bazel test --config=host
  //src/foo/...`.

## Review severity

When reviewing changes against these guidelines, distinguish **`blocking`**
defects (Gerrit Checks `WARNING`) from **`suggestion`** / hygiene notes (Gerrit
Checks `INFO`), respecting documented SHAC exemptions:

- **`blocking` (Gerrit Checks `WARNING`):**
  - SHAC-enforced errors (for non-exempt platform files): missing
    `package(default_applicable_licenses = ["//:license"])`, `glob()` or
    recursive `**` globs, `"//visibility:public"` (outside exempted paths such
    as `build/config/**`), broad `default_visibility`, missing `visibility` on
    `config_setting()` or `exports_files()`, vendor subpath leaks in public
    `fuchsia.git` files, platform/SDK boundary mixing (outside exempted
    `boards/**` and driver trees), `cc_*`/`rust_*` instead of
    `fx_cc_*`/`rustc_*` (outside files loading `@fuchsia_sdk//` or
    `@rules_fuchsia//fuchsia`), `HOST_CONSTRAINTS`, workspace-root `//:dir/foo`
    labels, and rollup `test_suite()` targets.
  - Prohibited `//pkg:subdir/name` colon-slash labels and test-wiring bugs that
    silently drop tests (`bazel_test_suite()` not wired into a reachable GN
    `group("tests")`, a needed test left out by `exclude_tests` or a forwarded
    `"manual"` tag, or a new package with no area `tests` pattern covering it).
  - List comprehensions generating targets in `BUILD.bazel` files (`[... for
    ...]` instead of explicit target declarations with literal `name` strings;
    see [avoid list comprehensions for generating
    targets][bazel-list-comprehensions]).
  - Computed or non-literal target `name` attributes in `BUILD.bazel` files, and
    split or dynamically constructed label strings in `BUILD.bazel` or `.bzl`
    files (such as `name = "%s_lib" % _NAME`, `_PKG + ":bar"`, or splitting a
    long label across lines with `+`, except computed names or labels inside
    `.bzl` macros derived from macro parameters; see [prefer literal
    strings][bazel-literal-strings] and [prefer literal strings for
    labels][bazel-common-literal-strings]).
  - Constraint or architectural errors (accidentally narrowing multi-platform
    libraries, or exposing internal targets across GN `assert_no_deps`
    boundaries).
- **`suggestion` / hygiene (Gerrit Checks `INFO`):**
  - CL-scoping workflow rules (such as modifying shared `.bzl` rules or macros
    inside a target migration CL instead of a dedicated `[bazel][<area>]` CL
    reviewed by `//build/bazel/BAZEL_OWNERS`).
  - Target visibility audience cleanup (grouping 5+ `:__pkg__` callers to a
    subsystem LCA, removing redundant `visibility` on package-private targets),
    `BUILD.bazel` section ordering, string quoting, and `fuchsia_` naming
    cleanup on non-SDK platform targets.
  - Non-exempt new targets tagged `no-pyrefly`, or temporary migration `tags =
    ["no-pyrefly"]` opt-outs missing a tracking bug comment (for example,
    `TODO(https://fxbug.dev/575968075)`).

## Verification and review workflow

After authoring or modifying Bazel files, run the Build -> Lint -> Test loop
from the modified repository root before committing:

```posix-terminal
fx format-code
fx lint
fx build
```

- If the directory is dual-built with `bazel2gn` (contains the `BAZEL2GN
  SENTINEL` in `BUILD.gn`), re-sync and verify parity with `fx bazel2gn -d
  <dir>` and `fx lint --only=verify_bazel2gn`.
- Run affected test targets via `fx test` (and run `fx bazel test
  //path/to/tests:...` directly for Starlark rule/analysis tests, which do not
  fail `fx build` or run under `fx test`).

## Quick review checklist

- [ ] `package(default_applicable_licenses = ["//:license"])` follows `load()`;
  no `glob()`, recursive `**` globs, list comprehensions generating targets,
  non-literal target `name` or split/computed label strings,
  workspace-root-relative `//:dir/foo` labels (except `"//:prebuilt/..."`), or
  `//pkg:a/b` colon-slash labels.
- [ ] No `"//visibility:public"`, broad `default_visibility`, or disallowed
  vendor subpaths; visibility describes an audience (subsystem LCA or
  `package_group` rather than long caller lists); `config_setting()` and
  `exports_files()` set explicit visibility.
- [ ] No `@fuchsia_sdk//`, `@internal_sdk//`, `@rules_fuchsia//`, or `fuchsia_*`
  definitions in platform packages.
- [ ] Platform C/C++ and Rust targets use `fx_cc_*` and `rustc_*` wrappers;
  Python targets declare direct imports in `deps` (setting `imports` where
  needed, but not on `bazel2gn`-synced `py_binary()` or exported flat-dir
  `py_library()`), omit `tags = ["no-pyrefly"]` on non-exempt new targets, and
  document temporary migration opt-outs with a tracking bug.
- [ ] Host tools and host-only libraries use `HOST_OS_CONSTRAINTS` (not
  `HOST_CONSTRAINTS` or `@platforms//os:linux`), and `target_compatible_with`
  does not accidentally narrow multi-platform libraries.
- [ ] Platform `*_test` targets are package-private, no new `test_suite()`
  rollups exist for `tests.json`, and an area `bazel_test_suite()` `tests`
  pattern (wired into a reachable `group("tests")` in `BUILD.gn`) covers each
  new test.

[bazel-style]: /docs/development/languages/bazel/style/README.md
[bazel-common]: /docs/development/languages/bazel/style/common.md
[bazel-common-literal-strings]: /docs/development/languages/bazel/style/common.md#prefer-literal-strings
[bazel-visibility]: /docs/development/languages/bazel/style/common.md#visibility
[bazel-build]: /docs/development/languages/bazel/style/build_files.md
[bazel-list-comprehensions]: /docs/development/languages/bazel/style/build_files.md#avoid-list-comprehensions
[bazel-literal-strings]: /docs/development/languages/bazel/style/build_files.md#prefer-literal-strings
[bazel-target-compat]: /docs/development/languages/bazel/style/build_files.md#target-compatible-with
[bazel-tests]: /docs/development/languages/bazel/style/tests.md
[header-template]: /build/bazel/references/build_bazel_header_template.md
[bazel2gn-mypy]: /build/tools/bazel2gn/README.md#python-mypy
