# Assembly config schema rubric and best practices

This crate defines the **public API contract** for Fuchsia Software Assembly
configuration (`ProductConfig`, `PlatformSettings`, `ProductSettings`,
`BoardConfig`, `BoardInputBundle`, and `DeveloperOverrides`). Every public type,
field, and `///` doc-comment is user-facing API and is published to
`https://fuchsia.dev/reference/assembly/` via `//tools/assemblydoc`
(`JsonSchema`).

**Follow this rubric whenever adding, modifying, deprecating, or testing types
in `//src/lib/assembly/config_schema`.**

## Crate role and scope {#crate-role}

- **Keep `config_schema` purely declarative.** This crate holds schema structs,
  enums, serde/schemars/`WalkPaths` annotations, and doc-comments -- **not**
  assembly orchestration or business logic (which belongs in
  `//src/lib/assembly/platform_configuration`).
  - *Narrow exception:* Tiny, pure query/conversion helpers directly on a schema
    type (such as an `is_enabled(&self) -> bool` query or an
    `into_config_value(self) -> u32` conversion method) are acceptable when they
    eliminate duplicated query logic across multiple subsystems or translate an
    enum to a primitive.
- **Avoid duplicating schema structs across crates.** Fix circular dependencies
  by having domain crates depend on `config_schema`, not vice versa.
- **Build files:** Edit `BUILD.bazel` and run `fx bazel2gn` to sync `BUILD.gn`.
  Keep the `config_schema_test` target in `BUILD.gn` in sync with `BUILD.bazel`
  (see `LINT.IfChange(config_schema)`).

## Before adding a field: necessity and placement {#before-adding-a-field}

### Keep the schema minimal {#minimal-schema}

Keep the schema surface as small as reasonably possible. Before adding a new
configuration knob, exhaust these alternatives:

1. **Pick one platform default:** Can assembly choose a single good value for
   all products and boards? Do not expose low-level tuning knobs that product
   owners cannot meaningfully reason about.
2. **Derive from `FeatureSetLevel` or `BuildType`:** E.g., automatically place
   artifacts in `bootfs` on `Bootstrap` and `base` on `Standard`.
3. **Detect dynamically at runtime:** Prefer runtime hardware or state detection
   over static per-product flags (especially for test rigs or hardware quirks).
4. **Verify there is a real consumer:** Confirm an in-tree or companion
   out-of-tree (OOT) product/board will actually set the field.
5. **Tie inclusion and enablement into ONE flag:** Never require users to set
   one flag to include a component in the product bundle and a second flag to
   turn it on. Assembly should include a component if and only if it is used.
6. **Never use GN compile-time flags for platform features:** Compile-time GN
   flags cannot be used by OOT products. Pass variants into assembly and select
   via `config_schema`.

### Placement boundaries {#placement-boundaries}

| Config Location | What Belongs Here | What Does NOT Belong Here |
| --- | --- | --- |
| `PlatformSettings` (`src/platform_settings/*.rs`) | Generic platform software policy ("what to do") applicable to multiple products. | Product-specific, vendor-specific, or out-of-tree HAL knobs; hardware declarations. |
| `PlatformSettings.development_support` | Developer tools (`tools.*`) and instrumentation (`heapdump`, etc.). | Scattering dev/debug tool toggles into functional subsystems like `media` or `driver_framework`. |
| `ProductSettings` (`src/product_settings.rs`) | Product-provided packages, base drivers, session, build info, TEE clients, Starnix containers. | Platform subsystem toggles. |
| `BoardConfig` (`src/board_config.rs`) & `provided_features` | **Hardware existence declarations only** ("what hardware is available"), plus hardware-coupled settings in thematic child structs under `BoardConfig.platform`. | Software feature toggles, shortcuts to target a board family, or mirroring all of `ProductConfig.platform`. |
| `BoardInputBundle` (`src/board_input_bundle.rs`) | Modular BSP hardware units (drivers, packages, kernel boot args, and board-provided config files via `BoardProvidedConfig`). | Product policy or recovery-slot-specific schema hacks. |
| `DeveloperOverrides` (`src/developer_overrides.rs`) | Local developer-only overrides that must **never** appear in checked-in products, boards, or CQ. | Production flags or CQ test workarounds. |

- **Runtime hardware-interrogation exception:** If software dynamically probes
  chipset/firmware support at runtime (`enabled = product_flag && hw_supports`),
  a flag in `PlatformSettings` is acceptable **if** its doc-comment explicitly
  states that it means *"enable if the hardware supports it"*.
- **Not configuration:** Platform build/release artifact metadata belongs in
  `//src/lib/assembly/platform_artifacts`, not `config_schema`.

## Data representation and type modeling {#data-representation}

### Make invalid states unrepresentable {#invalid-states-unrepresentable}

Prefer Rust enums and nested structs over flat sibling fields with runtime
validation whenever the type system can express the constraint.

#### Enabled-with-options {#enabled-with-options}

Avoid sibling fields where field B is only valid when field A is `true`. Use a
standard externally-tagged enum wrapping the enabled config:

```rust
#[derive(Debug, Default, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MyFeatureConfig {
    #[default]
    Disabled,
    // Standard externally-tagged representation: `"disabled"` vs
    // `{"enabled": {...}}`. Do not use `#[serde(flatten)]` on an enum, and
    // do not use `#[serde(untagged)]` on normal schema enums (container-level
    // `untagged` serializes unit `Disabled` as `null`, and variant-level
    // `untagged` turns `{ "my_feature": {} }` into an implicit enable flag).
    // Reserve `#[serde(untagged)]` strictly for documented temporary
    // soft-transition helpers (see #one-canonical-json-shape below).
    Enabled(MyFeatureEnabledConfig),
}
```

#### All-or-nothing coupled fields {#coupled-fields}

If two fields must either both be set or neither set, group them into a struct
with required (non-`Option`) fields wrapped in an `Option<SubStruct>` or a
3-variant externally-tagged enum:

```rust
#[derive(Debug, Default, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MyDisplayConfig {
    #[default]
    Off,
    OnWithDefaultValues,
    Values(MyDisplayValues),
}

#[derive(Debug, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MyDisplayValues {
    pub width: u32,
    pub height: u32,
}
```

#### Mutually exclusive choices and lifecycle states {#mutually-exclusive-choices}

Encode mutually exclusive options or build-state transitions as enum variants so
conflicting fields cannot both be populated:

```rust
#[derive(Debug, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactSource {
    /// Load artifacts from a local directory.
    Directory(Utf8PathBuf),
    /// Load artifacts from a prebuilt package manifest.
    Package(Utf8PathBuf),
}
```

#### Avoid empty objects as implicit enable flags {#no-empty-enable-objects}

Do not use `Option<SubStruct>` (or an untagged `Enabled(SubStruct)` variant)
where writing an empty `{}` under the feature's own field name silently turns
the feature on. In `{ "virtcon": {} }`, there is no verb or mode name, so it
reads like "use default (off) virtcon settings" rather than "enable virtcon".
Prefer a non-optional struct with an explicit `enabled: bool`, or an
externally-tagged enum whose variant name states the mode.

Do:

```rust
// Non-optional struct with an explicit `enabled: bool`:
// JSON: `{ "virtcon": { "enabled": true } }` (intent is unambiguous).
pub struct GraphicsConfig {
    #[serde(skip_serializing_if = "crate::common::is_default")]
    pub virtcon: VirtconConfig,
}

pub struct VirtconConfig {
    #[serde(skip_serializing_if = "crate::common::is_default")]
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keymap: Option<String>,
}
```

Don't:

```rust
// `Option<VirtconConfig>` turns `{ "virtcon": {} }` into an implicit enable
// flag, which looks like "use default (off) settings".
pub struct GraphicsConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub virtcon: Option<VirtconConfig>,
}
```

#### Future-proof extensible enum variants as objects {#extensible-enum-variants}

Wrapping an empty config struct inside an enum variant should be **rare**. By
default, prefer a bare unit variant per
[Keep the schema minimal](#minimal-schema) rather than wrapping speculative
empty structs. Only wrap an empty config struct
(`Custom(CustomRecoveryConfig)`) when the variant is **known and expected** to
gain per-variant sub-options in upcoming work, and **MUST** carry a comment
explaining that it is expected to gain fields; otherwise it is unnecessary
speculative complexity.

Why this is distinct from `{ "virtcon": {} }` in
[Avoid empty objects as implicit enable flags](#no-empty-enable-objects):

- In `{ "virtcon": {} }`, `"virtcon"` is a **struct field name** and the
  presence of an unlabeled `{}` is what secretly enables the feature.
- In `{ "system_recovery": { "custom": {} } }`, `"system_recovery"` is the
  field name and `"custom"` is an **explicit enum variant name** stating which
  recovery implementation is selected; the `{}` is not an implicit enable
  switch -- it is simply the defaulted options struct for the `"custom"` mode.
  Wrapping a struct from the start lets optional fields be added later
  (`{ "system_recovery": { "custom": { "touch_screen_enabled": true } } }`)
  without a breaking string-to-object schema migration.

Do (only when the variant is known and expected to gain fields):

```rust
// Named variant wraps a struct, serializing as
// `{ "system_recovery": { "custom": {} } }`. The variant key `"custom"`
// explicitly selects the mode, and optional fields can be added to
// `CustomRecoveryConfig` backwards-compatibly.
#[derive(Debug, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SystemRecovery {
    Fdr,
    // Wrapped as a struct because `custom` recovery is known and expected to
    // gain per-product configuration fields (e.g., UI/input options) shortly.
    Custom(CustomRecoveryConfig),
}
```

Don't (when a variant is already known to be gaining sub-options):

```rust
// Bare unit variant serializes as `{ "system_recovery": "custom" }`. When the
// planned sub-options are added later, changing to
// `Custom(CustomRecoveryConfig)` breaks the JSON shape and forces a temporary
// string-or-object soft-transition deserializer. (For modes with no planned
// sub-options, a bare unit variant like `Fdr` IS preferred.)
#[derive(Debug, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SystemRecovery {
    Fdr,
    Custom,
}
```

#### Keep simple booleans as bool {#keep-simple-booleans}

Do not replace a plain on/off toggle with a 2-variant `"none" | "included"`
enum.

### Avoid magic and sentinel values {#no-magic-values}

- **Never use `0` or negative integers to mean "disabled" or "default".** Use an
  enum so the JSON is self-documenting (for both humans and AI tools), and map
  to the component's sentinel value in `platform_configuration`:

  ```rust
  #[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, JsonSchema)]
  #[serde(rename_all = "snake_case")]
  pub enum PeriodicRtcUpdate {
      /// Never update RTC periodically.
      #[default]
      Disabled,
      /// Update every N minutes.
      Minutes(u32),
  }
  ```

- **Never use `""` as an "unset" string sentinel.** Use `Option<String>` and
  reject `Some("")` in `platform_configuration`.
- **Use unsigned integers (`u32`, `u64`)** whenever negative values are invalid.

### Use strong, structured domain types {#strong-types}

#### Non-zero integer types {#non-zero-integers}

Whenever `0` is invalid or would be ambiguous with "disabled/unset", use
`std::num::NonZeroU8`, `NonZeroU16`, `NonZeroU32`, or `NonZeroU64` (or
`Option<NonZeroU*>`) instead of `u8`/`u32`/`u64` + runtime `ensure!(x >= 1)`.

#### Enums over strings {#enums-over-strings}

For any closed set of choices, use a Rust enum even if the downstream config
capability or structured config only accepts strings (convert in
`platform_configuration`). Similarly, use numeric types like `f64` in the
schema rather than stringified numbers.

#### Typed structs and maps over mini-language strings {#typed-structs-over-strings}

Model structured policies as nested structs/enums or `BTreeMap<String, String>`
(not unparsed key-value or DSL strings) and format them in
`platform_configuration`.

#### Fuchsia domain types {#domain-types}

Use `moniker::Moniker`, `PackageSet`, `uuid::Uuid`, etc., so malformed values
fail at parse/assembly time instead of runtime.

#### Named struct fields over Vec for fixed keys or features {#named-fields-over-vec}

When keys or feature toggles come from a fixed known set, use explicit struct
fields instead of `Vec<...>` to prevent typos, simplify querying, and allow
individual defaults later. Never use `Vec<T>` when at most one item is valid,
and avoid a redundant `bool` alongside a `Vec` when `!vec.is_empty()` conveys
the exact same meaning.

#### One canonical JSON shape (soft-transition exception) {#one-canonical-json-shape}

Do not invent polymorphic shorthands for the same value (e.g., accepting both
`"foo"` and `{"name": "foo"}`).

- *Exception:* Temporary polymorphic deserializers (such as a private
  `#[serde(untagged)]` helper enum with `#[serde(from = "...")]`) are allowed
  **only** for cross-repo soft transitions, and **MUST** carry a comment
  explaining that it exists solely for a soft transition along with a
  `TODO(https://fxbug.dev/<id>)` to remove it once migration completes.

### Inline schemas vs. external files and runtime layout {#inline-vs-files}

- **Inline small structured configs** directly in `config_schema` and have
  `platform_configuration` emit the runtime file, so users have a single
  `fuchsia.dev` documentation surface and can share config fragments in Bazel.
- **Reference large or opaque artifacts as files** (e.g., Scrutiny allowlists,
  goldens, binary persistent FIDL, `.riv` logos). Prefer JSON/JSON5 over binary
  formats for OOT-authored config files.
- **Decouple schema layout from runtime component JSON:** Never distort
  `config_schema` or write fragile custom `Serialize`/`Deserialize` impls just
  to match an existing component's flat runtime JSON format. Keep the assembly
  schema clean and map it to a runtime struct in `platform_configuration`.
- **Version top-level containers with a Rust enum** (like `ProductBundle` and
  `PackageManifest`), not a version string field, so version bumps fail
  compilation until every consumer handles the new version.

## Defaults {#defaults}

The most common use-case should require the least typing. Subsystem config
structs nested under `PlatformSettings` should have reasonable defaults so
products only specify fields they customize:

```rust
pub struct PlatformSettings {
    // ...
    #[serde(default)]
    #[serde(skip_serializing_if = "crate::common::is_default")]
    pub my_subsystem: my_subsystem_config::MySubsystemConfig,
}
```

### Standard derived defaults {#derived-defaults}

When every field's default equals its Rust type default (`false`, `0`, `None`,
empty `Vec`/`BTreeMap`, or enum `#[default]`):

```rust
#[derive(Debug, Default, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct MySubsystemConfig {
    /// Enables feature 1.
    #[serde(skip_serializing_if = "crate::common::is_default")]
    pub enable_feature1: bool,

    /// Enables feature 2.
    #[serde(skip_serializing_if = "crate::common::is_default")]
    pub enable_feature2: bool,
}
```

- **Do not** repeat `#[serde(default)]` on individual fields when the container
  struct already carries `#[serde(default)]`.
- **Always** add `#[serde(deny_unknown_fields)]` to config structs and
  `#[serde(rename_all = "snake_case")]` (never `kebab-case`) to enums.
- **Do not use the `derivative` crate** (unmaintained, `RUSTSEC-2024-0388`).

#### Derived defaults on enums {#enum-defaults}

On enums whose default is a unit variant, prefer `#[derive(Default)]` with
`#[default]` over a manual `impl Default` (manual `impl Default` is still
needed when the default variant carries tuple or struct data, since Rust
restricts `#[default]` to unit variants).

Do:

```rust
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SerialMode {
    /// Do not output any serial logs.
    #[default]
    NoOutput,
    /// Output serial logs to the legacy console.
    Legacy,
}
```

Don't:

```rust
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SerialMode {
    NoOutput,
    Legacy,
}

impl Default for SerialMode {
    fn default() -> Self {
        Self::NoOutput
    }
}
```

### Non-type-standard defaults (impl Default, never serde default functions) {#non-type-standard-defaults}

When a struct has any field whose default differs from its Rust type default
(such as a `bool` defaulting to `true` or an integer defaulting to `3000`), put
`#[serde(default, deny_unknown_fields)]` on the container struct and write a
manual `impl Default`. Serde then calls `MySubsystemConfig::default()` in every
case -- both when `my_subsystem` is omitted from `PlatformSettings` (`{}`) and
when an empty object (`{ "my_subsystem": {} }`) is provided -- so Rust defaults
and JSON deserialization always produce identical values.

Do:

```rust
#[derive(Debug, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct MySubsystemConfig {
    /// Enables feature 1. Defaults to true.
    #[serde(skip_serializing_if = "crate::common::is_true")]
    pub enable_feature1: bool,

    /// Safety margin in microseconds. Defaults to 3000.
    #[serde(skip_serializing_if = "is_default_margin_us")]
    pub margin_us: u64,
}

fn default_margin_us() -> u64 {
    3000
}

fn is_default_margin_us(val: &u64) -> bool {
    *val == default_margin_us()
}

impl Default for MySubsystemConfig {
    fn default() -> Self {
        Self {
            enable_feature1: true,
            margin_us: default_margin_us(),
        }
    }
}
```

Don't combine `#[derive(Default)]` with a field-level
`#[serde(default = "default_true")]`:

```rust
// Don't: `#[derive(Default)]` and `#[serde(default = "default_true")]` disagree.
#[derive(Debug, Default, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MySubsystemConfig {
    #[serde(default = "default_true")]
    pub enable_feature1: bool,
    #[serde(default)]
    pub enable_feature2: bool,
}

fn default_true() -> bool {
    true
}
```

With the broken code above, `Default::default()` and deserializing `{}` produce
different values:

- Deserializing `{}` (omitting `my_subsystem` from `PlatformSettings`) or
  calling `MySubsystemConfig::default()` directly invokes the derived
  `Default::default()`, which sets `enable_feature1` to **`false`** (Serde never
  calls `default_true()`).
- Deserializing `{ "my_subsystem": {} }` (passing an empty object for
  `my_subsystem`) deserializes `MySubsystemConfig` field-by-field and invokes
  `default_true()`, which sets `enable_feature1` to **`true`**.

### Mandatory skip_serializing_if and the is_default trap {#skip-serializing-if}

Every optional, defaulted, or collection field **MUST** carry a
`#[serde(skip_serializing_if = ...)]` attribute whose predicate matches the
field's default in the enclosing struct MUST use the following:

- `Option<T>`: `#[serde(skip_serializing_if = "Option::is_none")]`
- Empty-by-default `Vec<T>` / `BTreeMap` / `BTreeSet`: `Vec::is_empty`,
  `BTreeMap::is_empty`, `BTreeSet::is_empty` (or `crate::common::is_default`)
- Fields whose struct default matches their Rust type default (`false`, `0`,
  `""`, an enum's `#[default]` variant, or a nested `Default` struct):
  `#[serde(skip_serializing_if = "crate::common::is_default")]`

For fields whose struct default **differs** from `T::default()` (for example, a
  default-`true` `bool`, a non-zero integer, a non-empty `Vec`, or a
  non-`#[default]` enum variant): a dedicated predicate (`crate::common::is_true`
  or `is_default_<field>`) or a newtype wrapper with its own `impl Default`.

**Why:** Product configs serialized by a newer schema will otherwise emit newly
added default fields, breaking older assembly binaries that enforce
`deny_unknown_fields`, and polluting prebuilt OOT `product_configuration.json`
artifacts so fields cannot later be deleted cleanly.

**CRITICAL TRAP (`is_default` vs. non-type-standard defaults):** Only use
`crate::common::is_default` when the field's default in the enclosing struct is
the same as its Rust type default (`T::default()`, such as `false` for `bool` or
`0` for integers). Because `crate::common::is_default` compares against
`T::default()` -- **not** the enclosing struct's `impl Default` -- using it on a
field with a non-type-standard default (such as `true` or `3000`) causes two
bugs:

1. Serializing the struct's default value (`true` / `3000`) **fails to skip
   it**, emitting default fields into `product_configuration.json` and breaking
   backwards compatibility with older assembly binaries; and
2. Serializing an explicit `T::default()` value (`false` / `0`) **silently
   drops** the field, so deserializing it back through `#[serde(default)]`
   reverts it to `true` / `3000`!

For non-type-standard defaults, use one of these patterns:

- Default-`true` `bool`: use `crate::common::is_true` rather than `bool::clone`
  (which happens to return `*val` for `bool`, but obscures the intent for
  readers).
- Other non-type-standard primitives, collections, or enums: use a custom
  `is_default_<field>` predicate sharing the default value with `impl Default`
  (as shown in [Non-type-standard defaults](#non-type-standard-defaults) above).
- Or wrap the value in a newtype with its own `impl Default`, so
  `crate::common::is_default` compares against the newtype's `Default` rather
  than the primitive's `0`.

Do:

```rust
const DEFAULT_MARGIN_US: u64 = 3000;

fn is_default_margin_us(val: &u64) -> bool {
    *val == DEFAULT_MARGIN_US
}

/// Newtype whose own `impl Default` is 300, so `crate::common::is_default`
/// skips 300 (not 0).
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(transparent)]
pub struct RetryDelaySeconds(pub u16);

impl Default for RetryDelaySeconds {
    fn default() -> Self {
        Self(300)
    }
}

#[derive(Debug, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct MySubsystemConfig {
    /// Standard type default (`false`): `crate::common::is_default` is right.
    #[serde(skip_serializing_if = "crate::common::is_default")]
    pub enable_experimental: bool,

    /// Non-type-standard default (`true`): `crate::common::is_true` skips
    /// `true` and preserves `false`.
    #[serde(skip_serializing_if = "crate::common::is_true")]
    pub enable_feature1: bool,

    /// Non-type-standard default (`3000`): custom predicate skips `3000`
    /// and preserves `0`.
    #[serde(skip_serializing_if = "is_default_margin_us")]
    pub margin_us: u64,

    /// Newtype with `impl Default` = 300: `crate::common::is_default` skips 300
    /// and preserves 0.
    #[serde(skip_serializing_if = "crate::common::is_default")]
    pub retry_delay_seconds: RetryDelaySeconds,
}

impl Default for MySubsystemConfig {
    fn default() -> Self {
        Self {
            enable_experimental: false,
            enable_feature1: true,
            margin_us: DEFAULT_MARGIN_US,
            retry_delay_seconds: RetryDelaySeconds::default(),
        }
    }
}
```

Don't:

```rust
#[derive(Debug, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct BrokenSubsystemConfig {
    // BUG: `is_default` checks `*val == false`, NOT `true`!
    // Serializing `enable_feature1: false` omits the field, and deserializing
    // it back produces `enable_feature1: true`!
    #[serde(skip_serializing_if = "crate::common::is_default")]
    pub enable_feature1: bool,

    // AVOID: `bool::clone` works by coincidence (`bool::clone(&b) == b`),
    // but is obscure; prefer `crate::common::is_true` instead.
    #[serde(skip_serializing_if = "bool::clone")]
    pub enable_feature2: bool,

    // BUG: `is_default` checks `*val == 0`, NOT `3000`!
    // Serializing `margin_us: 0` omits the field and reverts it to `3000`,
    // while serializing the default `3000` still writes `"margin_us": 3000`.
    #[serde(skip_serializing_if = "crate::common::is_default")]
    pub margin_us: u64,
}

impl Default for BrokenSubsystemConfig {
    fn default() -> Self {
        Self {
            enable_feature1: true,
            enable_feature2: true,
            margin_us: 3000,
        }
    }
}
```

### Mandatory fields must not have defaults {#mandatory-fields}

If a struct contains genuinely required fields (deserialization must fail if
omitted), **do not** implement `Default`, **do not** add `#[serde(default)]`,
**do not** wrap required fields in `Option`, and **do not** add
`skip_serializing_if` on them. Likewise, do not `impl Default` on a type whose
default depends on `BuildType` via `DefaultByBuildType` in
`platform_configuration`:

```rust
#[derive(Debug, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RequiredDimensions {
    /// Width in pixels. Required.
    pub width: u32,
    /// Height in pixels. Required.
    pub height: u32,
}
```

### Exhaustive destructuring in helpers {#exhaustive-destructuring}

If a schema type implements a completeness helper such as `is_empty(&self)`,
destructure `let Self { field_a, field_b } = self;` so adding a new field
produces a compiler error if the helper is not updated.

## Use Option sparingly {#use-sparingly}

Tri-state fields (`Option<bool>` and other `Option<T>` wrappers) are frequently
misinterpreted and should only be used when `None` has a clear, distinct meaning
from every `Some(...)` value.

Avoid:

- **`Option<bool>`** when there is a single default (`true` or `false`) -- use
  `bool` with `impl Default`.
- **`Option<u64>` / `Option<u32>`** merely to express a non-zero default -- use
  a non-optional integer with `impl Default` + custom `skip_serializing_if`.
- **`Option<SubConfigStruct>`** when the child struct already has sensible
  defaults -- embed the struct directly with `#[serde(default)]` and
  `skip_serializing_if = "crate::common::is_default"`.
- **`Option<Vec<T>>`** when `None` and `Some(vec![])` mean the same thing -- use
  `Vec<T>` (and if "use default non-empty list" vs "explicitly empty list" must
  be distinguished, prefer a dedicated enum or wrapper type).

**Valid uses of `Option<T>`:**

1. **Build-type-dependent defaults:** `None` lets `platform_configuration` pick
   the default based on `BuildType`:

   ```rust
   let enable_feature = match (context.build_type, my_subsystem.enable_feature) {
       (BuildType::Eng, None) => true,
       (BuildType::UserDebug | BuildType::User, None) => false,
       (_, Some(enabled)) => enabled,
   };
   ```

2. **Component- or kernel-owned defaults:** `None` omits the value (e.g., via
   `Config::new_void()` or omitting a kernel arg) so the runtime component
   chooses its own default, distinct from `Some(false)` which pins the value.
   *Mandatory:* The doc-comment MUST state *"If unset, `<Component>` chooses the
   default"* and MUST NOT hardcode what the component currently defaults to.
3. **All-or-nothing group of required fields:** `Option<SubStruct>` where the
   inner struct has no `Default` and all inner fields are required.
4. **Avoiding empty-string sentinels:** `Option<String>` instead of `""`.
5. **Temporary soft-transition** before making a field non-optional (either
   mandatory or given a fixed default) -- must carry a
   `TODO(https://fxbug.dev/<id>): ...` to remove the `Option` once producers
   migrate.

## File paths, WalkPaths, and JsonSchema {#walk-paths}

- **Use `camino::Utf8PathBuf`** (or `assembly_container::DirectoryPathBuf` for
  directories). Never use `String` or `std::path::PathBuf`.
- **Annotate `JsonSchema` path fields:** Use
  `#[schemars(schema_with = "...")]` with `crate::common::path_schema`,
  `crate::common::option_path_schema` (`crate::option_path_schema`), or
  `crate::common::vec_path_schema` (`crate::vec_path_schema`) on `Utf8PathBuf`
  fields in `ProductConfig`-reachable structs.
- **Derive/implement `WalkPaths` and mark every path-bearing struct field with
  `#[walk_paths]`** all the way up to `ProductConfig`, `BoardConfig`, or
  `BoardInputBundle`. `#[derive(WalkPaths)]` walks every non-unit variant of an
  enum unconditionally, but silently skips any struct field missing
  `#[walk_paths]`, which breaks hermetic container copying.
- **Package manifests need a custom `WalkPaths` impl:** A bare `Utf8PathBuf`
  will not copy a package's blobs. Implement `WalkPaths` calling
  `found(path, ..., FileType::PackageManifest)`:
  - Single-path newtypes pass `dest` directly, since the parent derive already
    joined the field name:

    ```rust
    pub struct OptionalPackage(pub Utf8PathBuf);

    impl WalkPaths for OptionalPackage {
        fn walk_paths_with_dest<F: assembly_container::WalkPathsFn>(
            &mut self,
            found: &mut F,
            dest: Utf8PathBuf,
        ) -> anyhow::Result<()> {
            found(&mut self.0, dest, FileType::PackageManifest)
        }
    }
    ```

  - Multi-field structs append only their inner field name
    (`dest.join("package")`) without repeating the parent field name:

    ```rust
    pub struct PackageEntry {
        pub package: Utf8PathBuf,
        pub set: PackageSet,
    }

    impl WalkPaths for PackageEntry {
        fn walk_paths_with_dest<F: assembly_container::WalkPathsFn>(
            &mut self,
            found: &mut F,
            dest: Utf8PathBuf,
        ) -> anyhow::Result<()> {
            found(&mut self.package, dest.join("package"), FileType::PackageManifest)
        }
    }
    ```

  - Do not walk files already referenced inside a `base` package.

## Naming and doc-comments {#doc-comments}

- **Document every public struct, field, and enum variant** with `///`
  doc-comments (not `//`), wrapped at **80 columns**, placed *above* attributes.
- **Never use rustdoc `[Type]` intra-doc bracket links.** `tools/assemblydoc`
  does not convert rustdoc brackets into `fuchsia.dev` links. Standard Markdown
  links `[text](https://...)` to stable docs are encouraged.
- **Never leak internal implementation details** into field names or
  doc-comments: do not mention AIB names, legacy bundles, internal component
  monikers, or raw kernel command-line argument strings (reference assembly
  flags instead).
- **Never hardcode upstream defaults** owned by the kernel or a component that
  can drift out of sync with the doc-comment.
- **Write helpful user-facing prose:**
  - Start by stating what an option *is*, not what it *isn't*.
  - Explain how to choose between enum variants.
  - Document interactions/precedence between sibling fields (e.g., allowlist vs
    denylist), supported `FeatureSetLevel`s, `eng`-only restrictions, expected
    file formats, `"last resort"` preconditions, and deprecation notices (so
    deprecations render on `fuchsia.dev`).
- **Name for JSON/Starlark clarity:** Most authors write configs in Bazel
  without viewing Rust doc-comments.
  - Do not repeat parent context in nested keys (`tee.clients`, not
    `tee.tee_clients`; omit `_config` suffixes inside config structs).
  - Use explicit verb prefixes (`enable_*` / `disable_*`) on booleans when a
    bare noun/adjective would be ambiguous; prefer positive polarity when
    defaulting to `false` to avoid double negatives.
  - Do not overload reserved assembly terms (`flexible`, or `"eng"` for
    non-`BuildType` meanings) and use canonical terminology (`software assembly`,
    `platform_artifacts`, `product_input_bundles`, `board_input_bundles`).
- **TODO format:** Always `TODO(https://fxbug.dev/<id>): ...` (never usernames
  or bare `fxbug.dev/` without `https://`).

## Schema evolution and out-of-tree compatibility {#schema-evolution}

Field removals, renames, adding required fields, and flipping defaults are
**breaking changes** for OOT products and prebuilt `product_configuration.json`
artifacts.

1. **Audit OOT consumers first.** Atomic `Depends-On` renames are only safe if
   the field is used strictly in in-tree repositories and never serialized into
   rolled OOT prebuilt product configs.
2. **Soft-transition removals:**
   - Stop setting the field in all in-tree and OOT product/board configs.
   - Add a deprecation note to the `///` doc-comment and annotate the field with
     `#[serde(skip_serializing)]` (accept-and-ignore on deserialize, never
     serialize):

     ```rust
     /// Deprecated and ignored. Replaced by `new_setting`.
     ///
     /// Still accepted so older product configs continue to parse, but never
     /// serialized.
     /// TODO(https://fxbug.dev/<id>): Remove after the OOT grace period.
     #[serde(skip_serializing)]
     pub legacy_setting: Option<bool>,
     ```
   - Keep the accept-and-ignore field for a **~1-week grace period** (at least
     one SDK/prebuilt roll cycle) so newer platform builds still parse slightly
     older product configs.
   - Delete the field in a separate async follow-up CL (run `fx lsc presubmit` /
     Mega CQ for breaking or required-field changes).
3. **Flipping defaults:** Test affected OOT products before changing a default,
   and **never** flip a default in the same rollout window as removing
   `skip_serializing_if` (older prebuilt JSONs omitted the old default and would
   silently flip behavior).

## Testing rubric {#testing}

Beyond the one-line `assert_default_serializes_to_from_empty::<T>()` invariant
check for each `Default` config struct, most plain structs in `config_schema`
intentionally have **no other unit tests**. High-signal tests guard non-trivial
serialization invariants; boilerplate serde tests create review and maintenance
churn.

### When not to write tests {#when-not-to-test}

- **No change-detector tests:** Do **not** write tests that merely exercise
  `#[derive(Default, Serialize, Deserialize)]` on plain structs or standard
  enums. That tests `serde` itself, not our logic.
- **No tests of Rust or `serde` type guarantees:** Do **not** write unit tests
  asserting that `NonZeroU*` rejects `0`, integer types reject out-of-range
  values, `#[serde(deny_unknown_fields)]` rejects unknown keys, or
  `#[serde(default)]` fills omitted fields on partial JSON.
- **No partial-struct field-omission tests:** Do **not** write per-field tests
  constructing a partial struct (e.g., setting one field) just to assert which
  named sibling fields were omitted from JSON;
  `assert_default_serializes_to_from_empty` enforces `skip_serializing_if`
  across every field without coupling to field names.
- **No tautological default tests:** Do **not** deserialize JSON containing
  default values or assert `Struct::default().field == ...` without testing a
  real serialization invariant.
- **No exact-match goldens over full `ProductConfig` / `PlatformSettings`:**
  They break on every unrelated field addition.
- **No padding `WalkPaths` tests with pathless fields:** Leave newly added
  non-path optional structs as `None` in existing `WalkPaths` tests.
- **Delete temporary compatibility tests:** Once a custom serde soft-transition
  layer is removed, delete the unit tests that existed solely for it.

### When to write tests {#when-to-test}

1. **Empty-default serialization invariant on `Default` config structs
   (REQUIRED):**
   - **Criteria:** Applies to every config struct that implements `Default` and
     uses `#[serde(default)]` (all fields defaulted or optional). Does **not**
     apply to enums or to structs with required fields that intentionally omit
     `Default`.

     Example qualifying struct:

     ```rust
     #[derive(Debug, Default, Deserialize, Serialize, PartialEq, JsonSchema)]
     #[serde(default, deny_unknown_fields)]
     pub struct MySubsystemConfig {
         #[serde(skip_serializing_if = "crate::common::is_default")]
         pub enable_feature: bool,
     }
     ```

   - **Requirement:** Add a separate colocated `#[test]` for each qualifying
     `Default` config struct in the module calling
     `crate::common::tests::assert_default_serializes_to_from_empty::<T>()`.
     Name each test `test_default_serialization_<type_name>()` (or simply
     `test_default_serialization()` when there is only one type to test in the
     file):

     ```rust
     #[cfg(test)]
     mod tests {
         use super::*;

         #[test]
         fn test_default_serialization() {
             crate::common::tests::assert_default_serializes_to_from_empty::<MySubsystemConfig>();
         }
     }
     ```

   - **Structs with required fields or internally-tagged enums with defaulted
     fields:** When a top-level container struct carries required metadata
     fields (for example, `name` or `release_info`) or an internally-tagged
     enum variant carries defaulted fields,
     `assert_default_serializes_to_from_empty` cannot be used because those
     required fields or enum tags must still serialize. Use
     `crate::common::tests::assert_default_fields_omitted_from_serialization(value, expected)`
     to verify that only the required fields or tag are emitted and all
     defaulted fields are omitted.

   - **Non-trivial custom `skip_serializing_if` predicates only:** Because
     `assert_default_serializes_to_from_empty::<T>()` asserts that
     `T::default()` serializes to `"{}"`, it already catches missing
     `skip_serializing_if` attributes and accidental use of
     `crate::common::is_default` or `Vec::is_empty` on non-type-standard
     defaults. Do **not** add extra
     per-field `assert_serialization_round_trips` tests for
     `crate::common::is_true` or simple `*val == DEFAULT_*` predicates. Only add
     a focused `assert_serialization_round_trips` round-trip test when a custom
     `skip_serializing_if` predicate has non-trivial logic beyond a direct
     equality check (for example, normalizing or matching multiple
     representations) where an overly broad predicate could silently drop a
     valid non-default value.
2. **Custom `Deserialize`/`Serialize` impls or custom parsers:** Test both valid
   and invalid inputs (and delete any custom serde impl that is unused).
3. **Structurally complex serde enums:** Test `#[serde(untagged)]` or nested
   tagged enum wire shapes using **non-default** values so serde attribute bugs
   are caught.
4. **`WalkPaths` traversal:** Add `walk_paths` tests for newly added
   path-bearing structs/enums (especially custom `PackageManifest` walkers).
5. **Custom schema logic:** Test helper methods that merge or transform fields,
   or custom duplicate/invariant checks written in Rust that serde cannot
   enforce.

### How to write tests {#how-to-test}

- **DAMP, not DRY:** Construct inputs inline in each test (do not add local
  per-file helper functions); use `..Default::default()` in struct literals.
- **One scenario per `#[test]` function:** Split distinct scenarios (and each
  type's `assert_default_serializes_to_from_empty::<T>()` check) into separate
  `#[test]` functions rather than bundling them.
- **Comment WHY the test exists:** Every non-trivial test (other than
  self-explanatory `test_default_serialization*` tests) must explain the
  specific serde codepath or bug it guards -- not rehash the test lines.
- **Round-trip through JSON strings** (`serde_json::to_string` / `from_str` or
  `assert_serialization_round_trips`), not only `serde_json::Value`, when
  testing serialization/deserialization bugs.
- **Colocate tests** in the config's own module
  (`src/platform_settings/<name>_config.rs`), not `product_config.rs`, and
  assert errors directly with `assert!(result.is_err())` rather than
  `#[should_panic]`.

Run crate tests with:

```sh
fx test //src/lib/assembly/config_schema:config_schema_test
```

## Pre-submission checklist {#checklist}

- [ ] Is this knob truly necessary, in the right boundary (platform vs. product
      vs. board vs. BIB vs. developer overrides), and tied to one flag?
- [ ] Are invalid/mutually-exclusive states unrepresentable (enums, nested
      structs, `NonZeroU*`, no sentinel `0`/`-1`/`""`)?
- [ ] Container-level `#[serde(default, deny_unknown_fields)]` paired with
      `#[derive(Default)]` (type-standard defaults) or manual `impl Default`
      (non-type-standard defaults) -- never `#[serde(default = "fn")]`, no
      redundant field-level `default`, and no `Default` on structs with required
      fields?
- [ ] Every optional/defaulted/collection field has
      `#[serde(skip_serializing_if = ...)]`, and non-type-standard defaults use
      `crate::common::is_true` or a custom `is_default_*` predicate (never
      `crate::common::is_default`)?
- [ ] `Option<T>` used only for a valid reason (build-type default,
      component-owned default without hardcoding the default, all-or-nothing
      sub-struct, or `TODO`-tracked transition)?
- [ ] All `Utf8PathBuf` fields have `#[walk_paths]` (propagated up to the
      container root) and `#[schemars(schema_with = ...)]`; package manifests
      have a custom `WalkPaths` impl?
- [ ] All public structs, fields, and enum variants have 80-col `///`
      doc-comments with no rustdoc `[Type]` bracket links, no AIB/kernel-arg
      leaks, and accurate interactions/deprecations?
- [ ] OOT/prebuilt compatibility respected (soft-transition + 1-week grace
      period for removals; safe default flips)?
- [ ] Every `Default` config struct has its own colocated
      `test_default_serialization*` test calling
      `assert_default_serializes_to_from_empty::<T>()` (or
      `assert_default_fields_omitted_from_serialization(...)` for
      container/tagged-enum types with required fields), with no
      change-detector or Rust/`serde`-guarantee tests, and any additional test
      is DAMP, one-case-per-`#[test]`, guards a real invariant, and comments
      *why* it exists?
- [ ] `BUILD.bazel` / `fx bazel2gn` updated (if adding files) and
      `fx format-code` + `fx test //src/lib/assembly/config_schema:config_schema_test`
      pass?
