-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.
import sdk.vx.tcb.fidl.Schema
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.schema.Lower
import tools.fidl.fidlgen_curry.codegen.rust.Ast
import tools.fidl.fidlgen_curry.codegen.rust.Names
import tools.fidl.fidlgen_curry.codegen.rust.SdkPaths
import tools.fidl.fidlgen_curry.codegen.rust.Builders

/-!
# Shared FIDL IR Analysis, Primitive Codec Mapping & Handle Classification (`IrAnalysis`)

Canonical FIDL IR graph queries, wire sizing, `FidlPrimType` → Rust scalar/codec helpers,
and `RustHandleKind` classification shared across all Rust facets (`Types`, `Server`,
`AsyncClient`, `SyncClient`):

* **Wire alignment & message bounds:** `al8`, `maxChannelMsgBytes`, `maxMsgBytesOfShape?`,
  `maxMsgBytesOfShape`, `irAnalysisFuel`.
* **Declaration lookup, reachability & cycle detection:** `dedupBy`, `dedupStrings`,
  `lookupFullDecl`, `allStructs`, `allTables`, `allUnions`, `payloadWrapperNames`
  (deduplicated), `reachableDeclsFrom`, `isSizeCyclic`, `computeCyclicDecls`,
  `isEmittableStruct`, `isEmittableTable`, `isEmittableUnion`.
* **Sound recursive IR type properties:** `irTypeBorrows` (matching `Types` `wireView`
  lifetime `'a` rules across all edge cases), `irTypeHasOol` (fail-closed `true` on fuel
  exhaustion + `maxOutOfLine > 0` fast path), `irTypeHasHandles`, `irTypeBorrowsHandles`.
* **Unified `FidlPrimType` scalar/codec helpers:** `primOfSubtype?`, `primOfSubtype`,
  `primRsName`, `primToRustTy`, `subtypeToRustTy?`, `primRustLayout`, `primViewFnName`,
  `primEncFnName`, `wireScalarWriteFn`, `unsignedCastTy?`, `primHasCursorMethod`,
  `readPrimResultFromCursor`.
* **Unified `RustHandleKind`:** canonical handle/endpoint classification, `rustTy`,
  `toNullableExpr`, `fromNullableTypedExpr`, `vecTypeName`, and `compoundVecTypeName`.
-/

namespace FidlgenCurry.Codegen.Rust.IrAnalysis

open Sdk.Vx.Tcb.Fidl.Schema
open FidlgenCurry.Ir hiding shortName
open FidlgenCurry.Lower (alignUp lowerFuel lowerPrim)
open FidlgenCurry.Codegen.Rust
open FidlgenCurry.Codegen.Rust.Names
open FidlgenCurry.Codegen.Rust.SdkPaths
open FidlgenCurry.Codegen.Rust.Builders

/-! ### 1. Alignment, Fuel & Bounded Wire Message Sizing -/

/-- Structural recursion fuel for nested FIDL type traversal (FIDL caps nesting depth at 32). -/
def irAnalysisFuel : Nat := 32

/-- Round `n` up to an 8-byte FIDL v2 out-of-line boundary. -/
def al8 (n : Nat) : Nat :=
  alignUp n 8

/-- Maximum Zircon channel message size (`ZX_CHANNEL_MAX_MSG_BYTES`). -/
def maxChannelMsgBytes : Nat := 65536

/-- Exact FIDL v2 transactional message wire byte size
    `16 + al8(inline) + al8(maxOutOfLine)` when the finite bound fits within
    `maxChannelMsgBytes` (`65536` bytes), or `none` when unbounded or larger. -/
def maxMsgBytesOfShape? (sh : IrTypeShapeV2) : Option Nat :=
  if sh.maxOutOfLine < maxChannelMsgBytes then
    let total := 16 + al8 sh.inlineSize + al8 sh.maxOutOfLine
    if total ≤ maxChannelMsgBytes then some total else none
  else none

/-- Bounded FIDL v2 transactional message wire byte size `16 + al8(inline) + al8(maxOutOfLine)`,
    capped at Zircon's 64 KiB channel message limit (`ZX_CHANNEL_MAX_MSG_BYTES = 65536`). -/
def maxMsgBytesOfShape (sh : IrTypeShapeV2) : Nat :=
  (maxMsgBytesOfShape? sh).getD maxChannelMsgBytes

/-! ### 2. Unified `FidlPrimType` → Rust Scalar & Codec Helpers -/

/-- Fail-closed lowering of a FIDL primitive subtype string (`none` on unknown subtypes). -/
def primOfSubtype? (s : String) : Option FidlPrimType :=
  (lowerPrim s).toOption

/-- Lower a FIDL primitive subtype string, defaulting to `.uint32` on unknown text. -/
def primOfSubtype (s : String) : FidlPrimType :=
  (primOfSubtype? s).getD .uint32

/-- Rust primitive type name string (used in `#[repr(...)]`, suffixes, and codec fn names). -/
def primRsName : FidlPrimType → String
  | .bool => "bool"
  | .int8 => "i8"
  | .uint8 => "u8"
  | .int16 => "i16"
  | .uint16 => "u16"
  | .int32 => "i32"
  | .uint32 => "u32"
  | .int64 => "i64"
  | .uint64 => "u64"
  | .float32 => "f32"
  | .float64 => "f64"

/-- Map a lowered `FidlPrimType` to its canonical `RustTy`. -/
def primToRustTy : FidlPrimType → RustTy
  | .bool => RustTy.bool
  | .int8 => RustTy.i8
  | .uint8 => RustTy.u8
  | .int16 => RustTy.i16
  | .uint16 => RustTy.u16
  | .int32 => RustTy.i32
  | .uint32 => RustTy.u32
  | .int64 => RustTy.i64
  | .uint64 => RustTy.u64
  | .float32 => RustTy.f32
  | .float64 => RustTy.f64

/-- Map a FIDL primitive subtype string (including `float32`/`float64`) to `Option RustTy`. -/
def subtypeToRustTy? (s : String) : Option RustTy :=
  match primOfSubtype? s with
  | some p => some (primToRustTy p)
  | none => none

/-- `(sizeBytes, alignBytes)` of a primitive scalar in Rust. -/
def primRustLayout (p : FidlPrimType) : Nat × Nat :=
  (p.inlineSize, p.inlineSize)

/-- Unsigned width-matching `RustTy` for `vx_fidl_codec::enc::write_u*` casts on signed scalars. -/
def unsignedCastTy? : FidlPrimType → Option RustTy
  | .int8 => some RustTy.u8
  | .int16 => some RustTy.u16
  | .int32 => some RustTy.u32
  | .int64 => some RustTy.u64
  | _ => none

/-- `vx_fidl_codec::view::*_at` reader name for a primitive scalar. -/
def primViewFnName (p : FidlPrimType) : String :=
  primRsName p ++ "_at"

/-- `vx_fidl_codec::enc::write_*` exact typed writer name for a primitive scalar. -/
def primEncFnName (p : FidlPrimType) : String :=
  "write_" ++ primRsName p

/-- `vx_fidl_codec::enc::write_*` raw-width writer name used inside `impl WireScalar`. -/
def wireScalarWriteFn : FidlPrimType → String
  | .bool | .int8 | .uint8 => "write_u8"
  | .int16 | .uint16 => "write_u16"
  | .int32 | .uint32 => "write_u32"
  | .int64 | .uint64 => "write_u64"
  | .float32 => "write_f32"
  | .float64 => "write_f64"

/-- Whether `vx_fidl_codec::view::DecodeCursor` exposes a direct inherent `<prim>_at` method. -/
def primHasCursorMethod : FidlPrimType → Bool
  | .bool | .uint8 | .uint16 | .uint32 | .uint64 => true
  | _ => false

/-- Decode a primitive scalar from `curVar : DecodeCursor` at `offExpr`, converting `None`
    into `Err(Status::INVALID_ARGS)?` (shared across `AsyncClient` and `SyncClient`). -/
def readPrimResultFromCursor (curVar : String) (p : FidlPrimType) (offExpr : RustExpr) : RustExpr :=
  let rd (m : String) := okOrStatus (.method (.var curVar) m [offExpr]) "INVALID_ARGS"
  match p with
  | .bool => rd "bool_at"
  | .uint8 => rd "u8_at"
  | .int8 => .cast (rd "u8_at") RustTy.i8
  | .uint16 => rd "u16_at"
  | .int16 => .cast (rd "u16_at") RustTy.i16
  | .uint32 => rd "u32_at"
  | .int32 => .cast (rd "u32_at") RustTy.i32
  | .uint64 => rd "u64_at"
  | .int64 => .cast (rd "u64_at") RustTy.i64
  | .float32 => callPath (RustPath.plainAssoc "f32" ["from_bits"]) [rd "u32_at"]
  | .float64 => callPath (RustPath.plainAssoc "f64" ["from_bits"]) [rd "u64_at"]

/-- Return `Err(Status::INVALID_ARGS)` if `rawExpr` sets any unknown bit of a strict `bits` type.
    Returns `[]` for flexible `bits` or when every bit of `p` is valid, and omits the vacuous
    `!0uN` mask for empty (`mask == 0`) strict `bits`. -/
def strictBitsCheckStmts (strict : Bool) (p : FidlPrimType) (mask : Nat)
    (rawExpr : RustExpr) : List RustStmt :=
  if !strict then []
  else
    let modulus := 2 ^ (8 * p.inlineSize)
    let maskedBits := mask % modulus
    if maskedBits + 1 == modulus then []
    else if maskedBits == 0 then
      [retErrIf (.binary .ne rawExpr (intLit 0)) "INVALID_ARGS"]
    else
      [retErrIf (.binary .ne
        (.binary .bitAnd rawExpr (.unary .not (intLit maskedBits (some (primRsName p)))))
        (intLit 0)) "INVALID_ARGS"]

/-- Emit a zero-allocation loop verifying every element of a slice or `ScalarVec` `vecExpr`
    against `strictBitsCheckStmts` (reading each element's raw value via `.bits()`). -/
def strictBitsVecCheckStmts (strict : Bool) (p : FidlPrimType) (mask : Nat)
    (idxVar elemVar : String) (vecExpr : RustExpr) : List RustStmt :=
  let elemCheck := strictBitsCheckStmts strict p mask (.method (.var elemVar) "bits")
  if elemCheck.isEmpty then []
  else
    [ letVar idxVar (intLit 0) true (some RustTy.usize),
      .while_ (.binary .lt (.var idxVar) (.method vecExpr "len"))
        (.mk [ ifLetSomeStmt elemVar (.method vecExpr "get" [.var idxVar]) elemCheck,
               .assign .addAssign (.var idxVar) (intLit 1) ] none) ]

/-! ### 3. Declaration Lookup, Deduplication, Reachability & Cycle Analysis -/

/-- Deduplicate `xs` by `key`, preserving first-occurrence order. -/
def dedupBy {α β : Type} [BEq β] (key : α → β) (xs : List α) : List α :=
  let rec go : List α → List β → List α
    | [], _ => []
    | a :: rest, seen =>
      let k := key a
      if seen.contains k then go rest seen
      else a :: go rest (k :: seen)
  go xs []

/-- Deduplicate a list of strings, preserving first-occurrence order. -/
def dedupStrings (xs : List String) : List String :=
  dedupBy id xs

/-- Look up a declaration across `lib` and its loaded `lib.deps` (ignoring unloaded summaries). -/
def lookupFullDecl (lib : IrLibrary) (name : String) : Option IrDecl :=
  match lib.lookupLocal name with
  | some d => some d
  | none => lib.deps.findSome? (fun d => d.lookup name)

/-- All structs/tables/unions available across `lib` and its loaded `lib.deps`. -/
def allStructs (lib : IrLibrary) : List IrStruct := lib.structs ++ lib.deps.flatMap (·.structs)
def allTables (lib : IrLibrary) : List IrTable := lib.tables ++ lib.deps.flatMap (·.tables)
def allUnions (lib : IrLibrary) : List IrUnion := lib.unions ++ lib.deps.flatMap (·.unions)

/-- Direct named-declaration references appearing inside an `IrType`. -/
def irTypeRefs : IrType → List String
  | .identifier n _ _ => [n]
  | .vector e _ _ _ => irTypeRefs e
  | .array e _ _ => irTypeRefs e
  | _ => []

/-- Whether a struct directly wraps a `table` member (e.g. `fuchsia.io/NodeAttributes2`),
    whose inline materialization inside union-variant tables would displace handle-tag niches. -/
private def structHasTableMember (lib : IrLibrary) (s : IrStruct) : Bool :=
  s.members.any (fun m =>
    match m.type with
    | .identifier tn _ _ =>
      match lookupFullDecl lib tn with
      | some (.table _) => true
      | _ => false
    | _ => false)

/-- Collect deduplicated declaration names serving as internal protocol method payload
    wrappers or result-union `Ok` payload wrappers (excluded from user-emitted types).
    A struct `n` is omitted when it is anonymous (`s.isAnonymous`), not referenced as a
    field/element/member type of any struct/table/non-result-`Ok` union, or is a
    table-bearing result-union `Ok` wrapper (`fromResults`), so named user structs shared
    between a method payload and a data declaration are still emitted as first-class Rust
    structs while preserving compact `EncodedView` representation for compound result
    wrappers such as `fuchsia.io/NodeAttributes2`. -/
def payloadWrapperNames (lib : IrLibrary) : List String :=
  let fromMethods := lib.protocols.flatMap (fun p => p.methods.flatMap (fun m =>
    (match m.requestPayload with | some (.identifier n _ _) => [n] | _ => []) ++
    (match m.responsePayload with | some (.identifier n _ _) => [n] | _ => [])))
  let fromResults := lib.unions.flatMap (fun u =>
    if !u.isResult then []
    else u.members.flatMap (fun m =>
      if m.ordinal == 1 then
        match m.type with | .identifier n _ _ => [n] | _ => []
      else []))
  let nestedRefs :=
    (allStructs lib).flatMap (fun s =>
      (s.members.flatMap (fun m => irTypeRefs m.type)).filter (· != s.name)) ++
    (allTables lib).flatMap (fun tb =>
      (tb.members.flatMap (fun m => irTypeRefs m.type)).filter (· != tb.name)) ++
    (allUnions lib).flatMap (fun u =>
      (u.members.flatMap (fun m =>
        if u.isResult && m.ordinal == 1 then
          match m.type with
          | .identifier _ _ _ => []
          | other => irTypeRefs other
        else irTypeRefs m.type)).filter (· != u.name))
  (dedupStrings (fromMethods ++ fromResults)).filter (fun n =>
    match lookupFullDecl lib n with
    | some (.struct s) =>
      s.isAnonymous || !nestedRefs.contains n ||
      (fromResults.contains n && structHasTableMember lib s)
    | some (.union u) => u.isResult
    | some _ => false
    | none => !nestedRefs.contains n)

/-- Resolve `@discoverable` wire protocol name override if present in `discoverables`. -/
def discoverableWireName? (discoverables : List (String × String)) (protoName : String) :
    Option String :=
  (discoverables.find? (·.1 == protoName)).map Prod.snd

/-- Resolve `@discoverable` wire protocol name, defaulting to `protoName.replace "/" "."`. -/
def discoverableWireName (discoverables : List (String × String)) (protoName : String) : String :=
  (discoverableWireName? discoverables protoName).getD (protoName.replace "/" ".")

/-- Upper bound on compound-declaration BFS steps across `lib` and `lib.deps`. -/
private def declGraphFuel (lib : IrLibrary) : Nat :=
  lib.structs.length + lib.tables.length + lib.unions.length +
  lib.deps.foldl (fun acc d => acc + d.structs.length + d.tables.length + d.unions.length) 0 +
  irAnalysisFuel

/-- Compute transitive declaration reachability across `lookupFullDecl` from `rawSeeds`. -/
def reachableDeclsFrom (lib : IrLibrary) (rawSeeds : List String) : List String :=
  let stepOnce (names : List String) : List String :=
    names.flatMap (fun n =>
      match lookupFullDecl lib n with
      | some (.struct s) => s.members.flatMap (fun m => irTypeRefs m.type)
      | some (.table t) => t.members.flatMap (fun m => irTypeRefs m.type)
      | some (.union u) => u.members.flatMap (fun m => irTypeRefs m.type)
      | _ => [])
  let rec go : Nat → List String → List String
    | 0, acc => acc
    | fuel + 1, acc =>
      let fresh := (stepOnce acc).filter (fun n => !acc.contains n)
      if fresh.isEmpty then acc
      else go fuel (acc ++ dedupStrings fresh)
  let seeds := dedupStrings rawSeeds
  if seeds.isEmpty then [] else go (Nat.max lowerFuel (declGraphFuel lib)) seeds

/-- Direct inline-ownership references of an `IrType` (edges that would cause Rust `E0072`
    infinite-size types if cyclic). -/
def irInlineSizeRefs : IrType → List String
  | .identifier n _ _ => [n]
  | .array e _ _ => irInlineSizeRefs e
  | _ => []

/-- Direct declaration references from a `table`/`union` envelope member that still recurse
    into element `decode_at` (non-nullable top-level vectors inside an envelope use O(1)
    `decode_env_at` instead, breaking recursion on envelope-guarded types like `Dictionary`). -/
private def irEnvelopeDecodeRefs : IrType → List String
  | .identifier n _ _ => [n]
  | .array e _ _ => irTypeRefs e
  | .vector e _ true _ => irTypeRefs e
  | _ => []

/-- Whether `target` can reach itself along Rust inline-size or non-envelope `decode_at` edges. -/
def isSizeCyclic (lib : IrLibrary) (target : String) : Bool :=
  let stepOnce (names : List String) : List String :=
    names.flatMap (fun n =>
      match lookupFullDecl lib n with
      | some (.struct s) => s.members.flatMap (fun m => irTypeRefs m.type)
      | some (.table t) => t.members.flatMap (fun m => irEnvelopeDecodeRefs m.type)
      | some (.union u) => u.members.flatMap (fun m => irEnvelopeDecodeRefs m.type)
      | _ => [])
  let rec go : Nat → List String → List String → Bool
    | 0, _, _ => true
    | fuel + 1, frontier, visited =>
      if frontier.isEmpty then false
      else
        let nexts := (stepOnce frontier).filter (fun n => !visited.contains n)
        if nexts.contains target then true
        else go fuel (dedupStrings nexts) (visited ++ nexts)
  let init := stepOnce [target]
  if init.contains target then true else go (declGraphFuel lib) (dedupStrings init) init

/-- Precompute the set of size-cyclic declaration names once per library. -/
def computeCyclicDecls (lib : IrLibrary) : List String :=
  let names :=
    (allStructs lib).map (·.name) ++
    (allTables lib).map (·.name) ++
    (allUnions lib).map (·.name)
  (dedupStrings names).filter (isSizeCyclic lib)

/-- Whether a struct declaration is emittable as a user Rust struct. -/
def isEmittableStruct (cyclicDecls wrappers : List String) (s : IrStruct) : Bool :=
  !s.isAnonymous && !s.isEmptySuccessStruct && !wrappers.contains s.name &&
  !cyclicDecls.contains s.name

/-- Whether a table declaration is emittable as a user Rust table. -/
def isEmittableTable (cyclicDecls : List String) (tb : IrTable) : Bool :=
  !cyclicDecls.contains tb.name

/-- Whether a non-result union declaration is emittable as a user Rust union.
    Zero-member flexible unions (`flexible union {}`) are emitted with an `Unknown { ordinal }`
    variant so decoding skips unknown envelopes and closes attached unknown handles. -/
def isEmittableUnion (cyclicDecls : List String) (u : IrUnion) : Bool :=
  !u.isResult && (!u.members.isEmpty || !u.strict) && !cyclicDecls.contains u.name

/-! ### 4. Sound Recursive IR Type Properties (`Borrows`, `HasOol`, `HasHandles`) -/

/-- Whether an `IrType` borrows lifetime `'a` in `Types` (`wireView` layout), given
    precomputed `cyclicDecls` and `wrappers`. Matches `Types` field classification on
    every edge case (including `EncodedView<'a>` fallbacks). -/
def irTypeBorrowsWith (lib : IrLibrary) (cyclicDecls wrappers : List String) :
    Nat → IrType → Bool
  | 0, _ => true
  | fuel + 1, t =>
    match t with
    | .primitive _ _ | .handle _ _ _ _ _ | .endpoint _ _ _ _ => false
    | .internal s _ => s != "framework_error"
    | .string _ _ _ | .vector _ _ _ _ => true
    | .array (.primitive "uint8" _) n _ => n > 32
    | .array elem n _ => n > 16 || irTypeBorrowsWith lib cyclicDecls wrappers fuel elem
    | .identifier n nullable _ =>
      if cyclicDecls.contains n then true
      else match lookupFullDecl lib n with
        | some (.enum en) => nullable || en.members.isEmpty
        | some (.bits _) => nullable
        | some (.protocol _) => false
        | some (.struct s) =>
          if isEmittableStruct cyclicDecls wrappers s then
            s.members.any (fun m => irTypeBorrowsWith lib cyclicDecls wrappers fuel m.type)
          else true
        | some (.table tb) =>
          if !nullable && isEmittableTable cyclicDecls tb then
            tb.members.any (fun m => irTypeBorrowsWith lib cyclicDecls wrappers fuel m.type)
          else true
        | some (.union u) =>
          if isEmittableUnion cyclicDecls u then
            u.members.any (fun m => irTypeBorrowsWith lib cyclicDecls wrappers fuel m.type)
          else true
        | none => true

/-- Whether an `IrType` borrows lifetime `'a` in `Types` (`wireView` layout). -/
def irTypeBorrows (lib : IrLibrary) (wrappers : List String := payloadWrapperNames lib)
    (fuel : Nat := irAnalysisFuel) (t : IrType) : Bool :=
  irTypeBorrowsWith lib (computeCyclicDecls lib) wrappers fuel t

/-- Whether an `IrType` can read or write out-of-line wire bytes beyond its inline slot.
    Reconciles prior facet divergences by combining the `t.shape.maxOutOfLine > 0` fast path
    with structural detection of zero-capacity strings/vectors/tables/unions and a fail-closed
    `true` default on fuel exhaustion (`fuel = 0`). -/
def irTypeHasOol (lib : IrLibrary) : Nat → IrType → Bool
  | 0, _ => true
  | fuel + 1, t =>
    if t.shape.maxOutOfLine > 0 then true
    else match t with
      | .string _ _ _ | .vector _ _ _ _ => true
      | .primitive _ _ | .handle _ _ _ _ _ | .endpoint _ _ _ _ | .internal _ _ => false
      | .array e _ _ => irTypeHasOol lib fuel e
      | .identifier n nullable _ =>
        if nullable then true
        else match lookupFullDecl lib n with
          | some (.table _) | some (.union _) => true
          | some (.struct s) => s.members.any (fun m => irTypeHasOol lib fuel m.type)
          | _ => false

/-- Whether an `IrType` carries Zircon handles or references a `resource` declaration. -/
def irTypeHasHandles (lib : IrLibrary) : Nat → IrType → Bool
  | 0, t => t.shape.maxHandles > 0
  | fuel + 1, t =>
    if t.shape.maxHandles > 0 then true
    else match t with
      | .handle _ _ _ _ _ | .endpoint _ _ _ _ => true
      | .array e _ _ | .vector e _ _ _ => irTypeHasHandles lib fuel e
      | .identifier n _ _ =>
        match lookupFullDecl lib n with
        | some (.protocol _) => true
        | some (.struct s) =>
          s.resource || s.shape.maxHandles > 0 ||
            s.members.any (fun m => irTypeHasHandles lib fuel m.type)
        | some (.table tb) =>
          tb.resource || tb.shape.maxHandles > 0 ||
            tb.members.any (fun m => irTypeHasHandles lib fuel m.type)
        | some (.union u) =>
          u.resource || u.shape.maxHandles > 0 ||
            u.members.any (fun m => irTypeHasHandles lib fuel m.type)
        | _ => false
      | _ => false

/-- Whether an `IrType` borrows handle slots through a vector view (`<Handle>Vec<'a>`). -/
def irTypeBorrowsHandles (lib : IrLibrary) : Nat → IrType → Bool
  | 0, t => t.shape.maxHandles > 0
  | fuel + 1, t =>
    match t with
    | .vector elem _ _ _ => irTypeHasHandles lib fuel elem
    | .array elem _ _ => irTypeBorrowsHandles lib fuel elem
    | .identifier n _ _ =>
      match lookupFullDecl lib n with
      | some (.struct s) => s.members.any (fun m => irTypeBorrowsHandles lib fuel m.type)
      | some (.table tb) => tb.members.any (fun m => irTypeBorrowsHandles lib fuel m.type)
      | some (.union u) => u.members.any (fun m => irTypeBorrowsHandles lib fuel m.type)
      | _ => false
    | _ => false

/-! ### 5. Canonical Handle & Endpoint Classification (`RustHandleKind`) -/

/-- Canonical typed Zircon handle or FIDL protocol endpoint kind unifying `Types.HandleKind`,
    `Server.HandleKind`, `AsyncClient.AsyncHandleKind`, and `SyncClient.HandleKind`. -/
inductive RustHandleKind where
  | channel
  | event
  | eventpair
  | vmo
  | port
  | stream
  | iob
  | generic
  | clientEnd (protoName : String) (markerRs : String)
  | serverEnd (protoName : String) (markerRs : String)
  deriving BEq, DecidableEq, Repr, Inhabited

namespace RustHandleKind

/-- Classify a FIDL handle `subtype` / Zircon `objType` into a `RustHandleKind`. -/
def classify (subtype : String) (objType : Nat) : RustHandleKind :=
  if subtype == "channel" || objType == 4 then .channel
  else if subtype == "event" || objType == 5 then .event
  else if subtype == "eventpair" || objType == 16 then .eventpair
  else if subtype == "vmo" || objType == 3 then .vmo
  else if subtype == "port" || objType == 6 then .port
  else if subtype == "stream" || objType == 31 then .stream
  else if subtype == "iob" || objType == 33 then .iob
  else .generic

/-- Classify a FIDL `client_end:P` / `server_end:P` (or bare protocol identifier) into a
    typed `ClientEnd<PMarker>` / `ServerEnd<PMarker>` when `useTypedMarkers = true` and `P`
    is a local protocol in `lib`, falling back to `.channel` for external/untyped endpoints. -/
def classifyEndpoint (lib : IrLibrary) (useTypedMarkers : Bool)
    (role protoName : String) : RustHandleKind :=
  if useTypedMarkers then
    match lib.lookupLocal protoName with
    | some (.protocol _) =>
      let markerRs := s!"{typeIdent protoName}Marker"
      if role == "server" then .serverEnd protoName markerRs
      else .clientEnd protoName markerRs
    | _ => .channel
  else .channel

/-- `vx_zx` wrapper type name for concrete handle subtypes (`none` for `.generic` / endpoints). -/
def zxTypeName? : RustHandleKind → Option String
  | .channel => some "Channel"
  | .event => some "Event"
  | .eventpair => some "EventPair"
  | .vmo => some "Vmo"
  | .port => some "Port"
  | .stream => some "Stream"
  | .iob => some "Iob"
  | _ => none

/-- Convert a `RustHandleKind` + nullability to an import-aware `RustTy`. -/
def rustTy (nullable : Bool) (hk : RustHandleKind) : RustTy :=
  match hk with
  | .channel => wrapOptTy nullable (RustTy.named (zxPath "Channel"))
  | .event => wrapOptTy nullable (RustTy.named (zxPath "Event"))
  | .eventpair => wrapOptTy nullable (RustTy.named (zxPath "EventPair"))
  | .vmo => wrapOptTy nullable (RustTy.named (zxPath "Vmo"))
  | .port => wrapOptTy nullable (RustTy.named (zxPath "Port"))
  | .stream => wrapOptTy nullable (RustTy.named (zxPath "Stream"))
  | .iob => wrapOptTy nullable (RustTy.named (zxPath "Iob"))
  | .generic =>
    if nullable then RustTy.named (zxPath "NullableHandle")
    else RustTy.named (zxPath "Handle")
  | .clientEnd _ markerRs =>
    wrapOptTy nullable (RustTy.named (endpointsPath "ClientEnd")
      [.ty (RustTy.named (RustPath.plain markerRs))])
  | .serverEnd _ markerRs =>
    wrapOptTy nullable (RustTy.named (endpointsPath "ServerEnd")
      [.ty (RustTy.named (RustPath.plain markerRs))])

/-- Convert a non-nullable typed handle expression into `vx_zx::NullableHandle`. -/
def toNullableExpr (val : RustExpr) : RustHandleKind → RustExpr
  | .generic => callPath (zxPath "NullableHandle" ["from"]) [val]
  | .clientEnd _ _ | .serverEnd _ _ => .method (.method val "into_channel") "into_handle"
  | _ => .method val "into_handle"

/-- Wrap a decoded `vx_zx::NullableHandle` expression into its typed handle/endpoint wrapper
    (for non-nullable `.generic`, callers check `Handle::try_from` explicitly). -/
def fromNullableTypedExpr (rawExpr : RustExpr) : RustHandleKind → RustExpr
  | .clientEnd _ _ =>
    callPath (endpointsPath "ClientEnd" ["new"]) [callPath (zxPath "Channel" ["from_handle"]) [rawExpr]]
  | .serverEnd _ _ =>
    callPath (endpointsPath "ServerEnd" ["new"]) [callPath (zxPath "Channel" ["from_handle"]) [rawExpr]]
  | hk =>
    match hk.zxTypeName? with
    | some tyName => callPath (zxPath tyName ["from_handle"]) [rawExpr]
    | none => rawExpr

/-- Canonical generated vector-view struct name (`<Handle>Vec` / `Opt<Handle>Vec`). -/
def vecTypeName (hk : RustHandleKind) (elemNullable : Bool) : String :=
  let base := match hk with
    | .channel => "Channel"
    | .event => "Event"
    | .eventpair => "EventPair"
    | .vmo => "Vmo"
    | .port => "Port"
    | .stream => "Stream"
    | .iob => "Iob"
    | .generic => "Handle"
    | .clientEnd _ m => s!"ClientEnd{m}"
    | .serverEnd _ m => s!"ServerEnd{m}"
  if elemNullable then s!"Opt{base}Vec" else s!"{base}Vec"

/-- Canonical generated vector-of-array-of-handles view struct name
    (`<Handle>Array<N>Vec` / `Opt<Handle>Array<N>Vec`). -/
def arrayVecTypeName (hk : RustHandleKind) (elemNullable : Bool) (count : Nat) : String :=
  let base := match hk with
    | .channel => "Channel"
    | .event => "Event"
    | .eventpair => "EventPair"
    | .vmo => "Vmo"
    | .port => "Port"
    | .stream => "Stream"
    | .iob => "Iob"
    | .generic => "Handle"
    | .clientEnd _ m => s!"ClientEnd{m}"
    | .serverEnd _ m => s!"ServerEnd{m}"
  if elemNullable then s!"Opt{base}Array{count}Vec" else s!"{base}Array{count}Vec"

end RustHandleKind

/-- Extract `(RustHandleKind, elemNullable, objType, rights)` if `t` is a direct handle,
    endpoint, or protocol identifier. -/
def classifyHandleElem? (lib : IrLibrary) (useTypedMarkers : Bool) :
    IrType → Option (RustHandleKind × Bool × Nat × Nat)
  | .handle sub obj rights nullable _ =>
    some (RustHandleKind.classify sub obj, nullable, obj, rights)
  | .endpoint role proto nullable _ =>
    some (RustHandleKind.classifyEndpoint lib useTypedMarkers role proto, nullable,
      zxEndpointObjType, zxEndpointRights)
  | .identifier n nullable _ =>
    match lookupFullDecl lib n with
    | some (.protocol _) =>
      some (RustHandleKind.classifyEndpoint lib useTypedMarkers "client" n, nullable,
        zxEndpointObjType, zxEndpointRights)
    | _ => none
  | _ => none

/-- Extract `(RustHandleKind, elemNullable, objType, rights, count)` if `t` is a fixed array
    of `1 ≤ count ≤ 16` handles, endpoints, or protocol identifiers. -/
def classifyHandleArrayElem? (lib : IrLibrary) (useTypedMarkers : Bool) :
    IrType → Option (RustHandleKind × Bool × Nat × Nat × Nat)
  | .array inner count _ =>
    if 1 ≤ count && count ≤ 16 then
      match classifyHandleElem? lib useTypedMarkers inner with
      | some (hk, nullable, obj, rights) => some (hk, nullable, obj, rights, count)
      | none => none
    else none
  | _ => none

/-- Canonical generated vector-view struct name for a compound declaration (`<T>Vec` / `Opt<T>Vec`). -/
def compoundVecTypeName (rsName : String) (elemNullable : Bool) : String :=
  if elemNullable then s!"Opt{rsName}Vec" else s!"{rsName}Vec"

end FidlgenCurry.Codegen.Rust.IrAnalysis
