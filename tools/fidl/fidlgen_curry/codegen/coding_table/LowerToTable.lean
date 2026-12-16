-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

import sdk.vx.tcb.fidl.Wire
import sdk.vx.tcb.fidl.Schema
import sdk.vx.specs.fidl.WirePredicates
import tools.fidl.fidlgen_curry.codegen.coding_table.CodingTable
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.schema.Lower

/-!
# FIDL v2 Schema → `CodingTable` Lowering (`LowerToTable`)

Architecture-neutral, pure, total Lean 4 compiler translating a lowered FIDL library schema
(`LibrarySchema` or `IrLibrary`) into a well-formed `FidlgenCurry.Codegen.CodingTable.CodingTable`:

* Deduplicates (hash-conses) structurally identical `CodingNode`s across all methods,
  normalizing signed integer primitives (`int8..int64` ↦ `uint8..uint64`) while preserving
  exact `wireShapeEquiv` and `denotesMethods` soundness.
* Handles all FIDL v2 constructs aligned 1-to-1 with `vx_fidl_walk`:
  primitives, `bool`, bounded/unbounded optional/required UTF-8 strings, trivial and
  non-trivial vectors and fixed arrays, structs with exact gap/tail zero-padding ops,
  sparse tables, strict and flexible (optional/required) unions, boxes, strict enums
  (1/2/4/8B), strict bits, Zircon handles, recursive `.ref` back-edges, and `Option (BitVec 32)`
  request/response payload root word offsets.
* Validates `CodingTable.WellFormed` (`inlineSize < 2^16`, `num_known < 65535`, inline
  acyclicity, and `encodeBlob.length < 0xffffffff`), `CodingTable.fitsWalkStack`
  (`maxStackFrames ≤ 100`), and `CodingTable.denotesMethods` before returning a
  `CompiledCodingTable`.
-/

namespace FidlgenCurry.Codegen.CodingTable

open Sdk.Vx.Tcb.Fidl.Wire
open Sdk.Vx.Tcb.Fidl.Schema
open Sdk.Vx.Specs.Fidl
open FidlgenCurry.Ir
open FidlgenCurry.Lower

/-! ### Input Schema & Compiled Output Structures -/

/-- Lowered architecture-neutral FIDL library schema ready for coding-table compilation. -/
structure LibrarySchema where
  name      : String
  protocols : List FidlProtocol
  types     : List (String × FidlType) := []
  typeEnv   : FidlTypeEnv := []
  deriving Repr

/-- Per-protocol compiled method metadata pairing a `FidlMethod` with its coding-table entry
    and `Option (BitVec 32)` payload root word offsets into `CodingTable.encodeBlob`. -/
structure CompiledMethod where
  protocolName    : String
  method          : FidlMethod
  entry           : CodingMethodEntry
  requestRootIdx  : Option CodingWord
  responseRootIdx : Option CodingWord
  deriving Repr

/-- Per-type compiled metadata pairing a named persistable non-resource `FidlType`
    (`struct`, `table`, or non-nullable `union` with `!isResource && !containsHandle`)
    with its node index and root word offset into `CodingTable.encodeBlob`. -/
structure CompiledType where
  typeName : String
  ty       : FidlType
  nodeIdx  : Nat
  rootIdx  : CodingWord
  deriving Repr

/-- Complete compiled coding table for a FIDL library.
    * `table`: canonical `CodingTable` verified `WellFormed` and denoting `libraryMethods`.
    * `blob`: flat `[BitVec 32]` word stream (`= table.encodeBlob`) consumed by `vx_fidl_walk`.
    * `libraryMethods`: ordinal-deduplicated method list aligned 1-to-1 with `table.methods`.
    * `protocolMethods`: full per-protocol method list (preserving composed methods per protocol).
    * `compiledTypes`: named persistable non-resource types with compiled root offsets in `blob`.
    * `denoteFuel`: exact structural fuel sufficient for `table.denotesMethods`.
    * `typeDenoteFuel`: exact structural fuel sufficient for `denotesCompiledTypes`.
    * `typeEnv`: reachable recursive `FidlTypeEnv` entries referenced by `.ref` nodes in `table`. -/
structure CompiledCodingTable where
  libraryName     : String
  table           : CodingTable
  blob            : CodingBlob
  libraryMethods  : List CompiledMethod
  protocolMethods : List CompiledMethod
  compiledTypes   : List CompiledType := []
  schemaTypeNames : List String := []
  denoteFuel      : Nat
  typeDenoteFuel  : Nat := 1
  typeEnv         : FidlTypeEnv := []
  deriving Repr

/-! ### Primitive Normalization & Structural Fuel Calculation -/

/-- Default structural fuel for lowering nested `FidlType` trees. -/
def tableLowerFuel : Nat := 128

/-- Normalize signed integer and floating-point primitives onto their unsigned wire-equivalent
    primitive of the same width (`int8 ↦ uint8`, ..., `int32`/`float32 ↦ uint32`,
    `int64`/`float64 ↦ uint64`), leaving `bool` untouched.
    Deduplicates identical-width `OP_TRIVIAL` / `OP_STRICT_ENUM` / `OP_STRICT_BITS` nodes
    while preserving `wireShapeEquiv` and `inlineSize` identically. -/
def normalizePrim : FidlPrimType → FidlPrimType
  | .bool => .bool
  | .int8 | .uint8 => .uint8
  | .int16 | .uint16 => .uint16
  | .int32 | .uint32 | .float32 => .uint32
  | .int64 | .uint64 | .float64 => .uint64

theorem normalizePrim_wireEquiv (p : FidlPrimType) :
    primIntEquiv (normalizePrim p) p = true := by
  cases p <;> rfl

theorem normalizePrim_inlineSize (p : FidlPrimType) :
    (normalizePrim p).inlineSize = p.inlineSize := by
  cases p <;> rfl

/-- Maximum AST tree depth of a `FidlType` (counting `.ref` as a leaf of depth `1`),
    bounded by structural `fuel`. -/
def typeTreeDepthAux : Nat → FidlType → Nat
  | 0, _ => 1
  | fuel + 1, t =>
    match t with
    | .prim _ | .string _ _ | .handle _ | .strictEnum _ _ | .strictBits _ _ | .ref _ _ _ => 1
    | .box inner => 1 + typeTreeDepthAux fuel inner
    | .vector elem _ _ => 1 + typeTreeDepthAux fuel elem
    | .array elem _ => 1 + typeTreeDepthAux fuel elem
    | .struct _ fs _ =>
      1 + fs.foldl (fun acc f => max acc (typeTreeDepthAux fuel f.ty)) 0
    | .table fs _ =>
      1 + fs.foldl (fun acc f => max acc (typeTreeDepthAux fuel f.ty)) 0
    | .union vs _ _ _ =>
      1 + vs.foldl (fun acc v => max acc (typeTreeDepthAux fuel v.ty)) 0

/-- Maximum AST tree depth of an optional payload type. -/
def optTypeTreeDepth (fuel : Nat) : Option FidlType → Nat
  | none => 0
  | some t => typeTreeDepthAux fuel t

/-- Structural `CodingTable.denotesMethods` fuel guaranteed sufficient for `methods`. -/
def recommendedDenoteFuel (methods : List FidlMethod) : Nat :=
  let maxDepth := methods.foldl (fun acc m =>
    max acc (max (optTypeTreeDepth tableLowerFuel m.requestType)
                 (optTypeTreeDepth tableLowerFuel m.responseType))) 0
  max 1 maxDepth

/-- Structural `CodingTable.denoteType` fuel guaranteed sufficient for `tys`. -/
def recommendedTypeDenoteFuel (tys : List FidlType) : Nat :=
  let maxDepth := tys.foldl (fun acc ty => max acc (typeTreeDepthAux tableLowerFuel ty)) 0
  max 1 maxDepth

/-- Decidable check that a `CompiledType` resolves in `tbl` to `ct.rootIdx` and denotes `ct.ty`
    up to `wireShapeEquiv` at `fuel`. -/
def denotesCompiledType (fuel : Nat) (tbl : CodingTable) (ct : CompiledType) : Bool :=
  (tbl.nodeWordOffset ct.nodeIdx == some ct.rootIdx) &&
  match tbl.denoteType fuel ct.nodeIdx with
  | none => false
  | some denoted => wireShapeEquiv denoted ct.ty

/-- Decidable check that every `CompiledType` in `cts` denotes its schema type in `tbl`. -/
def denotesCompiledTypes (fuel : Nat) (tbl : CodingTable) (cts : List CompiledType) : Bool :=
  cts.all (denotesCompiledType fuel tbl)

/-! ### Persistable Named-Type Classification & Coding-Table Limit Filtering -/

/-- Whether `ty` is a valid RFC-0120 persistable top-level layout (non-nullable non-resource
    `struct`, non-resource `table`, or non-nullable non-resource `union`). -/
def isPersistableTopLevelType : FidlType → Bool
  | .struct _ _ false => true
  | .table _ false => true
  | .union _ _ false false => true
  | _ => false

/-- Fuel-bounded structural check for any `.handle` or `isResource = true` struct/table/union
    anywhere inside `ty` (including transitively across `env`; fail-closed `true` on fuel
    exhaustion or missing `.ref`). -/
def typeHasResourceOrHandle (env : FidlTypeEnv) : Nat → List String → FidlType → Bool
  | 0, _, _ => true
  | fuel + 1, vis, ty =>
    match ty with
    | .handle _ => true
    | .prim _ | .string _ _ | .strictEnum _ _ | .strictBits _ _ => false
    | .vector elem _ _ | .array elem _ | .box elem =>
      typeHasResourceOrHandle env fuel vis elem
    | .struct _ fields isRes =>
      isRes || fields.any (fun f => typeHasResourceOrHandle env fuel vis f.ty)
    | .table fields isRes =>
      isRes || fields.any (fun f => typeHasResourceOrHandle env fuel vis f.ty)
    | .union variants _ _ isRes =>
      isRes || variants.any (fun v => typeHasResourceOrHandle env fuel vis v.ty)
    | .ref name _ _ =>
      if vis.contains name then false
      else
        match lookupTypeEnv env name with
        | some targetTy => typeHasResourceOrHandle env fuel (name :: vis) targetTy
        | none => true

/-- Fuel-bounded structural pre-check verifying that `ty` and every transitively referenced node
    fit `vx_fidl_walk`'s static coding-table encoding limits (`inlineSize < 2^16` at every node
    including nested arrays like `LargeArrays`, `u32` bounds, `table` `maxOrdinal < 65535`, and
    valid 1-hop `.ref` targets). Oversized named types in `LibrarySchema.types` are skipped
    gracefully instead of failing `compileLibrarySchema`. -/
def typeFitsCodingLimits (env : FidlTypeEnv) : Nat → List String → FidlType → Bool
  | 0, _, _ => false
  | fuel + 1, vis, ty =>
    decide (ty.inlineSize < 2 ^ 16) &&
    match ty with
    | .prim _ | .handle _ => true
    | .string maxLen _ => optBoundFitsU32 maxLen
    | .vector elem maxLen _ =>
      optBoundFitsU32 maxLen && typeFitsCodingLimits env fuel vis elem
    | .array elem count =>
      decide (count < 2 ^ 32) && typeFitsCodingLimits env fuel vis elem
    | .struct inlineSize fields _ =>
      decide (inlineSize < 2 ^ 16) &&
      fields.all (fun f => typeFitsCodingLimits env fuel vis f.ty)
    | .table fields _ =>
      let maxOrd := fields.foldl (fun acc f => max acc f.ordinal) 0
      decide (maxOrd < codingMaxTableKnown) &&
      fields.all (fun f => decide (1 ≤ f.ordinal) && typeFitsCodingLimits env fuel vis f.ty)
    | .union variants _ _ _ =>
      let maxOrd := variants.foldl (fun acc v => max acc v.ordinal.toNat) 0
      decide (maxOrd < 2 ^ 32) &&
      variants.all (fun v => decide (1 ≤ v.ordinal.toNat) && typeFitsCodingLimits env fuel vis v.ty)
    | .strictEnum p members =>
      (p != .bool) && (p != .float32) && (p != .float64) &&
      decide (members.length < 2 ^ 32) &&
      members.all (fun m => decide (m < 2 ^ (8 * p.inlineSize)))
    | .strictBits p mask =>
      (p != .bool) && (p != .float32) && (p != .float64) &&
      decide (mask < 2 ^ (8 * p.inlineSize))
    | .box inner =>
      typeFitsCodingLimits env fuel vis inner
    | .ref name inlineSize align =>
      (align == 8) && !name.isEmpty && decide (inlineSize < 2 ^ 16) &&
      (if vis.contains name then true
       else
         match lookupTypeEnv env name with
         | none | some (.ref _ _ _) => false
         | some targetTy =>
           (targetTy.inlineSize == inlineSize) &&
           typeFitsCodingLimits env fuel (name :: vis) targetTy)

/-- Whether a named `FidlType` in `LibrarySchema.types` is a persistable non-resource value type
    fitting `vx_fidl_walk`'s static coding-table encoding limits. -/
def isPersistableCodingType (env : FidlTypeEnv) (ty : FidlType) : Bool :=
  isPersistableTopLevelType ty &&
  !typeHasResourceOrHandle env tableLowerFuel [] ty &&
  typeFitsCodingLimits env tableLowerFuel [] ty

private def dedupNamedTypesAux (seen : List String) :
    List (String × FidlType) → List (String × FidlType)
  | [] => []
  | (n, ty) :: rest =>
    if seen.contains n then dedupNamedTypesAux seen rest
    else (n, ty) :: dedupNamedTypesAux (n :: seen) rest

private def dedupNamedTypes (tys : List (String × FidlType)) : List (String × FidlType) :=
  dedupNamedTypesAux [] tys

/-! ### Reachable Recursive Type Environment Collection -/

/-- Collect all `.ref` target names appearing inside `t` (structurally bounded by `fuel`). -/
private def collectTypeRefs : Nat → FidlType → List String
  | 0, _ => []
  | fuel + 1, t =>
    match t with
    | .ref name _ _ => [name]
    | .box inner => collectTypeRefs fuel inner
    | .vector e _ _ => collectTypeRefs fuel e
    | .array e _ => collectTypeRefs fuel e
    | .struct _ fs _ => fs.flatMap (fun f => collectTypeRefs fuel f.ty)
    | .table fs _ => fs.flatMap (fun f => collectTypeRefs fuel f.ty)
    | .union vs _ _ _ => vs.flatMap (fun v => collectTypeRefs fuel v.ty)
    | _ => []

private def dedupRefStringsAux (seen : List String) : List String → List String
  | [] => []
  | x :: xs =>
    if seen.contains x then dedupRefStringsAux seen xs
    else x :: dedupRefStringsAux (x :: seen) xs

/-- Structural BFS/DFS helper collecting reachable `FidlTypeEnv` entries.
    Deduplicates newly discovered references against themselves, `acc`, and the pending queue `rs`
    so each unique type name is enqueued at most once (preventing diamond blowup). -/
private def reachableTypeEnvAux (env : FidlTypeEnv) :
    Nat → List String → FidlTypeEnv → Except String FidlTypeEnv
  | 0, [], acc => .ok acc
  | 0, r :: _, _ => .error s!"recursive type environment traversal exceeded fuel at '{r}'"
  | _, [], acc => .ok acc
  | fuel + 1, r :: rs, acc =>
    if acc.any (·.1 == r) then
      reachableTypeEnvAux env fuel rs acc
    else
      match lookupTypeEnv env r with
      | none => .error s!"unknown recursive type reference '{r}' (missing from FidlTypeEnv)"
      | some (.ref inner _ _) =>
        .error s!"chained recursive type reference '{r}' -> '{inner}' is forbidden"
      | some ty =>
        let acc' := acc ++ [(r, ty)]
        let more := (dedupRefStringsAux [] (collectTypeRefs tableLowerFuel ty)).filter (fun n =>
          !acc'.any (·.1 == n) && !rs.contains n)
        reachableTypeEnvAux env fuel (rs ++ more) acc'

/-- Extend an already-resolved `baseEnv` with any additional `FidlTypeEnv` entries transitively
    reachable from `extraTypes` via `.ref`, preserving first-seen order. -/
private def extendReachableTypeEnv (extraTypes : List FidlType) (env : FidlTypeEnv)
    (baseEnv : FidlTypeEnv) : Except String FidlTypeEnv :=
  let initRefs := (dedupRefStringsAux [] (extraTypes.flatMap (collectTypeRefs tableLowerFuel))).filter
    (fun n => !baseEnv.any (·.1 == n))
  if initRefs.isEmpty then .ok baseEnv
  else reachableTypeEnvAux env (env.length + initRefs.length + tableLowerFuel) initRefs baseEnv

/-- Collect only the `FidlTypeEnv` entries transitively reachable from `methods` via `.ref`,
    preserving first-seen order and eliminating unreachable dead entries. -/
private def reachableTypeEnv (methods : List FidlMethod) (env : FidlTypeEnv) :
    Except String FidlTypeEnv :=
  let methodRefs : List String :=
    dedupRefStringsAux [] (methods.flatMap (fun m =>
      (match m.requestType with | some t => collectTypeRefs tableLowerFuel t | none => []) ++
      (match m.responseType with | some t => collectTypeRefs tableLowerFuel t | none => [])))
  if methodRefs.isEmpty then .ok []
  else reachableTypeEnvAux env (env.length + methodRefs.length + tableLowerFuel) methodRefs []

/-! ### Hash-Consed `CodingTable` Builder -/

/-- Pure functional builder state maintaining the flat node array, fill bitmask
    (distinguishing unfilled reserved recursive slots from concrete filled nodes),
    and the reserved target slot table `(name, targetIdx, expectedInlineSize)`. -/
private structure TableBuilder where
  nodes      : List CodingNode
  filled     : List Bool
  envTargets : List (String × Nat × Nat)

private def findFilledNodeAux (target : CodingNode) (idx : Nat) :
    List CodingNode → List Bool → Option Nat
  | [], _ | _, [] => none
  | n :: ns, f :: fs =>
    if f && n == target then some idx
    else findFilledNodeAux target (idx + 1) ns fs

/-- Intern a concrete `CodingNode`, reusing an existing identical filled node if present. -/
private def TableBuilder.intern (b : TableBuilder) (node : CodingNode) : Nat × TableBuilder :=
  match findFilledNodeAux node 0 b.nodes b.filled with
  | some idx => (idx, b)
  | none =>
    let idx := b.nodes.length
    (idx, { b with nodes := b.nodes ++ [node], filled := b.filled ++ [true] })

/-- Populate a previously reserved recursive target slot with its lowered concrete `CodingNode`. -/
private def TableBuilder.fillSlot (b : TableBuilder) (slot : Nat) (node : CodingNode) :
    TableBuilder :=
  { b with
    nodes := b.nodes.set slot node
    filled := b.filled.set slot true }

/-- Look up a recursive `.ref` target `(targetIdx, expectedInlineSize)` by schema name. -/
private def TableBuilder.lookupEnvTarget (b : TableBuilder) (name : String) :
    Option (Nat × Nat) :=
  match b.envTargets.find? (fun e => e.1 == name) with
  | some (_, idx, sz) => some (idx, sz)
  | none => none

/-- Check that an optional string/vector count bound fits in `u32`. -/
private def checkOptBound (ctx : String) : Option Nat → Except String Unit
  | none => .ok ()
  | some n =>
    if n < 2 ^ 32 then .ok ()
    else .error s!"{ctx}: length bound {n} exceeds u32::MAX"

/-- Structural helper: lower struct fields in order using a child-lowering callback. -/
private def lowerStructFieldsAux
    (recLower : TableBuilder → FidlType → Except String (CodingNode × TableBuilder))
    (bCur : TableBuilder) :
    List FidlField → Except String (List CodingFieldEntry × TableBuilder)
  | [] => .ok ([], bCur)
  | f :: rest =>
    match recLower bCur f.ty with
    | .error e => .error e
    | .ok (fNode, b1) =>
      let (fIdx, b2) := b1.intern fNode
      match lowerStructFieldsAux recLower b2 rest with
      | .error e => .error e
      | .ok (restEntries, b3) =>
        .ok ({ offset := f.offset, typeIdx := fIdx } :: restEntries, b3)

/-- Structural helper: lower table fields in order using a child-lowering callback. -/
private def lowerTableFieldsAux
    (recLower : TableBuilder → FidlType → Except String (CodingNode × TableBuilder))
    (bCur : TableBuilder) :
    List FidlTableField → Except String (List CodingOrdinalEntry × TableBuilder)
  | [] => .ok ([], bCur)
  | f :: rest =>
    match recLower bCur f.ty with
    | .error e => .error e
    | .ok (fNode, b1) =>
      let (fIdx, b2) := b1.intern fNode
      match lowerTableFieldsAux recLower b2 rest with
      | .error e => .error e
      | .ok (restEntries, b3) =>
        .ok ({ ordinal := f.ordinal, typeIdx := fIdx } :: restEntries, b3)

/-- Structural helper: lower union variants in order using a child-lowering callback. -/
private def lowerUnionVariantsAux
    (recLower : TableBuilder → FidlType → Except String (CodingNode × TableBuilder))
    (bCur : TableBuilder) :
    List FidlUnionVariant → Except String (List CodingOrdinalEntry × TableBuilder)
  | [] => .ok ([], bCur)
  | v :: rest =>
    let ord := v.ordinal.toNat
    if ord == 0 || ord ≥ 2 ^ 32 then
      .error s!"union: variant '{v.name}' ordinal {ord} must be in 1 .. 2^32 - 1"
    else
      match recLower bCur v.ty with
      | .error e => .error e
      | .ok (vNode, b1) =>
        let (vIdx, b2) := b1.intern vNode
        match lowerUnionVariantsAux recLower b2 rest with
        | .error e => .error e
        | .ok (restEntries, b3) =>
          .ok ({ ordinal := ord, typeIdx := vIdx } :: restEntries, b3)

/-- Lower a `FidlType` into its `CodingNode` representation, lowering all child types into `b`
    without yet interning the top-level node itself (allowing reserved recursive slots to be
    filled in place while regular nodes are interned). Structurally recursive on `fuel`
    (100% kernel-reducible). -/
private def lowerTypeToNode :
    Nat → TableBuilder → FidlType → Except String (CodingNode × TableBuilder)
  | 0, _, _ => .error "type nesting exceeded lowering fuel"
  | fuel + 1, b, ty =>
    match ty with
    | .prim p => .ok (.prim (normalizePrim p), b)
    | .string maxLen nullable =>
      match checkOptBound "string" maxLen with
      | .error e => .error e
      | .ok () => .ok (.string maxLen nullable, b)
    | .vector elem maxLen nullable =>
      match checkOptBound "vector" maxLen with
      | .error e => .error e
      | .ok () =>
        match lowerTypeToNode fuel b elem with
        | .error e => .error e
        | .ok (elemNode, b1) =>
          let (elemIdx, b2) := b1.intern elemNode
          .ok (.vector elemIdx maxLen nullable, b2)
    | .array elem count =>
      if count ≥ 2 ^ 32 then
        .error s!"array: element count {count} exceeds u32::MAX"
      else if count * elem.inlineSize ≥ 2 ^ 16 then
        .error s!"array: inline size {count * elem.inlineSize} exceeds u16::MAX"
      else
        match lowerTypeToNode fuel b elem with
        | .error e => .error e
        | .ok (elemNode, b1) =>
          let (elemIdx, b2) := b1.intern elemNode
          .ok (.array elemIdx count, b2)
    | .struct inlineSize fields isResource =>
      if inlineSize ≥ 2 ^ 16 then
        .error s!"struct: inline size {inlineSize} exceeds u16::MAX"
      else
        match lowerStructFieldsAux (lowerTypeToNode fuel) b fields with
        | .error e => .error e
        | .ok (cFields, b1) => .ok (.struct inlineSize cFields isResource, b1)
    | .table fields isResource =>
      match lowerTableFieldsAux (lowerTypeToNode fuel) b fields with
      | .error e => .error e
      | .ok (cFields, b1) => .ok (.table cFields isResource, b1)
    | .union variants flexible nullable isResource =>
      match lowerUnionVariantsAux (lowerTypeToNode fuel) b variants with
      | .error e => .error e
      | .ok (cVariants, b1) => .ok (.union cVariants flexible nullable isResource, b1)
    | .handle spec => .ok (.handle spec, b)
    | .strictEnum p members =>
      if p == .bool || p == .float32 || p == .float64 then
        .error "strictEnum: non-integer primitive is not a valid enum underlying type"
      else
        let p' := normalizePrim p
        let limit := 2 ^ (8 * p'.inlineSize)
        if !members.all (fun m => decide (m < limit)) then
          .error s!"strictEnum: member value exceeds 2^{8 * p'.inlineSize} - 1"
        else if members.length ≥ 2 ^ 32 then
          .error "strictEnum: member count exceeds u32::MAX"
        else
          .ok (.strictEnum p' members, b)
    | .strictBits p mask =>
      if p == .bool || p == .float32 || p == .float64 then
        .error "strictBits: non-integer primitive is not a valid bits underlying type"
      else
        let p' := normalizePrim p
        let limit := 2 ^ (8 * p'.inlineSize)
        if mask ≥ limit then
          .error s!"strictBits: mask {mask} exceeds 2^{8 * p'.inlineSize} - 1"
        else
          .ok (.strictBits p' mask, b)
    | .box inner =>
      match lowerTypeToNode fuel b inner with
      | .error e => .error e
      | .ok (innerNode, b1) =>
        let (innerIdx, b2) := b1.intern innerNode
        .ok (.box innerIdx, b2)
    | .ref name inlineSize align =>
      if align != 8 then
        .error s!"recursive ref '{name}': expected 8-byte alignment, got {align}"
      else
        match b.lookupEnvTarget name with
        | none =>
          .error s!"unknown recursive type reference '{name}' (missing from FidlTypeEnv)"
        | some (targetIdx, expectedSize) =>
          if expectedSize != inlineSize then
            .error s!"recursive ref '{name}': inlineSize {inlineSize} != target inlineSize {expectedSize}"
          else
            .ok (.ref targetIdx name inlineSize, b)

/-- Lower and intern an optional payload `FidlType` into `b`. -/
private def lowerOptPayload (b : TableBuilder) :
    Option FidlType → Except String (Option Nat × TableBuilder)
  | none => .ok (none, b)
  | some ty =>
    match lowerTypeToNode tableLowerFuel b ty with
    | .error e => .error e
    | .ok (node, b1) =>
      let (idx, b2) := b1.intern node
      .ok (some idx, b2)

/-- Lower a list of `FidlMethod`s into `CodingMethodEntry`s against `b`. -/
private def lowerMethodEntries (b : TableBuilder) :
    List FidlMethod → Except String (List CodingMethodEntry × TableBuilder)
  | [] => .ok ([], b)
  | m :: rest =>
    match lowerOptPayload b m.requestType with
    | .error e => .error s!"method '{m.name}' request: {e}"
    | .ok (reqIdx, b1) =>
      match lowerOptPayload b1 m.responseType with
      | .error e => .error s!"method '{m.name}' response: {e}"
      | .ok (respIdx, b2) =>
        let entry : CodingMethodEntry := {
          ordinal := m.ordinal
          strict := m.strict
          hasRequest := m.hasRequest
          hasResponse := m.hasResponse
          requestIdx := reqIdx
          responseIdx := respIdx
        }
        match lowerMethodEntries b2 rest with
        | .error e => .error e
        | .ok (entries, b3) => .ok (entry :: entries, b3)

/-- Populate all reserved recursive target slots `0 .. env.length - 1` in `b`. -/
private def fillEnvSlots (b : TableBuilder) (slot : Nat) :
    FidlTypeEnv → Except String TableBuilder
  | [] => .ok b
  | (name, ty) :: rest =>
    match lowerTypeToNode tableLowerFuel b ty with
    | .error e => .error s!"recursive type '{name}': {e}"
    | .ok (node, b1) =>
      let b2 := b1.fillSlot slot node
      fillEnvSlots b2 (slot + 1) rest

/-- Build the initial `envTargets` metadata `(name, slotIdx, inlineSize)` for `env`. -/
private def buildEnvTargets (slot : Nat) : FidlTypeEnv → List (String × Nat × Nat)
  | [] => []
  | (name, ty) :: rest => (name, slot, ty.inlineSize) :: buildEnvTargets (slot + 1) rest

/-! ### Public Lowering & Compilation Entry Points -/

/-- Diagnose why `tbl.isWellFormedIn typeEnv && tbl.fitsWalkStack` returned `false` with a
    human-readable error message. -/
private def diagnoseIllFormed (tbl : CodingTable) (typeEnv : FidlTypeEnv := []) : String :=
  if !(tbl.nodes.length < 0xffffffff) then
    s!"coding table has too many nodes ({tbl.nodes.length})"
  else if !(tbl.methods.length < 2 ^ 32) then
    s!"coding table has too many methods ({tbl.methods.length})"
  else if !(tbl.encodedBlobLen < 0xffffffff) then
    s!"coding table word blob exceeds u32::MAX ({tbl.encodedBlobLen} words)"
  else if !tbl.isWellFormed then
    if (List.range tbl.nodes.length).any (fun idx => !tbl.isNodeInlineAcyclic idx) then
      "coding table contains an inline cycle"
    else
      "coding table failed static node/method well-formedness check"
  else if !tbl.isRefEnvConsistent (tbl.nodes.length + 1) typeEnv then
    "coding table failed recursive .ref environment consistency check"
  else if !tbl.fitsWalkStack then
    match tbl.maxStackFrames with
    | some d =>
      s!"coding table exceeds WalkStack capacity ({d} > {codingMaxWalkStack} frames)"
    | none =>
      "coding table exceeds inline-depth limit"
  else
    "coding table failed static node/method well-formedness check"

/-- Pair each protocol method in `protocols` with its protocol name. -/
private def flattenProtocolMethods (protocols : List FidlProtocol) :
    List (String × FidlMethod) :=
  protocols.flatMap (fun p => p.methods.map (fun m => (p.name, m)))

private def dedupProtoMethodsAux (seen : List (BitVec 64)) :
    List (String × FidlMethod) → List (String × FidlMethod)
  | [] => []
  | (pn, m) :: rest =>
    if seen.contains m.ordinal then dedupProtoMethodsAux seen rest
    else (pn, m) :: dedupProtoMethodsAux (m.ordinal :: seen) rest

/-- Deduplicate `(protocolName, FidlMethod)` pairs by method ordinal, preserving first occurrence
    (matching `dedupMethodsByOrdinal` and `List.find?` dispatch semantics). -/
private def dedupProtoMethodsByOrdinal (ms : List (String × FidlMethod)) :
    List (String × FidlMethod) :=
  dedupProtoMethodsAux [] ms

/-- Resolve a `CodingMethodEntry` into a `CompiledMethod` using precomputed word offsets. -/
private def resolveCompiledMethod (tbl : CodingTable) (offsets : List Nat)
    (protoName : String) (m : FidlMethod) (entry : CodingMethodEntry) : CompiledMethod :=
  let resolveOpt : Option Nat → Option CodingWord
    | none => none
    | some idx => (tbl.resolveWordOffset offsets idx).map (BitVec.ofNat 32)
  { protocolName := protoName
    method := m
    entry := entry
    requestRootIdx := resolveOpt entry.requestIdx
    responseRootIdx := resolveOpt entry.responseIdx }

private def buildAllProtoCompiled (tbl : CodingTable) (offsets : List Nat)
    (deduped : List (String × FidlMethod)) :
    List (String × FidlMethod) → Except String (List CompiledMethod)
  | [] => .ok []
  | (pn, m) :: rest =>
    match deduped.find? (fun (_, dm) => dm.ordinal == m.ordinal),
          tbl.methods.find? (fun e => e.ordinal == m.ordinal) with
    | some (firstPn, dm), some entry =>
      if !methodWireShapeEquiv dm m then
        .error s!"conflicting duplicate ordinal for '{pn}.{m.name}' vs '{firstPn}.{dm.name}'"
      else
        match buildAllProtoCompiled tbl offsets deduped rest with
        | .error e => .error e
        | .ok restCompiled =>
          .ok (resolveCompiledMethod tbl offsets pn m entry :: restCompiled)
    | _, _ => .error s!"internal error: missing compiled entry for '{pn}.{m.name}'"

/-- Append and populate newly discovered recursive `FidlTypeEnv` slots at the end of `b`,
    preserving all existing node indices `0 .. b.nodes.length - 1`. -/
private def extendBuilderWithEnv (b : TableBuilder) (extraEnv : FidlTypeEnv) :
    Except String TableBuilder :=
  if extraEnv.isEmpty then .ok b
  else
    let startSlot := b.nodes.length
    let k := extraEnv.length
    let bReserved : TableBuilder := {
      nodes := b.nodes ++ List.replicate k (.prim .uint8)
      filled := b.filled ++ List.replicate k false
      envTargets := b.envTargets ++ buildEnvTargets startSlot extraEnv
    }
    fillEnvSlots bReserved startSlot extraEnv

/-- Lower a list of persistable `(name, FidlType)` pairs in batch against `b`. -/
private def lowerPersistTypesBatch (b : TableBuilder) :
    List (String × FidlType) → Except String (List (String × FidlType × Nat) × TableBuilder)
  | [] => .ok ([], b)
  | (name, ty) :: rest =>
    match lowerTypeToNode tableLowerFuel b ty with
    | .error e => .error e
    | .ok (node, b1) =>
      let (idx, b2) := b1.intern node
      match lowerPersistTypesBatch b2 rest with
      | .error e => .error e
      | .ok (restItems, b3) => .ok ((name, ty, idx) :: restItems, b3)

/-- Fallback one-by-one admission of persistable named types onto an already well-formed
    `(b, curEnv)`, rolling back any individual candidate (and its extra recursive env slots)
    that fails lowering or causes `isWellFormedIn env` (such as `WalkStack <= 100`) to fail. -/
private def admitWellFormedPersistTypes (entries : List CodingMethodEntry) (env : FidlTypeEnv)
    (b : TableBuilder) (curEnv : FidlTypeEnv) :
    List (String × FidlType) → List (String × FidlType × Nat) × TableBuilder × FidlTypeEnv
  | [] => ([], b, curEnv)
  | (name, ty) :: rest =>
    match extendReachableTypeEnv [ty] env curEnv with
    | .error _ => admitWellFormedPersistTypes entries env b curEnv rest
    | .ok nextEnv =>
      let extraEnv := nextEnv.drop curEnv.length
      match extendBuilderWithEnv b extraEnv with
      | .error _ => admitWellFormedPersistTypes entries env b curEnv rest
      | .ok bEnv =>
        match lowerTypeToNode tableLowerFuel bEnv ty with
        | .error _ => admitWellFormedPersistTypes entries env b curEnv rest
        | .ok (node, b1) =>
          let (idx, b2) := b1.intern node
          let candTbl : CodingTable := { nodes := b2.nodes, methods := entries }
          if candTbl.isWellFormedIn env && candTbl.fitsWalkStack then
            let (restItems, b3, finEnv) := admitWellFormedPersistTypes entries env b2 nextEnv rest
            ((name, ty, idx) :: restItems, b3, finEnv)
          else
            admitWellFormedPersistTypes entries env b curEnv rest

/-- Lower protocol `methods` together with persistable named `types` without the final
    top-level `isWellFormedIn` check. Isolates `persistCands` lowering and recursive
    environment extension strictly after `baseTbl` so an oversized or deep unused named
    type in `types` never aborts protocol coding-table compilation. -/
private def lowerSchemaToCodingTableRaw (methods : List FidlMethod)
    (types : List (String × FidlType)) (typeEnv : FidlTypeEnv := []) :
    Except String (CodingTable × List (String × FidlType × Nat) × FidlTypeEnv) :=
  match reachableTypeEnv methods typeEnv with
  | .error e => .error e
  | .ok methodReachEnv =>
    let k0 := methodReachEnv.length
    let initBuilder : TableBuilder := {
      nodes := List.replicate k0 (.prim .uint8)
      filled := List.replicate k0 false
      envTargets := buildEnvTargets 0 methodReachEnv
    }
    match fillEnvSlots initBuilder 0 methodReachEnv with
    | .error e => .error e
    | .ok b1 =>
      match lowerMethodEntries b1 methods with
      | .error e => .error e
      | .ok (entries, b2) =>
        let baseTbl : CodingTable := { nodes := b2.nodes, methods := entries }
        let persistCands :=
          dedupNamedTypes (types.filter (fun (_, ty) => isPersistableCodingType typeEnv ty))
        if persistCands.isEmpty || !(baseTbl.isWellFormedIn typeEnv && baseTbl.fitsWalkStack) then
          .ok (baseTbl, [], methodReachEnv)
        else
          let batchAttempt : Option (List (String × FidlType × Nat) × TableBuilder × FidlTypeEnv) :=
            match extendReachableTypeEnv (persistCands.map (·.2)) typeEnv methodReachEnv with
            | .error _ => none
            | .ok batchEnv =>
              let extraEnv := batchEnv.drop methodReachEnv.length
              match extendBuilderWithEnv b2 extraEnv with
              | .error _ => none
              | .ok bEnv =>
                match lowerPersistTypesBatch bEnv persistCands with
                | .error _ => none
                | .ok (batchTypes, bAll) =>
                  let tblAll : CodingTable := { nodes := bAll.nodes, methods := entries }
                  if tblAll.isWellFormedIn typeEnv && tblAll.fitsWalkStack then
                    some (batchTypes, bAll, batchEnv)
                  else none
          let (rawTypes, bFinal, finalReachEnv) :=
            match batchAttempt with
            | some okBatch => okBatch
            | none => admitWellFormedPersistTypes entries typeEnv b2 methodReachEnv persistCands
          .ok ({ nodes := bFinal.nodes, methods := entries }, rawTypes, finalReachEnv)

/-- Lower protocol `methods` together with persistable named `types` into a statically verified
    `WellFormed` and `fitsWalkStack` `CodingTable`, returning `(table, loweredTypes, reachableEnv)`. -/
private def lowerSchemaToCodingTable (methods : List FidlMethod)
    (types : List (String × FidlType)) (typeEnv : FidlTypeEnv := []) :
    Except String (CodingTable × List (String × FidlType × Nat) × FidlTypeEnv) :=
  match lowerSchemaToCodingTableRaw methods types typeEnv with
  | .error e => .error e
  | .ok (tbl, rawTypes, reachEnv) =>
    if tbl.isWellFormedIn typeEnv && tbl.fitsWalkStack then
      .ok (tbl, rawTypes, reachEnv)
    else
      .error (diagnoseIllFormed tbl typeEnv)

/-- Lower a `List FidlMethod` and recursive `FidlTypeEnv` directly into a `CodingTable`
    without running the final `CodingTable.isWellFormed` check. -/
def lowerMethodsToCodingTableRaw (methods : List FidlMethod) (typeEnv : FidlTypeEnv := []) :
    Except String CodingTable :=
  (lowerSchemaToCodingTableRaw methods [] typeEnv).map (·.1)

/-- Lower a `List FidlMethod` and recursive `FidlTypeEnv` into a statically verified
    `WellFormed` `CodingTable` consistent with `typeEnv`. -/
def lowerMethodsToCodingTable (methods : List FidlMethod) (typeEnv : FidlTypeEnv := []) :
    Except String CodingTable :=
  match lowerSchemaToCodingTable methods [] typeEnv with
  | .error e => .error e
  | .ok (tbl, _, _) => .ok tbl

/-- Compile a `LibrarySchema` into a verified `CompiledCodingTable` carrying its `CodingTable`,
    exact `encodeBlob`, per-protocol and library-wide compiled methods, persistable named-type
    roots, `denoteFuel`, and `typeDenoteFuel`. -/
def compileLibrarySchema (schema : LibrarySchema) : Except String CompiledCodingTable :=
  let allProtoMethods := flattenProtocolMethods schema.protocols
  let deduped := dedupProtoMethodsByOrdinal allProtoMethods
  let expectedMethods := deduped.map (·.2)
  let fuel := recommendedDenoteFuel expectedMethods
  match lowerSchemaToCodingTable expectedMethods schema.types schema.typeEnv with
  | .error e => .error e
  | .ok (tbl, rawTypes, reachEnv) =>
    if !tbl.denotesMethods fuel expectedMethods then
      .error s!"internal error: compiled coding table for '{schema.name}' failed denotesMethods check"
    else
      let offsets := tbl.nodeWordOffsets
      let blob := tbl.encodeBlob
      let libCompiled := (deduped.zip tbl.methods).map (fun ((pn, m), entry) =>
        resolveCompiledMethod tbl offsets pn m entry)
      let compiledTypes : List CompiledType := rawTypes.filterMap (fun (tName, ty, nIdx) =>
        (tbl.resolveWordOffset offsets nIdx).map (fun wOff => {
          typeName := tName
          ty := ty
          nodeIdx := nIdx
          rootIdx := BitVec.ofNat 32 wOff
        }))
      let typeFuel := recommendedTypeDenoteFuel (compiledTypes.map (·.ty))
      if !denotesCompiledTypes typeFuel tbl compiledTypes then
        .error s!"internal error: compiled coding table for '{schema.name}' failed denotesCompiledTypes check"
      else
        match buildAllProtoCompiled tbl offsets deduped allProtoMethods with
        | .error e => .error e
        | .ok protoCompiled =>
          .ok {
            libraryName := schema.name
            table := tbl
            blob := blob
            libraryMethods := libCompiled
            protocolMethods := protoCompiled
            compiledTypes := compiledTypes
            schemaTypeNames := schema.types.map (·.1)
            denoteFuel := fuel
            typeDenoteFuel := typeFuel
            typeEnv := reachEnv
          }

/-- End-to-end compilation from a parsed `fidlc` `IrLibrary`: validates layout hints from first
    principles, lowers to trusted schema descriptors, collects recursive `FidlTypeEnv`, and
    compiles to a verified `CompiledCodingTable`. -/
def compileIrLibrary (lib : IrLibrary) : Except String CompiledCodingTable :=
  match validateLayoutHints lib with
  | .error e => .error e
  | .ok () =>
    match lowerIrToSchema lib with
    | .error e => .error e
    | .ok (protos, types) =>
      let env := collectTypeEnv lib protos types
      compileLibrarySchema {
        name := lib.name
        protocols := protos
        types := types
        typeEnv := env
      }

/-! ### Pure-Kernel Compiler Soundness Theorems -/

private theorem lowerSchemaToCodingTable_wellFormed {ms : List FidlMethod}
    {tys : List (String × FidlType)} {env : FidlTypeEnv}
    {tbl : CodingTable} {rawTypes : List (String × FidlType × Nat)} {reachEnv : FidlTypeEnv}
    (h : lowerSchemaToCodingTable ms tys env = .ok (tbl, rawTypes, reachEnv)) :
    tbl.WellFormed env ∧ tbl.fitsWalkStack = true := by
  unfold lowerSchemaToCodingTable at h
  cases hraw : lowerSchemaToCodingTableRaw ms tys env with
  | error _ => simp [hraw] at h
  | ok p =>
    rcases p with ⟨t, rt, re⟩
    simp only [hraw] at h
    split at h
    · rename_i hwf
      injection h with hEq
      cases hEq
      obtain ⟨hwfIn, hstack⟩ := Bool.and_eq_true _ _ |>.mp hwf
      unfold CodingTable.isWellFormedIn at hwfIn
      exact ⟨Bool.and_eq_true _ _ |>.mp hwfIn, hstack⟩
    · simp at h

/-- Any `CodingTable` returned by `lowerMethodsToCodingTable` is guaranteed `WellFormed`
    against `env`. -/
theorem lowerMethodsToCodingTable_wellFormed {ms : List FidlMethod} {env : FidlTypeEnv}
    {tbl : CodingTable} (h : lowerMethodsToCodingTable ms env = .ok tbl) :
    tbl.WellFormed env := by
  unfold lowerMethodsToCodingTable at h
  cases hlow : lowerSchemaToCodingTable ms [] env with
  | error _ => simp [hlow] at h
  | ok res =>
    rcases res with ⟨t, _, _⟩
    simp only [hlow, Except.ok.injEq] at h
    subst h
    exact (lowerSchemaToCodingTable_wellFormed hlow).1

private theorem compileLibrarySchema_ok_inv {schema : LibrarySchema} {c : CompiledCodingTable}
    (h : compileLibrarySchema schema = .ok c) :
    let expected := (dedupProtoMethodsByOrdinal (flattenProtocolMethods schema.protocols)).map (·.2)
    ∃ rawTypes reachEnv,
      lowerSchemaToCodingTable expected schema.types schema.typeEnv =
        .ok (c.table, rawTypes, reachEnv) ∧
      c.blob = c.table.encodeBlob ∧
      c.table.denotesMethods c.denoteFuel expected = true ∧
      denotesCompiledTypes c.typeDenoteFuel c.table c.compiledTypes = true := by
  unfold compileLibrarySchema at h
  dsimp only at h
  cases hlow : lowerSchemaToCodingTable
      ((dedupProtoMethodsByOrdinal (flattenProtocolMethods schema.protocols)).map (·.2))
      schema.types schema.typeEnv with
  | error _ => simp [hlow] at h
  | ok res =>
    rcases res with ⟨tbl, rawTypes, reachEnv⟩
    simp only [hlow] at h
    split at h
    · simp at h
    · rename_i hden
      split at h
      · simp at h
      · rename_i htden
        split at h
        · simp at h
        · injection h with hEq
          subst hEq
          exact ⟨rawTypes, reachEnv, hlow, rfl, by simpa using hden, by simpa using htden⟩

/-- Any `CompiledCodingTable` returned by `compileLibrarySchema` is `WellFormed`
    against `schema.typeEnv`. -/
theorem compileLibrarySchema_wellFormed {schema : LibrarySchema} {c : CompiledCodingTable}
    (h : compileLibrarySchema schema = .ok c) :
    c.table.WellFormed schema.typeEnv := by
  rcases compileLibrarySchema_ok_inv h with ⟨_, _, hlow, _, _, _⟩
  exact (lowerSchemaToCodingTable_wellFormed hlow).1

/-- Any `CompiledCodingTable` returned by `compileLibrarySchema` satisfies `fitsWalkStack`. -/
theorem compileLibrarySchema_fitsWalkStack {schema : LibrarySchema} {c : CompiledCodingTable}
    (h : compileLibrarySchema schema = .ok c) :
    c.table.fitsWalkStack = true := by
  rcases compileLibrarySchema_ok_inv h with ⟨_, _, hlow, _, _, _⟩
  exact (lowerSchemaToCodingTable_wellFormed hlow).2

/-- The cached `blob` of a `CompiledCodingTable` is always definitionally `c.table.encodeBlob`. -/
theorem compileLibrarySchema_blob_eq {schema : LibrarySchema} {c : CompiledCodingTable}
    (h : compileLibrarySchema schema = .ok c) :
    c.blob = c.table.encodeBlob :=
  (compileLibrarySchema_ok_inv h).choose_spec.choose_spec.2.1

/-- Any `CompiledCodingTable` returned by `compileLibrarySchema` satisfies `denotesMethods`
    over its ordinal-deduplicated schema method list at `c.denoteFuel`. -/
theorem compileLibrarySchema_denotes {schema : LibrarySchema} {c : CompiledCodingTable}
    (h : compileLibrarySchema schema = .ok c) :
    c.table.denotesMethods c.denoteFuel
      ((dedupProtoMethodsByOrdinal (flattenProtocolMethods schema.protocols)).map (·.2)) = true :=
  (compileLibrarySchema_ok_inv h).choose_spec.choose_spec.2.2.1

/-- Every compiled persistable type root in `c.compiledTypes` resolves to `ct.rootIdx` in
    `c.table` and denotes `ct.ty` up to `wireShapeEquiv` at `c.typeDenoteFuel`. -/
theorem compileLibrarySchema_types_denote {schema : LibrarySchema} {c : CompiledCodingTable}
    (h : compileLibrarySchema schema = .ok c) :
    denotesCompiledTypes c.typeDenoteFuel c.table c.compiledTypes = true :=
  (compileLibrarySchema_ok_inv h).choose_spec.choose_spec.2.2.2

end FidlgenCurry.Codegen.CodingTable
