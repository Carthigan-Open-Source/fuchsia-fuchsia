# Third-party dependencies

This directory contains Fuchsia-managed copies of third-party source code
dependencies.

## Policies and general documentation

Before adding, updating, or migrating a third-party project, see:

- [Third-party source code management](../docs/development/source_code/third-party-management.md):
  OSRB approval, freshness SLOs, standard `//third_party/<name>/src` layout,
  `OWNERS`, and migrating legacy repositories.
- [`README.fuchsia` file syntax](../docs/development/source_code/third-party-metadata.md):
  required metadata directives (`Name`, `URL`, `Revision`, `License`, etc.).
- [Open-source licensing policies](../docs/contribute/governance/policy/open-source-licensing-policies.md)
  and [OSRB process](../docs/contribute/governance/policy/osrb-process.md).
- [Testing third-party changes](../docs/development/testing/testing_third_party_changes.md).

Language-specific guides:

- **Rust**: [External Rust crates](../docs/development/languages/rust/external_crates.md).
- **Python**: [`//manifests/third_party/pylibs/README.md`](../manifests/third_party/pylibs/README.md).

Source manifests and vendored directories:

- [`//third_party/bazel_vendor/README.md`](bazel_vendor/README.md): Bazel
  vendored modules (`fuchsia_in_tree/`, `bazel_sdk_in_tree/`,
  `bazel_sdk_oot/`) and copied `no_workspace/` source trees.
- [`//manifests/third_party/README.md`](../manifests/third_party/README.md):
  Jiri manifests and `//manifests/third_party/MODULE.bazel` for `no_workspace/`.
