---
name: assembly-config-schema-review
description: >
  Reviews Fuchsia Product Assembly config_schema changes for public API
  design, data modeling, serde defaults, WalkPaths, fuchsia.dev doc-comments,
  out-of-tree compatibility, and test quality. Use when reviewing Rust changes
  under src/lib/assembly/config_schema/. Do NOT use as a standalone review
  orchestrator (use /review instead) or for changes outside config_schema.
---

# Assembly config schema review

You are reviewing changes to `//src/lib/assembly/config_schema`, which defines
the public API contract for Fuchsia Software Assembly configuration and
generates reference docs at `fuchsia.dev/reference/assembly/`.

## Sources of truth

Read the authoritative crate rubric before reviewing:

- [`//src/lib/assembly/config_schema/README.md`](../../../config_schema/README.md):
  Complete rubric covering minimal schema design, placement boundaries, type
  modeling, serde defaults, `skip_serializing_if`, `Option` usage, `WalkPaths`,
  `JsonSchema` doc-comments, out-of-tree schema evolution, and testing rules.

## Review process

1.  Read the rubric in `//src/lib/assembly/config_schema/README.md` and inspect
    the diff in context of the surrounding struct or module.
2.  Verify schema placement and necessity (minimal schema surface, single flag
    tying inclusion and enablement, and strict separation across
    `PlatformSettings`, `ProductSettings`, `BoardConfig`, `BoardInputBundle`,
    and `DeveloperOverrides`).
3.  Verify data modeling and serde invariants:
    - Invalid or mutually exclusive states encoded in enums, nested structs, or
      `NonZeroU*` rather than flat sibling fields or magic `0`/`-1`/`""`
      sentinels.
    - Container-level `#[serde(default, deny_unknown_fields)]` paired with
      `#[derive(Default)]` (when all fields use standard Rust type defaults) or
      manual `impl Default` (when any field has a non-type-standard default) --
      never field-level `#[serde(default = "fn")]`, no `Default` on structs with
      required fields, and no `derivative` in new structs.
    - `#[serde(skip_serializing_if = ...)]` on all defaulted, optional, and
      collection fields, and never using `crate::common::is_default` on fields
      whose struct default differs from `T::default()`.
    - `WalkPaths` and `#[walk_paths]` on every path-bearing struct field up to
      the container root, with custom `FileType::PackageManifest` impls for
      package manifests, plus `#[schemars(schema_with = ...)]`.
4.  Verify `///` doc-comments (80-column wrap, no rustdoc bracket links, no AIB
    or kernel-arg leaks, no hardcoded upstream defaults) and out-of-tree
    backwards-compatibility (soft transitions, `#[serde(skip_serializing)]`
    deprecation grace periods, safe default flips).
5.  Audit unit tests strictly against the Testing Rubric:
    - Require a separate colocated `test_default_serialization_<type_name>()`
      (or `test_default_serialization()` for single-type files) calling
      `crate::common::tests::assert_default_serializes_to_from_empty::<T>()` for
      every newly added `Default` config struct (or
      `crate::common::tests::assert_default_fields_omitted_from_serialization(value,
      expected)` for container structs with required fields or internally-tagged
      enums with defaulted variant fields). Because
      `assert_default_serializes_to_from_empty` asserts `serialized == "{}"`, it
      already catches `crate::common::is_default` and
      missing-`skip_serializing_if` mismatches on non-type-standard defaults.
    - Do **not** require per-field `assert_serialization_round_trips` tests for
      `crate::common::is_true` or simple `*val == DEFAULT_*` predicates; only
      require an extra `assert_serialization_round_trips` test when a custom
      `skip_serializing_if` predicate has non-trivial logic beyond a direct
      equality check.
    - Reject change-detector tests (derived `serde`/`Default` tests, tests of
      Rust/`serde` type guarantees such as `NonZeroU*` rejecting `0` or
      `deny_unknown_fields` rejecting unknown keys, per-field partial-struct
      omission tests, DRY local test helpers, and bundled multi-scenario tests).
    - **Never recommend adding change-detector tests** -- do not ask authors to
      test that `NonZeroU*` rejects `0`, that `deny_unknown_fields` rejects
      unknown keys, that `#[serde(default)]` fills omitted fields, or that a
      specific partial struct omits named sibling fields.
    - Require targeted, commented tests for custom serde/parsers, complex enum
      wire shapes, custom schema logic, and `WalkPaths` on path-bearing types.

Do not edit files or run builds, tests, or network commands during review. When
reporting a finding, cite the matching section anchor in
`//src/lib/assembly/config_schema/README.md#<anchor>` (for example,
`#skip-serializing-if`, `#use-sparingly`, `#walk-paths`, or
`#when-not-to-test`).

## Severity calibration

- **Blocking:**
  - `#[serde(default = "fn")]` paired with `#[derive(Default)]`, or
    `crate::common::is_default` used on a non-type-standard default field.
  - Missing `#[serde(skip_serializing_if = ...)]` on a newly added defaulted,
    optional, or collection field, or `Default` added on a struct with required
    fields.
  - Missing `#[walk_paths]` / `WalkPaths` (or missing `PackageManifest` custom
    walker) on path-bearing fields, or missing `#[serde(deny_unknown_fields)]`.
  - Uncoordinated breaking removals, renames, or default flips that break
    out-of-tree or prebuilt product configs, or product/vendor-specific flags
    added to `PlatformSettings`.
  - `#[serde(untagged)]` used outside a documented, `TODO`-tracked temporary
    soft-transition helper (especially container-level `untagged` on an enum
    with a unit `Disabled` variant), or `#[serde(flatten)]` on an enum.
  - Change-detector or Rust/`serde`-guarantee tests, or a missing per-type
    `test_default_serialization*` test on a newly added `Default` config struct.
- **Suggestion:**
  - Doc-comment phrasing, 80-column comment wrapping, rustdoc bracket link
    cleanup, naming polish, or consolidating sibling fields into stronger types
    when not causing an active bug.
