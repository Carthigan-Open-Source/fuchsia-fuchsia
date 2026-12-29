# Tests and test suites

[TOC]

## Overview

This page provides style and best practices for defining tests in
[`BUILD.bazel` files][build-files-guide] and connecting them to the GN build
graph. The guidance on this page is in addition to the
[common Bazel style guide and best practices][common-guide] and the
[`BUILD.bazel` files style guide][build-files-guide]. For instructions on how
to define, build, and run host and device test targets, see
[Bazel tests][bazel-tests-guide].

This page is part of the
[Bazel style guide and best practices][style-guide-landing-page].

## How Bazel tests reach tests.json {:#test-discovery}

Bazel tests reach `tests.json`, and so `fx test` and infra builders, through
pattern-based discovery:

* Each package defines its tests in its own `BUILD.bazel` file. It doesn't
  define `test_suite()` targets for them, and the tests don't need any
  `visibility`.

* Each area's `BUILD.gn` file has a `bazel_test_suite()` target whose `tests`
  list holds a recursive pattern that covers the area, such as
  `"//src/connectivity/bluetooth/..."`. The area's `group("tests")` depends on
  it (see [Connecting Bazel tests to the GN build graph][connecting-to-gn]).

* `fx gen` runs a `bazel query` to find every `host_test()` and `fx_test()`
  that the patterns match, including tests defined by macros, and adds them to
  `tests.json`. Host and device tests can be mixed: `fx gen` tells them apart
  by rule kind.

Adding a test to a package under an existing pattern needs no other wiring.
`fx gen` reruns on the next `fx build` whenever an existing `BUILD.bazel` file
under the patterns changes. After you add a new `BUILD.bazel` file, run
`fx gen` yourself.

### Example

`//src/connectivity/bluetooth/lib/packet-encoding/BUILD.bazel`:

```bazel
host_test(
    name = "packet-encoding_host_test",
    ...
)

fx_test(
    name = "packet-encoding_test",
    ...
)
```

`//src/connectivity/bluetooth/BUILD.gn`:

```gn
import("//build/bazel/bazel_test_suite.gni")

bazel_test_suite("bazel_tests") {
  tests = [ "//src/connectivity/bluetooth/..." ]
}

group("tests") {
  testonly = true
  deps = [
    ":bazel_tests",
    ...
  ]
}
```

## Defining Bazel tests

### Target names and visibility {:#target-names-and-visibility}

* **Target names**: The names of test targets always end in `"_test"`.

* **Test target visibility**: Leave test targets with package-private
  visibility, which is generally the default (see [Target
  visibility][target-visibility]). `fx gen` builds discovered tests as
  top-level targets, so they don't need to be visible to the `BUILD.gn` file
  or to any other package. The `bazel_no_test_visibility` `shac` check enforces
  this in `BUILD.bazel` files.

### Don't define rollup test_suite() targets {:#no-rollup-test-suites}

Don't define package or area `test_suite()` targets to get tests into
`tests.json`, and don't put tests in a `filegroup()` or similar.
`bazel_test_suite()` rejects `test_suite()` labels in its `tests` list, so a
rollup `test_suite()` does nothing. The `bazel_no_test_suite_rollups` `shac`
check enforces this in `BUILD.bazel` files.

The same goes for `stamp_group()`, `alias()`, and `filegroup()` targets named
like `tests` or `foo_tests` that only wrap tests or other rollups. These
often show up in `bazel2gn` packages only so that a parent `BUILD.gn` file can
keep depending on `<package>:tests`. Delete the target and remove that
dependency from the parent instead. The check doesn't flag a `tests` target
that builds non-test targets, such as a library that's only built to check
that it compiles.

You can still define a `test_suite()` that groups tests for running by hand
with `fx bazel test`, such as stress tests or benchmarks that are tagged
`"manual"`. Tag the suite itself `"manual"` too, which tells readers that
nothing runs it automatically and keeps it out of `//...` wildcards. Nothing
builds such a suite in presubmit, so it can break silently when its tests are
renamed or deleted.

```bazel
test_suite(
    name = "stress_tests",
    tests = [
        ":foo_stress_test",
        ":bar_stress_test",
    ],
    tags = ["manual"],
)
```

The check also exempts tests of the build's own Bazel rules under
`//build/bazel` and `//build/bazel_sdk`, and build-only test suites elsewhere
whose only `visibility` is `//build/bazel/rules/tests:__pkg__`. Those suites
are built by `//build/bazel/rules/tests` rather than run from `tests.json`.

### Give each fx_test() its own fx_package() {:#one-fx-test-per-fx-package}

Only one `fx_test()` can wrap each `fx_package()`, which the
`bazel_fx_test_unique_package` `shac` check enforces (`fx_test()` requires its
`package` to be in the same `BUILD.bazel` file, so that the check sees every
`fx_test()` that wraps it). A device test is named after the URL of its
component, which comes from the `fx_package()` rather than from the `fx_test()`
target, so two `fx_test()` targets that wrap the same package produce tests
with the same name. `fx test` and infra builders need
test names to be unique.

To run the same test component with different `fx_test()` attributes (for
example, different `environments`), give each `fx_test()` its own
`fx_package()` of the component. The packages get different URLs as long as
they don't set the same `package_name` (which defaults to the target name).

### Platform and CPU architecture compatibility {:#platform-compatibility}

#### Target platform compatibility (target_compatible_with)

Test targets can and should specify `target_compatible_with` as appropriate
(for example, `target_compatible_with = HOST_OS_CONSTRAINTS` on host tests; see
[`target_compatible_with`][target-compatible-with]).

However, do not rely on [Bazel test compatibility][bazel-test-compatibility] to
filter test targets and only run compatible ones. `fx gen` sends `host_test()`
targets to the host configuration and `fx_test()` targets to the Fuchsia
configuration based on their rule kind, not on `target_compatible_with`.

Note: **TODO([https://fxbug.dev/540003943][fxbug-540003943]{:.external}):**
Formalize this.

#### CPU architecture {:#cpu-architecture}

Avoid defining separate tests for, for example, each CPU architecture where
possible. Ideally, a single test target can be built for all CPU
architectures.

In rare cases, there may be CPU architecture-specific tests, such as unit tests
for a SIMD library written in assembly. In these cases, seek guidance from the
Build team. (Once we have some experience with these scenarios, we can update
this text.)

### Keeping a test out of tests.json {:#excluding-tests}

There are two ways to keep a test that a pattern matches from running:

* Add `tags = ["manual"]` to the test target. Like `bazel test`, recursive
  patterns skip tests tagged `"manual"`. Use this for tests that should never
  run on their own, such as a test target that another test depends on. A
  `bazel_test_suite()` can still include a manual test by listing its label.
  This only works if the tag ends up on the `fx_test()` or `host_test()` rule.
  `host_rustc_test()` and `host_cc_test()` don't forward `tags` to their
  `host_test()` yet, so use `exclude_tests` for those.

* List the test, or a pattern that covers it, in the `bazel_test_suite()`'s
  `exclude_tests`. Use this for area-level exceptions, such as a test that
  still runs from GN while both build systems define it. Add a comment that
  explains why the test is excluded.

### Rust unit tests {:#rust-unit-tests}

In GN, the `rustc_*()` templates accept a `with_unit_tests` parameter that when
true automatically generates unit test targets from the tests in the source
files.

Note: **TODO:** Decide whether we want to follow this pattern in Bazel, and if
not, recommend a pattern.

Note: **TODO:** If we decide to use this pattern, stop passing the macros'
`visibility` attribute to the test targets.

## Connecting Bazel tests to the GN build graph {:#connecting-to-gn}

Note: This section applies while GN is still driving the overall build.

Each area has one `bazel_test_suite()` target, usually named `"bazel_tests"`,
in the `BUILD.gn` file at the root of the area. Add it to that file's
`group("tests")` so the existing GN test groups make it reachable from
builders.

The `tests` and `exclude_tests` lists accept two kinds of entries:

* Recursive patterns such as `"//src/foo/..."`, which match every
  `host_test()`, `fx_test()`, and `fx_bootfs_test()` in and below `//src/foo`,
  except those tagged `"manual"`.

* Test labels such as `"//src/foo:bar_test"`. Use full labels starting with
  `"//"`. Labels of `test_suite()` targets are an error.

Other Bazel target patterns, such as `:all` or `:*`, aren't supported. `fx gen`
fails if any entry in `tests` or `exclude_tests` matches no tests, so a typo or
a stale entry doesn't silently drop tests.

Use the optional `test_kinds` parameter to select a subset of test kinds from
`tests` (`"bootfs"`, `"device"`, `"host"`, and/or `"e2e"`). When omitted,
`test_kinds` defaults to `[ "bootfs", "device", "host" ]`. End-to-end host
tests tagged `"fuchsia:e2e"` (such as `python_mobly_test()` and
`emulator_go_test()` targets) are excluded unless `"e2e"` is explicitly
included in `test_kinds`; including `"e2e"` also adds a dependency on
`//build/bazel:e2e_test_marker` in `e2e_test_libs`, so GN's `assert_no_deps`
prevents placing E2E suites under `no_e2e` test groups.

Prefer one pattern for the whole area over a list of packages, so that new
packages are covered without edits to the `BUILD.gn` file.

### Product bundle test groups {:#product-bundle-test-groups}

A `product_bundle_test_group()` finds the `bazel_test_suite()` targets that
its `target_tests` and `host_tests` reach. Walking `target_tests` keeps only
the device tests from those suites, and walking `host_tests` keeps only the
host tests. Host tests that a group finds only run through that group, unless
something outside every product bundle group also finds them.

<!-- Reference links -->

[bazel-test-compatibility]: /docs/development/build/bazel_concepts/tests.md#bazel-test-compatibility
[bazel-tests-guide]: /docs/development/build/bazel_concepts/tests.md
[build-files-guide]: build_files.md
[common-guide]: common.md
[connecting-to-gn]: #connecting-to-gn
[fxbug-540003943]: https://fxbug.dev/540003943
[style-guide-landing-page]: README.md
[target-compatible-with]: build_files.md#target-compatible-with
[target-visibility]: build_files.md#target-visibility
