/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/
import sdk.vx.tcb.fidl.Wire
import sdk.vx.tcb.fidl.Schema
import sdk.vx.specs.fidl.WirePredicates

/-!
# FIDL v2 Coding-Table AST, Denotation & `vx_fidl_walk` Wire Format (`role = "proof"`)

Architecture-neutral coding-table representation, denotational semantics (`CodingTable.denote`),
exact `vx_fidl_walk` `[u32]` `.rodata` encoding (`CodingTable.encodeBlob`), static structural
well-formedness invariants (`CodingTable.WellFormed`), and the separate `vx_fidl_walk`
frame-stack capacity predicate (`CodingTable.fitsWalkStack`) for table-driven FIDL validation.

Each generated FIDL library emits:
1. A flat relocation-free `.rodata` `static CODING_TABLE: [u32; N]` word stream consumed directly
   by `vx_fidl_walk::validate` and `vx_fidl_walk::validate_transactional` (matching
   `sdk/vx/vx_fidl_wire/src/walk/format.rs` 1-to-1: packed `(inline_size << 16) | (flags << 8) | op`
   header words, explicit struct pad ops + non-trivial fields, dense 1-based table/union arrays
   with `TYPE_UNKNOWN`, member-list strict enums split by width, `OP_TRIVIAL` / `OP_TRIVIAL_VECTOR`,
   raw word-offset references, and `Option<u32>` payload root offsets);
2. Its Lean twin (`CodingTable`) whose denotation `CodingTable.denote` matches the library's
   trusted `Sdk.Vx.Tcb.Fidl.Schema` descriptors (checkable by `decide`) and whose
   `CodingTable.encodeBlob` produces the exact `[u32]` slice.

### Recursion & Totality Rationale (Structural / `Nat`-Fuel Recursion vs. `decreasing_by`)
1. **Kernel definitional reduction (`rfl` / `decide +kernel`):** Well-founded recursion
   (`decreasing_by` / `WellFounded.fix`) embeds `Acc.rec` proof terms that stall or blow up
   during Lean kernel definitional reduction when generated FIDL libraries discharge
   `tbl.isWellFormed = true` and `tbl.denotesMethods ... = true` by `decide`. Structural
   recursion on `List` or an explicit `Nat` step bound compiles directly to primitive recursors.
2. **Potentially cyclic flat-indexed node graphs:** A `CodingTable` stores type nodes in a flat
   0-indexed array (`tbl.nodes[idx]?`), where child indices (`elemIdx`, `typeIdx`, `innerIdx`,
   `targetIdx`) and `FidlTypeEnv` `.ref` targets can form arbitrary cycles prior to establishing
   `CodingTable.WellFormed`. Total evaluators over `tbl.nodes[idx]?` (`denoteType`,
   `nodeInlineSizeAux`, `isTrivialNodeAux`, `codingNodeInlineSummaryAux`,
   `codingNodeFuelSummaryAux`) therefore genuinely require a `Nat` step bound.

All recursive functions terminate structurally on `Nat` or `List` -- zero tactics,
zero `decreasing_by`, zero architecture-specific imports.
-/

namespace FidlgenCurry.Codegen.CodingTable

open Sdk.Vx.Tcb.Fidl.Wire
open Sdk.Vx.Tcb.Fidl.Schema
open Sdk.Vx.Specs.Fidl

/-! ## 1. `vx_fidl_walk` Format Constants & Header Helpers -/

/-- One 32-bit word in a flat `.rodata` coding table (`static CODING_TABLE: [u32; N]`). -/
abbrev CodingWord := BitVec 32

/-- Flat 32-bit word array representing a compiled `.rodata` coding table. -/
abbrev CodingBlob := List CodingWord

/-- Maximum FIDL v2 out-of-line recursion depth (`vx_fidl_walk::MAX_OOL_DEPTH = 32`). -/
def codingMaxOolDepth : Nat := 32

/-- Explicit `vx_fidl_walk` frame-stack capacity (`WalkStack` `MAX_STACK = 100`). -/
def codingMaxWalkStack : Nat := 100

/-- Strict upper bound on known table ordinals (`u16::MAX = 65535`, matching `enter_table`). -/
def codingMaxTableKnown : Nat := 65535

/-- Sentinel word (`0xffffffff`) indicating an unknown/reserved table or union ordinal
    (`vx_fidl_walk::TYPE_UNKNOWN`) or unbounded string/vector length (`u32::MAX`). -/
def codingTypeUnknown : CodingWord := 0xffffffff#32

/-- Type-header flag bit 0: value is nullable/optional (`vx_fidl_walk::FLAG_NULLABLE`). -/
def codingFlagNullable : Nat := 0x01

/-- Type-header flag bit 1: union is flexible (`vx_fidl_walk::FLAG_FLEXIBLE`). -/
def codingFlagFlexible : Nat := 0x02

/-- Struct-op high bit marking a zero-padding interval `(off, len)` rather than a field
    (`vx_fidl_walk::STRUCT_OP_PAD_BIT`). -/
def codingStructOpPadBit : CodingWord := 0x80000000#32

/-- `vx_fidl_walk` coding-table opcodes (`0..13`, matching `walk/format.rs` 1-to-1). -/
def codingOpTrivial       : Nat := 0
def codingOpBool          : Nat := 1
def codingOpStrictBits    : Nat := 2
def codingOpStrictEnum32  : Nat := 3
def codingOpStrictEnum64  : Nat := 4
def codingOpHandle        : Nat := 5
def codingOpString        : Nat := 6
def codingOpTrivialVector : Nat := 7
def codingOpVector        : Nat := 8
def codingOpArray         : Nat := 9
def codingOpStruct        : Nat := 10
def codingOpBox           : Nat := 11
def codingOpTable         : Nat := 12
def codingOpUnion         : Nat := 13

/-- Pack a `vx_fidl_walk` type header word `((inline_size << 16) | (flags << 8) | opcode)`,
    matching `vx_fidl_walk::type_header`. -/
def codingTypeHeader (opcode flags inlineSize : Nat) : CodingWord :=
  BitVec.ofNat 32 (((inlineSize % 2 ^ 16) * 2 ^ 16) + ((flags % 2 ^ 8) * 2 ^ 8) + (opcode % 2 ^ 8))

/-- Pack a struct zero-padding op word (`STRUCT_OP_PAD_BIT | (offset & 0x7fff_ffff)`),
    matching `vx_fidl_walk::struct_pad_op`. -/
def codingStructPadOp (offset : Nat) : CodingWord :=
  codingStructOpPadBit ||| BitVec.ofNat 32 (offset % 2 ^ 31)

/-- Encode an optional string/vector bound as a single `u32` word (`none` → `u32::MAX`,
    which matches `Wire.maxVectorCount = 0xffffffff`). -/
def encodeMaxCount : Option Nat → CodingWord
  | none => codingTypeUnknown
  | some n => BitVec.ofNat 32 n

/-- Encode a 64-bit natural number as two little-endian `u32` words `[lo, hi]`. -/
def encodeNatU64Words (n : Nat) : List CodingWord :=
  [BitVec.ofNat 32 n, BitVec.ofNat 32 (n / 2 ^ 32)]

/-! ## 2. Coding-Table Node & Table AST -/

/-- Struct field entry inside a `CodingNode.struct` descriptor (`offset`, child `typeIdx`). -/
structure CodingFieldEntry where
  offset  : Nat
  typeIdx : Nat
  deriving DecidableEq, Repr

/-- Ordinal-indexed member entry inside a `CodingNode.table` or `CodingNode.union` descriptor. -/
structure CodingOrdinalEntry where
  ordinal : Nat
  typeIdx : Nat
  deriving DecidableEq, Repr

/-- Lowered `OP_STRUCT` operation emitted into the `[u32]` word stream: either a
    zero-padding interval `(offset, len)` or a non-trivial child field `(offset, typeIdx)`. -/
inductive CodingStructOp where
  | pad (offset len : Nat)
  | field (offset typeIdx : Nat)
  deriving DecidableEq, Repr

/-- Flat-indexed FIDL v2 coding-table type node. Child types are referenced by 0-based
    index into `CodingTable.nodes`, eliminating pointer-chasing and supporting recursive
    type graphs cleanly under explicit fuel. -/
inductive CodingNode where
  | prim (p : FidlPrimType)
  | string (maxLen : Option Nat) (nullable : Bool)
  | vector (elemIdx : Nat) (maxLen : Option Nat) (nullable : Bool)
  | array (elemIdx : Nat) (count : Nat)
  | struct (inlineSize : Nat) (fields : List CodingFieldEntry) (isResource : Bool)
  | table (fields : List CodingOrdinalEntry) (isResource : Bool := false)
  | union (variants : List CodingOrdinalEntry) (flexible : Bool) (nullable : Bool)
      (isResource : Bool := false)
  | handle (spec : FidlHandleSpec)
  /-- Strict enum over integer primitive `p`: `members` are raw zero-extended unsigned bit
      patterns `< 2^(8 * p.inlineSize)`, matching `Schema.FidlType.strictEnum` and
      `OP_STRICT_ENUM32`/`OP_STRICT_ENUM64`. -/
  | strictEnum (p : FidlPrimType) (members : List Nat)
  | strictBits (p : FidlPrimType) (mask : Nat)
  | box (innerIdx : Nat)
  /-- Recursive reference to node `targetIdx` inside `CodingTable.nodes`, carrying
      its schema type name `name` (for `FidlType.ref` denotation) and `inlineSize`.
      Emits 0 words in `encodeBlob`; references to a `.ref` node resolve directly to
      `targetIdx`'s word offset in the `[u32]` table. -/
  | ref (targetIdx : Nat) (name : String) (inlineSize : Nat)
  deriving DecidableEq, Repr

/-- Coding-table entry for one FIDL protocol method (held in Lean for `denote` and
    `Option<u32>` root-offset lookup; not embedded into `encodeBlob` since
    `vx_fidl_walk::validate_transactional` takes `(root_idx, two_way, flexible, ordinal)`
    directly). -/
structure CodingMethodEntry where
  ordinal      : BitVec 64
  strict       : Bool
  hasRequest   : Bool
  hasResponse  : Bool
  requestIdx   : Option Nat
  responseIdx  : Option Nat
  deriving DecidableEq, Repr

/-- Complete coding table for a FIDL library: a table of indexed type nodes plus
    method dispatch metadata for request and response/event validation. -/
structure CodingTable where
  nodes   : List CodingNode
  methods : List CodingMethodEntry
  deriving DecidableEq, Repr

/-! ## 3. Denotational Semantics (`CodingTable.denote`) -/

/-- Helper: resolve a list of `CodingFieldEntry`s using a child-denotation callback. -/
def denoteCodingFields (den : Nat → Option FidlType) :
    List CodingFieldEntry → Option (List FidlField)
  | [] => some []
  | e :: rest =>
    match den e.typeIdx, denoteCodingFields den rest with
    | some ty, some fs => some ({ name := "", ty := ty, offset := e.offset } :: fs)
    | _, _ => none

/-- Helper: resolve a list of `CodingOrdinalEntry`s as table fields. -/
def denoteCodingTableFields (den : Nat → Option FidlType) :
    List CodingOrdinalEntry → Option (List FidlTableField)
  | [] => some []
  | e :: rest =>
    match den e.typeIdx, denoteCodingTableFields den rest with
    | some ty, some fs => some ({ ordinal := e.ordinal, name := "", ty := ty } :: fs)
    | _, _ => none

/-- Helper: resolve a list of `CodingOrdinalEntry`s as union variants. -/
def denoteCodingUnionVariants (den : Nat → Option FidlType) :
    List CodingOrdinalEntry → Option (List FidlUnionVariant)
  | [] => some []
  | e :: rest =>
    match den e.typeIdx, denoteCodingUnionVariants den rest with
    | some ty, some vs =>
      some ({ ordinal := BitVec.ofNat 64 e.ordinal, name := "", ty := ty } :: vs)
    | _, _ => none

/-- Fuel-bounded denotation of `tbl.nodes[idx]?` as a trusted `FidlType` (with erased
    field/variant names, which wire validation is invariant under via `wireShapeEquiv`). -/
def CodingTable.denoteType (tbl : CodingTable) : Nat → Nat → Option FidlType
  | 0, _ => none
  | fuel + 1, idx =>
    match tbl.nodes[idx]? with
    | none => none
    | some node =>
      match node with
      | .prim p => some (.prim p)
      | .string maxLen nullable => some (.string maxLen nullable)
      | .vector elemIdx maxLen nullable =>
        match tbl.denoteType fuel elemIdx with
        | some elemTy => some (.vector elemTy maxLen nullable)
        | none => none
      | .array elemIdx count =>
        match tbl.denoteType fuel elemIdx with
        | some elemTy => some (.array elemTy count)
        | none => none
      | .struct inlineSize fields isResource =>
        match denoteCodingFields (tbl.denoteType fuel) fields with
        | some fs => some (.struct inlineSize fs isResource)
        | none => none
      | .table fields isResource =>
        match denoteCodingTableFields (tbl.denoteType fuel) fields with
        | some fs => some (.table fs isResource)
        | none => none
      | .union variants flexible nullable isResource =>
        match denoteCodingUnionVariants (tbl.denoteType fuel) variants with
        | some vs => some (.union vs flexible nullable isResource)
        | none => none
      | .handle spec => some (.handle spec)
      | .strictEnum p members => some (.strictEnum p members)
      | .strictBits p mask => some (.strictBits p mask)
      | .box innerIdx =>
        match tbl.denoteType fuel innerIdx with
        | some innerTy => some (.box innerTy)
        | none => none
      | .ref _ name inlineSize => some (.ref name inlineSize 8)

/-- Resolve an optional payload type index (`none` = empty payload; `some i` = typed payload). -/
def CodingTable.denoteOptType (tbl : CodingTable) (fuel : Nat) :
    Option Nat → Option (Option FidlType)
  | none => some none
  | some idx =>
    match tbl.denoteType fuel idx with
    | some ty => some (some ty)
    | none => none

/-- Denote one `CodingMethodEntry` as a trusted `FidlMethod`. -/
def CodingTable.denoteMethod (tbl : CodingTable) (fuel : Nat)
    (entry : CodingMethodEntry) : Option FidlMethod :=
  match entry.hasRequest, entry.hasResponse, entry.requestIdx, entry.responseIdx with
  | true, false, reqIdx, none =>
    match tbl.denoteOptType fuel reqIdx with
    | some reqTy =>
      some {
        name := ""
        ordinal := entry.ordinal
        strict := entry.strict
        kind := .oneWay reqTy
      }
    | none => none
  | true, true, reqIdx, respIdx =>
    match tbl.denoteOptType fuel reqIdx, tbl.denoteOptType fuel respIdx with
    | some reqTy, some respTy =>
      some {
        name := ""
        ordinal := entry.ordinal
        strict := entry.strict
        kind := .twoWay reqTy respTy
      }
    | _, _ => none
  | false, true, none, respIdx =>
    match tbl.denoteOptType fuel respIdx with
    | some respTy =>
      some {
        name := ""
        ordinal := entry.ordinal
        strict := entry.strict
        kind := .event respTy
      }
    | none => none
  | _, _, _, _ => none

/-- Traverse a list of `CodingMethodEntry`s into `Option (List FidlMethod)`. -/
def CodingTable.denoteMethodList (tbl : CodingTable) (fuel : Nat) :
    List CodingMethodEntry → Option (List FidlMethod)
  | [] => some []
  | e :: rest =>
    match tbl.denoteMethod fuel e, tbl.denoteMethodList fuel rest with
    | some m, some ms => some (m :: ms)
    | _, _ => none

/-- Top-level coding-table denotation: resolves all method entries in `tbl` into
    trusted `FidlMethod` descriptors. -/
def CodingTable.denote (fuel : Nat) (tbl : CodingTable) : Option (List FidlMethod) :=
  tbl.denoteMethodList fuel tbl.methods

/-- Request-bearing methods denoted by `tbl`. -/
def CodingTable.denoteRequestMethods (fuel : Nat) (tbl : CodingTable) : Option (List FidlMethod) :=
  match tbl.denote fuel with
  | none => none
  | some ms => some (ms.filter (·.hasRequest))

/-- Response- or event-bearing methods denoted by `tbl`. -/
def CodingTable.denoteResponseMethods (fuel : Nat) (tbl : CodingTable) : Option (List FidlMethod) :=
  match tbl.denote fuel with
  | none => none
  | some ms => some (ms.filter (·.hasResponse))

/-- Wire-shape agreement between two `FidlMethod` descriptors (ignoring human-readable
    method/field/variant names, which have zero effect on wire validation). -/
def methodWireShapeEquiv (m1 m2 : FidlMethod) : Bool :=
  (m1.ordinal == m2.ordinal) &&
  (m1.strict == m2.strict) &&
  (m1.hasRequest == m2.hasRequest) &&
  (m1.hasResponse == m2.hasResponse) &&
  (match m1.requestType, m2.requestType with
   | none, none => true
   | some t1, some t2 => wireShapeEquiv t1 t2
   | _, _ => false) &&
  (match m1.responseType, m2.responseType with
   | none, none => true
   | some t1, some t2 => wireShapeEquiv t1 t2
   | _, _ => false)

/-- Pairwise wire-shape agreement between two method lists (decidable via `Bool` so
    per-library denotation theorems can be discharged directly by `decide`). -/
def methodListWireShapeEquiv : List FidlMethod → List FidlMethod → Bool
  | [], [] => true
  | m1 :: ms1, m2 :: ms2 => methodWireShapeEquiv m1 m2 && methodListWireShapeEquiv ms1 ms2
  | _, _ => false

/-- Decidable check that `CodingTable.denote fuel tbl` matches a list of schema methods
    up to `wireShapeEquiv`. -/
def CodingTable.denotesMethods (fuel : Nat) (tbl : CodingTable)
    (expected : List FidlMethod) : Bool :=
  match tbl.denote fuel with
  | none => false
  | some ms => methodListWireShapeEquiv ms expected

/-! ## 4. Static Node Size, Triviality, Struct Lowering & Leaf Classification -/

/-- Fuel-bounded inline byte size of `tbl.nodes[idx]?` (matches `FidlType.inlineSize`). -/
def CodingTable.nodeInlineSizeAux (tbl : CodingTable) : Nat → Nat → Option Nat
  | 0, _ => none
  | fuel + 1, idx =>
    match tbl.nodes[idx]? with
    | none => none
    | some node =>
      match node with
      | .prim p => some p.inlineSize
      | .string _ _ => some 16
      | .vector _ _ _ => some 16
      | .array elemIdx count => (tbl.nodeInlineSizeAux fuel elemIdx).map (count * ·)
      | .struct inlineSize _ _ => some inlineSize
      | .table _ _ => some 16
      | .union _ _ _ _ => some 16
      | .handle _ => some 4
      | .strictEnum p _ => some p.inlineSize
      | .strictBits p _ => some p.inlineSize
      | .box _ => some 8
      | .ref _ _ inlineSize => some inlineSize

/-- Inline byte size of `tbl.nodes[idx]?` using `tbl.nodes.length + 1` structural fuel. -/
def CodingTable.nodeInlineSize (tbl : CodingTable) (idx : Nat) : Option Nat :=
  tbl.nodeInlineSizeAux (tbl.nodes.length + 1) idx

/-- Helper: check that struct fields starting at `pos` cover `inlineSize` tightly with
    zero gap/tail padding and only fields satisfying `checkTriv`. -/
def isTrivialCodingStruct (tbl : CodingTable) (sizeFuel : Nat) (checkTriv : Nat → Bool)
    (inlineSize pos : Nat) : List CodingFieldEntry → Bool
  | [] => pos == inlineSize
  | f :: fs =>
    (pos == f.offset) &&
    match tbl.nodeInlineSizeAux sizeFuel f.typeIdx with
    | none => false
    | some fsz =>
      decide (f.offset + fsz ≤ inlineSize) &&
      checkTriv f.typeIdx &&
      isTrivialCodingStruct tbl sizeFuel checkTriv inlineSize (f.offset + fsz) fs

/-- Fuel-bounded triviality predicate for `tbl.nodes[idx]?`: returns `true` iff `idx`
    denotes a padding-free, non-resource, every-bit-pattern-valid FIDL type (non-bool
    primitive, array of trivial elements, or tightly packed value struct of trivial fields),
    matching `WirePredicates.isTrivialType`. -/
def CodingTable.isTrivialNodeAux (tbl : CodingTable) : Nat → Nat → Bool
  | 0, _ => false
  | fuel + 1, idx =>
    match tbl.nodes[idx]? with
    | none => false
    | some (.prim .bool) => false
    | some (.prim _) => true
    | some (.array elemIdx _) => tbl.isTrivialNodeAux fuel elemIdx
    | some (.struct inlineSize fields isResource) =>
      !isResource &&
        isTrivialCodingStruct tbl (tbl.nodes.length + 1) (tbl.isTrivialNodeAux fuel) inlineSize 0 fields
    | some _ => false

/-- Top-level triviality predicate for node `idx` in `tbl`. -/
def CodingTable.isTrivialNode (tbl : CodingTable) (idx : Nat) : Bool :=
  tbl.isTrivialNodeAux (tbl.nodes.length + 1) idx

/-- Resolve a 1-hop `.ref` node index to its concrete target node index. -/
def CodingTable.resolveNodeIdx (tbl : CodingTable) (idx : Nat) : Nat :=
  match tbl.nodes[idx]? with
  | some (.ref targetIdx _ _) => targetIdx
  | _ => idx

/-- Whether node `idx` lowers to a `vx_fidl_walk` leaf opcode (`op ≤ OP_TRIVIAL_VECTOR`,
    requiring zero `WalkStack` frame pushes). -/
def CodingTable.isLeafEncoded (tbl : CodingTable) (idx : Nat) : Bool :=
  let i := tbl.resolveNodeIdx idx
  match tbl.nodes[i]? with
  | none => false
  | some (.prim _) => true
  | some (.string _ _) => true
  | some (.handle _) => true
  | some (.strictEnum _ _) => true
  | some (.strictBits _ _) => true
  | some (.vector elemIdx _ _) => tbl.isTrivialNode elemIdx
  | some (.array elemIdx _) => tbl.isTrivialNode elemIdx
  | some (.struct _ _ _) => tbl.isTrivialNode i
  | some (.box _) => false
  | some (.table _ _) => false
  | some (.union _ _ _ _) => false
  | some (.ref _ _ _) => false

/-- Compute the ascending-offset `OP_STRUCT` operation list (exact gap/tail zero-padding
    intervals interleaved with non-trivial fields; trivial fields advance `pos` without
    emitting an op). -/
def codingStructOps (tbl : CodingTable) (inlineSize pos : Nat) :
    List CodingFieldEntry → List CodingStructOp
  | [] =>
    if pos < inlineSize then [.pad pos (inlineSize - pos)] else []
  | f :: fs =>
    let fsz := (tbl.nodeInlineSize f.typeIdx).getD 0
    let gap := if pos < f.offset then [.pad pos (f.offset - pos)] else []
    let fieldOp := if tbl.isTrivialNode f.typeIdx then [] else [.field f.offset f.typeIdx]
    gap ++ fieldOp ++ codingStructOps tbl inlineSize (f.offset + fsz) fs

/-- Extract only the `(offset, len)` padding intervals emitted by `codingStructOps`. -/
def codingStructOpPads : List CodingStructOp → List (Nat × Nat)
  | [] => []
  | .pad off len :: rest => (off, len) :: codingStructOpPads rest
  | .field _ _ :: rest => codingStructOpPads rest

/-- Maximum ordinal present in a list of table fields or union variants (`0` if empty). -/
def maxCodingOrdinal : List CodingOrdinalEntry → Nat
  | [] => 0
  | e :: rest => max e.ordinal (maxCodingOrdinal rest)

/-! ## 5. Exact `vx_fidl_walk` `[u32]` Word Encoding (`encodeBlob`) -/

/-- Exact number of `u32` words emitted by `encodeNodeAt` for node `idx` (independent of
    target word offsets, enabling single-pass prefix-sum offset computation for both forward
    and recursive back-references). -/
def CodingTable.encodedNodeLen (tbl : CodingTable) (idx : Nat) : Nat :=
  match tbl.nodes[idx]? with
  | none => 0
  | some node =>
    match node with
    | .prim _ => 1
    | .string _ _ => 2
    | .vector _ _ _ => 3
    | .array elemIdx _ => if tbl.isTrivialNode elemIdx then 1 else 3
    | .struct inlineSize fields _ =>
      if tbl.isTrivialNode idx then 1
      else 2 + 2 * (codingStructOps tbl inlineSize 0 fields).length
    | .table fields _ => 2 + maxCodingOrdinal fields
    | .union variants _ _ _ => 2 + maxCodingOrdinal variants
    | .handle _ => 3
    | .strictEnum p members =>
      if p.inlineSize == 8 then 2 + 2 * members.length else 2 + members.length
    | .strictBits _ _ => 3
    | .box _ => 2
    | .ref _ _ _ => 0

/-- Helper: sum `encodedNodeLen` for node indices `idx .. idx + rem - 1` without
    allocating the full `[u32]` word stream. -/
def encodedBlobLenAux (tbl : CodingTable) (acc idx : Nat) : Nat → Nat
  | 0 => acc
  | rem + 1 => encodedBlobLenAux tbl (acc + tbl.encodedNodeLen idx) (idx + 1) rem

/-- Exact length (in `u32` words) of `tbl.encodeBlob`, computed in `O(nodes.length)`. -/
def CodingTable.encodedBlobLen (tbl : CodingTable) : Nat :=
  encodedBlobLenAux tbl 0 0 tbl.nodes.length

/-- Helper: compute prefix-sum word offsets for node indices `idx .. idx + rem - 1`. -/
def codingNodeWordOffsetsAux (tbl : CodingTable) (cur idx : Nat) : Nat → List Nat
  | 0 => []
  | rem + 1 => cur :: codingNodeWordOffsetsAux tbl (cur + tbl.encodedNodeLen idx) (idx + 1) rem

/-- Starting word offset of every node in `tbl.nodes` inside `tbl.encodeBlob`. -/
def CodingTable.nodeWordOffsets (tbl : CodingTable) : List Nat :=
  codingNodeWordOffsetsAux tbl 0 0 tbl.nodes.length

/-- Resolve a node index (following 1-hop `.ref`) to its starting word offset in `encodeBlob`. -/
def CodingTable.resolveWordOffset (tbl : CodingTable) (offsets : List Nat) (idx : Nat) :
    Option Nat :=
  offsets[tbl.resolveNodeIdx idx]?

/-- Starting `u32` word offset of node `idx` inside `tbl.encodeBlob` (following 1-hop `.ref`). -/
def CodingTable.nodeWordOffset (tbl : CodingTable) (idx : Nat) : Option CodingWord :=
  (tbl.resolveWordOffset tbl.nodeWordOffsets idx).map (BitVec.ofNat 32)

/-- Resolve an optional payload node index (`Option Nat`) to the `Option<u32>` root word
    offset expected by `vx_fidl_walk::validate_transactional`. -/
def CodingTable.optNodeWordOffset (tbl : CodingTable) : Option Nat → Option CodingWord
  | none => none
  | some idx => tbl.nodeWordOffset idx

/-- `Option<u32>` request payload root word offset for `m` inside `tbl.encodeBlob`. -/
def CodingTable.methodRequestRootIdx (tbl : CodingTable) (m : CodingMethodEntry) :
    Option CodingWord :=
  tbl.optNodeWordOffset m.requestIdx

/-- `Option<u32>` response/event payload root word offset for `m` inside `tbl.encodeBlob`. -/
def CodingTable.methodResponseRootIdx (tbl : CodingTable) (m : CodingMethodEntry) :
    Option CodingWord :=
  tbl.optNodeWordOffset m.responseIdx

/-- Per-method wire-validation summary linking a `CodingMethodEntry` to its resolved
    `Option CodingWord` root word offsets inside `tbl.encodeBlob` (matching Rust
    `*_ORDINAL`, `*_REQ_ROOT`, `*_RESP_ROOT`, and `validate_transactional` arguments). -/
structure CodingMethodRootSummary where
  ordinal      : BitVec 64
  twoWay       : Bool
  flexible     : Bool
  hasRequest   : Bool
  hasResponse  : Bool
  requestRoot  : Option CodingWord
  responseRoot : Option CodingWord
  deriving DecidableEq, Repr

/-- Compute `CodingMethodRootSummary` for a slice of `CodingMethodEntry`s using precomputed
    `nodeWordOffsets` (used for chunked pure-kernel proofs on large tables). -/
def CodingTable.methodRootSummariesWith (tbl : CodingTable) (offsets : List Nat)
    (ms : List CodingMethodEntry) : List CodingMethodRootSummary :=
  ms.map (fun m => {
    ordinal := m.ordinal
    twoWay := m.hasRequest && m.hasResponse
    flexible := !m.strict
    hasRequest := m.hasRequest
    hasResponse := m.hasResponse
    requestRoot := m.requestIdx.bind (fun i => (tbl.resolveWordOffset offsets i).map (BitVec.ofNat 32))
    responseRoot := m.responseIdx.bind (fun i => (tbl.resolveWordOffset offsets i).map (BitVec.ofNat 32))
  })

/-- Compute `CodingMethodRootSummary` for every method in `tbl.methods`. -/
def CodingTable.methodRootSummaries (tbl : CodingTable) : List CodingMethodRootSummary :=
  tbl.methodRootSummariesWith tbl.nodeWordOffsets tbl.methods

private def asciiUpperChar (c : Char) : Char :=
  if 'a' ≤ c && c ≤ 'z' then Char.ofNat (c.toNat - 32) else c

private def isAsciiUpperChar (c : Char) : Bool := 'A' ≤ c && c ≤ 'Z'
private def isAsciiLowerChar (c : Char) : Bool := 'a' ≤ c && c ≤ 'z'
private def isAsciiDigitChar (c : Char) : Bool := '0' ≤ c && c ≤ '9'
private def isAsciiAlnumChar (c : Char) : Bool :=
  isAsciiUpperChar c || isAsciiLowerChar c || isAsciiDigitChar c

private inductive PrevWordCharKind where
  | sep
  | lowerOrDigit
  | upper
  deriving BEq

private def splitUpperWordsChars : List Char → PrevWordCharKind → List Char → List (List Char)
  | [], _, cur => if cur.isEmpty then [] else [cur.reverse]
  | c :: rest, prev, cur =>
    if isAsciiUpperChar c then
      let nextIsLower := match rest with | n :: _ => isAsciiLowerChar n | [] => false
      let needSplit := prev == .lowerOrDigit || (prev == .upper && nextIsLower)
      if needSplit then
        (if cur.isEmpty then [] else [cur.reverse]) ++ splitUpperWordsChars rest .upper [c]
      else
        splitUpperWordsChars rest .upper (c :: cur)
    else if isAsciiAlnumChar c then
      splitUpperWordsChars rest .lowerOrDigit (asciiUpperChar c :: cur)
    else
      (if cur.isEmpty then [] else [cur.reverse]) ++ splitUpperWordsChars rest .sep []

private def joinUnderscoreChars : List (List Char) → List Char
  | [] => []
  | [w] => w
  | w :: ws => w ++ ['_'] ++ joinUnderscoreChars ws

private def shortNameChars (cs : List Char) : List Char :=
  (cs.reverse.takeWhile (· != '/')).reverse

/-- Canonical Rust `<TYPE>_CODING_ROOT_IDX` constant name derived from a qualified FIDL type name.
    Defined over `List Char` so it reduces definitionally in Lean's kernel (`by decide`). -/
def codingTypeRootConstName (declName : String) : String :=
  String.ofList (
    joinUnderscoreChars (splitUpperWordsChars (shortNameChars declName.toList) .sep []) ++
    "_CODING_ROOT_IDX".toList
  )

/-- Per-type coding-table entry linking a Rust `<TYPE>_CODING_ROOT_IDX` constant name and
    qualified FIDL `typeName` to its root node index inside `tbl.nodes`. -/
structure CodingTypeRootEntry where
  constName : String
  typeName  : String
  nodeIdx   : Nat
  deriving DecidableEq, Repr

/-- Per-type coding-table summary linking a Rust `<TYPE>_CODING_ROOT_IDX` constant name to
    its resolved `CodingWord` root word offset inside `tbl.encodeBlob`. -/
structure CodingTypeRootSummary where
  constName : String
  rootIdx   : CodingWord
  deriving DecidableEq, Repr

/-- Compute `CodingTypeRootSummary` for a slice of `CodingTypeRootEntry`s using precomputed
    `nodeWordOffsets` (used for chunked pure-kernel proofs on large tables). -/
def CodingTable.typeRootSummariesWith (tbl : CodingTable) (offsets : List Nat) :
    List CodingTypeRootEntry → Option (List CodingTypeRootSummary)
  | [] => some []
  | t :: rest =>
    match tbl.resolveWordOffset offsets t.nodeIdx, tbl.typeRootSummariesWith offsets rest with
    | some w, some rs => some ({ constName := t.constName, rootIdx := BitVec.ofNat 32 w } :: rs)
    | _, _ => none

/-- Compute `CodingTypeRootSummary` for `ts` using `tbl.nodeWordOffsets`. -/
def CodingTable.typeRootSummaries (tbl : CodingTable)
    (ts : List CodingTypeRootEntry) : Option (List CodingTypeRootSummary) :=
  tbl.typeRootSummariesWith tbl.nodeWordOffsets ts

/-- Check that one `CodingTypeRootEntry`'s constant name matches `codingTypeRootConstName e.typeName`
    and that `tbl.nodes[e.nodeIdx]` denotes `expectedTy` up to `wireShapeEquiv` at `fuel`. -/
def CodingTable.denotesTypeRootEntry (fuel : Nat) (tbl : CodingTable)
    (e : CodingTypeRootEntry) (expectedTy : FidlType) : Bool :=
  e.constName == codingTypeRootConstName e.typeName &&
  match tbl.denoteType fuel e.nodeIdx with
  | none => false
  | some denoted => wireShapeEquiv denoted expectedTy

/-- Consume a prefix of `expectedTypes` matching every `CodingTypeRootEntry` in `es` in
    declaration order, verifying `denotesTypeRootEntry` for each entry and returning the
    unconsumed suffix of `expectedTypes`. -/
def CodingTable.consumeTypeRoots (fuel : Nat) (tbl : CodingTable) :
    List CodingTypeRootEntry → List (String × FidlType) → Option (List (String × FidlType))
  | [], ts => some ts
  | _, [] => none
  | e :: es, (tn, ty) :: ts =>
    if tn == e.typeName then
      if tbl.denotesTypeRootEntry fuel e ty then
        tbl.consumeTypeRoots fuel es ts
      else
        none
    else
      tbl.consumeTypeRoots fuel (e :: es) ts

/-- Decidable check that every `CodingTypeRootEntry` in `es` matches its named `FidlType` in
    `expectedTypes` (binding `<TYPE>_CODING_ROOT_IDX` to `typeName` and `Schema.lean`'s
    `FidlType`) and denotes that type up to `wireShapeEquiv` at `fuel`. -/
def CodingTable.denotesTypeRoots (fuel : Nat) (tbl : CodingTable)
    (es : List CodingTypeRootEntry) (expectedTypes : List (String × FidlType)) : Bool :=
  (tbl.consumeTypeRoots fuel es expectedTypes).isSome

private def dedupFidlMethodsByOrdinalAux (seen : List (BitVec 64)) :
    List FidlMethod → List FidlMethod
  | [] => []
  | m :: rest =>
    if seen.contains m.ordinal then dedupFidlMethodsByOrdinalAux seen rest
    else m :: dedupFidlMethodsByOrdinalAux (m.ordinal :: seen) rest

/-- Deduplicate a flattened protocol method list by 64-bit FIDL ordinal (first-seen wins),
    matching `LowerToTable.dedupProtoMethodsByOrdinal`. -/
def dedupFidlMethodsByOrdinal (ms : List FidlMethod) : List FidlMethod :=
  dedupFidlMethodsByOrdinalAux [] ms

/-- Encode dense 1-based ordinal slots `cur .. cur + rem - 1`, filling absent/reserved
    ordinals with `codingTypeUnknown` (`0xffffffff`). -/
def encodeDenseOrdinalsAux (entries : List CodingOrdinalEntry) (resolve : Nat → CodingWord)
    (cur : Nat) : Nat → CodingBlob
  | 0 => []
  | rem + 1 =>
    let slot := match entries.find? (fun e => e.ordinal == cur) with
      | some e => resolve e.typeIdx
      | none => codingTypeUnknown
    slot :: encodeDenseOrdinalsAux entries resolve (cur + 1) rem

/-- Encode dense 1-based ordinal table/union array `[slot_1, ..., slot_maxOrd]`. -/
def encodeDenseOrdinals (entries : List CodingOrdinalEntry) (resolve : Nat → CodingWord) :
    CodingBlob :=
  encodeDenseOrdinalsAux entries resolve 1 (maxCodingOrdinal entries)

/-- Encode one lowered `CodingStructOp` into two `u32` words `[tag_off, arg]`. -/
def encodeStructOp (resolve : Nat → CodingWord) : CodingStructOp → CodingBlob
  | .pad off len => [codingStructPadOp off, BitVec.ofNat 32 len]
  | .field off typeIdx => [BitVec.ofNat 32 off, resolve typeIdx]

/-- Encode `tbl.nodes[idx]` into the exact `vx_fidl_walk` `[u32]` word sequence using
    precomputed node word `offsets`. -/
def CodingTable.encodeNodeAt (tbl : CodingTable) (offsets : List Nat) (idx : Nat) : CodingBlob :=
  let resolve : Nat → CodingWord := fun childIdx =>
    BitVec.ofNat 32 ((tbl.resolveWordOffset offsets childIdx).getD 0)
  match tbl.nodes[idx]? with
  | none => []
  | some node =>
    match node with
    | .prim .bool => [codingTypeHeader codingOpBool 0 1]
    | .prim p => [codingTypeHeader codingOpTrivial 0 p.inlineSize]
    | .string maxLen nullable =>
      let flags := if nullable then codingFlagNullable else 0
      [codingTypeHeader codingOpString flags 16, encodeMaxCount maxLen]
    | .vector elemIdx maxLen nullable =>
      let flags := if nullable then codingFlagNullable else 0
      if tbl.isTrivialNode elemIdx then
        let elemSize := (tbl.nodeInlineSize elemIdx).getD 0
        [codingTypeHeader codingOpTrivialVector flags 16, encodeMaxCount maxLen,
          BitVec.ofNat 32 elemSize]
      else
        [codingTypeHeader codingOpVector flags 16, encodeMaxCount maxLen, resolve elemIdx]
    | .array elemIdx count =>
      let inlineSize := (tbl.nodeInlineSize idx).getD 0
      if tbl.isTrivialNode elemIdx then
        [codingTypeHeader codingOpTrivial 0 inlineSize]
      else
        [codingTypeHeader codingOpArray 0 inlineSize, BitVec.ofNat 32 count, resolve elemIdx]
    | .struct inlineSize fields _ =>
      if tbl.isTrivialNode idx then
        [codingTypeHeader codingOpTrivial 0 inlineSize]
      else
        let ops := codingStructOps tbl inlineSize 0 fields
        [codingTypeHeader codingOpStruct 0 inlineSize, BitVec.ofNat 32 ops.length] ++
          ops.flatMap (encodeStructOp resolve)
    | .table fields _ =>
      let numKnown := maxCodingOrdinal fields
      [codingTypeHeader codingOpTable 0 16, BitVec.ofNat 32 numKnown] ++
        encodeDenseOrdinals fields resolve
    | .union variants flexible nullable _ =>
      let flags :=
        (if nullable then codingFlagNullable else 0) +
        (if flexible then codingFlagFlexible else 0)
      let numKnown := maxCodingOrdinal variants
      [codingTypeHeader codingOpUnion flags 16, BitVec.ofNat 32 numKnown] ++
        encodeDenseOrdinals variants resolve
    | .handle spec =>
      let flags := if spec.nullable then codingFlagNullable else 0
      [codingTypeHeader codingOpHandle flags 4, spec.objType, spec.rights]
    | .strictEnum p members =>
      let w := p.inlineSize
      if w == 8 then
        [codingTypeHeader codingOpStrictEnum64 8 8, BitVec.ofNat 32 members.length] ++
          members.flatMap encodeNatU64Words
      else
        [codingTypeHeader codingOpStrictEnum32 w w, BitVec.ofNat 32 members.length] ++
          members.map (BitVec.ofNat 32)
    | .strictBits p mask =>
      let w := p.inlineSize
      [codingTypeHeader codingOpStrictBits w w] ++ encodeNatU64Words mask
    | .box innerIdx =>
      [codingTypeHeader codingOpBox 0 8, resolve innerIdx]
    | .ref _ _ _ => []

/-- Helper: concatenate `encodeNodeAt tbl offsets idx` for `idx .. idx + rem - 1`. -/
def encodeCodingNodesAux (tbl : CodingTable) (offsets : List Nat) (idx : Nat) :
    Nat → CodingBlob
  | 0 => []
  | rem + 1 => tbl.encodeNodeAt offsets idx ++ encodeCodingNodesAux tbl offsets (idx + 1) rem

/-- Encode a complete `CodingTable` into the exact flat relocation-free `[u32]` word slice
    consumed directly by `vx_fidl_walk::validate` and `vx_fidl_walk::validate_transactional`. -/
def CodingTable.encodeBlob (tbl : CodingTable) : CodingBlob :=
  let offsets := tbl.nodeWordOffsets
  encodeCodingNodesAux tbl offsets 0 tbl.nodes.length

/-- Convert a flat `CodingBlob` to little-endian `.rodata` bytes (4 bytes per `u32` word). -/
def CodingBlob.toBytes (blob : CodingBlob) : List Byte :=
  blob.flatMap encodeU32LE

/-! ## 6. Static `WalkStack` Frame Bound (`maxStackFrames ≤ 100`) & Schema Fuel Witness -/

/-- Fast kernel-reducible `Nat` maximum (avoids typeclass `Max`/`Decidable` overhead in `decide`). -/
def natMax (a b : Nat) : Nat :=
  if Nat.blt a b then b else a

/-- Fast kernel-reducible `Nat` list lookup with default `0`. -/
def natListGet : List Nat → Nat → Nat
  | [], _ => 0
  | x :: _, 0 => x
  | _ :: xs, n + 1 => natListGet xs n

/-- Fast kernel-reducible maximum over a `List Nat`. -/
def natListMax (acc : Nat) : List Nat → Nat
  | [] => acc
  | x :: xs => natListMax (natMax acc x) xs

/-- Precomputed single-OOL-level inline summary for one node in a `CodingTable`:
    - `baseFrames`: worst-case `WalkStack` height reachable without crossing any OOL edge;
    - `ool1Min`: minimum `WalkStack` height when `oolRem ≥ 1` (e.g. `1` for `OP_TABLE` or
      `OP_VECTOR`, which push a frame before inspecting elements/fields);
    - `oolEdges`: deduplicated `(addedFrames, oolCost, targetIdx)` transitions crossing
      `oolCost ∈ {1, 2}` OOL levels and entering `targetIdx` at `oolRem - oolCost`. -/
structure NodeInlineSummary where
  baseFrames : Nat
  ool1Min    : Nat
  oolEdges   : List (Nat × Nat × Nat)
  deriving DecidableEq, Repr

/-- Insert `(df, cost, target)` into a deduplicated OOL-edge list, keeping the maximum
    `addedFrames` for each `(cost, target)` pair. -/
def insertOolEdge (df cost target : Nat) : List (Nat × Nat × Nat) → List (Nat × Nat × Nat)
  | [] => [(df, cost, target)]
  | (d, c, t) :: rest =>
    if Nat.beq c cost && Nat.beq t target then (natMax d df, c, t) :: rest
    else (d, c, t) :: insertOolEdge df cost target rest

/-- Merge two deduplicated OOL-edge lists. -/
def mergeOolEdges (acc : List (Nat × Nat × Nat)) :
    List (Nat × Nat × Nat) → List (Nat × Nat × Nat)
  | [] => acc
  | (d, c, t) :: rest => mergeOolEdges (insertOolEdge d c t acc) rest

/-- Shift every edge's `addedFrames` by `delta` (when wrapped inside an inline parent frame). -/
def shiftOolEdges (delta : Nat) : List (Nat × Nat × Nat) → List (Nat × Nat × Nat)
  | [] => []
  | (d, c, t) :: rest => (d + delta, c, t) :: shiftOolEdges delta rest

/-- Merge a wrapped child summary `s` (+1 parent inline frame) into accumulator `a`. -/
def mergeWrappedSummary (a s : NodeInlineSummary) : NodeInlineSummary :=
  { baseFrames := natMax a.baseFrames (s.baseFrames + 1)
    ool1Min := natMax a.ool1Min (if Nat.blt 0 s.ool1Min then s.ool1Min + 1 else 0)
    oolEdges := mergeOolEdges a.oolEdges (shiftOolEdges 1 s.oolEdges) }

/-- Fast kernel-reducible `Bool` list lookup with default `false`. -/
def boolListGet : List Bool → Nat → Bool
  | [], _ => false
  | b :: _, 0 => b
  | _ :: bs, n + 1 => boolListGet bs n

/-- Reverse a `List Bool` with an accumulator. -/
def revBoolList (acc : List Bool) : List Bool → List Bool
  | [] => acc
  | b :: bs => revBoolList (b :: acc) bs

/-- Precompute `isLeafEncoded` for all nodes `0 .. N-1` once before traversing inline graphs
    so `codingNodeInlineSummaryAux` never nests `isTrivialNodeAux` inside inline recursion. -/
def precomputeLeafFlagsAux (tbl : CodingTable) (idx : Nat) (acc : List Bool) : Nat → List Bool
  | 0 => revBoolList [] acc
  | rem + 1 =>
    match tbl.isLeafEncoded idx with
    | true => precomputeLeafFlagsAux tbl (idx + 1) (true :: acc) rem
    | false => precomputeLeafFlagsAux tbl (idx + 1) (false :: acc) rem

/-- Helper: fold raw struct fields directly (any non-trivial struct has ≥ 1 op, and both
    trivial and non-trivial leaf fields have `leafFlags = true` so `codingStructOps` is
    not needed during inline-summary traversal). -/
def summaryStructFields (leafFlags : List Bool) (recChild : Nat → Option NodeInlineSummary)
    (acc : NodeInlineSummary) : List CodingFieldEntry → Option NodeInlineSummary
  | [] => some acc
  | f :: rest =>
    if boolListGet leafFlags f.typeIdx then
      summaryStructFields leafFlags recChild acc rest
    else
      match recChild f.typeIdx with
      | none => none
      | some s => summaryStructFields leafFlags recChild (mergeWrappedSummary acc s) rest

/-- Helper: fold table field entries into a `NodeInlineSummary`.
    Per FIDL v2 wire-format `README.md:729-737` ("through a pointer or an envelope") and upstream
    Rust encoder `encoding.rs:2642`, every present table envelope (both inline `fsz ≤ 4` and
    out-of-line `fsz > 4`) increments OOL depth by `+1` on top of the table's own `+1`
    envelope-array OOL level (`cost = 2`). -/
def summaryTableFields (tbl : CodingTable) (leafFlags : List Bool) (acc : NodeInlineSummary) :
    List CodingOrdinalEntry → Option NodeInlineSummary
  | [] => some acc
  | e :: rest =>
    if boolListGet leafFlags e.typeIdx then
      summaryTableFields tbl leafFlags acc rest
    else
      match tbl.nodeInlineSize e.typeIdx with
      | none => none
      | some _ =>
        summaryTableFields tbl leafFlags
          { acc with oolEdges := insertOolEdge 2 2 e.typeIdx acc.oolEdges } rest

/-- Helper: fold union variant entries into a `NodeInlineSummary`.
    Per FIDL v2 wire-format `README.md:729-737` ("through a pointer or an envelope") and upstream
    Rust encoder `encoding.rs:2642`, every present union envelope (both inline `vsz ≤ 4` and
    out-of-line `vsz > 4`) increments OOL depth by `+1` (`cost = 1`) and pushes one `EndEnv` frame
    when the variant is compound. -/
def summaryUnionVariants (tbl : CodingTable) (leafFlags : List Bool) (acc : NodeInlineSummary) :
    List CodingOrdinalEntry → Option NodeInlineSummary
  | [] => some acc
  | v :: rest =>
    if boolListGet leafFlags v.typeIdx then
      summaryUnionVariants tbl leafFlags acc rest
    else
      match tbl.nodeInlineSize v.typeIdx with
      | none => none
      | some _ =>
        summaryUnionVariants tbl leafFlags
          { acc with oolEdges := insertOolEdge 1 1 v.typeIdx acc.oolEdges } rest

/-- Compute the single-OOL-level `NodeInlineSummary` for node `idx`, bounded structurally
    by `inlineFuel` (returns `none` on inline cycles or inline chains exceeding `inlineFuel`). -/
def codingNodeInlineSummaryAux (tbl : CodingTable) (leafFlags : List Bool) :
    Nat → Nat → Option NodeInlineSummary
  | 0, _ => none
  | inlineFuel + 1, idx =>
    let i := tbl.resolveNodeIdx idx
    if boolListGet leafFlags i then
      some { baseFrames := 0, ool1Min := 0, oolEdges := [] }
    else
      match tbl.nodes[i]? with
      | none => none
      | some (.vector elemIdx _ _) =>
        if boolListGet leafFlags elemIdx then
          some { baseFrames := 0, ool1Min := 1, oolEdges := [] }
        else
          some { baseFrames := 0, ool1Min := 1, oolEdges := [(1, 1, elemIdx)] }
      | some (.array elemIdx count) =>
        if Nat.beq count 0 then
          some { baseFrames := 0, ool1Min := 0, oolEdges := [] }
        else if boolListGet leafFlags elemIdx then
          some { baseFrames := 1, ool1Min := 0, oolEdges := [] }
        else
          match codingNodeInlineSummaryAux tbl leafFlags inlineFuel elemIdx with
          | none => none
          | some s =>
            some {
              baseFrames := s.baseFrames + 1
              ool1Min := if Nat.blt 0 s.ool1Min then s.ool1Min + 1 else 0
              oolEdges := shiftOolEdges 1 s.oolEdges
            }
      | some (.struct _ fields _) =>
        summaryStructFields leafFlags (codingNodeInlineSummaryAux tbl leafFlags inlineFuel)
          { baseFrames := 1, ool1Min := 0, oolEdges := [] } fields
      | some (.box innerIdx) =>
        if boolListGet leafFlags innerIdx then
          some { baseFrames := 0, ool1Min := 0, oolEdges := [] }
        else
          -- `PopOol` coalesces in-place into the compound child's first pushed frame
          -- (`WalkStack::push_coalesced`), consuming at most `max(1, childFrames)` slots.
          some { baseFrames := 0, ool1Min := 1, oolEdges := [(0, 1, innerIdx)] }
      | some (.table fields _) =>
        summaryTableFields tbl leafFlags { baseFrames := 0, ool1Min := 1, oolEdges := [] } fields
      | some (.union variants _ _ _) =>
        summaryUnionVariants tbl leafFlags { baseFrames := 0, ool1Min := 0, oolEdges := [] } variants
      | some _ => none

/-- Effective inline-fuel bound: `min (nodes.length + 1) (codingMaxWalkStack + 1)`
    (by pigeonhole, any acyclic inline path has at most `nodes.length` steps). -/
def CodingTable.inlineSummaryFuel (tbl : CodingTable) : Nat :=
  if Nat.blt tbl.nodes.length codingMaxWalkStack then tbl.nodes.length + 1
  else codingMaxWalkStack + 1

/-- Collect `Option NodeInlineSummary` across node indices `idx .. idx + rem - 1`. -/
def collectInlineSummariesAux (tbl : CodingTable) (leafFlags : List Bool) (fuel idx : Nat) :
    Nat → Option (List NodeInlineSummary)
  | 0 => some []
  | rem + 1 =>
    match codingNodeInlineSummaryAux tbl leafFlags fuel idx,
          collectInlineSummariesAux tbl leafFlags fuel (idx + 1) rem with
    | some s, some rest => some (s :: rest)
    | _, _ => none

/-- Evaluate a node's OOL edges at `oolRem` using direct kernel-fast recursion. -/
def evalSummaryEdges (oolRem : Nat) (prev1 prev2 : List Nat) (acc : Nat) :
    List (Nat × Nat × Nat) → Nat
  | [] => acc
  | (df, cost, target) :: rest =>
    let acc' :=
      if Nat.beq cost 1 then
        if Nat.beq oolRem 0 then acc else natMax acc (df + natListGet prev1 target)
      else
        if Nat.ble oolRem 1 then acc else natMax acc (df + natListGet prev2 target)
    evalSummaryEdges oolRem prev1 prev2 acc' rest

/-- Evaluate one node's `NodeInlineSummary` at `oolRem` given `prev1` and `prev2`. -/
def stepInlineSummary (oolRem : Nat) (prev1 prev2 : List Nat) (s : NodeInlineSummary) : Nat :=
  let init := if Nat.beq oolRem 0 then s.baseFrames else natMax s.baseFrames s.ool1Min
  evalSummaryEdges oolRem prev1 prev2 init s.oolEdges

/-- Whether all summaries have zero OOL transitions (allowing O(N) fast path without 33-step DP). -/
def allSummariesPureInline : List NodeInlineSummary → Bool
  | [] => true
  | s :: rest => Nat.beq s.ool1Min 0 && s.oolEdges.isEmpty && allSummariesPureInline rest

/-- Extract `baseFrames` from a list of summaries. -/
def summariesBaseFrames : List NodeInlineSummary → List Nat
  | [] => []
  | s :: rest => s.baseFrames :: summariesBaseFrames rest

/-- Reverse a `List Nat` with an accumulator (direct kernel-fast recursion). -/
def revNatList (acc : List Nat) : List Nat → List Nat
  | [] => acc
  | x :: xs => revNatList (x :: acc) xs

/-- Strictly evaluate one DP layer `curOol` across all `NodeInlineSummary` entries,
    forcing every `Nat` to concrete WHNF before returning the concrete `List Nat`. -/
def evalSummaryLayerAux (curOol : Nat) (prev1 prev2 : List Nat) (acc : List Nat) :
    List NodeInlineSummary → List Nat
  | [] => revNatList [] acc
  | s :: rest =>
    match stepInlineSummary curOol prev1 prev2 s with
    | 0 => evalSummaryLayerAux curOol prev1 prev2 (0 :: acc) rest
    | n + 1 => evalSummaryLayerAux curOol prev1 prev2 ((n + 1) :: acc) rest

/-- Bottom-up DP over `oolRem = 0 .. targetOol` over precomputed `NodeInlineSummary`s.
    Matches the concrete cons/nil result of each layer before tail-recursing so Lean's
    `whnf` runs all 33 OOL layers in `O(1)` stack depth. -/
def runSummaryDP (summaries : List NodeInlineSummary) (curOol : Nat)
    (prev1 prev2 : List Nat) : Nat → List Nat
  | 0 => prev1
  | rem + 1 =>
    match evalSummaryLayerAux curOol prev1 prev2 [] summaries with
    | [] => runSummaryDP summaries (curOol + 1) [] prev1 rem
    | x :: xs => runSummaryDP summaries (curOol + 1) (x :: xs) prev1 rem

/-- Worst-case `WalkStack` frame height for every node in `tbl.nodes` at `ool_depth = 0`
    (with up to `codingMaxOolDepth = 32` OOL levels), or `none` if any node has an inline
    cycle or exceeds `codingMaxWalkStack` inline levels. -/
def CodingTable.allNodeMaxStackFrames (tbl : CodingTable) : Option (List Nat) :=
  let leafFlags := precomputeLeafFlagsAux tbl 0 [] tbl.nodes.length
  match collectInlineSummariesAux tbl leafFlags tbl.inlineSummaryFuel 0 tbl.nodes.length with
  | none => none
  | some summaries =>
    if allSummariesPureInline summaries then
      some (summariesBaseFrames summaries)
    else
      let zeros := List.replicate summaries.length 0
      some (runSummaryDP summaries 0 zeros zeros (codingMaxOolDepth + 1))

/-- Worst-case `WalkStack` frame height when validating node `idx` at `ool_depth = 0`. -/
def CodingTable.nodeMaxStackFrames (tbl : CodingTable) (idx : Nat) : Option Nat :=
  match tbl.allNodeMaxStackFrames with
  | none => none
  | some ds => ds[idx]?

/-- Maximum `WalkStack` frame height across all nodes in `tbl.nodes` (`none` if any node
    has an inline cycle or exceeds the inline-fuel bound). -/
def CodingTable.maxStackFrames (tbl : CodingTable) : Option Nat :=
  match tbl.allNodeMaxStackFrames with
  | none => none
  | some ds => some (natListMax 0 ds)

/-- Computable check that every node in `tbl` requires at most `codingMaxWalkStack` (100)
    `WalkStack` frames at any legal OOL depth `≤ 32`. -/
def CodingTable.stackBoundOk (tbl : CodingTable) : Bool :=
  match tbl.maxStackFrames with
  | some d => Nat.ble d codingMaxWalkStack
  | none => false

/-- Separate `vx_fidl_walk` walker-implementation capacity predicate: `true` iff every node
    in `tbl` fits within `vx_fidl_walk`'s fixed 100-frame `WalkStack` (`codingMaxWalkStack`)
    at all legal FIDL v2 OOL depths `≤ 32`. Decoupled from `CodingTable.isWellFormed` /
    `CodingTable.WellFormed` so structural table well-formedness is not artificially bounded
    by the walker's stack-array capacity. -/
def CodingTable.fitsWalkStack (tbl : CodingTable) : Bool :=
  tbl.stackBoundOk

/-- Helper: fold struct fields for `Schema.decodeInline` `.ref`-only fuel summary
    (struct traversal itself consumes `0` fuel in `Schema.decodeInline`). -/
def fuelStructFields (recChild : Nat → Option NodeInlineSummary) (acc : NodeInlineSummary) :
    List CodingFieldEntry → Option NodeInlineSummary
  | [] => some acc
  | f :: rest =>
    match recChild f.typeIdx with
    | none => none
    | some s =>
      let acc' : NodeInlineSummary := {
        baseFrames := natMax acc.baseFrames s.baseFrames
        ool1Min := natMax acc.ool1Min s.ool1Min
        oolEdges := mergeOolEdges acc.oolEdges s.oolEdges
      }
      fuelStructFields recChild acc' rest

/-- Helper: fold table fields for `Schema.decodeInline` `.ref`-only fuel summary.
    Every present table envelope (inline or out-of-line) costs 2 OOL levels (`+1` table, `+1` envelope)
    and `0` interpreter fuel (`fuel` is spent only on `.ref`); at `oolRem ≤ 1`,
    `decodeTableSlotsWith` fails on any non-zero envelope before recursing. -/
def fuelTableFields (tbl : CodingTable) (acc : NodeInlineSummary) :
    List CodingOrdinalEntry → Option NodeInlineSummary
  | [] => some acc
  | e :: rest =>
    match tbl.nodeInlineSize e.typeIdx with
    | none => none
    | some _ =>
      fuelTableFields tbl
        { acc with oolEdges := insertOolEdge 0 2 e.typeIdx acc.oolEdges } rest

/-- Helper: fold union variants for `Schema.decodeInline` `.ref`-only fuel summary.
    Every present union envelope (inline or out-of-line) costs 1 OOL level and `0` interpreter
    fuel; at `oolRem = 0`, `decodeInlineAtDepth` fails before recursing into any variant. -/
def fuelUnionVariants (tbl : CodingTable) (acc : NodeInlineSummary) :
    List CodingOrdinalEntry → Option NodeInlineSummary
  | [] => some acc
  | v :: rest =>
    match tbl.nodeInlineSize v.typeIdx with
    | none => none
    | some _ =>
      fuelUnionVariants tbl
        { acc with oolEdges := insertOolEdge 0 1 v.typeIdx acc.oolEdges } rest

/-- Precomputed single-OOL-level `Schema.decodeInline` `.ref`-unfolding fuel summary for one node.
    Non-`.ref` constructors recurse structurally on `FidlType` with `0` fuel cost; only `.ref`
    unfoldings consume `+1` fuel. -/
def codingNodeFuelSummaryAux (tbl : CodingTable) : Nat → Nat → Option NodeInlineSummary
  | 0, _ => none
  | inlineFuel + 1, idx =>
    match tbl.nodes[idx]? with
    | none => none
    | some (.prim _) => some { baseFrames := 0, ool1Min := 0, oolEdges := [] }
    | some (.string _ _) => some { baseFrames := 0, ool1Min := 0, oolEdges := [] }
    | some (.handle _) => some { baseFrames := 0, ool1Min := 0, oolEdges := [] }
    | some (.strictEnum _ _) => some { baseFrames := 0, ool1Min := 0, oolEdges := [] }
    | some (.strictBits _ _) => some { baseFrames := 0, ool1Min := 0, oolEdges := [] }
    | some (.array elemIdx _) =>
      codingNodeFuelSummaryAux tbl inlineFuel elemIdx
    | some (.struct _ fields _) =>
      fuelStructFields (codingNodeFuelSummaryAux tbl inlineFuel)
        { baseFrames := 0, ool1Min := 0, oolEdges := [] } fields
    | some (.vector elemIdx _ _) =>
      some { baseFrames := 0, ool1Min := 0, oolEdges := [(0, 1, elemIdx)] }
    | some (.box innerIdx) =>
      some { baseFrames := 0, ool1Min := 0, oolEdges := [(0, 1, innerIdx)] }
    | some (.table fields _) =>
      fuelTableFields tbl { baseFrames := 0, ool1Min := 0, oolEdges := [] } fields
    | some (.union variants _ _ _) =>
      fuelUnionVariants tbl { baseFrames := 0, ool1Min := 0, oolEdges := [] } variants
    | some (.ref targetIdx _ _) =>
      match codingNodeFuelSummaryAux tbl inlineFuel targetIdx with
      | none => none
      | some s =>
        some {
          baseFrames := s.baseFrames + 1
          ool1Min := s.ool1Min + 1
          oolEdges := shiftOolEdges 1 s.oolEdges
        }

/-- Collect `Option NodeInlineSummary` fuel summaries across `idx .. idx + rem - 1`. -/
def collectFuelSummariesAux (tbl : CodingTable) (fuel idx : Nat) :
    Nat → Option (List NodeInlineSummary)
  | 0 => some []
  | rem + 1 =>
    match codingNodeFuelSummaryAux tbl fuel idx,
          collectFuelSummariesAux tbl fuel (idx + 1) rem with
    | some s, some rest => some (s :: rest)
    | _, _ => none

/-- Whether all fuel summaries have zero OOL edges. -/
def allFuelSummariesPureInline : List NodeInlineSummary → Bool
  | [] => true
  | s :: rest => s.oolEdges.isEmpty && allFuelSummariesPureInline rest

/-- Computable `Schema.decodeInline` `.ref`-unfolding fuel witness sufficient for every node
    in `tbl` at all legal FIDL v2 OOL depths `≤ 32` (`some 0` for non-recursive coding tables). -/
def CodingTable.minDecodeFuel (tbl : CodingTable) : Option Nat :=
  match collectFuelSummariesAux tbl (tbl.nodes.length + 1) 0 tbl.nodes.length with
  | none => none
  | some summaries =>
    if allFuelSummariesPureInline summaries then
      some (natListMax 0 (summariesBaseFrames summaries))
    else
      let zeros := List.replicate summaries.length 0
      let ds := runSummaryDP summaries 0 zeros zeros (codingMaxOolDepth + 1)
      some (natListMax 0 ds)

/-! ## 7. Coding-Table Well-Formedness (`CodingTable.WellFormed`) -/

/-- Bounds predicate ensuring an optional `u32` length fits without truncation (`< 2^32`). -/
def optBoundFitsU32 : Option Nat → Bool
  | none => true
  | some n => decide (n < 2 ^ 32)

/-- Bounds predicate ensuring an optional node index resolves in `0 .. numNodes - 1`. -/
def optNodeIdxValid (numNodes : Nat) : Option Nat → Bool
  | none => true
  | some idx => decide (idx < numNodes)

/-- Check that every ordinal in a table or union descriptor is 1-based (`≥ 1`) and distinct. -/
def ordinalsUniquePosAux (seen : List Nat) : List CodingOrdinalEntry → Bool
  | [] => true
  | e :: rest =>
    decide (1 ≤ e.ordinal) && !seen.contains e.ordinal &&
      ordinalsUniquePosAux (e.ordinal :: seen) rest

/-- Check that a list of `CodingOrdinalEntry`s has unique positive (`≥ 1`) ordinals. -/
def ordinalsUniquePos (entries : List CodingOrdinalEntry) : Bool :=
  ordinalsUniquePosAux [] entries

/-- Check that struct fields are non-decreasing, non-overlapping, have in-bounds child
    indices with computable inline sizes, and fit inside `inlineSize` (guaranteeing
    `codingStructOps` covers exact gap and tail padding intervals). -/
def codingStructFieldsValid (tbl : CodingTable) (inlineSize pos : Nat) :
    List CodingFieldEntry → Bool
  | [] => decide (pos ≤ inlineSize)
  | f :: fs =>
    decide (pos ≤ f.offset) &&
    decide (f.typeIdx < tbl.nodes.length) &&
    match tbl.nodeInlineSize f.typeIdx with
    | none => false
    | some fsz =>
      decide (f.offset + fsz ≤ inlineSize) &&
      codingStructFieldsValid tbl inlineSize (f.offset + fsz) fs

/-- Whether `tbl.nodes[idx]?` is NOT a `.ref` node (enforcing 1-hop ref resolution). -/
def CodingTable.isConcreteNode (tbl : CodingTable) (idx : Nat) : Bool :=
  match tbl.nodes[idx]? with
  | some (.ref _ _ _) => false
  | some _ => true
  | none => false

/-- Fast kernel-reducible `Nat` list membership check (avoids `BEq` typeclass overhead). -/
def natListContains : List Nat → Nat → Bool
  | [], _ => false
  | x :: xs, k => Nat.beq x k || natListContains xs k

/-- Helper: check whether all `CodingFieldEntry` child indices satisfy `pred`. -/
def allCodingFieldIdx (pred : Nat → Bool) : List CodingFieldEntry → Bool
  | [] => true
  | f :: rest => pred f.typeIdx && allCodingFieldIdx pred rest

/-- Helper: check whether any `CodingFieldEntry` child index satisfies `pred`. -/
def anyCodingFieldIdx (pred : Nat → Bool) : List CodingFieldEntry → Bool
  | [] => false
  | f :: rest => pred f.typeIdx || anyCodingFieldIdx pred rest

/-- Helper: check whether any `CodingOrdinalEntry` child index satisfies `pred`. -/
def anyCodingOrdinalIdx (pred : Nat → Bool) : List CodingOrdinalEntry → Bool
  | [] => false
  | e :: rest => pred e.typeIdx || anyCodingOrdinalIdx pred rest

/-- Fuel-bounded inline acyclicity check: verifies that no node reaches a cycle along
    zero-OOL inline edges (`.array`, `.struct`, `.ref`) without crossing an out-of-line
    indirection boundary (`.vector`, `.box`, `.table`, `.union`). Bounded by
    `tbl.nodes.length + 1` (exact pigeonhole bound, independent of `codingMaxWalkStack`). -/
def CodingTable.nodeInlineAcyclicAux (tbl : CodingTable) : Nat → Nat → Bool
  | 0, _ => false
  | fuel + 1, idx =>
    match tbl.nodes[idx]? with
    | none => false
    | some (.array elemIdx _) => tbl.nodeInlineAcyclicAux fuel elemIdx
    | some (.struct _ fields _) => allCodingFieldIdx (tbl.nodeInlineAcyclicAux fuel) fields
    | some (.ref targetIdx _ _) => tbl.nodeInlineAcyclicAux fuel targetIdx
    | some _ => true

/-- Whether node `idx` has no zero-OOL inline cycles in `tbl`. -/
def CodingTable.isNodeInlineAcyclic (tbl : CodingTable) (idx : Nat) : Bool :=
  tbl.nodeInlineAcyclicAux (tbl.nodes.length + 1) idx

/-- Cycle-safe, fuel-bounded check for whether `tbl.nodes[idx]?` declares any `.handle`
    or `isResource = true` struct/table/union (matching `Schema.FidlType.containsHandle`:
    already-visited node indices return `false`, while fuel exhaustion or out-of-bounds
    indices fail closed with `true`). -/
def CodingTable.nodeContainsResourceAux (tbl : CodingTable) :
    Nat → List Nat → Nat → Bool
  | 0, vis, idx => !natListContains vis idx
  | fuel + 1, vis, idx =>
    if natListContains vis idx then false
    else
      let vis' := idx :: vis
      match tbl.nodes[idx]? with
      | none => true
      | some (.handle _) => true
      | some (.prim _) | some (.string _ _)
      | some (.strictEnum _ _) | some (.strictBits _ _) => false
      | some (.vector elemIdx _ _) | some (.array elemIdx _) | some (.box elemIdx) =>
        tbl.nodeContainsResourceAux fuel vis' elemIdx
      | some (.struct _ _ true) | some (.table _ true) | some (.union _ _ _ true) => true
      | some (.struct _ fields false) =>
        anyCodingFieldIdx (tbl.nodeContainsResourceAux fuel vis') fields
      | some (.table fields false) =>
        anyCodingOrdinalIdx (tbl.nodeContainsResourceAux fuel vis') fields
      | some (.union variants _ _ false) =>
        anyCodingOrdinalIdx (tbl.nodeContainsResourceAux fuel vis') variants
      | some (.ref targetIdx _ _) =>
        tbl.nodeContainsResourceAux fuel vis' targetIdx

/-- Whether `tbl.nodes[idx]?` declares any `.handle` or `isResource = true` table/union. -/
def CodingTable.nodeContainsResource (tbl : CodingTable) (idx : Nat) : Bool :=
  tbl.nodeContainsResourceAux (tbl.nodes.length + 1) [] idx

/-- Decidable well-formedness check for node `idx` inside `tbl`, enforcing every static
    invariant relied upon by `vx_fidl_walk`:
    - computable `inline_size < 2^16` (fits in `type_header` `u16` and `Frame.aux16`),
    - all child/target node indices in bounds (`< nodes.length`),
    - struct fields valid and non-overlapping within `inlineSize` (so `codingStructOps` pad
      ops cover exact gaps and tail, and every offset `< 2^16 < 2^31`),
    - table `num_known < 65535` (`u16::MAX`) with distinct 1-based ordinals,
    - union `num_known < 2^32` with distinct 1-based ordinals,
    - RFC-0120 value/resource confinement on non-resource (`isResource = false`) tables and
      unions (no reachable `.handle` or `isResource = true` table/union child, matching
      `Schema.decodeInlineStep` where unknown flexible envelopes may still carry handles),
    - strict enum / strict bits over non-bool integer primitives (`1/2/4/8B`) with raw
      zero-extended unsigned members/mask `< 2^(8 * p.inlineSize)`,
    - `.ref` targets a concrete (non-`.ref`) node with matching `inlineSize`. -/
def CodingTable.isNodeWellFormed (tbl : CodingTable) (idx : Nat) : Bool :=
  let numNodes := tbl.nodes.length
  let sizeOk := match tbl.nodeInlineSize idx with
    | some sz => decide (sz < 2 ^ 16)
    | none => false
  sizeOk &&
  tbl.isNodeInlineAcyclic idx &&
  match tbl.nodes[idx]? with
  | none => false
  | some node =>
    match node with
    | .prim _ => true
    | .string maxLen _ => optBoundFitsU32 maxLen
    | .vector elemIdx maxLen _ =>
      decide (elemIdx < numNodes) && optBoundFitsU32 maxLen
    | .array elemIdx count =>
      decide (elemIdx < numNodes) && decide (count < 2 ^ 32)
    | .struct inlineSize fields isResource =>
      decide (inlineSize < 2 ^ 16) &&
      codingStructFieldsValid tbl inlineSize 0 fields &&
      decide ((codingStructOps tbl inlineSize 0 fields).length < 2 ^ 32) &&
      (isResource || !anyCodingFieldIdx tbl.nodeContainsResource fields)
    | .table fields isResource =>
      ordinalsUniquePos fields &&
      decide (maxCodingOrdinal fields < codingMaxTableKnown) &&
      fields.all (fun f => decide (f.typeIdx < numNodes)) &&
      (isResource || !anyCodingOrdinalIdx tbl.nodeContainsResource fields)
    | .union variants _ _ isResource =>
      ordinalsUniquePos variants &&
      decide (maxCodingOrdinal variants < 2 ^ 32) &&
      variants.all (fun v => decide (v.typeIdx < numNodes)) &&
      (isResource || !anyCodingOrdinalIdx tbl.nodeContainsResource variants)
    | .handle _ => true
    | .strictEnum p members =>
      (p != .bool) && (p != .float32) && (p != .float64) &&
      decide (members.length < 2 ^ 32) &&
      members.all (fun m => decide (m < 2 ^ (8 * p.inlineSize)))
    | .strictBits p mask =>
      (p != .bool) && (p != .float32) && (p != .float64) &&
      decide (mask < 2 ^ (8 * p.inlineSize))
    | .box innerIdx =>
      decide (innerIdx < numNodes)
    | .ref targetIdx name inlineSize =>
      !name.isEmpty &&
      decide (targetIdx < numNodes) &&
      tbl.isConcreteNode targetIdx &&
      (tbl.nodeInlineSize targetIdx == some inlineSize)

/-- Helper: check `isNodeWellFormed` on indices `idx .. idx + rem - 1`. -/
def allNodesWellFormedAux (tbl : CodingTable) (idx : Nat) : Nat → Bool
  | 0 => true
  | rem + 1 => tbl.isNodeWellFormed idx && allNodesWellFormedAux tbl (idx + 1) rem

/-- Decidable check that every `.ref targetIdx name inlineSize` node in `nodes` resolves in
    `env : FidlTypeEnv` to a `FidlType` whose `inlineSize` matches `inlineSize` and which is
    `wireShapeEquiv` to `tbl.denoteType denFuel targetIdx`. -/
def codingRefEnvConsistentAux (tbl : CodingTable) (denFuel : Nat) (env : FidlTypeEnv) :
    List CodingNode → Bool
  | [] => true
  | .ref targetIdx name inlineSize :: rest =>
    (match lookupTypeEnv env name, tbl.denoteType denFuel targetIdx with
     | some envTy, some targetTy =>
       (envTy.inlineSize == inlineSize) && wireShapeEquiv envTy targetTy
     | _, _ => false) &&
    codingRefEnvConsistentAux tbl denFuel env rest
  | _ :: rest => codingRefEnvConsistentAux tbl denFuel env rest

/-- Decidable `.ref` environment consistency check for `tbl` against `(denFuel, env)`. -/
def CodingTable.isRefEnvConsistent (tbl : CodingTable) (denFuel : Nat) (env : FidlTypeEnv) : Bool :=
  codingRefEnvConsistentAux tbl denFuel env tbl.nodes

/-- Propositional `.ref` environment consistency invariant for `tbl` against `(denFuel, env)`:
    links every `.ref targetIdx name inlineSize` node in `tbl` to `lookupTypeEnv env name`
    up to `wireShapeEquiv` (trivially satisfied by non-recursive tables with `env = []`). -/
abbrev CodingTable.RefEnvConsistent (tbl : CodingTable) (denFuel : Nat) (env : FidlTypeEnv) : Prop :=
  tbl.isRefEnvConsistent denFuel env = true

/-- Check that every method entry in `methods` has a nonzero (`≠ 0`) and distinct 64-bit
    FIDL ordinal. -/
def methodOrdinalsUniqueNonzeroAux (seen : List (BitVec 64)) : List CodingMethodEntry → Bool
  | [] => true
  | m :: rest =>
    (m.ordinal != 0#64) && !seen.contains m.ordinal &&
      methodOrdinalsUniqueNonzeroAux (m.ordinal :: seen) rest

/-- Check that a list of `CodingMethodEntry`s has unique nonzero (`≠ 0`) ordinals. -/
def methodOrdinalsUniqueNonzero (methods : List CodingMethodEntry) : Bool :=
  methodOrdinalsUniqueNonzeroAux [] methods

/-- Decidable well-formedness check for a `CodingMethodEntry` in a table of `numNodes` nodes:
    - nonzero 64-bit FIDL ordinal (`m.ordinal ≠ 0`),
    - at least one valid direction (`hasRequest ∨ hasResponse`),
    - payload index consistency (`!hasRequest → requestIdx = none`,
      `!hasResponse → responseIdx = none`),
    - in-bounds optional request/response root node indices (`< numNodes`). -/
def CodingMethodEntry.isWellFormed (numNodes : Nat) (m : CodingMethodEntry) : Bool :=
  (m.ordinal != 0#64) &&
  (m.hasRequest || m.hasResponse) &&
  (m.hasRequest || m.requestIdx.isNone) &&
  (m.hasResponse || m.responseIdx.isNone) &&
  optNodeIdxValid numNodes m.requestIdx &&
  optNodeIdxValid numNodes m.responseIdx

/-- Decidable check that `tbl`'s denoted request and response method lists match
    `(requestMethods, responseMethods)` up to `methodListWireShapeEquiv`. -/
def CodingTable.denotesLibrarySpec (denFuel : Nat) (tbl : CodingTable)
    (requestMethods responseMethods : List FidlMethod) : Bool :=
  match tbl.denoteRequestMethods denFuel, tbl.denoteResponseMethods denFuel with
  | some reqMs, some respMs =>
    methodListWireShapeEquiv reqMs requestMethods &&
    methodListWireShapeEquiv respMs responseMethods
  | _, _ => false

/-- Decidable structural well-formedness check for a complete `CodingTable`:
    - `nodes.length < 0xffffffff` and `encodeBlob.length < 0xffffffff` (every word offset
      fits in `u32` and never collides with `TYPE_UNKNOWN = 0xffffffff`),
    - `methods.length < 2^32`,
    - every node satisfies `CodingTable.isNodeWellFormed` (including `inline_size < 2^16`,
      zero-OOL inline acyclicity, table `num_known < 65535`, exact struct gap/tail pad coverage,
      `OP_TRIVIAL` / `OP_TRIVIAL_VECTOR` soundness by construction, value/resource handle
      confinement, raw-bit strict enum/bits bounds, non-empty `.ref` names, and in-bounds
      child indices),
    - every method entry satisfies `CodingMethodEntry.isWellFormed` and all method ordinals
      are unique and nonzero.

    Note: `vx_fidl_walk`'s 100-frame `WalkStack` implementation limit is checked separately
    via `CodingTable.fitsWalkStack`. -/
def CodingTable.isWellFormed (tbl : CodingTable) : Bool :=
  decide (tbl.nodes.length < 0xffffffff) &&
  decide (tbl.methods.length < 2 ^ 32) &&
  allNodesWellFormedAux tbl 0 tbl.nodes.length &&
  (tbl.methods.all (CodingMethodEntry.isWellFormed tbl.nodes.length) &&
    methodOrdinalsUniqueNonzero tbl.methods) &&
  decide (tbl.encodedBlobLen < 0xffffffff)

/-- Decidable well-formedness check for a complete `CodingTable` against a type environment
    `(env, denFuel)` (defaulting to `env := []`, `denFuel := tbl.nodes.length + 1`),
    combining static invariants (`tbl.isWellFormed`) with `.ref` environment consistency
    (`tbl.isRefEnvConsistent denFuel env`). -/
def CodingTable.isWellFormedIn (tbl : CodingTable)
    (env : FidlTypeEnv := []) (denFuel : Nat := tbl.nodes.length + 1) : Bool :=
  tbl.isWellFormed && tbl.isRefEnvConsistent denFuel env

/-- Propositional structural well-formedness predicate for a `CodingTable` against `(env, denFuel)`
    (defaulting to `env := []`, `denFuel := tbl.nodes.length + 1`), including `.ref` environment
    consistency (`tbl.RefEnvConsistent denFuel env`). -/
abbrev CodingTable.WellFormed (tbl : CodingTable)
    (env : FidlTypeEnv := []) (denFuel : Nat := tbl.nodes.length + 1) : Prop :=
  tbl.isWellFormed = true ∧ tbl.RefEnvConsistent denFuel env

end FidlgenCurry.Codegen.CodingTable
