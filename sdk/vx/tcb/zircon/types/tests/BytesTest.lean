/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
Bijection proofs and endianness/length-rejection vectors for
`//sdk/vx/tcb/zircon/types:bytes` (`Sdk.Vx.Tcb.Zircon.Types`).
-/
import sdk.vx.tcb.zircon.types.Bytes

namespace Sdk.Vx.Tcb.Zircon.Types.Tests

open Sdk.Vx.Tcb.Zircon.Types

/-! ## Type Sharing & Encoded Lengths -/

theorem byte_alias_eq : Byte = Sdk.Vx.Tcb.Unicode.Byte := rfl
theorem encodeU16LE_length (v : BitVec 16) : (encodeU16LE v).length = 2 := rfl
theorem encodeU32LE_length (v : BitVec 32) : (encodeU32LE v).length = 4 := rfl
theorem encodeU64LE_length (v : BitVec 64) : (encodeU64LE v).length = 8 := rfl

/-! ## Universal Little-Endian Encode / Decode Bijections -/

theorem decodeU16LE_encodeU16LE (v : BitVec 16) :
    decodeU16LE (encodeU16LE v) = some v := by
  simp only [decodeU16LE, encodeU16LE, Arm64.leBytes16, Arm64.word16OfBytesLE,
    List.getD, List.getElem?_cons_zero, List.getElem?_cons_succ, Option.getD_some,
    Option.some.injEq]
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  simp only [BitVec.getLsbD_append, BitVec.getLsbD_extractLsb']
  split <;> simp_all <;> congr 1 <;> omega

theorem decodeU32LE_encodeU32LE (v : BitVec 32) :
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

theorem decodeU64LE_encodeU64LE (v : BitVec 64) :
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

theorem decodeU16LE_eq_some_iff (bs : List Byte) (v : BitVec 16) :
    decodeU16LE bs = some v ↔ bs = encodeU16LE v := by
  constructor
  · intro h
    match bs with
    | [b0, b1] =>
      simp only [decodeU16LE, Arm64.word16OfBytesLE, List.getD, List.getElem?_cons_zero,
        List.getElem?_cons_succ, Option.getD_some, Option.some.injEq] at h
      subst h
      simp only [encodeU16LE, Arm64.leBytes16, List.cons.injEq, and_true]
      refine ⟨?_, ?_⟩ <;> (
        apply BitVec.eq_of_getLsbD_eq; intro i hi
        simp only [BitVec.getLsbD_extractLsb', BitVec.getLsbD_append]
        repeat (first | split | simp_all | (congr 1; omega)))
    | [] | [_] | _ :: _ :: _ :: _ => cases h
  · rintro rfl
    exact decodeU16LE_encodeU16LE v

theorem decodeU32LE_eq_some_iff (bs : List Byte) (v : BitVec 32) :
    decodeU32LE bs = some v ↔ bs = encodeU32LE v := by
  constructor
  · intro h
    match bs with
    | [b0, b1, b2, b3] =>
      simp only [decodeU32LE, Arm64.word32OfBytesLE, List.getD, List.getElem?_cons_zero,
        List.getElem?_cons_succ, Option.getD_some, Option.some.injEq] at h
      subst h
      simp only [encodeU32LE, Arm64.leBytes32, List.cons.injEq, and_true]
      refine ⟨?_, ?_, ?_, ?_⟩ <;> (
        apply BitVec.eq_of_getLsbD_eq; intro i hi
        simp only [BitVec.getLsbD_extractLsb', BitVec.getLsbD_append]
        repeat (first | split | simp_all | (congr 1; omega)))
    | [] | [_] | [_, _] | [_, _, _] | _ :: _ :: _ :: _ :: _ :: _ => cases h
  · rintro rfl
    exact decodeU32LE_encodeU32LE v

theorem decodeU64LE_eq_some_iff (bs : List Byte) (v : BitVec 64) :
    decodeU64LE bs = some v ↔ bs = encodeU64LE v := by
  constructor
  · intro h
    match bs with
    | [b0, b1, b2, b3, b4, b5, b6, b7] =>
      simp only [decodeU64LE, Arm64.word64OfBytesLE, Arm64.word32OfBytesLE, List.getD,
        List.getElem?_cons_zero, List.getElem?_cons_succ, Option.getD_some, Option.some.injEq] at h
      subst h
      simp only [encodeU64LE, Arm64.leBytes64, List.cons.injEq, and_true]
      refine ⟨?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩ <;> (
        apply BitVec.eq_of_getLsbD_eq; intro i hi
        simp only [BitVec.getLsbD_extractLsb', BitVec.getLsbD_append]
        repeat (first | split | simp_all | (congr 1; omega)))
    | [] | [_] | [_, _] | [_, _, _] | [_, _, _, _]
    | [_, _, _, _, _] | [_, _, _, _, _, _] | [_, _, _, _, _, _, _]
    | _ :: _ :: _ :: _ :: _ :: _ :: _ :: _ :: _ :: _ => cases h
  · rintro rfl
    exact decodeU64LE_encodeU64LE v

theorem decodeU16LE_eq_none_iff (bs : List Byte) :
    decodeU16LE bs = none ↔ bs.length ≠ 2 := by
  match bs with
  | [_, _] => simp [decodeU16LE]
  | [] | [_] | _ :: _ :: _ :: _ => simp [decodeU16LE]

theorem decodeU32LE_eq_none_iff (bs : List Byte) :
    decodeU32LE bs = none ↔ bs.length ≠ 4 := by
  match bs with
  | [_, _, _, _] => simp [decodeU32LE]
  | [] | [_] | [_, _] | [_, _, _] | _ :: _ :: _ :: _ :: _ :: _ => simp [decodeU32LE]

theorem decodeU64LE_eq_none_iff (bs : List Byte) :
    decodeU64LE bs = none ↔ bs.length ≠ 8 := by
  match bs with
  | [_, _, _, _, _, _, _, _] => simp [decodeU64LE]
  | [] | [_] | [_, _] | [_, _, _] | [_, _, _, _]
  | [_, _, _, _, _] | [_, _, _, _, _, _] | [_, _, _, _, _, _, _]
  | _ :: _ :: _ :: _ :: _ :: _ :: _ :: _ :: _ :: _ => simp [decodeU64LE]

/-! ## Concrete Byte-Order & Length-Rejection Vectors -/

theorem endianness_and_length_vectors :
    encodeU16LE 0x0201#16 = [0x01#8, 0x02#8] ∧
    encodeU32LE 0x04030201#32 = [0x01#8, 0x02#8, 0x03#8, 0x04#8] ∧
    encodeU64LE 0x0807060504030201#64 =
      [0x01#8, 0x02#8, 0x03#8, 0x04#8, 0x05#8, 0x06#8, 0x07#8, 0x08#8] ∧
    decodeU16LE [] = none ∧
    decodeU16LE [0x01#8] = none ∧
    decodeU16LE [0x01#8, 0x02#8, 0x03#8] = none ∧
    decodeU32LE [0x01#8, 0x02#8, 0x03#8] = none ∧
    decodeU32LE [0x01#8, 0x02#8, 0x03#8, 0x04#8, 0x05#8] = none ∧
    decodeU64LE [0x01#8, 0x02#8, 0x03#8, 0x04#8, 0x05#8, 0x06#8, 0x07#8] = none ∧
    decodeU64LE [0x01#8, 0x02#8, 0x03#8, 0x04#8, 0x05#8, 0x06#8, 0x07#8, 0x08#8, 0x09#8] = none := by
  decide +kernel

end Sdk.Vx.Tcb.Zircon.Types.Tests
