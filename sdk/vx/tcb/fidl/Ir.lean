/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
Trusted declarative FIDL JSON IR data model and canonical IR-to-`Schema` lowering
semantics (`role = "trusted"`, definitions only -- zero theorems, zero tactics).

Models the minimal `fidlc` JSON IR (`*.fidl.json`) declarations (`IrPrimSubtype`,
`IrHandleSpec`, `IrType`, `IrStructMember`, `IrStructDecl`, `IrTableMember`,
`IrTableDecl`, `IrUnionMember`, `IrUnionDecl`, `IrEnumDecl`, `IrBitsDecl`,
`IrMethodDecl`, `IrProtocolDecl`, `IrLibraryDecl`) and defines the canonical
total lowering functions (`lowerIrType`, `lowerIrNamedType`, `lowerIrMethod`,
`lowerIrProtocol`) and conformance predicates (`FidlTypeMatchesIr`,
`FidlNamedTypeMatchesIr`, `FidlMethodMatchesIr`, `FidlProtocolMatchesIr`,
`FidlLibraryMatchesIr`) mathematically tying FIDL IR method names <-> wire
ordinals, struct field names <-> naturally-aligned byte offsets, `isResource`
flags, table/union ordinals <-> names, and handle object types/rights to
`Sdk.Vx.Tcb.Fidl.Schema`.

### How `IrLibraryDecl` Connects to `fidlc`'s Raw `*.fidl.json`
For each FIDL library built with `fidl_curry_schema` / `fidl_curry_library`:
1. `fidlgen_curry` emits a generated `<Lib>/Schema.lean` (`role = "spec"`) and a
   companion `<Lib>/IrConformance.lean` (`role = "proof"`) embedding the library's
   `IrLibraryDecl` literal and proving `FidlLibraryMatchesIr` in Lean's kernel by
   definitional reduction (`rfl`).
2. An independent standalone Python stdlib `json` verifier
   (`//tools/fidl/fidlgen_curry/schema:verify_ir_literal`) parses `fidlc`'s raw
   `*.fidl.json` directly and checks that the `IrLibraryDecl` literal and theorem
   header in `IrConformance.lean` match `*.fidl.json` field-for-field.

Recursion over `IrType` (`vector` / `array`) and `FidlType` (`collectFidlRefNames`)
is structural with no arbitrary nesting cap; cross-declaration `.identifier`
unfolding and `.ref` environment closure are bounded internally by the exact
declaration cardinality of the `IrLibraryDecl`, so public lowering functions and
conformance predicates take no external `fuel` parameter.
-/
module

public import sdk.vx.tcb.zircon.types.Types
public import sdk.vx.tcb.fidl.Schema

namespace Sdk.Vx.Tcb.Fidl.Ir

@[expose] public section

open Sdk.Vx.Tcb.Zircon.Types
open Sdk.Vx.Tcb.Fidl.Schema

/-! ### Channel Endpoint Handle Specification -/

/-- Canonical `FidlHandleSpec` for a FIDL channel endpoint (`client_end` / `server_end`). -/
def channelHandleSpec (nullable : Bool) : FidlHandleSpec :=
  { objType := ZX_OBJ_TYPE_CHANNEL, rights := ZX_DEFAULT_CHANNEL_RIGHTS, nullable := nullable }

/-! ### FIDL JSON IR AST -/

/-- Primitive scalar subtype in `fidlc` JSON IR (`kind_v2 = "primitive"`). -/
inductive IrPrimSubtype where
  | bool
  | int8
  | uint8
  | int16
  | uint16
  | int32
  | uint32
  | int64
  | uint64
  | float32
  | float64
  deriving DecidableEq, Repr

/-- Handle constraints in `fidlc` JSON IR (`kind_v2 = "handle"`). -/
structure IrHandleSpec where
  objType : ZxObjType
  rights : ZxRights
  nullable : Bool
  deriving DecidableEq, Repr

/-- Type reference in `fidlc` JSON IR (`kind_v2`-discriminated). -/
inductive IrType where
  | prim (subtype : IrPrimSubtype)
  | string (maxLen : Option Nat) (nullable : Bool)
  | vector (elem : IrType) (maxLen : Option Nat) (nullable : Bool)
  | array (elem : IrType) (count : Nat)
  | identifier (name : String) (nullable : Bool)
  | handle (spec : IrHandleSpec)
  | endpoint (role : String) (protocol : String) (nullable : Bool)
      (protocolTransport : String := "Channel")
  | internal (subtype : String)
  deriving DecidableEq, Repr

/-- Struct member declaration (`struct_declarations[].members[]`). -/
structure IrStructMember where
  name : String
  ty : IrType
  offset : Nat
  deriving DecidableEq, Repr

/-- Struct declaration (`struct_declarations[]`). -/
structure IrStructDecl where
  name : String
  size : Nat
  members : List IrStructMember
  isResource : Bool
  deriving DecidableEq, Repr

/-- Table member declaration (`table_declarations[].members[]`, non-reserved, 1-based slot index). -/
structure IrTableMember where
  ordinal : Nat
  name : String
  ty : IrType
  deriving DecidableEq, Repr

/-- Table declaration (`table_declarations[]`). -/
structure IrTableDecl where
  name : String
  members : List IrTableMember
  isResource : Bool
  deriving DecidableEq, Repr

/-- Union member declaration (`union_declarations[].members[]`, non-reserved, 64-bit wire tag). -/
structure IrUnionMember where
  ordinal : BitVec 64
  name : String
  ty : IrType
  deriving DecidableEq, Repr

/-- Union declaration (`union_declarations[]`). -/
structure IrUnionDecl where
  name : String
  members : List IrUnionMember
  strict : Bool
  isResource : Bool
  deriving DecidableEq, Repr

/-- Enum declaration (`enum_declarations[]`) carrying member names and unsigned raw values. -/
structure IrEnumDecl where
  name : String
  subtype : IrPrimSubtype
  strict : Bool
  members : List (String × Nat) := []
  deriving DecidableEq, Repr

/-- Bits declaration (`bits_declarations[]`) carrying known-bits mask and member names/values. -/
structure IrBitsDecl where
  name : String
  subtype : IrPrimSubtype
  strict : Bool
  mask : Nat
  members : List (String × Nat) := []
  deriving DecidableEq, Repr

/-- Protocol method declaration (`protocol_declarations[].methods[]`). -/
structure IrMethodDecl where
  name : String
  ordinal : BitVec 64
  strict : Bool
  hasRequest : Bool
  hasResponse : Bool
  requestPayload : Option IrType
  responsePayload : Option IrType
  deriving DecidableEq, Repr

/-- Protocol declaration (`protocol_declarations[]`). -/
structure IrProtocolDecl where
  name : String
  openness : FidlOpenness := .closed
  protocolTransport : String := "Channel"
  methods : List IrMethodDecl
  deriving DecidableEq, Repr

/-- Compiled FIDL library IR (`*.fidl.json`), including any referenced dependency
    declarations (`dep*`) and external Channel-transport protocol identifiers
    (`externalProtocols`). -/
structure IrLibraryDecl where
  name : String
  protocols : List IrProtocolDecl := []
  structs : List IrStructDecl := []
  tables : List IrTableDecl := []
  unions : List IrUnionDecl := []
  enums : List IrEnumDecl := []
  bits : List IrBitsDecl := []
  depStructs : List IrStructDecl := []
  depTables : List IrTableDecl := []
  depUnions : List IrUnionDecl := []
  depEnums : List IrEnumDecl := []
  depBits : List IrBitsDecl := []
  externalProtocols : List String := []
  deriving DecidableEq, Repr

/-! ### Lookup & Canonical Normalization Helpers -/

/-- Named IR declaration resolved from an `IrLibraryDecl`. -/
inductive IrDecl where
  | struct (s : IrStructDecl)
  | table (t : IrTableDecl)
  | union (u : IrUnionDecl)
  | enum (e : IrEnumDecl)
  | bits (b : IrBitsDecl)
  | protocol (p : IrProtocolDecl)
  | externalProtocol
  deriving DecidableEq, Repr

/-- Look up a named declaration in `lib` (local declarations first, then dependency
    declarations, then external protocol names). -/
def IrLibraryDecl.lookupDecl (lib : IrLibraryDecl) (name : String) : Option IrDecl :=
  match lib.structs.find? (fun s => s.name == name) with
  | some s => some (.struct s)
  | none =>
  match lib.tables.find? (fun t => t.name == name) with
  | some t => some (.table t)
  | none =>
  match lib.unions.find? (fun u => u.name == name) with
  | some u => some (.union u)
  | none =>
  match lib.enums.find? (fun e => e.name == name) with
  | some e => some (.enum e)
  | none =>
  match lib.bits.find? (fun b => b.name == name) with
  | some b => some (.bits b)
  | none =>
  match lib.protocols.find? (fun p => p.name == name) with
  | some p => some (.protocol p)
  | none =>
  match lib.depStructs.find? (fun s => s.name == name) with
  | some s => some (.struct s)
  | none =>
  match lib.depTables.find? (fun t => t.name == name) with
  | some t => some (.table t)
  | none =>
  match lib.depUnions.find? (fun u => u.name == name) with
  | some u => some (.union u)
  | none =>
  match lib.depEnums.find? (fun e => e.name == name) with
  | some e => some (.enum e)
  | none =>
  match lib.depBits.find? (fun b => b.name == name) with
  | some b => some (.bits b)
  | none =>
  if lib.externalProtocols.contains name then some .externalProtocol else none

/-- Look up a local protocol declaration by qualified name. -/
def IrLibraryDecl.findProtocol (lib : IrLibraryDecl) (name : String) : Option IrProtocolDecl :=
  lib.protocols.find? (fun p => p.name == name)

/-- Look up a method declaration inside a protocol by method name. -/
def IrProtocolDecl.findMethodByName (p : IrProtocolDecl) (name : String) : Option IrMethodDecl :=
  p.methods.find? (fun m => m.name == name)

/-- Look up a method declaration inside a protocol by 64-bit wire ordinal. -/
def IrProtocolDecl.findMethodByOrdinal (p : IrProtocolDecl) (ord : BitVec 64) : Option IrMethodDecl :=
  p.methods.find? (fun m => m.ordinal == ord)

/-- Structural `Option` list map (kernel-reducible without `Monad` overhead). -/
def mapOpt {α β : Type} (f : α → Option β) : List α → Option (List β)
  | [] => some []
  | a :: as =>
    match f a with
    | none => none
    | some b =>
      match mapOpt f as with
      | none => none
      | some bs => some (b :: bs)

/-- Insert `x` into an ascending duplicate-free `List Nat`. -/
def insertSortedNat (x : Nat) : List Nat → List Nat
  | [] => [x]
  | y :: ys =>
    if x < y then x :: y :: ys
    else if x == y then y :: ys
    else y :: insertSortedNat x ys

/-- Canonical ascending duplicate-free ordering of raw strict-enum member values. -/
def sortDedupNat : List Nat → List Nat
  | [] => []
  | x :: xs => insertSortedNat x (sortDedupNat xs)

/-- Round `n` up to the next multiple of `align` (`align ≥ 1`). -/
def alignUp (n align : Nat) : Nat :=
  ((n + align - 1) / align) * align

/-- Check that struct fields satisfy exact FIDL v2 natural alignment and struct size rules:
    - empty structs (`[]`) must have `inlineSize == 1` (FIDL v2 1-byte empty-struct wire rule),
    - each field `f` has `1 ≤ f.ty.inlineSize`, `1 ≤ f.ty.alignment` (positive natural
      alignment; unboxed inline struct cycles are rejected separately via `inlineStructs`
      in `lowerIrIdent`), `f.offset == alignUp pos f.ty.alignment`, and
      `f.offset + f.ty.inlineSize ≤ inlineSize`,
    - non-empty structs have `inlineSize == alignUp lastEnd maxAlign`. -/
def structOffsetsValid (inlineSize pos maxAlign : Nat) : List FidlField → Bool
  | [] =>
    if pos == 0 then inlineSize == 1
    else inlineSize == alignUp pos maxAlign
  | f :: fs =>
    let fSize := f.ty.inlineSize
    let fAlign := f.ty.alignment
    1 ≤ fSize && 1 ≤ fAlign &&
      f.offset == alignUp pos fAlign &&
      f.offset + fSize ≤ inlineSize &&
      structOffsetsValid inlineSize (f.offset + fSize) (max maxAlign fAlign) fs

/-- Check that table field ordinals are strictly increasing and non-zero. -/
def tableOrdinalsValid (prev : Nat) : List FidlTableField → Bool
  | [] => true
  | f :: fs => prev < f.ordinal && tableOrdinalsValid f.ordinal fs

/-- Check that 64-bit union variant ordinals are strictly increasing and non-zero. -/
def unionOrdinalsValid (prev : BitVec 64) : List FidlUnionVariant → Bool
  | [] => true
  | v :: vs => prev < v.ordinal && unionOrdinalsValid v.ordinal vs

/-- Check that a list of 64-bit method ordinals contains no duplicates. -/
def methodOrdinalsDistinct : List (BitVec 64) → Bool
  | [] => true
  | o :: os => !os.contains o && methodOrdinalsDistinct os

/-- Check that a list of declaration / member / method names contains no duplicates. -/
def stringsDistinct : List String → Bool
  | [] => true
  | s :: ss => !ss.contains s && stringsDistinct ss

/-- Deduplicate a `List String` while preserving first-occurrence order. -/
def dedupStringsAux (seen : List String) : List String → List String
  | [] => []
  | s :: ss =>
    if seen.contains s then dedupStringsAux seen ss
    else s :: dedupStringsAux (s :: seen) ss

def dedupStrings (ss : List String) : List String :=
  dedupStringsAux [] ss

/-! ### Canonical IR-to-`Schema` Lowering -/

/-- Lower an `IrPrimSubtype` to its trusted `FidlPrimType`. -/
def lowerIrPrim : IrPrimSubtype → FidlPrimType
  | .bool => .bool
  | .int8 => .int8
  | .uint8 => .uint8
  | .int16 => .int16
  | .uint16 => .uint16
  | .int32 => .int32
  | .uint32 => .uint32
  | .int64 => .int64
  | .uint64 => .uint64
  | .float32 => .float32
  | .float64 => .float64

/-- Structurally lower an `IrType` tree (`vector` / `array` recurse on `IrType` with no
    nesting-depth cap), delegating inline `.identifier` references to `onIdentInline` and
    out-of-line `.vector` element references to `onIdentOol` (resetting inline-struct cycle
    tracking across the out-of-line `vector` boundary). -/
def lowerIrTypeStep (lib : IrLibraryDecl)
    (onIdentInline onIdentOol : String → Bool → Option FidlType) : IrType → Option FidlType
  | .prim p => some (.prim (lowerIrPrim p))
  | .string maxLen nullable => some (.string maxLen nullable)
  | .vector elem maxLen nullable =>
    match lowerIrTypeStep lib onIdentOol onIdentOol elem with
    | some e => some (.vector e maxLen nullable)
    | none => none
  | .array elem count =>
    if count == 0 then none
    else
      match lowerIrTypeStep lib onIdentInline onIdentOol elem with
      | some e => some (.array e count)
      | none => none
  | .handle spec =>
    some (.handle { objType := spec.objType, rights := spec.rights, nullable := spec.nullable })
  | .endpoint role protoName nullable transport =>
    let localTransportOk := match lib.findProtocol protoName with
      | some p => p.protocolTransport == "Channel"
      | none => true
    if (role == "client" || role == "server") && transport == "Channel" && localTransportOk then
      some (.handle (channelHandleSpec nullable))
    else
      none
  | .internal s =>
    if s == "framework_error" then
      some (.strictEnum .int32 [frameworkErrUnknownMethod.toNat])
    else
      none
  | .identifier name nullable => onIdentInline name nullable

/-- Internal cardinality bound on distinct expandable composite declarations (`struct`,
    `table`, `union`, local or dependency) in `lib`, plus `1` for terminal cycle/leaf checks. -/
def IrLibraryDecl.compositeDeclBound (lib : IrLibraryDecl) : Nat :=
  lib.structs.length + lib.tables.length + lib.unions.length +
  lib.depStructs.length + lib.depTables.length + lib.depUnions.length + 1

/-- Resolve and lower a named `.identifier` declaration in `lib`, tracking `visiting`
    composite declaration names to break recursive cycles via `FidlType.ref` (carrying
    alignment `8`, since every legal FIDL cycle crosses an 8-byte-aligned `box`, `vector`,
    `table`, or `union` boundary) and `inlineStructs` to reject unboxed inline struct cycles.
    Decrements `declSteps` only when expanding an unvisited composite (`struct` / `table` /
    `union`). -/
def lowerIrIdent (lib : IrLibraryDecl) (visiting inlineStructs : List String) :
    Nat → String → Bool → Option FidlType
  | 0, _, _ => none
  | declSteps + 1, name, nullable =>
    match lib.lookupDecl name with
    | none => none
    | some (.struct s) =>
      if visiting.contains name then
        if !nullable && inlineStructs.contains name then
          none
        else
          let refTy : FidlType := .ref name s.size 8
          some (if nullable then .box refTy else refTy)
      else
        let inl' := if nullable then [name] else name :: inlineStructs
        match mapOpt (fun m =>
          match lowerIrTypeStep lib
              (lowerIrIdent lib (name :: visiting) inl' declSteps)
              (lowerIrIdent lib (name :: visiting) [] declSteps) m.ty with
          | some mty => some { name := m.name, ty := mty, offset := m.offset : FidlField }
          | none => none) s.members with
        | none => none
        | some fs =>
          if !structOffsetsValid s.size 0 1 fs || !stringsDistinct (fs.map (fun f => f.name)) then none
          else
            let st : FidlType := .struct s.size fs s.isResource
            some (if nullable then .box st else st)
    | some (.table tb) =>
      if nullable then none
      else if visiting.contains name then
        some (.ref name 16 8)
      else
        let onOol := lowerIrIdent lib (name :: visiting) [] declSteps
        match mapOpt (fun m =>
          match lowerIrTypeStep lib onOol onOol m.ty with
          | some mty => some { ordinal := m.ordinal, name := m.name, ty := mty : FidlTableField }
          | none => none) tb.members with
        | none => none
        | some fs =>
          if !tableOrdinalsValid 0 fs || !stringsDistinct (fs.map (fun f => f.name)) then none
          else some (.table fs tb.isResource)
    | some (.union u) =>
      if visiting.contains name then
        let key := if nullable then name ++ ":optional" else name
        some (.ref key 16 8)
      else
        let onOol := lowerIrIdent lib (name :: visiting) [] declSteps
        match mapOpt (fun m =>
          match lowerIrTypeStep lib onOol onOol m.ty with
          | some mty => some { ordinal := m.ordinal, name := m.name, ty := mty : FidlUnionVariant }
          | none => none) u.members with
        | none => none
        | some vs =>
          if !unionOrdinalsValid 0#64 vs || !stringsDistinct (vs.map (fun v => v.name)) then none
          else some (.union vs (!u.strict) nullable u.isResource)
    | some (.enum en) =>
      if nullable then none
      else
        let p := lowerIrPrim en.subtype
        let limit := 2 ^ (8 * p.inlineSize)
        if p == .bool || p == .float32 || p == .float64 ||
            !en.members.all (fun m => m.2 < limit) ||
            !stringsDistinct (en.members.map (fun m => m.1)) then
          none
        else if en.strict then
          some (.strictEnum p (sortDedupNat (en.members.map (fun m => m.2))))
        else
          some (.prim p)
    | some (.bits b) =>
      if nullable then none
      else
        let p := lowerIrPrim b.subtype
        let limit := 2 ^ (8 * p.inlineSize)
        let isUnsigned := p == .uint8 || p == .uint16 || p == .uint32 || p == .uint64
        if !isUnsigned ||
            b.mask ≥ limit ||
            !b.members.all (fun m => m.2 < limit && (m.2 &&& b.mask) == m.2) ||
            !stringsDistinct (b.members.map (fun m => m.1)) then
          none
        else if b.strict then
          some (.strictBits p b.mask)
        else
          some (.prim p)
    | some (.protocol p) =>
      if p.protocolTransport == "Channel" then
        some (.handle (channelHandleSpec nullable))
      else
        none
    | some .externalProtocol =>
      some (.handle (channelHandleSpec nullable))

/-- Canonical total lowering of an `IrType` against `lib`. -/
def lowerIrType (lib : IrLibraryDecl) (ty : IrType) : Option FidlType :=
  let onIdent := lowerIrIdent lib [] [] lib.compositeDeclBound
  lowerIrTypeStep lib onIdent onIdent ty

/-- Canonical total lowering of a named declaration (`name`) in `lib`. -/
def lowerIrNamedType (lib : IrLibraryDecl) (name : String) : Option FidlType :=
  lowerIrType lib (.identifier name false)

/-- Lower an optional method payload type. -/
def lowerIrPayload (lib : IrLibraryDecl) : Option IrType → Option (Option FidlType)
  | none => some none
  | some t =>
    match lowerIrType lib t with
    | some ty => some (some ty)
    | none => none

/-- Canonical total lowering of a protocol method declaration to `FidlMethod`, enforcing
    a non-zero 64-bit ordinal and translating `(hasRequest, hasResponse)` into
    `FidlMethodKind` (rejecting methods with neither direction or with a payload attached
    to an absent direction). -/
def lowerIrMethod (lib : IrLibraryDecl) (m : IrMethodDecl) : Option FidlMethod :=
  if m.ordinal == 0#64 then
    none
  else
    match m.hasRequest, m.hasResponse, m.requestPayload, m.responsePayload with
    | true, false, reqIr, none =>
      match lowerIrPayload lib reqIr with
      | some req => some { name := m.name, ordinal := m.ordinal, strict := m.strict, kind := .oneWay req }
      | none => none
    | true, true, reqIr, respIr =>
      match lowerIrPayload lib reqIr, lowerIrPayload lib respIr with
      | some req, some resp =>
        some { name := m.name, ordinal := m.ordinal, strict := m.strict, kind := .twoWay req resp }
      | _, _ => none
    | false, true, none, respIr =>
      match lowerIrPayload lib respIr with
      | some resp => some { name := m.name, ordinal := m.ordinal, strict := m.strict, kind := .event resp }
      | none => none
    | _, _, _, _ => none

/-- Canonical total lowering of a protocol declaration to `FidlProtocol`, enforcing
    distinct non-zero method ordinals, distinct method names, and exact openness fidelity. -/
def lowerIrProtocol (lib : IrLibraryDecl) (p : IrProtocolDecl) : Option FidlProtocol :=
  if p.protocolTransport != "Channel" ||
      !methodOrdinalsDistinct (p.methods.map (fun m => m.ordinal)) ||
      !stringsDistinct (p.methods.map (fun m => m.name)) then
    none
  else
    match mapOpt (lowerIrMethod lib) p.methods with
    | none => none
    | some ms => some { name := p.name, methods := ms, openness := p.openness }

/-- Lower every local protocol in `lib` (in IR declaration order). -/
def lowerIrProtocols (lib : IrLibraryDecl) : Option (List FidlProtocol) :=
  mapOpt (lowerIrProtocol lib) lib.protocols

/-- Lower every local named struct, table, and union in `lib` (structs, then tables, then unions). -/
def lowerIrNamedTypes (lib : IrLibraryDecl) : Option (List (String × FidlType)) :=
  let names : List String :=
    lib.structs.map (fun s => s.name) ++
    lib.tables.map (fun t => t.name) ++
    lib.unions.map (fun u => u.name)
  mapOpt (fun n =>
    match lowerIrNamedType lib n with
    | some ty => some (n, ty)
    | none => none) names

/-! ### Recursive `FidlTypeEnv` Lowering -/

/-- Structurally collect all recursive `.ref` target names appearing anywhere inside `t`. -/
def collectFidlRefNames : FidlType → List String
  | .ref name _ _ => [name]
  | .box inner => collectFidlRefNames inner
  | .vector e _ _ => collectFidlRefNames e
  | .array e _ => collectFidlRefNames e
  | .struct _ fs _ => goFields fs
  | .table fs _ => goTableFields fs
  | .union vs _ _ _ => goVariants vs
  | _ => []
where
  goFields : List FidlField → List String
    | [] => []
    | ⟨_, ty, _⟩ :: fs => collectFidlRefNames ty ++ goFields fs
  goTableFields : List FidlTableField → List String
    | [] => []
    | ⟨_, _, ty⟩ :: fs => collectFidlRefNames ty ++ goTableFields fs
  goVariants : List FidlUnionVariant → List String
    | [] => []
    | ⟨_, _, ty⟩ :: vs => collectFidlRefNames ty ++ goVariants vs
termination_by structural t => t

/-- Resolve one recursive `.ref` key (including `:optional` recursive unions) against `lib`. -/
def lowerIrTypeEnvEntry (lib : IrLibraryDecl) (rname : String) : Option FidlType :=
  match (lib.unions ++ lib.depUnions).find? (fun u => u.name ++ ":optional" == rname) with
  | some u => lowerIrType lib (.identifier u.name true)
  | none => lowerIrNamedType lib rname

/-- Breadth-first closure resolving every distinct transitive `.ref` key; deduplicates queued
    keys so each distinct `.ref` consumes at most one step of `remKeys` (bounded by
    `2 * lib.compositeDeclBound`, covering both required and `:optional` union keys). -/
def lowerIrTypeEnvAux (lib : IrLibraryDecl) :
    Nat → List String → FidlTypeEnv → Option FidlTypeEnv
  | _, [], acc => some acc
  | 0, _ :: _, _ => none
  | remKeys + 1, r :: rs, acc =>
    let rsClean := rs.filter (fun x => x != r && !acc.any (fun e => e.1 == x))
    if acc.any (fun e => e.1 == r) then
      lowerIrTypeEnvAux lib remKeys rsClean acc
    else
      match lowerIrTypeEnvEntry lib r with
      | none => none
      | some ty =>
        let more := dedupStrings (collectFidlRefNames ty)
        let fresh := more.filter (fun m => m != r && !rsClean.contains m && !acc.any (fun e => e.1 == m))
        lowerIrTypeEnvAux lib remKeys (rsClean ++ fresh) (acc ++ [(r, ty)])

/-- Canonical total lowering of the recursive `FidlTypeEnv` resolving every `.ref`
    reachable from `protos` and `types` under `lib` (empty when no `.ref` occurs). -/
def lowerIrTypeEnv (lib : IrLibraryDecl)
    (protos : List FidlProtocol) (types : List (String × FidlType)) : Option FidlTypeEnv :=
  let roots : List FidlType :=
    types.map (fun p => p.2) ++
    protos.flatMap (fun p => p.methods.flatMap (fun m =>
      m.requestType.toList ++ m.responseType.toList))
  let initRefs := dedupStrings (roots.flatMap collectFidlRefNames)
  if initRefs.isEmpty then some []
  else lowerIrTypeEnvAux lib (2 * lib.compositeDeclBound) initRefs []

/-! ### Declarative IR Conformance Predicates -/

/-- `ty` is the exact canonical lowering of `irTy` under `lib`. -/
def FidlTypeMatchesIr (lib : IrLibraryDecl) (irTy : IrType) (ty : FidlType) : Prop :=
  lowerIrType lib irTy = some ty

/-- `ty` is the exact canonical lowering of named declaration `name` in `lib`. -/
def FidlNamedTypeMatchesIr (lib : IrLibraryDecl) (name : String) (ty : FidlType) : Prop :=
  lowerIrNamedType lib name = some ty

/-- `m` is the exact canonical lowering of `irMethod` under `lib`. -/
def FidlMethodMatchesIr (lib : IrLibraryDecl) (irMethod : IrMethodDecl) (m : FidlMethod) : Prop :=
  lowerIrMethod lib irMethod = some m

/-- `proto` is the exact canonical lowering of `irProto` under `lib`, tying method names
    to wire ordinals, strictness, openness, and lowered request/response payload schemas. -/
def FidlProtocolMatchesIr (lib : IrLibraryDecl) (irProto : IrProtocolDecl)
    (proto : FidlProtocol) : Prop :=
  lowerIrProtocol lib irProto = some proto

/-- All generated `protos`, named `types`, and recursive `typeEnv` of a FIDL library
    exactly match `lib`. -/
def FidlLibraryMatchesIr (lib : IrLibraryDecl)
    (protos : List FidlProtocol) (types : List (String × FidlType))
    (typeEnv : FidlTypeEnv) : Prop :=
  lowerIrProtocols lib = some protos ∧
  lowerIrNamedTypes lib = some types ∧
  lowerIrTypeEnv lib protos types = some typeEnv

end

end Sdk.Vx.Tcb.Fidl.Ir
