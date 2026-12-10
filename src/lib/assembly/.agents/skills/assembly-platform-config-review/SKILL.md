---
name: assembly-platform-config-review
description: >
  Reviews Fuchsia Product Assembly platform_configuration changes for
  subsystem ownership, platform/product/board boundaries, AIB and config
  capability choices, BuildType and FeatureSetLevel gating, readability, and
  test quality. Use when reviewing Rust changes under
  src/lib/assembly/platform_configuration/. Do NOT use as a standalone review
  orchestrator (use /review instead) or for changes outside
  platform_configuration.
---

# Assembly platform configuration review

You are reviewing changes to `//src/lib/assembly/platform_configuration`, which
translates declarative assembly inputs into `CompletedConfiguration` outputs for
Fuchsia Software Assembly.

## Sources of truth

Read the authoritative crate rubric before reviewing:

- [`//src/lib/assembly/platform_configuration/README.md`](../../../platform_configuration/README.md):
  Complete rubric covering subsystem ownership, platform/product/board
  boundaries, AIB and runtime configuration mechanisms, `FeatureSetLevel` and
  `BuildType` gating, error handling, top-down auditability, safe transitions,
  and testing rules.

## Review process

1.  Read the rubric in `//src/lib/assembly/platform_configuration/README.md` and
    inspect the diff in context of the subsystem module and `src/subsystems.rs`.
2.  Verify subsystem structure and boundaries:
    - `src/subsystems.rs` remains dispatch-only (pass multiple configs as tuples
      or small structs; no conditionals or board checks).
    - Single-owner `compiled_package()`, no cross-subsystem module calls, and
      validate-in-dependent / include-in-owner discipline for shared AIBs.
    - No branching on board or product names (use `BoardFeature`), and no
      product- or vendor-specific data hardcoded in `fuchsia.git` subsystems or
      `.core_shard.cml` files.
3.  Verify mechanism choice and gating:
    - Prefer AIBs with `auto_include_in` / `allowed_in`, config capabilities
      (with `Config::new_void()` for unset optionals), domain configs only for
      complex file directories, `KernelArg` omitting kernel defaults, and
      minimal `cml`-crate shard generation with a CML sketch comment.
    - Explicit gating across BOTH `FeatureSetLevel` (exhaustive `match`, no `_`
      wildcard) and `BuildType`, keeping `BuildType::User` secure and checking
      guard order relative to early returns.
    - Omit redundant `context.ensure_*` when AIB `allowed_in` already enforces
      the restriction; fail fast via `bail!`/`ensure!` on invalid non-AIB
      product configs (never `assert!`/`.unwrap()`); silently omit `eng`-only
      board features on `user`/`userdebug`.
4.  Verify top-down auditability and idiomatic Rust (inline single-caller
    helpers, place justified helpers below `define_configuration`, avoid
    unlabeled tuple policy returns like `(bool, bool, bool)`, use `.or()` /
    `.flatten()` / `BTreeMap` idioms, avoid hand-crafted JSON/CML strings, and
    include *why* comments).
5.  Audit unit tests strictly against the Testing Rubric: reject change-detector
    tests mirroring simple `match`/`if` passthroughs, deserialization tests that
    belong in `config_schema`, DRY local test helper functions, single-caller
    production helpers extracted solely for tests, and bundled multi-scenario
    `#[test]` functions. Require DAMP, separate, *why*-commented tests for
    complex precedence, incompatible-option errors, and non-trivial string or
    CML transformations.

Do not edit files or run builds, tests, or network commands during review. When
reporting a finding, cite the matching section anchor in
`//src/lib/assembly/platform_configuration/README.md#<anchor>` (for example,
`#boundaries`, `#allowed-in`, `#readability`, or `#when-not-to-test`).

## Severity calibration

- **Blocking:**
  - **Branching on board or product names:** Do not match on board or product
    name strings in platform assembly; query typed `BoardFeature` flags instead.
    Name checks couple platform behavior to specific board/product strings,
    breaking new or out-of-tree boards that share the same hardware capabilities
    and preventing board reuse across products.
  - **Hardcoding product- or vendor-specific details in `fuchsia.git`:** Do not
    embed product/vendor identifiers, protocols, or TAs in platform code or
    `.core_shard.cml` files. Platform shards must stay generic and driven by
    product configuration or Product Input Bundles (PIBs) so private or
    single-product details do not leak into the open-source platform.
  - Missing `FeatureSetLevel` or `BuildType` gating that leaks packages, AIBs,
    or `eng`-only capabilities into `User`/`UserDebug`, `Bootstrap`, or
    `Embeddable` images, or guard checks bypassed by an early return.
  - Bailing on an `eng`-only board feature in `user`/`userdebug` (breaking board
    reuse), silently ignoring invalid non-AIB product config, or using
    `assert!()`/`.unwrap()` on user inputs.
  - Multiple subsystems writing to the same `compiled_package()`, subsystem
    logic added to `src/subsystems.rs`, hand-crafted JSON/CML strings, or
    flipping defaults in the same rollout window as removing
    `skip_serializing_if`.
  - Change-detector unit tests, DRY local test helpers, bundled multi-case
    `#[test]` functions, or deserialization tests placed in
    `platform_configuration`.
- **Suggestion:**
  - Removing redundant `context.ensure_*` already covered by AIB `allowed_in`,
    inlining single-caller helpers, placing helpers below
    `define_configuration`, Rust idiom cleanups (`.or()`, `.flatten()`,
    `BTreeMap`), or adding *why* / CML sketch comments.
