# Bazel vendor directories

This directory contains vendored Bazel external repositories separated by
workspace, generated and maintained by `fx update-bazel-vendor-dir`:

- `fuchsia_in_tree/`: Vendored repositories for the Fuchsia in-tree platform
  build (`//build/bazel/toplevel.MODULE.bazel`).
- `bazel_sdk_in_tree/`: Vendored repositories for running the Fuchsia Bazel SDK
  test suite (`//build/bazel_sdk/tests/MODULE.bazel`) against the in-tree Bazel
  binary (`//prebuilt/third_party/bazel`).
- `bazel_sdk_oot/`: Vendored repositories for running the Fuchsia Bazel SDK test
  suite (`//build/bazel_sdk/tests/MODULE.bazel`) against the pinned out-of-tree
  Bazel binary (`//prebuilt/third_party/bazel_oot`).

Avoid manually making changes to the content of these directories, unless you
are certain they won't be automatically overwritten in the future.

## To add a new Bazel dependency

1.  Add a new `--repo` argument to the appropriate invocation in
    `//tools/devshell/contrib/update-bazel-vendor-dir`.
2.  Rerun `fx update-bazel-vendor-dir`.

## To upgrade a Bazel dependency

1.  Change the version of the dependency in
    `//build/bazel/toplevel.MODULE.bazel` or
    `//build/bazel_sdk/tests/MODULE.bazel`.
2.  Run `fx update-bazel-vendor-dir`.

If new dependencies are required, follow the instructions above to vendor them.
