/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Extract.Pure
public meta import Lean

/-!
# Verified State-Passing Read-Write Functional Extractor over `LowIR` (`VDec.Extract.State`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**: Extends `VDec.Extract.Pure` with disjoint read-write memory regions (`RWRegion`),
  supporting initialized R+W buffers, uninitialized `ptsToUninit` slots, conditional writes,
  and partial initialization loops. Provides `evalStateOps`, `evalStateFuel`, `extractState`,
  `evalState`, pure buffer lemmas, and `O(1)`-kernel-step translation-validation tactics
  (`ir_state_blk_*`, `ir_state_extract_step`, `ir_state_extract_eq`).
-/

public section

set_option autoImplicit false

namespace VDec.Extract

open Arm64 Carbon VDec.IR

/-! ## Disjoint Read-Write Regions & Byte-Option Slices -/

/-- A read-write memory region: base address paired with byte-level optional initialization state.
    `some b` denotes an initialized byte (`ptsTo a .full [b]`); `none` denotes an uninitialized
    writable byte (`ptsToUninit a 1`). -/
abbrev RWRegion := BitVec 64 × List (Option (BitVec 8))

/-- Construct an initialized `RWRegion` from a concrete byte list. -/
@[expose] def RWRegion.init (base : BitVec 64) (bs : List (BitVec 8)) : RWRegion :=
  (base, bs.map some)

/-- Construct an uninitialized `RWRegion` of `len` writable bytes. -/
@[expose] def RWRegion.uninit (base : BitVec 64) (len : Nat) : RWRegion :=
  (base, List.replicate len none)

/-- Promote a list of `ReadRegion`s into initialized `RWRegion`s. -/
@[expose] def initRegionsToRW (regs : List ReadRegion) : List RWRegion :=
  regs.map fun r => RWRegion.init r.1 r.2

/-- Extract a `len`-element subslice of an optional-byte list starting at offset `off`. -/
@[expose] def readOptSlice (obs : List (Option (BitVec 8))) (off len : Nat) :
    List (Option (BitVec 8)) :=
  (obs.drop off).take len

/-- Overwrite an optional-byte list at offset `off` with `patch`. -/
@[expose] def writeOptSlice (obs : List (Option (BitVec 8))) (off : Nat)
    (patch : List (Option (BitVec 8))) : List (Option (BitVec 8)) :=
  obs.take off ++ patch ++ obs.drop (off + patch.length)

/-- Sequence a list of optional bytes into `some bs` iff every byte is initialized (`some`). -/
@[expose] def readOptBytes : List (Option (BitVec 8)) → Option (List (BitVec 8))
  | [] => some []
  | none :: _ => none
  | some b :: rest => (readOptBytes rest).map (b :: ·)

/-- Result of looking up a `w`-byte slice in `rwRegions`:
    - `hit bs`: matched a region and every byte in the slice is initialized
    - `uninit`: matched a region, but at least one byte in the slice is uninitialized
    - `miss`: no single region contains `[addr, addr + w.bytes)` (including straddling / OOB). -/
inductive ReadRWResult where
  | hit (bs : List (BitVec 8))
  | uninit
  | miss
  deriving Repr

@[expose] section
deriving instance DecidableEq for ReadRWResult
end

/-- Look up a `w`-byte slice at `addr` in a list of read-write regions.
    Straddling accesses across two adjacent regions return `.miss`. -/
@[expose] def readRWRegions (rw : List RWRegion) (addr : BitVec 64) (w : MemWidth) :
    ReadRWResult :=
  match rw with
  | [] => .miss
  | (base, obs) :: rest =>
      let off := (addr - base).toNat
      if decide (off + w.bytes ≤ obs.length) then
        match readOptBytes (readOptSlice obs off w.bytes) with
        | some bs => .hit bs
        | none => .uninit
      else
        readRWRegions rest addr w

/-- Read a `w`-byte slice at `addr` from `rw` first, failing on uninitialized hits, and falling
    back to read-only regions `ro` only on `.miss`. -/
@[expose] def readStateMem (ro : List ReadRegion) (rw : List RWRegion)
    (addr : BitVec 64) (w : MemWidth) : Option (List (BitVec 8)) :=
  match readRWRegions rw addr w with
  | .hit bs => some bs
  | .uninit => none
  | .miss => readMemRegions ro addr w

/-- Look up a contiguous 16-byte slice at `addr` inside a single read-write region.
    Straddling accesses across two adjacent regions return `.miss`. -/
@[expose] def readRWRegions16 (rw : List RWRegion) (addr : BitVec 64) : ReadRWResult :=
  match rw with
  | [] => .miss
  | (base, obs) :: rest =>
      let off := (addr - base).toNat
      if decide (off + 16 ≤ obs.length) then
        match readOptBytes (readOptSlice obs off 16) with
        | some bs => .hit bs
        | none => .uninit
      else
        readRWRegions16 rest addr

/-- Read a contiguous 16-byte slice at `addr` from `rw` first, failing on uninitialized hits,
    and falling back to read-only regions `ro` only on `.miss`. -/
@[expose] def readStateMem16 (ro : List ReadRegion) (rw : List RWRegion)
    (addr : BitVec 64) : Option (List (BitVec 8)) :=
  match readRWRegions16 rw addr with
  | .hit bs => some bs
  | .uninit => none
  | .miss => readMemRegions16 ro addr

/-- Look up a contiguous 32-byte slice at `addr` inside a single read-write region.
    Straddling accesses across two adjacent regions return `.miss`. -/
@[expose] def readRWRegions32 (rw : List RWRegion) (addr : BitVec 64) : ReadRWResult :=
  match rw with
  | [] => .miss
  | (base, obs) :: rest =>
      let off := (addr - base).toNat
      if decide (off + 32 ≤ obs.length) then
        match readOptBytes (readOptSlice obs off 32) with
        | some bs => .hit bs
        | none => .uninit
      else
        readRWRegions32 rest addr

/-- Read a contiguous 32-byte slice at `addr` from `rw` first, failing on uninitialized hits,
    and falling back to read-only regions `ro` only on `.miss`. -/
@[expose] def readStateMem32 (ro : List ReadRegion) (rw : List RWRegion)
    (addr : BitVec 64) : Option (List (BitVec 8)) :=
  match readRWRegions32 rw addr with
  | .hit bs => some bs
  | .uninit => none
  | .miss => readMemRegions32 ro addr

/-- Look up a contiguous `len`-byte slice at `addr` inside a single read-write region.
    Straddling accesses across two adjacent regions return `.miss`. -/
@[expose] def readRWRegionsN (rw : List RWRegion) (addr : BitVec 64) (len : Nat) : ReadRWResult :=
  match rw with
  | [] => .miss
  | (base, obs) :: rest =>
      let off := (addr - base).toNat
      if decide (off + len ≤ obs.length) then
        match readOptBytes (readOptSlice obs off len) with
        | some bs => .hit bs
        | none => .uninit
      else
        readRWRegionsN rest addr len

/-- Read a contiguous `len`-byte slice at `addr` from `rw` first, failing on uninitialized hits,
    and falling back to read-only regions `ro` only on `.miss`. -/
@[expose] def readStateMemN (ro : List ReadRegion) (rw : List RWRegion)
    (addr : BitVec 64) (len : Nat) : Option (List (BitVec 8)) :=
  match readRWRegionsN rw addr len with
  | .hit bs => some bs
  | .uninit => none
  | .miss => readMemRegionsN ro addr len

/-- Write `patch` at `addr` into the first matching read-write region.
    Straddling, out-of-bounds, and RO-targeted writes return `none`. -/
@[expose] def writeRWRegions (rw : List RWRegion) (addr : BitVec 64) (patch : List (BitVec 8)) :
    Option (List RWRegion) :=
  match rw with
  | [] => none
  | (base, obs) :: rest =>
      let off := (addr - base).toNat
      if decide (off + patch.length ≤ obs.length) then
        some ((base, writeOptSlice obs off (patch.map some)) :: rest)
      else
        (writeRWRegions rest addr patch).map ((base, obs) :: ·)

/-! ## Pure Byte-Option Slice Lemmas -/

@[simp] theorem readOptBytes_map_some (bs : List (BitVec 8)) :
    readOptBytes (bs.map some) = some bs := by
  induction bs with
  | nil => rfl
  | cons b rest ih => simp [readOptBytes, ih]

theorem readOptBytes_eq_some_iff {obs : List (Option (BitVec 8))} {bs : List (BitVec 8)} :
    readOptBytes obs = some bs ↔ obs = bs.map some := by
  constructor
  · intro h
    induction obs generalizing bs with
    | nil =>
        simp only [readOptBytes, Option.some.injEq] at h
        subst h; rfl
    | cons ob rest ih =>
        cases ob with
        | none => simp [readOptBytes] at h
        | some b =>
            simp only [readOptBytes] at h
            cases hr : readOptBytes rest with
            | none => simp [hr] at h
            | some rest' =>
                simp only [hr, Option.map_some, Option.some.injEq] at h
                subst h
                simp [ih hr]
  · intro h
    subst h
    exact readOptBytes_map_some bs

theorem readOptBytes_length {obs : List (Option (BitVec 8))} {bs : List (BitVec 8)}
    (h : readOptBytes obs = some bs) :
    bs.length = obs.length := by
  rw [readOptBytes_eq_some_iff.mp h, List.length_map]

theorem readOptSlice_length {obs : List (Option (BitVec 8))} {off len : Nat}
    (h : off + len ≤ obs.length) :
    (readOptSlice obs off len).length = len := by
  simp only [readOptSlice, List.length_take, List.length_drop]
  omega

theorem writeOptSlice_length {obs patch : List (Option (BitVec 8))} {off : Nat}
    (h : off + patch.length ≤ obs.length) :
    (writeOptSlice obs off patch).length = obs.length := by
  simp only [writeOptSlice, List.length_append, List.length_take, List.length_drop]
  omega

theorem split_optSlice_three {obs : List (Option (BitVec 8))} {off len : Nat}
    (h : off + len ≤ obs.length) :
    obs = obs.take off ++ readOptSlice obs off len ++ obs.drop (off + len) := by
  have _ := h
  unfold readOptSlice
  rw [List.append_assoc, ← List.drop_drop, List.take_append_drop, List.take_append_drop]

/-- Pure address arithmetic: if `[a1, a1 + n1)` and `[a2, a2 + n2)` are non-wrapping and disjoint,
    no non-empty access `[a2 + off, a2 + off + w)` inside `[a2, a2 + n2)` lands in `[a1, a1 + n1)`. -/
theorem not_in_region_of_disjoint {a1 a2 addr : BitVec 64} {n1 n2 off w : Nat}
    (haddr : addr = a2 + BitVec.ofNat 64 off)
    (hw : 0 < w)
    (hoff : off + w ≤ n2)
    (h1 : a1.toNat + n1 ≤ 2 ^ 64)
    (h2 : a2.toNat + n2 ≤ 2 ^ 64)
    (hdisj : a1.toNat + n1 ≤ a2.toNat ∨ a2.toNat + n2 ≤ a1.toNat) :
    ¬ ((addr - a1).toNat + w ≤ n1) := by
  subst haddr
  have hoff_lt : off < 2 ^ 64 := by omega
  have haddr_toNat : (a2 + BitVec.ofNat 64 off).toNat = a2.toNat + off := by
    rw [BitVec.toNat_add, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hoff_lt,
        Nat.mod_eq_of_lt (by omega)]
  have hsub : ((a2 + BitVec.ofNat 64 off) - a1).toNat =
      (2 ^ 64 - a1.toNat + (a2.toNat + off)) % 2 ^ 64 := by
    rw [BitVec.toNat_sub, haddr_toNat]
  rw [hsub]
  rcases hdisj with hle | hge
  · have hmod : (2 ^ 64 - a1.toNat + (a2.toNat + off)) % 2 ^ 64 = a2.toNat + off - a1.toNat := by
      have hrewrite : 2 ^ 64 - a1.toNat + (a2.toNat + off) = (a2.toNat + off - a1.toNat) + 2 ^ 64 := by
        omega
      rw [hrewrite, Nat.add_mod_right, Nat.mod_eq_of_lt (by omega)]
    rw [hmod]
    omega
  · have hlt : 2 ^ 64 - a1.toNat + (a2.toNat + off) < 2 ^ 64 := by omega
    rw [Nat.mod_eq_of_lt hlt]
    omega

@[simp] theorem readSlice_map_some (bs : List (BitVec 8)) (off len : Nat) :
    readOptSlice (bs.map some) off len = (Carbon.Pure.readSlice bs off len).map some := by
  simp [readOptSlice, Carbon.Pure.readSlice, List.map_take, List.map_drop]

@[simp] theorem writeSlice_map_some (bs : List (BitVec 8)) (off : Nat) (patch : List (BitVec 8)) :
    writeOptSlice (bs.map some) off (patch.map some) =
      (Carbon.Pure.writeSlice bs off patch).map some := by
  simp [writeOptSlice, Carbon.Pure.writeSlice, List.map_append, List.map_take, List.map_drop]

@[simp] theorem readSlice16_map_some (bs : List (BitVec 8)) (off : Nat) :
    readOptSlice (bs.map some) off 16 = (Carbon.Pure.readSlice bs off 16).map some :=
  readSlice_map_some bs off 16

@[simp] theorem readRWRegions16_init (base : BitVec 64) (bs : List (BitVec 8))
    (rest : List RWRegion) (addr : BitVec 64) :
    readRWRegions16 (RWRegion.init base bs :: rest) addr =
      if decide ((addr - base).toNat + 16 ≤ bs.length) then
        .hit (Carbon.Pure.readSlice bs (addr - base).toNat 16)
      else
        readRWRegions16 rest addr := by
  simp [readRWRegions16, RWRegion.init]

@[simp] theorem readSlice32_map_some (bs : List (BitVec 8)) (off : Nat) :
    readOptSlice (bs.map some) off 32 = (Carbon.Pure.readSlice bs off 32).map some :=
  readSlice_map_some bs off 32

@[simp] theorem readRWRegions32_init (base : BitVec 64) (bs : List (BitVec 8))
    (rest : List RWRegion) (addr : BitVec 64) :
    readRWRegions32 (RWRegion.init base bs :: rest) addr =
      if decide ((addr - base).toNat + 32 ≤ bs.length) then
        .hit (Carbon.Pure.readSlice bs (addr - base).toNat 32)
      else
        readRWRegions32 rest addr := by
  simp [readRWRegions32, RWRegion.init]

private theorem memWidth_bytes_pos (w : MemWidth) : 0 < w.bytes := by
  cases w <;> decide

/-- Unfold `readRWRegions` on an initialized head region `RWRegion.init base bs`. -/
@[simp] theorem readRWRegions_init (base : BitVec 64) (bs : List (BitVec 8))
    (rest : List RWRegion) (addr : BitVec 64) (w : MemWidth) :
    readRWRegions (RWRegion.init base bs :: rest) addr w =
      if decide ((addr - base).toNat + w.bytes ≤ bs.length) then
        .hit (Carbon.Pure.readSlice bs (addr - base).toNat w.bytes)
      else
        readRWRegions rest addr w := by
  simp only [readRWRegions, RWRegion.init, List.length_map, readSlice_map_some, readOptBytes_map_some]

/-- Direct hit reduction for `readRWRegions` on an initialized head region. -/
theorem readRWRegions_init_hit {base : BitVec 64} {bs : List (BitVec 8)}
    {rest : List RWRegion} {addr : BitVec 64} {w : MemWidth}
    (h : (addr - base).toNat + w.bytes ≤ bs.length) :
    readRWRegions (RWRegion.init base bs :: rest) addr w =
      .hit (Carbon.Pure.readSlice bs (addr - base).toNat w.bytes) := by
  simp only [readRWRegions_init, decide_eq_true h, ↓reduceIte]

/-- Skip a head region in `readRWRegions` when `[addr, addr + w.bytes)` does not fit inside it. -/
theorem readRWRegions_miss_cons {r : RWRegion} {rest : List RWRegion}
    {addr : BitVec 64} {w : MemWidth}
    (hmiss : ¬ ((addr - r.1).toNat + w.bytes ≤ r.2.length)) :
    readRWRegions (r :: rest) addr w = readRWRegions rest addr w := by
  rcases r with ⟨base, obs⟩
  simp only [readRWRegions, decide_eq_false hmiss, Bool.false_eq_true, ↓reduceIte]

/-- Skip a head region in `readRWRegions` given a singleton `.miss` witness. -/
theorem readRWRegions_of_singleton_miss {r : RWRegion} {rest : List RWRegion}
    {addr : BitVec 64} {w : MemWidth}
    (hmiss : readRWRegions [r] addr w = .miss) :
    readRWRegions (r :: rest) addr w = readRWRegions rest addr w := by
  rcases r with ⟨base, obs⟩
  by_cases h : (addr - base).toNat + w.bytes ≤ obs.length
  · exfalso
    simp only [readRWRegions, decide_eq_true h, ↓reduceIte] at hmiss
    cases hr : readOptBytes (readOptSlice obs (addr - base).toNat w.bytes) <;>
      simp only [hr] at hmiss <;> cases hmiss
  · exact readRWRegions_miss_cons h

/-- Skip a head region in `readRWRegions` when `[addr, addr + w.bytes)` is disjoint from it. -/
theorem readRWRegions_skip_disjoint {r : RWRegion} {rest : List RWRegion}
    {addr : BitVec 64} {w : MemWidth}
    (h1 : r.1.toNat + r.2.length ≤ 2 ^ 64)
    (h2 : addr.toNat + w.bytes ≤ 2 ^ 64)
    (hdisj : r.1.toNat + r.2.length ≤ addr.toNat ∨ addr.toNat + w.bytes ≤ r.1.toNat) :
    readRWRegions (r :: rest) addr w = readRWRegions rest addr w :=
  readRWRegions_miss_cons
    (not_in_region_of_disjoint (a2 := addr) (off := 0) (n2 := w.bytes)
      (by simp) (memWidth_bytes_pos w) (by omega) h1 h2 hdisj)

/-- Skip a head region in `readRWRegions` when `addr` lies inside a disjoint region `[a2, a2 + n2)`. -/
theorem readRWRegions_skip_disjoint_region {r : RWRegion} {rest : List RWRegion}
    {a2 addr : BitVec 64} {n2 off : Nat} {w : MemWidth}
    (haddr : addr = a2 + BitVec.ofNat 64 off)
    (hoff : off + w.bytes ≤ n2)
    (h1 : r.1.toNat + r.2.length ≤ 2 ^ 64)
    (h2 : a2.toNat + n2 ≤ 2 ^ 64)
    (hdisj : r.1.toNat + r.2.length ≤ a2.toNat ∨ a2.toNat + n2 ≤ r.1.toNat) :
    readRWRegions (r :: rest) addr w = readRWRegions rest addr w :=
  readRWRegions_miss_cons
    (not_in_region_of_disjoint haddr (memWidth_bytes_pos w) hoff h1 h2 hdisj)

/-- Skip an initialized head region in `readRWRegions` when `[addr, addr + w.bytes)` is disjoint from it. -/
theorem readRWRegions_init_skip_disjoint {base : BitVec 64} {bs : List (BitVec 8)}
    {rest : List RWRegion} {addr : BitVec 64} {w : MemWidth}
    (h1 : base.toNat + bs.length ≤ 2 ^ 64)
    (h2 : addr.toNat + w.bytes ≤ 2 ^ 64)
    (hdisj : base.toNat + bs.length ≤ addr.toNat ∨ addr.toNat + w.bytes ≤ base.toNat) :
    readRWRegions (RWRegion.init base bs :: rest) addr w = readRWRegions rest addr w :=
  readRWRegions_skip_disjoint (r := RWRegion.init base bs)
    (by simpa [RWRegion.init] using h1) h2 (by simpa [RWRegion.init] using hdisj)

/-- Direct hit reduction for `readRWRegions16` on an initialized head region. -/
theorem readRWRegions16_init_hit {base : BitVec 64} {bs : List (BitVec 8)}
    {rest : List RWRegion} {addr : BitVec 64}
    (h : (addr - base).toNat + 16 ≤ bs.length) :
    readRWRegions16 (RWRegion.init base bs :: rest) addr =
      .hit (Carbon.Pure.readSlice bs (addr - base).toNat 16) := by
  simp only [readRWRegions16_init, decide_eq_true h, ↓reduceIte]

/-- Skip a head region in `readRWRegions16` when `[addr, addr + 16)` does not fit inside it. -/
theorem readRWRegions16_miss_cons {r : RWRegion} {rest : List RWRegion} {addr : BitVec 64}
    (hmiss : ¬ ((addr - r.1).toNat + 16 ≤ r.2.length)) :
    readRWRegions16 (r :: rest) addr = readRWRegions16 rest addr := by
  rcases r with ⟨base, obs⟩
  simp only [readRWRegions16, decide_eq_false hmiss, Bool.false_eq_true, ↓reduceIte]

/-- Skip a head region in `readRWRegions16` given a singleton `.miss` witness. -/
theorem readRWRegions16_of_singleton_miss {r : RWRegion} {rest : List RWRegion} {addr : BitVec 64}
    (hmiss : readRWRegions16 [r] addr = .miss) :
    readRWRegions16 (r :: rest) addr = readRWRegions16 rest addr := by
  rcases r with ⟨base, obs⟩
  by_cases h : (addr - base).toNat + 16 ≤ obs.length
  · exfalso
    simp only [readRWRegions16, decide_eq_true h, ↓reduceIte] at hmiss
    cases hr : readOptBytes (readOptSlice obs (addr - base).toNat 16) <;>
      simp only [hr] at hmiss <;> cases hmiss
  · exact readRWRegions16_miss_cons h

/-- Skip a head region in `readRWRegions16` when `[addr, addr + 16)` is disjoint from it. -/
theorem readRWRegions16_skip_disjoint {r : RWRegion} {rest : List RWRegion} {addr : BitVec 64}
    (h1 : r.1.toNat + r.2.length ≤ 2 ^ 64)
    (h2 : addr.toNat + 16 ≤ 2 ^ 64)
    (hdisj : r.1.toNat + r.2.length ≤ addr.toNat ∨ addr.toNat + 16 ≤ r.1.toNat) :
    readRWRegions16 (r :: rest) addr = readRWRegions16 rest addr :=
  readRWRegions16_miss_cons
    (not_in_region_of_disjoint (a2 := addr) (off := 0) (n2 := 16)
      (by simp) (by decide) (by omega) h1 h2 hdisj)

/-- Skip a head region in `readRWRegions16` when `addr` lies inside a disjoint region `[a2, a2 + n2)`. -/
theorem readRWRegions16_skip_disjoint_region {r : RWRegion} {rest : List RWRegion}
    {a2 addr : BitVec 64} {n2 off : Nat}
    (haddr : addr = a2 + BitVec.ofNat 64 off)
    (hoff : off + 16 ≤ n2)
    (h1 : r.1.toNat + r.2.length ≤ 2 ^ 64)
    (h2 : a2.toNat + n2 ≤ 2 ^ 64)
    (hdisj : r.1.toNat + r.2.length ≤ a2.toNat ∨ a2.toNat + n2 ≤ r.1.toNat) :
    readRWRegions16 (r :: rest) addr = readRWRegions16 rest addr :=
  readRWRegions16_miss_cons
    (not_in_region_of_disjoint haddr (by decide) hoff h1 h2 hdisj)

/-- Skip an initialized head region in `readRWRegions16` when `[addr, addr + 16)` is disjoint from it. -/
theorem readRWRegions16_init_skip_disjoint {base : BitVec 64} {bs : List (BitVec 8)}
    {rest : List RWRegion} {addr : BitVec 64}
    (h1 : base.toNat + bs.length ≤ 2 ^ 64)
    (h2 : addr.toNat + 16 ≤ 2 ^ 64)
    (hdisj : base.toNat + bs.length ≤ addr.toNat ∨ addr.toNat + 16 ≤ base.toNat) :
    readRWRegions16 (RWRegion.init base bs :: rest) addr = readRWRegions16 rest addr :=
  readRWRegions16_skip_disjoint (r := RWRegion.init base bs)
    (by simpa [RWRegion.init] using h1) h2 (by simpa [RWRegion.init] using hdisj)

/-- Direct hit reduction for `readRWRegions32` on an initialized head region. -/
theorem readRWRegions32_init_hit {base : BitVec 64} {bs : List (BitVec 8)}
    {rest : List RWRegion} {addr : BitVec 64}
    (h : (addr - base).toNat + 32 ≤ bs.length) :
    readRWRegions32 (RWRegion.init base bs :: rest) addr =
      .hit (Carbon.Pure.readSlice bs (addr - base).toNat 32) := by
  simp only [readRWRegions32_init, decide_eq_true h, ↓reduceIte]

/-- Skip a head region in `readRWRegions32` when `[addr, addr + 32)` does not fit inside it. -/
theorem readRWRegions32_miss_cons {r : RWRegion} {rest : List RWRegion} {addr : BitVec 64}
    (hmiss : ¬ ((addr - r.1).toNat + 32 ≤ r.2.length)) :
    readRWRegions32 (r :: rest) addr = readRWRegions32 rest addr := by
  rcases r with ⟨base, obs⟩
  simp only [readRWRegions32, decide_eq_false hmiss, Bool.false_eq_true, ↓reduceIte]

/-- Skip a head region in `readRWRegions32` given a singleton `.miss` witness. -/
theorem readRWRegions32_of_singleton_miss {r : RWRegion} {rest : List RWRegion} {addr : BitVec 64}
    (hmiss : readRWRegions32 [r] addr = .miss) :
    readRWRegions32 (r :: rest) addr = readRWRegions32 rest addr := by
  rcases r with ⟨base, obs⟩
  by_cases h : (addr - base).toNat + 32 ≤ obs.length
  · exfalso
    simp only [readRWRegions32, decide_eq_true h, ↓reduceIte] at hmiss
    cases hr : readOptBytes (readOptSlice obs (addr - base).toNat 32) <;>
      simp only [hr] at hmiss <;> cases hmiss
  · exact readRWRegions32_miss_cons h

/-- Skip a head region in `readRWRegions32` when `[addr, addr + 32)` is disjoint from it. -/
theorem readRWRegions32_skip_disjoint {r : RWRegion} {rest : List RWRegion} {addr : BitVec 64}
    (h1 : r.1.toNat + r.2.length ≤ 2 ^ 64)
    (h2 : addr.toNat + 32 ≤ 2 ^ 64)
    (hdisj : r.1.toNat + r.2.length ≤ addr.toNat ∨ addr.toNat + 32 ≤ r.1.toNat) :
    readRWRegions32 (r :: rest) addr = readRWRegions32 rest addr :=
  readRWRegions32_miss_cons
    (not_in_region_of_disjoint (a2 := addr) (off := 0) (n2 := 32)
      (by simp) (by decide) (by omega) h1 h2 hdisj)

/-- Skip a head region in `readRWRegions32` when `addr` lies inside a disjoint region `[a2, a2 + n2)`. -/
theorem readRWRegions32_skip_disjoint_region {r : RWRegion} {rest : List RWRegion}
    {a2 addr : BitVec 64} {n2 off : Nat}
    (haddr : addr = a2 + BitVec.ofNat 64 off)
    (hoff : off + 32 ≤ n2)
    (h1 : r.1.toNat + r.2.length ≤ 2 ^ 64)
    (h2 : a2.toNat + n2 ≤ 2 ^ 64)
    (hdisj : r.1.toNat + r.2.length ≤ a2.toNat ∨ a2.toNat + n2 ≤ r.1.toNat) :
    readRWRegions32 (r :: rest) addr = readRWRegions32 rest addr :=
  readRWRegions32_miss_cons
    (not_in_region_of_disjoint haddr (by decide) hoff h1 h2 hdisj)

/-- Skip an initialized head region in `readRWRegions32` when `[addr, addr + 32)` is disjoint from it. -/
theorem readRWRegions32_init_skip_disjoint {base : BitVec 64} {bs : List (BitVec 8)}
    {rest : List RWRegion} {addr : BitVec 64}
    (h1 : base.toNat + bs.length ≤ 2 ^ 64)
    (h2 : addr.toNat + 32 ≤ 2 ^ 64)
    (hdisj : base.toNat + bs.length ≤ addr.toNat ∨ addr.toNat + 32 ≤ base.toNat) :
    readRWRegions32 (RWRegion.init base bs :: rest) addr = readRWRegions32 rest addr :=
  readRWRegions32_skip_disjoint (r := RWRegion.init base bs)
    (by simpa [RWRegion.init] using h1) h2 (by simpa [RWRegion.init] using hdisj)

/-- Unfold `writeRWRegions` on an initialized head region `RWRegion.init base bs`. -/
@[simp] theorem writeRWRegions_init (base : BitVec 64) (bs : List (BitVec 8))
    (rest : List RWRegion) (addr : BitVec 64) (patch : List (BitVec 8)) :
    writeRWRegions (RWRegion.init base bs :: rest) addr patch =
      if decide ((addr - base).toNat + patch.length ≤ bs.length) then
        some (RWRegion.init base (Carbon.Pure.writeSlice bs (addr - base).toNat patch) :: rest)
      else
        (writeRWRegions rest addr patch).map (RWRegion.init base bs :: ·) := by
  simp only [writeRWRegions, RWRegion.init, List.length_map, writeSlice_map_some]

/-- Direct hit reduction for `writeRWRegions` on an initialized head region. -/
theorem writeRWRegions_init_hit {base : BitVec 64} {bs : List (BitVec 8)}
    {rest : List RWRegion} {addr : BitVec 64} {patch : List (BitVec 8)}
    (h : (addr - base).toNat + patch.length ≤ bs.length) :
    writeRWRegions (RWRegion.init base bs :: rest) addr patch =
      some (RWRegion.init base (Carbon.Pure.writeSlice bs (addr - base).toNat patch) :: rest) := by
  simp only [writeRWRegions_init, decide_eq_true h, ↓reduceIte]

/-- Skip a head region in `writeRWRegions` when `[addr, addr + patch.length)` does not fit inside it. -/
theorem writeRWRegions_miss_cons {r : RWRegion} {rest : List RWRegion}
    {addr : BitVec 64} {patch : List (BitVec 8)}
    (hmiss : ¬ ((addr - r.1).toNat + patch.length ≤ r.2.length)) :
    writeRWRegions (r :: rest) addr patch = (writeRWRegions rest addr patch).map (r :: ·) := by
  rcases r with ⟨base, obs⟩
  simp only [writeRWRegions, decide_eq_false hmiss, Bool.false_eq_true, ↓reduceIte]

/-- Skip a head region in `writeRWRegions` when non-empty `[addr, addr + patch.length)` is disjoint from it. -/
theorem writeRWRegions_skip_disjoint {r : RWRegion} {rest : List RWRegion}
    {addr : BitVec 64} {patch : List (BitVec 8)}
    (hpatch : 0 < patch.length)
    (h1 : r.1.toNat + r.2.length ≤ 2 ^ 64)
    (h2 : addr.toNat + patch.length ≤ 2 ^ 64)
    (hdisj : r.1.toNat + r.2.length ≤ addr.toNat ∨ addr.toNat + patch.length ≤ r.1.toNat) :
    writeRWRegions (r :: rest) addr patch = (writeRWRegions rest addr patch).map (r :: ·) :=
  writeRWRegions_miss_cons
    (not_in_region_of_disjoint (a2 := addr) (off := 0) (n2 := patch.length)
      (by simp) hpatch (by omega) h1 h2 hdisj)

/-- Skip a head region in `writeRWRegions` when non-empty `patch` at `addr` lies inside a disjoint region `[a2, a2 + n2)`. -/
theorem writeRWRegions_skip_disjoint_region {r : RWRegion} {rest : List RWRegion}
    {a2 addr : BitVec 64} {n2 off : Nat} {patch : List (BitVec 8)}
    (haddr : addr = a2 + BitVec.ofNat 64 off)
    (hpatch : 0 < patch.length)
    (hoff : off + patch.length ≤ n2)
    (h1 : r.1.toNat + r.2.length ≤ 2 ^ 64)
    (h2 : a2.toNat + n2 ≤ 2 ^ 64)
    (hdisj : r.1.toNat + r.2.length ≤ a2.toNat ∨ a2.toNat + n2 ≤ r.1.toNat) :
    writeRWRegions (r :: rest) addr patch = (writeRWRegions rest addr patch).map (r :: ·) :=
  writeRWRegions_miss_cons
    (not_in_region_of_disjoint haddr hpatch hoff h1 h2 hdisj)

/-- Skip an initialized head region in `writeRWRegions` when non-empty `[addr, addr + patch.length)` is disjoint from it. -/
theorem writeRWRegions_init_skip_disjoint {base : BitVec 64} {bs : List (BitVec 8)}
    {rest : List RWRegion} {addr : BitVec 64} {patch : List (BitVec 8)}
    (hpatch : 0 < patch.length)
    (h1 : base.toNat + bs.length ≤ 2 ^ 64)
    (h2 : addr.toNat + patch.length ≤ 2 ^ 64)
    (hdisj : base.toNat + bs.length ≤ addr.toNat ∨ addr.toNat + patch.length ≤ base.toNat) :
    writeRWRegions (RWRegion.init base bs :: rest) addr patch =
      (writeRWRegions rest addr patch).map (RWRegion.init base bs :: ·) :=
  writeRWRegions_skip_disjoint (r := RWRegion.init base bs) hpatch
    (by simpa [RWRegion.init] using h1) h2 (by simpa [RWRegion.init] using hdisj)

/-- Reading from empty `rw` regions falls back directly to `readMemRegions`. -/
@[simp] theorem readStateMem_nil_rw (ro : List ReadRegion) (addr : BitVec 64) (w : MemWidth) :
    readStateMem ro [] addr w = readMemRegions ro addr w := rfl

/-- Reduce `readStateMem` when `readRWRegions` returns `.hit bs`. -/
theorem readStateMem_rw_hit {ro : List ReadRegion} {rw : List RWRegion}
    {addr : BitVec 64} {w : MemWidth} {bs : List (BitVec 8)}
    (h : readRWRegions rw addr w = .hit bs) :
    readStateMem ro rw addr w = some bs := by
  simp only [readStateMem, h]

/-- Reduce `readStateMem` to `readMemRegions` when `readRWRegions` misses. -/
theorem readStateMem_ro {ro : List ReadRegion} {rw : List RWRegion}
    {addr : BitVec 64} {w : MemWidth}
    (hmiss : readRWRegions rw addr w = .miss) :
    readStateMem ro rw addr w = readMemRegions ro addr w := by
  simp only [readStateMem, hmiss]

/-- Direct in-bounds reduction of `readStateMem` hitting an initialized head RW region. -/
theorem readStateMem_in {ro : List ReadRegion} {base : BitVec 64} {bs : List (BitVec 8)}
    {rest : List RWRegion} {addr : BitVec 64} {w : MemWidth}
    (h : (addr - base).toNat + w.bytes ≤ bs.length) :
    readStateMem ro (RWRegion.init base bs :: rest) addr w =
      some (Carbon.Pure.readSlice bs (addr - base).toNat w.bytes) :=
  readStateMem_rw_hit (readRWRegions_init_hit h)

/-- Direct in-bounds reduction of `readStateMem` missing `rw` and hitting the head RO region. -/
theorem readStateMem_ro_in {base : BitVec 64} {bs : List (BitVec 8)}
    {rest : List ReadRegion} {rw : List RWRegion} {addr : BitVec 64} {w : MemWidth}
    (hmiss : readRWRegions rw addr w = .miss)
    (h : (addr - base).toNat + w.bytes ≤ bs.length) :
    readStateMem ((base, bs) :: rest) rw addr w =
      some (Carbon.Pure.readSlice bs (addr - base).toNat w.bytes) := by
  simp only [readStateMem, hmiss, readMemRegions, decide_eq_true h, ↓reduceIte]

/-- Reading 16 bytes from empty `rw` regions falls back directly to `readMemRegions16`. -/
@[simp] theorem readStateMem16_nil_rw (ro : List ReadRegion) (addr : BitVec 64) :
    readStateMem16 ro [] addr = readMemRegions16 ro addr := rfl

/-- Reduce `readStateMem16` when `readRWRegions16` returns `.hit bs`. -/
theorem readStateMem16_rw_hit {ro : List ReadRegion} {rw : List RWRegion}
    {addr : BitVec 64} {bs : List (BitVec 8)}
    (h : readRWRegions16 rw addr = .hit bs) :
    readStateMem16 ro rw addr = some bs := by
  simp only [readStateMem16, h]

/-- Reduce `readStateMem16` to `readMemRegions16` when `readRWRegions16` misses. -/
theorem readStateMem16_ro {ro : List ReadRegion} {rw : List RWRegion}
    {addr : BitVec 64}
    (hmiss : readRWRegions16 rw addr = .miss) :
    readStateMem16 ro rw addr = readMemRegions16 ro addr := by
  simp only [readStateMem16, hmiss]

/-- Direct in-bounds reduction of `readStateMem16` hitting an initialized head RW region. -/
theorem readStateMem16_in {ro : List ReadRegion} {base : BitVec 64} {bs : List (BitVec 8)}
    {rest : List RWRegion} {addr : BitVec 64}
    (h : (addr - base).toNat + 16 ≤ bs.length) :
    readStateMem16 ro (RWRegion.init base bs :: rest) addr =
      some (Carbon.Pure.readSlice bs (addr - base).toNat 16) :=
  readStateMem16_rw_hit (readRWRegions16_init_hit h)

/-- Direct in-bounds reduction of `readStateMem16` missing `rw` and hitting the head RO region. -/
theorem readStateMem16_ro_in {base : BitVec 64} {bs : List (BitVec 8)}
    {rest : List ReadRegion} {rw : List RWRegion} {addr : BitVec 64}
    (hmiss : readRWRegions16 rw addr = .miss)
    (h : (addr - base).toNat + 16 ≤ bs.length) :
    readStateMem16 ((base, bs) :: rest) rw addr =
      some (Carbon.Pure.readSlice bs (addr - base).toNat 16) := by
  simp only [readStateMem16, hmiss, readMemRegions16, decide_eq_true h, ↓reduceIte]

/-- Reading 32 bytes from empty `rw` regions falls back directly to `readMemRegions32`. -/
@[simp] theorem readStateMem32_nil_rw (ro : List ReadRegion) (addr : BitVec 64) :
    readStateMem32 ro [] addr = readMemRegions32 ro addr := rfl

/-- Reduce `readStateMem32` when `readRWRegions32` returns `.hit bs`. -/
theorem readStateMem32_rw_hit {ro : List ReadRegion} {rw : List RWRegion}
    {addr : BitVec 64} {bs : List (BitVec 8)}
    (h : readRWRegions32 rw addr = .hit bs) :
    readStateMem32 ro rw addr = some bs := by
  simp only [readStateMem32, h]

/-- Reduce `readStateMem32` to `readMemRegions32` when `readRWRegions32` misses. -/
theorem readStateMem32_ro {ro : List ReadRegion} {rw : List RWRegion}
    {addr : BitVec 64}
    (hmiss : readRWRegions32 rw addr = .miss) :
    readStateMem32 ro rw addr = readMemRegions32 ro addr := by
  simp only [readStateMem32, hmiss]

/-- Direct in-bounds reduction of `readStateMem32` hitting an initialized head RW region. -/
theorem readStateMem32_in {ro : List ReadRegion} {base : BitVec 64} {bs : List (BitVec 8)}
    {rest : List RWRegion} {addr : BitVec 64}
    (h : (addr - base).toNat + 32 ≤ bs.length) :
    readStateMem32 ro (RWRegion.init base bs :: rest) addr =
      some (Carbon.Pure.readSlice bs (addr - base).toNat 32) :=
  readStateMem32_rw_hit (readRWRegions32_init_hit h)

/-- Direct in-bounds reduction of `readStateMem32` missing `rw` and hitting the head RO region. -/
theorem readStateMem32_ro_in {base : BitVec 64} {bs : List (BitVec 8)}
    {rest : List ReadRegion} {rw : List RWRegion} {addr : BitVec 64}
    (hmiss : readRWRegions32 rw addr = .miss)
    (h : (addr - base).toNat + 32 ≤ bs.length) :
    readStateMem32 ((base, bs) :: rest) rw addr =
      some (Carbon.Pure.readSlice bs (addr - base).toNat 32) := by
  simp only [readStateMem32, hmiss, readMemRegions32, decide_eq_true h, ↓reduceIte]

/-! ## State-Passing `LowIR` Evaluator & Acyclic Extractor -/

/-- State-passing evaluator for a straight-line sequence of `LowIR` operations over read-only
    regions `ro` and disjoint read-write regions `rw`.
    Supports non-`allocaAddr` `.pure` ops, `.load`, `.loadPair64`, `.loadD`, `.store`, and
    `.storePair64`. Rejects `allocaAddr`, `undef64`, calls, and other unsupported ops by returning
    `none`. -/
@[expose] def evalStateOps (symAddr : SymId → BitVec 64) (ro : List ReadRegion) :
    List Op → List Val → List RWRegion → Option (List Val × List RWRegion)
  | [], env, rw => some (env, rw)
  | .pure (.allocaAddr _ _) _ :: _, _, _ => none
  | .pure op args :: rest, env, rw =>
      evalStateOps symAddr ro rest
        (evalPureOp symAddr (fun _ => 0#64) op (envGetList env args) :: env) rw
  | .load w signed out64 addrIdx :: rest, env, rw => do
      let bs ← readStateMem ro rw (envGet env addrIdx).as64 w
      evalStateOps symAddr ro rest (decodeLoadVal w signed out64 bs :: env) rw
  | .loadPair64 addrIdx :: rest, env, rw => do
      let bs ← readStateMem16 ro rw (envGet env addrIdx).as64
      evalStateOps symAddr ro rest
        (.i64 (Arm64.word64OfBytesLE (bs.drop 8) 0) ::
         .i64 (Arm64.word64OfBytesLE (bs.take 8) 0) :: env) rw
  | .loadD addrIdx :: rest, env, rw => do
      let bs ← readStateMem ro rw (envGet env addrIdx).as64 .X64
      evalStateOps symAddr ro rest
        (.v128 ((Arm64.word64OfBytesLE bs 0).zeroExtend 128) :: env) rw
  | .store w addrIdx valIdx :: rest, env, rw => do
      let rw' ← writeRWRegions rw (envGet env addrIdx).as64
        (encodeStoreVal w (envGet env valIdx))
      evalStateOps symAddr ro rest env rw'
  | .storePair64 addrIdx val1Idx val2Idx :: rest, env, rw => do
      let rw' ← writeRWRegions rw (envGet env addrIdx).as64
        (Arm64.leBytes64 (envGet env val1Idx).as64 ++
         Arm64.leBytes64 (envGet env val2Idx).as64)
      evalStateOps symAddr ro rest env rw'
  | _, _, _ => none

/-- Fuel-indexed state-passing evaluator for a `LowIR` CFG (works for both DAGs and loops). -/
@[expose] def evalStateFuel (fn : IRFn) (symAddr : SymId → BitVec 64) (ro : List ReadRegion) :
    Nat → BlockId → List Val → List RWRegion → Option (List Val × List RWRegion)
  | 0, _, _, _ => none
  | fuel + 1, bid, args, rw => do
      let blk ← fn.blocks[bid]?
      let (env, rw') ← evalStateOps symAddr ro blk.ops args.reverse rw
      match blk.term with
      | .ret vs => some (envGetList env vs, rw')
      | .jump tgt jargs =>
          evalStateFuel fn symAddr ro fuel tgt (envGetList env jargs) rw'
      | .condBr c tTgt tArgs fTgt fArgs =>
          if evalCond env c then
            evalStateFuel fn symAddr ro fuel tTgt (envGetList env tArgs) rw'
          else
            evalStateFuel fn symAddr ro fuel fTgt (envGetList env fArgs) rw'
      | .switch scrut cases =>
          match lookupSwitch (envGet env scrut).as64 cases with
          | some (tgt, jargs) =>
              evalStateFuel fn symAddr ro fuel tgt (envGetList env jargs) rw'
          | none => none
      | _ => none

/-- One-step unfolding equation for `evalStateFuel`. -/
theorem evalStateFuel_succ (fn : IRFn) (symAddr : SymId → BitVec 64) (ro : List ReadRegion)
    (fuel : Nat) (bid : BlockId) (args : List Val) (rw : List RWRegion) :
    evalStateFuel fn symAddr ro (fuel + 1) bid args rw =
      (do
        let blk ← fn.blocks[bid]?
        let (env, rw') ← evalStateOps symAddr ro blk.ops args.reverse rw
        match blk.term with
        | .ret vs => some (envGetList env vs, rw')
        | .jump tgt jargs =>
            evalStateFuel fn symAddr ro fuel tgt (envGetList env jargs) rw'
        | .condBr c tTgt tArgs fTgt fArgs =>
            if evalCond env c then
              evalStateFuel fn symAddr ro fuel tTgt (envGetList env tArgs) rw'
            else
              evalStateFuel fn symAddr ro fuel fTgt (envGetList env fArgs) rw'
        | .switch scrut cases =>
            match lookupSwitch (envGet env scrut).as64 cases with
            | some (tgt, jargs) =>
                evalStateFuel fn symAddr ro fuel tgt (envGetList env jargs) rw'
            | none => none
        | _ => none) := rfl

/-- One-step unfolding of `evalStateFuel` at a concrete `BasicBlock` without unfolding `fn`. -/
theorem evalStateFuel_succ_blk {fn : IRFn} {symAddr : SymId → BitVec 64}
    {ro : List ReadRegion} {fuel : Nat} {bid : BlockId} {args : List Val}
    {rw : List RWRegion} {blk : BasicBlock} (hblk : fn.blocks[bid]? = some blk) :
    evalStateFuel fn symAddr ro (fuel + 1) bid args rw =
      (evalStateOps symAddr ro blk.ops args.reverse rw).bind fun st =>
        match blk.term with
        | .ret vs => some (envGetList st.1 vs, st.2)
        | .jump tgt jargs =>
            evalStateFuel fn symAddr ro fuel tgt (envGetList st.1 jargs) st.2
        | .condBr c tTgt tArgs fTgt fArgs =>
            if evalCond st.1 c then
              evalStateFuel fn symAddr ro fuel tTgt (envGetList st.1 tArgs) st.2
            else
              evalStateFuel fn symAddr ro fuel fTgt (envGetList st.1 fArgs) st.2
        | .switch scrut cases =>
            match lookupSwitch (envGet st.1 scrut).as64 cases with
            | some (tgt, jargs) =>
                evalStateFuel fn symAddr ro fuel tgt (envGetList st.1 jargs) st.2
            | none => none
        | _ => none := by
  rw [evalStateFuel_succ]
  change Option.bind fn.blocks[bid]? _ = _
  rw [hblk]
  change Option.bind (evalStateOps symAddr ro blk.ops args.reverse rw) _ = _
  rfl

/-- Monotonicity of `evalStateFuel` in the fuel parameter. -/
theorem evalStateFuel_mono {fn : IRFn} {symAddr : SymId → BitVec 64} {ro : List ReadRegion}
    {fuel1 fuel2 : Nat} {bid : BlockId} {args retVals : List Val}
    {rw rw' : List RWRegion}
    (hle : fuel1 ≤ fuel2)
    (heval : evalStateFuel fn symAddr ro fuel1 bid args rw = some (retVals, rw')) :
    evalStateFuel fn symAddr ro fuel2 bid args rw = some (retVals, rw') := by
  induction fuel1 generalizing fuel2 bid args rw with
  | zero => simp [evalStateFuel] at heval
  | succ f1 ih =>
      cases fuel2 with
      | zero => omega
      | succ f2 =>
          have hf : f1 ≤ f2 := Nat.le_of_succ_le_succ hle
          simp only [evalStateFuel, bind, Option.bind] at heval ⊢
          cases hblk : fn.blocks[bid]? with
          | none => simp [hblk] at heval
          | some blk =>
              simp only [hblk] at heval ⊢
              cases hops : evalStateOps symAddr ro blk.ops args.reverse rw with
              | none => simp [hops] at heval
              | some st =>
                  rcases st with ⟨env, rw1⟩
                  simp only [hops] at heval ⊢
                  cases hterm : blk.term with
                  | ret vs => simpa [hterm] using heval
                  | jump tgt jargs =>
                      simp only [hterm] at heval ⊢
                      exact ih hf heval
                  | condBr c tTgt tArgs fTgt fArgs =>
                      simp only [hterm] at heval ⊢
                      split at heval
                      · rename_i hc; simp only [hc, ↓reduceIte]; exact ih hf heval
                      · rename_i hc; simp only [hc, Bool.false_eq_true, ↓reduceIte]; exact ih hf heval
                  | switch scrut cases =>
                      simp only [hterm] at heval ⊢
                      cases hsw : lookupSwitch (envGet env scrut).as64 cases with
                      | none => simp [hsw] at heval
                      | some arm =>
                          simp only [hsw] at heval ⊢
                          exact ih hf heval
                  | tailCall _ _ | callNoRet _ _ | tailCallIndirect _ _ | unreachable =>
                      simp [hterm] at heval

/-! ## Computable Acyclic State-Passing Extractor -/

/-- Check whether an `Op` is pure (without `allocaAddr`), `load`, `loadPair64`, `loadD`,
    `store`, or `storePair64`. -/
@[expose] def isStateOp : Op → Bool
  | .pure (.allocaAddr _ _) _ => false
  | .pure _ _ => true
  | .load _ _ _ _ => true
  | .loadPair64 _ => true
  | .loadD _ => true
  | .store _ _ _ => true
  | .storePair64 _ _ _ => true
  | _ => false

/-- Check that every operation and terminator in `b` is supported by `evalStateFuel`. -/
@[expose] def isStateBlock (b : BasicBlock) : Bool :=
  b.ops.all isStateOp && (termSuccs b.term).isSome

/-- Computable decision procedure for state-passing acyclic `LowIR` functions. -/
@[expose] def isStateAcyclicFn (fn : IRFn) : Bool :=
  fn.allocas.isEmpty &&
  decide (fn.entry < fn.blocks.length) &&
  fn.blocks.all (fun b =>
    isStateBlock b &&
    match termSuccs b.term with
    | some succs => succs.all (fun s => decide (s < fn.blocks.length))
    | none => false) &&
  hasNoCycle fn

/-- Certified state-passing acyclic `LowIR` program with a static fuel bound. -/
structure StateProg where
  fn : IRFn
  maxFuel : Nat
  deriving Repr

@[expose] section
deriving instance DecidableEq for StateProg
end

/-- Extract a `StateProg` from `fn` if it has no allocas, only pure/load/store ops,
    pure terminators, and an acyclic CFG. -/
@[expose] def extractState (fn : IRFn) : Option StateProg :=
  if isStateAcyclicFn fn then some { fn := fn, maxFuel := fn.blocks.length } else none

/-- Evaluate an extracted `StateProg` from its entry block with its certified fuel bound. -/
@[expose] def evalState (p : StateProg) (symAddr : SymId → BitVec 64)
    (ro : List ReadRegion) (args : List Val) (rw : List RWRegion) :
    Option (List Val × List RWRegion) :=
  evalStateFuel p.fn symAddr ro p.maxFuel p.fn.entry args rw

/-- `extractState fn = some p` guarantees `p.fn = fn`. -/
theorem extractState_fn {fn : IRFn} {p : StateProg} (h : extractState fn = some p) :
    p.fn = fn := by
  unfold extractState at h
  split at h
  · cases h; rfl
  · cases h

/-- `extractState fn = some p` guarantees `fn.allocas = []`. -/
theorem extractState_noAllocas {fn : IRFn} {p : StateProg} (h : extractState fn = some p) :
    fn.allocas = [] := by
  unfold extractState at h
  split at h
  · rename_i hok
    simp only [isStateAcyclicFn, Bool.and_eq_true] at hok
    cases hA : fn.allocas with
    | nil => rfl
    | cons _ _ => simp [hA] at hok
  · cases h

/-! ## `O(1)`-Kernel-Step Translation-Validation Lemmas & Tactics -/

/-- One-step pure-op equation for `evalStateOps` (`O(1)` per op in the kernel). -/
theorem evalStateOps_pure_step {symAddr : SymId → BitVec 64} {ro : List ReadRegion}
    {op : PureOp} {args : List Nat} {rest : List Op} {env : List Val} {rw : List RWRegion}
    (hna : isStateOp (.pure op args) = true := by rfl) :
    evalStateOps symAddr ro (.pure op args :: rest) env rw =
      evalStateOps symAddr ro rest
        (evalPureOp symAddr (fun _ => 0#64) op (envGetList env args) :: env) rw := by
  cases op with
  | allocaAddr _ _ => simp [isStateOp] at hna
  | _ => rfl

/-- One-step scalar-load equation for `evalStateOps` (`O(1)` in the kernel). -/
theorem evalStateOps_load_step {symAddr : SymId → BitVec 64} {ro : List ReadRegion}
    {w : MemWidth} {signed out64 : Bool} {addrIdx : Nat} {rest : List Op}
    {env : List Val} {rw : List RWRegion} :
    evalStateOps symAddr ro (.load w signed out64 addrIdx :: rest) env rw =
      (readStateMem ro rw (envGet env addrIdx).as64 w).bind fun bs =>
        evalStateOps symAddr ro rest (decodeLoadVal w signed out64 bs :: env) rw := rfl

/-- One-step scalar-store equation for `evalStateOps` (`O(1)` in the kernel). -/
theorem evalStateOps_store_step {symAddr : SymId → BitVec 64} {ro : List ReadRegion}
    {w : MemWidth} {addrIdx valIdx : Nat} {rest : List Op}
    {env : List Val} {rw : List RWRegion} :
    evalStateOps symAddr ro (.store w addrIdx valIdx :: rest) env rw =
      (writeRWRegions rw (envGet env addrIdx).as64 (encodeStoreVal w (envGet env valIdx))).bind
        fun rw' => evalStateOps symAddr ro rest env rw' := rfl

/-- One-step pair-load equation for `evalStateOps` (`O(1)` in the kernel). -/
theorem evalStateOps_loadPair64_step {symAddr : SymId → BitVec 64} {ro : List ReadRegion}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {rw : List RWRegion} :
    evalStateOps symAddr ro (.loadPair64 addrIdx :: rest) env rw =
      (readStateMem16 ro rw (envGet env addrIdx).as64).bind fun bs =>
        evalStateOps symAddr ro rest
          (.i64 (Arm64.word64OfBytesLE (bs.drop 8) 0) ::
           .i64 (Arm64.word64OfBytesLE (bs.take 8) 0) :: env) rw := rfl

/-- One-step 64-bit SIMD-load (`LDR D`) equation for `evalStateOps` (`O(1)` in the kernel). -/
theorem evalStateOps_loadD_step {symAddr : SymId → BitVec 64} {ro : List ReadRegion}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {rw : List RWRegion} :
    evalStateOps symAddr ro (.loadD addrIdx :: rest) env rw =
      (readStateMem ro rw (envGet env addrIdx).as64 .X64).bind fun bs =>
        evalStateOps symAddr ro rest
          (.v128 ((Arm64.word64OfBytesLE bs 0).zeroExtend 128) :: env) rw := rfl

/-- One-step pair-store equation for `evalStateOps` (`O(1)` in the kernel). -/
theorem evalStateOps_storePair64_step {symAddr : SymId → BitVec 64} {ro : List ReadRegion}
    {addrIdx val1Idx val2Idx : Nat} {rest : List Op} {env : List Val} {rw : List RWRegion} :
    evalStateOps symAddr ro (.storePair64 addrIdx val1Idx val2Idx :: rest) env rw =
      (writeRWRegions rw (envGet env addrIdx).as64
        (Arm64.leBytes64 (envGet env val1Idx).as64 ++
         Arm64.leBytes64 (envGet env val2Idx).as64)).bind
        fun rw' => evalStateOps symAddr ro rest env rw' := rfl

/-- Base equation for `evalStateOps` on an empty operation list. -/
theorem evalStateOps_nil {symAddr : SymId → BitVec 64} {ro : List ReadRegion}
    {env : List Val} {rw : List RWRegion} :
    evalStateOps symAddr ro [] env rw = some (env, rw) := rfl

/-- Lockstep `let`-preserving pure-op step for `BitVec 64` in `evalStateOps`. -/
theorem evalStateOps_pure_let64_map {α : Type} {f : α → List Val × List RWRegion}
    {symAddr : SymId → BitVec 64} {ro : List ReadRegion}
    {op : PureOp} {args : List Nat} {rest : List Op} {env : List Val} {rw : List RWRegion}
    {cont : List Val × List RWRegion → Option (List Val × List RWRegion)}
    {rhsVal : BitVec 64} {rhsBody : BitVec 64 → Option α}
    (hna : isStateOp (.pure op args) = true)
    (hv : evalPureOp symAddr (fun _ => 0#64) op (envGetList env args) = .i64 rhsVal)
    (hrest : ∀ x : BitVec 64,
      (evalStateOps symAddr ro rest (.i64 x :: env) rw).bind cont = (rhsBody x).map f) :
    (evalStateOps symAddr ro (.pure op args :: rest) env rw).bind cont =
      (let x := rhsVal; rhsBody x).map f := by
  rw [evalStateOps_pure_step hna, hv]; exact hrest rhsVal

/-- Lockstep `let`-preserving pure-op step for `BitVec 32` in `evalStateOps`. -/
theorem evalStateOps_pure_let32_map {α : Type} {f : α → List Val × List RWRegion}
    {symAddr : SymId → BitVec 64} {ro : List ReadRegion}
    {op : PureOp} {args : List Nat} {rest : List Op} {env : List Val} {rw : List RWRegion}
    {cont : List Val × List RWRegion → Option (List Val × List RWRegion)}
    {rhsVal : BitVec 32} {rhsBody : BitVec 32 → Option α}
    (hna : isStateOp (.pure op args) = true)
    (hv : evalPureOp symAddr (fun _ => 0#64) op (envGetList env args) = .i32 rhsVal)
    (hrest : ∀ x : BitVec 32,
      (evalStateOps symAddr ro rest (.i32 x :: env) rw).bind cont = (rhsBody x).map f) :
    (evalStateOps symAddr ro (.pure op args :: rest) env rw).bind cont =
      (let x := rhsVal; rhsBody x).map f := by
  rw [evalStateOps_pure_step hna, hv]; exact hrest rhsVal

/-- Lockstep `let`-preserving pure-op step for `BitVec 128` in `evalStateOps`. -/
theorem evalStateOps_pure_let128_map {α : Type} {f : α → List Val × List RWRegion}
    {symAddr : SymId → BitVec 64} {ro : List ReadRegion}
    {op : PureOp} {args : List Nat} {rest : List Op} {env : List Val} {rw : List RWRegion}
    {cont : List Val × List RWRegion → Option (List Val × List RWRegion)}
    {rhsVal : BitVec 128} {rhsBody : BitVec 128 → Option α}
    (hna : isStateOp (.pure op args) = true)
    (hv : evalPureOp symAddr (fun _ => 0#64) op (envGetList env args) = .v128 rhsVal)
    (hrest : ∀ x : BitVec 128,
      (evalStateOps symAddr ro rest (.v128 x :: env) rw).bind cont = (rhsBody x).map f) :
    (evalStateOps symAddr ro (.pure op args :: rest) env rw).bind cont =
      (let x := rhsVal; rhsBody x).map f := by
  rw [evalStateOps_pure_step hna, hv]; exact hrest rhsVal

/-- Lockstep `let`-preserving pure-op step for `PState` flags in `evalStateOps`. -/
theorem evalStateOps_pure_letFlags_map {α : Type} {f : α → List Val × List RWRegion}
    {symAddr : SymId → BitVec 64} {ro : List ReadRegion}
    {op : PureOp} {args : List Nat} {rest : List Op} {env : List Val} {rw : List RWRegion}
    {cont : List Val × List RWRegion → Option (List Val × List RWRegion)}
    {rhsVal : PState} {rhsBody : PState → Option α}
    (hna : isStateOp (.pure op args) = true)
    (hv : evalPureOp symAddr (fun _ => 0#64) op (envGetList env args) = .flags rhsVal)
    (hrest : ∀ x : PState,
      (evalStateOps symAddr ro rest (.flags x :: env) rw).bind cont = (rhsBody x).map f) :
    (evalStateOps symAddr ro (.pure op args :: rest) env rw).bind cont =
      (let x := rhsVal; rhsBody x).map f := by
  rw [evalStateOps_pure_step hna, hv]; exact hrest rhsVal

/-- LHS-only pure-op step in `evalStateOps` (for dead ops or `let`-free RHS goals; never traverses RHS). -/
theorem evalStateOps_pure_step_val_map {α : Type}
    {symAddr : SymId → BitVec 64} {ro : List ReadRegion}
    {op : PureOp} {args : List Nat} {rest : List Op} {env : List Val} {rw : List RWRegion}
    {cont : List Val × List RWRegion → Option α} {v : Val} {rhs : Option α}
    (hna : isStateOp (.pure op args) = true)
    (hv : evalPureOp symAddr (fun _ => 0#64) op (envGetList env args) = v)
    (hrest : (evalStateOps symAddr ro rest (v :: env) rw).bind cont = rhs) :
    (evalStateOps symAddr ro (.pure op args :: rest) env rw).bind cont = rhs := by
  rw [evalStateOps_pure_step hna, hv]; exact hrest

/-- Lockstep `let` match for a `BitVec 64` at the head of `env` in `evalStateOps`. -/
theorem evalStateOps_head_let64_map {α : Type} {f : α → List Val × List RWRegion}
    {symAddr : SymId → BitVec 64} {ro : List ReadRegion}
    {ops : List Op} {env : List Val} {rw : List RWRegion}
    {cont : List Val × List RWRegion → Option (List Val × List RWRegion)}
    {val rhsVal : BitVec 64} {rhsBody : BitVec 64 → Option α}
    (hv : val = rhsVal)
    (hrest : ∀ x : BitVec 64,
      (evalStateOps symAddr ro ops (.i64 x :: env) rw).bind cont = (rhsBody x).map f) :
    (evalStateOps symAddr ro ops (.i64 val :: env) rw).bind cont =
      (let x := rhsVal; rhsBody x).map f := by
  subst hv; exact hrest val

/-- Lockstep `let` match for a `BitVec 32` at the head of `env` in `evalStateOps`. -/
theorem evalStateOps_head_let32_map {α : Type} {f : α → List Val × List RWRegion}
    {symAddr : SymId → BitVec 64} {ro : List ReadRegion}
    {ops : List Op} {env : List Val} {rw : List RWRegion}
    {cont : List Val × List RWRegion → Option (List Val × List RWRegion)}
    {val rhsVal : BitVec 32} {rhsBody : BitVec 32 → Option α}
    (hv : val = rhsVal)
    (hrest : ∀ x : BitVec 32,
      (evalStateOps symAddr ro ops (.i32 x :: env) rw).bind cont = (rhsBody x).map f) :
    (evalStateOps symAddr ro ops (.i32 val :: env) rw).bind cont =
      (let x := rhsVal; rhsBody x).map f := by
  subst hv; exact hrest val

/-- Lockstep `let` match for a `BitVec 128` at the head of `env` in `evalStateOps`. -/
theorem evalStateOps_head_let128_map {α : Type} {f : α → List Val × List RWRegion}
    {symAddr : SymId → BitVec 64} {ro : List ReadRegion}
    {ops : List Op} {env : List Val} {rw : List RWRegion}
    {cont : List Val × List RWRegion → Option (List Val × List RWRegion)}
    {val rhsVal : BitVec 128} {rhsBody : BitVec 128 → Option α}
    (hv : val = rhsVal)
    (hrest : ∀ x : BitVec 128,
      (evalStateOps symAddr ro ops (.v128 x :: env) rw).bind cont = (rhsBody x).map f) :
    (evalStateOps symAddr ro ops (.v128 val :: env) rw).bind cont =
      (let x := rhsVal; rhsBody x).map f := by
  subst hv; exact hrest val

/-- Lockstep `let` match for the second `BitVec 64` in `env` (`lo` word of `loadPair64`) in `evalStateOps`. -/
theorem evalStateOps_head1_let64_map {α : Type} {f : α → List Val × List RWRegion}
    {symAddr : SymId → BitVec 64} {ro : List ReadRegion}
    {ops : List Op} {vHi : Val} {env : List Val} {rw : List RWRegion}
    {cont : List Val × List RWRegion → Option (List Val × List RWRegion)}
    {val rhsVal : BitVec 64} {rhsBody : BitVec 64 → Option α}
    (hv : val = rhsVal)
    (hrest : ∀ x : BitVec 64,
      (evalStateOps symAddr ro ops (vHi :: .i64 x :: env) rw).bind cont = (rhsBody x).map f) :
    (evalStateOps symAddr ro ops (vHi :: .i64 val :: env) rw).bind cont =
      (let x := rhsVal; rhsBody x).map f := by
  subst hv; exact hrest val

/-- Direct congruence for `Op.load` against `Option.map f (m >>= k)` (zero whole-goal `dsimp`). -/
theorem evalStateOps_load_congr_map {α : Type} {f : α → List Val × List RWRegion}
    {symAddr : SymId → BitVec 64} {ro : List ReadRegion}
    {w : MemWidth} {signed out64 : Bool} {addrIdx : Nat} {rest : List Op}
    {env : List Val} {rw : List RWRegion}
    {cont : List Val × List RWRegion → Option (List Val × List RWRegion)}
    {rhsAddr : BitVec 64} {rhsK : List (BitVec 8) → Option α}
    (haddr : (envGet env addrIdx).as64 = rhsAddr)
    (hrest : ∀ bs : List (BitVec 8),
      (evalStateOps symAddr ro rest (decodeLoadVal w signed out64 bs :: env) rw).bind cont =
        (rhsK bs).map f) :
    (evalStateOps symAddr ro (.load w signed out64 addrIdx :: rest) env rw).bind cont =
      ((readStateMem ro rw rhsAddr w).bind rhsK).map f := by
  rw [evalStateOps_load_step, haddr]
  exact option_bind_bind_congr_map _ _ _ _ _ hrest

/-- Direct congruence for `Op.loadPair64` against `Option.map f (m >>= k)`. -/
theorem evalStateOps_loadPair64_congr_map {α : Type} {f : α → List Val × List RWRegion}
    {symAddr : SymId → BitVec 64} {ro : List ReadRegion}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {rw : List RWRegion}
    {cont : List Val × List RWRegion → Option (List Val × List RWRegion)}
    {rhsAddr : BitVec 64} {rhsK : List (BitVec 8) → Option α}
    (haddr : (envGet env addrIdx).as64 = rhsAddr)
    (hrest : ∀ bs : List (BitVec 8),
      (evalStateOps symAddr ro rest
        (.i64 (Arm64.word64OfBytesLE (bs.drop 8) 0) ::
         .i64 (Arm64.word64OfBytesLE (bs.take 8) 0) :: env) rw).bind cont =
        (rhsK bs).map f) :
    (evalStateOps symAddr ro (.loadPair64 addrIdx :: rest) env rw).bind cont =
      ((readStateMem16 ro rw rhsAddr).bind rhsK).map f := by
  rw [evalStateOps_loadPair64_step, haddr]
  exact option_bind_bind_congr_map _ _ _ _ _ hrest

/-- Direct congruence for `Op.loadD` against `Option.map f (m >>= k)`. -/
theorem evalStateOps_loadD_congr_map {α : Type} {f : α → List Val × List RWRegion}
    {symAddr : SymId → BitVec 64} {ro : List ReadRegion}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {rw : List RWRegion}
    {cont : List Val × List RWRegion → Option (List Val × List RWRegion)}
    {rhsAddr : BitVec 64} {rhsK : List (BitVec 8) → Option α}
    (haddr : (envGet env addrIdx).as64 = rhsAddr)
    (hrest : ∀ bs : List (BitVec 8),
      (evalStateOps symAddr ro rest
        (.v128 ((Arm64.word64OfBytesLE bs 0).zeroExtend 128) :: env) rw).bind cont =
        (rhsK bs).map f) :
    (evalStateOps symAddr ro (.loadD addrIdx :: rest) env rw).bind cont =
      ((readStateMem ro rw rhsAddr .X64).bind rhsK).map f := by
  rw [evalStateOps_loadD_step, haddr]
  exact option_bind_bind_congr_map _ _ _ _ _ hrest

/-- Direct congruence for `Op.store` against `Option.map f (m >>= k)`. -/
theorem evalStateOps_store_congr_map {α : Type} {f : α → List Val × List RWRegion}
    {symAddr : SymId → BitVec 64} {ro : List ReadRegion}
    {w : MemWidth} {addrIdx valIdx : Nat} {rest : List Op}
    {env : List Val} {rw : List RWRegion}
    {cont : List Val × List RWRegion → Option (List Val × List RWRegion)}
    {rhsAddr : BitVec 64} {rhsBytes : List (BitVec 8)} {rhsK : List RWRegion → Option α}
    (haddr : (envGet env addrIdx).as64 = rhsAddr)
    (hbytes : encodeStoreVal w (envGet env valIdx) = rhsBytes)
    (hrest : ∀ rw' : List RWRegion,
      (evalStateOps symAddr ro rest env rw').bind cont = (rhsK rw').map f) :
    (evalStateOps symAddr ro (.store w addrIdx valIdx :: rest) env rw).bind cont =
      ((writeRWRegions rw rhsAddr rhsBytes).bind rhsK).map f := by
  rw [evalStateOps_store_step, haddr, hbytes]
  exact option_bind_bind_congr_map _ _ _ _ _ hrest

/-- Direct congruence for `Op.storePair64` against `Option.map f (m >>= k)`. -/
theorem evalStateOps_storePair64_congr_map {α : Type} {f : α → List Val × List RWRegion}
    {symAddr : SymId → BitVec 64} {ro : List ReadRegion}
    {addrIdx val1Idx val2Idx : Nat} {rest : List Op}
    {env : List Val} {rw : List RWRegion}
    {cont : List Val × List RWRegion → Option (List Val × List RWRegion)}
    {rhsAddr : BitVec 64} {rhsBytes : List (BitVec 8)} {rhsK : List RWRegion → Option α}
    (haddr : (envGet env addrIdx).as64 = rhsAddr)
    (hbytes : Arm64.leBytes64 (envGet env val1Idx).as64 ++
              Arm64.leBytes64 (envGet env val2Idx).as64 = rhsBytes)
    (hrest : ∀ rw' : List RWRegion,
      (evalStateOps symAddr ro rest env rw').bind cont = (rhsK rw').map f) :
    (evalStateOps symAddr ro (.storePair64 addrIdx val1Idx val2Idx :: rest) env rw).bind cont =
      ((writeRWRegions rw rhsAddr rhsBytes).bind rhsK).map f := by
  rw [evalStateOps_storePair64_step, haddr, hbytes]
  exact option_bind_bind_congr_map _ _ _ _ _ hrest

section StateMetaHelpers

open Lean Meta Elab Tactic

namespace Meta

/-- Normalize ONLY the `ops` and `env` arguments of `evalStateOps` (flattening Lean's >32-element
    `have y := ...` / `let y := ...` list chunks and `List.reverse`) without touching the RHS. -/
meta def normalizeStateOpsHead (g : MVarId) : MetaM MVarId :=
  g.withContext do
    let target ← g.getType
    let some (eqTy, lhs, rhs) := target.eq? | return g
    if !lhs.isAppOfArity ``Option.bind 4 then return g
    let lhsArgs := lhs.getAppArgs
    let m := lhsArgs[2]!
    let cont := lhsArgs[3]!
    if !m.isAppOfArity ``VDec.Extract.evalStateOps 5 then return g
    let mArgs := m.getAppArgs
    let symAddr := mArgs[0]!
    let ro := mArgs[1]!
    let ops0 := mArgs[2]!
    let env := mArgs[3]!
    let rw := mArgs[4]!
    let ops1 ← projBasicBlockField ops0
    let ops' ← if (ops1.find? (·.isLet)).isSome then Lean.Meta.zetaReduce ops1 else pure ops1
    let env' ← normalizeValEnv env
    if ops' == ops0 && env' == env then return g
    let m' := mkApp5 (mkConst ``VDec.Extract.evalStateOps) symAddr ro ops' env' rw
    let lhs' := mkApp4 (mkConst ``Option.bind [0, 0]) lhsArgs[0]! lhsArgs[1]! m' cont
    let target' := mkApp3 (mkConst ``Eq [1]) eqTy lhs' rhs
    g.replaceTargetDefEq target'

/-- Single-step `evalStateOps` in lockstep with a RHS `Option.map f (let x := v; body)` without
    zeta-inlining or traversing the RHS. Returns `some g'` if one `.pure` op was stepped. -/
meta def stepStateOpOne (zeroFn : Expr) (g : MVarId) : MetaM (Option MVarId) :=
  g.withContext do
    let target ← g.getType
    let some (_, lhs, rhs) := target.eq? | return none
    if !lhs.isAppOfArity ``Option.bind 4 then return none
    let lhsArgs := lhs.getAppArgs
    let m := lhsArgs[2]!
    let cont := lhsArgs[3]!
    if !m.isAppOfArity ``VDec.Extract.evalStateOps 5 then return none
    let mArgs := m.getAppArgs
    let symAddr := mArgs[0]!
    let ro := mArgs[1]!
    let ops := mArgs[2]!
    let env := mArgs[3]!
    let rw := mArgs[4]!
    if !ops.isAppOfArity ``List.cons 3 then return none
    let headOp := ops.getAppArgs[1]!
    let rest := ops.getAppArgs[2]!
    if !headOp.isAppOfArity ``VDec.IR.Op.pure 2 then return none
    let op := headOp.getAppArgs[0]!
    let opArgs := headOp.getAppArgs[1]!
    let vRed ← reducePureOpHead symAddr zeroFn op env opArgs
    let rflHna := mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Bool) (mkConst ``Bool.true)
    if rhs.isAppOfArity ``Option.map 4 then
      let rhsArgs := rhs.getAppArgs
      let αR := rhsArgs[0]!
      let βR := rhsArgs[1]!
      let f := rhsArgs[2]!
      let inner := rhsArgs[3]!
      if let Expr.letE n ty val body _ := inner then
        if let some valCtor := classifyValTy ty then
          if vRed.isAppOfArity valCtor 1 then
            let eqOk ← fastValPayloadEq vRed.appArg! val
            if eqOk then
              let lemName := match valCtor with
                | ``VDec.IR.Val.i64 => ``VDec.Extract.evalStateOps_pure_let64_map
                | ``VDec.IR.Val.i32 => ``VDec.Extract.evalStateOps_pure_let32_map
                | ``VDec.IR.Val.v128 => ``VDec.Extract.evalStateOps_pure_let128_map
                | _ => ``VDec.Extract.evalStateOps_pure_letFlags_map
              let rhsBody := Expr.lam n ty body .default
              let expected := mkApp (mkConst valCtor) val
              let rflHv := mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``VDec.IR.Val) expected
              let newEnv := mkValCons (mkApp (mkConst valCtor) (.bvar 0)) env
              let newLhs := mkApp4 (mkConst ``Option.bind [0, 0]) lhsArgs[0]! lhsArgs[1]!
                (mkApp5 (mkConst ``VDec.Extract.evalStateOps) symAddr ro rest newEnv rw) cont
              let newRhs := mkApp4 (mkConst ``Option.map [0, 0]) αR βR f body
              let nextType := Expr.forallE n ty (mkApp3 (mkConst ``Eq [1]) (mkApp (mkConst ``Option [0]) βR) newLhs newRhs) .default
              let mvarRest ← mkFreshExprSyntheticOpaqueMVar nextType
              let proof := mkAppN (mkConst lemName)
                #[αR, f, symAddr, ro, op, opArgs, rest, env, rw, cont, val, rhsBody, rflHna, rflHv, mvarRest]
              g.assign proof
              let (_, g') ← mvarRest.mvarId!.intro1P
              return some g'
    let rflHv := mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``VDec.IR.Val) vRed
    let newEnv := mkValCons vRed env
    let newLhs := mkApp4 (mkConst ``Option.bind [0, 0]) lhsArgs[0]! lhsArgs[1]!
      (mkApp5 (mkConst ``VDec.Extract.evalStateOps) symAddr ro rest newEnv rw) cont
    let nextType := mkApp3 (mkConst ``Eq [1]) (mkApp (mkConst ``Option [0]) lhsArgs[1]!) newLhs rhs
    let mvarRest ← mkFreshExprSyntheticOpaqueMVar nextType
    let proof := mkAppN (mkConst ``VDec.Extract.evalStateOps_pure_step_val_map)
      #[lhsArgs[1]!, symAddr, ro, op, opArgs, rest, env, rw, cont, vRed, rhs, rflHna, rflHv, mvarRest]
    g.assign proof
    return some mvarRest.mvarId!

/-- Match post-load `let` binding(s) on the RHS against head(s) of `evalStateOps`'s `env`. -/
meta def stepStateHeadLet (idx : Nat) (g : MVarId) : MetaM MVarId :=
  g.withContext do
    let target ← g.getType
    let some (_, lhs, rhs) := target.eq? | return g
    if !lhs.isAppOfArity ``Option.bind 4 || !rhs.isAppOfArity ``Option.map 4 then return g
    let lhsArgs := lhs.getAppArgs
    let m := lhsArgs[2]!
    let cont := lhsArgs[3]!
    if !m.isAppOfArity ``VDec.Extract.evalStateOps 5 then return g
    let mArgs := m.getAppArgs
    let symAddr := mArgs[0]!
    let ro := mArgs[1]!
    let ops := mArgs[2]!
    let env := mArgs[3]!
    let rw := mArgs[4]!
    let rhsArgs := rhs.getAppArgs
    let αR := rhsArgs[0]!
    let βR := rhsArgs[1]!
    let f := rhsArgs[2]!
    let inner := rhsArgs[3]!
    let Expr.letE n ty val body _ := inner | return g
    if idx == 0 then
      if !env.isAppOfArity ``List.cons 3 then return g
      let hd := env.getAppArgs[1]!
      let tl := env.getAppArgs[2]!
      let some valCtor := classifyValTy ty | return g
      if valCtor == ``VDec.IR.Val.flags then return g
      if !hd.isAppOfArity valCtor 1 then return g
      let hdVal := hd.appArg!
      let eqOk ← withNewMCtxDepth do try isDefEq hdVal val catch _ => pure false
      if !eqOk then return g
      let lemName := match valCtor with
        | ``VDec.IR.Val.i64 => ``VDec.Extract.evalStateOps_head_let64_map
        | ``VDec.IR.Val.i32 => ``VDec.Extract.evalStateOps_head_let32_map
        | _ => ``VDec.Extract.evalStateOps_head_let128_map
      let rhsBody := Expr.lam n ty body .default
      let rflHv := mkApp2 (mkConst ``Eq.refl [1]) ty val
      let newEnv := mkValCons (mkApp (mkConst valCtor) (.bvar 0)) tl
      let newLhs := mkApp4 (mkConst ``Option.bind [0, 0]) lhsArgs[0]! lhsArgs[1]!
        (mkApp5 (mkConst ``VDec.Extract.evalStateOps) symAddr ro ops newEnv rw) cont
      let newRhs := mkApp4 (mkConst ``Option.map [0, 0]) αR βR f body
      let nextType := Expr.forallE n ty (mkApp3 (mkConst ``Eq [1]) (mkApp (mkConst ``Option [0]) βR) newLhs newRhs) .default
      let mvarRest ← mkFreshExprSyntheticOpaqueMVar nextType
      let proof := mkAppN (mkConst lemName)
        #[αR, f, symAddr, ro, ops, tl, rw, cont, hdVal, val, rhsBody, rflHv, mvarRest]
      g.assign proof
      let (_, g') ← mvarRest.mvarId!.intro1P
      return g'
    else
      if !env.isAppOfArity ``List.cons 3 then return g
      let vHi := env.getAppArgs[1]!
      let env1 := env.getAppArgs[2]!
      if !env1.isAppOfArity ``List.cons 3 then return g
      let hd1 := env1.getAppArgs[1]!
      let tl := env1.getAppArgs[2]!
      if classifyValTy ty != some ``VDec.IR.Val.i64 then return g
      if !hd1.isAppOfArity ``VDec.IR.Val.i64 1 then return g
      let hdVal := hd1.appArg!
      let eqOk ← withNewMCtxDepth do try isDefEq hdVal val catch _ => pure false
      if !eqOk then return g
      let rhsBody := Expr.lam n ty body .default
      let rflHv := mkApp2 (mkConst ``Eq.refl [1]) ty val
      let newEnv := mkValCons vHi (mkValCons (mkApp (mkConst ``VDec.IR.Val.i64) (.bvar 0)) tl)
      let newLhs := mkApp4 (mkConst ``Option.bind [0, 0]) lhsArgs[0]! lhsArgs[1]!
        (mkApp5 (mkConst ``VDec.Extract.evalStateOps) symAddr ro ops newEnv rw) cont
      let newRhs := mkApp4 (mkConst ``Option.map [0, 0]) αR βR f body
      let nextType := Expr.forallE n ty (mkApp3 (mkConst ``Eq [1]) (mkApp (mkConst ``Option [0]) βR) newLhs newRhs) .default
      let mvarRest ← mkFreshExprSyntheticOpaqueMVar nextType
      let proof := mkAppN (mkConst ``VDec.Extract.evalStateOps_head1_let64_map)
        #[αR, f, symAddr, ro, ops, vHi, tl, rw, cont, hdVal, val, rhsBody, rflHv, mvarRest]
      g.assign proof
      let (_, g') ← mvarRest.mvarId!.intro1P
      return g'

/-- Zero-`dsimp` MetaM step for `Op.load` in `evalStateOps` against `Option.map f (m >>= k)`. -/
meta def stepStateLoadFast (g : MVarId) : MetaM (Option MVarId) :=
  g.withContext do
    let target ← g.getType
    let some (_, lhs, rhs) := target.eq? | return none
    if !lhs.isAppOfArity ``Option.bind 4 || !rhs.isAppOfArity ``Option.map 4 then return none
    let lhsArgs := lhs.getAppArgs
    let m := lhsArgs[2]!
    let cont := lhsArgs[3]!
    if !m.isAppOfArity ``VDec.Extract.evalStateOps 5 then return none
    let mArgs := m.getAppArgs
    let symAddr := mArgs[0]!
    let ro := mArgs[1]!
    let ops := mArgs[2]!
    let env := mArgs[3]!
    let rw := mArgs[4]!
    if !ops.isAppOfArity ``List.cons 3 then return none
    let headOp := ops.getAppArgs[1]!
    let rest := ops.getAppArgs[2]!
    if !headOp.isAppOfArity ``VDec.IR.Op.load 4 then return none
    let opArgs := headOp.getAppArgs
    let w := opArgs[0]!
    let signed := opArgs[1]!
    let out64 := opArgs[2]!
    let addrIdx := opArgs[3]!
    let rhsArgs := rhs.getAppArgs
    let αR := rhsArgs[0]!
    let βR := rhsArgs[1]!
    let f := rhsArgs[2]!
    let inner := rhsArgs[3]!
    let some (rhsM, rhsK) := unwrapOptionBindHead inner | return none
    if !rhsM.isAppOfArity ``VDec.Extract.readStateMem 4 then return none
    let rhsAddr := rhsM.getAppArgs[2]!
    let some idx := addrIdx.nat? | return none
    let some vAddr := listConsGet? env idx | return none
    let lhsAddr ← valAs64Expr vAddr
    let addrOk ← fastValPayloadEq lhsAddr rhsAddr
    if !addrOk then return none
    let bsTy := mkApp (mkConst ``List [0]) (mkApp (mkConst ``BitVec) (mkNatLit 8))
    let rflAddr := mkApp2 (mkConst ``Eq.refl [1]) (mkApp (mkConst ``BitVec) (mkNatLit 64)) rhsAddr
    let bodyVal := mkApp4 (mkConst ``VDec.IR.decodeLoadVal) w signed out64 (.bvar 0)
    let newEnv := mkValCons bodyVal env
    let newLhs := mkApp4 (mkConst ``Option.bind [0, 0]) lhsArgs[0]! lhsArgs[1]!
      (mkApp5 (mkConst ``VDec.Extract.evalStateOps) symAddr ro rest newEnv rw) cont
    let rhsBody := match rhsK with
      | .lam _ _ b _ => b
      | _ => mkApp rhsK (.bvar 0)
    let bsName := match rhsK with | .lam n _ _ _ => n | _ => `bs
    let newRhs := mkApp4 (mkConst ``Option.map [0, 0]) αR βR f rhsBody
    let nextType := Expr.forallE bsName bsTy
      (mkApp3 (mkConst ``Eq [1]) (mkApp (mkConst ``Option [0]) βR) newLhs newRhs) .default
    let mvarRest ← mkFreshExprSyntheticOpaqueMVar nextType
    let proof := mkAppN (mkConst ``VDec.Extract.evalStateOps_load_congr_map)
      #[αR, f, symAddr, ro, w, signed, out64, addrIdx, rest, env, rw, cont, rhsAddr, rhsK, rflAddr, mvarRest]
    g.assign proof
    let (bsFVar, g1) ← mvarRest.mvarId!.intro1P
    -- Reduce ONLY `decodeLoadVal w signed out64 bsFVar` in the head of `env` (O(1), zero RHS touch)
    let g2 ← g1.withContext do
      let decRed ← reduceDecodeLoad w signed out64 (.fvar bsFVar)
      let t1 ← g1.getType
      let some (eqTy1, lhs1, rhs1) := t1.eq? | return g1
      let lhsArgs1 := lhs1.getAppArgs
      let m1 := lhsArgs1[2]!
      let mArgs1 := m1.getAppArgs
      let newEnv1 := mkValCons decRed env
      let m1' := mkApp5 (mkConst ``VDec.Extract.evalStateOps) mArgs1[0]! mArgs1[1]! mArgs1[2]! newEnv1 mArgs1[4]!
      let lhs1' := mkApp4 (mkConst ``Option.bind [0, 0]) lhsArgs1[0]! lhsArgs1[1]! m1' lhsArgs1[3]!
      g1.replaceTargetDefEq (mkApp3 (mkConst ``Eq [1]) eqTy1 lhs1' rhs1)
    let g3 ← stepStateHeadLet 0 g2
    return some g3

/-- Zero-`dsimp` MetaM step for `Op.loadPair64` in `evalStateOps` against `Option.map f (m >>= k)`. -/
meta def stepStateLoadPair64Fast (g : MVarId) : MetaM (Option MVarId) :=
  g.withContext do
    let target ← g.getType
    let some (_, lhs, rhs) := target.eq? | return none
    if !lhs.isAppOfArity ``Option.bind 4 || !rhs.isAppOfArity ``Option.map 4 then return none
    let lhsArgs := lhs.getAppArgs
    let m := lhsArgs[2]!
    let cont := lhsArgs[3]!
    if !m.isAppOfArity ``VDec.Extract.evalStateOps 5 then return none
    let mArgs := m.getAppArgs
    let symAddr := mArgs[0]!; let ro := mArgs[1]!; let ops := mArgs[2]!; let env := mArgs[3]!; let rw := mArgs[4]!
    if !ops.isAppOfArity ``List.cons 3 then return none
    let headOp := ops.getAppArgs[1]!; let rest := ops.getAppArgs[2]!
    if !headOp.isAppOfArity ``VDec.IR.Op.loadPair64 1 then return none
    let addrIdx := headOp.getAppArgs[0]!
    let rhsArgs := rhs.getAppArgs
    let αR := rhsArgs[0]!; let βR := rhsArgs[1]!; let f := rhsArgs[2]!; let inner := rhsArgs[3]!
    let some (rhsM, rhsK) := unwrapOptionBindHead inner | return none
    if !rhsM.isAppOfArity ``VDec.Extract.readStateMem16 3 then return none
    let rhsAddr := rhsM.getAppArgs[2]!
    let some idx := addrIdx.nat? | return none
    let some vAddr := listConsGet? env idx | return none
    let lhsAddr ← valAs64Expr vAddr
    let addrOk ← fastValPayloadEq lhsAddr rhsAddr
    if !addrOk then return none
    let bv8Ty := mkApp (mkConst ``BitVec) (mkNatLit 8)
    let bsTy := mkApp (mkConst ``List [0]) bv8Ty
    let rflAddr := mkApp2 (mkConst ``Eq.refl [1]) (mkApp (mkConst ``BitVec) (mkNatLit 64)) rhsAddr
    let vHi := mkApp (mkConst ``VDec.IR.Val.i64)
      (mkApp2 (mkConst ``Arm64.word64OfBytesLE) (mkApp3 (mkConst ``List.drop [0]) bv8Ty (mkNatLit 8) (.bvar 0)) (mkNatLit 0))
    let vLo := mkApp (mkConst ``VDec.IR.Val.i64)
      (mkApp2 (mkConst ``Arm64.word64OfBytesLE) (mkApp3 (mkConst ``List.take [0]) bv8Ty (mkNatLit 8) (.bvar 0)) (mkNatLit 0))
    let newEnv := mkValCons vHi (mkValCons vLo env)
    let newLhs := mkApp4 (mkConst ``Option.bind [0, 0]) lhsArgs[0]! lhsArgs[1]!
      (mkApp5 (mkConst ``VDec.Extract.evalStateOps) symAddr ro rest newEnv rw) cont
    let rhsBody := match rhsK with | .lam _ _ b _ => b | _ => mkApp rhsK (.bvar 0)
    let bsName := match rhsK with | .lam n _ _ _ => n | _ => `bs
    let newRhs := mkApp4 (mkConst ``Option.map [0, 0]) αR βR f rhsBody
    let nextType := Expr.forallE bsName bsTy
      (mkApp3 (mkConst ``Eq [1]) (mkApp (mkConst ``Option [0]) βR) newLhs newRhs) .default
    let mvarRest ← mkFreshExprSyntheticOpaqueMVar nextType
    let proof := mkAppN (mkConst ``VDec.Extract.evalStateOps_loadPair64_congr_map)
      #[αR, f, symAddr, ro, addrIdx, rest, env, rw, cont, rhsAddr, rhsK, rflAddr, mvarRest]
    g.assign proof
    let (_, g1) ← mvarRest.mvarId!.intro1P
    let g2 ← stepStateHeadLet 1 g1
    let g3 ← stepStateHeadLet 0 g2
    return some g3

/-- Zero-`dsimp` MetaM step for `Op.loadD` in `evalStateOps` against `Option.map f (m >>= k)`. -/
meta def stepStateLoadDFast (g : MVarId) : MetaM (Option MVarId) :=
  g.withContext do
    let target ← g.getType
    let some (_, lhs, rhs) := target.eq? | return none
    if !lhs.isAppOfArity ``Option.bind 4 || !rhs.isAppOfArity ``Option.map 4 then return none
    let lhsArgs := lhs.getAppArgs
    let m := lhsArgs[2]!; let cont := lhsArgs[3]!
    if !m.isAppOfArity ``VDec.Extract.evalStateOps 5 then return none
    let mArgs := m.getAppArgs
    let symAddr := mArgs[0]!; let ro := mArgs[1]!; let ops := mArgs[2]!; let env := mArgs[3]!; let rw := mArgs[4]!
    if !ops.isAppOfArity ``List.cons 3 then return none
    let headOp := ops.getAppArgs[1]!; let rest := ops.getAppArgs[2]!
    if !headOp.isAppOfArity ``VDec.IR.Op.loadD 1 then return none
    let addrIdx := headOp.getAppArgs[0]!
    let rhsArgs := rhs.getAppArgs
    let αR := rhsArgs[0]!; let βR := rhsArgs[1]!; let f := rhsArgs[2]!; let inner := rhsArgs[3]!
    let some (rhsM, rhsK) := unwrapOptionBindHead inner | return none
    if !rhsM.isAppOfArity ``VDec.Extract.readStateMem 4 then return none
    let rhsAddr := rhsM.getAppArgs[2]!
    let some idx := addrIdx.nat? | return none
    let some vAddr := listConsGet? env idx | return none
    let lhsAddr ← valAs64Expr vAddr
    let addrOk ← fastValPayloadEq lhsAddr rhsAddr
    if !addrOk then return none
    let bsTy := mkApp (mkConst ``List [0]) (mkApp (mkConst ``BitVec) (mkNatLit 8))
    let rflAddr := mkApp2 (mkConst ``Eq.refl [1]) (mkApp (mkConst ``BitVec) (mkNatLit 64)) rhsAddr
    let v128 := mkApp (mkConst ``VDec.IR.Val.v128)
      (mkApp3 (mkConst ``BitVec.zeroExtend) (mkNatLit 64) (mkNatLit 128)
        (mkApp2 (mkConst ``Arm64.word64OfBytesLE) (.bvar 0) (mkNatLit 0)))
    let newEnv := mkValCons v128 env
    let newLhs := mkApp4 (mkConst ``Option.bind [0, 0]) lhsArgs[0]! lhsArgs[1]!
      (mkApp5 (mkConst ``VDec.Extract.evalStateOps) symAddr ro rest newEnv rw) cont
    let rhsBody := match rhsK with | .lam _ _ b _ => b | _ => mkApp rhsK (.bvar 0)
    let bsName := match rhsK with | .lam n _ _ _ => n | _ => `bs
    let newRhs := mkApp4 (mkConst ``Option.map [0, 0]) αR βR f rhsBody
    let nextType := Expr.forallE bsName bsTy
      (mkApp3 (mkConst ``Eq [1]) (mkApp (mkConst ``Option [0]) βR) newLhs newRhs) .default
    let mvarRest ← mkFreshExprSyntheticOpaqueMVar nextType
    let proof := mkAppN (mkConst ``VDec.Extract.evalStateOps_loadD_congr_map)
      #[αR, f, symAddr, ro, addrIdx, rest, env, rw, cont, rhsAddr, rhsK, rflAddr, mvarRest]
    g.assign proof
    let (_, g1) ← mvarRest.mvarId!.intro1P
    let g2 ← stepStateHeadLet 0 g1
    return some g2

/-- Zero-`dsimp` MetaM step for `Op.store` in `evalStateOps` against `Option.map f (m >>= k)`. -/
meta def stepStateStoreFast (g : MVarId) : MetaM (Option MVarId) :=
  g.withContext do
    let target ← g.getType
    let some (_, lhs, rhs) := target.eq? | return none
    if !lhs.isAppOfArity ``Option.bind 4 || !rhs.isAppOfArity ``Option.map 4 then return none
    let lhsArgs := lhs.getAppArgs
    let m := lhsArgs[2]!; let cont := lhsArgs[3]!
    if !m.isAppOfArity ``VDec.Extract.evalStateOps 5 then return none
    let mArgs := m.getAppArgs
    let symAddr := mArgs[0]!; let ro := mArgs[1]!; let ops := mArgs[2]!; let env := mArgs[3]!; let rw := mArgs[4]!
    if !ops.isAppOfArity ``List.cons 3 then return none
    let headOp := ops.getAppArgs[1]!; let rest := ops.getAppArgs[2]!
    if !headOp.isAppOfArity ``VDec.IR.Op.store 3 then return none
    let w := headOp.getAppArgs[0]!; let addrIdx := headOp.getAppArgs[1]!; let valIdx := headOp.getAppArgs[2]!
    let rhsArgs := rhs.getAppArgs
    let αR := rhsArgs[0]!; let βR := rhsArgs[1]!; let f := rhsArgs[2]!; let inner := rhsArgs[3]!
    let some (rhsM, rhsK) := unwrapOptionBindHead inner | return none
    if !rhsM.isAppOfArity ``VDec.Extract.writeRWRegions 3 then return none
    let rhsAddr := rhsM.getAppArgs[1]!; let rhsBytes := rhsM.getAppArgs[2]!
    let some aIdx := addrIdx.nat? | return none
    let some vIdx := valIdx.nat? | return none
    let some vAddr := listConsGet? env aIdx | return none
    let some vVal := listConsGet? env vIdx | return none
    let lhsAddr ← valAs64Expr vAddr
    let addrOk ← fastValPayloadEq lhsAddr rhsAddr
    if !addrOk then return none
    let encRaw := mkApp2 (mkConst ``VDec.IR.encodeStoreVal) w vVal
    let encRed ← withTransparency .reducible (whnf encRaw)
    let encFolded := foldValAs encRed
    let bytesOk ← withTransparency .reducible (isDefEq encFolded rhsBytes)
    if !bytesOk then return none
    let bsTy := mkApp (mkConst ``List [0]) (mkApp (mkConst ``BitVec) (mkNatLit 8))
    let rwTy := mkApp (mkConst ``List [0]) (mkConst ``VDec.Extract.RWRegion)
    let rflAddr := mkApp2 (mkConst ``Eq.refl [1]) (mkApp (mkConst ``BitVec) (mkNatLit 64)) rhsAddr
    let rflBytes := mkApp2 (mkConst ``Eq.refl [1]) bsTy rhsBytes
    let newLhs := mkApp4 (mkConst ``Option.bind [0, 0]) lhsArgs[0]! lhsArgs[1]!
      (mkApp5 (mkConst ``VDec.Extract.evalStateOps) symAddr ro rest env (.bvar 0)) cont
    let rhsBody := match rhsK with | .lam _ _ b _ => b | _ => mkApp rhsK (.bvar 0)
    let rwName := match rhsK with | .lam n _ _ _ => n | _ => `rw'
    let newRhs := mkApp4 (mkConst ``Option.map [0, 0]) αR βR f rhsBody
    let nextType := Expr.forallE rwName rwTy
      (mkApp3 (mkConst ``Eq [1]) (mkApp (mkConst ``Option [0]) βR) newLhs newRhs) .default
    let mvarRest ← mkFreshExprSyntheticOpaqueMVar nextType
    let proof := mkAppN (mkConst ``VDec.Extract.evalStateOps_store_congr_map)
      #[αR, f, symAddr, ro, w, addrIdx, valIdx, rest, env, rw, cont, rhsAddr, rhsBytes, rhsK,
        rflAddr, rflBytes, mvarRest]
    g.assign proof
    let (_, g1) ← mvarRest.mvarId!.intro1P
    return some g1

/-- Zero-`dsimp` MetaM step for `Op.storePair64` in `evalStateOps` against `Option.map f (m >>= k)`. -/
meta def stepStateStorePair64Fast (g : MVarId) : MetaM (Option MVarId) :=
  g.withContext do
    let target ← g.getType
    let some (_, lhs, rhs) := target.eq? | return none
    if !lhs.isAppOfArity ``Option.bind 4 || !rhs.isAppOfArity ``Option.map 4 then return none
    let lhsArgs := lhs.getAppArgs
    let m := lhsArgs[2]!; let cont := lhsArgs[3]!
    if !m.isAppOfArity ``VDec.Extract.evalStateOps 5 then return none
    let mArgs := m.getAppArgs
    let symAddr := mArgs[0]!; let ro := mArgs[1]!; let ops := mArgs[2]!; let env := mArgs[3]!; let rw := mArgs[4]!
    if !ops.isAppOfArity ``List.cons 3 then return none
    let headOp := ops.getAppArgs[1]!; let rest := ops.getAppArgs[2]!
    if !headOp.isAppOfArity ``VDec.IR.Op.storePair64 3 then return none
    let addrIdx := headOp.getAppArgs[0]!; let v1Idx := headOp.getAppArgs[1]!; let v2Idx := headOp.getAppArgs[2]!
    let rhsArgs := rhs.getAppArgs
    let αR := rhsArgs[0]!; let βR := rhsArgs[1]!; let f := rhsArgs[2]!; let inner := rhsArgs[3]!
    let some (rhsM, rhsK) := unwrapOptionBindHead inner | return none
    if !rhsM.isAppOfArity ``VDec.Extract.writeRWRegions 3 then return none
    let rhsAddr := rhsM.getAppArgs[1]!; let rhsBytes := rhsM.getAppArgs[2]!
    let some aIdx := addrIdx.nat? | return none
    let some i1 := v1Idx.nat? | return none
    let some i2 := v2Idx.nat? | return none
    let some vAddr := listConsGet? env aIdx | return none
    let some v1 := listConsGet? env i1 | return none
    let some v2 := listConsGet? env i2 | return none
    let lhsAddr ← valAs64Expr vAddr
    let addrOk ← fastValPayloadEq lhsAddr rhsAddr
    if !addrOk then return none
    let lhsV1 ← valAs64Expr v1
    let lhsV2 ← valAs64Expr v2
    let bsTy := mkApp (mkConst ``List [0]) (mkApp (mkConst ``BitVec) (mkNatLit 8))
    let lhsBytes ← mkAppM ``HAppend.hAppend
      #[mkApp (mkConst ``Arm64.leBytes64) lhsV1, mkApp (mkConst ``Arm64.leBytes64) lhsV2]
    let bytesOk ← withTransparency .reducible (isDefEq lhsBytes rhsBytes)
    if !bytesOk then return none
    let rwTy := mkApp (mkConst ``List [0]) (mkConst ``VDec.Extract.RWRegion)
    let rflAddr := mkApp2 (mkConst ``Eq.refl [1]) (mkApp (mkConst ``BitVec) (mkNatLit 64)) rhsAddr
    let rflBytes := mkApp2 (mkConst ``Eq.refl [1]) bsTy rhsBytes
    let newLhs := mkApp4 (mkConst ``Option.bind [0, 0]) lhsArgs[0]! lhsArgs[1]!
      (mkApp5 (mkConst ``VDec.Extract.evalStateOps) symAddr ro rest env (.bvar 0)) cont
    let rhsBody := match rhsK with | .lam _ _ b _ => b | _ => mkApp rhsK (.bvar 0)
    let rwName := match rhsK with | .lam n _ _ _ => n | _ => `rw'
    let newRhs := mkApp4 (mkConst ``Option.map [0, 0]) αR βR f rhsBody
    let nextType := Expr.forallE rwName rwTy
      (mkApp3 (mkConst ``Eq [1]) (mkApp (mkConst ``Option [0]) βR) newLhs newRhs) .default
    let mvarRest ← mkFreshExprSyntheticOpaqueMVar nextType
    let proof := mkAppN (mkConst ``VDec.Extract.evalStateOps_storePair64_congr_map)
      #[αR, f, symAddr, ro, addrIdx, v1Idx, v2Idx, rest, env, rw, cont, rhsAddr, rhsBytes, rhsK,
        rflAddr, rflBytes, mvarRest]
    g.assign proof
    let (_, g1) ← mvarRest.mvarId!.intro1P
    return some g1

/-- Zero-`dsimp` MetaM reduction of `evalStateFuel` jump / `condBr` after `evalStateOps_nil` +
    `option_bind_some_left`. Replaces `envGetList env args` and `evalCond env c` in `O(|args|)`
    via `listConsGet?` and `replaceTargetDefEq` (never touches the RHS). -/
meta def stepStateTermFast (g : MVarId) : MetaM (Option MVarId) :=
  g.withContext do
    let target ← g.getType
    let some (eqTy, lhs0, rhs) := target.eq? | return none
    -- Reduce only the outer `match blk.term` / `(env, rw).1` / `(env, rw).2` at the head of LHS
    -- (`evalStateFuel` and `ite` are semirreducible, so reducible `whnf` stops right at them!).
    let lhs ← withTransparency .reducible (whnf lhs0)
    if lhs.isAppOfArity ``VDec.Extract.evalStateFuel 7 then
      let args := lhs.getAppArgs
      let argsList := args[5]!
      if argsList.isAppOfArity ``VDec.IR.envGetList 2 then
        let env := argsList.getAppArgs[0]!
        let env' ← withTransparency .reducible (whnf env)
        let idxs := argsList.getAppArgs[1]!
        let some vals ← evalArgsFromEnv? env' idxs | return none
        let rw' ← withTransparency .reducible (whnf args[6]!)
        let newLhs := mkApp7 (mkConst ``VDec.Extract.evalStateFuel)
          args[0]! args[1]! args[2]! args[3]! args[4]! vals rw'
        let g' ← g.replaceTargetDefEq (mkApp3 (mkConst ``Eq [1]) eqTy newLhs rhs)
        return some g'
      return none
    else if lhs.isAppOfArity ``ite 5 then
      let iArgs := lhs.getAppArgs
      let propCond := iArgs[1]!
      let tBranch ← withTransparency .reducible (whnf iArgs[3]!)
      let fBranch ← withTransparency .reducible (whnf iArgs[4]!)
      if !tBranch.isAppOfArity ``VDec.Extract.evalStateFuel 7 ||
         !fBranch.isAppOfArity ``VDec.Extract.evalStateFuel 7 then
        return none
      let tA := tBranch.getAppArgs
      let fA := fBranch.getAppArgs
      if !tA[5]!.isAppOfArity ``VDec.IR.envGetList 2 ||
         !fA[5]!.isAppOfArity ``VDec.IR.envGetList 2 then
        return none
      let envT ← withTransparency .reducible (whnf tA[5]!.getAppArgs[0]!)
      let envF ← withTransparency .reducible (whnf fA[5]!.getAppArgs[0]!)
      let some tVals ← evalArgsFromEnv? envT tA[5]!.getAppArgs[1]! | return none
      let some fVals ← evalArgsFromEnv? envF fA[5]!.getAppArgs[1]! | return none
      let tRw ← withTransparency .reducible (whnf tA[6]!)
      let fRw ← withTransparency .reducible (whnf fA[6]!)
      let newProp ← if propCond.isAppOfArity ``Eq 3 && propCond.getAppArgs[1]!.isAppOfArity ``VDec.IR.evalCond 2 then
          let pArgs := propCond.getAppArgs
          let cEnv ← withTransparency .reducible (whnf pArgs[1]!.getAppArgs[0]!)
          let cCond := pArgs[1]!.getAppArgs[1]!
          let cRed ← reduceEvalCond cEnv cCond
          pure (mkApp3 (mkConst ``Eq [1]) pArgs[0]! cRed pArgs[2]!)
        else pure propCond
      let newT := mkApp7 (mkConst ``VDec.Extract.evalStateFuel) tA[0]! tA[1]! tA[2]! tA[3]! tA[4]! tVals tRw
      let newF := mkApp7 (mkConst ``VDec.Extract.evalStateFuel) fA[0]! fA[1]! fA[2]! fA[3]! fA[4]! fVals fRw
      let newLhs ← mkAppM ``ite #[newProp, newT, newF]
      let g' ← g.replaceTargetDefEq (mkApp3 (mkConst ``Eq [1]) eqTy newLhs rhs)
      return some g'
    else
      return none

end Meta

end StateMetaHelpers

/-- Step through a contiguous run of `.pure` ops in `evalStateOps` in lockstep with shallow `let`
    bindings (`O(1)` per op, zero DAG-to-tree inlining, zero RHS traversal). -/
elab "ir_state_blk_ops" : tactic => do
  let g0 ← Lean.Elab.Tactic.getMainGoal
  let g0 ← VDec.Extract.Meta.normalizeStateOpsHead g0
  let zeroFn ← VDec.Extract.Meta.mkZeroAllocaFn
  let mut g := g0
  let mut stepped := false
  while true do
    match ← VDec.Extract.Meta.stepStateOpOne zeroFn g with
    | some g' => g := g'; stepped := true
    | none => break
  Lean.Elab.Tactic.replaceMainGoal [g]
  if !stepped then
    Lean.Elab.Tactic.evalTactic (← `(tactic| (
      try dsimp (config := { zeta := false }) only [List.reverse, List.reverseAux, List.append, Bind.bind]
      repeat (
        rw [evalStateOps_pure_step (hna := rfl)]
        dsimp (config := { zeta := false }) only [evalPureOp, envGet, envGetList, Val.as64, Val.as32, Val.as128, Val.asFlags]))))

elab "ir_state_head_let" : tactic => do
  let g ← Lean.Elab.Tactic.getMainGoal
  let g' ← VDec.Extract.Meta.stepStateHeadLet 0 g
  Lean.Elab.Tactic.replaceMainGoal [g']

elab "ir_state_headPair_let" : tactic => do
  let g ← Lean.Elab.Tactic.getMainGoal
  let g1 ← VDec.Extract.Meta.stepStateHeadLet 1 g
  let g2 ← VDec.Extract.Meta.stepStateHeadLet 0 g1
  Lean.Elab.Tactic.replaceMainGoal [g2]

/-- Step across a single `Op.load` in `evalStateOps` and match it against the corresponding
    `readStateMem` bind in shallow extracted code, then reduce following `.pure` ops. -/
elab "ir_state_blk_load" : tactic => do
  let g ← Lean.Elab.Tactic.getMainGoal
  match ← VDec.Extract.Meta.stepStateLoadFast g with
  | some g' =>
      Lean.Elab.Tactic.replaceMainGoal [g']
      Lean.Elab.Tactic.evalTactic (← `(tactic| ir_state_blk_ops))
  | none =>
      Lean.Elab.Tactic.evalTactic (← `(tactic| (
        try dsimp (config := { zeta := false }) only [Bind.bind]
        rw [evalStateOps_load_step]
        dsimp (config := { zeta := false }) only [envGet, Val.as64, Val.as32, Val.as128, Val.asFlags]
        refine option_bind_bind_congr_map _ _ _ _ _ fun _ => ?_
        dsimp (config := { zeta := false }) only [decodeLoadVal]
        ir_state_head_let
        ir_state_blk_ops)))

/-- Step across a single `Op.loadPair64` in `evalStateOps` and match it against the corresponding
    `readStateMem16` bind in shallow extracted code, then reduce following `.pure` ops. -/
elab "ir_state_blk_loadPair64" : tactic => do
  let g ← Lean.Elab.Tactic.getMainGoal
  match ← VDec.Extract.Meta.stepStateLoadPair64Fast g with
  | some g' =>
      Lean.Elab.Tactic.replaceMainGoal [g']
      Lean.Elab.Tactic.evalTactic (← `(tactic| ir_state_blk_ops))
  | none =>
      Lean.Elab.Tactic.evalTactic (← `(tactic| (
        try dsimp (config := { zeta := false }) only [Bind.bind]
        rw [evalStateOps_loadPair64_step]
        dsimp (config := { zeta := false }) only [envGet, Val.as64, Val.as32, Val.as128, Val.asFlags]
        refine option_bind_bind_congr_map _ _ _ _ _ fun _ => ?_
        ir_state_headPair_let
        ir_state_blk_ops)))

/-- Step across a single `Op.loadD` in `evalStateOps` and match it against the corresponding
    `readStateMem ... .X64` bind in shallow extracted code, then reduce following `.pure` ops. -/
elab "ir_state_blk_loadD" : tactic => do
  let g ← Lean.Elab.Tactic.getMainGoal
  match ← VDec.Extract.Meta.stepStateLoadDFast g with
  | some g' =>
      Lean.Elab.Tactic.replaceMainGoal [g']
      Lean.Elab.Tactic.evalTactic (← `(tactic| ir_state_blk_ops))
  | none =>
      Lean.Elab.Tactic.evalTactic (← `(tactic| (
        try dsimp (config := { zeta := false }) only [Bind.bind]
        rw [evalStateOps_loadD_step]
        dsimp (config := { zeta := false }) only [envGet, Val.as64, Val.as32, Val.as128, Val.asFlags]
        refine option_bind_bind_congr_map _ _ _ _ _ fun _ => ?_
        ir_state_head_let
        ir_state_blk_ops)))

/-- Step across a single `Op.store` in `evalStateOps` and match it against the corresponding
    `writeRWRegions` bind in shallow extracted code, then reduce following `.pure` ops. -/
elab "ir_state_blk_store" : tactic => do
  let g ← Lean.Elab.Tactic.getMainGoal
  match ← VDec.Extract.Meta.stepStateStoreFast g with
  | some g' =>
      Lean.Elab.Tactic.replaceMainGoal [g']
      Lean.Elab.Tactic.evalTactic (← `(tactic| ir_state_blk_ops))
  | none =>
      Lean.Elab.Tactic.evalTactic (← `(tactic| (
        try dsimp (config := { zeta := false }) only [Bind.bind]
        rw [evalStateOps_store_step]
        dsimp (config := { zeta := false }) only [envGet, encodeStoreVal, Val.as64, Val.as32, Val.as128, Val.asFlags]
        refine option_bind_bind_congr_map _ _ _ _ _ fun _ => ?_
        ir_state_blk_ops)))

/-- Step across a single `Op.storePair64` in `evalStateOps` and match it against the corresponding
    `writeRWRegions` bind in shallow extracted code, then reduce following `.pure` ops. -/
elab "ir_state_blk_storePair64" : tactic => do
  let g ← Lean.Elab.Tactic.getMainGoal
  match ← VDec.Extract.Meta.stepStateStorePair64Fast g with
  | some g' =>
      Lean.Elab.Tactic.replaceMainGoal [g']
      Lean.Elab.Tactic.evalTactic (← `(tactic| ir_state_blk_ops))
  | none =>
      Lean.Elab.Tactic.evalTactic (← `(tactic| (
        try dsimp (config := { zeta := false }) only [Bind.bind]
        rw [evalStateOps_storePair64_step]
        dsimp (config := { zeta := false }) only [envGet, Val.as64, Val.as32, Val.as128, Val.asFlags]
        refine option_bind_bind_congr_map _ _ _ _ _ fun _ => ?_
        ir_state_blk_ops)))

/-- Close a `.ret` terminator block after all `.pure`, `.load`, and `.store` ops have been stepped. -/
macro "ir_state_blk_ret" : tactic => `(tactic| (
  rw [evalStateOps_nil, option_bind_some_left] <;> rfl))

/-- Reduce the final `evalStateOps []` and `(some (env, rw')).bind k` terminator step (`O(|args|)`
    via direct MetaM env indexing, falling back to `rw` + `dsimp`). -/
elab "ir_state_blk_term" : tactic => do
  Lean.Elab.Tactic.evalTactic (← `(tactic| rw [evalStateOps_nil, option_bind_some_left]))
  let g ← Lean.Elab.Tactic.getMainGoal
  match ← VDec.Extract.Meta.stepStateTermFast g with
  | some g' => Lean.Elab.Tactic.replaceMainGoal [g']
  | none =>
      Lean.Elab.Tactic.evalTactic (← `(tactic|
        dsimp only [
          evalCond, envGet, envGetList,
          Val.as64, Val.as32, Val.as128, Val.asFlags
        ]))

/-- Single-block reduction tactic for `evalStateFuel_succ` / `evalStateOps` (does not unfold
    recursive `evalStateFuel` calls, making it safe for fuel-indexed loop proofs). -/
macro "ir_state_extract_step" : tactic => `(tactic| (
  simp only [
    evalStateOps, evalPureOp, evalCond, decodeLoadVal, encodeStoreVal,
    envGet, envGetList,
    Val.as64, Val.as32, Val.as128, Val.asFlags,
    List.reverse, List.reverseAux, List.append,
    List.getElem?_cons_zero, List.getElem?_cons_succ,
    Option.bind_some, Bind.bind, Pure.pure, Option.bind
  ]))

/-- Reduce `evalState` / `evalStateFuel` / `evalStateOps` / `evalPureOp` / `evalCond` and De Bruijn
    environment lookups on a concrete acyclic `IRFn` without unfolding symbolic arithmetic or memory ops. -/
macro "ir_state_extract_eq" : tactic => `(tactic| (
  simp only [
    evalState, evalStateFuel, evalStateOps, evalPureOp, evalCond, decodeLoadVal, encodeStoreVal,
    envGet, envGetList,
    Val.as64, Val.as32, Val.as128, Val.asFlags,
    List.reverse, List.reverseAux, List.append,
    List.getElem?_cons_zero, List.getElem?_cons_succ,
    Option.bind_some, Bind.bind, Pure.pure, Option.bind
  ]))

end VDec.Extract
