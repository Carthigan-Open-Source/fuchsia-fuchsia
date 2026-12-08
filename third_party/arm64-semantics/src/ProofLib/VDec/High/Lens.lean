/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Extract.StateSound
import ProofLib.Sep.Tactics

/-!
# Verified Struct & Slice Lenses over `VDec.Extract.State` (`VDec.High.Lens`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**: Provides verified byte-span disjointness, `O(F)` sorted struct schemas
  (`StructSchema`), typed unsigned and signed scalar field lenses (`FieldLens`), proved-once
  single-buffer and multi-region read/write framing laws over `VDec.Extract.readStateMem` and
  `VDec.Extract.writeRWRegions`, typed struct codecs bridged to `Carbon.SepProp` via `structOwn`,
  inline fixed-length typed array lenses (`ArrayLens`), and typed element-slice views (`ByteSlice`,
  `U32Slice`, `U64Slice`).
-/

public section

set_option autoImplicit false

namespace VDec.High

open Arm64 Carbon VDec.Extract

/-! ## Byte Spans & Disjointness -/

/-- A half-open byte interval `[off, off + size)` within a buffer or struct. -/
structure ByteSpan where
  off : Nat
  size : Nat
  deriving DecidableEq, Repr, Inhabited

/-- Decidable check that two byte spans `[a.off, a.off + a.size)` and `[b.off, b.off + b.size)`
    do not overlap. -/
@[expose] def ByteSpan.disjoint (a b : ByteSpan) : Bool :=
  decide (a.off + a.size ≤ b.off ∨ b.off + b.size ≤ a.off)

theorem ByteSpan.disjoint_iff (a b : ByteSpan) :
    a.disjoint b = true ↔ a.off + a.size ≤ b.off ∨ b.off + b.size ≤ a.off := by
  simp [ByteSpan.disjoint]

theorem ByteSpan.disjoint_symm (a b : ByteSpan) :
    a.disjoint b = b.disjoint a := by
  simp [ByteSpan.disjoint, or_comm]

theorem ByteSpan.disjoint_of_le_left {a b : ByteSpan} (h : a.off + a.size ≤ b.off) :
    a.disjoint b = true := by
  simp [ByteSpan.disjoint, h]

theorem ByteSpan.disjoint_of_le_right {a b : ByteSpan} (h : b.off + b.size ≤ a.off) :
    a.disjoint b = true := by
  simp [ByteSpan.disjoint, h]

/-! ## Typed Scalar Field Lenses -/

/-- A verified fixed-width scalar lens at byte offset `off` with exact byte-level roundtrip laws. -/
structure FieldLens (α : Type) where
  off : Nat
  width : Arm64.MemWidth
  decode : List (BitVec 8) → α
  encode : α → List (BitVec 8)
  encode_len : ∀ v, (encode v).length = width.bytes
  decode_encode : ∀ v, decode (encode v) = v

/-- The byte span occupied by a `FieldLens`. -/
@[expose] def FieldLens.span {α : Type} (l : FieldLens α) : ByteSpan :=
  ⟨l.off, l.width.bytes⟩

/-- Unsigned 8-bit field lens at byte offset `off`. -/
@[expose] def FieldLens.u8 (off : Nat) : FieldLens (BitVec 8) where
  off := off
  width := .B8
  decode := fun bs => bs.getD 0 0#8
  encode := fun v => [v]
  encode_len := fun _ => rfl
  decode_encode := fun _ => rfl

/-- Little-endian 16-bit field lens at byte offset `off`. -/
@[expose] def FieldLens.u16 (off : Nat) : FieldLens (BitVec 16) where
  off := off
  width := .H16
  decode := fun bs => Arm64.word16OfBytesLE bs 0
  encode := Arm64.leBytes16
  encode_len := Carbon.Pure.leBytes16_length
  decode_encode := Carbon.Pure.word16OfBytesLE_leBytes16

/-- Little-endian 32-bit field lens at byte offset `off`. -/
@[expose] def FieldLens.u32 (off : Nat) : FieldLens (BitVec 32) where
  off := off
  width := .W32
  decode := fun bs => Arm64.word32OfBytesLE bs 0
  encode := Arm64.leBytes32
  encode_len := Carbon.Pure.leBytes32_length
  decode_encode := Carbon.Pure.word32OfBytesLE_leBytes32

/-- Little-endian 64-bit field lens at byte offset `off`. -/
@[expose] def FieldLens.u64 (off : Nat) : FieldLens (BitVec 64) where
  off := off
  width := .X64
  decode := fun bs => Arm64.word64OfBytesLE bs 0
  encode := Arm64.leBytes64
  encode_len := Carbon.Pure.leBytes64_length
  decode_encode := Carbon.Pure.word64OfBytesLE_leBytes64

@[simp] theorem FieldLens.u8_span (off : Nat) : (FieldLens.u8 off).span = ⟨off, 1⟩ := rfl
@[simp] theorem FieldLens.u16_span (off : Nat) : (FieldLens.u16 off).span = ⟨off, 2⟩ := rfl
@[simp] theorem FieldLens.u32_span (off : Nat) : (FieldLens.u32 off).span = ⟨off, 4⟩ := rfl
@[simp] theorem FieldLens.u64_span (off : Nat) : (FieldLens.u64 off).span = ⟨off, 8⟩ := rfl

/-- Signed 8-bit field lens (`Int8`) at byte offset `off`. -/
@[expose] def FieldLens.i8 (off : Nat) : FieldLens Int8 where
  off := off
  width := .B8
  decode := fun bs => Int8.ofBitVec (bs.getD 0 0#8)
  encode := fun v => [v.toBitVec]
  encode_len := fun _ => rfl
  decode_encode := fun v => Int8.ofBitVec_toBitVec v

/-- Little-endian signed 16-bit field lens (`Int16`) at byte offset `off`. -/
@[expose] def FieldLens.i16 (off : Nat) : FieldLens Int16 where
  off := off
  width := .H16
  decode := fun bs => Int16.ofBitVec (Arm64.word16OfBytesLE bs 0)
  encode := fun v => Arm64.leBytes16 v.toBitVec
  encode_len := fun v => Carbon.Pure.leBytes16_length v.toBitVec
  decode_encode := fun v => by
    simp only [Carbon.Pure.word16OfBytesLE_leBytes16, Int16.ofBitVec_toBitVec]

/-- Little-endian signed 32-bit field lens (`Int32`) at byte offset `off`. -/
@[expose] def FieldLens.i32 (off : Nat) : FieldLens Int32 where
  off := off
  width := .W32
  decode := fun bs => Int32.ofBitVec (Arm64.word32OfBytesLE bs 0)
  encode := fun v => Arm64.leBytes32 v.toBitVec
  encode_len := fun v => Carbon.Pure.leBytes32_length v.toBitVec
  decode_encode := fun v => by
    simp only [Carbon.Pure.word32OfBytesLE_leBytes32, Int32.ofBitVec_toBitVec]

/-- Little-endian signed 64-bit field lens (`Int64`) at byte offset `off`. -/
@[expose] def FieldLens.i64 (off : Nat) : FieldLens Int64 where
  off := off
  width := .X64
  decode := fun bs => Int64.ofBitVec (Arm64.word64OfBytesLE bs 0)
  encode := fun v => Arm64.leBytes64 v.toBitVec
  encode_len := fun v => Carbon.Pure.leBytes64_length v.toBitVec
  decode_encode := fun v => by
    simp only [Carbon.Pure.word64OfBytesLE_leBytes64, Int64.ofBitVec_toBitVec]

@[simp] theorem FieldLens.i8_span (off : Nat) : (FieldLens.i8 off).span = ⟨off, 1⟩ := rfl
@[simp] theorem FieldLens.i16_span (off : Nat) : (FieldLens.i16 off).span = ⟨off, 2⟩ := rfl
@[simp] theorem FieldLens.i32_span (off : Nat) : (FieldLens.i32 off).span = ⟨off, 4⟩ := rfl
@[simp] theorem FieldLens.i64_span (off : Nat) : (FieldLens.i64 off).span = ⟨off, 8⟩ := rfl

theorem FieldLens.i8_decode_encode (off : Nat) (v : Int8) :
    (FieldLens.i8 off).decode ((FieldLens.i8 off).encode v) = v :=
  (FieldLens.i8 off).decode_encode v

theorem FieldLens.i16_decode_encode (off : Nat) (v : Int16) :
    (FieldLens.i16 off).decode ((FieldLens.i16 off).encode v) = v :=
  (FieldLens.i16 off).decode_encode v

theorem FieldLens.i32_decode_encode (off : Nat) (v : Int32) :
    (FieldLens.i32 off).decode ((FieldLens.i32 off).encode v) = v :=
  (FieldLens.i32 off).decode_encode v

theorem FieldLens.i64_decode_encode (off : Nat) (v : Int64) :
    (FieldLens.i64 off).decode ((FieldLens.i64 off).encode v) = v :=
  (FieldLens.i64 off).decode_encode v

theorem FieldLens.i8_decode_toInt (off : Nat) (bs : List (BitVec 8)) :
    ((FieldLens.i8 off).decode bs).toInt = (bs.getD 0 0#8).toInt :=
  Int8.toInt_ofBitVec _

theorem FieldLens.i16_decode_toInt (off : Nat) (bs : List (BitVec 8)) :
    ((FieldLens.i16 off).decode bs).toInt = (Arm64.word16OfBytesLE bs 0).toInt :=
  Int16.toInt_ofBitVec _

theorem FieldLens.i32_decode_toInt (off : Nat) (bs : List (BitVec 8)) :
    ((FieldLens.i32 off).decode bs).toInt = (Arm64.word32OfBytesLE bs 0).toInt :=
  Int32.toInt_ofBitVec _

theorem FieldLens.i64_decode_toInt (off : Nat) (bs : List (BitVec 8)) :
    ((FieldLens.i64 off).decode bs).toInt = (Arm64.word64OfBytesLE bs 0).toInt :=
  Int64.toInt_ofBitVec _

/-! ## Single-Buffer (`List (Option (BitVec 8))`) Slice & Field Framing -/

/-- Reading back the exact byte-option subslice overwritten by `writeOptSlice` recovers `patch`. -/
theorem readOptSlice_writeOptSlice_same (obs patch : List (Option (BitVec 8))) (off : Nat)
    (h : off + patch.length ≤ obs.length) :
    readOptSlice (writeOptSlice obs off patch) off patch.length = patch := by
  unfold readOptSlice writeOptSlice
  have htake : (obs.take off).length = off := by
    simp [Nat.min_eq_left (by omega : off ≤ obs.length)]
  rw [List.append_assoc, List.drop_append]
  simp [htake]

/-- Writing a byte-option slice at `[wOff, wOff + patch.length)` leaves any disjoint read slice
    `[rOff, rOff + rLen)` unchanged. -/
theorem readOptSlice_writeOptSlice_disjoint (obs patch : List (Option (BitVec 8)))
    (wOff rOff rLen : Nat)
    (hw : wOff + patch.length ≤ obs.length)
    (hdisj : wOff + patch.length ≤ rOff ∨ rOff + rLen ≤ wOff) :
    readOptSlice (writeOptSlice obs wOff patch) rOff rLen = readOptSlice obs rOff rLen := by
  unfold readOptSlice writeOptSlice
  have htake : (obs.take wOff).length = wOff := by
    simp [Nat.min_eq_left (by omega : wOff ≤ obs.length)]
  rcases hdisj with hright | hleft
  · have hpre : (obs.take wOff ++ patch).length = wOff + patch.length := by
      simp [htake]
    rw [List.drop_append]
    have hdrop1 : (obs.take wOff ++ patch).drop rOff = [] :=
      List.drop_eq_nil_of_le (by omega)
    rw [hdrop1, List.nil_append, List.drop_drop, hpre]
    have hoff : wOff + patch.length + (rOff - (wOff + patch.length)) = rOff := by omega
    rw [hoff]
  · rw [List.append_assoc, List.drop_append]
    have hdrop1_len : ((obs.take wOff).drop rOff).length = wOff - rOff := by
      simp [htake]
    have hrsub : rOff - (obs.take wOff).length = 0 := by omega
    rw [hrsub, List.drop_zero, List.take_append]
    have hrem : rLen - ((obs.take wOff).drop rOff).length = 0 := by omega
    rw [hrem, List.take_zero, List.append_nil, List.drop_take, List.take_take]
    have hmin : min rLen (wOff - rOff) = rLen := Nat.min_eq_left (by omega)
    rw [hmin]

/-- Overwriting the same slice twice with equal-length patches keeps only the second write. -/
theorem writeOptSlice_writeOptSlice_same (obs patch1 patch2 : List (Option (BitVec 8)))
    (off : Nat) (hw : off + patch1.length ≤ obs.length) (hlen : patch1.length = patch2.length) :
    writeOptSlice (writeOptSlice obs off patch1) off patch2 = writeOptSlice obs off patch2 := by
  unfold writeOptSlice
  have htake : (obs.take off).length = off := by
    simp [Nat.min_eq_left (by omega : off ≤ obs.length)]
  have hpre : (obs.take off ++ patch1).length = off + patch1.length := by
    simp [htake]
  have hleft : (obs.take off ++ patch1 ++ obs.drop (off + patch1.length)).take off =
      obs.take off := by
    rw [List.append_assoc, List.take_append]
    simp [htake, List.take_take]
  have hright :
      (obs.take off ++ patch1 ++ obs.drop (off + patch1.length)).drop (off + patch2.length) =
        obs.drop (off + patch2.length) := by
    rw [← hlen, List.drop_append]
    have hnil : (obs.take off ++ patch1).drop (off + patch1.length) = [] :=
      List.drop_eq_nil_of_le (by omega)
    rw [hnil, List.nil_append, hpre, Nat.sub_self, List.drop_zero]
  rw [hleft, hright]

/-- Read a typed field from a single optional-byte buffer, returning `none` if out of bounds or
    any byte in the field span is uninitialized. -/
@[expose] def readOptField {α : Type} (l : FieldLens α) (obs : List (Option (BitVec 8))) :
    Option α :=
  if decide (l.off + l.width.bytes ≤ obs.length) then
    (readOptBytes (readOptSlice obs l.off l.width.bytes)).map l.decode
  else
    none

/-- Write a typed field into a single optional-byte buffer at `l.off`, marking the written bytes
    as initialized (`some`). -/
@[expose] def writeOptField {α : Type} (l : FieldLens α) (obs : List (Option (BitVec 8)))
    (v : α) : List (Option (BitVec 8)) :=
  writeOptSlice obs l.off ((l.encode v).map some)

theorem readOptField_of_le {α : Type} (l : FieldLens α) (obs : List (Option (BitVec 8)))
    (h : l.off + l.width.bytes ≤ obs.length) :
    readOptField l obs = (readOptBytes (readOptSlice obs l.off l.width.bytes)).map l.decode := by
  simp [readOptField, h]

theorem readOptField_map_some {α : Type} (l : FieldLens α) (bs : List (BitVec 8))
    (h : l.off + l.width.bytes ≤ bs.length) :
    readOptField l (bs.map some) = some (l.decode (Carbon.Pure.readSlice bs l.off l.width.bytes)) := by
  rw [readOptField_of_le _ _ (by simp [h])]
  simp [readSlice_map_some, readOptBytes_map_some]

theorem writeOptField_map_some {α : Type} (l : FieldLens α) (bs : List (BitVec 8)) (v : α) :
    writeOptField l (bs.map some) v = (Carbon.Pure.writeSlice bs l.off (l.encode v)).map some := by
  simp [writeOptField, writeSlice_map_some]

/-- In-bounds field writes preserve buffer length. -/
theorem writeOptField_length {α : Type} (l : FieldLens α) (obs : List (Option (BitVec 8)))
    (v : α) (hbnd : l.off + l.width.bytes ≤ obs.length) :
    (writeOptField l obs v).length = obs.length := by
  unfold writeOptField
  apply writeOptSlice_length
  simp [l.encode_len v, hbnd]

/-- Reading a field immediately after writing it to the same in-bounds buffer recovers `some v`. -/
theorem readOptField_writeOptField_same {α : Type} (l : FieldLens α)
    (obs : List (Option (BitVec 8))) (v : α)
    (hbnd : l.off + l.width.bytes ≤ obs.length) :
    readOptField l (writeOptField l obs v) = some v := by
  have hlen : (writeOptField l obs v).length = obs.length :=
    writeOptField_length l obs v hbnd
  rw [readOptField_of_le _ _ (by omega)]
  unfold writeOptField
  have hplen : ((l.encode v).map some).length = l.width.bytes := by
    simp [l.encode_len v]
  rw [← hplen, readOptSlice_writeOptSlice_same obs ((l.encode v).map some) l.off (by omega)]
  simp [readOptBytes_map_some, l.decode_encode v]

/-- Writing field `l1` leaves any disjoint field `l2` in the same buffer unchanged. -/
theorem readOptField_writeOptField_disjoint {α β : Type} (l1 : FieldLens α) (l2 : FieldLens β)
    (obs : List (Option (BitVec 8))) (v : α)
    (hbnd : l1.off + l1.width.bytes ≤ obs.length)
    (hdisj : l1.span.disjoint l2.span = true) :
    readOptField l2 (writeOptField l1 obs v) = readOptField l2 obs := by
  have hlen : (writeOptField l1 obs v).length = obs.length :=
    writeOptField_length l1 obs v hbnd
  unfold readOptField
  rw [hlen]
  split
  · unfold writeOptField
    have hplen : ((l1.encode v).map some).length = l1.width.bytes := by
      simp [l1.encode_len v]
    have hdisj' : l1.off + ((l1.encode v).map some).length ≤ l2.off ∨
        l2.off + l2.width.bytes ≤ l1.off := by
      rw [hplen]
      exact (ByteSpan.disjoint_iff l1.span l2.span).mp hdisj
    rw [readOptSlice_writeOptSlice_disjoint obs ((l1.encode v).map some) l1.off l2.off
      l2.width.bytes (by omega) hdisj']
  · rfl

/-- Overwriting the same field twice keeps only the second value. -/
theorem writeOptField_writeOptField_same {α : Type} (l : FieldLens α)
    (obs : List (Option (BitVec 8))) (v1 v2 : α)
    (hbnd : l.off + l.width.bytes ≤ obs.length) :
    writeOptField l (writeOptField l obs v1) v2 = writeOptField l obs v2 := by
  unfold writeOptField
  apply writeOptSlice_writeOptSlice_same
  · simp [l.encode_len v1, hbnd]
  · simp [l.encode_len v1, l.encode_len v2]

/-! ## Multi-Region (`List RWRegion`) Lens Operations & Framing Laws -/

private theorem add_ofNat_sub_self_toNat (base : BitVec 64) {off : Nat} (hoff : off < 2 ^ 64) :
    (base + BitVec.ofNat 64 off - base).toNat = off := by
  have hb : base.toNat < 2 ^ 64 := base.isLt
  rw [BitVec.toNat_sub, BitVec.toNat_add, BitVec.toNat_ofNat]
  omega

/-- Read a typed field at `base + l.off` from the state-passing memory `(ro, rw)`. -/
@[expose] def readFieldRW {α : Type} (l : FieldLens α)
    (ro : List ReadRegion) (rw : List RWRegion) (base : BitVec 64) : Option α :=
  (readStateMem ro rw (base + BitVec.ofNat 64 l.off) l.width).map l.decode

/-- Write a typed field at `base + l.off` into the read-write region list `rw`. -/
@[expose] def writeFieldRW {α : Type} (l : FieldLens α)
    (rw : List RWRegion) (base : BitVec 64) (v : α) : Option (List RWRegion) :=
  writeRWRegions rw (base + BitVec.ofNat 64 l.off) (l.encode v)

/-- Reading an in-bounds field from the head region `(base, obs)` reduces to `readOptField`. -/
theorem readFieldRW_head {α : Type} (l : FieldLens α)
    (ro : List ReadRegion) (base : BitVec 64) (obs : List (Option (BitVec 8)))
    (rest : List RWRegion)
    (hbnd : l.off + l.width.bytes ≤ obs.length)
    (hoff : l.off < 2 ^ 64) :
    readFieldRW l ro ((base, obs) :: rest) base = readOptField l obs := by
  have hsub := add_ofNat_sub_self_toNat base hoff
  simp only [readFieldRW, readStateMem, readRWRegions, hsub, decide_eq_true hbnd, ↓reduceIte,
    readOptField_of_le l obs hbnd]
  cases h : readOptBytes (readOptSlice obs l.off l.width.bytes) <;> rfl

/-- Writing an in-bounds field to the head region `(base, obs)` updates only `obs` via
    `writeOptField` and leaves `rest` untouched. -/
theorem writeFieldRW_head {α : Type} (l : FieldLens α)
    (base : BitVec 64) (obs : List (Option (BitVec 8)))
    (rest : List RWRegion) (v : α)
    (hbnd : l.off + l.width.bytes ≤ obs.length)
    (hoff : l.off < 2 ^ 64) :
    writeFieldRW l ((base, obs) :: rest) base v =
      some ((base, writeOptField l obs v) :: rest) := by
  have hsub := add_ofNat_sub_self_toNat base hoff
  simp only [writeFieldRW, writeRWRegions, writeOptField, hsub, l.encode_len v,
    decide_eq_true hbnd, ↓reduceIte]

/-- Skipping a non-overlapping head region during `readFieldRW`. -/
theorem readFieldRW_cons_miss {α : Type} (l : FieldLens α)
    (ro : List ReadRegion) (b1 : BitVec 64) (obs1 : List (Option (BitVec 8)))
    (rest : List RWRegion) (base : BitVec 64)
    (hmiss : ¬ ((base + BitVec.ofNat 64 l.off - b1).toNat + l.width.bytes ≤ obs1.length)) :
    readFieldRW l ro ((b1, obs1) :: rest) base = readFieldRW l ro rest base := by
  have hcons :
      readRWRegions ((b1, obs1) :: rest) (base + BitVec.ofNat 64 l.off) l.width =
        readRWRegions rest (base + BitVec.ofNat 64 l.off) l.width := by
    change (if decide ((base + BitVec.ofNat 64 l.off - b1).toNat + l.width.bytes ≤ obs1.length) then
        match readOptBytes (readOptSlice obs1 (base + BitVec.ofNat 64 l.off - b1).toNat l.width.bytes) with
        | some bs => .hit bs
        | none => .uninit
      else readRWRegions rest (base + BitVec.ofNat 64 l.off) l.width) = _
    simp only [decide_eq_false hmiss, Bool.false_eq_true, ↓reduceIte]
  simp only [readFieldRW, readStateMem, hcons]

/-- Skipping a non-overlapping head region during `writeFieldRW`. -/
theorem writeFieldRW_cons_miss {α : Type} (l : FieldLens α)
    (b1 : BitVec 64) (obs1 : List (Option (BitVec 8)))
    (rest : List RWRegion) (base : BitVec 64) (v : α)
    (hmiss : ¬ ((base + BitVec.ofNat 64 l.off - b1).toNat + l.width.bytes ≤ obs1.length)) :
    writeFieldRW l ((b1, obs1) :: rest) base v =
      (writeFieldRW l rest base v).map ((b1, obs1) :: ·) := by
  change (if decide ((base + BitVec.ofNat 64 l.off - b1).toNat + (l.encode v).length ≤ obs1.length) then
      some ((b1, writeOptSlice obs1 (base + BitVec.ofNat 64 l.off - b1).toNat ((l.encode v).map some)) :: rest)
    else (writeRWRegions rest (base + BitVec.ofNat 64 l.off) (l.encode v)).map ((b1, obs1) :: ·)) = _
  simp only [l.encode_len v, decide_eq_false hmiss, Bool.false_eq_true, ↓reduceIte]
  rfl

/-- Reading field `l` immediately after writing `l` to the head region returns `some v`. -/
theorem readFieldRW_writeFieldRW_head_same {α : Type} (l : FieldLens α)
    (ro : List ReadRegion) (base : BitVec 64) (obs : List (Option (BitVec 8)))
    (rest : List RWRegion) (v : α)
    (hbnd : l.off + l.width.bytes ≤ obs.length)
    (hoff : l.off < 2 ^ 64) :
    (writeFieldRW l ((base, obs) :: rest) base v).bind (fun rw' => readFieldRW l ro rw' base) =
      some v := by
  rw [writeFieldRW_head l base obs rest v hbnd hoff, Option.bind_some]
  have hlen : (writeOptField l obs v).length = obs.length :=
    writeOptField_length l obs v hbnd
  rw [readFieldRW_head l ro base (writeOptField l obs v) rest (by omega) hoff]
  exact readOptField_writeOptField_same l obs v hbnd

/-- Writing field `l1` to the head region preserves any disjoint field `l2` in the same region. -/
theorem readFieldRW_writeFieldRW_head_disjoint {α β : Type}
    (l1 : FieldLens α) (l2 : FieldLens β)
    (ro : List ReadRegion) (base : BitVec 64) (obs : List (Option (BitVec 8)))
    (rest : List RWRegion) (v : α)
    (h1 : l1.off + l1.width.bytes ≤ obs.length)
    (h1off : l1.off < 2 ^ 64)
    (h2 : l2.off + l2.width.bytes ≤ obs.length)
    (h2off : l2.off < 2 ^ 64)
    (hdisj : l1.span.disjoint l2.span = true) :
    (writeFieldRW l1 ((base, obs) :: rest) base v).bind (fun rw' => readFieldRW l2 ro rw' base) =
      readFieldRW l2 ro ((base, obs) :: rest) base := by
  rw [writeFieldRW_head l1 base obs rest v h1 h1off, Option.bind_some]
  have hlen : (writeOptField l1 obs v).length = obs.length :=
    writeOptField_length l1 obs v h1
  rw [readFieldRW_head l2 ro base (writeOptField l1 obs v) rest (by omega) h2off,
    readFieldRW_head l2 ro base obs rest h2 h2off]
  exact readOptField_writeOptField_disjoint l1 l2 obs v h1 hdisj

/-- Writing to the head region leaves all tail regions untouched and preserves the head buffer
    length. -/
theorem writeFieldRW_head_preserves_tail {α : Type} (l : FieldLens α)
    (base : BitVec 64) (obs : List (Option (BitVec 8)))
    (rest : List RWRegion) (v : α)
    (hbnd : l.off + l.width.bytes ≤ obs.length)
    (hoff : l.off < 2 ^ 64) :
    ∃ obs', writeFieldRW l ((base, obs) :: rest) base v = some ((base, obs') :: rest) ∧
      obs'.length = obs.length :=
  ⟨writeOptField l obs v,
    writeFieldRW_head l base obs rest v hbnd hoff,
    writeOptField_length l obs v hbnd⟩

/-- Writing field `l1` to the head region preserves any read `l2` that misses the head region. -/
theorem readFieldRW_writeFieldRW_head_preserves_other {α β : Type}
    (l1 : FieldLens α) (l2 : FieldLens β)
    (ro : List ReadRegion) (b1 : BitVec 64) (obs1 : List (Option (BitVec 8)))
    (rest : List RWRegion) (base2 : BitVec 64) (v : α)
    (h1 : l1.off + l1.width.bytes ≤ obs1.length)
    (h1off : l1.off < 2 ^ 64)
    (hmiss : ¬ ((base2 + BitVec.ofNat 64 l2.off - b1).toNat + l2.width.bytes ≤ obs1.length)) :
    (writeFieldRW l1 ((b1, obs1) :: rest) b1 v).bind (fun rw' => readFieldRW l2 ro rw' base2) =
      readFieldRW l2 ro ((b1, obs1) :: rest) base2 := by
  rw [writeFieldRW_head l1 b1 obs1 rest v h1 h1off, Option.bind_some]
  have hlen : (writeOptField l1 obs1 v).length = obs1.length :=
    writeOptField_length l1 obs1 v h1
  rw [readFieldRW_cons_miss l2 ro b1 (writeOptField l1 obs1 v) rest base2 (by omega),
    readFieldRW_cons_miss l2 ro b1 obs1 rest base2 hmiss]

/-! ## Typed `StructCodec` & `SepProp` Bridge (`structOwn`) -/

/-- A verified fixed-size serializer/deserializer for a high-level struct `S` into optional bytes
    (supporting padding or partially-initialized slots via `none`). -/
structure StructCodec (S : Type) where
  size : Nat
  decode : List (Option (BitVec 8)) → Option S
  encode : S → List (Option (BitVec 8))
  encode_len : ∀ s, (encode s).length = size
  decode_encode : ∀ s, decode (encode s) = some s

/-- Lift a fully-initialized byte-list codec into a `StructCodec` over `List (Option (BitVec 8))`. -/
@[expose] def StructCodec.ofBytes {S : Type} (size : Nat)
    (decode : List (BitVec 8) → Option S) (encode : S → List (BitVec 8))
    (encode_len : ∀ s, (encode s).length = size)
    (decode_encode : ∀ s, decode (encode s) = some s) : StructCodec S where
  size := size
  decode := fun obs => (readOptBytes obs).bind decode
  encode := fun s => (encode s).map some
  encode_len := fun s => by simp [encode_len s]
  decode_encode := fun s => by simp [readOptBytes_map_some, decode_encode s]

/-- Exclusive separation-logic ownership of a struct `s : S` at `base`, backed directly by
    `VDec.Extract.rwBytesOwn`. -/
@[expose] def structOwn {S : Type} (c : StructCodec S) (base : BitVec 64) (s : S) :
    Carbon.SepProp :=
  rwBytesOwn base (c.encode s)

theorem structOwn_eq_rwBytesOwn {S : Type} (c : StructCodec S) (base : BitVec 64) (s : S) :
    structOwn c base s = rwBytesOwn base (c.encode s) := rfl

/-- Construct `structOwn` from full `ptsTo` ownership when every encoded byte is initialized. -/
theorem structOwn_of_ptsTo {S : Type} (c : StructCodec S) (base : BitVec 64) (s : S)
    (bs : List (BitVec 8)) (h : c.encode s = bs.map some) :
    ptsTo base .full bs ⊢ structOwn c base s := by
  rw [structOwn, h]
  exact ptsTo_to_rwBytesOwn base bs

/-- Recover full `ptsTo` ownership from `structOwn` when every encoded byte is initialized. -/
theorem ptsTo_of_structOwn {S : Type} (c : StructCodec S) (base : BitVec 64) (s : S)
    (bs : List (BitVec 8)) (h : c.encode s = bs.map some) :
    structOwn c base s ⊢ ptsTo base .full bs := by
  rw [structOwn, h]
  exact rwBytesOwn_to_ptsTo base bs

/-- Package `structOwn` as a singleton `rwRegionsOwn` state for `VDec.Extract.StateSound`. -/
theorem structOwn_to_rwRegionsOwn_singleton {S : Type} (c : StructCodec S)
    (base : BitVec 64) (s : S) :
    structOwn c base s ⊢ rwRegionsOwn [(base, c.encode s)] := by
  change rwBytesOwn base (c.encode s) ⊢ rwBytesOwn base (c.encode s) ∗ emp
  sep_perm

/-- Unpack a singleton `rwRegionsOwn` state back into `structOwn`. -/
theorem rwRegionsOwn_singleton_to_structOwn {S : Type} (c : StructCodec S)
    (base : BitVec 64) (s : S) :
    rwRegionsOwn [(base, c.encode s)] ⊢ structOwn c base s := by
  change rwBytesOwn base (c.encode s) ∗ emp ⊢ rwBytesOwn base (c.encode s)
  sep_perm

/-! ## Typed Slice Views (`ByteSlice`, `U32Slice`, `U64Slice`) -/

/-- A typed view of `len` contiguous 8-bit elements rooted at `base`. -/
structure ByteSlice where
  base : BitVec 64
  len : Nat
  deriving DecidableEq, Repr, Inhabited

/-- A typed view of `len` contiguous little-endian 32-bit elements rooted at `base`. -/
structure U32Slice where
  base : BitVec 64
  len : Nat
  deriving DecidableEq, Repr, Inhabited

/-- A typed view of `len` contiguous little-endian 64-bit elements rooted at `base`. -/
structure U64Slice where
  base : BitVec 64
  len : Nat
  deriving DecidableEq, Repr, Inhabited

@[expose] def ByteSlice.byteLen (s : ByteSlice) : Nat := s.len
@[expose] def U32Slice.byteLen (s : U32Slice) : Nat := 4 * s.len
@[expose] def U64Slice.byteLen (s : U64Slice) : Nat := 8 * s.len

@[expose] def ByteSlice.elemLens (i : Nat) : FieldLens (BitVec 8) := FieldLens.u8 i
@[expose] def U32Slice.elemLens (i : Nat) : FieldLens (BitVec 32) := FieldLens.u32 (4 * i)
@[expose] def U64Slice.elemLens (i : Nat) : FieldLens (BitVec 64) := FieldLens.u64 (8 * i)

/-! ### 8-Bit Slice Operations & Framing -/

@[expose] def readElem8 (obs : List (Option (BitVec 8))) (i : Nat) : Option (BitVec 8) :=
  readOptField (FieldLens.u8 i) obs

@[expose] def writeElem8 (obs : List (Option (BitVec 8))) (i : Nat) (v : BitVec 8) :
    List (Option (BitVec 8)) :=
  writeOptField (FieldLens.u8 i) obs v

@[expose] def readElem8RW (ro : List ReadRegion) (rw : List RWRegion) (base : BitVec 64) (i : Nat) :
    Option (BitVec 8) :=
  readFieldRW (FieldLens.u8 i) ro rw base

@[expose] def writeElem8RW (rw : List RWRegion) (base : BitVec 64) (i : Nat) (v : BitVec 8) :
    Option (List RWRegion) :=
  writeFieldRW (FieldLens.u8 i) rw base v

theorem writeElem8_length (obs : List (Option (BitVec 8))) (i : Nat) (v : BitVec 8)
    (hi : i + 1 ≤ obs.length) : (writeElem8 obs i v).length = obs.length :=
  writeOptField_length (FieldLens.u8 i) obs v hi

theorem readElem8_writeElem8_same (obs : List (Option (BitVec 8))) (i : Nat) (v : BitVec 8)
    (hi : i + 1 ≤ obs.length) : readElem8 (writeElem8 obs i v) i = some v :=
  readOptField_writeOptField_same (FieldLens.u8 i) obs v hi

theorem readElem8_writeElem8_ne (obs : List (Option (BitVec 8))) (i j : Nat) (v : BitVec 8)
    (hi : i + 1 ≤ obs.length) (hne : i ≠ j) :
    readElem8 (writeElem8 obs i v) j = readElem8 obs j :=
  readOptField_writeOptField_disjoint (FieldLens.u8 i) (FieldLens.u8 j) obs v hi
    ((ByteSpan.disjoint_iff _ _).mpr (by dsimp [FieldLens.span, FieldLens.u8]; omega))

theorem readElem8RW_head (ro : List ReadRegion) (base : BitVec 64) (obs : List (Option (BitVec 8)))
    (rest : List RWRegion) (i : Nat) (hi : i + 1 ≤ obs.length) (hoff : i < 2 ^ 64) :
    readElem8RW ro ((base, obs) :: rest) base i = readElem8 obs i :=
  readFieldRW_head (FieldLens.u8 i) ro base obs rest hi hoff

theorem writeElem8RW_head (base : BitVec 64) (obs : List (Option (BitVec 8))) (rest : List RWRegion)
    (i : Nat) (v : BitVec 8) (hi : i + 1 ≤ obs.length) (hoff : i < 2 ^ 64) :
    writeElem8RW ((base, obs) :: rest) base i v = some ((base, writeElem8 obs i v) :: rest) :=
  writeFieldRW_head (FieldLens.u8 i) base obs rest v hi hoff

theorem readElem8RW_writeElem8RW_head_same (ro : List ReadRegion) (base : BitVec 64)
    (obs : List (Option (BitVec 8))) (rest : List RWRegion) (i : Nat) (v : BitVec 8)
    (hi : i + 1 ≤ obs.length) (hoff : i < 2 ^ 64) :
    (writeElem8RW ((base, obs) :: rest) base i v).bind (readElem8RW ro · base i) = some v :=
  readFieldRW_writeFieldRW_head_same (FieldLens.u8 i) ro base obs rest v hi hoff

theorem readElem8RW_writeElem8RW_head_ne (ro : List ReadRegion) (base : BitVec 64)
    (obs : List (Option (BitVec 8))) (rest : List RWRegion) (i j : Nat) (v : BitVec 8)
    (hi : i + 1 ≤ obs.length) (hioff : i < 2 ^ 64)
    (hj : j + 1 ≤ obs.length) (hjoff : j < 2 ^ 64) (hne : i ≠ j) :
    (writeElem8RW ((base, obs) :: rest) base i v).bind (readElem8RW ro · base j) =
      readElem8RW ro ((base, obs) :: rest) base j :=
  readFieldRW_writeFieldRW_head_disjoint (FieldLens.u8 i) (FieldLens.u8 j) ro base obs rest v
    hi hioff hj hjoff
    ((ByteSpan.disjoint_iff _ _).mpr (by dsimp [FieldLens.span, FieldLens.u8]; omega))

/-! ### 32-Bit Slice Operations & Framing -/

@[expose] def readElem32 (obs : List (Option (BitVec 8))) (i : Nat) : Option (BitVec 32) :=
  readOptField (FieldLens.u32 (4 * i)) obs

@[expose] def writeElem32 (obs : List (Option (BitVec 8))) (i : Nat) (v : BitVec 32) :
    List (Option (BitVec 8)) :=
  writeOptField (FieldLens.u32 (4 * i)) obs v

@[expose] def readElem32RW (ro : List ReadRegion) (rw : List RWRegion) (base : BitVec 64)
    (i : Nat) : Option (BitVec 32) :=
  readFieldRW (FieldLens.u32 (4 * i)) ro rw base

@[expose] def writeElem32RW (rw : List RWRegion) (base : BitVec 64) (i : Nat) (v : BitVec 32) :
    Option (List RWRegion) :=
  writeFieldRW (FieldLens.u32 (4 * i)) rw base v

theorem writeElem32_length (obs : List (Option (BitVec 8))) (i : Nat) (v : BitVec 32)
    (hi : 4 * i + 4 ≤ obs.length) : (writeElem32 obs i v).length = obs.length :=
  writeOptField_length (FieldLens.u32 (4 * i)) obs v hi

theorem readElem32_writeElem32_same (obs : List (Option (BitVec 8))) (i : Nat) (v : BitVec 32)
    (hi : 4 * i + 4 ≤ obs.length) : readElem32 (writeElem32 obs i v) i = some v :=
  readOptField_writeOptField_same (FieldLens.u32 (4 * i)) obs v hi

theorem readElem32_writeElem32_ne (obs : List (Option (BitVec 8))) (i j : Nat) (v : BitVec 32)
    (hi : 4 * i + 4 ≤ obs.length) (hne : i ≠ j) :
    readElem32 (writeElem32 obs i v) j = readElem32 obs j :=
  readOptField_writeOptField_disjoint (FieldLens.u32 (4 * i)) (FieldLens.u32 (4 * j)) obs v hi
    ((ByteSpan.disjoint_iff _ _).mpr (by dsimp [FieldLens.span, FieldLens.u32]; omega))

theorem readElem32RW_head (ro : List ReadRegion) (base : BitVec 64)
    (obs : List (Option (BitVec 8))) (rest : List RWRegion) (i : Nat)
    (hi : 4 * i + 4 ≤ obs.length) (hoff : 4 * i < 2 ^ 64) :
    readElem32RW ro ((base, obs) :: rest) base i = readElem32 obs i :=
  readFieldRW_head (FieldLens.u32 (4 * i)) ro base obs rest hi hoff

theorem writeElem32RW_head (base : BitVec 64) (obs : List (Option (BitVec 8)))
    (rest : List RWRegion) (i : Nat) (v : BitVec 32)
    (hi : 4 * i + 4 ≤ obs.length) (hoff : 4 * i < 2 ^ 64) :
    writeElem32RW ((base, obs) :: rest) base i v = some ((base, writeElem32 obs i v) :: rest) :=
  writeFieldRW_head (FieldLens.u32 (4 * i)) base obs rest v hi hoff

theorem readElem32RW_writeElem32RW_head_same (ro : List ReadRegion) (base : BitVec 64)
    (obs : List (Option (BitVec 8))) (rest : List RWRegion) (i : Nat) (v : BitVec 32)
    (hi : 4 * i + 4 ≤ obs.length) (hoff : 4 * i < 2 ^ 64) :
    (writeElem32RW ((base, obs) :: rest) base i v).bind (readElem32RW ro · base i) = some v :=
  readFieldRW_writeFieldRW_head_same (FieldLens.u32 (4 * i)) ro base obs rest v hi hoff

theorem readElem32RW_writeElem32RW_head_ne (ro : List ReadRegion) (base : BitVec 64)
    (obs : List (Option (BitVec 8))) (rest : List RWRegion) (i j : Nat) (v : BitVec 32)
    (hi : 4 * i + 4 ≤ obs.length) (hioff : 4 * i < 2 ^ 64)
    (hj : 4 * j + 4 ≤ obs.length) (hjoff : 4 * j < 2 ^ 64) (hne : i ≠ j) :
    (writeElem32RW ((base, obs) :: rest) base i v).bind (readElem32RW ro · base j) =
      readElem32RW ro ((base, obs) :: rest) base j :=
  readFieldRW_writeFieldRW_head_disjoint (FieldLens.u32 (4 * i)) (FieldLens.u32 (4 * j))
    ro base obs rest v hi hioff hj hjoff
    ((ByteSpan.disjoint_iff _ _).mpr (by dsimp [FieldLens.span, FieldLens.u32]; omega))

/-! ### 64-Bit Slice Operations & Framing -/

@[expose] def readElem64 (obs : List (Option (BitVec 8))) (i : Nat) : Option (BitVec 64) :=
  readOptField (FieldLens.u64 (8 * i)) obs

@[expose] def writeElem64 (obs : List (Option (BitVec 8))) (i : Nat) (v : BitVec 64) :
    List (Option (BitVec 8)) :=
  writeOptField (FieldLens.u64 (8 * i)) obs v

@[expose] def readElem64RW (ro : List ReadRegion) (rw : List RWRegion) (base : BitVec 64)
    (i : Nat) : Option (BitVec 64) :=
  readFieldRW (FieldLens.u64 (8 * i)) ro rw base

@[expose] def writeElem64RW (rw : List RWRegion) (base : BitVec 64) (i : Nat) (v : BitVec 64) :
    Option (List RWRegion) :=
  writeFieldRW (FieldLens.u64 (8 * i)) rw base v

theorem writeElem64_length (obs : List (Option (BitVec 8))) (i : Nat) (v : BitVec 64)
    (hi : 8 * i + 8 ≤ obs.length) : (writeElem64 obs i v).length = obs.length :=
  writeOptField_length (FieldLens.u64 (8 * i)) obs v hi

theorem readElem64_writeElem64_same (obs : List (Option (BitVec 8))) (i : Nat) (v : BitVec 64)
    (hi : 8 * i + 8 ≤ obs.length) : readElem64 (writeElem64 obs i v) i = some v :=
  readOptField_writeOptField_same (FieldLens.u64 (8 * i)) obs v hi

theorem readElem64_writeElem64_ne (obs : List (Option (BitVec 8))) (i j : Nat) (v : BitVec 64)
    (hi : 8 * i + 8 ≤ obs.length) (hne : i ≠ j) :
    readElem64 (writeElem64 obs i v) j = readElem64 obs j :=
  readOptField_writeOptField_disjoint (FieldLens.u64 (8 * i)) (FieldLens.u64 (8 * j)) obs v hi
    ((ByteSpan.disjoint_iff _ _).mpr (by dsimp [FieldLens.span, FieldLens.u64]; omega))

theorem readElem64RW_head (ro : List ReadRegion) (base : BitVec 64)
    (obs : List (Option (BitVec 8))) (rest : List RWRegion) (i : Nat)
    (hi : 8 * i + 8 ≤ obs.length) (hoff : 8 * i < 2 ^ 64) :
    readElem64RW ro ((base, obs) :: rest) base i = readElem64 obs i :=
  readFieldRW_head (FieldLens.u64 (8 * i)) ro base obs rest hi hoff

theorem writeElem64RW_head (base : BitVec 64) (obs : List (Option (BitVec 8)))
    (rest : List RWRegion) (i : Nat) (v : BitVec 64)
    (hi : 8 * i + 8 ≤ obs.length) (hoff : 8 * i < 2 ^ 64) :
    writeElem64RW ((base, obs) :: rest) base i v = some ((base, writeElem64 obs i v) :: rest) :=
  writeFieldRW_head (FieldLens.u64 (8 * i)) base obs rest v hi hoff

theorem readElem64RW_writeElem64RW_head_same (ro : List ReadRegion) (base : BitVec 64)
    (obs : List (Option (BitVec 8))) (rest : List RWRegion) (i : Nat) (v : BitVec 64)
    (hi : 8 * i + 8 ≤ obs.length) (hoff : 8 * i < 2 ^ 64) :
    (writeElem64RW ((base, obs) :: rest) base i v).bind (readElem64RW ro · base i) = some v :=
  readFieldRW_writeFieldRW_head_same (FieldLens.u64 (8 * i)) ro base obs rest v hi hoff

theorem readElem64RW_writeElem64RW_head_ne (ro : List ReadRegion) (base : BitVec 64)
    (obs : List (Option (BitVec 8))) (rest : List RWRegion) (i j : Nat) (v : BitVec 64)
    (hi : 8 * i + 8 ≤ obs.length) (hioff : 8 * i < 2 ^ 64)
    (hj : 8 * j + 8 ≤ obs.length) (hjoff : 8 * j < 2 ^ 64) (hne : i ≠ j) :
    (writeElem64RW ((base, obs) :: rest) base i v).bind (readElem64RW ro · base j) =
      readElem64RW ro ((base, obs) :: rest) base j :=
  readFieldRW_writeFieldRW_head_disjoint (FieldLens.u64 (8 * i)) (FieldLens.u64 (8 * j))
    ro base obs rest v hi hioff hj hjoff
    ((ByteSpan.disjoint_iff _ _).mpr (by dsimp [FieldLens.span, FieldLens.u64]; omega))

/-! ## Sorted Struct Schemas (`O(F)` Disjointness & Linear `StructCodec` Patches) -/

/-- `O(F)` decidable checker verifying that a list of byte spans is sorted, non-empty (`size > 0`),
    pairwise non-overlapping (`s_i.off + s_i.size ≤ s_{i+1}.off`), starts at or after `minOff`,
    and fits entirely within `totalSize`. -/
@[expose] def ByteSpan.sortedNonOverlappingFrom (minOff totalSize : Nat) : List ByteSpan → Bool
  | [] => Nat.ble minOff totalSize
  | s :: rest =>
    Nat.ble minOff s.off && Nat.ble 1 s.size && Nat.ble (s.off + s.size) totalSize &&
      ByteSpan.sortedNonOverlappingFrom (s.off + s.size) totalSize rest

/-- A struct's sorted field-span layout and total byte size, enabling a single `O(F)`
    `isSortedNonOverlapping` check instead of `O(F²)` pairwise disjointness proofs. -/
structure StructSchema where
  spans : List ByteSpan
  size : Nat
  deriving DecidableEq, Repr, Inhabited

/-- `O(F)` decidable check that every span in `schema.spans` has `size > 0`, adjacent spans satisfy
    `s_i.off + s_i.size ≤ s_{i+1}.off`, and every span fits within `schema.size`. -/
@[expose] def StructSchema.isSortedNonOverlapping (schema : StructSchema) : Bool :=
  ByteSpan.sortedNonOverlappingFrom 0 schema.size schema.spans

private theorem sortedNonOverlappingFrom_bounds {minOff totalSize : Nat} {xs : List ByteSpan}
    (h : ByteSpan.sortedNonOverlappingFrom minOff totalSize xs = true)
    {i : Nat} (hi : i < xs.length) :
    minOff ≤ (xs[i]'hi).off ∧ 0 < (xs[i]'hi).size ∧
      (xs[i]'hi).off + (xs[i]'hi).size ≤ totalSize := by
  induction xs generalizing minOff i with
  | nil => cases hi
  | cons s rest ih =>
    simp only [ByteSpan.sortedNonOverlappingFrom, Bool.and_eq_true, Nat.ble_eq] at h
    rcases h with ⟨⟨⟨hmin, hpos⟩, hfit⟩, hrest⟩
    cases i with
    | zero =>
      simp only [List.getElem_cons_zero]
      exact ⟨hmin, by omega, hfit⟩
    | succ i' =>
      simp only [List.getElem_cons_succ]
      have hsub := ih hrest (Nat.lt_of_succ_lt_succ hi)
      exact ⟨by omega, hsub.2.1, hsub.2.2⟩

private theorem sortedNonOverlappingFrom_lt_le {minOff totalSize : Nat} {xs : List ByteSpan}
    (h : ByteSpan.sortedNonOverlappingFrom minOff totalSize xs = true)
    {i j : Nat} (hi : i < xs.length) (hj : j < xs.length) (hij : i < j) :
    (xs[i]'hi).off + (xs[i]'hi).size ≤ (xs[j]'hj).off := by
  induction xs generalizing minOff i j with
  | nil => cases hi
  | cons s rest ih =>
    simp only [ByteSpan.sortedNonOverlappingFrom, Bool.and_eq_true, Nat.ble_eq] at h
    rcases h with ⟨⟨⟨_, _⟩, _⟩, hrest⟩
    cases j with
    | zero => omega
    | succ j' =>
      cases i with
      | zero =>
        exact (sortedNonOverlappingFrom_bounds hrest (Nat.lt_of_succ_lt_succ hj)).1
      | succ i' =>
        exact ih hrest (Nat.lt_of_succ_lt_succ hi) (Nat.lt_of_succ_lt_succ hj)
          (Nat.lt_of_succ_lt_succ hij)

/-- Every span in a valid `StructSchema` fits inside `schema.size`. -/
theorem StructSchema.within_of_lt (schema : StructSchema)
    (h : schema.isSortedNonOverlapping = true)
    {i : Nat} (hi : i < schema.spans.length) :
    (schema.spans[i]'hi).off + (schema.spans[i]'hi).size ≤ schema.size :=
  (sortedNonOverlappingFrom_bounds h hi).2.2

/-- Every span in a valid `StructSchema` has strictly positive byte width. -/
theorem StructSchema.pos_of_lt (schema : StructSchema)
    (h : schema.isSortedNonOverlapping = true)
    {i : Nat} (hi : i < schema.spans.length) :
    0 < (schema.spans[i]'hi).size :=
  (sortedNonOverlappingFrom_bounds h hi).2.1

/-- Proved-once `O(F)` disjointness: any two distinct indices `i ≠ j` in a valid `StructSchema`
    have disjoint byte spans. -/
theorem StructSchema.disjoint_of_ne (schema : StructSchema)
    (h : schema.isSortedNonOverlapping = true)
    {i j : Nat} (hi : i < schema.spans.length) (hj : j < schema.spans.length)
    (hne : i ≠ j) :
    (schema.spans[i]'hi).disjoint (schema.spans[j]'hj) = true := by
  rcases Nat.lt_or_gt_of_ne hne with hij | hji
  · exact ByteSpan.disjoint_of_le_left (sortedNonOverlappingFrom_lt_le h hi hj hij)
  · exact ByteSpan.disjoint_of_le_right (sortedNonOverlappingFrom_lt_le h hj hi hji)

/-- Single-buffer field framing derived from a valid `StructSchema`: writing field `l2` at schema
    index `j` preserves reading field `l1` at any distinct schema index `i ≠ j`. -/
theorem readOptField_writeOptField_of_schema_ne {α β : Type}
    (schema : StructSchema) (hschema : schema.isSortedNonOverlapping = true)
    (l1 : FieldLens α) (l2 : FieldLens β)
    {i j : Nat} (hi : i < schema.spans.length) (hj : j < schema.spans.length)
    (hspan1 : l1.span = schema.spans[i]'hi)
    (hspan2 : l2.span = schema.spans[j]'hj)
    (hne : i ≠ j)
    (obs : List (Option (BitVec 8))) (v : β)
    (hsize : schema.size ≤ obs.length) :
    readOptField l1 (writeOptField l2 obs v) = readOptField l1 obs := by
  have h2 := StructSchema.within_of_lt schema hschema hj
  rw [← hspan2] at h2
  have hdisj := StructSchema.disjoint_of_ne schema hschema hj hi hne.symm
  rw [← hspan2, ← hspan1] at hdisj
  exact readOptField_writeOptField_disjoint l2 l1 obs v (Nat.le_trans h2 hsize) hdisj

/-- Multi-region field framing derived from a valid `StructSchema`: writing field `l2` at schema
    index `j` into the head region preserves reading field `l1` at any distinct schema index `i ≠ j`,
    eliminating `O(F²)` pairwise `decide` theorems. -/
theorem readFieldRW_writeFieldRW_of_schema_ne {α β : Type}
    (schema : StructSchema) (hschema : schema.isSortedNonOverlapping = true)
    (l1 : FieldLens α) (l2 : FieldLens β)
    {i j : Nat} (hi : i < schema.spans.length) (hj : j < schema.spans.length)
    (hspan1 : l1.span = schema.spans[i]'hi)
    (hspan2 : l2.span = schema.spans[j]'hj)
    (hne : i ≠ j)
    (ro : List ReadRegion) (base : BitVec 64) (obs : List (Option (BitVec 8)))
    (rest : List RWRegion) (v : β)
    (hsize : schema.size ≤ obs.length)
    (hsz64 : schema.size < 2 ^ 64) :
    (writeFieldRW l2 ((base, obs) :: rest) base v).bind (fun rw' => readFieldRW l1 ro rw' base) =
      readFieldRW l1 ro ((base, obs) :: rest) base := by
  have h1 := StructSchema.within_of_lt schema hschema hi
  have h2 := StructSchema.within_of_lt schema hschema hj
  rw [← hspan1] at h1
  rw [← hspan2] at h2
  have hdisj := StructSchema.disjoint_of_ne schema hschema hj hi hne.symm
  rw [← hspan2, ← hspan1] at hdisj
  exact readFieldRW_writeFieldRW_head_disjoint l2 l1 ro base obs rest v
    (Nat.le_trans h2 hsize) (by dsimp [FieldLens.span] at h2; omega)
    (Nat.le_trans h1 hsize) (by dsimp [FieldLens.span] at h1; omega)
    hdisj

/-- A length-certified byte patch at offset `off`, whose `span` is independent of the payload value
    so `ps.map FieldPatch.span = schema.spans` holds by `rfl` for `O(F)` `StructCodec` proofs. -/
structure FieldPatch where
  off : Nat
  size : Nat
  bytes : List (BitVec 8)
  bytes_len : bytes.length = size

/-- Construct a `FieldPatch` from a `FieldLens` and typed value. -/
@[expose] def FieldPatch.ofLens {α : Type} (l : FieldLens α) (v : α) : FieldPatch where
  off := l.off
  size := l.width.bytes
  bytes := l.encode v
  bytes_len := l.encode_len v

/-- Byte span covered by a `FieldPatch`. -/
@[expose] def FieldPatch.span (p : FieldPatch) : ByteSpan := ⟨p.off, p.size⟩

/-- Sequentially apply a list of field patches to an optional-byte buffer. -/
@[expose] def writeOptPatches (obs : List (Option (BitVec 8))) :
    List FieldPatch → List (Option (BitVec 8))
  | [] => obs
  | p :: rest => writeOptPatches (writeOptSlice obs p.off (p.bytes.map some)) rest

private theorem writeOptPatches_length_from {minOff totalSize : Nat}
    (obs : List (Option (BitVec 8))) (ps : List FieldPatch)
    (h : ByteSpan.sortedNonOverlappingFrom minOff totalSize (ps.map FieldPatch.span) = true)
    (hsize : totalSize ≤ obs.length) :
    (writeOptPatches obs ps).length = obs.length := by
  induction ps generalizing minOff obs with
  | nil => rfl
  | cons p rest ih =>
    simp only [List.map_cons, ByteSpan.sortedNonOverlappingFrom, Bool.and_eq_true,
      Nat.ble_eq] at h
    rcases h with ⟨⟨⟨_, _⟩, hfit⟩, hrest⟩
    have hplen : (p.bytes.map some).length = p.size := by rw [List.length_map, p.bytes_len]
    have hlen : (writeOptSlice obs p.off (p.bytes.map some)).length = obs.length :=
      writeOptSlice_length (by rw [hplen]; exact Nat.le_trans hfit hsize)
    simp only [writeOptPatches]
    exact (ih (writeOptSlice obs p.off (p.bytes.map some)) hrest (by rw [hlen]; exact hsize)).trans hlen

/-- Applying a schema-validated patch list preserves buffer length. -/
theorem writeOptPatches_length (obs : List (Option (BitVec 8))) (ps : List FieldPatch)
    (schema : StructSchema)
    (hschema : schema.isSortedNonOverlapping = true)
    (hspans : ps.map FieldPatch.span = schema.spans)
    (hsize : schema.size ≤ obs.length) :
    (writeOptPatches obs ps).length = obs.length := by
  apply writeOptPatches_length_from obs ps (minOff := 0) (totalSize := schema.size)
  · rw [hspans]; exact hschema
  · exact hsize

private theorem readOptField_writeOptSlice_of_le {α : Type} (l : FieldLens α)
    (obs : List (Option (BitVec 8))) (p : FieldPatch)
    (hp : p.off + p.size ≤ obs.length)
    (hle : l.off + l.width.bytes ≤ p.off) :
    readOptField l (writeOptSlice obs p.off (p.bytes.map some)) = readOptField l obs := by
  have hplen : (p.bytes.map some).length = p.size := by rw [List.length_map, p.bytes_len]
  have hlen : (writeOptSlice obs p.off (p.bytes.map some)).length = obs.length :=
    writeOptSlice_length (by rw [hplen]; exact hp)
  unfold readOptField
  rw [hlen]
  split
  · rw [readOptSlice_writeOptSlice_disjoint obs (p.bytes.map some) p.off l.off l.width.bytes
      (by rw [hplen]; exact hp) (Or.inr hle)]
  · rfl

private theorem readOptField_writeOptPatches_disjoint_of_le {α : Type}
    {minOff totalSize : Nat} (obs : List (Option (BitVec 8))) (ps : List FieldPatch)
    (h : ByteSpan.sortedNonOverlappingFrom minOff totalSize (ps.map FieldPatch.span) = true)
    (hsize : totalSize ≤ obs.length)
    (l : FieldLens α) (hle : l.off + l.width.bytes ≤ minOff) :
    readOptField l (writeOptPatches obs ps) = readOptField l obs := by
  induction ps generalizing minOff obs with
  | nil => rfl
  | cons p rest ih =>
    simp only [List.map_cons, ByteSpan.sortedNonOverlappingFrom, Bool.and_eq_true,
      Nat.ble_eq] at h
    rcases h with ⟨⟨⟨hmin, _⟩, hfit⟩, hrest⟩
    have hplen : (p.bytes.map some).length = p.size := by rw [List.length_map, p.bytes_len]
    have hlen : (writeOptSlice obs p.off (p.bytes.map some)).length = obs.length :=
      writeOptSlice_length (by rw [hplen]; exact Nat.le_trans hfit hsize)
    simp only [writeOptPatches]
    rw [ih (writeOptSlice obs p.off (p.bytes.map some)) hrest (by rw [hlen]; exact hsize)
      (by dsimp only [FieldPatch.span] at hmin ⊢; omega)]
    exact readOptField_writeOptSlice_of_le l obs p (Nat.le_trans hfit hsize)
      (by dsimp only [FieldPatch.span] at hmin ⊢; omega)

private theorem readOptField_writeOptPatches_at_from {α : Type}
    {minOff totalSize : Nat} (obs : List (Option (BitVec 8))) (ps : List FieldPatch)
    (h : ByteSpan.sortedNonOverlappingFrom minOff totalSize (ps.map FieldPatch.span) = true)
    (hsize : totalSize ≤ obs.length)
    (l : FieldLens α) (v : α)
    {i : Nat} (hi : i < ps.length)
    (hpi : ps[i]'hi = FieldPatch.ofLens l v) :
    readOptField l (writeOptPatches obs ps) = some v := by
  induction ps generalizing minOff obs i with
  | nil => cases hi
  | cons p rest ih =>
    simp only [List.map_cons, ByteSpan.sortedNonOverlappingFrom, Bool.and_eq_true,
      Nat.ble_eq] at h
    rcases h with ⟨⟨⟨_, _⟩, hfit⟩, hrest⟩
    have hplen : (p.bytes.map some).length = p.size := by rw [List.length_map, p.bytes_len]
    have hlen : (writeOptSlice obs p.off (p.bytes.map some)).length = obs.length :=
      writeOptSlice_length (by rw [hplen]; exact Nat.le_trans hfit hsize)
    cases i with
    | zero =>
      simp only [List.getElem_cons_zero] at hpi
      subst hpi
      simp only [writeOptPatches]
      rw [readOptField_writeOptPatches_disjoint_of_le
        (writeOptSlice obs (FieldPatch.ofLens l v).off ((FieldPatch.ofLens l v).bytes.map some))
        rest hrest (by rw [hlen]; exact hsize) l (Nat.le_refl _)]
      exact readOptField_writeOptField_same l obs v (Nat.le_trans hfit hsize)
    | succ i' =>
      simp only [List.getElem_cons_succ] at hpi
      simp only [writeOptPatches]
      exact ih (writeOptSlice obs p.off (p.bytes.map some)) hrest (by rw [hlen]; exact hsize)
        (Nat.lt_of_succ_lt_succ hi) hpi

/-- Proved-once `O(1)`-per-field readout from `writeOptPatches`: if `ps` matches a valid
    `StructSchema` and `ps[i] = FieldPatch.ofLens l v`, reading `l` recovers `some v` without
    quadratic pairwise rewrites. -/
theorem readOptField_writeOptPatches_at {α : Type}
    (obs : List (Option (BitVec 8))) (ps : List FieldPatch)
    (schema : StructSchema)
    (hschema : schema.isSortedNonOverlapping = true)
    (hspans : ps.map FieldPatch.span = schema.spans)
    (hsize : schema.size ≤ obs.length)
    (l : FieldLens α) (v : α)
    (i : Nat) (hi : i < ps.length)
    (hpi : ps[i]'hi = FieldPatch.ofLens l v) :
    readOptField l (writeOptPatches obs ps) = some v :=
  readOptField_writeOptPatches_at_from obs ps (minOff := 0) (totalSize := schema.size)
    (by rw [hspans]; exact hschema) hsize l v hi hpi

/-! ## Inline Fixed-Length Array Lenses (`ArrayLens`) -/

/-- An inline fixed-length typed array `T[count]` at byte offset `baseOff` inside a struct or
    memory region, with element stride `elemSize` matching `elemLens`. -/
structure ArrayLens (α : Type) where
  baseOff : Nat
  elemSize : Nat
  count : Nat
  elemLens : FieldLens α
  elemLens_off : elemLens.off = 0
  elemLens_size : elemLens.width.bytes = elemSize

/-- Total byte span `[baseOff, baseOff + count * elemSize)` occupied by an `ArrayLens`. -/
@[expose] def ArrayLens.totalSpan {α : Type} (arr : ArrayLens α) : ByteSpan :=
  ⟨arr.baseOff, arr.count * arr.elemSize⟩

/-- Element lens for index `idx` at byte offset `baseOff + idx * elemSize`. -/
@[expose] def ArrayLens.elemAt {α : Type} (arr : ArrayLens α) (idx : Nat) : FieldLens α where
  off := arr.baseOff + idx * arr.elemSize
  width := arr.elemLens.width
  decode := arr.elemLens.decode
  encode := arr.elemLens.encode
  encode_len := arr.elemLens.encode_len
  decode_encode := arr.elemLens.decode_encode

@[expose] def ArrayLens.u8 (baseOff count : Nat) : ArrayLens (BitVec 8) where
  baseOff := baseOff
  elemSize := 1
  count := count
  elemLens := FieldLens.u8 0
  elemLens_off := rfl
  elemLens_size := rfl

@[expose] def ArrayLens.u16 (baseOff count : Nat) : ArrayLens (BitVec 16) where
  baseOff := baseOff
  elemSize := 2
  count := count
  elemLens := FieldLens.u16 0
  elemLens_off := rfl
  elemLens_size := rfl

@[expose] def ArrayLens.u32 (baseOff count : Nat) : ArrayLens (BitVec 32) where
  baseOff := baseOff
  elemSize := 4
  count := count
  elemLens := FieldLens.u32 0
  elemLens_off := rfl
  elemLens_size := rfl

@[expose] def ArrayLens.u64 (baseOff count : Nat) : ArrayLens (BitVec 64) where
  baseOff := baseOff
  elemSize := 8
  count := count
  elemLens := FieldLens.u64 0
  elemLens_off := rfl
  elemLens_size := rfl

@[expose] def ArrayLens.i8 (baseOff count : Nat) : ArrayLens Int8 where
  baseOff := baseOff
  elemSize := 1
  count := count
  elemLens := FieldLens.i8 0
  elemLens_off := rfl
  elemLens_size := rfl

@[expose] def ArrayLens.i16 (baseOff count : Nat) : ArrayLens Int16 where
  baseOff := baseOff
  elemSize := 2
  count := count
  elemLens := FieldLens.i16 0
  elemLens_off := rfl
  elemLens_size := rfl

@[expose] def ArrayLens.i32 (baseOff count : Nat) : ArrayLens Int32 where
  baseOff := baseOff
  elemSize := 4
  count := count
  elemLens := FieldLens.i32 0
  elemLens_off := rfl
  elemLens_size := rfl

@[expose] def ArrayLens.i64 (baseOff count : Nat) : ArrayLens Int64 where
  baseOff := baseOff
  elemSize := 8
  count := count
  elemLens := FieldLens.i64 0
  elemLens_off := rfl
  elemLens_size := rfl

theorem ArrayLens.elemAt_span {α : Type} (arr : ArrayLens α) (idx : Nat) :
    (arr.elemAt idx).span = ⟨arr.baseOff + idx * arr.elemSize, arr.elemSize⟩ := by
  simp [ArrayLens.elemAt, FieldLens.span, arr.elemLens_size]

theorem ArrayLens.elemAt_within_totalSpan {α : Type} (arr : ArrayLens α) {idx : Nat}
    (hidx : idx < arr.count) :
    (arr.elemAt idx).off + (arr.elemAt idx).width.bytes ≤
      arr.totalSpan.off + arr.totalSpan.size := by
  dsimp only [ArrayLens.elemAt, ArrayLens.totalSpan]
  rw [arr.elemLens_size]
  have hmul : (idx + 1) * arr.elemSize ≤ arr.count * arr.elemSize :=
    Nat.mul_le_mul_right arr.elemSize (Nat.succ_le_of_lt hidx)
  rw [Nat.succ_mul] at hmul
  omega

theorem ArrayLens.elemAt_disjoint {α : Type} (arr : ArrayLens α) {i j : Nat} (hne : i ≠ j) :
    (arr.elemAt i).span.disjoint (arr.elemAt j).span = true := by
  rw [arr.elemAt_span, arr.elemAt_span]
  rcases Nat.lt_or_gt_of_ne hne with hij | hji
  · apply ByteSpan.disjoint_of_le_left
    have hmul : (i + 1) * arr.elemSize ≤ j * arr.elemSize :=
      Nat.mul_le_mul_right arr.elemSize (Nat.succ_le_of_lt hij)
    rw [Nat.succ_mul] at hmul
    dsimp only
    omega
  · apply ByteSpan.disjoint_of_le_right
    have hmul : (j + 1) * arr.elemSize ≤ i * arr.elemSize :=
      Nat.mul_le_mul_right arr.elemSize (Nat.succ_le_of_lt hji)
    rw [Nat.succ_mul] at hmul
    dsimp only
    omega

theorem ArrayLens.elemAt_disjoint_of_totalSpan_disjoint {α : Type} (arr : ArrayLens α)
    {idx : Nat} (hidx : idx < arr.count) {s : ByteSpan}
    (hdisj : arr.totalSpan.disjoint s = true) :
    (arr.elemAt idx).span.disjoint s = true := by
  have hwithin := arr.elemAt_within_totalSpan hidx
  have hd := (ByteSpan.disjoint_iff arr.totalSpan s).mp hdisj
  rw [ByteSpan.disjoint_iff]
  dsimp only [FieldLens.span, ArrayLens.elemAt, ArrayLens.totalSpan] at hwithin hd ⊢
  rcases hd with hleft | hright
  · exact Or.inl (by omega)
  · exact Or.inr (by omega)

/-- Bounds-checked single-buffer read of element `idx` through `ArrayLens`. -/
@[expose] def readOptElem {α : Type} (arr : ArrayLens α) (obs : List (Option (BitVec 8)))
    (idx : Nat) : Option α :=
  if idx < arr.count then readOptField (arr.elemAt idx) obs else none

/-- Bounds-checked single-buffer write of element `idx` through `ArrayLens`. -/
@[expose] def writeOptElem {α : Type} (arr : ArrayLens α) (obs : List (Option (BitVec 8)))
    (idx : Nat) (v : α) : Option (List (Option (BitVec 8))) :=
  if idx < arr.count then some (writeOptField (arr.elemAt idx) obs v) else none

/-- Bounds-checked multi-region read of element `idx` at `base + arr.baseOff + idx * arr.elemSize`. -/
@[expose] def readElemRW {α : Type} (arr : ArrayLens α)
    (ro : List ReadRegion) (rw : List RWRegion) (base : BitVec 64) (idx : Nat) : Option α :=
  if idx < arr.count then readFieldRW (arr.elemAt idx) ro rw base else none

/-- Bounds-checked multi-region write of element `idx` at `base + arr.baseOff + idx * arr.elemSize`. -/
@[expose] def writeElemRW {α : Type} (arr : ArrayLens α)
    (rw : List RWRegion) (base : BitVec 64) (idx : Nat) (v : α) : Option (List RWRegion) :=
  if idx < arr.count then writeFieldRW (arr.elemAt idx) rw base v else none

theorem readElemRW_of_lt {α : Type} (arr : ArrayLens α)
    (ro : List ReadRegion) (rw : List RWRegion) (base : BitVec 64) {idx : Nat}
    (hidx : idx < arr.count) :
    readElemRW arr ro rw base idx = readFieldRW (arr.elemAt idx) ro rw base := by
  simp [readElemRW, hidx]

theorem writeElemRW_of_lt {α : Type} (arr : ArrayLens α)
    (rw : List RWRegion) (base : BitVec 64) {idx : Nat} (v : α)
    (hidx : idx < arr.count) :
    writeElemRW arr rw base idx v = writeFieldRW (arr.elemAt idx) rw base v := by
  simp [writeElemRW, hidx]

theorem readElemRW_of_ge {α : Type} (arr : ArrayLens α)
    (ro : List ReadRegion) (rw : List RWRegion) (base : BitVec 64) {idx : Nat}
    (hge : arr.count ≤ idx) :
    readElemRW arr ro rw base idx = none := by
  simp [readElemRW, Nat.not_lt.mpr hge]

theorem writeElemRW_of_ge {α : Type} (arr : ArrayLens α)
    (rw : List RWRegion) (base : BitVec 64) {idx : Nat} (v : α)
    (hge : arr.count ≤ idx) :
    writeElemRW arr rw base idx v = none := by
  simp [writeElemRW, Nat.not_lt.mpr hge]

/-- Reading array element `idx` immediately after writing it recovers `some v`. -/
theorem readElemRW_writeElemRW_same {α : Type} (arr : ArrayLens α)
    (ro : List ReadRegion) (base : BitVec 64) (obs : List (Option (BitVec 8)))
    (rest : List RWRegion) {idx : Nat} (v : α)
    (hidx : idx < arr.count)
    (htotal : arr.totalSpan.off + arr.totalSpan.size ≤ obs.length)
    (htotal64 : arr.totalSpan.off + arr.totalSpan.size < 2 ^ 64) :
    (writeElemRW arr ((base, obs) :: rest) base idx v).bind (readElemRW arr ro · base idx) =
      some v := by
  have hwithin := arr.elemAt_within_totalSpan hidx
  simp only [writeElemRW_of_lt arr _ base v hidx, readElemRW_of_lt arr ro _ base hidx]
  exact readFieldRW_writeFieldRW_head_same (arr.elemAt idx) ro base obs rest v
    (Nat.le_trans hwithin htotal) (by omega)

/-- Writing array element `i` preserves reading any distinct array element `j ≠ i`. -/
theorem readElemRW_writeElemRW_ne {α : Type} (arr : ArrayLens α)
    (ro : List ReadRegion) (base : BitVec 64) (obs : List (Option (BitVec 8)))
    (rest : List RWRegion) {i j : Nat} (v : α)
    (hi : i < arr.count) (hj : j < arr.count) (hne : i ≠ j)
    (htotal : arr.totalSpan.off + arr.totalSpan.size ≤ obs.length)
    (htotal64 : arr.totalSpan.off + arr.totalSpan.size < 2 ^ 64) :
    (writeElemRW arr ((base, obs) :: rest) base i v).bind (readElemRW arr ro · base j) =
      readElemRW arr ro ((base, obs) :: rest) base j := by
  have hwi := arr.elemAt_within_totalSpan hi
  have hwj := arr.elemAt_within_totalSpan hj
  simp only [writeElemRW_of_lt arr _ base v hi, readElemRW_of_lt arr ro _ base hj]
  exact readFieldRW_writeFieldRW_head_disjoint (arr.elemAt i) (arr.elemAt j) ro base obs rest v
    (Nat.le_trans hwi htotal) (by omega)
    (Nat.le_trans hwj htotal) (by omega)
    (arr.elemAt_disjoint hne)

/-- Writing a scalar field `l` whose span is disjoint from `arr.totalSpan` preserves reading
    any in-bounds element `idx` of `arr`. -/
theorem readElemRW_writeFieldRW_disjoint {α β : Type} (arr : ArrayLens α) (l : FieldLens β)
    (ro : List ReadRegion) (base : BitVec 64) (obs : List (Option (BitVec 8)))
    (rest : List RWRegion) {idx : Nat} (v : β)
    (hidx : idx < arr.count)
    (hl : l.off + l.width.bytes ≤ obs.length)
    (hloff : l.off < 2 ^ 64)
    (htotal : arr.totalSpan.off + arr.totalSpan.size ≤ obs.length)
    (htotal64 : arr.totalSpan.off + arr.totalSpan.size < 2 ^ 64)
    (hdisj : arr.totalSpan.disjoint l.span = true) :
    (writeFieldRW l ((base, obs) :: rest) base v).bind (readElemRW arr ro · base idx) =
      readElemRW arr ro ((base, obs) :: rest) base idx := by
  have hw := arr.elemAt_within_totalSpan hidx
  have hd : l.span.disjoint (arr.elemAt idx).span = true := by
    rw [ByteSpan.disjoint_symm]
    exact arr.elemAt_disjoint_of_totalSpan_disjoint hidx hdisj
  simp only [readElemRW_of_lt arr ro _ base hidx]
  exact readFieldRW_writeFieldRW_head_disjoint l (arr.elemAt idx) ro base obs rest v
    hl hloff (Nat.le_trans hw htotal) (by omega) hd

/-- Writing an in-bounds array element `idx` preserves reading any scalar field `l` whose span is
    disjoint from `arr.totalSpan`. -/
theorem readFieldRW_writeElemRW_disjoint {α β : Type} (arr : ArrayLens α) (l : FieldLens β)
    (ro : List ReadRegion) (base : BitVec 64) (obs : List (Option (BitVec 8)))
    (rest : List RWRegion) {idx : Nat} (v : α)
    (hidx : idx < arr.count)
    (hl : l.off + l.width.bytes ≤ obs.length)
    (hloff : l.off < 2 ^ 64)
    (htotal : arr.totalSpan.off + arr.totalSpan.size ≤ obs.length)
    (htotal64 : arr.totalSpan.off + arr.totalSpan.size < 2 ^ 64)
    (hdisj : arr.totalSpan.disjoint l.span = true) :
    (writeElemRW arr ((base, obs) :: rest) base idx v).bind (fun rw' => readFieldRW l ro rw' base) =
      readFieldRW l ro ((base, obs) :: rest) base := by
  have hw := arr.elemAt_within_totalSpan hidx
  have hd : (arr.elemAt idx).span.disjoint l.span = true :=
    arr.elemAt_disjoint_of_totalSpan_disjoint hidx hdisj
  simp only [writeElemRW_of_lt arr _ base v hidx]
  exact readFieldRW_writeFieldRW_head_disjoint (arr.elemAt idx) l ro base obs rest v
    (Nat.le_trans hw htotal) (by omega) hl hloff hd

end VDec.High
