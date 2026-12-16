/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
Strongly-typed Lean AST for Fuchsia's compiled `fidlc` JSON IR (`*.fidl.json`)
and a pure, total parser from `Lean.Json` into it (untrusted tooling,
`role = "proof"`).

Only the subset of the IR needed to lower FIDL wire types and protocols is
modeled: libraries, protocols, methods, structs, tables, unions, enums, bits,
type references (`kind_v2`), `type_shape_v2`, and `field_shape_v2`.

Every recursive descent is bounded by explicit `fuel`, so all functions are
total and structurally recursive (no `partial`), keeping the parser amenable to
future formal reasoning.
-/
import Lean.Data.Json

namespace FidlgenCurry.Ir

open Lean (Json)

/-! ### IR Data Model -/

/-- `type_shape_v2`: fidlc's computed FIDL v2 wire layout of a type. -/
structure IrTypeShapeV2 where
  inlineSize : Nat
  alignment : Nat
  depth : Nat
  maxHandles : Nat
  maxOutOfLine : Nat
  hasPadding : Bool
  hasFlexibleEnvelope : Bool
  deriving Repr, BEq, Inhabited

/-- `field_shape_v2`: fidlc's computed offset and trailing padding of a struct member. -/
structure IrFieldShapeV2 where
  offset : Nat
  padding : Nat
  deriving Repr, BEq, Inhabited

/-- A fidlc type reference (`kind_v2` discriminated), each carrying its `type_shape_v2`. -/
inductive IrType where
  /-- `kind_v2 = "primitive"` (`subtype` = `bool`, `uint32`, `float64`, ...). -/
  | primitive (subtype : String) (shape : IrTypeShapeV2)
  /-- `kind_v2 = "string"`. -/
  | string (maxLen : Option Nat) (nullable : Bool) (shape : IrTypeShapeV2)
  /-- `kind_v2 = "vector"`. -/
  | vector (elem : IrType) (maxLen : Option Nat) (nullable : Bool) (shape : IrTypeShapeV2)
  /-- `kind_v2 = "array"`. -/
  | array (elem : IrType) (count : Nat) (shape : IrTypeShapeV2)
  /-- `kind_v2 = "identifier"` referencing a named declaration (`library/Name`). -/
  | identifier (name : String) (nullable : Bool) (shape : IrTypeShapeV2)
  /-- `kind_v2 = "handle"` (`obj_type` and `rights` are `zx_obj_type_t` / `zx_rights_t`). -/
  | handle (subtype : String) (objType : Nat) (rights : Nat) (nullable : Bool) (shape : IrTypeShapeV2)
  /-- `kind_v2 = "endpoint"` (`client_end:P` / `server_end:P`). -/
  | endpoint (role : String) (protocol : String) (nullable : Bool) (shape : IrTypeShapeV2)
  /-- `kind_v2 = "internal"` (e.g. `framework_error`). -/
  | internal (subtype : String) (shape : IrTypeShapeV2)
  deriving Repr, Inhabited

/-- The `type_shape_v2` attached to any type reference. -/
def IrType.shape : IrType → IrTypeShapeV2
  | .primitive _ s => s
  | .string _ _ s => s
  | .vector _ _ _ s => s
  | .array _ _ s => s
  | .identifier _ _ s => s
  | .handle _ _ _ _ s => s
  | .endpoint _ _ _ s => s
  | .internal _ s => s

/-- Struct member (`struct_declarations[].members[]`). -/
structure IrStructMember where
  name : String
  type : IrType
  fieldShape : IrFieldShapeV2
  deriving Repr, Inhabited

/-- Struct declaration (`struct_declarations[]`). -/
structure IrStruct where
  name : String
  members : List IrStructMember
  resource : Bool
  isAnonymous : Bool
  shape : IrTypeShapeV2
  isEmptySuccessStruct : Bool := false
  deriving Repr, Inhabited

/-- Table member (`table_declarations[].members[]`); reserved members are dropped. -/
structure IrTableMember where
  ordinal : Nat
  name : String
  type : IrType
  deriving Repr, Inhabited

/-- Table declaration (`table_declarations[]`). -/
structure IrTable where
  name : String
  members : List IrTableMember
  strict : Bool
  resource : Bool
  shape : IrTypeShapeV2
  deriving Repr, Inhabited

/-- Union member (`union_declarations[].members[]`); reserved members are dropped. -/
structure IrUnionMember where
  ordinal : Nat
  name : String
  type : IrType
  deriving Repr, Inhabited

/-- Union declaration (`union_declarations[]`). -/
structure IrUnion where
  name : String
  members : List IrUnionMember
  strict : Bool
  resource : Bool
  isResult : Bool
  shape : IrTypeShapeV2
  deriving Repr, Inhabited

/-- Enum member (`enum_declarations[].members[]`). -/
structure IrEnumMember where
  name : String
  value : String
  deriving Repr, Inhabited

/-- Enum declaration (`enum_declarations[]`), lowered to its underlying primitive. -/
structure IrEnum where
  name : String
  subtype : String
  strict : Bool
  members : List IrEnumMember := []
  deriving Repr, Inhabited

/-- Bits member (`bits_declarations[].members[]`). -/
structure IrBitsMember where
  name : String
  value : String
  deriving Repr, Inhabited

/-- Bits declaration (`bits_declarations[]`), lowered to its underlying primitive. -/
structure IrBits where
  name : String
  subtype : String
  strict : Bool
  mask : Nat
  members : List IrBitsMember := []
  deriving Repr, Inhabited

/-- Protocol method (`protocol_declarations[].methods[]`). -/
structure IrMethod where
  name : String
  /-- 64-bit method ordinal (fidlc emits it as a decimal JSON integer). -/
  ordinal : Nat
  strict : Bool
  hasRequest : Bool
  requestPayload : Option IrType
  hasResponse : Bool
  responsePayload : Option IrType
  deriving Repr, Inhabited

/-- Protocol declaration (`protocol_declarations[]`). -/
structure IrProtocol where
  name : String
  openness : String
  methods : List IrMethod
  /-- Optional wire protocol name from `@discoverable` / `@discoverable(name="...")`. -/
  discoverableName : Option String := none
  /-- Protocol transport (`"Channel"`, `"Driver"`, `"Syscall"`, ...), validated at lowering time. -/
  protocolTransport : String := "Channel"
  deriving Repr, Inhabited

/-- Constant declaration (`const_declarations[]`), primitive literals. -/
structure IrConst where
  name : String
  subtype : String
  value : String
  deriving Repr, Inhabited

/-- Summary of an external declaration listed in `library_dependencies[].declarations`. -/
structure IrDepDecl where
  name : String
  kind : String
  shape : Option IrTypeShapeV2 := none
  deriving Repr, Inhabited

/-- Summary of an external library listed in `library_dependencies[]`. -/
structure IrLibraryDep where
  name : String
  declarations : List IrDepDecl := []
  deriving Repr, Inhabited

/-- A parsed dependency library loaded via `--dep-ir` (non-recursive mirror of `IrLibrary`). -/
structure IrDepLibrary where
  name : String
  protocols : List IrProtocol
  structs : List IrStruct
  tables : List IrTable
  unions : List IrUnion
  enums : List IrEnum
  bits : List IrBits
  consts : List IrConst := []
  endpointTransports : List (String × String) := []
  deriving Repr, Inhabited

/-- A complete compiled FIDL library (`*.fidl.json`). -/
structure IrLibrary where
  name : String
  protocols : List IrProtocol
  structs : List IrStruct
  tables : List IrTable
  unions : List IrUnion
  enums : List IrEnum
  bits : List IrBits
  consts : List IrConst := []
  libraryDeps : List IrLibraryDep := []
  deps : List IrDepLibrary := []
  /-- `(protocolName, transport)` pairs recorded for non-`"Channel"` endpoints in the JSON IR. -/
  endpointTransports : List (String × String) := []
  deriving Repr, Inhabited

/-- Project a parsed `IrLibrary` into an `IrDepLibrary` for cross-library lookup. -/
def IrLibrary.toDep (lib : IrLibrary) : IrDepLibrary := {
  name := lib.name
  protocols := lib.protocols
  structs := lib.structs
  tables := lib.tables
  unions := lib.unions
  enums := lib.enums
  bits := lib.bits
  consts := lib.consts
  endpointTransports := lib.endpointTransports
}

/-! ### Total JSON Accessors -/

/-- Fetch a mandatory object field. -/
def field (j : Json) (k : String) : Except String Json :=
  match j.getObjVal? k with
  | .ok v => .ok v
  | .error _ => .error s!"missing field '{k}'"

/-- Fetch an optional object field (absent or `null` yields `none`). -/
def fieldOpt (j : Json) (k : String) : Option Json :=
  match j.getObjVal? k with
  | .ok .null => none
  | .ok v => some v
  | .error _ => none

/-- Fetch a mandatory string field. -/
def str (j : Json) (k : String) : Except String String := do
  match (← field j k).getStr? with
  | .ok s => .ok s
  | .error _ => .error s!"field '{k}' is not a string"

/-- Fetch a mandatory natural-number field (exact for 64-bit ordinals). -/
def nat (j : Json) (k : String) : Except String Nat := do
  match (← field j k).getNat? with
  | .ok n => .ok n
  | .error _ => .error s!"field '{k}' is not a natural number"

/-- Fetch an optional natural-number field. -/
def natOpt (j : Json) (k : String) : Except String (Option Nat) :=
  match fieldOpt j k with
  | none => .ok none
  | some v =>
    match v.getNat? with
    | .ok n => .ok (some n)
    | .error _ => .error s!"field '{k}' is not a natural number"

/-- Fetch a mandatory boolean field. -/
def bool (j : Json) (k : String) : Except String Bool := do
  match (← field j k).getBool? with
  | .ok b => .ok b
  | .error _ => .error s!"field '{k}' is not a boolean"

/-- Fetch a boolean field, defaulting when absent. -/
def boolD (j : Json) (k : String) (dflt : Bool) : Except String Bool :=
  match fieldOpt j k with
  | none => .ok dflt
  | some v =>
    match v.getBool? with
    | .ok b => .ok b
    | .error _ => .error s!"field '{k}' is not a boolean"

/-- Fetch an array field, defaulting to `[]` when absent. -/
def arrD (j : Json) (k : String) : Except String (List Json) :=
  match fieldOpt j k with
  | none => .ok []
  | some v =>
    match v.getArr? with
    | .ok a => .ok a.toList
    | .error _ => .error s!"field '{k}' is not an array"

/-- Prefix an error message with context. -/
def withCtx {α : Type} (ctx : String) : Except String α → Except String α
  | .ok a => .ok a
  | .error e => .error s!"{ctx}: {e}"

/-! ### Parsers -/

/-- Parse a `type_shape_v2` object. -/
def parseTypeShape (j : Json) : Except String IrTypeShapeV2 := do
  return {
    inlineSize := ← nat j "inline_size"
    alignment := ← nat j "alignment"
    depth := ← nat j "depth"
    maxHandles := ← nat j "max_handles"
    maxOutOfLine := ← nat j "max_out_of_line"
    hasPadding := ← boolD j "has_padding" false
    hasFlexibleEnvelope := ← boolD j "has_flexible_envelope" false
  }

/-- Parse a `field_shape_v2` object. -/
def parseFieldShape (j : Json) : Except String IrFieldShapeV2 := do
  return { offset := ← nat j "offset", padding := ← nat j "padding" }

/-- Parse a type reference (`kind_v2` discriminated); `fuel` bounds nesting depth. -/
def parseType : Nat → Json → Except String IrType
  | 0, _ => .error "type nesting too deep"
  | fuel + 1, j => do
    let kind ← str j "kind_v2"
    let shape ← parseTypeShape (← field j "type_shape_v2")
    match kind with
    | "primitive" => return .primitive (← str j "subtype") shape
    | "string" => return .string (← natOpt j "maybe_element_count") (← boolD j "nullable" false) shape
    | "vector" =>
      return .vector (← parseType fuel (← field j "element_type"))
        (← natOpt j "maybe_element_count") (← boolD j "nullable" false) shape
    | "array" =>
      return .array (← parseType fuel (← field j "element_type")) (← nat j "element_count") shape
    | "identifier" => return .identifier (← str j "identifier") (← boolD j "nullable" false) shape
    | "handle" =>
      let sub ← str j "subtype"
      let objType ← nat j "obj_type"
      let rights ← nat j "rights"
      if objType ≥ 2 ^ 32 then
        .error s!"handle 'obj_type' {objType} exceeds 32-bit unsigned range"
      else if rights ≥ 2 ^ 32 then
        .error s!"handle 'rights' {rights} exceeds 32-bit unsigned range"
      else
        return .handle sub objType rights (← boolD j "nullable" false) shape
    | "endpoint" =>
      let role ← str j "role"
      if role != "client" && role != "server" then
        .error s!"unsupported endpoint role '{role}' (expected client or server)"
      match fieldOpt j "protocol_transport" with
      | none => pure ()
      | some tj =>
        match tj.getStr? with
        | .ok _ => pure ()
        | .error _ => .error "field 'protocol_transport' is not a string"
      return .endpoint role (← str j "protocol") (← boolD j "nullable" false) shape
    | "internal" => return .internal (← str j "subtype") shape
    | k => .error s!"unsupported kind_v2 '{k}'"

/-- Default fuel for type nesting (FIDL limits nesting depth to 32 out-of-line levels). -/
def typeFuel : Nat := 64

/-- Parse a list element-wise. -/
def parseList {α : Type} (p : Json → Except String α) : List Json → Except String (List α)
  | [] => .ok []
  | j :: js => do
    let a ← p j
    let as ← parseList p js
    return a :: as

/-- Parse a list element-wise, dropping `none` results (e.g. reserved members). -/
def parseListFilter {α : Type} (p : Json → Except String (Option α)) :
    List Json → Except String (List α)
  | [] => .ok []
  | j :: js => do
    let a? ← p j
    let as ← parseListFilter p js
    return match a? with
      | some a => a :: as
      | none => as

/-- Parse a struct member. -/
def parseStructMember (j : Json) : Except String IrStructMember := do
  let name ← str j "name"
  withCtx s!"struct member '{name}'" do
    return {
      name := name
      type := ← parseType typeFuel (← field j "type")
      fieldShape := ← parseFieldShape (← field j "field_shape_v2")
    }

/-- Parse a struct declaration. -/
def parseStruct (j : Json) : Except String IrStruct := do
  let name ← str j "name"
  withCtx s!"struct '{name}'" do
    return {
      name := name
      members := ← parseList parseStructMember (← arrD j "members")
      resource := ← bool j "resource"
      isAnonymous := ← boolD j "is_anonymous" false
      shape := ← parseTypeShape (← field j "type_shape_v2")
      isEmptySuccessStruct := ← boolD j "is_empty_success_struct" false
    }

/-- Parse a table member (`none` for reserved members; requires `type` on non-reserved members). -/
def parseTableMember (j : Json) : Except String (Option IrTableMember) := do
  if ← boolD j "reserved" false then return none
  let tj ← field j "type"
  let name ← str j "name"
  withCtx s!"table member '{name}'" do
    return some { ordinal := ← nat j "ordinal", name := name, type := ← parseType typeFuel tj }

/-- Parse a table declaration. -/
def parseTable (j : Json) : Except String IrTable := do
  let name ← str j "name"
  withCtx s!"table '{name}'" do
    return {
      name := name
      members := ← parseListFilter parseTableMember (← arrD j "members")
      strict := ← boolD j "strict" false
      resource := ← bool j "resource"
      shape := ← parseTypeShape (← field j "type_shape_v2")
    }

/-- Parse a union member (`none` for reserved members; requires `type` on non-reserved members). -/
def parseUnionMember (j : Json) : Except String (Option IrUnionMember) := do
  if ← boolD j "reserved" false then return none
  let tj ← field j "type"
  let name ← str j "name"
  withCtx s!"union member '{name}'" do
    return some { ordinal := ← nat j "ordinal", name := name, type := ← parseType typeFuel tj }

/-- Parse a union declaration. -/
def parseUnion (j : Json) : Except String IrUnion := do
  let name ← str j "name"
  withCtx s!"union '{name}'" do
    return {
      name := name
      members := ← parseListFilter parseUnionMember (← arrD j "members")
      strict := ← bool j "strict"
      resource := ← bool j "resource"
      isResult := ← boolD j "is_result" false
      shape := ← parseTypeShape (← field j "type_shape_v2")
    }

/-- Extract the underlying primitive `subtype` of an enum/bits declaration. -/
def underlyingSubtype (j : Json) : Except String String :=
  match fieldOpt j "type" with
  | some tj =>
    match tj.getStr? with
    | .ok s => .ok s
    | .error _ => str tj "subtype"
  | none => .error "missing underlying type"

/-- Parse an enum member (`name` and literal `value.value`). -/
def parseEnumMember (j : Json) : Except String IrEnumMember := do
  let name ← str j "name"
  withCtx s!"enum member '{name}'" do
    let valObj ← field j "value"
    let val ← str valObj "value"
    return { name := name, value := val }

/-- Parse an enum declaration. -/
def parseEnum (j : Json) : Except String IrEnum := do
  let name ← str j "name"
  withCtx s!"enum '{name}'" do
    return {
      name := name
      subtype := ← underlyingSubtype j
      strict := ← bool j "strict"
      members := ← parseList parseEnumMember (← arrD j "members")
    }

/-- Parse a bits member (`name` and literal `value.value`). -/
def parseBitsMember (j : Json) : Except String IrBitsMember := do
  let name ← str j "name"
  withCtx s!"bits member '{name}'" do
    let valObj ← field j "value"
    let val ← str valObj "value"
    return { name := name, value := val }

/-- Parse a bits declaration (fail-closed on missing or unparseable `mask` / `strict`). -/
def parseBits (j : Json) : Except String IrBits := do
  let name ← str j "name"
  withCtx s!"bits '{name}'" do
    let maskJson ← field j "mask"
    let mask : Nat ←
      match maskJson.getNat? with
      | .ok n => .ok n
      | .error _ =>
        match maskJson.getStr? with
        | .ok s =>
          match s.toNat? with
          | some n => .ok n
          | none => .error s!"field 'mask' string '{s}' is not a natural number"
        | .error _ => .error "field 'mask' is neither a natural number nor a decimal string"
    return {
      name := name, subtype := ← underlyingSubtype j
      strict := ← bool j "strict", mask := mask
      members := ← parseList parseBitsMember (← arrD j "members")
    }

/-- Parse an optional payload type reference. -/
def parsePayload (j : Json) (k : String) : Except String (Option IrType) :=
  match fieldOpt j k with
  | none => .ok none
  | some tj => (parseType typeFuel tj).map some

/-- Parse a protocol method. -/
def parseMethod (j : Json) : Except String IrMethod := do
  let name ← str j "name"
  withCtx s!"method '{name}'" do
    return {
      name := name
      ordinal := ← nat j "ordinal"
      strict := ← bool j "strict"
      hasRequest := ← bool j "has_request"
      requestPayload := ← parsePayload j "maybe_request_payload"
      hasResponse := ← bool j "has_response"
      responsePayload := ← parsePayload j "maybe_response_payload"
    }

/-- Parse an optional `@discoverable` wire protocol name from `maybe_attributes` on protocol `pname`.

    Follows FIDL's `@discoverable` rules: if the attribute carries a `"name"` string
    argument, that string is used verbatim; otherwise `"lib.name/Proto"` defaults to
    `"lib.name.Proto"`. -/
def parseDiscoverableName (pname : String) (j : Json) : Except String (Option String) := do
  let attrs ← arrD j "maybe_attributes"
  let mut found : Option String := none
  for aj in attrs do
    if (← str aj "name") == "discoverable" then
      let args ← arrD aj "arguments"
      let mut customName : Option String := none
      for arg in args do
        if (← str arg "name") == "name" then
          let valObj ← field arg "value"
          customName := some (← str valObj "value")
      found := some (customName.getD (pname.replace "/" "."))
  return found

/-- Extract protocol transport from optional `protocol_transport` field or `@transport(...)`
    in `maybe_attributes` (defaulting to `"Channel"`; `"Channel"` compatibility is enforced
    during lowering after `--protocols` filtering). -/
def parseProtocolTransport (j : Json) : Except String String := do
  let mut tr : String ← match fieldOpt j "protocol_transport" with
    | none => .ok "Channel"
    | some tj =>
      match tj.getStr? with
      | .ok s => .ok s
      | .error _ => .error "field 'protocol_transport' is not a string"
  let attrs ← arrD j "maybe_attributes"
  for aj in attrs do
    if (← str aj "name") == "transport" then
      let args ← arrD aj "arguments"
      for arg in args do
        let valObj ← field arg "value"
        tr := ← str valObj "value"
  return tr

/-- Parse a protocol declaration (fail-closed on missing or unknown `openness`),
    extracting `discoverableName` and `protocolTransport` in the same single pass. -/
def parseProtocol (j : Json) : Except String IrProtocol := do
  let name ← str j "name"
  withCtx s!"protocol '{name}'" do
    let openness ← str j "openness"
    if openness != "closed" && openness != "ajar" && openness != "open" then
      throw s!"unsupported protocol openness '{openness}' (expected closed, ajar, or open)"
    return {
      name := name
      openness := openness
      methods := ← parseList parseMethod (← arrD j "methods")
      discoverableName := ← parseDiscoverableName name j
      protocolTransport := ← parseProtocolTransport j
    }

/-- Parse a primitive literal `const_declarations[]` entry (`none` for non-primitive or non-literal constants). -/
def parseConst (j : Json) : Except String (Option IrConst) := do
  let name ← str j "name"
  withCtx s!"const '{name}'" do
    let tyObj ← field j "type"
    if (← str tyObj "kind_v2") != "primitive" then
      return none
    let subtype ← str tyObj "subtype"
    let valObj ← field j "value"
    if (← str valObj "kind") != "literal" then
      return none
    let val ← str valObj "value"
    return some { name := name, subtype := subtype, value := val }

/-- Parse one `library_dependencies[].declarations[name]` summary entry. -/
def parseDepDecl (name : String) (j : Json) : Except String IrDepDecl := do
  let kind ← str j "kind"
  let shape ← match fieldOpt j "type_shape_v2" with
    | none => .ok none
    | some sj => (parseTypeShape sj).map some
  return { name := name, kind := kind, shape := shape }

/-- Parse a list of `(name, Json)` declaration entries. -/
def parseDepDecls : List (String × Json) → Except String (List IrDepDecl)
  | [] => .ok []
  | (k, v) :: rest => do
    let d ← withCtx s!"dep decl '{k}'" (parseDepDecl k v)
    let ds ← parseDepDecls rest
    return d :: ds

/-- Parse one `library_dependencies[]` entry. -/
def parseLibraryDep (j : Json) : Except String IrLibraryDep := do
  let name ← str j "name"
  withCtx s!"library_dependency '{name}'" do
    let decls ← match fieldOpt j "declarations" with
      | none => .ok []
      | some dj =>
        match dj.getObj? with
        | .error _ => .error "field 'declarations' is not an object"
        | .ok obj => parseDepDecls obj.toList
    return { name := name, declarations := decls }

private def dedupEndpointTransports :
    List (String × String) → List (String × String) → List (String × String)
  | [], _ => []
  | (p, tr) :: rest, seen =>
    if seen.any (fun e => e.1 == p && e.2 == tr) then dedupEndpointTransports rest seen
    else (p, tr) :: dedupEndpointTransports rest ((p, tr) :: seen)

private def collectJsonTypeEndpoints : Nat → Json → List (String × String)
  | 0, _ => []
  | fuel + 1, j =>
    match fieldOpt j "kind_v2" >>= (·.getStr?.toOption) with
    | some "endpoint" =>
      match fieldOpt j "protocol" >>= (·.getStr?.toOption),
            fieldOpt j "protocol_transport" >>= (·.getStr?.toOption) with
      | some proto, some tr =>
        if tr == "Channel" then [] else [(proto, tr)]
      | _, _ => []
    | some "vector" | some "array" =>
      match fieldOpt j "element_type" with
      | some ej => collectJsonTypeEndpoints fuel ej
      | none => []
    | _ => []

private def collectLibraryEndpointTransports (j : Json) : List (String × String) :=
  let fromProtos :=
    ((arrD j "protocol_declarations").toOption.getD []).flatMap fun pj =>
      ((arrD pj "methods").toOption.getD []).flatMap fun mj =>
        (match fieldOpt mj "maybe_request_payload" with
         | some tj => collectJsonTypeEndpoints typeFuel tj
         | none => []) ++
        (match fieldOpt mj "maybe_response_payload" with
         | some tj => collectJsonTypeEndpoints typeFuel tj
         | none => [])
  let fromStructs :=
    ((arrD j "struct_declarations").toOption.getD []).flatMap fun sj =>
      ((arrD sj "members").toOption.getD []).flatMap fun mj =>
        match fieldOpt mj "type" with
        | some tj => collectJsonTypeEndpoints typeFuel tj
        | none => []
  let fromTables :=
    ((arrD j "table_declarations").toOption.getD []).flatMap fun tbj =>
      ((arrD tbj "members").toOption.getD []).flatMap fun mj =>
        if (boolD mj "reserved" false).toOption.getD false then []
        else match fieldOpt mj "type" with
          | some tj => collectJsonTypeEndpoints typeFuel tj
          | none => []
  let fromUnions :=
    ((arrD j "union_declarations").toOption.getD []).flatMap fun uj =>
      ((arrD uj "members").toOption.getD []).flatMap fun mj =>
        if (boolD mj "reserved" false).toOption.getD false then []
        else match fieldOpt mj "type" with
          | some tj => collectJsonTypeEndpoints typeFuel tj
          | none => []
  dedupEndpointTransports (fromProtos ++ fromStructs ++ fromTables ++ fromUnions) []

/-- Parse a complete `*.fidl.json` IR document. -/
def parseLibrary (j : Json) : Except String IrLibrary := do
  return {
    name := ← str j "name"
    protocols := ← parseList parseProtocol (← arrD j "protocol_declarations")
    structs := ← parseList parseStruct (← arrD j "struct_declarations")
    tables := ← parseList parseTable (← arrD j "table_declarations")
    unions := ← parseList parseUnion (← arrD j "union_declarations")
    enums := ← parseList parseEnum (← arrD j "enum_declarations")
    bits := ← parseList parseBits (← arrD j "bits_declarations")
    consts := ← parseListFilter parseConst (← arrD j "const_declarations")
    libraryDeps := ← parseList parseLibraryDep (← arrD j "library_dependencies")
    endpointTransports := collectLibraryEndpointTransports j
  }

/-- Parse `*.fidl.json` text into an `IrLibrary`. -/
def parse (text : String) : Except String IrLibrary :=
  match Json.parse text with
  | .error e => .error s!"invalid JSON: {e}"
  | .ok j => parseLibrary j

/-! ### Declaration Lookup -/

/-- Kind of a named declaration. -/
inductive IrDecl where
  | struct (s : IrStruct)
  | table (t : IrTable)
  | union (u : IrUnion)
  | enum (e : IrEnum)
  | bits (b : IrBits)
  | protocol (p : IrProtocol)

/-- Look up a named declaration in a loaded dependency library. -/
def IrDepLibrary.lookup (lib : IrDepLibrary) (name : String) : Option IrDecl :=
  match lib.structs.find? (·.name == name) with
  | some s => some (.struct s)
  | none =>
  match lib.tables.find? (·.name == name) with
  | some t => some (.table t)
  | none =>
  match lib.unions.find? (·.name == name) with
  | some u => some (.union u)
  | none =>
  match lib.enums.find? (·.name == name) with
  | some e => some (.enum e)
  | none =>
  match lib.bits.find? (·.name == name) with
  | some b => some (.bits b)
  | none =>
  match lib.protocols.find? (·.name == name) with
  | some p => some (.protocol p)
  | none => none

/-- Look up a named declaration in the primary library only (ignoring `deps`). -/
def IrLibrary.lookupLocal (lib : IrLibrary) (name : String) : Option IrDecl :=
  lib.toDep.lookup name

/-- Look up a named declaration in `lib`, falling back to loaded dependency libraries (`deps`)
    and external protocol summaries in `libraryDeps`. -/
def IrLibrary.lookup (lib : IrLibrary) (name : String) : Option IrDecl :=
  match lib.lookupLocal name with
  | some d => some d
  | none =>
    match lib.deps.findSome? (fun d => d.lookup name) with
    | some d => some d
    | none =>
      lib.libraryDeps.findSome? (fun ld =>
        ld.declarations.findSome? (fun dd =>
          if dd.name == name && dd.kind == "protocol" then
            some (.protocol { name := dd.name, openness := "closed", methods := [] })
          else none))

/-- Unqualified declaration name (`fuchsia.io/Directory` ↦ `Directory`). -/
def shortName (qualified : String) : String :=
  (qualified.splitOn "/").getLast?.getD qualified

/-- Extract `(qualifiedProtocolName, wireProtocolName)` pairs from an already-parsed `IrLibrary`. -/
def IrLibrary.discoverables (lib : IrLibrary) : List (String × String) :=
  lib.protocols.filterMap fun p => p.discoverableName.map (p.name, ·)

/-- Resolve the transport of an endpoint referencing `protoName` (`"Channel"` unless recorded
    with a non-`"Channel"` transport in `endpointTransports`, `deps`, or protocol declarations). -/
def IrLibrary.endpointTransport (lib : IrLibrary) (protoName : String) : String :=
  match lib.endpointTransports.find? (fun p => p.1 == protoName && p.2 != "Channel") with
  | some (_, tr) => tr
  | none =>
    match lib.deps.findSome? (fun d =>
      d.endpointTransports.find? (fun p => p.1 == protoName && p.2 != "Channel")) with
    | some (_, tr) => tr
    | none =>
      match lib.lookup protoName with
      | some (.protocol p) => p.protocolTransport
      | _ => "Channel"

private def typeDeclRefs : Nat → IrType → List String
  | 0, _ => []
  | fuel + 1, t =>
    match t with
    | .identifier n _ _ => [n]
    | .vector e _ _ _ => typeDeclRefs fuel e
    | .array e _ _ => typeDeclRefs fuel e
    | .endpoint _ p _ _ => [p]
    | _ => []

private def dedupStrings : List String → List String → List String
  | [], _ => []
  | x :: xs, seen =>
    if seen.contains x then dedupStrings xs seen
    else x :: dedupStrings xs (x :: seen)

/-- Restrict `lib` to the requested qualified `wanted` protocol names, optional
    qualified local `extraTypes` (`struct`, `table`, `union`, `enum`, or `bits`),
    and the type declarations transitively referenced by those seeds, failing
    closed with `Except.error` if any requested declaration is absent or if
    reachability closure exhausts `fuel`. -/
def filterLibraryByProtocolsWithFuel (fuel : Nat) (lib : IrLibrary)
    (wanted : List String) (extraTypes : List String := []) : Except String IrLibrary := do
  for pname in wanted do
    if !(lib.protocols.any (·.name == pname)) then
      throw s!"requested protocol '{pname}' not found in library '{lib.name}'"
  for tname in extraTypes do
    match lib.lookupLocal tname with
    | some (.struct _) | some (.table _) | some (.union _) | some (.enum _) | some (.bits _) =>
      pure ()
    | _ =>
      throw s!"requested extra type '{tname}' not found in library '{lib.name}'"
  let keptProtos := lib.protocols.filter (fun p => wanted.contains p.name)
  let stepOnce (names : List String) : List String :=
    names.flatMap (fun n =>
      match lib.lookup n with
      | some (.struct s) => s.members.flatMap (fun m => typeDeclRefs typeFuel m.type)
      | some (.table t) => t.members.flatMap (fun m => typeDeclRefs typeFuel m.type)
      | some (.union u) => u.members.flatMap (fun m => typeDeclRefs typeFuel m.type)
      | _ => [])
  let rec closure : Nat → List String → Except String (List String)
    | 0, _ => .error s!"library '{lib.name}': protocol reachability closure exceeded fuel"
    | rem + 1, acc =>
      let fresh := (stepOnce acc).filter (fun n => !acc.contains n)
      if fresh.isEmpty then .ok acc
      else closure rem (acc ++ dedupStrings fresh [])
  let protoSeeds := keptProtos.flatMap (fun p => p.methods.flatMap (fun m =>
    (m.requestPayload.map (typeDeclRefs typeFuel) |>.getD []) ++
    (m.responsePayload.map (typeDeclRefs typeFuel) |>.getD [])))
  let seeds := dedupStrings (protoSeeds ++ extraTypes) []
  let reachable ←
    if seeds.isEmpty then .ok []
    else closure fuel seeds
  return {
    name := lib.name
    consts := lib.consts
    libraryDeps := lib.libraryDeps
    deps := lib.deps
    endpointTransports := lib.endpointTransports.filter (fun (p, _) => reachable.contains p)
    structs := lib.structs.filter (fun s => reachable.contains s.name)
    tables := lib.tables.filter (fun t => reachable.contains t.name)
    unions := lib.unions.filter (fun u => reachable.contains u.name)
    enums := lib.enums.filter (fun e => reachable.contains e.name)
    bits := lib.bits.filter (fun b => reachable.contains b.name)
    protocols := keptProtos
  }

/-- Restrict `lib` to the requested qualified `wanted` protocol names, optional
    qualified local `extraTypes`, and the type declarations transitively referenced
    by those seeds. -/
def filterLibraryByProtocols (lib : IrLibrary) (wanted : List String)
    (extraTypes : List String := []) : Except String IrLibrary :=
  filterLibraryByProtocolsWithFuel typeFuel lib wanted extraTypes

end FidlgenCurry.Ir
