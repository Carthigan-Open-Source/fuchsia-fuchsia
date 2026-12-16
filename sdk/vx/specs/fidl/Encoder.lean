/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/
import sdk.vx.tcb.fidl.Wire
import sdk.vx.tcb.fidl.Schema
import sdk.vx.tcb.fidl.Persist

/-!
# Reference FIDL v2 & RFC-0120 Persistence Encoder (`role = "spec"`)

Tactic-free reference encoder for FIDL v2 payloads (`encodeValue`,
`encodeValueWithResource`, `encodeValueDispositions`), transactional messages
(`encodeTransactionalMsg`), and RFC-0120 persisted values (`encodeWireMetadata`,
`encodePersistedValue`, `encodePersisted`).

Kept in `role = "spec"` (outside the `role = "trusted"` FIDL TCB, where wire
validity is defined by `Schema.decodeValue` / `Schema.decodeTransactionalMsg` /
`Persist.decodePersisted`) and verified against the TCB decoder by round-trip
soundness theorems in `//sdk/vx/tests/fidl:fidl_specs_test` and the 1,100-vector
upstream GIDL conformance suite.
-/

namespace Sdk.Vx.Specs.Fidl

open Sdk.Vx.Tcb.Fidl.Wire
open Sdk.Vx.Tcb.Fidl.Schema
open Sdk.Vx.Tcb.Fidl.Persist

/-! ## 1. Handle Validation, Dispositions & Unknown-Envelope Encoding -/

/-- Validate and attenuate a handle against `spec` per RFC-0028. -/
def validateAndAttenuateHandle (spec : FidlHandleSpec) (h : FidlHandle) :
    Except SchemaError FidlHandle :=
  match checkHandleSpec spec h with
  | .error e => .error e
  | .ok () => .ok (updateHandleRights spec h)

/-- RFC-0028 encode-time handle disposition (`zx_handle_disposition_t`): preserves the raw
    handle value and emits the schema-declared `(spec.objType, spec.rights)` metadata
    (the Zircon kernel enforces type/rights matching and attenuation in `zx_channel_write_etc`). -/
def handleDisposition (spec : FidlHandleSpec) (h : FidlHandle) : FidlHandle :=
  { handle := h.handle, objType := spec.objType, rights := spec.rights }

/-- Highest ordinal in a sorted list of table entries (`0` if empty). -/
def lastTableOrdinal : List (Nat × FidlTableEntryValue) → Nat
  | [] => 0
  | [(ord, _)] => ord
  | _ :: rest => lastTableOrdinal rest

/-- Encode a raw unknown envelope into an 8-byte FIDL v2 envelope header,
    out-of-line bytes, and transferred handles. -/
def encodeUnknownEnvelope :
    FidlUnknownEnvelope → Except SchemaError (List Byte × List Byte × List FidlHandle)
  | .inline data hs =>
    if hs.length > 1 then
      .error .invalidEnvelopeNumHandles
    else
      let envBytes :=
        encodeU32LE data ++
        encodeU16LE (BitVec.ofNat 16 hs.length) ++
        encodeU16LE envelopeFlagInline
      .ok (envBytes, [], hs)
  | .outOfLine bytes hs =>
    if bytes.length == 0 || bytes.length % 8 != 0 || bytes.length > maxEnvelopeBytes then
      .error .invalidEnvelopeNumBytes
    else if hs.length > maxEnvelopeHandles || hs.length * 4 > bytes.length then
      .error .invalidEnvelopeNumHandles
    else
      let envBytes :=
        encodeU32LE (BitVec.ofNat 32 bytes.length) ++
        encodeU16LE (BitVec.ofNat 16 hs.length) ++
        encodeU16LE envelopeFlagOutOfLine
      .ok (envBytes, bytes, hs)

/-! ## 2. Generic FIDL v2 Wire Encoder -/

/-- Type of an inline value encoder callback. -/
abbrev InlineEncoder :=
  FidlType → FidlValue → Except EvalError (List Byte × List Byte × List FidlHandle)

/-- Encode a sequence of homogeneous elements (for vectors and fixed arrays). -/
def encodeSeqElems (enc : InlineEncoder) (elemTy : FidlType) :
    List FidlValue → Except EvalError (List Byte × List Byte × List FidlHandle)
  | [] => .ok ([], [], [])
  | x :: xs =>
    match enc elemTy x with
    | .error e => .error e
    | .ok (inl, ool, hs) =>
      match encodeSeqElems enc elemTy xs with
      | .error e => .error e
      | .ok (inls, ools, hss) => .ok (inl ++ inls, ool ++ ools, hs ++ hss)

/-- Encode a known typed value into a FIDL v2 8-byte envelope (inline if `inlineSize ≤ 4`,
    out-of-line if `inlineSize > 4`). -/
def encodeEnvelopeWith (enc : InlineEncoder) (ty : FidlType) (v : FidlValue) :
    Except EvalError (List Byte × List Byte × List FidlHandle) :=
  match enc ty v with
  | .error e => .error e
  | .ok (inl, ool, hs) =>
    if hs.length > maxEnvelopeHandles then
      .error (.schema .invalidEnvelopeNumHandles)
    else if ty.inlineSize ≤ 4 then
      if !ool.isEmpty || inl.length > 4 then
        .error (.schema .invalidEnvelopeFlags)
      else if hs.length > 1 then
        .error (.schema .invalidEnvelopeNumHandles)
      else
        let envBytes :=
          inl ++ zeroBytes (4 - inl.length) ++
          encodeU16LE (BitVec.ofNat 16 hs.length) ++
          encodeU16LE envelopeFlagInline
        .ok (envBytes, [], hs)
    else
      let fullOol := inl ++ zeroBytes (padLen8 inl.length) ++ ool
      if fullOol.length == 0 || fullOol.length % 8 != 0 || fullOol.length > maxEnvelopeBytes then
        .error (.schema .invalidEnvelopeNumBytes)
      else if hs.length * 4 > fullOol.length then
        .error (.schema .invalidEnvelopeNumHandles)
      else
        let envBytes :=
          encodeU32LE (BitVec.ofNat 32 fullOol.length) ++
          encodeU16LE (BitVec.ofNat 16 hs.length) ++
          encodeU16LE envelopeFlagOutOfLine
        .ok (envBytes, fullOol, hs)

/-- Encode a primitive scalar `FidlValue` matching `FidlPrimType`. -/
def encodePrim : FidlPrimType → FidlValue →
    Except SchemaError (List Byte × List Byte × List FidlHandle)
  | .bool, .bool b => .ok ([if b then 0x01#8 else 0x00#8], [], [])
  | .int8, .int8 x => .ok ([x], [], [])
  | .uint8, .uint8 x => .ok ([x], [], [])
  | .int16, .int16 x => .ok (encodeU16LE x, [], [])
  | .uint16, .uint16 x => .ok (encodeU16LE x, [], [])
  | .int32, .int32 x => .ok (encodeU32LE x, [], [])
  | .uint32, .uint32 x => .ok (encodeU32LE x, [], [])
  | .int64, .int64 x => .ok (encodeU64LE x, [], [])
  | .uint64, .uint64 x => .ok (encodeU64LE x, [], [])
  | .float32, .float32 x => .ok (encodeU32LE x, [], [])
  | .float64, .float64 x => .ok (encodeU64LE x, [], [])
  | _, _ => .error .typeMismatch

/-- Encode sorted table entries via a pre-resolved per-ordinal slot encoder callback `encKnown`,
    enforcing RFC-0057/RFC-0120 `allowUnknownHandles` on unknown flexible envelopes. -/
def encodeTableSlotsWith
    (encKnown : Nat → Option (FidlValue → Except EvalError (List Byte × List Byte × List FidlHandle)))
    (allowUnknownHandles : Bool) (slotDepth curOrd : Nat) :
    List (Nat × FidlTableEntryValue) →
    Except EvalError (List Byte × List Byte × List FidlHandle)
  | [] => .ok ([], [], [])
  | (ord, ev) :: rest =>
    if ord < curOrd then
      .error (.schema .invalidTableOrder)
    else if slotDepth ≥ maxOolDepth then
      .error (.schema .depthExceeded)
    else
      let gap := zeroBytes ((ord - curOrd) * 8)
      let encodedEntry : Except EvalError (List Byte × List Byte × List FidlHandle) :=
        match ev with
        | .known val =>
          match encKnown ord with
          | none => .error (.schema .unknownTableOrdinal)
          | some encSlot => encSlot val
        | .unknown unk =>
          match encKnown ord with
          | some _ => .error (.schema .knownTableOrdinalAsUnknown)
          | none =>
            if !allowUnknownHandles && unk.hasHandles then
              .error (.schema .handleInValueType)
            else
              liftSchemaExcept (encodeUnknownEnvelope unk)
      match encodedEntry with
      | .error e => .error e
      | .ok (envBytes, envOol, envHs) =>
        match encodeTableSlotsWith encKnown allowUnknownHandles slotDepth (ord + 1) rest with
        | .error e => .error e
        | .ok (restEnvBytes, restOol, restHs) =>
          .ok (gap ++ envBytes ++ restEnvBytes, envOol ++ restOol, envHs ++ restHs)

/-- Structurally encode any `FidlType` AST node without consuming interpreter `fuel`,
    enforcing per-node `isResource` (`allowHandles`), tracking `inlineVis` across inline
    `.ref` steps (resetting `inlineVis` to `[]` whenever an out-of-line boundary increments
    `oolDepth`), and delegating `.ref` nodes to `onRef`. -/
def encodeInlineStep
    (encHandle : FidlHandleSpec → FidlHandle → Except SchemaError FidlHandle)
    (onRef : Bool → Nat → List String → String → Nat → FidlValue →
      Except EvalError (List Byte × List Byte × List FidlHandle)) :
    FidlType → Bool → Nat → List String → FidlValue →
    Except EvalError (List Byte × List Byte × List FidlHandle)
  | .prim p, _, _, _, v => liftSchemaExcept (encodePrim p v)
  | .handle spec, allowHandles, _, _, .null =>
    if !allowHandles then
      .error (.schema .handleInValueType)
    else if !spec.nullable then
      .error (.schema (.wire .nonNullableWithNullValue))
    else
      .ok (encodeU32LE handleAbsent, [], [])
  | .handle spec, allowHandles, _, _, .handle h =>
    if !allowHandles then
      .error (.schema .handleInValueType)
    else
      match encHandle spec h with
      | .error e => .error (.schema e)
      | .ok h' => .ok (encodeU32LE handlePresent, [], [h'])
  | .string _ nullable, _, _, _, .null =>
    if !nullable then
      .error (.schema (.wire .nonNullableWithNullValue))
    else
      .ok (encodeU64LE 0#64 ++ encodeU64LE presenceAbsent, [], [])
  | .string maxLen _, _, oolDepth, _, .string bs =>
    if bs.length > maxVectorCount then
      .error (.schema (.wire .countExceeds32BitLimit))
    else if exceedsMaxLen bs.length maxLen then
      .error (.schema (.wire .stringTooLong))
    else if !isValidUtf8 bs then
      .error (.schema (.wire .invalidUtf8))
    else if !bs.isEmpty && oolDepth ≥ maxOolDepth then
      .error (.schema .depthExceeded)
    else
      let inl := encodeU64LE (BitVec.ofNat 64 bs.length) ++ encodeU64LE presencePresent
      let ool := bs ++ zeroBytes (padLen8 bs.length)
      .ok (inl, ool, [])
  | .vector _ _ nullable, _, _, _, .null =>
    if !nullable then
      .error (.schema (.wire .nonNullableWithNullValue))
    else
      .ok (encodeU64LE 0#64 ++ encodeU64LE presenceAbsent, [], [])
  | .vector elemTy maxLen _, allowHandles, oolDepth, _, .vector xs =>
    if xs.length > maxVectorCount then
      .error (.schema (.wire .countExceeds32BitLimit))
    else if exceedsMaxLen xs.length maxLen then
      .error (.schema .vectorTooLong)
    else if xs.isEmpty then
      .ok (encodeU64LE 0#64 ++ encodeU64LE presencePresent, [], [])
    else if oolDepth ≥ maxOolDepth then
      .error (.schema .depthExceeded)
    else
      match encodeSeqElems (fun _ => encodeInlineStep encHandle onRef elemTy allowHandles (oolDepth + 1) []) elemTy xs with
      | .error e => .error e
      | .ok (bodyInl, elemsOol, elemsHs) =>
        let inl := encodeU64LE (BitVec.ofNat 64 xs.length) ++ encodeU64LE presencePresent
        let ool := bodyInl ++ zeroBytes (padLen8 bodyInl.length) ++ elemsOol
        .ok (inl, ool, elemsHs)
  | .array elemTy count, allowHandles, oolDepth, inlineVis, .array xs =>
    if xs.length != count then
      .error (.schema .arrayLengthMismatch)
    else
      encodeSeqElems (fun _ => encodeInlineStep encHandle onRef elemTy allowHandles oolDepth inlineVis) elemTy xs
  | .struct inlineSize fields isRes, allowHandles, oolDepth, inlineVis, .struct vals =>
    if !allowHandles && isRes then
      .error (.schema .handleInValueType)
    else
      goStruct inlineSize 0 fields (allowHandles && isRes) oolDepth inlineVis vals
  | .table _ isRes, allowHandles, _, _, .table [] =>
    if !allowHandles && isRes then
      .error (.schema .handleInValueType)
    else
      .ok (encodeU64LE 0#64 ++ encodeU64LE presencePresent, [], [])
  | .table fields isRes, allowHandles, oolDepth, _, .table entries =>
    if !allowHandles && isRes then
      .error (.schema .handleInValueType)
    else
      let childAllow := allowHandles && isRes
      let maxOrd := lastTableOrdinal entries
      if maxOrd > maxVectorCount then
        .error (.schema (.wire .countExceeds32BitLimit))
      else if oolDepth ≥ maxOolDepth then
        .error (.schema .depthExceeded)
      else
        match encodeTableSlotsWith (goTableField fields childAllow (oolDepth + 2)) childAllow (oolDepth + 1) 1 entries with
        | .error e => .error e
        | .ok (envBytes, entriesOol, entriesHs) =>
          let inl := encodeU64LE (BitVec.ofNat 64 maxOrd) ++ encodeU64LE presencePresent
          .ok (inl, envBytes ++ entriesOol, entriesHs)
  | .union _ _ nullable isRes, allowHandles, _, _, .null =>
    if !allowHandles && isRes then
      .error (.schema .handleInValueType)
    else if !nullable then
      .error (.schema (.wire .nonNullableWithNullValue))
    else
      .ok (zeroBytes 16, [], [])
  | .union variants _ _ isRes, allowHandles, oolDepth, _, .union ord val =>
    if !allowHandles && isRes then
      .error (.schema .handleInValueType)
    else if ord == 0#64 then
      .error (.schema .invalidUnionOrdinal)
    else if oolDepth ≥ maxOolDepth then
      .error (.schema .depthExceeded)
    else
      let childAllow := allowHandles && isRes
      match goUnionVariant variants childAllow (oolDepth + 1) ord with
      | none => .error (.schema .unknownStrictUnionOrdinal)
      | some encVariant =>
        match encVariant val with
        | .error e => .error e
        | .ok (envBytes, envOol, envHs) =>
          .ok (encodeU64LE ord ++ envBytes, envOol, envHs)
  | .union variants flexible _ isRes, allowHandles, oolDepth, _, .unionUnknown ord unk =>
    if !allowHandles && isRes then
      .error (.schema .handleInValueType)
    else if !flexible then
      .error (.schema .unknownStrictUnionOrdinal)
    else if ord == 0#64 then
      .error (.schema .invalidUnionOrdinal)
    else if oolDepth ≥ maxOolDepth then
      .error (.schema .depthExceeded)
    else
      let childAllow := allowHandles && isRes
      match findUnionVariant variants ord with
      | some _ => .error (.schema .knownUnionOrdinalAsUnknown)
      | none =>
        if !childAllow && unk.hasHandles then
          .error (.schema .handleInValueType)
        else
          match encodeUnknownEnvelope unk with
          | .error e => .error (.schema e)
          | .ok (envBytes, envOol, envHs) =>
            .ok (encodeU64LE ord ++ envBytes, envOol, envHs)
  | .strictEnum p members, _, _, _, v =>
    if strictEnumOk members v then liftSchemaExcept (encodePrim p v)
    else .error (.schema .invalidStrictEnum)
  | .strictBits p mask, _, _, _, v =>
    if strictBitsOk mask v then liftSchemaExcept (encodePrim p v)
    else .error (.schema .invalidStrictBits)
  | .box _, _, _, _, .null =>
    .ok (encodeU64LE presenceAbsent, [], [])
  | .box inner, allowHandles, oolDepth, _, .box val =>
    if oolDepth ≥ maxOolDepth then
      .error (.schema .depthExceeded)
    else
      match encodeInlineStep encHandle onRef inner allowHandles (oolDepth + 1) [] val with
      | .error e => .error e
      | .ok (innerInl, innerOol, innerHs) =>
        let ool := innerInl ++ zeroBytes (padLen8 innerInl.length) ++ innerOol
        .ok (encodeU64LE presencePresent, ool, innerHs)
  | .ref name sz _, allowHandles, oolDepth, inlineVis, v =>
    onRef allowHandles oolDepth inlineVis name sz v
  | _, _, _, _, _ => .error (.schema .typeMismatch)
where
  goStruct (inlineSize pos : Nat) :
      List FidlField → Bool → Nat → List String → List FidlValue →
      Except EvalError (List Byte × List Byte × List FidlHandle)
    | [], _, _, _, [] =>
      if pos ≤ inlineSize then
        .ok (zeroBytes (inlineSize - pos), [], [])
      else
        .error (.schema .invalidStructLayout)
    | ⟨_, fTy, fOff⟩ :: fs, allowHandles, oolDepth, inlineVis, v :: vs =>
      let fSize := fTy.inlineSize
      if pos ≤ fOff && fOff + fSize ≤ inlineSize then
        let gap := zeroBytes (fOff - pos)
        match encodeInlineStep encHandle onRef fTy allowHandles oolDepth inlineVis v with
        | .error e => .error e
        | .ok (fInl, fOol, fHs) =>
          match goStruct inlineSize (fOff + fSize) fs allowHandles oolDepth inlineVis vs with
          | .error e => .error e
          | .ok (restInl, restOol, restHs) =>
            .ok (gap ++ fInl ++ restInl, fOol ++ restOol, fHs ++ restHs)
      else
        .error (.schema .invalidStructLayout)
    | _, _, _, _, _ => .error (.schema .typeMismatch)
  goTableField :
      List FidlTableField → Bool → Nat → Nat →
      Option (FidlValue → Except EvalError (List Byte × List Byte × List FidlHandle))
    | [], _, _, _ => none
    | ⟨fOrd, _, fTy⟩ :: fs, allowHandles, innerDepth, ord =>
      if fOrd == ord then
        some (encodeEnvelopeWith (fun _ => encodeInlineStep encHandle onRef fTy allowHandles innerDepth []) fTy)
      else
        goTableField fs allowHandles innerDepth ord
  goUnionVariant :
      List FidlUnionVariant → Bool → Nat → BitVec 64 →
      Option (FidlValue → Except EvalError (List Byte × List Byte × List FidlHandle))
    | [], _, _, _ => none
    | ⟨vOrd, _, vTy⟩ :: vs, allowHandles, innerDepth, ord =>
      if vOrd == ord then
        some (encodeEnvelopeWith (fun _ => encodeInlineStep encHandle onRef vTy allowHandles innerDepth []) vTy)
      else
        goUnionVariant vs allowHandles innerDepth ord
termination_by structural ty => ty

/-- Resolve and encode a `.ref` node in `env`, rejecting zero-OOL inline cycles
    (`name ∈ inlineVis` -> `.cyclicInlineType`), consuming 1 unit of `fuel` per `.ref`
    unfolding, and returning `.error .outOfFuel` if `fuel = 0`. -/
def encodeRefAtDepthWith (env : FidlTypeEnv)
    (encHandle : FidlHandleSpec → FidlHandle → Except SchemaError FidlHandle) :
    Nat → Bool → Nat → List String → String → Nat → FidlValue →
    Except EvalError (List Byte × List Byte × List FidlHandle)
  | 0, _, _, _, _, _, _ => .error .outOfFuel
  | fuel' + 1, allowHandles, oolDepth, inlineVis, name, sz, v =>
    if inlineVis.contains name then
      .error (.schema .cyclicInlineType)
    else
      match lookupTypeEnv env name with
      | none => .error (.schema .unknownTypeRef)
      | some t' =>
        if t'.inlineSize != sz then .error (.schema .invalidStructLayout)
        else encodeInlineStep encHandle (encodeRefAtDepthWith env encHandle fuel') t'
          allowHandles oolDepth (name :: inlineVis) v

/-- Fuel-parameterized inline encoder tracking explicit FIDL v2 out-of-line recursion depth
    (`oolDepth ≤ maxOolDepth = 32`), enforcing value/resource handle confinement (`allowHandles`),
    and delegating present handles to `encHandle`. Spends `fuel` exclusively on `.ref` unfoldings. -/
def boundedEncodeInlineAtDepthWith
    (encHandle : FidlHandleSpec → FidlHandle → Except SchemaError FidlHandle)
    (fuel : Nat) (env : FidlTypeEnv) (allowHandles : Bool) (oolDepth : Nat)
    (ty : FidlType) (v : FidlValue) :
    Except EvalError (List Byte × List Byte × List FidlHandle) :=
  encodeInlineStep encHandle (encodeRefAtDepthWith env encHandle fuel) ty allowHandles oolDepth [] v

/-- Fuel-parameterized inline encoder validating and attenuating handles per RFC-0028. -/
def boundedEncodeInlineAtDepth (fuel : Nat) (env : FidlTypeEnv) (allowHandles : Bool)
    (oolDepth : Nat) (ty : FidlType) (v : FidlValue) :
    Except EvalError (List Byte × List Byte × List FidlHandle) :=
  boundedEncodeInlineAtDepthWith validateAndAttenuateHandle fuel env allowHandles oolDepth ty v

/-- Fuel-parameterized top-level value encoder (`oolDepth = 0`). -/
def boundedEncodeValue (fuel : Nat) (env : FidlTypeEnv) (allowHandles : Bool)
    (ty : FidlType) (v : FidlValue) :
    Except EvalError (List Byte × List FidlHandle) :=
  match boundedEncodeInlineAtDepth fuel env allowHandles 0 ty v with
  | .error e => .error e
  | .ok (inl, ool, hs) =>
    .ok (inl ++ zeroBytes (padLen8 inl.length) ++ ool, hs)

/-- Encode a `FidlValue` of type `ty` under `env` starting at top-level OOL depth `0`. -/
def encodeInline (env : FidlTypeEnv) (ty : FidlType) (v : FidlValue) :
    Except EvalError (List Byte × List Byte × List FidlHandle) :=
  boundedEncodeInlineAtDepth (refUnfoldFuel env) env true 0 ty v

/-- Encode a top-level FIDL v2 message payload under `env` (primary object padded to 8-byte
    alignment followed by depth-first out-of-line objects and validated/attenuated handles). -/
def encodeValue (env : FidlTypeEnv) (ty : FidlType) (v : FidlValue) :
    Except EvalError (List Byte × List FidlHandle) :=
  boundedEncodeValue (refUnfoldFuel env) env true ty v

/-- Encode a top-level FIDL v2 message payload under `env` emitting RFC-0028 schema handle
    dispositions (`{ handle := h.handle, objType := spec.objType, rights := spec.rights }`,
    as passed to `zx_channel_write_etc`, independent of the input handle's kernel type/rights). -/
def encodeValueDispositions (env : FidlTypeEnv) (ty : FidlType) (v : FidlValue) :
    Except EvalError (List Byte × List FidlHandle) :=
  match boundedEncodeInlineAtDepthWith (fun spec h => .ok (handleDisposition spec h))
      (refUnfoldFuel env) env true 0 ty v with
  | .error e => .error e
  | .ok (inl, ool, hs) =>
    .ok (inl ++ zeroBytes (padLen8 inl.length) ++ ool, hs)

/-- Encode a FIDL value enforcing RFC-0120 value/resource rules (`isResource : Bool`) under `env`:
    non-resource types (`isResource = false`) reject schemas containing handle/resource fields
    and reject any encoded handles. -/
def encodeValueWithResource (env : FidlTypeEnv) (ty : FidlType) (isResource : Bool)
    (v : FidlValue) : Except EvalError (List Byte × List FidlHandle) :=
  if !isResource && ty.containsHandle env then
    .error (.schema .handleInValueType)
  else
    match boundedEncodeInlineAtDepth (refUnfoldFuel env) env isResource 0 ty v with
    | .error e => .error e
    | .ok (inl, ool, hs) =>
      if !isResource && !hs.isEmpty then .error (.schema .handleInValueType)
      else .ok (inl ++ zeroBytes (padLen8 inl.length) ++ ool, hs)

/-! ## 3. Transactional & RFC-0120 Persisted Encoding -/

/-- Fuel-parameterized FIDL v2 transactional message encoder. -/
def boundedEncodeTransactionalMsg (fuel : Nat) (env : FidlTypeEnv) (method : FidlMethod)
    (dir : MsgDirection) (txid : BitVec 32) (payload : Option FidlValue) :
    Except EvalError (List Byte × List FidlHandle) :=
  if method.ordinal == 0#64 then
    .error (.schema (.wire .invalidOrdinal))
  else
    match method.kind.directionSpec dir with
    | none => .error (.schema .invalidDirection)
    | some (isTwoWay, payloadTy) =>
      if isTwoWay && txid == 0#32 then
        .error (.schema (.wire .invalidTxid))
      else if !isTwoWay && txid != 0#32 then
        .error (.schema (.wire .invalidTxid))
      else
        let dynFlags := if method.strict then dynamicFlagsStrict else dynamicFlagsFlexible
        let hdr : Header := {
          txid := txid
          dynamicFlags := dynFlags
          ordinal := method.ordinal
        }
        match payloadTy, payload with
        | none, none => .ok (encodeHeader hdr, [])
        | some ty, some val =>
          match boundedEncodeValue fuel env true ty val with
          | .error e => .error e
          | .ok (bodyBytes, hs) => .ok (encodeHeader hdr ++ bodyBytes, hs)
        | _, _ => .error (.schema .typeMismatch)

/-- Encode a FIDL v2 transactional message (16-byte `Wire.Header` + optional body) under `env`. -/
def encodeTransactionalMsg (env : FidlTypeEnv) (method : FidlMethod) (dir : MsgDirection)
    (txid : BitVec 32) (payload : Option FidlValue) :
    Except EvalError (List Byte × List FidlHandle) :=
  boundedEncodeTransactionalMsg (refUnfoldFuel env) env method dir txid payload

/-- Encode an 8-byte RFC-0120 `WireMetadata` header in wire byte order. -/
def encodeWireMetadata (m : WireMetadata) : List Byte :=
  [ m.disambiguator
  , m.magicNumber
  , m.atRestFlags0
  , m.atRestFlags1
  , m.reserved0
  , m.reserved1
  , m.reserved2
  , m.reserved3
  ]

/-- Canonical 8-byte FIDL v2 `WireMetadata` wire bytes:
    `[0x00, 0x01, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00]`. -/
def wireMetadataV2Bytes : List Byte :=
  encodeWireMetadata wireMetadataV2

/-- Strict RFC-0120 persisted encoder enforcing non-resource (`isResource = false`,
    `!ty.containsHandle env`, including `resource struct` declarations with zero handle fields)
    top-level struct/table/union validation (`isPersistableTopLevel`). -/
def encodePersistedValue (env : FidlTypeEnv) (ty : FidlType) (isResource : Bool)
    (v : FidlValue) : Except EvalError (List Byte) :=
  if isResource || ty.containsHandle env then
    .error (.schema .resourceTypeNotPersistable)
  else if !isTopLevelCompound ty || !isPersistableTopLevel ty then
    .error (.schema .typeMismatch)
  else
    match encodeValueWithResource env ty false v with
    | .error e => .error e
    | .ok (bodyBytes, _) =>
      .ok (encodeWireMetadata wireMetadataV2 ++ bodyBytes)

/-- Encode a non-resource top-level FIDL struct/table/union value in RFC-0120 persisted format
    (8-byte FIDL v2 `WireMetadata` header + payload), delegating to `encodePersistedValue`. -/
def encodePersisted (env : FidlTypeEnv) (ty : FidlType) (v : FidlValue) :
    Except EvalError (List Byte) :=
  encodePersistedValue env ty false v

end Sdk.Vx.Specs.Fidl
