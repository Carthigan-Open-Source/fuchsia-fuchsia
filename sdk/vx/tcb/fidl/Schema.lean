/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
Trusted data-driven specification of FIDL v2 wire decoding (`role = "trusted"`,
definitions only -- zero theorems, zero tactics).

Defines schema descriptors (`FidlPrimType`, `FidlHandleSpec`, `FidlType`,
`FidlMethodKind`, `FidlMethod`, `FidlProtocol`), runtime values (`FidlValue`),
and the total generic FIDL v2 wire decoder (`decodeValue`,
`decodeValueWithResource`, `decodeTransactionalMsg`) built on top of
`Sdk.Vx.Tcb.Zircon.Types` and `Sdk.Vx.Tcb.Fidl.Wire`.

To keep the FIDL TCB minimal, wire validity is defined solely by this decoder;
the reference FIDL v2 encoder lives in `Sdk.Vx.Specs.Fidl.Encoder`
(`role = "spec"`) and is checked against `decodeValue` / `decodeTransactionalMsg`
by round-trip theorems and the upstream GIDL conformance suite.

### Recursion & Totality Rationale (Structural + `.ref`-Only `Nat` Fuel, Zero `decreasing_by`)
1. **Kernel definitional reduction (`rfl` / `decide +kernel`):** Well-founded recursion
   (`decreasing_by` / `WellFounded.fix`) embeds `Acc.rec` proof terms that stall or blow up
   during Lean kernel definitional reduction on concrete conformance vectors and coding tables.
   Structural recursion on `FidlType` / `FidlValue` / `List` and primitive `Nat` recursion
   compile directly to kernel recursors (`brecOn` / `Nat.rec`) that reduce cleanly by `rfl`.
2. **Cyclic `FidlTypeEnv` graphs vs. FIDL wire depth:** Unbounded recursion is prevented with two
   related but subtly distinct mechanisms: fuel and recursion depth.

   We use the term `fuel` for a `Nat` parameter on `bounded*` helpers that bounds total `.ref`
   unfoldings in the presence of cyclic `FidlTypeEnv` graphs with the expectation that elsewhere
   we prove a bound on needed fuel. Exhausting `fuel` returns the dedicated evaluator status
   `FuelError.outOfFuel` (outside `SchemaError`), and public entry points (`decodeValue`,
   `decodeValueWithResource`, `decodeTransactionalMsg`) compose the `bounded*` helpers with
   `refUnfoldFuel env` so callers do not supply `fuel` directly.

   On the other hand, `SchemaError.depthExceeded` is reserved strictly for FIDL v2's 32-level
   out-of-line wire recursion limit (`oolDepth ≥ maxOolDepth = 32`, RFC-0114 /
   `recursive_depth.gidl`), and `SchemaError.cyclicInlineType` rejects zero-out-of-line inline
   `.ref` cycles. These are user-visible properties, so they are handled separately in
   `SchemaError`.
-/
module

public import sdk.vx.tcb.zircon.types.Types
public import sdk.vx.tcb.fidl.Wire

namespace Sdk.Vx.Tcb.Fidl.Schema

@[expose] public section

open Sdk.Vx.Tcb.Zircon.Types
open Sdk.Vx.Tcb.Fidl.Wire

-- Re-export Zircon handle, object-type, and rights definitions used across FIDL schemas.
export Sdk.Vx.Tcb.Zircon.Types (
  ZxHandle ZxObjType ZxRights ZxHandleInfo
  ZX_OBJ_TYPE_NONE ZX_OBJ_TYPE_CHANNEL
  ZX_RIGHT_NONE ZX_RIGHT_SAME_RIGHTS ZX_DEFAULT_CHANNEL_RIGHTS
  hasRights
)

/-! ### Wire Constants -/

/-- Absent handle wire indicator (`FIDL_HANDLE_ABSENT = 0x00000000`). -/
def handleAbsent : BitVec 32 := 0x00000000#32

/-- Present handle wire indicator (`FIDL_HANDLE_PRESENT = 0xffffffff`). -/
def handlePresent : BitVec 32 := 0xffffffff#32

/-- FIDL v2 envelope flags for out-of-line representation (`0x0000`). -/
def envelopeFlagOutOfLine : BitVec 16 := 0x0000#16

/-- FIDL v2 envelope flags for inline (≤ 4 bytes) representation (`0x0001`). -/
def envelopeFlagInline : BitVec 16 := 0x0001#16

/-- Maximum `num_bytes` representable in a FIDL v2 envelope (`2^32 - 1`). -/
def maxEnvelopeBytes : Nat := 0xffffffff

/-- Maximum `num_handles` representable in a FIDL v2 envelope (`2^16 - 1`). -/
def maxEnvelopeHandles : Nat := 0xffff

/-- Maximum FIDL v2 out-of-line recursion depth (wire-format specification). -/
def maxOolDepth : Nat := 32

/-- `fidl::FrameworkErr::UnknownMethod = -2` (RFC-0138, used for `internal "framework_error"`). -/
def frameworkErrUnknownMethod : BitVec 32 := BitVec.ofInt 32 (-2)

/-- Check whether `len` exceeds an optional maximum bound. -/
def exceedsMaxLen (len : Nat) : Option Nat → Bool
  | none => false
  | some m => Nat.blt m len

/-! ### Schema & Fuel Error Conditions -/

/-- FIDL v2 schema encoding/decoding error conditions (GIDL-aligned; strictly wire and
    schema errors, with no internal interpreter fuel constructor). -/
inductive SchemaError where
  | wire (e : DecodeError)
  /-- FIDL v2 wire-format 32-level out-of-line recursion depth limit exceeded
      (`oolDepth ≥ maxOolDepth = 32`, RFC-0114 / `recursive_depth.gidl`). -/
  | depthExceeded
  /-- Zero-out-of-line inline `.ref` cycle in `FidlTypeEnv` (e.g. a struct or fixed array
      transitively containing itself by value without an intervening out-of-line boundary). -/
  | cyclicInlineType
  | typeMismatch
  | invalidBool
  | vectorTooLong
  | nonEmptyVectorWithNullBody
  | arrayLengthMismatch
  | invalidStructLayout
  | invalidEnvelopeFlags
  | invalidEnvelopeNumBytes
  | invalidEnvelopeNumHandles
  | nonEmptyZeroEnvelope
  | tableTrailingZeroEnvelope
  | invalidTableOrder
  | unknownTableOrdinal
  | knownTableOrdinalAsUnknown
  | invalidUnionOrdinal
  | unionOrdinalZeroWithNonNull
  | unknownStrictUnionOrdinal
  | knownUnionOrdinalAsUnknown
  | missingHandle
  | handleTypeMismatch
  | handleRightsMismatch
  | invalidDirection
  | invalidStrictEnum
  | invalidStrictBits
  | unknownTypeRef
  | handleInValueType
  | resourceTypeNotPersistable
  deriving DecidableEq, Repr

/-- Wrapper separating an internal evaluator fuel bound (`outOfFuel`) from genuine
    FIDL v2 wire and schema errors (`schema e`). Under `refUnfoldFuel env`,
    `FuelError.outOfFuel` is unreachable. -/
inductive FuelError (ε : Type) where
  | schema (e : ε)
  | outOfFuel
  deriving DecidableEq, Repr

/-- Error type returned by fuel-bounded and composed schema evaluators. -/
abbrev EvalError := FuelError SchemaError

/-- Lift a `SchemaError` result into `Except EvalError α`. -/
def liftSchemaExcept {α : Type} : Except SchemaError α → Except EvalError α
  | .ok a => .ok a
  | .error e => .error (.schema e)

/-! ### FIDL v2 Schema Descriptors -/

/-- FIDL v2 primitive scalar types. -/
inductive FidlPrimType where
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

/-- Inline byte size of a primitive scalar type. -/
def FidlPrimType.inlineSize : FidlPrimType → Nat
  | .bool => 1
  | .int8 => 1
  | .uint8 => 1
  | .int16 => 2
  | .uint16 => 2
  | .int32 => 4
  | .uint32 => 4
  | .int64 => 8
  | .uint64 => 8
  | .float32 => 4
  | .float64 => 8

/-- Natural alignment of a primitive scalar type. -/
def FidlPrimType.alignment : FidlPrimType → Nat :=
  FidlPrimType.inlineSize

/-- Handle subtype (`ZxObjType`), required rights bitmask (`ZxRights`), and nullability descriptor. -/
structure FidlHandleSpec where
  objType : ZxObjType
  rights : ZxRights
  nullable : Bool
  deriving DecidableEq, Repr

mutual
  /-- Data-driven FIDL v2 type descriptor.
      Structs, tables, and unions each carry an explicit `isResource : Bool` modifier
      (RFC-0057 / RFC-0120) so resource declarations (even those with zero handle fields)
      are distinguished from value types for handle confinement and persistence. -/
  inductive FidlType where
    | prim (p : FidlPrimType)
    | string (maxLen : Option Nat) (nullable : Bool)
    | vector (elem : FidlType) (maxLen : Option Nat) (nullable : Bool)
    | array (elem : FidlType) (count : Nat)
    | struct (inlineSize : Nat) (fields : List FidlField) (isResource : Bool)
    | table (fields : List FidlTableField) (isResource : Bool)
    | union (variants : List FidlUnionVariant) (flexible : Bool) (nullable : Bool) (isResource : Bool)
    | handle (spec : FidlHandleSpec)
    /-- Strict enum over integer primitive `prim`: valid raw little-endian unsigned bit
        patterns (modulo `2^(8 * prim.inlineSize)`) are exactly `members` (RFC-0033). -/
    | strictEnum (prim : FidlPrimType) (members : List Nat)
    /-- Strict bits over integer primitive `prim`: a raw unsigned bit pattern `v` is valid
        iff `v &&& mask = v` (RFC-0033). -/
    | strictBits (prim : FidlPrimType) (mask : Nat)
    /-- Boxed (optional) out-of-line struct (`box<S>` / `S:optional`, 8-byte presence + OOL body). -/
    | box (inner : FidlType)
    /-- Named recursive type reference resolved against `FidlTypeEnv`, carrying its target
        declaration's inline byte size and natural alignment (`8` for every valid FIDL
        recursion cycle, which crosses an 8-byte-aligned `box`, `vector`, `table`, or `union`). -/
    | ref (name : String) (inlineSize : Nat) (alignment : Nat)

  /-- Field descriptor inside a FIDL struct (ordered by ascending `offset`). -/
  structure FidlField where
    name : String
    ty : FidlType
    offset : Nat

  /-- Field descriptor inside a FIDL table.
      In FIDL v2, a table is encoded on the wire as a `vector<envelope>` indexed densely by
      1-based slot position (`1 .. maxOrdinal`, bounded by `maxVectorCount = 2^32 - 1`), so
      `ordinal` is a 1-based `Nat` slot index rather than a standalone wire integer tag. -/
  structure FidlTableField where
    ordinal : Nat
    name : String
    ty : FidlType

  /-- Variant descriptor inside a FIDL union.
      In FIDL v2, a union begins on the wire with an explicit 64-bit `uint64` tag (`0` when
      absent, non-zero `1 .. 2^64 - 1` when present), so `ordinal` is `BitVec 64` (matching
      `FidlMethod.ordinal`). -/
  structure FidlUnionVariant where
    ordinal : BitVec 64
    name : String
    ty : FidlType
end

/-- Inline byte size of a FIDL v2 type descriptor. -/
def FidlType.inlineSize : FidlType → Nat
  | .prim p => p.inlineSize
  | .string _ _ => 16
  | .vector _ _ _ => 16
  | .array elem count => count * elem.inlineSize
  | .struct sz _ _ => sz
  | .table _ _ => 16
  | .union _ _ _ _ => 16
  | .handle _ => 4
  | .strictEnum p _ => p.inlineSize
  | .strictBits p _ => p.inlineSize
  | .box _ => 8
  | .ref _ sz _ => sz

/-- Natural FIDL v2 inline byte alignment of a type descriptor (`1`, `2`, `4`, or `8` for all
    valid inline types). Recursive `.ref` nodes carry their target declaration's natural
    alignment (`8` for valid recursive structs, tables, and unions, since every legal FIDL
    recursion cycle crosses at least one 8-byte-aligned out-of-line boundary; bare `.ref`
    can appear directly as a struct field for recursive tables, unions, and OOL-reached
    recursive structs). -/
def FidlType.alignment : FidlType → Nat
  | .prim p | .strictEnum p _ | .strictBits p _ => p.alignment
  | .handle _ => 4
  | .string _ _ | .vector _ _ _ | .table _ _ | .union _ _ _ _ | .box _ => 8
  | .array elem _ => elem.alignment
  | .struct _ fs _ => goFields 1 fs
  | .ref _ _ align => align
where
  goFields (acc : Nat) : List FidlField → Nat
    | [] => acc
    | ⟨_, ty, _⟩ :: fs => goFields (max acc ty.alignment) fs
termination_by structural t => t

/-- Environment mapping qualified declaration names to `FidlType` descriptors for
    resolving recursive `.ref` nodes. -/
abbrev FidlTypeEnv := List (String × FidlType)

/-- Look up a named type descriptor in a `FidlTypeEnv`. -/
def lookupTypeEnv : FidlTypeEnv → String → Option FidlType
  | [], _ => none
  | (k, t) :: rest, name => if k == name then some t else lookupTypeEnv rest name

/-- Universal upper bound on `.ref` unfoldings along any single root-to-leaf path under `env`:
    each of the `maxOolDepth + 1` (`33`) legal out-of-line levels can unfold each entry of
    `env` at most once before `inlineVis` rejects an inline cycle (`.cyclicInlineType`),
    plus `1` step for a terminal missing-ref or cycle check. -/
def refUnfoldFuel (env : FidlTypeEnv) : Nat :=
  (maxOolDepth + 1) * env.length + 1

/-- FIDL protocol openness (RFC-0138). -/
inductive FidlOpenness where
  | closed
  | ajar
  | open
  deriving DecidableEq, Repr

/-- Direction of a FIDL transactional message. -/
inductive MsgDirection where
  | request
  | response
  deriving DecidableEq, Repr

/-- Interaction pattern and optional per-direction body schemas of a FIDL protocol method.
    Distinguishes bodyless messages (`request = none` / `response = none`, which still carry
    a 16-byte transactional header) from absent directions, while making illegal combinations
    (neither direction present, or a payload attached to an absent direction) unrepresentable. -/
inductive FidlMethodKind where
  | oneWay (request : Option FidlType)
  | twoWay (request : Option FidlType) (response : Option FidlType)
  | event (response : Option FidlType)

/-- Whether `k` accepts client-to-server request messages. -/
def FidlMethodKind.hasRequest : FidlMethodKind → Bool
  | .oneWay _ | .twoWay _ _ => true
  | .event _ => false

/-- Whether `k` accepts server-to-client response or event messages. -/
def FidlMethodKind.hasResponse : FidlMethodKind → Bool
  | .twoWay _ _ | .event _ => true
  | .oneWay _ => false

/-- Optional client-to-server request body schema (`none` if bodyless or `.event`). -/
def FidlMethodKind.requestType : FidlMethodKind → Option FidlType
  | .oneWay req | .twoWay req _ => req
  | .event _ => none

/-- Optional server-to-client response/event body schema (`none` if bodyless or `.oneWay`). -/
def FidlMethodKind.responseType : FidlMethodKind → Option FidlType
  | .twoWay _ resp | .event resp => resp
  | .oneWay _ => none

/-- Whether `k` is a two-way request/response interaction (requiring non-zero `txid`). -/
def FidlMethodKind.isTwoWay : FidlMethodKind → Bool
  | .twoWay _ _ => true
  | .oneWay _ | .event _ => false

/-- Resolve `(isTwoWay, payloadType)` for `dir` if `dir` is valid for `k`, else `none`. -/
def FidlMethodKind.directionSpec : FidlMethodKind → MsgDirection → Option (Bool × Option FidlType)
  | .oneWay req, .request => some (false, req)
  | .twoWay req _, .request => some (true, req)
  | .twoWay _ resp, .response => some (true, resp)
  | .event resp, .response => some (false, resp)
  | .oneWay _, .response | .event _, .request => none

/-- FIDL protocol method descriptor. -/
structure FidlMethod where
  name : String
  ordinal : BitVec 64
  strict : Bool
  kind : FidlMethodKind

def FidlMethod.hasRequest (m : FidlMethod) : Bool := m.kind.hasRequest
def FidlMethod.hasResponse (m : FidlMethod) : Bool := m.kind.hasResponse
def FidlMethod.requestType (m : FidlMethod) : Option FidlType := m.kind.requestType
def FidlMethod.responseType (m : FidlMethod) : Option FidlType := m.kind.responseType
def FidlMethod.isTwoWay (m : FidlMethod) : Bool := m.kind.isTwoWay

/-- FIDL protocol descriptor. -/
structure FidlProtocol where
  name : String
  methods : List FidlMethod
  openness : FidlOpenness

/-- Look up a method in a protocol by its 64-bit FIDL ordinal. -/
def FidlProtocol.findMethod (proto : FidlProtocol) (ord : BitVec 64) : Option FidlMethod :=
  proto.methods.find? (fun m => m.ordinal == ord)

/-- Look up a method in a protocol by its FIDL method name. -/
def FidlProtocol.findMethodByName (proto : FidlProtocol) (name : String) : Option FidlMethod :=
  proto.methods.find? (fun m => m.name == name)

/-! ### Runtime FIDL Values -/

/-- Runtime FIDL handle metadata (`ZxHandleInfo` from `Sdk.Vx.Tcb.Zircon.Types`, modeling
    `zx_handle_info_t`: handle value, Zircon object type, and rights). -/
abbrev FidlHandle := ZxHandleInfo

/-- Check whether a runtime handle satisfies a schema's object type and rights constraints. -/
def checkHandleSpec (spec : FidlHandleSpec) (h : FidlHandle) : Except SchemaError Unit :=
  if spec.objType != ZX_OBJ_TYPE_NONE && h.objType != spec.objType then
    .error .handleTypeMismatch
  else if spec.rights != ZX_RIGHT_SAME_RIGHTS && !hasRights h.rights spec.rights then
    .error .handleRightsMismatch
  else
    .ok ()

/-- Update a handle's rights to `spec.rights` per RFC-0028 whenever concrete rights are
    requested (`spec.rights ≠ ZX_RIGHT_SAME_RIGHTS`, including `spec.rights = ZX_RIGHT_NONE`
    setting rights to `0`). Callers must validate with `checkHandleSpec` first so the new
    rights are a subset of `h.rights`, modeling `zx_handle_replace` on decode. -/
def updateHandleRights (spec : FidlHandleSpec) (h : FidlHandle) : FidlHandle :=
  if spec.rights == ZX_RIGHT_SAME_RIGHTS then h
  else { h with rights := spec.rights }

/-- Raw envelope payload preserved for unknown ordinals in flexible tables and unions. -/
inductive FidlUnknownEnvelope where
  | inline (data : BitVec 32) (handles : List FidlHandle)
  | outOfLine (bytes : List Byte) (handles : List FidlHandle)
  deriving DecidableEq, Repr

mutual
  /-- Runtime FIDL value matching a `FidlType` descriptor.
      Present values carry unwrapped payloads; `.null` is the single absent value for
      nullable schema types (`string:optional`, `vector<T>:optional`, `zx.Handle:optional`,
      `Union:optional`, and `box<S>`). -/
  inductive FidlValue where
    | null
    | bool (v : Bool)
    | int8 (v : BitVec 8)
    | uint8 (v : BitVec 8)
    | int16 (v : BitVec 16)
    | uint16 (v : BitVec 16)
    | int32 (v : BitVec 32)
    | uint32 (v : BitVec 32)
    | int64 (v : BitVec 64)
    | uint64 (v : BitVec 64)
    | float32 (bits : BitVec 32)
    | float64 (bits : BitVec 64)
    | string (utf8 : List Byte)
    | vector (elems : List FidlValue)
    | array (elems : List FidlValue)
    | struct (fields : List FidlValue)
    | table (entries : List (Nat × FidlTableEntryValue))
    | union (ordinal : BitVec 64) (val : FidlValue)
    | unionUnknown (ordinal : BitVec 64) (env : FidlUnknownEnvelope)
    | handle (h : FidlHandle)
    | box (val : FidlValue)

  /-- Value of a present table field: either a decoded known field or a raw unknown envelope. -/
  inductive FidlTableEntryValue where
    | known (val : FidlValue)
    | unknown (env : FidlUnknownEnvelope)
end

/-! ### Scalar Bit-Pattern & Unknown-Envelope Helpers -/

/-- Raw little-endian unsigned bit pattern of an integer scalar value (`none` otherwise). -/
def FidlValue.scalarBits? : FidlValue → Option Nat
  | .int8 x => some x.toNat
  | .uint8 x => some x.toNat
  | .int16 x => some x.toNat
  | .uint16 x => some x.toNat
  | .int32 x => some x.toNat
  | .uint32 x => some x.toNat
  | .int64 x => some x.toNat
  | .uint64 x => some x.toNat
  | _ => none

/-- Whether `v` is a known member of a strict enum with raw member values `members`. -/
def strictEnumOk (members : List Nat) (v : FidlValue) : Bool :=
  match v.scalarBits? with
  | some r => members.contains r
  | none => false

/-- Whether `v` sets only known bits of a strict bits type with mask `mask`. -/
def strictBitsOk (mask : Nat) (v : FidlValue) : Bool :=
  match v.scalarBits? with
  | some r => (r &&& mask) == r
  | none => false

/-- Look up a union variant descriptor by its 64-bit wire ordinal. -/
def findUnionVariant : List FidlUnionVariant → BitVec 64 → Option FidlUnionVariant
  | [], _ => none
  | v :: vs, ord => if v.ordinal == ord then some v else findUnionVariant vs ord

/-- Whether an unknown flexible envelope carries one or more handles. -/
def FidlUnknownEnvelope.hasHandles : FidlUnknownEnvelope → Bool
  | .inline _ hs => !hs.isEmpty
  | .outOfLine _ hs => !hs.isEmpty

/-- Close/drop handles carried by an unknown flexible envelope (GIDL value-type semantics). -/
def closeUnknownEnvelopeHandles : FidlUnknownEnvelope → FidlUnknownEnvelope
  | .inline data _ => .inline data []
  | .outOfLine bs _ => .outOfLine bs []

/-- Decode a non-zero 8-byte FIDL v2 envelope as an unknown flexible envelope. -/
def decodeUnknownEnvelope (envBytes : List Byte) (ool : List Byte) (handles : List FidlHandle) :
    Except SchemaError (FidlUnknownEnvelope × List Byte × List FidlHandle) :=
  if envBytes.length != 8 then
    .error (.wire .tooFewBytes)
  else
    match decodeU32LE (envBytes.take 4),
          decodeU16LE ((envBytes.drop 4).take 2),
          decodeU16LE ((envBytes.drop 6).take 2) with
    | some first4, some numHandlesBv, some flags =>
      let numHandles := numHandlesBv.toNat
      if flags == envelopeFlagInline then
        if numHandles > 1 then
          .error .invalidEnvelopeNumHandles
        else if handles.length < numHandles then
          .error .missingHandle
        else
          .ok (.inline first4 (handles.take numHandles), ool, handles.drop numHandles)
      else if flags == envelopeFlagOutOfLine then
        let numBytes := first4.toNat
        if numBytes == 0 || numBytes % 8 != 0 then
          .error .invalidEnvelopeNumBytes
        else if numHandles * 4 > numBytes then
          .error .invalidEnvelopeNumHandles
        else if ool.length < numBytes then
          .error (.wire .tooFewBytes)
        else if handles.length < numHandles then
          .error .missingHandle
        else
          .ok (.outOfLine (ool.take numBytes) (handles.take numHandles),
               ool.drop numBytes, handles.drop numHandles)
      else
        .error .invalidEnvelopeFlags
    | _, _, _ => .error (.wire .tooFewBytes)

/-! ### Generic FIDL v2 Wire Decoder -/

/-- Type of an inline value decoder callback. -/
abbrev InlineDecoder :=
  FidlType → List Byte → List Byte → List FidlHandle →
  Except EvalError (FidlValue × List Byte × List FidlHandle)

/-- Decode `count` consecutive inline elements (for vectors and fixed arrays). -/
def decodeSeqElems (dec : InlineDecoder) (elemTy : FidlType) (elemSize : Nat) :
    Nat → List Byte → List Byte → List FidlHandle →
    Except EvalError (List FidlValue × List Byte × List FidlHandle)
  | 0, _, ool, handles => .ok ([], ool, handles)
  | n + 1, inlineBytes, ool, handles =>
    let chunk := inlineBytes.take elemSize
    let restInline := inlineBytes.drop elemSize
    match dec elemTy chunk ool handles with
    | .error e => .error e
    | .ok (v, ool1, hs1) =>
      match decodeSeqElems dec elemTy elemSize n restInline ool1 hs1 with
      | .error e => .error e
      | .ok (vs, ool2, hs2) => .ok (v :: vs, ool2, hs2)

/-- Decode a non-zero 8-byte FIDL v2 envelope for a known type `ty`, enforcing
    inline representation iff `ty.inlineSize ≤ 4` and exact byte/handle accounting. -/
def decodeEnvelopeWith (dec : InlineDecoder) (ty : FidlType) (envBytes : List Byte)
    (ool : List Byte) (handles : List FidlHandle) :
    Except EvalError (FidlValue × List Byte × List FidlHandle) :=
  if envBytes.length != 8 then
    .error (.schema (.wire .tooFewBytes))
  else
    match decodeU32LE (envBytes.take 4),
          decodeU16LE ((envBytes.drop 4).take 2),
          decodeU16LE ((envBytes.drop 6).take 2) with
    | some first4, some numHandlesBv, some flags =>
      let numHandles := numHandlesBv.toNat
      if flags == envelopeFlagInline then
        if ty.inlineSize > 4 then
          .error (.schema .invalidEnvelopeFlags)
        else if numHandles > 1 then
          .error (.schema .invalidEnvelopeNumHandles)
        else if handles.length < numHandles then
          .error (.schema .missingHandle)
        else
          let data4 := envBytes.take 4
          let valBytes := data4.take ty.inlineSize
          let padBytes := data4.drop ty.inlineSize
          if !allZero padBytes then
            .error (.schema (.wire .nonZeroPadding))
          else
            let envHs := handles.take numHandles
            let restHs := handles.drop numHandles
            match dec ty valBytes [] envHs with
            | .error e => .error e
            | .ok (val, remOol, remHs) =>
              if !remOol.isEmpty then
                .error (.schema .invalidEnvelopeNumBytes)
              else if !remHs.isEmpty then
                .error (.schema .invalidEnvelopeNumHandles)
              else
                .ok (val, ool, restHs)
      else if flags == envelopeFlagOutOfLine then
        if ty.inlineSize ≤ 4 then
          .error (.schema .invalidEnvelopeFlags)
        else
          let numBytes := first4.toNat
          if numBytes == 0 || numBytes % 8 != 0 then
            .error (.schema .invalidEnvelopeNumBytes)
          else if numHandles * 4 > numBytes then
            .error (.schema .invalidEnvelopeNumHandles)
          else if ool.length < numBytes then
            .error (.schema (.wire .tooFewBytes))
          else if handles.length < numHandles then
            .error (.schema .missingHandle)
          else
            let envOol := ool.take numBytes
            let restOol := ool.drop numBytes
            let envHs := handles.take numHandles
            let restHs := handles.drop numHandles
            let alignedInl := align8 ty.inlineSize
            if envOol.length < alignedInl then
              .error (.schema .invalidEnvelopeNumBytes)
            else
              let inlPart := envOol.take ty.inlineSize
              let padPart := (envOol.drop ty.inlineSize).take (padLen8 ty.inlineSize)
              let innerOol := envOol.drop alignedInl
              if !allZero padPart then
                .error (.schema (.wire .nonZeroPadding))
              else
                match dec ty inlPart innerOol envHs with
                | .error e => .error e
                | .ok (val, remOol, remHs) =>
                  if !remOol.isEmpty then
                    .error (.schema .invalidEnvelopeNumBytes)
                  else if !remHs.isEmpty then
                    .error (.schema .invalidEnvelopeNumHandles)
                  else
                    .ok (val, restOol, restHs)
      else
        .error (.schema .invalidEnvelopeFlags)
    | _, _, _ => .error (.schema (.wire .tooFewBytes))

/-- Decode a primitive scalar `FidlValue` of type `FidlPrimType` from an exact-size inline slice. -/
def decodePrim : FidlPrimType → List Byte → List Byte → List FidlHandle →
    Except SchemaError (FidlValue × List Byte × List FidlHandle)
  | .bool, inlineBytes, ool, handles =>
    match inlineBytes with
    | [0x00#8] => .ok (.bool false, ool, handles)
    | [0x01#8] => .ok (.bool true, ool, handles)
    | [_] => .error .invalidBool
    | _ => .error (.wire .tooFewBytes)
  | .int8, inlineBytes, ool, handles =>
    match inlineBytes with
    | [b] => .ok (.int8 b, ool, handles)
    | _ => .error (.wire .tooFewBytes)
  | .uint8, inlineBytes, ool, handles =>
    match inlineBytes with
    | [b] => .ok (.uint8 b, ool, handles)
    | _ => .error (.wire .tooFewBytes)
  | .int16, inlineBytes, ool, handles =>
    match decodeU16LE inlineBytes with
    | some v => .ok (.int16 v, ool, handles)
    | none => .error (.wire .tooFewBytes)
  | .uint16, inlineBytes, ool, handles =>
    match decodeU16LE inlineBytes with
    | some v => .ok (.uint16 v, ool, handles)
    | none => .error (.wire .tooFewBytes)
  | .int32, inlineBytes, ool, handles =>
    match decodeU32LE inlineBytes with
    | some v => .ok (.int32 v, ool, handles)
    | none => .error (.wire .tooFewBytes)
  | .uint32, inlineBytes, ool, handles =>
    match decodeU32LE inlineBytes with
    | some v => .ok (.uint32 v, ool, handles)
    | none => .error (.wire .tooFewBytes)
  | .int64, inlineBytes, ool, handles =>
    match decodeU64LE inlineBytes with
    | some v => .ok (.int64 v, ool, handles)
    | none => .error (.wire .tooFewBytes)
  | .uint64, inlineBytes, ool, handles =>
    match decodeU64LE inlineBytes with
    | some v => .ok (.uint64 v, ool, handles)
    | none => .error (.wire .tooFewBytes)
  | .float32, inlineBytes, ool, handles =>
    match decodeU32LE inlineBytes with
    | some v => .ok (.float32 v, ool, handles)
    | none => .error (.wire .tooFewBytes)
  | .float64, inlineBytes, ool, handles =>
    match decodeU64LE inlineBytes with
    | some v => .ok (.float64 v, ool, handles)
    | none => .error (.wire .tooFewBytes)

/-- Decode `remCount` table envelope slots via a pre-resolved per-ordinal slot decoder `decKnown`,
    closing/dropping unknown-envelope handles when `keepUnknownHandles = false` per GIDL. -/
def decodeTableSlotsWith
    (decKnown : Nat → Option (List Byte → List Byte → List FidlHandle →
      Except EvalError (FidlValue × List Byte × List FidlHandle)))
    (keepUnknownHandles : Bool) (slotDepth curOrd : Nat) :
    Nat → List Byte → List Byte → List FidlHandle →
    Except EvalError (List (Nat × FidlTableEntryValue) × List Byte × List FidlHandle)
  | 0, _, ool, handles => .ok ([], ool, handles)
  | remCount' + 1, envBytes, ool, handles =>
    let env := envBytes.take 8
    let restEnv := envBytes.drop 8
    if allZero env then
      decodeTableSlotsWith decKnown keepUnknownHandles slotDepth (curOrd + 1) remCount' restEnv ool handles
    else if slotDepth ≥ maxOolDepth then
      .error (.schema .depthExceeded)
    else
      match decKnown curOrd with
      | some decSlot =>
        match decSlot env ool handles with
        | .error e => .error e
        | .ok (val, ool1, hs1) =>
          match decodeTableSlotsWith decKnown keepUnknownHandles slotDepth (curOrd + 1) remCount' restEnv ool1 hs1 with
          | .error e => .error e
          | .ok (restEntries, ool2, hs2) =>
            .ok ((curOrd, .known val) :: restEntries, ool2, hs2)
      | none =>
        match decodeUnknownEnvelope env ool handles with
        | .error e => .error (.schema e)
        | .ok (unk, ool1, hs1) =>
          let unk' := if keepUnknownHandles then unk else closeUnknownEnvelopeHandles unk
          match decodeTableSlotsWith decKnown keepUnknownHandles slotDepth (curOrd + 1) remCount' restEnv ool1 hs1 with
          | .error e => .error e
          | .ok (restEntries, ool2, hs2) =>
            .ok ((curOrd, .unknown unk') :: restEntries, ool2, hs2)

/-- Structurally decode any `FidlType` AST node without consuming interpreter `fuel`,
    enforcing per-node `isResource` (`allowHandles`), tracking `inlineVis` across inline
    `.ref` steps (resetting `inlineVis` to `[]` whenever an out-of-line boundary increments
    `oolDepth`), and delegating `.ref` nodes to `onRef`. -/
def decodeInlineStep
    (onRef : Bool → Nat → List String → String → Nat → List Byte → List Byte → List FidlHandle →
      Except EvalError (FidlValue × List Byte × List FidlHandle)) :
    FidlType → Bool → Nat → List String → List Byte → List Byte → List FidlHandle →
    Except EvalError (FidlValue × List Byte × List FidlHandle)
  | .prim p, _, _, _, inlineBytes, ool, handles =>
    liftSchemaExcept (decodePrim p inlineBytes ool handles)
  | .handle spec, allowHandles, _, _, inlineBytes, ool, handles =>
    if !allowHandles then
      .error (.schema .handleInValueType)
    else
      match decodeU32LE inlineBytes with
      | none => .error (.schema (.wire .tooFewBytes))
      | some indicator =>
        if indicator == handleAbsent then
          if !spec.nullable then
            .error (.schema (.wire .nonNullableWithNullValue))
          else
            .ok (.null, ool, handles)
        else if indicator == handlePresent then
          match handles with
          | [] => .error (.schema .missingHandle)
          | h :: restHs =>
            match checkHandleSpec spec h with
            | .error e => .error (.schema e)
            | .ok () => .ok (.handle (updateHandleRights spec h), ool, restHs)
        else
          .error (.schema (.wire .invalidPresenceIndicator))
  | .string maxLen nullable, _, oolDepth, _, inlineBytes, ool, handles =>
    match decodeU64LE (inlineBytes.take 8), decodeU64LE ((inlineBytes.drop 8).take 8) with
    | some count, some presence =>
      if presence == presenceAbsent then
        if count != 0#64 then
          .error (.schema (.wire .nonEmptyStringWithNullBody))
        else if !nullable then
          .error (.schema (.wire .nonNullableWithNullValue))
        else
          .ok (.null, ool, handles)
      else if presence == presencePresent then
        let n := count.toNat
        if n > maxVectorCount then
          .error (.schema (.wire .countExceeds32BitLimit))
        else if exceedsMaxLen n maxLen then
          .error (.schema (.wire .stringTooLong))
        else if n == 0 then
          .ok (.string [], ool, handles)
        else if oolDepth ≥ maxOolDepth then
          .error (.schema .depthExceeded)
        else
          let expected := align8 n
          if ool.length < expected then
            .error (.schema (.wire .tooFewBytes))
          else
            let chunk := ool.take expected
            let remOol := ool.drop expected
            let strBytes := chunk.take n
            let padBytes := chunk.drop n
            if !allZero padBytes then
              .error (.schema (.wire .nonZeroPadding))
            else if !isValidUtf8 strBytes then
              .error (.schema (.wire .invalidUtf8))
            else
              .ok (.string strBytes, remOol, handles)
      else
        .error (.schema (.wire .invalidPresenceIndicator))
    | _, _ => .error (.schema (.wire .tooFewBytes))
  | .vector elemTy maxLen nullable, allowHandles, oolDepth, _, inlineBytes, ool, handles =>
    match decodeU64LE (inlineBytes.take 8), decodeU64LE ((inlineBytes.drop 8).take 8) with
    | some count, some presence =>
      if presence == presenceAbsent then
        if count != 0#64 then
          .error (.schema .nonEmptyVectorWithNullBody)
        else if !nullable then
          .error (.schema (.wire .nonNullableWithNullValue))
        else
          .ok (.null, ool, handles)
      else if presence == presencePresent then
        let n := count.toNat
        if n > maxVectorCount then
          .error (.schema (.wire .countExceeds32BitLimit))
        else if exceedsMaxLen n maxLen then
          .error (.schema .vectorTooLong)
        else if n == 0 then
          .ok (.vector [], ool, handles)
        else if oolDepth ≥ maxOolDepth then
          .error (.schema .depthExceeded)
        else
          let elemSize := elemTy.inlineSize
          let bodyLen := n * elemSize
          let alignedBodyLen := align8 bodyLen
          if ool.length < alignedBodyLen then
            .error (.schema (.wire .tooFewBytes))
          else
            let bodyChunk := ool.take bodyLen
            let bodyPad := (ool.drop bodyLen).take (padLen8 bodyLen)
            let oolAfterBody := ool.drop alignedBodyLen
            if !allZero bodyPad then
              .error (.schema (.wire .nonZeroPadding))
            else
              match decodeSeqElems (fun _ => decodeInlineStep onRef elemTy allowHandles (oolDepth + 1) [])
                  elemTy elemSize n bodyChunk oolAfterBody handles with
              | .error e => .error e
              | .ok (elems, finalOol, finalHs) =>
                .ok (.vector elems, finalOol, finalHs)
      else
        .error (.schema (.wire .invalidPresenceIndicator))
    | _, _ => .error (.schema (.wire .tooFewBytes))
  | .array elemTy count, allowHandles, oolDepth, inlineVis, inlineBytes, ool, handles =>
    match decodeSeqElems (fun _ => decodeInlineStep onRef elemTy allowHandles oolDepth inlineVis)
        elemTy elemTy.inlineSize count inlineBytes ool handles with
    | .error e => .error e
    | .ok (elems, finalOol, finalHs) =>
      .ok (.array elems, finalOol, finalHs)
  | .struct inlineSize fields isRes, allowHandles, oolDepth, inlineVis, inlineBytes, ool, handles =>
    if !allowHandles && isRes then
      .error (.schema .handleInValueType)
    else
      let childAllow := allowHandles && isRes
      match goStruct inlineSize 0 fields childAllow oolDepth inlineVis inlineBytes ool handles with
      | .error e => .error e
      | .ok (vals, finalOol, finalHs) =>
        .ok (.struct vals, finalOol, finalHs)
  | .table fields isRes, allowHandles, oolDepth, _, inlineBytes, ool, handles =>
    if !allowHandles && isRes then
      .error (.schema .handleInValueType)
    else
      let childAllow := allowHandles && isRes
      match decodeU64LE (inlineBytes.take 8), decodeU64LE ((inlineBytes.drop 8).take 8) with
      | some maxOrdBv, some presence =>
        if presence != presencePresent then
          .error (.schema (.wire .invalidPresenceIndicator))
        else
          let maxOrd := maxOrdBv.toNat
          if maxOrd > maxVectorCount then
            .error (.schema (.wire .countExceeds32BitLimit))
          else if maxOrd == 0 then
            .ok (.table [], ool, handles)
          else if oolDepth ≥ maxOolDepth then
            .error (.schema .depthExceeded)
          else
            let envArrLen := maxOrd * 8
            if ool.length < envArrLen then
              .error (.schema (.wire .tooFewBytes))
            else
              let envArr := ool.take envArrLen
              let oolAfterEnvs := ool.drop envArrLen
              match decodeTableSlotsWith (goTableField fields childAllow (oolDepth + 2))
                  childAllow (oolDepth + 1) 1 maxOrd envArr oolAfterEnvs handles with
              | .error e => .error e
              | .ok (entries, finalOol, finalHs) =>
                .ok (.table entries, finalOol, finalHs)
      | _, _ => .error (.schema (.wire .tooFewBytes))
  | .union variants flexible nullable isRes, allowHandles, oolDepth, _, inlineBytes, ool, handles =>
    if !allowHandles && isRes then
      .error (.schema .handleInValueType)
    else
      let childAllow := allowHandles && isRes
      match decodeU64LE (inlineBytes.take 8) with
      | none => .error (.schema (.wire .tooFewBytes))
      | some ordBv =>
        let envBytes := (inlineBytes.drop 8).take 8
        if envBytes.length != 8 then
          .error (.schema (.wire .tooFewBytes))
        else if ordBv == 0#64 then
          if !allZero envBytes then
            .error (.schema .unionOrdinalZeroWithNonNull)
          else if !nullable then
            .error (.schema (.wire .nonNullableWithNullValue))
          else
            .ok (.null, ool, handles)
        else if allZero envBytes then
          .error (.schema .nonEmptyZeroEnvelope)
        else if oolDepth ≥ maxOolDepth then
          .error (.schema .depthExceeded)
        else
          match goUnionVariant variants childAllow (oolDepth + 1) ordBv with
          | some decVariant =>
            match decVariant envBytes ool handles with
            | .error e => .error e
            | .ok (val, finalOol, finalHs) =>
              .ok (.union ordBv val, finalOol, finalHs)
          | none =>
            if !flexible then
              .error (.schema .unknownStrictUnionOrdinal)
            else
              match decodeUnknownEnvelope envBytes ool handles with
              | .error e => .error (.schema e)
              | .ok (unk, finalOol, finalHs) =>
                let unk' := if childAllow then unk else closeUnknownEnvelopeHandles unk
                .ok (.unionUnknown ordBv unk', finalOol, finalHs)
  | .strictEnum p members, _, _, _, inlineBytes, ool, handles =>
    match decodePrim p inlineBytes ool handles with
    | .error e => .error (.schema e)
    | .ok (v, finalOol, finalHs) =>
      if strictEnumOk members v then .ok (v, finalOol, finalHs)
      else .error (.schema .invalidStrictEnum)
  | .strictBits p mask, _, _, _, inlineBytes, ool, handles =>
    match decodePrim p inlineBytes ool handles with
    | .error e => .error (.schema e)
    | .ok (v, finalOol, finalHs) =>
      if strictBitsOk mask v then .ok (v, finalOol, finalHs)
      else .error (.schema .invalidStrictBits)
  | .box inner, allowHandles, oolDepth, _, inlineBytes, ool, handles =>
    match decodeU64LE inlineBytes with
    | none => .error (.schema (.wire .tooFewBytes))
    | some presence =>
      if presence == presenceAbsent then
        .ok (.null, ool, handles)
      else if presence == presencePresent then
        if oolDepth ≥ maxOolDepth then
          .error (.schema .depthExceeded)
        else
          let sz := inner.inlineSize
          let aligned := align8 sz
          if ool.length < aligned then
            .error (.schema (.wire .tooFewBytes))
          else
            let inlPart := ool.take sz
            let padPart := (ool.drop sz).take (padLen8 sz)
            let oolAfterBody := ool.drop aligned
            if !allZero padPart then
              .error (.schema (.wire .nonZeroPadding))
            else
              match decodeInlineStep onRef inner allowHandles (oolDepth + 1) [] inlPart oolAfterBody handles with
              | .error e => .error e
              | .ok (val, finalOol, finalHs) =>
                .ok (.box val, finalOol, finalHs)
      else
        .error (.schema (.wire .invalidPresenceIndicator))
  | .ref name sz _, allowHandles, oolDepth, inlineVis, inlineBytes, ool, handles =>
    onRef allowHandles oolDepth inlineVis name sz inlineBytes ool handles
where
  goStruct (inlineSize pos : Nat) :
      List FidlField → Bool → Nat → List String → List Byte → List Byte → List FidlHandle →
      Except EvalError (List FidlValue × List Byte × List FidlHandle)
    | [], _, _, _, inlineBytes, ool, handles =>
      if pos ≤ inlineSize then
        let tailPad := inlineBytes.take (inlineSize - pos)
        if allZero tailPad then
          .ok ([], ool, handles)
        else
          .error (.schema (.wire .nonZeroPadding))
      else
        .error (.schema .invalidStructLayout)
    | ⟨_, fTy, fOff⟩ :: fs, allowHandles, oolDepth, inlineVis, inlineBytes, ool, handles =>
      let fSize := fTy.inlineSize
      if pos ≤ fOff && fOff + fSize ≤ inlineSize then
        let gapLen := fOff - pos
        let gapBytes := inlineBytes.take gapLen
        let afterGap := inlineBytes.drop gapLen
        if !allZero gapBytes then
          .error (.schema (.wire .nonZeroPadding))
        else
          let fSlice := afterGap.take fSize
          let restInline := afterGap.drop fSize
          match decodeInlineStep onRef fTy allowHandles oolDepth inlineVis fSlice ool handles with
          | .error e => .error e
          | .ok (v, ool1, hs1) =>
            match goStruct inlineSize (fOff + fSize) fs allowHandles oolDepth inlineVis restInline ool1 hs1 with
            | .error e => .error e
            | .ok (vs, ool2, hs2) => .ok (v :: vs, ool2, hs2)
      else
        .error (.schema .invalidStructLayout)
  goTableField :
      List FidlTableField → Bool → Nat → Nat →
      Option (List Byte → List Byte → List FidlHandle →
        Except EvalError (FidlValue × List Byte × List FidlHandle))
    | [], _, _, _ => none
    | ⟨fOrd, _, fTy⟩ :: fs, allowHandles, innerDepth, ord =>
      if fOrd == ord then
        some (decodeEnvelopeWith (fun _ => decodeInlineStep onRef fTy allowHandles innerDepth []) fTy)
      else
        goTableField fs allowHandles innerDepth ord
  goUnionVariant :
      List FidlUnionVariant → Bool → Nat → BitVec 64 →
      Option (List Byte → List Byte → List FidlHandle →
        Except EvalError (FidlValue × List Byte × List FidlHandle))
    | [], _, _, _ => none
    | ⟨vOrd, _, vTy⟩ :: vs, allowHandles, innerDepth, ord =>
      if vOrd == ord then
        some (decodeEnvelopeWith (fun _ => decodeInlineStep onRef vTy allowHandles innerDepth []) vTy)
      else
        goUnionVariant vs allowHandles innerDepth ord
termination_by structural ty => ty

/-- Resolve and decode a `.ref` node in `env`, rejecting zero-OOL inline cycles
    (`name ∈ inlineVis` -> `.cyclicInlineType`), consuming 1 unit of `fuel` per `.ref`
    unfolding, and returning `.error .outOfFuel` if `fuel = 0`. -/
def decodeRefAtDepth (env : FidlTypeEnv) :
    Nat → Bool → Nat → List String → String → Nat → List Byte → List Byte → List FidlHandle →
    Except EvalError (FidlValue × List Byte × List FidlHandle)
  | 0, _, _, _, _, _, _, _, _ => .error .outOfFuel
  | fuel' + 1, allowHandles, oolDepth, inlineVis, name, sz, inlineBytes, ool, handles =>
    if inlineVis.contains name then
      .error (.schema .cyclicInlineType)
    else
      match lookupTypeEnv env name with
      | none => .error (.schema .unknownTypeRef)
      | some t' =>
        if t'.inlineSize != sz then .error (.schema .invalidStructLayout)
        else decodeInlineStep (decodeRefAtDepth env fuel') t'
          allowHandles oolDepth (name :: inlineVis) inlineBytes ool handles

/-- Fuel-parameterized inline decoder tracking explicit OOL recursion depth
    (`oolDepth ≤ maxOolDepth = 32`), enforcing value/resource handle confinement
    (`allowHandles`), and applying RFC-0028 post-decode handle rights attenuation.
    Spends `fuel` exclusively on `.ref` unfoldings. -/
def boundedDecodeInlineAtDepth (fuel : Nat) (env : FidlTypeEnv) (allowHandles : Bool)
    (oolDepth : Nat) (ty : FidlType) (inlineBytes ool : List Byte) (handles : List FidlHandle) :
    Except EvalError (FidlValue × List Byte × List FidlHandle) :=
  decodeInlineStep (decodeRefAtDepth env fuel) ty allowHandles oolDepth [] inlineBytes ool handles

/-- Fuel-parameterized top-level inline decoder (`oolDepth = 0`). -/
def boundedDecodeInline (fuel : Nat) (env : FidlTypeEnv) (allowHandles : Bool)
    (ty : FidlType) (inlineBytes ool : List Byte) (handles : List FidlHandle) :
    Except EvalError (FidlValue × List Byte × List FidlHandle) :=
  boundedDecodeInlineAtDepth fuel env allowHandles 0 ty inlineBytes ool handles

/-- Fuel-parameterized top-level message payload decoder, checking primary-object alignment
    padding and ensuring all bytes and handles are consumed. -/
def boundedDecodeValue (fuel : Nat) (env : FidlTypeEnv) (allowHandles : Bool)
    (ty : FidlType) (bytes : List Byte) (handles : List FidlHandle) :
    Except EvalError FidlValue :=
  let alignedInl := align8 ty.inlineSize
  if bytes.length < alignedInl then
    .error (.schema (.wire .tooFewBytes))
  else
    let inlPart := bytes.take ty.inlineSize
    let padPart := (bytes.drop ty.inlineSize).take (padLen8 ty.inlineSize)
    let oolPart := bytes.drop alignedInl
    if !allZero padPart then
      .error (.schema (.wire .nonZeroPadding))
    else
      match boundedDecodeInline fuel env allowHandles ty inlPart oolPart handles with
      | .error e => .error e
      | .ok (val, remOol, remHs) =>
        if !remOol.isEmpty then
          .error (.schema (.wire .tooManyBytes))
        else if !remHs.isEmpty then
          .error (.schema (.wire .unexpectedHandles))
        else
          .ok val

/-- Decode a `FidlValue` of type `ty` under `env` starting at top-level OOL depth `0`. -/
def decodeInline (env : FidlTypeEnv) (ty : FidlType)
    (inlineBytes ool : List Byte) (handles : List FidlHandle) :
    Except EvalError (FidlValue × List Byte × List FidlHandle) :=
  boundedDecodeInline (refUnfoldFuel env) env true ty inlineBytes ool handles

/-- Decode a top-level FIDL v2 message payload under `env`, checking primary-object alignment
    padding and ensuring all bytes and handles are consumed. -/
def decodeValue (env : FidlTypeEnv) (ty : FidlType) (bytes : List Byte) (handles : List FidlHandle) :
    Except EvalError FidlValue :=
  boundedDecodeValue (refUnfoldFuel env) env true ty bytes handles

/-! ### RFC-0120 Value vs. Resource (`isResource`) Validation -/

/-- Structurally check whether `ty` declares any `.handle` field or `isResource = true`
    struct/table/union without consuming `fuel` on compound AST nodes, delegating `.ref`
    resolution to `onRef`. -/
def containsHandleStep (onRef : List String → String → Bool) :
    FidlType → List String → Bool
  | .handle _, _ => true
  | .prim _, _ | .string _ _, _ | .strictEnum _ _, _ | .strictBits _ _, _ => false
  | .vector e _ _, vis | .array e _, vis | .box e, vis => containsHandleStep onRef e vis
  | .struct _ fs isRes, vis => isRes || goFields fs vis
  | .table fs isRes, vis => isRes || goTableFields fs vis
  | .union vs _ _ isRes, vis => isRes || goVariants vs vis
  | .ref name _ _, vis => onRef vis name
where
  goFields : List FidlField → List String → Bool
    | [], _ => false
    | ⟨_, ty, _⟩ :: rest, vis => containsHandleStep onRef ty vis || goFields rest vis
  goTableFields : List FidlTableField → List String → Bool
    | [], _ => false
    | ⟨_, _, ty⟩ :: rest, vis => containsHandleStep onRef ty vis || goTableFields rest vis
  goVariants : List FidlUnionVariant → List String → Bool
    | [], _ => false
    | ⟨_, _, ty⟩ :: rest, vis => containsHandleStep onRef ty vis || goVariants rest vis
termination_by structural ty => ty

/-- Resolve `.ref` nodes for `containsHandle`, spending steps only on unvisited `.ref`s
    (cycles return `false`; missing `.ref` fails closed with `true`). -/
def containsHandleRef (env : FidlTypeEnv) : Nat → List String → String → Bool
  | 0, vis, name => !vis.contains name
  | f + 1, vis, name =>
    if vis.contains name then false
    else
      match lookupTypeEnv env name with
      | some t' => containsHandleStep (containsHandleRef env f) t' (name :: vis)
      | none => true

/-- Whether `ty` declares any `.handle` field or `isResource = true` struct/table/union under `env`
    (cycles add no spurious handles; unresolved `.ref`s fail closed with `true`). -/
def FidlType.containsHandle (ty : FidlType) (env : FidlTypeEnv) : Bool :=
  containsHandleStep (containsHandleRef env (env.length + 1)) ty []

/-- Whether a `FidlType` declaration is valid with the given `isResource` flag under `env`:
    value types (`isResource = false`) must not declare `.handle` fields or embed
    `isResource = true` structs/tables/unions. -/
def FidlType.isResourceValid (ty : FidlType) (isResource : Bool) (env : FidlTypeEnv) : Bool :=
  isResource || !ty.containsHandle env

/-- Decode a FIDL value enforcing RFC-0120 value/resource rules (`isResource : Bool`) under `env`:
    non-resource types (`isResource = false`) reject schemas containing handle/resource fields
    and unexpected trailing handles, while permitting unknown flexible table/union envelopes
    carrying handles to be skipped with their handles consumed and closed per GIDL. -/
def decodeValueWithResource (env : FidlTypeEnv) (ty : FidlType) (isResource : Bool)
    (bytes : List Byte) (handles : List FidlHandle) :
    Except EvalError FidlValue :=
  if !isResource && ty.containsHandle env then
    .error (.schema .handleInValueType)
  else
    boundedDecodeValue (refUnfoldFuel env) env isResource ty bytes handles

/-! ### Transactional Message Framing -/

/-- Decoded FIDL v2 transactional message (16-byte header + optional body). -/
structure TransactionalMsg where
  txid : BitVec 32
  ordinal : BitVec 64
  payload : Option FidlValue

/-- Fuel-parameterized FIDL v2 transactional message decoder. -/
def boundedDecodeTransactionalMsg (fuel : Nat) (env : FidlTypeEnv) (method : FidlMethod)
    (dir : MsgDirection) (bytes : List Byte) (handles : List FidlHandle) :
    Except EvalError TransactionalMsg :=
  match method.kind.directionSpec dir with
  | none => .error (.schema .invalidDirection)
  | some (isTwoWay, payloadTy) =>
    if bytes.length < 16 then
      .error (.schema (.wire .tooFewBytes))
    else
      match decodeHeaderBytes (bytes.take 16) with
      | .error e => .error (.schema (.wire e))
      | .ok hdr =>
        match validateHeaderV2 hdr with
        | .error e => .error (.schema (.wire e))
        | .ok () =>
          -- Per RFC-0138 (lines 512-515), receivers MUST NOT verify dynamic_flags strictness
          -- on known ordinals (easing strict<->flexible migration).
          if isTwoWay && hdr.txid == 0#32 then
            .error (.schema (.wire .invalidTxid))
          else if !isTwoWay && hdr.txid != 0#32 then
            .error (.schema (.wire .invalidTxid))
          else if hdr.ordinal != method.ordinal then
            .error (.schema (.wire .invalidOrdinal))
          else
            let bodyBytes := bytes.drop 16
            match payloadTy with
            | none =>
              if !bodyBytes.isEmpty then
                .error (.schema (.wire .tooManyBytes))
              else if !handles.isEmpty then
                .error (.schema (.wire .unexpectedHandles))
              else
                .ok { txid := hdr.txid, ordinal := hdr.ordinal, payload := none }
            | some ty =>
              match boundedDecodeValue fuel env true ty bodyBytes handles with
              | .error e => .error e
              | .ok val =>
                .ok { txid := hdr.txid, ordinal := hdr.ordinal, payload := some val }

/-- Decode a FIDL v2 transactional message (16-byte `Wire.Header` + optional body) under `env`. -/
def decodeTransactionalMsg (env : FidlTypeEnv) (method : FidlMethod) (dir : MsgDirection)
    (bytes : List Byte) (handles : List FidlHandle) :
    Except EvalError TransactionalMsg :=
  boundedDecodeTransactionalMsg (refUnfoldFuel env) env method dir bytes handles

end

end Sdk.Vx.Tcb.Fidl.Schema
