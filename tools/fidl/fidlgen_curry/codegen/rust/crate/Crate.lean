-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.schema.Lower
import tools.fidl.fidlgen_curry.arch.Target
import tools.fidl.fidlgen_curry.codegen.coding_table.LowerToTable
import tools.fidl.fidlgen_curry.codegen.coding_table.EmitRustTable
import tools.fidl.fidlgen_curry.codegen.rust.Ast
import tools.fidl.fidlgen_curry.codegen.rust.Builders
import tools.fidl.fidlgen_curry.codegen.rust.Imports
import tools.fidl.fidlgen_curry.codegen.rust.IrAnalysis
import tools.fidl.fidlgen_curry.codegen.rust.Names
import tools.fidl.fidlgen_curry.codegen.rust.Print
import tools.fidl.fidlgen_curry.codegen.rust.facets.types.Classify
import tools.fidl.fidlgen_curry.codegen.rust.facets.types.Types
import tools.fidl.fidlgen_curry.codegen.rust.facets.server.Plan
import tools.fidl.fidlgen_curry.codegen.rust.facets.server.Server
import tools.fidl.fidlgen_curry.codegen.rust.facets.async_client.Plan
import tools.fidl.fidlgen_curry.codegen.rust.facets.async_client.AsyncClient
import tools.fidl.fidlgen_curry.codegen.rust.facets.sync_client.Transport
import tools.fidl.fidlgen_curry.codegen.rust.facets.sync_client.SyncClient
import tools.fidl.fidlgen_curry.codegen.rust.facets.persist.Persist

/-!
# Unified Rust Crate Assembler (`FidlgenCurry.Codegen.Rust.Crate`)

Unified `fidl_<lib>` crate assembler composing all five architecture-neutral Rust AST
facets (`Types`, `Server`, `AsyncClient`, `SyncClient`, `Persist`) together with the table-driven
validator (`EmitRustTable`) into a single `#![no_std]`, `#![forbid(unsafe_code)]` Rust crate:

1. **Automatic Dependency Closure (`closeFacets`):**
   - `server`, `asyncClient`, `syncClient`, and `persist` automatically pull in `types` and
     `codingTable`.
   - Emits facets in canonical deterministic order (`allFacets`) with zero duplicates.
   - Supports single-crate `protocol + persist` composition (`Types` emits `wireView` types +
     codecs while `Persist` layers RFC-0120 methods and `vx_fidl_walk::validate` directly on top)
     as well as data-only `persist` crates (`sliceOwned` layout).
2. **True Single-Owner Cross-Facet Wiring (Zero String-Rendered Deduplication):**
   - `Types` is the sole canonical owner of `<Proto>Marker`, `<PROTO>_PROTOCOL_NAME`,
     `impl ProtocolMarker` (switching `MarkerProxyMode` between `.generatedSyncProxy` and
     `.noSyncProxy` automatically), `impl DiscoverableProtocolMarker`, and all `const`, `enum`,
     `bits`, `struct`, `table`, and `union` definitions.
   - `CodingTable` owns `CODING_TABLE`, `<PROTO>_<METHOD>_ORDINAL`, `<TYPE>_CODING_ROOT_IDX`,
     and `validate_request` / `validate_response`; `Types` suppresses duplicate ordinals when
     `codingTable` is present.
   - `SyncClient` owns `EncodedResponse` when enabled (`AsyncClient` owns it otherwise), and
     `AsyncClient` owns shared client `<Proto><Method>Result` aliases (verified AST-identical
     to `SyncClient` via `pruneAsyncOwnedAliases`).
   - `Persist` delegates `<Type>::validate_persisted` to `vx_fidl_walk::validate` over
     `CODING_TABLE_DATA` and `<TYPE>_CODING_ROOT_IDX`.
3. **Fail-Closed Single-Owner Key Uniqueness (`checkUniqueItems`):**
   - Configures `SyncClient`'s `sendOnewayFnName` (`sync_send_oneway`) and `validateReplyFnName`
     (`sync_validate_reply`) directly in `deriveSyncClientConfig` when both client facets coexist,
     avoiding any post-hoc AST renaming.
   - Verifies strict namespace & trait-impl uniqueness (`checkUniqueItems`) directly over typed
     `RustItem` AST keys without string pretty-printing, while preserving all inherent `impl`s.
   - Derives ONE minimal, sorted, grouped, collision-free `Imports.deriveImportPlan` across the
     entire assembled crate and renders via `Print.renderModule`.
-/

open FidlgenCurry.Ir hiding shortName
open FidlgenCurry.Lower (validateLayoutHints lowerIrToSchema)
open FidlgenCurry.Arch
open FidlgenCurry.Codegen.CodingTable
open FidlgenCurry.Codegen.Rust
open FidlgenCurry.Codegen.Rust.Builders
open FidlgenCurry.Codegen.Rust.Imports
open FidlgenCurry.Codegen.Rust.IrAnalysis (dedupBy payloadWrapperNames)
open FidlgenCurry.Codegen.Rust.Names
open FidlgenCurry.Codegen.Rust.Print

namespace FidlgenCurry.Codegen.Rust.Crate

/-! ## 1. Facet Enumeration & Automatic Dependency Closure -/

/-- Individual Rust codegen facets composable into a unified `fidl_<lib>` crate. -/
inductive CrateFacet where
  | types
  | codingTable
  | server
  | asyncClient
  | syncClient
  | persist
  deriving DecidableEq, Repr, Inhabited

/-- Canonical deterministic emission order across all unified crate facets. -/
def allFacets : List CrateFacet :=
  [.types, .codingTable, .server, .asyncClient, .syncClient, .persist]

/-- Direct facet prerequisites automatically pulled in by `closeFacets`.
    Every high-level facet (`server`, `asyncClient`, `syncClient`, `persist`) requires both
    `types` (canonical markers/consts/enums/bits/structs/tables/unions) and `codingTable`
    (`CODING_TABLE`, method ordinals, persistable type roots, and `vx_fidl_walk` validators). -/
def CrateFacet.directDeps : CrateFacet → List CrateFacet
  | .types => []
  | .codingTable => []
  | .server => [.types, .codingTable]
  | .asyncClient => [.types, .codingTable]
  | .syncClient => [.types, .codingTable]
  | .persist => [.types, .codingTable]

/-- Human-readable label for diagnostics and generated crate doc comments. -/
def CrateFacet.label : CrateFacet → String
  | .types => "types"
  | .codingTable => "coding_table"
  | .server => "server"
  | .asyncClient => "async_client"
  | .syncClient => "sync_client"
  | .persist => "persist"

/-- Parse one CLI `--facets` token into a `CrateFacet`.
    Accepts canonical snake_case (`CrateFacet.label`) as well as kebab-case aliases. -/
def CrateFacet.parse? : String → Option CrateFacet
  | "types" => some .types
  | "coding_table" | "coding-table" => some .codingTable
  | "server" => some .server
  | "async_client" | "async-client" => some .asyncClient
  | "sync_client" | "sync-client" => some .syncClient
  | "persist" => some .persist
  | _ => none

/-- Canonical list of valid facet labels (derived from `allFacets` via `CrateFacet.label`). -/
def validCrateFacetDisplay : List String :=
  allFacets.map CrateFacet.label

/-- Compute the dependency-closed, deduplicated, canonically ordered facet list for `requested`. -/
def closeFacets (requested : List CrateFacet) : List CrateFacet :=
  let expanded := requested.flatMap (fun f => f :: f.directDeps)
  allFacets.filter (fun f => expanded.contains f)

/-- Whether `facets` contains any protocol-level facet (`server`, `asyncClient`, or `syncClient`). -/
def hasProtocolFacet (facets : List CrateFacet) : Bool :=
  facets.contains .server || facets.contains .asyncClient || facets.contains .syncClient

/-- Validate a closed facet set. All closed facet combinations -- including protocol facets
    coexisting with `persist` in a single unified crate -- are valid. -/
def validateFacetSet (_closed : List CrateFacet) : Except String Unit :=
  .ok ()

/-! ## 2. Unified Crate Configuration & Per-Facet Config Derivation -/

/-- Configuration governing unified `fidl_<lib>` Rust crate assembly.
    Callers supply `target : TargetAbi` explicitly so no target-specific defaults leak into
    architecture-neutral codegen. -/
structure CrateConfig where
  /-- Explicit target ABI governing register-return thresholds and outlining/stack budgets. -/
  target : TargetAbi
  /-- Requested facets; automatically closed under `CrateFacet.directDeps` via `closeFacets`. -/
  facets : List CrateFacet := [.types, .codingTable, .server, .asyncClient, .syncClient]
  /-- Optional crate name override (defaults to `Names.fidlCrateName lib.name`). -/
  crateName : Option String := none
  /-- Optional `@discoverable` wire-name overrides `(qualifiedProtocolName, wireName)`. -/
  discoverables : List (String × String) := []
  /-- Attach `#[curry::stable]` and `#[repr(C)]` to non-empty fixed-size POD value structs in the `Types` facet. -/
  reprCForPod : Bool := false
  /-- Emit `impl WireScalar` for all enums/bits in `Types` (still emitted on demand for `ScalarVec`). -/
  emitWireScalarImpls : Bool := false
  /-- Emit split borrowed-channel associated functions on `<Proto>AsyncProxy`. -/
  emitSplitChannelFns : Bool := true
  /-- Emit library-wide `validate_request` / `validate_response` dispatchers in `CodingTable`. -/
  emitLibraryDispatchers : Bool := true
  /-- Emit RFC-0120 `PERSIST_MAGIC_HEADER_V2` & header helper wrappers when `persist` is enabled. -/
  emitPersistHeaderWrappers : Bool := true
  /-- Emit crate-root inner attributes (`#![no_std]`, `#![forbid(unsafe_code)]`,
      `#![allow(unused_crate_dependencies)]`). -/
  standaloneModule : Bool := true
  /-- Target Wadler-Lindig pretty-printer line width in columns. -/
  lineWidth : Nat := 100
  deriving BEq, Repr

/-- Resolve the canonical Rust crate name (`cfg.crateName` if non-empty, else `fidlCrateName lib.name`). -/
def CrateConfig.resolvedCrateName (cfg : CrateConfig) (lib : IrLibrary) : String :=
  match cfg.crateName with
  | some name => if name.isEmpty then fidlCrateName lib.name else name
  | none => fidlCrateName lib.name

/-- Resolve effective `@discoverable` `(qualifiedProtocolName, wireName)` pairs for `lib`,
    combining explicit `cfg.discoverables` overrides with `lib.discoverables` populated
    directly by `Ir.parse` (`IrProtocol.discoverableName`). -/
def CrateConfig.resolvedDiscoverables (cfg : CrateConfig) (lib : IrLibrary) :
    List (String × String) :=
  cfg.discoverables ++
    lib.discoverables.filter (fun (p, _) => !cfg.discoverables.any (·.1 == p))

/-- Derive the `Types` facet configuration from a unified `CrateConfig` and closed facet set. -/
def deriveTypesConfig (cfg : CrateConfig) (closed : List CrateFacet) : Facets.Types.TypesConfig :=
  let hasCodingTable := closed.contains .codingTable
  let hasSyncClient := closed.contains .syncClient
  let hasPersist := closed.contains .persist
  let hasProto := hasProtocolFacet closed
  { layoutMode := if hasPersist && !hasProto then .sliceOwned else .wireView
    reprCForPod := cfg.reprCForPod
    hasClientMarkers := true
    includeUnknownVariants := true
    emitWireScalarImpls := cfg.emitWireScalarImpls
    emitProtocolOrdinals := !hasCodingTable
    emitProtocolMarkers := true
    markerProxyMode := if hasSyncClient then .omitImpl else .noSyncProxy
    discoverables := cfg.discoverables
    filterReachable := false
    standaloneModule := false
    lineWidth := cfg.lineWidth }

/-- Derive the `EmitRustTable` configuration for embedded coding-table emission. -/
def deriveCodingTableConfig (cfg : CrateConfig) : EmitRustTableConfig :=
  { standaloneModule := false
    emitLibraryDispatchers := cfg.emitLibraryDispatchers
    lineWidth := cfg.lineWidth }

/-- `(protocolName, methodName)` pairs for which an enabled client facet (`asyncClient` or
    `syncClient`) emits a typed `<Proto><Method>Result` alias. -/
def clientOwnedResultAliases (lib : IrLibrary) (closed : List CrateFacet) :
    List (String × String) :=
  let wrappers := payloadWrapperNames lib
  let fromAsync :=
    if closed.contains .asyncClient then
      lib.protocols.flatMap (fun p =>
        (Facets.AsyncClient.resultAliasMethodNames lib p).map (p.name, ·))
    else []
  let fromSync :=
    if closed.contains .syncClient then
      lib.protocols.flatMap (fun p =>
        (Facets.SyncClient.resultAliasMethodNames lib wrappers p).map (p.name, ·))
    else []
  fromAsync ++ fromSync

/-- Derive the `Server` facet configuration for unified crate composition. -/
def deriveServerConfig (cfg : CrateConfig) (lib : IrLibrary) (closed : List CrateFacet) :
    Facets.Server.ServerConfig :=
  { validatorCrate := ""
    targetAbi := cfg.target
    discoverables := cfg.discoverables
    emitSharedMarker := false
    useTypedEndpoints := true
    skipResultAliases := clientOwnedResultAliases lib closed
    standaloneModule := false
    lineWidth := cfg.lineWidth }

/-- Derive the `AsyncClient` facet configuration for unified crate composition. -/
def deriveAsyncClientConfig (cfg : CrateConfig) (closed : List CrateFacet := []) :
    Facets.AsyncClient.AsyncClientConfig :=
  { target := cfg.target
    validatorCrate := "wire"
    discoverables := cfg.discoverables
    standaloneModule := false
    emitMarkers := false
    emitSharedHelpers := true
    emitEncodedResponse := !closed.contains .syncClient
    emitSplitChannelFns := cfg.emitSplitChannelFns
    lineWidth := cfg.lineWidth }

/-- Derive the `SyncClient` facet configuration for unified crate composition. -/
def deriveSyncClientConfig (cfg : CrateConfig) (closed : List CrateFacet) :
    Facets.SyncClient.SyncClientConfig :=
  let hasAsync := closed.contains .asyncClient
  { validatorCrate := "wire"
    discoverables := cfg.discoverables
    standalonePub := false
    emitMarkers := false
    emitProtocolNameConsts := false
    includeUnknownUnionArm := (deriveTypesConfig cfg closed).includeUnknownVariants
    emitEncodedResponse := true
    emitOrdinalReexports := false
    sendOnewayFnName := if hasAsync then "sync_send_oneway" else "send_oneway"
    validateReplyFnName := if hasAsync then "sync_validate_reply" else "validate_reply" }

/-- Derive the `Persist` facet configuration for unified crate composition, wiring compiled
    `<TYPE>_CODING_ROOT_IDX` roots and selecting `wireViewMode` when protocol facets coexist. -/
def derivePersistConfig (cfg : CrateConfig) (lib : IrLibrary) (closed : List CrateFacet)
    (compiled? : Option CompiledCodingTable := none) :
    Facets.Persist.PersistConfig :=
  let roots := match compiled? with
    | some c => c.compiledTypes.map (·.typeName)
    | none => []
  { crateName := cfg.resolvedCrateName lib
    codingTableRoots := roots
    wireViewMode := hasProtocolFacet closed
    standaloneModule := false
    emitHeaderWrappers := cfg.emitPersistHeaderWrappers
    maxDirectUnionArms := 3
    lineWidth := cfg.lineWidth }

/-! ## 3. Pure AST Single-Owner Key Uniqueness & Client Alias Reconciliation -/

/-- Canonical Rust namespace / trait-impl identity key over typed AST nodes (zero pretty-printer
    string rendering):
    - Type namespace (`struct`, `enum`, `typeAlias`, `mod`): keyed by name.
    - Value namespace (`const`, `static`, `fn`): keyed by name.
    - Trait `impl` blocks: keyed by `(traitPath.allSegments, reprStr traitArgs, reprStr selfTy)`.
    - Inherent `impl` blocks (`traitPath = none`): return `none` so multiple inherent `impl` blocks
      on the same type (e.g. `Types` + `Persist`) are always preserved. -/
inductive ItemDedupKey where
  | typeNs (name : String)
  | valueNs (name : String)
  | traitImpl (traitSegments : List String) (traitArgsRepr : String) (selfTyRepr : String)
  | useDecl (u : RustUse)
  deriving DecidableEq, Repr

/-- Compute the namespace / trait-impl identity key of a `RustItem` (`none` for inherent `impl`s). -/
def itemDedupKey? : RustItem → Option ItemDedupKey
  | .struct_ s => some (.typeNs s.name)
  | .enum_ e => some (.typeNs e.name)
  | .typeAlias t => some (.typeNs t.name)
  | .mod_ _ _ _ name _ => some (.typeNs name)
  | .const_ c => some (.valueNs c.name)
  | .static_ s => some (.valueNs s.name)
  | .fn_ f => some (.valueNs f.name)
  | .use_ u => some (.useDecl { u with doc := [] })
  | .impl_ im =>
    match im.traitPath with
    | some (tp, args) => some (.traitImpl tp.allSegments (reprStr args) (reprStr im.selfTy))
    | none => none

private def checkUniqueKeysGo : List ItemDedupKey → List RustItem → Except String Unit
  | _, [] => .ok ()
  | seen, it :: rest =>
    match itemDedupKey? it with
    | none => checkUniqueKeysGo seen rest
    | some k =>
      if seen.contains k then
        .error s!"conflicting duplicate Rust item for key {repr k}"
      else
        checkUniqueKeysGo (k :: seen) rest

/-- Fail-closed single-owner uniqueness check over merged facet `RustItem`s:
    verifies that no two items share a namespace, trait-impl, or `use` key, while keeping
    every inherent `impl` block (`itemDedupKey? = none`). -/
def checkUniqueItems (items : List RustItem) : Except String Unit :=
  checkUniqueKeysGo [] items

/-- Give `AsyncClient` single ownership of `<Proto><Method>Result` type aliases when both
    `asyncClient` and `syncClient` coexist, failing closed via typed AST comparison if the two
    client facets ever disagree on a shared alias's visibility, generics, or target `RustTy`. -/
def pruneAsyncOwnedAliases (asyncAliases : List RustTypeAlias) :
    List RustItem → Except String (List RustItem)
  | [] => .ok []
  | .typeAlias t :: rest =>
    match asyncAliases.find? (·.name == t.name) with
    | none => (pruneAsyncOwnedAliases asyncAliases rest).map (RustItem.typeAlias t :: ·)
    | some a =>
      if a.vis == t.vis && a.generics == t.generics && a.ty == t.ty then
        pruneAsyncOwnedAliases asyncAliases rest
      else
        .error s!"conflicting result type alias '{t.name}' between async_client and sync_client"
  | it :: rest => (pruneAsyncOwnedAliases asyncAliases rest).map (it :: ·)

/-- Deduplicate top-level `explicitUses` preserving first-occurrence order. -/
def dedupExplicitUses (uses : List RustUse) : List RustUse :=
  dedupBy id uses

/-! ## 4. Unified Crate Assembly Entry Points -/

/-- Build deduplicated crate-root `explicitUses` (`pub use` re-exports) required by `closed`. -/
def buildUnifiedExplicitUses (closed : List CrateFacet) : List RustUse :=
  let hasCodingTable := closed.contains .codingTable
  let hasPersist := closed.contains .persist
  let hasRuntimeConsumer := hasProtocolFacet closed || hasPersist
  let wireReexport : List RustUse :=
    if hasCodingTable then
      [ { doc := ["Self-alias exposing `wire::validate_request`, `wire::validate_response`, and `wire::*_ORDINAL`."]
          vis := .pub, modulePath := [], items := [{ name := "self", alias := some "wire" }] } ]
    else []
  let commonReexports : List RustUse :=
    if hasRuntimeConsumer then
      [ { vis := .pub, modulePath := ["vx_fidl"], items := [{ name := "AlignedBuf" }] },
        { vis := .pub, modulePath := ["vx_zx"], items := [{ name := "Status" }] } ]
    else []
  let persistReexports : List RustUse :=
    if hasPersist then
      [ { vis := .pub, modulePath := ["vx_fidl_persist"]
          items := [{ name := "FIDL_PERSIST_HEADER_SIZE" }, { name := "FIDL_PERSIST_HEADER_V2" }] } ]
    else []
  dedupExplicitUses (commonReexports ++ persistReexports ++ wireReexport)

private def collectSingleOwnerFacetItems (cfg : CrateConfig) (lib : IrLibrary)
    (closed : List CrateFacet) (compiled? : Option CompiledCodingTable) :
    Except String (List RustItem) := do
  let cfg := { cfg with discoverables := cfg.resolvedDiscoverables lib }
  let hasAsync := closed.contains .asyncClient
  let asyncItems : List RustItem :=
    if hasAsync then
      Facets.AsyncClient.emitAsyncClientItems (deriveAsyncClientConfig cfg closed) lib
    else []
  let asyncAliases : List RustTypeAlias :=
    asyncItems.filterMap fun | .typeAlias t => some t | _ => none
  let mut acc : List RustItem := []
  for facet in closed do
    let fItems : List RustItem ←
      match facet with
      | .types =>
        pure (Facets.Types.emitTypesItems lib (deriveTypesConfig cfg closed))
      | .codingTable =>
        match compiled? with
        | some compiled => pure (emitRustCodingTableItems compiled (deriveCodingTableConfig cfg))
        | none => pure []
      | .server =>
        pure (Facets.Server.emitServerItems (deriveServerConfig cfg lib closed) lib)
      | .asyncClient =>
        pure asyncItems
      | .syncClient =>
        let rawSync := Facets.SyncClient.emitSyncClientItems (deriveSyncClientConfig cfg closed) lib
        if hasAsync then
          pruneAsyncOwnedAliases asyncAliases rawSync
        else
          pure rawSync
      | .persist =>
        pure (Facets.Persist.emitPersistItems lib
          (derivePersistConfig cfg lib closed compiled?))
    acc := acc ++ fItems
  return acc

private def mkUnifiedModule (cfg : CrateConfig) (lib : IrLibrary)
    (closed : List CrateFacet) (items : List RustItem) : RustModule :=
  let facetList := String.intercalate ", " (closed.map CrateFacet.label)
  let crateLabel := cfg.resolvedCrateName lib
  { doc :=
      if cfg.standaloneModule then
        [ s!"Unified `#![no_std]` FIDL v2 Rust crate `{crateLabel}` for library `{lib.name}`.",
          s!"Assembled facets: [{facetList}] (target ABI `{cfg.target.name}`).",
          "",
          "GENERATED by `//tools/fidl/fidlgen_curry` (Unified Crate Assembler). DO NOT EDIT." ]
      else []
    innerAttrs := standaloneInnerAttrs cfg.standaloneModule
    explicitUses := buildUnifiedExplicitUses closed
    items := items }

private def validateIfTypes (closed : List CrateFacet) (lib : IrLibrary) : Except String Unit :=
  if closed.contains .types then Facets.Types.validateIntLiterals lib else .ok ()

private def resolveCompiledTable (closed : List CrateFacet) (lib : IrLibrary)
    (compiled? : Option CompiledCodingTable) : Except String (Option CompiledCodingTable) :=
  if closed.contains .codingTable then
    match compiled? with
    | some c => .ok (some c)
    | none => (compileIrLibrary lib).map some
  else
    .ok none

/-- Validate `lib`, compile the coding table when required by the closed facet set, collect
    single-owner facet items, enforce fail-closed key uniqueness via `checkUniqueItems`, and
    assemble a unified `#![no_std]`, `#![forbid(unsafe_code)]` `RustModule`. -/
def emitUnifiedCrate (cfg : CrateConfig) (lib : IrLibrary)
    (compiled? : Option CompiledCodingTable := none) : Except String RustModule := do
  let closed := closeFacets cfg.facets
  validateFacetSet closed
  validateLayoutHints lib
  let _ ← lowerIrToSchema lib
  validateIfTypes closed lib
  let resolvedCompiled? ← resolveCompiledTable closed lib compiled?
  let items ← collectSingleOwnerFacetItems cfg lib closed resolvedCompiled?
  checkUniqueItems items
  return mkUnifiedModule cfg lib closed items

/-- Validate `lib`, assemble its unified `RustModule`, derive ONE deduplicated `Imports.ImportPlan`,
    and render idiomatic `rustfmt`-style Rust source via `Print.renderModule`. -/
def renderUnifiedCrate (cfg : CrateConfig) (lib : IrLibrary)
    (compiled? : Option CompiledCodingTable := none) : Except String String := do
  let m ← emitUnifiedCrate cfg lib compiled?
  return renderModule m cfg.lineWidth

/-! ## 5. Pure-Kernel Structural Invariants, Closure Laws & Single-Owner Uniqueness -/

/-- Every `CrateFacet` round-trips through `CrateFacet.label` and `CrateFacet.parse?`. -/
theorem CrateFacet.parse?_label (f : CrateFacet) :
    CrateFacet.parse? f.label = some f := by
  cases f <;> rfl

private theorem mem_allFacets (f : CrateFacet) : f ∈ allFacets := by
  cases f <;> simp [allFacets]

private theorem allFacets_nodup : allFacets.Nodup := by
  decide

private theorem mem_closeFacets_iff (requested : List CrateFacet) (f : CrateFacet) :
    f ∈ closeFacets requested ↔
      ∃ r ∈ requested, f = r ∨ f ∈ r.directDeps := by
  simp [closeFacets, mem_allFacets]

/-- Every explicitly requested facet is preserved in `closeFacets`. -/
theorem closeFacets_subset_requested (requested : List CrateFacet) (f : CrateFacet)
    (h : f ∈ requested) : f ∈ closeFacets requested := by
  rw [mem_closeFacets_iff]
  exact ⟨f, h, Or.inl rfl⟩

/-- `closeFacets` never emits duplicate facets. -/
theorem closeFacets_nodup (requested : List CrateFacet) :
    (closeFacets requested).Nodup := by
  unfold closeFacets
  exact allFacets_nodup.filter _

/-- `closeFacets` is monotone with respect to facet inclusion. -/
theorem closeFacets_monotone {xs ys : List CrateFacet} (hsub : ∀ f, f ∈ xs → f ∈ ys)
    (f : CrateFacet) (hf : f ∈ closeFacets xs) : f ∈ closeFacets ys := by
  rw [mem_closeFacets_iff] at hf ⊢
  rcases hf with ⟨r, hr, hdep⟩
  exact ⟨r, hsub r hr, hdep⟩

private theorem directDeps_closed (r d : CrateFacet) (hd : d ∈ r.directDeps) :
    d.directDeps = [] := by
  cases r <;> simp [CrateFacet.directDeps] at hd
  all_goals rcases hd with rfl | rfl <;> rfl

/-- `closeFacets` is an idempotent closure operator: closing twice equals closing once. -/
theorem closeFacets_idempotent (requested : List CrateFacet) :
    closeFacets (closeFacets requested) = closeFacets requested := by
  unfold closeFacets
  apply List.filter_congr
  intro f _
  apply Bool.eq_iff_iff.mpr
  simp only [List.contains_iff_mem, List.mem_flatMap, List.mem_filter, List.mem_cons]
  constructor
  · rintro ⟨g, ⟨_, ⟨r, hr, hgr⟩⟩, hfg⟩
    refine ⟨r, hr, ?_⟩
    rcases hfg with rfl | hfd
    · exact hgr
    · rcases hgr with rfl | hgd
      · exact Or.inr hfd
      · rw [directDeps_closed r g hgd] at hfd
        cases hfd
  · intro h
    refine ⟨f, ⟨mem_allFacets f, h⟩, Or.inl rfl⟩

/-- Requesting `server` automatically pulls in both `types` and `codingTable`. -/
theorem closeFacets_server_deps (requested : List CrateFacet) (h : .server ∈ requested) :
    .types ∈ closeFacets requested ∧ .codingTable ∈ closeFacets requested := by
  constructor <;> rw [mem_closeFacets_iff]
  · exact ⟨.server, h, Or.inr (by simp [CrateFacet.directDeps])⟩
  · exact ⟨.server, h, Or.inr (by simp [CrateFacet.directDeps])⟩

/-- Requesting `asyncClient` automatically pulls in both `types` and `codingTable`. -/
theorem closeFacets_asyncClient_deps (requested : List CrateFacet) (h : .asyncClient ∈ requested) :
    .types ∈ closeFacets requested ∧ .codingTable ∈ closeFacets requested := by
  constructor <;> rw [mem_closeFacets_iff]
  · exact ⟨.asyncClient, h, Or.inr (by simp [CrateFacet.directDeps])⟩
  · exact ⟨.asyncClient, h, Or.inr (by simp [CrateFacet.directDeps])⟩

/-- Requesting `syncClient` automatically pulls in both `types` and `codingTable`. -/
theorem closeFacets_syncClient_deps (requested : List CrateFacet) (h : .syncClient ∈ requested) :
    .types ∈ closeFacets requested ∧ .codingTable ∈ closeFacets requested := by
  constructor <;> rw [mem_closeFacets_iff]
  · exact ⟨.syncClient, h, Or.inr (by simp [CrateFacet.directDeps])⟩
  · exact ⟨.syncClient, h, Or.inr (by simp [CrateFacet.directDeps])⟩

/-- Requesting `persist` automatically pulls in both `types` and `codingTable`. -/
theorem closeFacets_persist_deps (requested : List CrateFacet) (h : .persist ∈ requested) :
    .types ∈ closeFacets requested ∧ .codingTable ∈ closeFacets requested := by
  constructor <;> rw [mem_closeFacets_iff]
  · exact ⟨.persist, h, Or.inr (by simp [CrateFacet.directDeps])⟩
  · exact ⟨.persist, h, Or.inr (by simp [CrateFacet.directDeps])⟩

private theorem checkUniqueKeysGo_not_mem_seen (seen : List ItemDedupKey) (items : List RustItem)
    (hok : checkUniqueKeysGo seen items = .ok ()) :
    ∀ k, k ∈ items.filterMap itemDedupKey? → k ∉ seen := by
  induction items generalizing seen with
  | nil => intro k hk; simp at hk
  | cons it rest ih =>
    unfold checkUniqueKeysGo at hok
    cases hkey : itemDedupKey? it with
    | none =>
      simp only [hkey] at hok
      intro k hk
      simp only [List.filterMap_cons, hkey] at hk
      exact ih seen hok k hk
    | some k' =>
      simp only [hkey] at hok
      split at hok
      · cases hok
      · rename_i hnot
        intro k hk
        simp only [List.filterMap_cons, hkey] at hk
        rcases List.mem_cons.mp hk with rfl | hmem
        · simpa [List.contains_iff_mem] using hnot
        · have hih := ih (k' :: seen) hok k hmem
          exact fun hks => hih (List.mem_cons_of_mem _ hks)

private theorem checkUniqueKeysGo_nodup (seen : List ItemDedupKey) (items : List RustItem)
    (hok : checkUniqueKeysGo seen items = .ok ()) :
    (items.filterMap itemDedupKey?).Nodup := by
  induction items generalizing seen with
  | nil => simp
  | cons it rest ih =>
    unfold checkUniqueKeysGo at hok
    cases hkey : itemDedupKey? it with
    | none =>
      simp only [hkey] at hok
      simp only [List.filterMap_cons, hkey]
      exact ih seen hok
    | some k =>
      simp only [hkey] at hok
      split at hok
      · cases hok
      · simp only [List.filterMap_cons, hkey, List.nodup_cons]
        refine ⟨?_, ih (k :: seen) hok⟩
        intro hmem
        exact checkUniqueKeysGo_not_mem_seen (k :: seen) rest hok k hmem List.mem_cons_self

/-- When `checkUniqueItems` succeeds, all items have pairwise-distinct namespace/trait/use keys. -/
theorem checkUniqueItems_keys_nodup (items : List RustItem)
    (hok : checkUniqueItems items = .ok ()) :
    (items.filterMap itemDedupKey?).Nodup :=
  checkUniqueKeysGo_nodup [] items hok

private theorem except_map_eq_ok {α β : Type} {f : α → β} {e : Except String α} {b : β}
    (h : e.map f = .ok b) : ∃ a, e = .ok a ∧ f a = b := by
  cases e with
  | error _ => simp [Except.map] at h
  | ok a =>
    simp [Except.map] at h
    exact ⟨a, rfl, h⟩

/-- `pruneAsyncOwnedAliases` only selects items from its input list. -/
theorem pruneAsyncOwnedAliases_subset (aliases : List RustTypeAlias) (items out : List RustItem)
    (hok : pruneAsyncOwnedAliases aliases items = .ok out)
    (x : RustItem) (hx : x ∈ out) : x ∈ items := by
  induction items generalizing out with
  | nil =>
    simp [pruneAsyncOwnedAliases] at hok
    subst hok
    cases hx
  | cons it rest ih =>
    cases it with
    | typeAlias t =>
      unfold pruneAsyncOwnedAliases at hok
      cases hfind : aliases.find? (·.name == t.name) with
      | none =>
        simp only [hfind] at hok
        rcases except_map_eq_ok hok with ⟨restOut, hrest, rfl⟩
        rcases List.mem_cons.mp hx with rfl | hmem
        · exact List.mem_cons_self
        · exact List.mem_cons_of_mem _ (ih restOut hrest hmem)
      | some a =>
        simp only [hfind] at hok
        split at hok
        · exact List.mem_cons_of_mem _ (ih out hok hx)
        · cases hok
    | _ =>
      unfold pruneAsyncOwnedAliases at hok
      rcases except_map_eq_ok hok with ⟨restOut, hrest, rfl⟩
      rcases List.mem_cons.mp hx with rfl | hmem
      · exact List.mem_cons_self
      · exact List.mem_cons_of_mem _ (ih restOut hrest hmem)

private theorem itemsHasUnsafe_eq_false_iff (items : List RustItem) :
    itemsHasUnsafe items = false ↔ ∀ it ∈ items, itemHasUnsafe it = false := by
  induction items with
  | nil => simp [itemsHasUnsafe]
  | cons it rest ih =>
    simp [itemsHasUnsafe, Bool.or_eq_false_iff, ih]

/-- Pruning shared `AsyncClient`-owned type aliases preserves the zero-`unsafe` structural invariant. -/
theorem pruneAsyncOwnedAliases_preserves_no_unsafe (aliases : List RustTypeAlias)
    (items out : List RustItem)
    (hok : pruneAsyncOwnedAliases aliases items = .ok out)
    (h : itemsHasUnsafe items = false) :
    itemsHasUnsafe out = false := by
  rw [itemsHasUnsafe_eq_false_iff] at h ⊢
  intro it hit
  exact h it (pruneAsyncOwnedAliases_subset aliases items out hok it hit)

/-- When `asyncClient` is in the closed facet set, `deriveSyncClientConfig` configures
    `SyncClient` to emit `sync_send_oneway` and `sync_validate_reply` directly during codegen. -/
theorem deriveSyncClientConfig_helperNames_async (cfg : CrateConfig) (closed : List CrateFacet)
    (h : .asyncClient ∈ closed) :
    (deriveSyncClientConfig cfg closed).sendOnewayFnName = "sync_send_oneway" ∧
      (deriveSyncClientConfig cfg closed).validateReplyFnName = "sync_validate_reply" := by
  simp [deriveSyncClientConfig, h]

/-- When `asyncClient` is not in the closed facet set, `deriveSyncClientConfig` keeps the
    default `send_oneway` and `validate_reply` helper names. -/
theorem deriveSyncClientConfig_helperNames_sync_only (cfg : CrateConfig) (closed : List CrateFacet)
    (h : .asyncClient ∉ closed) :
    (deriveSyncClientConfig cfg closed).sendOnewayFnName = "send_oneway" ∧
      (deriveSyncClientConfig cfg closed).validateReplyFnName = "validate_reply" := by
  simp [deriveSyncClientConfig, h]

/-- When `syncClient` is in the closed facet set, `Types` omits `ProtocolMarker` /
    `DiscoverableProtocolMarker` trait impls so `SyncClient` is their single canonical owner. -/
theorem deriveTypesConfig_markerProxyMode_sync (cfg : CrateConfig) (closed : List CrateFacet)
    (h : .syncClient ∈ closed) :
    (deriveTypesConfig cfg closed).markerProxyMode = .omitImpl := by
  simp [deriveTypesConfig, h]

/-- When `codingTable` is in the closed facet set, `Types` suppresses duplicate protocol ordinals. -/
theorem deriveTypesConfig_no_dup_ordinals (cfg : CrateConfig) (closed : List CrateFacet)
    (h : .codingTable ∈ closed) :
    (deriveTypesConfig cfg closed).emitProtocolOrdinals = false := by
  simp [deriveTypesConfig, h]

/-- `SyncClient`'s flexible-union `Unknown` arm policy is pinned identically to `Types`'s
    `includeUnknownVariants` across every configuration and facet closure (preventing E0004). -/
theorem deriveSyncClientConfig_unknownUnionArm_eq_types (cfg : CrateConfig)
    (closed : List CrateFacet) :
    (deriveSyncClientConfig cfg closed).includeUnknownUnionArm =
      (deriveTypesConfig cfg closed).includeUnknownVariants := by
  rfl

/-- `Types` always includes `Unknown` variants on flexible unions (both protocol and `Persist` facets). -/
theorem deriveTypesConfig_protocol_includes_unknown (cfg : CrateConfig) (closed : List CrateFacet)
    (_h : hasProtocolFacet closed = true) :
    (deriveTypesConfig cfg closed).includeUnknownVariants = true :=
  rfl

/-- When neither client facet is in `closed`, `Server` skips no result aliases. -/
theorem deriveServerConfig_no_clients_empty_skipResultAliases (cfg : CrateConfig) (lib : IrLibrary)
    (closed : List CrateFacet)
    (ha : .asyncClient ∉ closed) (hs : .syncClient ∉ closed) :
    (deriveServerConfig cfg lib closed).skipResultAliases = [] := by
  simp [deriveServerConfig, clientOwnedResultAliases, ha, hs]

/-- `Persist` automatically switches between `wireViewMode = true` (single-crate protocol+persist
    composition) and `wireViewMode = false` (data-only `sliceOwned` persistence) matching `Types`. -/
theorem derivePersistConfig_wireViewMode_eq_hasProtocolFacet (cfg : CrateConfig) (lib : IrLibrary)
    (closed : List CrateFacet) (compiled? : Option CompiledCodingTable) :
    (derivePersistConfig cfg lib closed compiled?).wireViewMode = hasProtocolFacet closed :=
  rfl

private theorem except_bind_eq_ok {α β : Type} {x : Except String α} {f : α → Except String β} {b : β}
    (h : (x >>= f) = .ok b) : ∃ a, x = .ok a ∧ f a = .ok b := by
  cases x with
  | error _ => simp [Bind.bind, Except.bind] at h
  | ok a => exact ⟨a, rfl, h⟩

private theorem emitUnifiedCrate_ok_inv (cfg : CrateConfig) (lib : IrLibrary)
    (compiled? : Option CompiledCodingTable) (m : RustModule)
    (hok : emitUnifiedCrate cfg lib compiled? = .ok m) :
    ∃ (items : List RustItem),
      checkUniqueItems items = .ok () ∧
      m = mkUnifiedModule cfg lib (closeFacets cfg.facets) items := by
  unfold emitUnifiedCrate at hok
  dsimp only at hok
  rcases except_bind_eq_ok hok with ⟨_, _, hok⟩
  rcases except_bind_eq_ok hok with ⟨_, _, hok⟩
  rcases except_bind_eq_ok hok with ⟨_, _, hok⟩
  rcases except_bind_eq_ok hok with ⟨_, _, hok⟩
  rcases except_bind_eq_ok hok with ⟨_, _, hok⟩
  rcases except_bind_eq_ok hok with ⟨items, _, hok⟩
  rcases except_bind_eq_ok hok with ⟨_, huniq, hret⟩
  simp only [Pure.pure, Except.pure, Except.ok.injEq] at hret
  exact ⟨items, huniq, hret.symm⟩

/-- Every standalone unified crate produced by `emitUnifiedCrate` carries `#![no_std]` and
    `#![forbid(unsafe_code)]`. -/
theorem emitUnifiedCrate_standalone_forbids_unsafe (cfg : CrateConfig) (lib : IrLibrary)
    (compiled? : Option CompiledCodingTable) (m : RustModule)
    (hstd : cfg.standaloneModule = true)
    (hok : emitUnifiedCrate cfg lib compiled? = .ok m) :
    RustAttr.noStd ∈ m.innerAttrs ∧ RustAttr.innerAttr "forbid(unsafe_code)" ∈ m.innerAttrs := by
  rcases emitUnifiedCrate_ok_inv cfg lib compiled? m hok with ⟨_, _, rfl⟩
  simp [mkUnifiedModule, standaloneInnerAttrs, hstd]

/-- Every unified crate produced by `emitUnifiedCrate` has zero duplicate type/value/trait-impl/use
    keys across all merged facets. -/
theorem emitUnifiedCrate_keys_nodup (cfg : CrateConfig) (lib : IrLibrary)
    (compiled? : Option CompiledCodingTable) (m : RustModule)
    (hok : emitUnifiedCrate cfg lib compiled? = .ok m) :
    (m.items.filterMap itemDedupKey?).Nodup := by
  rcases emitUnifiedCrate_ok_inv cfg lib compiled? m hok with ⟨_, huniq, rfl⟩
  exact checkUniqueItems_keys_nodup _ huniq

end FidlgenCurry.Codegen.Rust.Crate
