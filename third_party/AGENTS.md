# Adding and maintaining third-party projects (`//third_party`)

Before adding, updating, migrating, or removing a third-party project under
`//third_party/`, read:

- [`README.md`](README.md) for links to third-party policies, language-specific
  guides, and vendoring documentation.
- [Third-party source code management](../docs/development/source_code/third-party-management.md)
  and [OSRB process](../docs/contribute/governance/policy/osrb-process.md) for
  OSRB approval, standard `//third_party/<name>/src` layout, `OWNERS`, and
  legacy migration steps.
  - **NEVER** push a CL adding external code or changing a dependency's license
    to Gerrit before OSRB approval.
- [`README.fuchsia` file syntax](../docs/development/source_code/third-party-metadata.md)
  for required metadata fields.
- [`../manifests/third_party/README.md`](../manifests/third_party/README.md)
  and [`bazel_vendor/README.md`](bazel_vendor/README.md) when adding or
  updating source manifests or vendored directories.

## CL scoping

- **Prefer separate CLs** for adding, updating, or deleting a third-party
  project versus changes that start using, stop using, or adapt callers to the
  project or new version, unless a breaking update requires adapting callers in
  the same CL to keep the build green. Keeping third-party lifecycle changes
  isolated simplifies review, licensing/OSRB audits, and rollbacks.
