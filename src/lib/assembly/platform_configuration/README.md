# Assembly platform configuration rubric and best practices

This crate translates declarative assembly inputs (`PlatformSettings`,
`ProductSettings`, `BoardConfig`, `PlatformArtifacts`, and
`DeveloperOnlyOptions`) into a generic `CompletedConfiguration` (Assembly Input
Bundles, configuration capabilities, domain configs, BootFS files, kernel
command-line arguments, and compiled packages) consumed by
`image_assembly_config_builder`.

**Follow this rubric whenever adding, modifying, refactoring, or testing
subsystems in `//src/lib/assembly/platform_configuration`.**

## Crate role and architectural invariants {#crate-role}

### Sole home for subsystem logic {#sole-home}

`platform_configuration` turns subsystem-specific schema flags into generic
assembly outputs. Do **not** put subsystem branching in `config_schema`,
`image_assembly_config_builder`, or GN/Bazel build graphs.

### Assembly is a compiler and linker {#compiler-linker}

Do not mutate or repackage prebuilt packages/manifests when configuration
capabilities or Component Framework configuration can express the behavior --
preserving package merkle provenance and build caching.

### Document non-obvious rationales in code comments {#document-why-in-code}

Put non-obvious **why** rationales directly in code comments (not only in
commit messages), e.g., memory-saving bootfs-vs-base splits.

### Build files {#build-files}

Edit `BUILD.bazel` and run `fx bazel2gn` to sync `BUILD.gn`.

## Subsystem structure and ownership {#subsystem-structure}

### One private module per top-level subsystem {#one-module-per-subsystem}

Create one private module per top-level subsystem (`src/subsystems/<name>.rs`),
typically corresponding 1:1 with a top-level `PlatformSettings` /
`ProductSettings` area (e.g., `foo.rs`, not `foo_subfeature.rs`).
Wildcard-import `use crate::subsystems::prelude::*;`.

### Keep src/subsystems.rs logic-free {#logic-free-subsystems-rs}

`configure_subsystems` only dispatches to each subsystem's
`DefineSubsystemConfiguration::define_configuration`. Never put conditionals or
`board_config` checks in `subsystems.rs`.

### Passing configuration structs to subsystems {#passing-configs}

#### Multiple configs as a tuple {#tuple-configs}

Pass multiple config structs as a **tuple** and destructure immediately:

```rust
// In src/subsystems.rs:
my_subsystem::MySubsystem::define_configuration(
    &context_base.for_subsystem("my_subsystem"),
    &(&platform.my_subsystem, &platform.other_subsystem),
    builder,
)
.context("Configuring the 'my_subsystem' subsystem")?;

// In src/subsystems/my_subsystem.rs:
impl DefineSubsystemConfiguration<(&MySubsystemConfig, &OtherSubsystemConfig)>
    for MySubsystem
{
    fn define_configuration(
        context: &ConfigurationContext<'_>,
        configs: &(&MySubsystemConfig, &OtherSubsystemConfig),
        builder: &mut dyn ConfigurationBuilder,
    ) -> anyhow::Result<()> {
        let (my_config, other_config) = *configs;
        // ...
    }
}
```

#### Private reference struct for 4+ config inputs {#many-config-inputs}

When a subsystem requires many (4+) config structs, a small `pub(crate)` struct
of references is fine; do not wrap a single config struct:

```rust
pub(crate) struct MySubsystemInputs<'a> {
    pub policy: &'a PolicyConfig,
    pub feature_a: &'a FeatureAConfig,
    pub feature_b: &'a FeatureBConfig,
    pub feature_c: &'a FeatureCConfig,
}

impl DefineSubsystemConfiguration<MySubsystemInputs<'_>> for MySubsystem {
    fn define_configuration(
        context: &ConfigurationContext<'_>,
        inputs: &MySubsystemInputs<'_>,
        builder: &mut dyn ConfigurationBuilder,
    ) -> anyhow::Result<()> {
        // ...
    }
}
```

#### Unit config when only ConfigurationContext is needed {#unit-config}

If a subsystem only needs fields from `ConfigurationContext` (such as
`BoardFeature`, `FeatureSetLevel`, or `BuildType`) and has no config fields of
its own, implement `DefineSubsystemConfiguration<()>` and pass `&()` to
`define_configuration` rather than defining an empty config type in
`config_schema`:

```rust
// In src/subsystems.rs:
my_hardware::MyHardwareSubsystem::define_configuration(
    &context_base.for_subsystem("my_hardware"),
    &(),
    builder,
)
.context("Configuring the 'my_hardware' subsystem")?;

// In src/subsystems/my_hardware.rs:
impl DefineSubsystemConfiguration<()> for MyHardwareSubsystem {
    fn define_configuration(
        context: &ConfigurationContext<'_>,
        _: &(),
        builder: &mut dyn ConfigurationBuilder,
    ) -> anyhow::Result<()> {
        if context.board_config.provides_feature(BoardFeature::MyHardware) {
            // ...
        }
        Ok(())
    }
}
```

#### Destructure config tuples and enum variants immediately {#destructure-configs}

Destructure config tuples (`let (my_config, other_config) = *configs;`) and enum
variants (`let MyModeConfig::Enabled { flag_a, flag_b } = config`) immediately
at the top of `define_configuration`.

### Write-only ConfigurationBuilder and no cross-subsystem calls {#no-cross-subsystem-calls}

`ConfigurationBuilder` is intentionally write-only so subsystems cannot
introspect each other's outputs or acquire ordering dependencies. Never call one
subsystem module from another.

### Single-owner compiled_package() {#single-owner-compiled-package}

Never allow multiple subsystems to write to the same compiled package. When a
compiled package collects shards from multiple areas, give **one** dedicated
subsystem ownership (taking a tuple such as `(&platform.feature_a,
&platform.feature_b)` and writing all shards for that compiled package).

### Cross-subsystem dependencies (validate in dependent, include in owner) {#cross-subsystem-dependencies}

When subsystem A relies on a feature or AIB owned by subsystem B, subsystem A
validates the prerequisite config for clear errors and trusts subsystem B to add
the owning AIB. Never duplicate `builder.platform_bundle(...)` across
subsystems.

### Domain ownership {#domain-ownership}

Keep configuration in the subsystem that owns the domain rather than scattering
it into consuming subsystems. Examples:

- Kernel settings belong in the kernel subsystem (routed to consumers via
  capabilities), not in a consuming subsystem.
- Developer/debug tools belong in the development-support subsystem, not
  scattered across functional subsystems.
- Consolidated cross-cutting diagnostics artifacts belong in the diagnostics
  subsystem.

## Platform vs. product vs. board boundaries {#boundaries}

**Product = "what to do", Board = "what hardware is available", Assembly
mediates.**

### Never branch on board or product names {#no-board-or-product-names}

Never branch on board names or product names (and never infer `BuildType` from
product names). Query hardware capabilities via the typed `BoardFeature` enum:
`context.board_config.provides_feature(BoardFeature::...)`.

Scope new `BoardFeature` names clearly to their subsystem (e.g.,
`fuchsia::my_subsystem_feature` -- no `has_`/`is_` prefix), and add the feature
to applicable boards *before* gating on it.

### Never hardcode product-, vendor-, or board-specific data {#no-hardcoded-product-data}

Do not put vendor/product TAs, client names, product protocols, vendor config
capabilities, single-product tuning defaults, or test-only base drivers into
platform subsystems or `.core_shard.cml` files. Keep platform shards generic and
product-config-driven. Configuration for out-of-tree product or vendor HALs
belongs in product-side config capabilities or Product Input Bundle (PIB)
selection, not `fuchsia.git` platform assembly.

### Single owner per toggle {#single-owner-per-toggle}

Avoid requiring both a board knob and a product knob to agree, and avoid letting
products override board values (prefer per-build-type board parameters selected
by assembly). Where platform-overrides-board is an explicit contract, merge
clearly with `.or()`.

### Developer overrides {#developer-overrides}

`context.developer_only_options` is strictly for local development workflows;
never rely on it in CQ or checked-in product configurations. Prefer developer
overrides over GN args for any local intra-subsystem configuration that does not
require recompiling the subsystem's files.

## Choosing configuration mechanisms {#configuration-mechanisms}

### Build-time enablement: Assembly Input Bundles (AIBs) {#aibs}

Prefer build-time exclusion via AIBs (defined in `//bundles/assembly/BUILD.bazel`
and registered in `//bundles/assembly/platform_aibs.bzl`; see
`//build/assembly/skills/update-assembly-bundles/SKILL.md`) over shipping
disabled runtime code.

#### Use auto_include_in and allowed_in {#aib-auto-include-and-allowed-in}

- **Use `auto_include_in`** on the AIB definition whenever an AIB is
  unconditionally included for a set of `(feature_set_level, build_type)`
  combinations. `auto_include_in` and manual `builder.platform_bundle(...)` are
  mutually exclusive (enforced by `ConfigurationBuilderImpl`).
- **Use `allowed_in`** on the AIB definition to enforce which
  `(feature_set_level, build_type)` combinations may include the AIB.

#### AIB granularity {#aib-granularity}

- Never duplicate a package across two AIBs just to vary a shard; split into a
  base AIB (package + shared offers) and tiny variant shard AIBs.
- Do not split AIBs that are always included together, and do not add
  speculative AIBs without a config knob that selects between them.

#### AIB naming {#aib-naming}

Name AIBs in `snake_case` by semantic contents (not build types, slots, or team
slang). **Never** construct AIB names dynamically from product-supplied strings
(for example, do **not** write `format!("my_bundle_{}", config.name)`). Instead,
match an enum in `config_schema` and map each variant to a literal AIB name.

#### Do not configure absent components {#no-absent-component-config}

Co-locate a component's configuration inside the same conditional block that
adds its AIB.

#### Static platform files {#static-platform-files}

Bundle platform-owned default config/template files in
`//bundles/assembly:resources` (`assembly_resources_directory`, read via
`context.get_resource(...)`) rather than hardcoding source paths or writing
constant files from Rust.

#### Deleting AIBs {#deleting-aibs}

When deleting an AIB, clean up `//bundles/assembly/BUILD.bazel`,
`//bundles/assembly/platform_aibs.bzl`, and
`//bundles/assembly/bazel_inputs/...`.

### Runtime configuration (in order of preference) {#runtime-configuration}

#### Configuration capabilities (preferred default) {#config-capabilities}

Use `builder.set_config_capability`:

- Avoids repackaging components (preserving merkle provenance and build
  caching).
- Route `Config::new_void()` instead of empty string `""` when an optional value
  is unset.
- Always route every capability used by an included component (when migrating
  from structured config with manifest defaults, mark capabilities `optional` in
  `.cml` if assembly does not supply them on every product/test).
- Delete a config capability once its value becomes constant across all
  products.

#### Domain configs (complex configs and file directories) {#domain-configs}

Use `builder.add_domain_config` for directories of raw config files or
structured configs with nested lists/custom schemas -- **not** for simple scalar
flags.

#### Kernel arguments (kernel features only) {#kernel-args}

Use `builder.kernel_arg(KernelArg::...)` strictly for kernel features. Never
emit a kernel argument whose value equals the kernel's default (Scrutiny goldens
track subsystem-emitted `KernelArg`s directly).

#### Compiled packages and generated CML {#compiled-packages}

Use `builder.compiled_package`:

- Keep generated CML minimal: build only the dynamic merge (e.g., merging a list
  of services into one dictionary) using typed `cml` crate primitives, and keep
  static routing in pre-built AIB `.cml` shards.
- Always include a **comment sketching out the generated CML** directly above
  the generation code:

  ```rust
  // Generates a shard routing each configured service into the dictionary:
  // {
  //     capabilities: [
  //         { dictionary: "my-services" },
  //     ],
  //     offer: [
  //         {
  //             service: [ "fuchsia.example.MyService" ],
  //             from: "#my-provider",
  //             to: "self/my-services",
  //         },
  //     ],
  // }
  let cml = cml::Document { /* ... */ };
  ```
- Back any mechanism that dynamically routes arbitrary services into a
  product-provided component with a Scrutiny check and security-reviewed
  allowlist.

#### Legacy mechanisms (avoid for new features) {#legacy-mechanisms}

- Packaged structured config (`PackageConfigBuilder::component()`) is
  `#[cfg(test)]`-only -- do not add new uses.
- `config_data` counts as a base package (incompatible with bootfs-only /
  `no_image` products) and is discouraged for new features. When maintaining
  existing `config_data`, address packages by **package name** (e.g.,
  `.package("my_component")`), never by AIB name.

### Generating JSON and reading artifacts {#generating-json}

- **Never hand-craft JSON or CML strings.** Build JSON from `Serialize` structs
  (preferred so typos fail at compile time) or `serde_json::json!`, and build
  CML with `cml` crate types.
- **Always pretty-print generated JSON** (`serde_json::to_writer_pretty` /
  `to_string_pretty`) so engineers can inspect artifacts directly.
- **Use `AssemblyContainer` APIs** (e.g., `AssemblyInputBundle::from_dir`)
  rather than manual manifest parsing.

## FeatureSetLevel, BuildType, validation, and error handling {#validation-and-gating}

### Explicit gating across all levels and build types {#gating}

#### Gate by both FeatureSetLevel and BuildType {#gate-level-and-build-type}

Never add packages, AIBs, or resources unconditionally across all
configurations. Remember that a single product bundle may contain assemblies in
multiple slots (e.g., `Standard`/`Eng` main alongside `Utility`/`UserDebug`
recovery), and `/core` only exists in `Utility` and `Standard` (base packages
require `Utility` or `Standard`).

#### Match FeatureSetLevel exhaustively {#exhaustive-feature-set-level}

Match `FeatureSetLevel` exhaustively (`Embeddable`, `Bootstrap`, `Utility`,
`Standard`) -- avoid `_` wildcards so adding a new level forces a
compiler-checked audit of every subsystem.

#### Protect BuildType::User and keep BuildType::Eng intentional {#protect-user-and-eng}

- Never blanket-enable new, experimental, or test-fake components on all `Eng`
  products; gate behind opt-in config flags.
- Isolate test mocks/fakes in `Eng`-only AIBs with **distinct package names** so
  Scrutiny goldens catch any accidental leakage into `User`/`UserDebug`.
- Keep conditional Rust `BuildType` inclusion branches (`if`/`match`) aligned
  with the AIB's `allowed_in`, and watch guard ordering relative to early
  returns (`if !config.enabled { return Ok(()); }`).

### Declarative allowed_in vs. runtime bail and ensure {#allowed-in}

#### Prefer AIB allowed_in over redundant context.ensure_* {#prefer-allowed-in}

When an AIB's `allowed_in` metadata in `//bundles/assembly/BUILD.bazel` already
enforces the build-type and feature-set-level restriction, **omit**
`context.ensure_build_type(...)` / `context.ensure_feature_set_level(...)` in
Rust. Declarative `allowed_in` catches invalid usage earlier in the build.

#### Fail fast on non-AIB validation errors {#fail-fast-validation}

When AIB `allowed_in` cannot catch a configuration error, validate it in Rust
and return an actionable `anyhow::bail!` or `ensure!` error. Examples include
incompatible product options, invalid values (such as empty strings `Some("")`
or malformed URLs), build-type restrictions on config capabilities or kernel
args, and conflicting board input bundle singletons (e.g., multiple BIBs setting
the same singleton field).

#### Never silently ignore invalid product configuration {#no-silent-ignore}

Do not silently ignore or drop invalid product configuration; return an
actionable error so misconfigurations fail at assembly time.

#### Never panic on invalid inputs {#no-panics-on-inputs}

Never use `assert!()` or `.unwrap()` in production subsystem code -- return
`Result` (or `.expect("reason")` only when truly infallible and documented).

#### Guard security invariants independently {#independent-security-checks}

Never rely on an unrelated or temporary `ensure!` to guard a security invariant;
write an independent check.

#### Board-feature exception for eng-only hardware {#board-feature-exception}

Boards can declare `eng`-only hardware capabilities (e.g., a serial port) so a
single board definition can be shared across `eng`, `userdebug`, and `user`
products. Enable support for that hardware (and its `eng`-only AIB) only on
`BuildType::Eng` builds, and silently omit it on `user` and `userdebug` builds
rather than returning an error or printing warnings.

#### Error context {#error-context}

Use `.with_context(|| format!(...))` with the failing file path, package name,
or field name; give separate `ensure!` checks distinct messages.

#### Single source of truth for defaults {#single-source-of-defaults}

Define default values once in assembly (never duplicated across `.cml`
manifests, test configs, and Rust). Use `DefaultByBuildType` /
`OptionDefaultByBuildTypeExt` when an `Option<T>` defaults differently per
`BuildType`.

## Code readability, auditability, and idiomatic Rust {#readability}

Optimize for **top-down linear auditability** ("less magic, more explicitness").
Clear, auditable logic beats clever abstractions -- and even overrides Clippy
suggestions when the explicit form is easier to audit.

### Inline single-caller helpers and trivial locals {#inline-single-caller-helpers}

Do not extract a helper function with only one non-test caller (especially not
just to unit-test it), and inline trivial single-use intermediate variables.
When a helper *is* justified, place it **below `define_configuration`** so the
file reads top-to-bottom.

### Prefer one match per policy value or a typed struct over tuple returns {#no-tuple-policy-returns}

When selecting policies across inputs (such as `(context.build_type,
config.mode)`), prefer one `match` per policy value rather than returning a
tuple. If a single `match` is preferred because several values vary together,
return a named struct whose fields disambiguate each value. Never return an
unlabeled tuple such as `(bool, bool, bool)` -- positional booleans are fragile
and easy to swap silently.

Do (one `match` per policy value, or a named struct):

```rust
struct PolicySettings {
    enable_redaction: bool,
    enable_hourly_snapshots: bool,
    limit_inspect_data: bool,
}

let policy = match context.build_type {
    BuildType::User => PolicySettings {
        enable_redaction: true,
        enable_hourly_snapshots: false,
        limit_inspect_data: true,
    },
    BuildType::UserDebug => PolicySettings {
        enable_redaction: false,
        enable_hourly_snapshots: true,
        limit_inspect_data: false,
    },
    BuildType::Eng => PolicySettings {
        enable_redaction: false,
        enable_hourly_snapshots: false,
        limit_inspect_data: false,
    },
};
```

Don't (unlabeled tuple return):

```rust
// Fragile: swapping two booleans in any arm compiles silently.
let (enable_redaction, enable_hourly_snapshots, limit_inspect_data) = match context.build_type {
    BuildType::User => (true, false, true),
    BuildType::UserDebug => (false, true, false),
    BuildType::Eng => (false, false, false),
};
```

### Preferred Rust idioms {#preferred-idioms}

- Use `Option` combinators such as `.or()` for optional fallback/precedence
  (e.g., `platform.foo.or(board.foo)`) instead of verbose imperative branching.
- Collect optional items with `[opt_a, opt_b].into_iter().flatten().collect()`
  instead of `let mut v = vec![]; if ... { v.push(...); }`.
- Use `const` struct lookup tables for enum-dependent parameter sets.
- Use `BTreeMap` + `.entry()` (or
  `assembly_util::InsertUniqueExt::try_insert_unique` /
  `NamedMap::try_insert_unique`) for deterministic ordering instead of
  `Vec::find` or custom `PartialOrd` `BTreeSet`.
- Extract complex boolean predicates into named variables (`let needs_feature =
  ...;`), use `==`/`!=` for single-variant checks, and use positive `matches!()`
  for multi-variant checks (avoid `!matches!()`).

### Avoid unnecessary machinery {#avoid-unnecessary-machinery}

Do not use `Vec::with_capacity` on small lists, `LazyLock` where simple
construction suffices, unnecessary nested `{ ... }` scopes, double-parsing the
same URL/input, or dead code.

### TODO format {#todo-format}

Always use `TODO(https://fxbug.dev/<id>): ...`.

## Safe soft transitions for OOT products and boards {#transitions-and-hygiene}

Changes to schema fields, defaults, or `BoardFeature`s must be soft-transitioned
when consumed by out-of-tree (OOT) products or boards, if the new fields will
trigger a change in behavior for those products that needs to be accounted for.
The process to follow is:

### Canonical 5-step soft transition {#soft-transitions}

1. Add the new configuration fields.
2. Set both old and new fields in in-tree and OOT product/board configs.
3. Switch `platform_configuration` to read the new fields.
4. Stop setting the old fields in in-tree and OOT product/board configs.
5. Remove the old fields (after the ~1-week OOT grace period).

### Never flip a default while removing skip_serializing_if {#safe-default-flips}

Never flip a default in the same rollout window as removing `skip_serializing_if`:
prebuilt/OOT `product_configuration.json` artifacts omitted the old default and
will silently flip behavior.

### Retain deprecated BoardFeatures until OOT boards roll {#deprecated-board-features}

Do not immediately delete deprecated `BoardFeature`s from assembly code; retain
them with a removal `TODO(https://fxbug.dev/<id>)` until out-of-tree (OOT) board
configs stop referencing them and roll.

### Make risky OOT rollouts opt-in {#atomic-opt-in-migrations}

Make risky behavior changes opt-in (`default = false`) rather than opt-out while
OOT products migrate.

## Security review {#security-review}

Adding packages, capabilities, or components to `user` or `userdebug` AIBs
requires Security review.

## Testing rubric {#testing}

Do **not** pad subsystems with boilerplate unit tests. Every unit test must
guard a genuinely non-trivial invariant, error path, or transformation.

### When not to write unit tests {#when-not-to-test}

#### No change-detector tests {#no-change-detector-tests}

Do **not** write tests that mirror a simple `match` statement, `if` branch, or
1:1 flag-to-bundle / config-capability wiring. Replicating trivial logic creates
churn and wastes developer, agent, and CQ resources.

#### No deserialization tests here {#no-deserialization-tests}

JSON/schema deserialization belongs in `//src/lib/assembly/config_schema`, never
`platform_configuration`.

#### No runtime tests for compile-time or build-time invariants {#no-compile-time-invariant-tests}

When Rust types (`NonZeroU*`, distinct destination enums, `Serialize` structs)
or AIB `allowed_in` make an invalid state impossible, do not write redundant
runtime tests.

#### No single-caller helpers extracted for testing {#no-test-only-helpers}

Do not extract a single-caller production helper just to unit-test it. Inline
the code and test only if the subsystem behavior itself has non-trivial logic.

#### Delete obsolete tests and tag temporary ones {#delete-obsolete-tests}

Delete failure tests once the underlying failure mode is eliminated; attach the
same removal `TODO` to tests covering deprecated fallback paths.

#### Keep test scaffolding out of production images {#no-test-scaffolding-in-prod}

Never add test-rig detection flags, test-only drivers, or mocks to `minimal` or
`user`/`userdebug` builds; make integration tests hermetic.

### When to write unit tests {#when-to-test}

1. **Key invariants in multi-factor logic and precedence:** Test the key
   invariants of non-trivial precedence or multi-factor gating (for example,
   precedence between product/platform override, board default, and fallback
   default, or verifying that an omitted optional sub-arg preserves kernel
   defaults) -- do **not** write an exhaustive change-detector covering every
   cell of a `BuildType` x `FeatureSetLevel` x `BoardFeature` matrix.

   ```rust
   #[test]
   fn product_override_takes_precedence_over_board_and_default() {
       // Verifies precedence order: product/platform override > board default > fallback default.
       let context = ConfigurationContext {
           board_config: &BoardConfig {
               my_feature_size_mib: Some(64),
               ..Default::default()
           },
           ..ConfigurationContext::default_for_tests()
       };
       let config = MySubsystemConfig {
           size_mib: Some(128),
           ..Default::default()
       };
       let mut builder = ConfigurationBuilderImpl::default();
       MySubsystem::define_configuration(&context, &config, &mut builder).unwrap();
       assert_eq!(
           builder.build().configuration_capabilities.get("fuchsia.my_feature.SizeMib"),
           Some(&Config::new(ConfigValueType::Uint32, 128u32.into())),
       );
   }
   ```
2. **Incompatible-option validation & `bail!`/`ensure!` error paths:** E.g.,
   mutually exclusive options, invalid cross-field combinations (such as setting
   a dependent sub-option without its required parent option), invalid/duplicate
   CML capability names, or conflicting BIB singletons.
3. **Non-trivial data/string transformations and CML generation edge cases:**
   Test genuine edge cases in string stripping/formatting, `.cm` path vs.
   component-name collision checks, or key behavioral invariants of generated
   CML shards (e.g., `eng` vs. `userdebug` differences) -- without turning the
   test into a brittle change-detector.

### How to write unit tests {#how-to-test}

#### Tests MUST be DAMP, not DRY {#damp-not-dry}

Do **not** write local per-file test helper functions that hide config
construction, builder setup, or assertions. Build `ConfigurationContext`, configs
(using `..Default::default()`), and `ConfigurationBuilderImpl::default()` inline
in each test so every test is self-contained and auditable on its own.

#### One scenario per test function {#one-scenario-per-test}

Never bundle multiple logical cases into a single `#[test]`. When the same
invariant applies identically across multiple enum values (such as
`FeatureSetLevel`), parameterize the test with `#[test_case(...)]` from
`test_case::test_case` (`//third_party/rust_crates/vendor:test-case`, added to
`platform_configuration_test` deps in `BUILD.bazel` if not yet present) so each
case runs and reports independently. However, do **not** parameterize if the
result becomes harder to read (for example, requiring conditional assertions or
branching inside the test body) -- in that case, write separate verbose
`#[test]` functions so each test is easy to read and audit on its own:

```rust
use test_case::test_case;

#[test_case(FeatureSetLevel::Utility)]
#[test_case(FeatureSetLevel::Standard)]
fn my_invariant_holds_for_feature_set_level(level: FeatureSetLevel) {
    let context = ConfigurationContext {
        feature_set_level: &level,
        ..ConfigurationContext::default_for_tests()
    };
    // ...
}
```

#### Comment WHY each test exists {#comment-why}

Explain **why the test is important and needs to exist** (the invariant,
precedence rule, or regression it guards) -- not a play-by-play of its lines.

#### Inline test data {#inline-test-data}

Keep test inputs inline in Rust rather than reading cross-tree JSON fixtures;
use `LINT.IfChange`/`LINT.ThenChange` if string formats must stay synced with
another component.

#### Test placement {#test-placement}

Put single-subsystem tests in `src/subsystems/<name>.rs`; put tests exercising
top-level `define_configuration` in `src/subsystems.rs`.

### Running tests and runtime verification {#verification-beyond-unit-tests}

Run crate unit tests with:

```sh
fx test //src/lib/assembly/platform_configuration:platform_configuration_test
```

When changing capability routing or CML generation, verify runtime routing via
Scrutiny goldens and `ffx component explore` / `ffx log`.

## Pre-submission checklist {#checklist}

- [ ] Logic lives in the single owning `src/subsystems/<name>.rs` (nothing in
      `subsystems.rs`, no cross-subsystem calls, single-owner
      `compiled_package()`), with multiple configs passed via tuple?
- [ ] Clean Platform / Product / Board boundaries (no board/product name checks,
      typed `BoardFeature`, no product/vendor specifics in `fuchsia.git`)?
- [ ] Preferred mechanisms used (AIBs with `auto_include_in`/`allowed_in`,
      config capabilities with `Config::new_void()`, domain configs only for
      complex files, `cml` crate + sketch comment for generated CML, no new
      `config_data`/structured config)?
- [ ] Gated explicitly by BOTH `FeatureSetLevel` (exhaustive `match`) and
      `BuildType`, matching AIB `allowed_in`, with no `Eng` leaks into `User`?
- [ ] Redundant `context.ensure_*` omitted when AIB `allowed_in` covers it;
      non-AIB invalid product configs fail fast via `bail!`/`ensure!` (never
      `assert!`/`.unwrap()`); board `eng`-only hardware enabled only on `eng`
      and silently omitted on `user`/`userdebug`?
- [ ] Readable top-down: single-caller helpers inlined, justified helpers below
      `define_configuration`, one `match` per policy or typed struct (never
      unlabeled `(bool, bool, bool)` tuples), `.or()` / `.flatten()` /
      `BTreeMap` idioms, *why* comments included?
- [ ] OOT soft-transition and Security review impacts accounted for?
- [ ] No change-detector tests, no DRY local test helpers, one case per
      `#[test]` (or `#[test_case(...)]` parameterization), *why* comments on
      every added test, and tests placed in the right module?
- [ ] `BUILD.bazel` / `fx bazel2gn` updated (if adding files) and
      `fx format-code` + `fx test //src/lib/assembly/platform_configuration:platform_configuration_test`
      pass?
