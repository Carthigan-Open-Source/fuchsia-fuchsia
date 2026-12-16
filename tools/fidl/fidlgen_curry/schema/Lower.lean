/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
Pure, total lowering from the `fidlc` JSON IR AST (`FidlgenCurry.Ir`) into the
trusted data-driven FIDL v2 schema descriptors of `Sdk.Vx.Tcb.Fidl.Schema`
(untrusted tooling, `role = "proof"`).

* `lowerIrToSchema` maps every protocol method and every named struct, table,
  and union declaration directly onto `FidlProtocol` / `FidlMethod` /
  `FidlType` (preserving explicit `isResource` modifiers on structs, tables, and
  unions), so the generic trusted decoder (`decodeValue` /
  `decodeTransactionalMsg` in `Sdk.Vx.Tcb.Fidl.Schema`), reference encoder
  (`Sdk.Vx.Specs.Fidl.Encoder`), and round-trip soundness theorems apply to the
  generated library without any per-protocol trusted code.
* `validateLayoutHints` is a translation-validation pass: it independently
  recomputes FIDL v2 inline sizes, alignments, struct field offsets, inter-field
  and trailing padding, `has_padding`, and enum/bits integer literal bounds from
  first principles and rejects any IR whose `type_shape_v2` / `field_shape_v2`
  disagree. Note that FIDL v2 natural field alignment and exact struct
  inline-size validation are now enforced in both `Lower.validateLayoutHints`
  and TCB `Sdk.Vx.Tcb.Fidl.Ir.structOffsetsValid` (as well as
  `Verify.LayoutCheck.validateIrLayouts` in `Main.lean`).

Everything is structurally recursive on explicit `fuel` or on lists (no
`partial`), so properties can be (and are, in `tests/LowerProofs.lean`) proved
directly about these functions.
-/
import tools.fidl.fidlgen_curry.ir.Ir
import sdk.vx.tcb.fidl.Schema

namespace FidlgenCurry.Lower

open FidlgenCurry.Ir
open Sdk.Vx.Tcb.Fidl.Schema

/-! ### Constants -/

/-- `ZX_OBJ_TYPE_CHANNEL`. -/
abbrev zxObjTypeChannel : ZxObjType := ZX_OBJ_TYPE_CHANNEL

/-- `ZX_RIGHT_SAME_RIGHTS` (no rights constraint; aliases `Sdk.Vx.Tcb.Fidl.Schema.ZX_RIGHT_SAME_RIGHTS`). -/
abbrev zxSameRights : ZxRights := ZX_RIGHT_SAME_RIGHTS

/-- `ZX_DEFAULT_CHANNEL_RIGHTS` (default rights required on FIDL channel endpoints). -/
abbrev zxDefaultChannelRights : ZxRights := ZX_DEFAULT_CHANNEL_RIGHTS

/-- Default fuel bounding type nesting during lowering. -/
def lowerFuel : Nat := 64

/-! ### Generic Total Helpers -/

/-- Total `mapM` for `Except String`, defined by structural list recursion. -/
def mapE {α β : Type} (f : α → Except String β) : List α → Except String (List β)
  | [] => .ok []
  | a :: as =>
    match f a with
    | .error e => .error e
    | .ok b =>
      match mapE f as with
      | .error e => .error e
      | .ok bs => .ok (b :: bs)

/-- Round `n` up to a multiple of `a` (`a = 0` treated as `1`). -/
def alignUp (n a : Nat) : Nat :=
  if a ≤ 1 then n else (n + a - 1) / a * a

/-- Check that a list of 64-bit ordinals has no duplicates. -/
def ordinalsDistinct : List Nat → Bool
  | [] => true
  | o :: os => !os.contains o && ordinalsDistinct os

/-- Check that a list of declaration / member / method names contains no duplicates. -/
def stringsDistinct : List String → Bool
  | [] => true
  | s :: ss => !ss.contains s && stringsDistinct ss

/-! ### Primitive Lowering -/

/-- Lower a fidlc primitive `subtype` to a schema primitive. -/
def lowerPrim : String → Except String FidlPrimType
  | "bool" => .ok .bool
  | "int8" => .ok .int8
  | "uint8" => .ok .uint8
  | "int16" => .ok .int16
  | "uint16" => .ok .uint16
  | "int32" => .ok .int32
  | "uint32" => .ok .uint32
  | "int64" => .ok .int64
  | "uint64" => .ok .uint64
  | "float32" => .ok .float32
  | "float64" => .ok .float64
  | s => .error s!"unsupported primitive subtype '{s}'"

/-! ### Type Lowering -/

/-- Whether `p` is an unsigned integer FIDL primitive (`uint8`, `uint16`, `uint32`, `uint64`). -/
def isUnsignedIntPrim : FidlPrimType → Bool
  | .uint8 | .uint16 | .uint32 | .uint64 => true
  | _ => false

/-- Whether `p` is a signed integer FIDL primitive (`int8`, `int16`, `int32`, `int64`). -/
def isSignedIntPrim : FidlPrimType → Bool
  | .int8 | .int16 | .int32 | .int64 => true
  | _ => false

/-- Pure structural decimal parser on `List Char` (kernel-reducible for `rfl` / `decide +kernel`). -/
def parseDecimalCharsAux (acc : Nat) : List Char → Option Nat
  | [] => some acc
  | c :: cs =>
    if '0'.toNat ≤ c.toNat && c.toNat ≤ '9'.toNat then
      parseDecimalCharsAux (acc * 10 + (c.toNat - '0'.toNat)) cs
    else
      none

/-- Parse a non-empty unsigned decimal string into a `Nat` (purely structural on `s.toList`). -/
def parseDecimalNat? (s : String) : Option Nat :=
  match s.toList with
  | [] => none
  | cs => parseDecimalCharsAux 0 cs

/-- Whether `s` begins with `'-'` (purely structural on `s.toList`). -/
def isNegDecimal (s : String) : Bool :=
  match s.toList with
  | '-' :: _ => true
  | _ => false

/-- Parse the unsigned decimal magnitude after a leading `'-'` (purely structural on `s.toList`). -/
def parseNegMagnitude? (s : String) : Option Nat :=
  match s.toList with
  | '-' :: rest =>
    match rest with
    | [] => none
    | cs => parseDecimalCharsAux 0 cs
  | _ => none

/-- Structural bitmask-subset check (`(v &&& mask) == v` over `bits` low bits, assuming
    `v < 2 ^ bits` and `mask < 2 ^ bits`), avoiding `WellFounded.fix` in Lean's pure kernel. -/
def natBitsSubset : Nat → Nat → Nat → Bool
  | 0, v, _ => v == 0
  | k + 1, v, m => (v % 2 ≤ m % 2) && natBitsSubset k (v / 2) (m / 2)

/-- Parse a fidlc enum member literal (decimal, possibly negative for signed integer subtypes)
    into its exact in-range `8 * p.inlineSize`-bit two's-complement unsigned `Nat`
    (`< 2 ^ (8 * p.inlineSize)`), failing closed on non-integer subtypes or out-of-range values:
    - Unsigned subtypes (`uint8`..`uint64`): `[0, 2^(8*w) - 1]`.
    - Signed subtypes (`int8`..`int64`): `[-2^(8*w - 1), 2^(8*w - 1) - 1]`. -/
def parseEnumRaw (p : FidlPrimType) (s : String) : Except String Nat :=
  let bits := 8 * p.inlineSize
  let modulus := 2 ^ bits
  if isUnsignedIntPrim p then
    if isNegDecimal s then
      .error s!"negative enum member value '{s}' is invalid for unsigned subtype"
    else
      match parseDecimalNat? s with
      | some n =>
        if n < modulus then .ok n
        else .error s!"enum member value '{s}' out of range for {bits}-bit unsigned subtype"
      | none => .error s!"invalid enum member value '{s}'"
  else if isSignedIntPrim p then
    let half := 2 ^ (bits - 1)
    if isNegDecimal s then
      match parseNegMagnitude? s with
      | some mag =>
        if 1 ≤ mag && mag ≤ half then .ok (modulus - mag)
        else .error s!"enum member value '{s}' out of range for {bits}-bit signed subtype"
      | none => .error s!"invalid enum member value '{s}'"
    else
      match parseDecimalNat? s with
      | some n =>
        if n < half then .ok n
        else .error s!"enum member value '{s}' out of range for {bits}-bit signed subtype"
      | none => .error s!"invalid enum member value '{s}'"
  else
    .error "non-integer primitive is not a valid enum underlying subtype"

/-- Parse a fidlc bits member literal (always unsigned in FIDL) into its exact in-range
    `Nat` (`< 2 ^ (8 * p.inlineSize)`), failing closed on negative, non-unsigned, or
    out-of-range values. -/
def parseBitsRaw (p : FidlPrimType) (s : String) : Except String Nat :=
  let bits := 8 * p.inlineSize
  let modulus := 2 ^ bits
  if !isUnsignedIntPrim p then
    .error "bits underlying subtype must be an unsigned integer primitive"
  else if isNegDecimal s then
    .error s!"negative bits member value '{s}' is invalid"
  else
    match parseDecimalNat? s with
    | some n =>
      if n < modulus then .ok n
      else .error s!"bits member value '{s}' out of range for {bits}-bit unsigned subtype"
    | none => .error s!"invalid bits member value '{s}'"

/-- Insert `x` into an ascending duplicate-free list (structural, kernel-reducible). -/
def insertSortedNat (x : Nat) : List Nat → List Nat
  | [] => [x]
  | y :: ys => if x < y then x :: y :: ys else if x == y then y :: ys else y :: insertSortedNat x ys

/-- Canonical ascending duplicate-free ordering of raw strict-enum member values, so
    strict enums with the same member set lower to identical `FidlType`s. -/
def sortDedupNat (xs : List Nat) : List Nat := xs.foldr insertSortedNat []

/-- Canonical raw unsigned bit patterns (ascending, duplicate-free) of every member of an
    enum over integer primitive `p`, failing closed on non-integer `p`, duplicate member names,
    or out-of-range member literals. -/
def enumMemberRawVals (p : FidlPrimType) (members : List IrEnumMember) : Except String (List Nat) :=
  if !isUnsignedIntPrim p && !isSignedIntPrim p then
    .error "non-integer primitive is not a valid enum underlying subtype"
  else if !stringsDistinct (members.map (·.name)) then
    .error "duplicate enum member names"
  else
    match mapE (fun m => parseEnumRaw p m.value) members with
    | .ok ms => .ok (sortDedupNat ms)
    | .error e => .error e

/-- Validate a `bits` declaration's underlying unsigned integer primitive `p`, in-range `mask`,
    distinct member names, and in-range member values subset of `mask`. -/
def validateBitsMembers (p : FidlPrimType) (mask : Nat) (members : List IrBitsMember) :
    Except String (List Nat) :=
  let limit := 2 ^ (8 * p.inlineSize)
  if !isUnsignedIntPrim p then
    .error "bits underlying subtype must be an unsigned integer primitive"
  else if mask ≥ limit then
    .error s!"bits mask {mask} exceeds {8 * p.inlineSize}-bit unsigned range"
  else if !stringsDistinct (members.map (·.name)) then
    .error "duplicate bits member names"
  else
    mapE (fun m =>
      match parseBitsRaw p m.value with
      | .error e => .error e
      | .ok v =>
        if natBitsSubset (8 * p.inlineSize) v mask then .ok v
        else .error s!"bits member '{m.name}' value {v} is not a subset of mask {mask}") members

/-- Handle descriptor for a channel endpoint (`client_end` / `server_end`). -/
def channelSpec (nullable : Bool) : FidlHandleSpec :=
  { objType := ZX_OBJ_TYPE_CHANNEL, rights := ZX_DEFAULT_CHANNEL_RIGHTS, nullable := nullable }

/-- Lower a fidlc protocol `openness` string (`"closed"` / `"ajar"` / `"open"`, fail-closed). -/
def lowerOpenness : String → Except String FidlOpenness
  | "closed" => .ok .closed
  | "ajar" => .ok .ajar
  | "open" => .ok .open
  | s => .error s!"unsupported protocol openness '{s}'"

/-- Lower a fidlc type reference into a schema `FidlType`, tracking `visiting` declaration
    names to break OOL recursive cycles with `FidlType.ref` and `inlineStructs` (structs entered
    without crossing an intervening `box`/`vector`/`table`/`union` indirection) to reject
    infinite-size inline struct cycles. Structurally recursive on `fuel`. -/
def lowerTypeAux (lib : IrLibrary) (visiting inlineStructs : List String) :
    Nat → IrType → Except String FidlType
  | 0, _ => .error "type nesting too deep"
  | fuel + 1, t =>
    match t with
    | .primitive s _ =>
      match lowerPrim s with
      | .ok p => .ok (.prim p)
      | .error e => .error e
    | .string maxLen nullable _ => .ok (.string maxLen nullable)
    | .vector elem maxLen nullable _ =>
      match lowerTypeAux lib visiting [] fuel elem with
      | .ok e => .ok (.vector e maxLen nullable)
      | .error e => .error e
    | .array elem count _ =>
      if count == 0 then
        .error "array count must be positive"
      else
        match lowerTypeAux lib visiting inlineStructs fuel elem with
        | .ok e => .ok (.array e count)
        | .error e => .error e
    | .handle _ objType rights nullable _ =>
      if objType ≥ 2 ^ 32 || rights ≥ 2 ^ 32 then
        .error s!"handle (obj_type={objType}, rights={rights}) exceeds 32-bit unsigned range"
      else
        .ok (.handle { objType := BitVec.ofNat 32 objType, rights := BitVec.ofNat 32 rights, nullable := nullable })
    | .endpoint role proto nullable _ =>
      let tr := lib.endpointTransport proto
      if role != "client" && role != "server" then
        .error s!"unsupported endpoint role '{role}' (expected client or server)"
      else if tr != "Channel" then
        .error s!"endpoint '{proto}': unsupported protocol transport '{tr}' (expected Channel)"
      else
        .ok (.handle (channelSpec nullable))
    | .internal s _ =>
      if s == "framework_error" then
        .ok (.strictEnum .int32 [frameworkErrUnknownMethod.toNat])
      else .error s!"unsupported internal subtype '{s}'"
    | .identifier name nullable _ =>
      match lib.lookup name with
      | none => .error s!"unknown declaration '{name}'"
      | some (.struct s) =>
        if visiting.contains name then
          if !nullable && inlineStructs.contains name then
            .error s!"unboxed inline recursive struct cycle involving '{name}'"
          else
            let refTy : FidlType := .ref name s.shape.inlineSize 8
            .ok (if nullable then .box refTy else refTy)
        else if !stringsDistinct (s.members.map (·.name)) then
          .error s!"{name}: duplicate struct member names"
        else
          let inlineStructs' := if nullable then [name] else name :: inlineStructs
          match mapE (fun m =>
              match lowerTypeAux lib (name :: visiting) inlineStructs' fuel m.type with
              | .ok ty => .ok { name := m.name, ty := ty, offset := m.fieldShape.offset : FidlField }
              | .error e => .error s!"{name}.{m.name}: {e}") s.members with
          | .ok fs =>
            let st : FidlType := .struct s.shape.inlineSize fs s.resource
            .ok (if nullable then .box st else st)
          | .error e => .error e
      | some (.table tb) =>
        if nullable then
          .error s!"tables cannot be optional ('{name}')"
        else if visiting.contains name then
          .ok (.ref name 16 8)
        else if !stringsDistinct (tb.members.map (·.name)) then
          .error s!"{name}: duplicate table member names"
        else
          match mapE (fun m =>
              match lowerTypeAux lib (name :: visiting) [] fuel m.type with
              | .ok ty => .ok { ordinal := m.ordinal, name := m.name, ty := ty : FidlTableField }
              | .error e => .error s!"{name}.{m.name}: {e}") tb.members with
          | .ok fs => .ok (.table fs tb.resource)
          | .error e => .error e
      | some (.union u) =>
        if visiting.contains name then
          let key := if nullable then name ++ ":optional" else name
          .ok (.ref key 16 8)
        else if !stringsDistinct (u.members.map (·.name)) then
          .error s!"{name}: duplicate union member names"
        else
          match mapE (fun m =>
              if m.ordinal == 0 || m.ordinal ≥ 2 ^ 64 then
                .error s!"{name}.{m.name}: union ordinal {m.ordinal} is not a non-zero 64-bit value"
              else
                match lowerTypeAux lib (name :: visiting) [] fuel m.type with
                | .ok ty =>
                  .ok { ordinal := BitVec.ofNat 64 m.ordinal, name := m.name, ty := ty : FidlUnionVariant }
                | .error e => .error s!"{name}.{m.name}: {e}") u.members with
          | .ok vs => .ok (.union vs (!u.strict) nullable u.resource)
          | .error e => .error e
      | some (.enum en) =>
        if nullable then .error s!"enums cannot be optional ('{name}')"
        else
          match lowerPrim en.subtype with
          | .ok p =>
            match enumMemberRawVals p en.members with
            | .ok ms => .ok (if en.strict then .strictEnum p ms else .prim p)
            | .error e => .error s!"{name}: {e}"
          | .error e => .error e
      | some (.bits b) =>
        if nullable then .error s!"bits cannot be optional ('{name}')"
        else
          match lowerPrim b.subtype with
          | .ok p =>
            match validateBitsMembers p b.mask b.members with
            | .ok _ => .ok (if b.strict then .strictBits p b.mask else .prim p)
            | .error e => .error s!"{name}: {e}"
          | .error e => .error e
      | some (.protocol p) =>
        let tr := if p.protocolTransport != "Channel" then p.protocolTransport else lib.endpointTransport name
        if tr != "Channel" then
          .error s!"protocol '{name}': unsupported protocol transport '{tr}' (expected Channel)"
        else
          .ok (.handle (channelSpec nullable))

/-- Lower a fidlc type reference into a schema `FidlType`, resolving identifiers
    against `lib`. Structurally recursive on `fuel`. -/
def lowerType (lib : IrLibrary) (fuel : Nat) (t : IrType) : Except String FidlType :=
  lowerTypeAux lib [] [] fuel t

/-- Lower an optional method payload. -/
def lowerPayload (lib : IrLibrary) : Option IrType → Except String (Option FidlType)
  | none => .ok none
  | some t =>
    match lowerType lib lowerFuel t with
    | .ok ty => .ok (some ty)
    | .error e => .error e

/-! ### Protocol Lowering -/

/-- Lower a protocol method, preserving its name, 64-bit ordinal, strictness,
    and `FidlMethodKind` direction/payload descriptor (rejecting absent-direction payloads). -/
def lowerMethod (lib : IrLibrary) (m : IrMethod) : Except String FidlMethod :=
  if m.ordinal == 0 || m.ordinal ≥ 2 ^ 64 then
    .error s!"method '{m.name}': ordinal {m.ordinal} is not a non-zero 64-bit value"
  else
    match m.hasRequest, m.hasResponse with
    | false, false =>
      .error s!"method '{m.name}': has neither request nor response"
    | true, false =>
      match m.responsePayload with
      | some _ =>
        .error s!"method '{m.name}': response payload present when has_response is false"
      | none =>
        match lowerPayload lib m.requestPayload with
        | .ok req =>
          .ok { name := m.name, ordinal := BitVec.ofNat 64 m.ordinal, strict := m.strict, kind := .oneWay req }
        | .error e => .error s!"method '{m.name}' request: {e}"
    | true, true =>
      match lowerPayload lib m.requestPayload, lowerPayload lib m.responsePayload with
      | .ok req, .ok resp =>
        .ok { name := m.name, ordinal := BitVec.ofNat 64 m.ordinal, strict := m.strict, kind := .twoWay req resp }
      | .error e, _ => .error s!"method '{m.name}' request: {e}"
      | _, .error e => .error s!"method '{m.name}' response: {e}"
    | false, true =>
      match m.requestPayload with
      | some _ =>
        .error s!"method '{m.name}': request payload present when has_request is false"
      | none =>
        match lowerPayload lib m.responsePayload with
        | .ok resp =>
          .ok { name := m.name, ordinal := BitVec.ofNat 64 m.ordinal, strict := m.strict, kind := .event resp }
        | .error e => .error s!"method '{m.name}' response: {e}"

/-- Lower a protocol declaration, enforcing `"Channel"` transport, distinct method names,
    distinct method ordinals, and preserving `openness` (fail-closed on unknown openness). -/
def lowerProtocol (lib : IrLibrary) (p : IrProtocol) : Except String FidlProtocol :=
  if p.protocolTransport != "Channel" then
    .error s!"protocol '{p.name}': unsupported protocol transport '{p.protocolTransport}' (expected Channel)"
  else if !stringsDistinct (p.methods.map (·.name)) then
    .error s!"protocol '{p.name}': duplicate method names"
  else if !ordinalsDistinct (p.methods.map (·.ordinal)) then
    .error s!"protocol '{p.name}': duplicate method ordinals"
  else
    match lowerOpenness p.openness with
    | .error e => .error s!"protocol '{p.name}': {e}"
    | .ok opn =>
      match mapE (lowerMethod lib) p.methods with
      | .ok ms => .ok { name := p.name, methods := ms, openness := opn }
      | .error e => .error s!"protocol '{p.name}': {e}"

/-- Lower every named struct, table, and union declaration (in IR order:
    structs, then tables, then unions). -/
def lowerNamedTypes (lib : IrLibrary) : Except String (List (String × FidlType)) :=
  let names : List String :=
    lib.structs.map (·.name) ++ lib.tables.map (·.name) ++ lib.unions.map (·.name)
  mapE (fun n =>
    match lowerType lib lowerFuel (.identifier n false default) with
    | .ok ty => .ok (n, ty)
    | .error e => .error e) names

/-- Lower a complete fidlc IR library into trusted schema protocols and named types. -/
def lowerIrToSchema (lib : IrLibrary) :
    Except String (List FidlProtocol × List (String × FidlType)) :=
  match mapE (lowerProtocol lib) lib.protocols with
  | .error e => .error e
  | .ok protos =>
    match lowerNamedTypes lib with
    | .error e => .error e
    | .ok tys => .ok (protos, tys)

/-- Collect all `.ref` target names appearing anywhere inside `t` by structural recursion. -/
def collectTypeRefNames : FidlType → List String
  | .ref name _ _ => [name]
  | .box inner => collectTypeRefNames inner
  | .vector e _ _ => collectTypeRefNames e
  | .array e _ => collectTypeRefNames e
  | .struct _ fs _ => goFields fs
  | .table fs _ => goTableFields fs
  | .union vs _ _ _ => goVariants vs
  | _ => []
where
  fieldRefs : FidlField → List String
    | ⟨_, ty, _⟩ => collectTypeRefNames ty
  goFields : List FidlField → List String
    | [] => []
    | f :: rest => fieldRefs f ++ goFields rest
  tableFieldRefs : FidlTableField → List String
    | ⟨_, _, ty⟩ => collectTypeRefNames ty
  goTableFields : List FidlTableField → List String
    | [] => []
    | f :: rest => tableFieldRefs f ++ goTableFields rest
  variantRefs : FidlUnionVariant → List String
    | ⟨_, _, ty⟩ => collectTypeRefNames ty
  goVariants : List FidlUnionVariant → List String
    | [] => []
    | v :: rest => variantRefs v ++ goVariants rest
termination_by structural t => t

private def collectTypeRefNamesBounded : Nat → FidlType → List String
  | 0, _ => []
  | fuel + 1, t =>
    match t with
    | .ref name _ _ => [name]
    | .box inner => collectTypeRefNamesBounded fuel inner
    | .vector e _ _ => collectTypeRefNamesBounded fuel e
    | .array e _ => collectTypeRefNamesBounded fuel e
    | .struct _ fs _ => fs.flatMap (fun f => collectTypeRefNamesBounded fuel f.ty)
    | .table fs _ => fs.flatMap (fun f => collectTypeRefNamesBounded fuel f.ty)
    | .union vs _ _ _ => vs.flatMap (fun v => collectTypeRefNamesBounded fuel v.ty)
    | _ => []

private def dedupRefNamesAux (seen : List String) : List String → List String
  | [] => []
  | x :: xs =>
    if seen.contains x then dedupRefNamesAux seen xs
    else x :: dedupRefNamesAux (x :: seen) xs

/-- Maximum `.ref` environment cardinality and `.ref` AST depth (`2 * lowerFuel = 128`). -/
def maxTypeEnvFuel : Nat := 2 * lowerFuel

/-- Fail-closed builder for the `FidlTypeEnv` resolving every `.ref` appearing in `protos` or
    `types` (including transitive `.ref`s, `:optional` recursive unions, and external dependency
    types). Deduplicates both the initial queue and newly discovered `.ref` targets so each
    distinct reference name is enqueued at most once (zero per-occurrence fuel burn), and fails
    closed if any `.ref` fails to resolve, resolves to a chained `.ref`, or exceeds
    `maxTypeEnvFuel` (`2 * lowerFuel = 128`). -/
def collectTypeEnvChecked (lib : IrLibrary) (protos : List FidlProtocol)
    (types : List (String × FidlType)) : Except String FidlTypeEnv :=
  let roots : List FidlType :=
    types.map (·.2) ++
    protos.flatMap (fun p => p.methods.flatMap (fun m =>
      m.requestType.toList ++ m.responseType.toList))
  let allRootRefs := roots.flatMap collectTypeRefNames
  let boundedRootRefs := roots.flatMap (collectTypeRefNamesBounded maxTypeEnvFuel)
  if allRootRefs != boundedRootRefs then
    .error s!"library '{lib.name}': recursive FidlType.ref nesting depth exceeds {maxTypeEnvFuel}"
  else
    let initRefs := dedupRefNamesAux [] boundedRootRefs
    if initRefs.isEmpty then .ok []
    else
      let resolveOne (rname : String) : Except String FidlType :=
        if rname.endsWith ":optional" then
          let base := (rname.dropEnd 9).toString
          let baseTyE : Except String FidlType := match types.find? (·.1 == base) with
            | some (_, t) => .ok t
            | none => lowerType lib lowerFuel (.identifier base false default)
          match baseTyE with
          | .ok (.union vs flex _ res) => .ok (.union vs flex true res)
          | .ok _ => .error s!"recursive optional reference '{rname}' did not resolve to a union"
          | .error e => .error e
        else
          let tyE : Except String FidlType := match types.find? (·.1 == rname) with
            | some (_, t) => .ok t
            | none => lowerType lib lowerFuel (.identifier rname false default)
          match tyE with
          | .ok (.ref inner _ _) =>
            .error s!"chained recursive type reference '{rname}' -> '{inner}' is forbidden"
          | .ok ty => .ok ty
          | .error e => .error e
      let rec go : Nat → List String → FidlTypeEnv → Except String FidlTypeEnv
        | _, [], acc => .ok acc
        | 0, r :: _, _ =>
          .error s!"library '{lib.name}': recursive FidlTypeEnv traversal exceeded fuel ({maxTypeEnvFuel}) at '{r}'"
        | fuel + 1, r :: rs, acc =>
          let rsClean := rs.filter (fun x => x != r && !acc.any (·.1 == x))
          if acc.any (·.1 == r) then go fuel rsClean acc
          else
            match resolveOne r with
            | .error e =>
              .error s!"library '{lib.name}': unresolved recursive FidlType.ref '{r}': {e}"
            | .ok ty =>
              let unbounded := collectTypeRefNames ty
              let bounded := collectTypeRefNamesBounded maxTypeEnvFuel ty
              if unbounded != bounded then
                .error s!"library '{lib.name}': recursive FidlType.ref nesting depth exceeds {maxTypeEnvFuel} in '{r}'"
              else
                let acc' := acc ++ [(r, ty)]
                let more := (dedupRefNamesAux [] bounded).filter (fun n =>
                  !acc'.any (·.1 == n) && !rsClean.contains n)
                go fuel (rsClean ++ more) acc'
      go maxTypeEnvFuel initRefs []

/-- Build the `FidlTypeEnv` resolving every `.ref` appearing in `protos` or `types`.
    Returns `[]` on empty or invalid reference graphs (so downstream Checked/CodingTable passes
    fail closed instead of silently consuming a truncated partial environment). -/
def collectTypeEnv (lib : IrLibrary) (protos : List FidlProtocol)
    (types : List (String × FidlType)) : FidlTypeEnv :=
  match collectTypeEnvChecked lib protos types with
  | .ok env => env
  | .error _ => []

/-! ### Translation Validation of fidlc Layout Hints -/

/-- Inline size of a primitive subtype per the FIDL v2 wire format. -/
def primSize : String → Option Nat
  | "bool" | "int8" | "uint8" => some 1
  | "int16" | "uint16" => some 2
  | "int32" | "uint32" | "float32" => some 4
  | "int64" | "uint64" | "float64" => some 8
  | _ => none

/-- Recomputed `(inlineSize, alignment)` of a struct from its members' recomputed
    shapes, together with the recomputed per-member `(offset, padding)` list. -/
def structLayout (shapes : List (Nat × Nat)) : Nat × Nat × List (Nat × Nat) :=
  let align := shapes.foldl (fun acc s => max acc s.2) 1
  -- First pass: offsets.
  let offs : List Nat × Nat :=
    shapes.foldl (fun (acc : List Nat × Nat) s =>
      let off := alignUp acc.2 s.2
      (acc.1 ++ [off], off + s.1)) ([], 0)
  let size := if shapes.isEmpty then 1 else alignUp offs.2 align
  -- Second pass: padding = next offset (or struct end) - (offset + size).
  let ends : List Nat := (offs.1.zip shapes).map (fun p => p.1 + p.2.1)
  let nexts : List Nat := offs.1.drop 1 ++ [size]
  let fieldShapes := (offs.1.zip (ends.zip nexts)).map (fun p => (p.1, p.2.2 - p.2.1))
  (size, align, fieldShapes)

/-- Saturating `uint32_t` arithmetic matching `fidlc/src/type_shape_step.cc`. -/
private def u32Max : Nat := 4294967295
private def addSat32 (a b : Nat) : Nat := if a + b >= u32Max then u32Max else a + b
private def mulSat32 (a b : Nat) : Nat := if a * b >= u32Max then u32Max else a * b
private def pad8 (n : Nat) : Nat := (8 - n % 8) % 8
private def align8Sat32 (n : Nat) : Nat := addSat32 n (pad8 n)

/-- Recomputed `(inlineSize, alignment, maxHandles, maxOutOfLine, hasPadding)` matching `fidlc`. -/
private structure CheckedShape where
  inlineSize : Nat
  alignment : Nat
  maxHandles : Nat
  maxOutOfLine : Nat
  hasPadding : Bool
  cyclic : Bool := false

/-- Out-of-line contribution of a FIDL v2 envelope wrapping an inner type. -/
private def envelopeOol (inner : CheckedShape) : Nat :=
  addSat32 inner.maxOutOfLine (if inner.inlineSize <= 4 then 0 else align8Sat32 inner.inlineSize)

/-- Recompute the FIDL v2 `(inlineSize, alignment, maxHandles, maxOutOfLine, hasPadding)` of a
    type reference from first principles, and check every nested `type_shape_v2` /
    `field_shape_v2` hint. Tracks `visiting` for valid OOL cycles and `inlineStructs` to
    reject unboxed inline struct cycles. -/
private def checkType (lib : IrLibrary) (visiting inlineStructs : List String) :
    Nat → String → IrType → Except String CheckedShape
  | 0, ctx, _ => .error s!"{ctx}: type nesting too deep"
  | fuel + 1, ctx, t =>
    let expect (sz al mh mool : Nat) (hp : Bool) (cyc : Bool := false) :
        Except String CheckedShape :=
      if t.shape.inlineSize != sz then
        .error s!"{ctx}: type_shape_v2.inline_size {t.shape.inlineSize} != recomputed {sz}"
      else if t.shape.alignment != al then
        .error s!"{ctx}: type_shape_v2.alignment {t.shape.alignment} != recomputed {al}"
      else if !cyc && t.shape.maxHandles != mh then
        .error s!"{ctx}: type_shape_v2.max_handles {t.shape.maxHandles} != recomputed {mh}"
      else if !cyc && t.shape.maxOutOfLine != mool then
        .error s!"{ctx}: type_shape_v2.max_out_of_line {t.shape.maxOutOfLine} != recomputed {mool}"
      else if !cyc && t.shape.hasPadding != hp then
        .error s!"{ctx}: type_shape_v2.has_padding {t.shape.hasPadding} != recomputed {hp}"
      else
        .ok { inlineSize := sz, alignment := al, maxHandles := mh, maxOutOfLine := mool,
              hasPadding := hp, cyclic := cyc }
    match t with
    | .primitive s _ =>
      match primSize s with
      | some n => expect n n 0 0 false
      | none => .error s!"{ctx}: unsupported primitive '{s}'"
    | .string maxLen _ _ =>
      let n := maxLen.getD u32Max
      expect 16 8 0 (align8Sat32 n) t.shape.hasPadding
    | .vector elem maxLen _ _ =>
      match checkType lib visiting [] fuel s!"{ctx}[]" elem with
      | .ok esh =>
        let n := maxLen.getD u32Max
        let maxArr := mulSat32 n esh.inlineSize
        let mh := mulSat32 n esh.maxHandles
        let mool := addSat32 (align8Sat32 maxArr) (mulSat32 n esh.maxOutOfLine)
        expect 16 8 mh mool t.shape.hasPadding esh.cyclic
      | .error e => .error e
    | .array elem count _ =>
      if count == 0 then
        .error s!"{ctx}: array count must be positive"
      else
        match checkType lib visiting inlineStructs fuel s!"{ctx}[]" elem with
        | .ok esh =>
          expect (count * esh.inlineSize) esh.alignment
            (mulSat32 count esh.maxHandles) (mulSat32 count esh.maxOutOfLine)
            esh.hasPadding esh.cyclic
        | .error e => .error e
    | .handle _ objType rights _ _ =>
      if objType ≥ 2 ^ 32 || rights ≥ 2 ^ 32 then
        .error s!"{ctx}: handle (obj_type={objType}, rights={rights}) exceeds 32-bit unsigned range"
      else expect 4 4 1 0 false
    | .endpoint role proto _ _ =>
      let tr := lib.endpointTransport proto
      if role != "client" && role != "server" then
        .error s!"{ctx}: unsupported endpoint role '{role}' (expected client or server)"
      else if tr != "Channel" then
        .error s!"{ctx}: endpoint '{proto}' has unsupported protocol transport '{tr}' (expected Channel)"
      else expect 4 4 1 0 false
    | .internal _ _ => expect 4 4 0 0 false
    | .identifier name nullable _ =>
      match lib.lookup name with
      | none => .error s!"{ctx}: unknown declaration '{name}'"
      | some (.struct s) =>
        if visiting.contains name then
          if !nullable && inlineStructs.contains name then
            .error s!"{ctx}: unboxed inline recursive struct cycle involving '{name}'"
          else
            let mh := if s.resource then u32Max else 0
            if nullable then
              expect 8 8 mh u32Max (s.shape.hasPadding || s.shape.inlineSize % 8 != 0) true
            else
              expect s.shape.inlineSize s.shape.alignment mh u32Max s.shape.hasPadding true
        else if !stringsDistinct (s.members.map (·.name)) then
          .error s!"{name}: duplicate struct member names"
        else
          let inlineStructs' := if nullable then [name] else name :: inlineStructs
          match mapE (fun m => checkType lib (name :: visiting) inlineStructs' fuel s!"{name}.{m.name}" m.type) s.members with
          | .error e => .error e
          | .ok shapes =>
            let cyc := shapes.any (·.cyclic)
            let (size, align, fieldShapes) :=
              structLayout (shapes.map (fun sh => (sh.inlineSize, sh.alignment)))
            let hasPad := fieldShapes.any (fun p => p.2 != 0) || shapes.any (·.hasPadding)
            let sumH := shapes.foldl (fun acc sh => addSat32 acc sh.maxHandles) 0
            let sumOol := shapes.foldl (fun acc sh => addSat32 acc sh.maxOutOfLine) 0
            let hintShapes := s.members.map (fun m => (m.fieldShape.offset, m.fieldShape.padding))
            if fieldShapes != hintShapes then
              .error s!"{name}: field_shape_v2 (offset, padding) {hintShapes} != recomputed {fieldShapes}"
            else if s.shape.inlineSize != size || s.shape.alignment != align
                || (!cyc && (s.shape.maxHandles != sumH || s.shape.maxOutOfLine != sumOol
                             || s.shape.hasPadding != hasPad)) then
              .error s!"{name}: struct type_shape_v2 ({s.shape.inlineSize}, {s.shape.alignment}, {s.shape.maxHandles}, {s.shape.maxOutOfLine}, has_padding={s.shape.hasPadding}) != recomputed ({size}, {align}, {sumH}, {sumOol}, has_padding={hasPad})"
            else if nullable then
              expect 8 8 sumH (addSat32 (align8Sat32 size) sumOol) (hasPad || size % 8 != 0) cyc
            else
              expect size align sumH sumOol hasPad cyc
      | some (.table tb) =>
        if nullable then
          .error s!"{ctx}: tables cannot be optional ('{name}')"
        else if visiting.contains name then
          expect 16 8 (if tb.resource then u32Max else 0) u32Max t.shape.hasPadding true
        else if !stringsDistinct (tb.members.map (·.name)) then
          .error s!"{name}: duplicate table member names"
        else
          let ords := tb.members.map (·.ordinal)
          if !(ords.zip (ords.drop 1)).all (fun p => p.1 < p.2) || ords.any (· == 0) then
            .error s!"{name}: table ordinals must be strictly increasing and non-zero"
          else
            match mapE (fun m => checkType lib (name :: visiting) [] fuel s!"{name}.{m.name}" m.type) tb.members with
            | .error e => .error e
            | .ok shapes =>
              let cyc := shapes.any (·.cyclic)
              let maxOrd := ords.foldl Nat.max 0
              let sumH := shapes.foldl (fun acc sh => addSat32 acc sh.maxHandles) 0
              let sumEnvOol := shapes.foldl (fun acc sh => addSat32 acc (envelopeOol sh)) 0
              let totOol := addSat32 sumEnvOol (mulSat32 maxOrd 8)
              expect 16 8 sumH totOol t.shape.hasPadding cyc
      | some (.union u) =>
        if visiting.contains name then
          expect 16 8 (if u.resource then u32Max else 0) u32Max t.shape.hasPadding true
        else if !stringsDistinct (u.members.map (·.name)) then
          .error s!"{name}: duplicate union member names"
        else
          let ords := u.members.map (·.ordinal)
          if !(ords.zip (ords.drop 1)).all (fun p => p.1 < p.2) ||
              ords.any (fun o => o == 0 || o ≥ 2 ^ 64) then
            .error s!"{name}: union ordinals must be strictly increasing and non-zero"
          else
            match mapE (fun m => checkType lib (name :: visiting) [] fuel s!"{name}.{m.name}" m.type) u.members with
            | .error e => .error e
            | .ok shapes =>
              let cyc := shapes.any (·.cyclic)
              let maxH := shapes.foldl (fun acc sh => Nat.max acc sh.maxHandles) 0
              let maxOol := shapes.foldl (fun acc sh => Nat.max acc (envelopeOol sh)) 0
              expect 16 8 maxH maxOol t.shape.hasPadding cyc
      | some (.enum en) =>
        if nullable then
          .error s!"{ctx}: enums cannot be optional ('{name}')"
        else
          match lowerPrim en.subtype, primSize en.subtype with
          | .ok p, some n =>
            match enumMemberRawVals p en.members with
            | .ok _ => expect n n 0 0 false
            | .error e => .error s!"{name}: {e}"
          | _, _ => .error s!"{name}: unsupported enum subtype '{en.subtype}'"
      | some (.bits b) =>
        if nullable then
          .error s!"{ctx}: bits cannot be optional ('{name}')"
        else
          match lowerPrim b.subtype, primSize b.subtype with
          | .ok p, some n =>
            match validateBitsMembers p b.mask b.members with
            | .ok _ => expect n n 0 0 false
            | .error e => .error s!"{name}: {e}"
          | _, _ => .error s!"{name}: unsupported bits subtype '{b.subtype}'"
      | some (.protocol p) =>
        let tr := if p.protocolTransport != "Channel" then p.protocolTransport else lib.endpointTransport name
        if tr != "Channel" then
          .error s!"{ctx}: protocol '{name}' has unsupported protocol transport '{tr}' (expected Channel)"
        else expect 4 4 1 0 false

/-- Validate every fidlc layout hint (`type_shape_v2`, `field_shape_v2`), enum/bits range
    bounds, table/union ordinal ordering, member/method name uniqueness, absent-direction
    payload rules, Channel transport invariants, and method ordinal uniqueness against values
    recomputed from first principles. -/
def validateLayoutHints (lib : IrLibrary) : Except String Unit :=
  match lib.protocols.find? (fun p => p.protocolTransport != "Channel") with
  | some p =>
    .error s!"protocol '{p.name}': unsupported protocol transport '{p.protocolTransport}' (expected Channel)"
  | none =>
    let checkEnumDecl (en : IrEnum) : Except String Unit :=
      match lowerPrim en.subtype with
      | .error e => .error s!"{en.name}: {e}"
      | .ok p =>
        match enumMemberRawVals p en.members with
        | .ok _ => .ok ()
        | .error e => .error s!"{en.name}: {e}"
    let checkBitsDecl (b : IrBits) : Except String Unit :=
      match lowerPrim b.subtype with
      | .error e => .error s!"{b.name}: {e}"
      | .ok p =>
        match validateBitsMembers p b.mask b.members with
        | .ok _ => .ok ()
        | .error e => .error s!"{b.name}: {e}"
    match mapE checkEnumDecl lib.enums with
    | .error e => .error e
    | .ok _ =>
      match mapE checkBitsDecl lib.bits with
      | .error e => .error e
      | .ok _ =>
        let declChecks : List (String × IrType) :=
          lib.structs.map (fun s => (s.name, .identifier s.name false s.shape)) ++
          lib.tables.map (fun t => (t.name, .identifier t.name false t.shape)) ++
          lib.unions.map (fun u => (u.name, .identifier u.name false u.shape))
        let payloadChecks : List (String × IrType) :=
          lib.protocols.flatMap (fun p => p.methods.flatMap (fun m =>
            (m.requestPayload.toList.map (fun t => (s!"{p.name}.{m.name} request", t))) ++
            (m.responsePayload.toList.map (fun t => (s!"{p.name}.{m.name} response", t)))))
        match mapE (fun c => checkType lib [] [] lowerFuel c.1 c.2) (declChecks ++ payloadChecks) with
        | .error e => .error e
        | .ok _ =>
          match lib.protocols.find? (fun p => !ordinalsDistinct (p.methods.map (·.ordinal))) with
          | some p => .error s!"protocol '{p.name}': duplicate method ordinals"
          | none =>
            match lib.protocols.find? (fun p => !stringsDistinct (p.methods.map (·.name))) with
            | some p => .error s!"protocol '{p.name}': duplicate method names"
            | none =>
              match lib.protocols.findSome? (fun p =>
                p.methods.findSome? (fun m =>
                  if !m.hasRequest && m.requestPayload.isSome then
                    some s!"protocol '{p.name}' method '{m.name}': request payload present when has_request is false"
                  else if !m.hasResponse && m.responsePayload.isSome then
                    some s!"protocol '{p.name}' method '{m.name}': response payload present when has_response is false"
                  else none)) with
              | some err => .error err
              | none => .ok ()

end FidlgenCurry.Lower
