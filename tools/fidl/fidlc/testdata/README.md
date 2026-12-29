# FIDL test libraries

This directory contains the FIDL test libraries used for golden files.

## Add a new library

To add a new standalone library:

1. Choose a **name**, e.g. `foo_bar`.
2. Create a FIDL file with the `.test.fidl` extension, e.g. `foo_bar.test.fidl`.
3. Declare the library as `test.` followed by **name** without underscores,
   e.g. `library test.foobar;`.
4. Add a `fidl_golden_library` target for it in `BUILD.bazel`, and add the
   `.test.fidl` filename to `srcs` of `verify_files_exist` in `BUILD.bazel`.
5. Add an entry to `_RAW_FIDL_TESTDATA_INFO` (exported via `fidl_testdata_info`)
   in `info.bzl`, providing the **name** and the target defined in
   `BUILD.bazel`, e.g.:

```starlark
{
    "name": "foo_bar",
    "target": "//tools/fidl/fidlc/testdata:test.foobar",
}
```

## Add a new library with dependencies

To add a new library with dependencies, you must create a subdirectory
containing multiple FIDL files. This should only be done to accommodate
dependencies, not to group together similar standalone libraries.

1. Choose a **name**, e.g. `foo_bar`.
2. Create a subdirectory named **name** containing two or more FIDL files ending
   in `.test.fidl` and a `BUILD.bazel` file using `fidl_golden_library` to build
   them.
3. Ensure one of the libraries is named appropriately, e.g. `test.foobar`,
   and that its build target name is the same.
4. Add an entry to `_RAW_FIDL_TESTDATA_INFO` (exported via `fidl_testdata_info`)
   in `info.bzl`, providing the **name** and the target defined in
   `BUILD.bazel`, e.g.:

```starlark
{
    "name": "foo_bar",
    "target": "//tools/fidl/fidlc/testdata/foo_bar:test.foobar",
}
```

## Golden tests

FIDL tools in `//tools/fidl` use the test libraries as input when defining Bazel
golden targets: `//tools/fidl/fidlc:fidlc_golden_tests` uses `golden_test`
(`//build/bazel/rules/testing:golden_test.bzl`), and the `fidldoc` and
`fidlgen_*` golden targets use `verify_golden_files`
(`//build/bazel/rules:golden_files.bzl`).

To check or update all FIDL-related goldens, run `fx check-goldens fidl`.
