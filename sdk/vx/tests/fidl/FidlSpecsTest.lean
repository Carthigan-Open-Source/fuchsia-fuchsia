/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
Kernel-checked conformance, TCB-equivalence, encoder-decoder round-trip, and
contract non-vacuity tests (`role = "test"`) for
`//sdk/vx/specs/fidl:{wire_predicates,encoder,validator_contract,persist_spec}`.
-/
import sdk.vx.tcb.zircon.types.Types
import sdk.vx.tcb.fidl.Wire
import sdk.vx.tcb.fidl.Schema
import sdk.vx.tcb.fidl.Persist
import sdk.vx.specs.fidl.WirePredicates
import sdk.vx.specs.fidl.Encoder
import sdk.vx.specs.fidl.ValidatorContract
import sdk.vx.specs.fidl.PersistSpec

namespace Sdk.Vx.Specs.Fidl.Tests

open Sdk.Vx.Tcb.Zircon.Types
open Sdk.Vx.Tcb.Fidl.Wire
open Sdk.Vx.Tcb.Fidl.Schema
open Sdk.Vx.Tcb.Fidl.Persist
open Sdk.Vx.Specs.Fidl

private def bytesOf (xs : List Nat) : List Byte :=
  xs.map (BitVec.ofNat 8)

/-! ## 1. `WirePredicates` Structural & TCB-Equivalence Theorems -/

theorem wire_predicates_structural_conformance :
    isTrivialType (.prim .uint32) = true ∧
    isTrivialType (.prim .bool) = false ∧
    isTrivialType (.struct 8 [
      { name := "a", ty := .prim .uint32, offset := 0 },
      { name := "b", ty := .prim .int32, offset := 4 }
    ] false) = true ∧
    -- Resource structs are never classified as raw-byte trivial
    isTrivialType (.struct 8 [
      { name := "a", ty := .prim .uint32, offset := 0 },
      { name := "b", ty := .prim .int32, offset := 4 }
    ] true) = false ∧
    isTrivialType (.struct 8 [
      { name := "a", ty := .prim .uint8, offset := 0 },
      { name := "b", ty := .prim .uint32, offset := 4 }
    ] false) = false ∧
    rawScalarAt 16 [0x34#8, 0x12#8] 0 = 0x1234 ∧
    rawScalarAt 32 [0x78#8, 0x56#8, 0x34#8, 0x12#8] 0 = 0x12345678 := by
  decide

/-- `handleRightsOk` is definitionally equivalent to `Schema.checkHandleSpec` on every
    runtime handle `h` and `FidlHandleSpec` `spec`. -/
theorem handleRightsOk_eq_checkHandleSpec (spec : FidlHandleSpec) (h : FidlHandle) :
    handleRightsOk h.objType h.rights spec.objType spec.rights =
      (checkHandleSpec spec h).isOk := by
  unfold handleRightsOk checkHandleSpec
  rfl

/-- `fidlHeaderV2Valid` and `headerCheckOk` agree on RFC-0138 `dynamic_flags` (`0x00` and `0x80`
    both accepted on known ordinals) and tie directly to `Wire.decodeHeaderBytes` +
    `Wire.validateHeaderV2`. -/
theorem headerCheckOk_and_fidlHeaderV2Valid_agree_with_tcb :
    let strictHdrBytes := encodeHeader {
      txid := 1#32, dynamicFlags := dynamicFlagsStrict, ordinal := 0x42#64
    }
    let flexHdrBytes := encodeHeader {
      txid := 1#32, dynamicFlags := dynamicFlagsFlexible, ordinal := 0x42#64
    }
    let oneWayFlexBytes := encodeHeader {
      txid := 0#32, dynamicFlags := dynamicFlagsFlexible, ordinal := 0x42#64
    }
    let zeroOrdBytes := encodeHeader {
      txid := 1#32, dynamicFlags := dynamicFlagsStrict, ordinal := 0#64
    }
    let word0Strict := readU64LE strictHdrBytes 0
    let word0Flex := readU64LE flexHdrBytes 0
    -- Both `fidlHeaderV2Valid` and `headerCheckOk` accept flags `0x00` AND `0x80` per RFC-0138!
    fidlHeaderV2Valid word0Strict 0x42#64 16#32 0x42#64 = true ∧
    fidlHeaderV2Valid word0Flex 0x42#64 16#32 0x42#64 = true ∧
    fidlHeaderV2Valid word0Strict 0#64 16#32 0#64 = false ∧
    headerCheckOk strictHdrBytes true dynamicFlagsStrict 0x42#64 0 = true ∧
    headerCheckOk flexHdrBytes true dynamicFlagsStrict 0x42#64 0 = true ∧
    headerCheckOk oneWayFlexBytes false dynamicFlagsStrict 0x42#64 0 = true ∧
    headerCheckOk zeroOrdBytes true dynamicFlagsStrict 0#64 0 = false ∧
    headerCheckOk oneWayFlexBytes true dynamicFlagsStrict 0x42#64 0 = false ∧
    headerCheckOk strictHdrBytes true dynamicFlagsStrict 0x42#64 8 = false ∧
    headerCheckOk (strictHdrBytes.take 15) true dynamicFlagsStrict 0x42#64 0 = false := by
  decide

/-- Universal theorem: `headerCheckOk` returns `true` iff the leading 16 bytes decode to a
    `Wire.Header` satisfying `Wire.validateHeaderV2` with matching `txid` polarity,
    `expectedOrd`, and minimum body byte count. -/
theorem headerCheckOk_iff_tcb (bytes : List Byte) (twoWay : Bool) (dynFlags : Byte)
    (expectedOrd : BitVec 64) (minBody : Nat) :
    headerCheckOk bytes twoWay dynFlags expectedOrd minBody = true ↔
      ∃ hdr,
        decodeHeaderBytes (bytes.take 16) = .ok hdr ∧
        validateHeaderV2 hdr = .ok () ∧
        (if twoWay then hdr.txid ≠ 0#32 else hdr.txid = 0#32) ∧
        hdr.ordinal = expectedOrd ∧
        minBody ≤ bytes.length - 16 := by
  unfold headerCheckOk
  cases hDec : decodeHeaderBytes (bytes.take 16) with
  | error e =>
    simp
  | ok hdr =>
    dsimp only
    cases hVal : validateHeaderV2 hdr with
    | error e =>
      simp [hVal, Except.isOk, Except.toBool]
    | ok u =>
      cases u
      cases twoWay <;>
        simp [hVal, Except.isOk, Except.toBool, Bool.and_eq_true, beq_iff_eq, bne_iff_ne, and_assoc]

/-- Universal theorem: `fidlHeaderV2Valid` agrees with `Wire.decodeHeaderBytes` and
    `Wire.validateHeaderV2` for every `(word0, ordinal, nbytes, expectedOrdinal)` tuple. -/
theorem fidlHeaderV2Valid_iff_tcb (word0 ordinal : BitVec 64) (nbytes : BitVec 32)
    (expectedOrdinal : BitVec 64) :
    fidlHeaderV2Valid word0 ordinal nbytes expectedOrdinal = true ↔
      16 ≤ nbytes.toNat ∧
      ∃ hdr,
        decodeHeaderBytes (encodeU64LE word0 ++ encodeU64LE ordinal) = .ok hdr ∧
        validateHeaderV2 hdr = .ok () ∧
        hdr.txid ≠ 0#32 ∧
        hdr.ordinal = expectedOrdinal := by
  unfold fidlHeaderV2Valid
  have hTake : (encodeU64LE word0 ++ encodeU64LE ordinal).take 16 =
      encodeU64LE word0 ++ encodeU64LE ordinal := by
    have hLen : (encodeU64LE word0 ++ encodeU64LE ordinal).length = 16 := by
      simp [encodeU64LE, Arm64.leBytes64]
    exact List.take_of_length_le (by omega)
  rw [Bool.and_eq_true, decide_eq_true_eq, headerCheckOk_iff_tcb, hTake]
  simp

/-! ## 2. Depth-Aware `decodeInlineAt` and `decodeTableOneSlot` -/

def sampleHandleSpec : FidlHandleSpec :=
  { objType := ZX_OBJ_TYPE_CHANNEL, rights := ZX_RIGHT_SAME_RIGHTS, nullable := false }

def sampleHandleVal : FidlHandle :=
  { handle := 11#32, objType := ZX_OBJ_TYPE_CHANNEL, rights := 0x3#32 }

def sampleTableFields : List FidlTableField := [
  { ordinal := 1, name := "h", ty := .handle sampleHandleSpec },
  { ordinal := 2, name := "s", ty := .string (some 16) false }
]

theorem decodeInlineAt_and_decodeTableOneSlot_depth_conformance :
    let strBytes := encodeU64LE 2#64 ++ encodeU64LE presencePresent ++
      [0x68#8, 0x69#8, 0, 0, 0, 0, 0, 0]
    let inlineHandleEnv :=
      encodeU32LE handlePresent ++ encodeU16LE 1#16 ++ encodeU16LE envelopeFlagInline
    let strEnvHdr :=
      encodeU32LE 24#32 ++ encodeU16LE 0#16 ++ encodeU16LE envelopeFlagOutOfLine
    -- `decodeInlineAt` respects caller `oolDepth`: non-empty string at depth 31 succeeds, at 32 fails!
    decodeInlineAt [] 31 true (.string (some 16) false) strBytes [] 0 16 0 =
      .ok (.string [0x68#8, 0x69#8], [], []) ∧
    decodeInlineAt [] maxOolDepth true (.string (some 16) false) strBytes [] 0 16 0 =
      .error (.schema .depthExceeded) ∧
    -- `decodeTableOneSlot` conformance
    decodeTableOneSlot [] sampleTableFields 1 false [] [] [] 1 true =
      .error (.schema (.wire .tooFewBytes)) ∧
    decodeTableOneSlot [] sampleTableFields 1 false (zeroBytes 7) [] [] 1 true =
      .error (.schema (.wire .tooFewBytes)) ∧
    decodeTableOneSlot [] sampleTableFields 1 false (zeroBytes 8) [0xaa#8] [sampleHandleVal]
      maxOolDepth false = .ok ([0xaa#8], [sampleHandleVal]) ∧
    decodeTableOneSlot [] sampleTableFields 1 false inlineHandleEnv [] [sampleHandleVal] 1 true =
      .ok ([], []) ∧
    decodeTableOneSlot [] sampleTableFields 1 false inlineHandleEnv [] [sampleHandleVal] 1 false =
      .error (.schema .handleInValueType) ∧
    decodeTableOneSlot [] sampleTableFields 99 false inlineHandleEnv [] [sampleHandleVal] 1 false =
      .ok ([], []) ∧
    decodeTableOneSlot [] sampleTableFields 2 false strEnvHdr strBytes [] 30 true =
      .ok ([], []) ∧
    decodeTableOneSlot [] sampleTableFields 2 false strEnvHdr strBytes [] 31 true =
      .error (.schema .depthExceeded) :=
  ⟨rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩

theorem wire_shape_equiv_and_val_valid_refines_conformance :
    let valStruct := FidlType.struct 4 [{ name := "x", ty := .prim .uint32, offset := 0 }] false
    let resStruct := FidlType.struct 4 [{ name := "x", ty := .prim .uint32, offset := 0 }] true
    let valTbl1 := FidlType.table [{ ordinal := 1, name := "x", ty := .prim .uint32 }] false
    let valTbl2 := FidlType.table [{ ordinal := 1, name := "y", ty := .prim .int32 }] false
    let resTbl := FidlType.table [{ ordinal := 1, name := "y", ty := .prim .int32 }] true
    let valUni := FidlType.union [{ ordinal := 1#64, name := "a", ty := .prim .uint64 }] true false false
    let resUni := FidlType.union [{ ordinal := 1#64, name := "b", ty := .prim .int64 }] true false true
    let s4 := FidlType.struct 4 [{ name := "flag", ty := .prim .bool, offset := 0 }] false
    let s8a := FidlType.struct 8 [
      { name := "flag", ty := .prim .bool, offset := 0 },
      { name := "triv", ty := .prim .uint32, offset := 4 }
    ] false
    let s8b := FidlType.struct 8 [
      { name := "b", ty := .prim .bool, offset := 0 },
      { name := "lo", ty := .prim .uint16, offset := 4 },
      { name := "hi", ty := .prim .uint16, offset := 6 }
    ] false
    wireShapeEquiv valStruct resStruct = false ∧
    valValidRefines valStruct resStruct = false ∧
    wireShapeEquiv valTbl1 valTbl2 = true ∧
    wireShapeEquiv valTbl1 resTbl = false ∧
    wireShapeEquiv valUni resUni = false ∧
    wireShapeEquiv s8a s8b = false ∧
    valValidRefines s8a s8b = true ∧
    valValidRefines s4 s8a = false ∧
    valValidRefines s8a s4 = false := by
  decide

/-! ## 3. Reference `Encoder` <-> TCB `Decoder` Round-Trip Theorems -/

private theorem decodeU16LE_encodeU16LE (v : BitVec 16) :
    decodeU16LE (encodeU16LE v) = some v := by
  simp only [decodeU16LE, encodeU16LE, Arm64.leBytes16, Arm64.word16OfBytesLE,
    List.getD, List.getElem?_cons_zero, List.getElem?_cons_succ, Option.getD_some,
    Option.some.injEq]
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  simp only [BitVec.getLsbD_append, BitVec.getLsbD_extractLsb']
  split <;> simp_all <;> congr 1 <;> omega

private theorem decodeU32LE_encodeU32LE (v : BitVec 32) :
    decodeU32LE (encodeU32LE v) = some v := by
  simp only [decodeU32LE, encodeU32LE, Arm64.leBytes32, Arm64.word32OfBytesLE,
    List.getD, List.getElem?_cons_zero, List.getElem?_cons_succ, Option.getD_some,
    Option.some.injEq]
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  simp only [BitVec.getLsbD_append, BitVec.getLsbD_extractLsb']
  repeat any_goals split
  all_goals
    rw [decide_eq_true (by omega), Bool.true_and]
    congr 1
    omega

private theorem decodeU64LE_encodeU64LE (v : BitVec 64) :
    decodeU64LE (encodeU64LE v) = some v := by
  simp only [decodeU64LE, encodeU64LE, Arm64.leBytes64, Arm64.word64OfBytesLE,
    Arm64.word32OfBytesLE, List.getD, List.getElem?_cons_zero, List.getElem?_cons_succ,
    Option.getD_some, Option.some.injEq]
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  simp only [BitVec.getLsbD_append, BitVec.getLsbD_extractLsb']
  repeat any_goals split
  all_goals
    rw [decide_eq_true (by omega), Bool.true_and]
    congr 1
    omega

/-- Universal theorem: `decodeHeaderBytes (encodeHeader h) = .ok h` for every `Wire.Header`. -/
theorem decodeHeaderBytes_encodeHeader (h : Header) :
    decodeHeaderBytes (encodeHeader h) = .ok h := by
  rcases h with ⟨txid, f0, f1, dyn, magic, ord⟩
  have h32 := decodeU32LE_encodeU32LE txid
  have h64 := decodeU64LE_encodeU64LE ord
  unfold encodeU32LE Arm64.leBytes32 at h32
  unfold encodeU64LE Arm64.leBytes64 at h64
  simp only [encodeHeader, encodeU32LE, Arm64.leBytes32, encodeU64LE, Arm64.leBytes64,
    List.cons_append, List.nil_append, decodeHeaderBytes, h32, h64]

/-- Universal theorem: `decodeWireMetadata (encodeWireMetadata m) = .ok m` for every
    RFC-0120 `WireMetadata` header, and `persistHeaderValid` agrees with `validateWireMetadataV2`. -/
theorem decodeWireMetadata_encodeWireMetadata (m : WireMetadata) :
    decodeWireMetadata (encodeWireMetadata m) = .ok m ∧
    persistHeaderValid (encodeWireMetadata m) = (validateWireMetadataV2 m).isOk := by
  rcases m with ⟨d, magic, f0, f1, r0, r1, r2, r3⟩
  exact ⟨rfl, rfl⟩

/-- Universal theorem: every primitive value accepted by `encodePrim p v` round-trips through
    trusted `Schema.decodePrim p` with zero leftover bytes or handles. -/
theorem decodePrim_encodePrim (p : FidlPrimType) (v : FidlValue)
    (inl ool : List Byte) (hs : List FidlHandle)
    (hEnc : encodePrim p v = .ok (inl, ool, hs)) :
    ool = [] ∧ hs = [] ∧ decodePrim p inl [] [] = .ok (v, [], []) := by
  cases p <;> cases v <;> simp [encodePrim] at hEnc
  all_goals
    rcases hEnc with ⟨rfl, rfl, rfl⟩
    refine ⟨rfl, rfl, ?_⟩
  · rename_i b; cases b <;> rfl
  · rfl
  · rfl
  · simp [decodePrim, decodeU16LE_encodeU16LE]
  · simp [decodePrim, decodeU16LE_encodeU16LE]
  · simp [decodePrim, decodeU32LE_encodeU32LE]
  · simp [decodePrim, decodeU32LE_encodeU32LE]
  · simp [decodePrim, decodeU64LE_encodeU64LE]
  · simp [decodePrim, decodeU64LE_encodeU64LE]
  · simp [decodePrim, decodeU32LE_encodeU32LE]
  · simp [decodePrim, decodeU64LE_encodeU64LE]

def echoReqTy : FidlType :=
  .struct 16 [{ name := "value", ty := .string (some 64) true, offset := 0 }] false

def echoMethod : FidlMethod := {
  name := "EchoString"
  ordinal := 0x123456789abcdef0#64
  strict := true
  kind := .twoWay (some echoReqTy) (some echoReqTy)
}

def echoProto : FidlProtocol := {
  name := "test/Echo"
  methods := [echoMethod]
  openness := .closed
}

def otherEventMethod : FidlMethod := {
  name := "OnOther"
  ordinal := 0x7777777777777777#64
  strict := true
  kind := .event none
}

def otherProto : FidlProtocol := {
  name := "test/Other"
  methods := [otherEventMethod]
  openness := .closed
}

theorem encoder_decoder_compound_and_persist_roundtrip :
    let valStruct := FidlType.struct 24 [
      { name := "x", ty := .prim .uint32, offset := 0 },
      { name := "u", ty := .union [{ ordinal := 1#64, name := "s", ty := .string (some 16) false }] true false false, offset := 8 }
    ] false
    let sampleVal := FidlValue.struct [.uint32 42#32, .union 1#64 (.string [0x68#8, 0x69#8])]
    let sparseTableTy := FidlType.table [
      { ordinal := 1, name := "a", ty := .prim .uint32 },
      { ordinal := 2, name := "b", ty := .string (some 16) false },
      { ordinal := 5, name := "c", ty := .vector (.prim .uint16) (some 8) false }
    ] false
    let sparseTableVal := FidlValue.table [
      (2, .known (.string [0x6f#8, 0x6b#8])),
      (5, .known (.vector [.uint16 10#16, .uint16 20#16]))
    ]
    let recBoxTy := FidlType.struct 8 [{ name := "next", ty := .box (.ref "RecBox" 8 8), offset := 0 }] false
    let recBoxEnv : FidlTypeEnv := [("RecBox", recBoxTy)]
    let recBoxVal := FidlValue.struct [.box (.struct [.null])]
    let arrBoxStructTy := FidlType.struct 16 [
      { name := "arr", ty := .array (.prim .uint16) 2, offset := 0 },
      { name := "b", ty := .box (.struct 4 [{ name := "v", ty := .prim .uint32, offset := 0 }] false), offset := 8 }
    ] false
    let arrBoxStructVal := FidlValue.struct [.array [.uint16 1#16, .uint16 2#16], .box (.struct [.uint32 99#32])]
    let resStructNoHandles := FidlType.struct 4 [{ name := "x", ty := .prim .uint32, offset := 0 }] true
    let hDefault : FidlHandle := { handle := 9#32, objType := ZX_OBJ_TYPE_EVENT, rights := ZX_DEFAULT_EVENT_RIGHTS }
    let hAtten : FidlHandle := { handle := 9#32, objType := ZX_OBJ_TYPE_EVENT, rights := ZX_RIGHTS_BASIC }
    let hTy := FidlType.handle { objType := ZX_OBJ_TYPE_EVENT, rights := ZX_RIGHTS_BASIC, nullable := false }
    -- 1. Compound struct + union + string round-trips through `encodeValue` -> `decodeValue`
    (match encodeValue [] valStruct sampleVal with
     | .ok (bs, hs) => decodeValue [] valStruct bs hs = .ok sampleVal
     | .error _ => False) ∧
    -- 2. Sparse table with missing ordinal gaps (1 absent, 2 present, 3..4 absent, 5 present),
    --    array + box struct, and recursive box ref round-trip through `encodeValue` -> `decodeValue`
    (match encodeValue [] sparseTableTy sparseTableVal with
     | .ok (bs, hs) => decodeValue [] sparseTableTy bs hs = .ok sparseTableVal
     | .error _ => False) ∧
    (match encodeValue [] arrBoxStructTy arrBoxStructVal with
     | .ok (bs, hs) => decodeValue [] arrBoxStructTy bs hs = .ok arrBoxStructVal
     | .error _ => False) ∧
    (match encodeValue recBoxEnv recBoxTy recBoxVal with
     | .ok (bs, hs) => decodeValue recBoxEnv recBoxTy bs hs = .ok recBoxVal
     | .error _ => False) ∧
    -- 3. RFC-0120 persistence round-trips value structs and rejects `resource struct { x uint32 }`
    (match encodePersisted [] valStruct sampleVal with
     | .ok bs => persistHeaderValid bs = true ∧ decodePersisted [] valStruct bs = .ok sampleVal
     | .error _ => False) ∧
    encodePersisted [] resStructNoHandles (.struct [.uint32 7#32]) =
      .error (.schema .resourceTypeNotPersistable) ∧
    -- 4. Handle rights attenuation & dispositions round-trip through `decodeValue`
    (match encodeValue [] hTy (.handle hDefault) with
     | .ok (bs, hs) => hs = [hAtten] ∧ decodeValue [] hTy bs hs = .ok (.handle hAtten)
     | .error _ => False) ∧
    encodeValueDispositions [] hTy (.handle { handle := 9#32, objType := ZX_OBJ_TYPE_EVENTPAIR, rights := 0#32 }) =
      .ok (bytesOf [0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0], [hAtten]) ∧
    -- 5. Transactional two-way message round-trips through `encodeTransactionalMsg` -> `decodeTransactionalMsg`
    (let reqPayload := FidlValue.struct [.string [0x6f#8, 0x6b#8]]
     match encodeTransactionalMsg [] echoMethod .request 7#32 (some reqPayload) with
     | .ok (bs, hs) =>
       decodeTransactionalMsg [] echoMethod .request bs hs =
         .ok { txid := 7#32, ordinal := echoMethod.ordinal, payload := some reqPayload }
     | .error _ => False) ∧
    -- 6. Total `Repr` instances live in `WirePredicates` (`role = "spec"`)
    (match repr echoProto with | .nil => false | _ => true) = true :=
  ⟨rfl, rfl, rfl, rfl, ⟨rfl, rfl⟩, rfl, ⟨rfl, rfl⟩, rfl, rfl, rfl⟩

/-! ## 4. `PureLibraryValidatorContract` Instantiation, Per-Protocol Isolation & Non-Vacuity -/

def echoLibrarySpec : WireLibrarySpec := {
  env := []
  requestMethods := [echoMethod]
  responseMethods := [echoMethod, otherEventMethod]
}

/-- `PureLibraryValidatorContract` is satisfiable for the `echo` library (zero `CodingTable`
    or `fuel` dependency). -/
theorem echo_satisfies_pureLibraryValidatorContract :
    PureLibraryValidatorContract echoLibrarySpec
      (specValidateLibraryDir [] [echoMethod] .request)
      (specValidateLibraryDir [] [echoMethod, otherEventMethod] .response) :=
  { request := fun _ _ => rfl
    response := fun _ _ => rfl }

/-- `PureLibraryValidatorContract` is non-vacuous: an always-`false` validator cannot satisfy
    the contract for `echoLibrarySpec`. -/
theorem echo_pureLibraryValidatorContract_nonVacuous :
    ¬ PureLibraryValidatorContract echoLibrarySpec (fun _ _ => false) (fun _ _ => false) := by
  intro hContract
  let validMsg :=
    encodeHeader { txid := 1#32, dynamicFlags := dynamicFlagsStrict, ordinal := echoMethod.ordinal } ++
    encodeU64LE 0#64 ++ encodeU64LE presenceAbsent
  have hReq := hContract.request validMsg []
  have hTrue :
      specValidateLibraryDir echoLibrarySpec.env echoLibrarySpec.requestMethods .request validMsg [] = true :=
    rfl
  rw [hTrue] at hReq
  cases hReq

/-- Universal equivalence: `decodeRequestVerdict` accepts iff alignment/length hold and
    `specValidateProtocolDir` accepts the request for `proto`. -/
theorem decodeRequestVerdict_isSome_iff_specValidateProtocolDir
    (env : FidlTypeEnv) (proto : FidlProtocol)
    (msgPtr msgLen : BitVec 64) (bytes : List Byte) (hs : List FidlHandle) :
    (decodeRequestVerdict env proto.methods msgPtr msgLen bytes hs).isSome =
      ((msgPtr &&& 7#64) == 0#64 && decide (16 ≤ msgLen.toNat) &&
        specValidateProtocolDir env proto .request bytes hs) := by
  unfold decodeRequestVerdict specValidateProtocolDir FidlProtocol.findMethod
  by_cases hPre : ((msgPtr &&& 7#64) == 0#64 && decide (16 ≤ msgLen.toNat)) = true
  · simp only [hPre, ↓reduceIte, Bool.true_and]
    cases msgOrdinal? bytes with
    | none => rfl
    | some ord =>
      dsimp only
      cases proto.methods.find? (fun m => m.ordinal == ord) with
      | none => rfl
      | some m =>
        dsimp only
        cases (decodeTransactionalMsg env m .request bytes hs).isOk <;> rfl
  · simp only [hPre, Bool.false_eq_true, ↓reduceIte, Bool.false_and]
    rfl

/-- Universal equivalence: `decodeResponseVerdict` accepts iff alignment/length hold and
    `specValidateProtocolDir` accepts the response/event for `proto`. -/
theorem decodeResponseVerdict_isSome_iff_specValidateProtocolDir
    (env : FidlTypeEnv) (proto : FidlProtocol)
    (msgPtr msgLen : BitVec 64) (bytes : List Byte) (hs : List FidlHandle) :
    (decodeResponseVerdict env proto.methods msgPtr msgLen bytes hs).isSome =
      ((msgPtr &&& 7#64) == 0#64 && decide (16 ≤ msgLen.toNat) &&
        specValidateProtocolDir env proto .response bytes hs) := by
  unfold decodeResponseVerdict specValidateProtocolDir FidlProtocol.findMethod
  by_cases hPre : ((msgPtr &&& 7#64) == 0#64 && decide (16 ≤ msgLen.toNat)) = true
  · simp only [hPre, ↓reduceIte, Bool.true_and]
    cases msgOrdinal? bytes with
    | none => rfl
    | some ord =>
      dsimp only
      cases proto.methods.find? (fun m => m.ordinal == ord) with
      | none => rfl
      | some m =>
        dsimp only
        cases (decodeTransactionalMsg env m .response bytes hs).isOk <;> rfl
  · simp only [hPre, Bool.false_eq_true, ↓reduceIte, Bool.false_and]
    rfl

/-- Per-protocol verdicts isolate protocols even when two protocols share an ordinal via
    `@selector` with different payload shapes (`evA` with a `uint64` body vs `evB` empty). -/
theorem per_protocol_client_and_server_verdict_isolates_shared_selector_ordinals :
    let otherEvtBytes :=
      encodeHeader { txid := 0#32, dynamicFlags := dynamicFlagsStrict, ordinal := otherEventMethod.ordinal }
    let sharedOrd : BitVec 64 := 0x5555#64
    let u64Body := FidlType.struct 8 [{ name := "x", ty := .prim .uint64, offset := 0 }] false
    let evA : FidlMethod := { name := "EvA", ordinal := sharedOrd, strict := true, kind := .event (some u64Body) }
    let evB : FidlMethod := { name := "EvB", ordinal := sharedOrd, strict := true, kind := .event none }
    let reqA : FidlMethod := { name := "ReqA", ordinal := sharedOrd, strict := true, kind := .oneWay (some u64Body) }
    let reqB : FidlMethod := { name := "ReqB", ordinal := sharedOrd, strict := true, kind := .oneWay none }
    let msgWithU64Body :=
      encodeHeader { txid := 0#32, dynamicFlags := dynamicFlagsStrict, ordinal := sharedOrd } ++
      encodeU64LE 0x1234#64
    -- Crate-wide pre-filter accepts `otherEventMethod`, while `echoProto`'s per-protocol
    -- response/event verdicts reject it!
    specValidateLibraryDir [] echoLibrarySpec.responseMethods .response otherEvtBytes [] = true ∧
    specValidateProtocolDir [] otherProto .response otherEvtBytes [] = true ∧
    specValidateProtocolDir [] echoProto .response otherEvtBytes [] = false ∧
    decodeResponseVerdict [] otherProto.methods 0x1000#64 16#64 otherEvtBytes [] = some otherEventMethod ∧
    decodeResponseVerdict [] echoProto.methods 0x1000#64 16#64 otherEvtBytes [] = none ∧
    -- Shared `@selector` ordinal `0x5555`: an 8-byte-body message matches `evA`/`reqA`
    -- and is rejected for `evB`/`reqB` (no cross-protocol payload confusion).
    decodeResponseVerdict [] [evA] 0x1000#64 24#64 msgWithU64Body [] = some evA ∧
    decodeResponseVerdict [] [evB] 0x1000#64 24#64 msgWithU64Body [] = none ∧
    decodeRequestVerdict [] [reqA] 0x1000#64 24#64 msgWithU64Body [] = some reqA ∧
    decodeRequestVerdict [] [reqB] 0x1000#64 24#64 msgWithU64Body [] = none :=
  ⟨rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩

end Sdk.Vx.Specs.Fidl.Tests
