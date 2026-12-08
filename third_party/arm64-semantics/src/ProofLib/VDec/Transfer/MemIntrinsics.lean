/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Extract.MonadicRefines
public import ProofLib.VDec.Lift.AbiBridge
import ProofLib.Sep.Tactics
import ProofLib.Logic.SepProp

/-!
# First-Class `MProg` Memory Intrinsics (`VDec.Transfer.MemIntrinsics`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**: Region-level and indexed `MProgOk` call rules for standard AAPCS64 memory
  intrinsics (`memset`, `memcpy`, `memcmp`/`bcmp`), discharging `AbiCallOk` contracts directly
  into pure byte-list updates and comparisons over `(ro, rw)` with zero manual `SepProp` framing:
  - Standard contracts: `memsetUninitAbiSpec`, `memcpyUninitAbiSpec`, `memcmpAbiSpec`.
  - First-class `MProg` smart constructors: `fillRegionM`, `copyRegionM`, `cmpRegionM`.
  - Region slice helpers: `readSliceRO`, `readSliceRW`, `readSliceState`, `findRWRegionIdx`,
    `copyRegionNonOverlapRW`.
  - Region-level rules: `MProgOk.call_memset`, `MProgOk.fillRegionM_bind`, `MProgOk.call_memcpy`,
    `MProgOk.copyRegionM_bind`, `MProgOk.call_memcmp`, `MProgOk.cmpRegionM_bind`.
  - Indexed multi-region rules: `MProgOk.call_memcpy_ro_rw`, `MProgOk.call_memcpy_rw_rw_lt`,
    `MProgOk.call_memcmp_rw_ro`, `MProgOk.call_rw_slice_borrow`.
-/

public section

set_option autoImplicit false

namespace VDec.Transfer

open Arm64 Carbon VDec.IR VDec.Lift VDec.Extract

private instance : Trans Entails Entails Entails := ⟨Entails.trans⟩
private instance : Trans Eq Entails Entails := ⟨fun h1 h2 => h1 ▸ h2⟩
private instance : Trans Entails Eq Entails := ⟨fun h1 h2 => h2 ▸ h1⟩

/-! ## Standard AAPCS64 Memory Intrinsic Contracts & Smart Constructors -/

/-- Standard AAPCS64 `memset(dst, c, n)` contract over uninitialized destination memory. -/
@[expose] def memsetUninitAbiSpec (stackNeed : Nat := 16) : AbiSpec where
  stackNeed := stackNeed
  pre := fun rb =>
    ⌜rb.x0.toNat + rb.x2.toNat ≤ 2 ^ 64⌝ ∗
    ptsToUninit rb.x0 rb.x2.toNat
  post := fun rb rb' =>
    ptsTo rb.x0 .full (List.replicate rb.x2.toNat (rb.x1.truncate 8)) ∗
    ⌜rb'.x0 = rb.x0⌝

/-- Standard AAPCS64 `memcpy(dst, src, n)` contract copying `srcBs` (at arbitrary fraction `dq`)
    into uninitialized destination memory. -/
@[expose] def memcpyUninitAbiSpec (stackNeed : Nat := 16) (dq : Dfrac)
    (srcBs : List (BitVec 8)) : AbiSpec where
  stackNeed := stackNeed
  pre := fun rb =>
    ⌜srcBs.length = rb.x2.toNat ∧
      rb.x0.toNat + rb.x2.toNat ≤ 2 ^ 64 ∧
      rb.x1.toNat + rb.x2.toNat ≤ 2 ^ 64⌝ ∗
    ptsToUninit rb.x0 rb.x2.toNat ∗
    ptsTo rb.x1 dq srcBs
  post := fun rb rb' =>
    ptsTo rb.x0 .full srcBs ∗
    ptsTo rb.x1 dq srcBs ∗
    ⌜rb'.x0 = rb.x0⌝

/-- Standard AAPCS64 `memcmp`/`bcmp(p1, p2, n)` contract returning `w0 = 0 ↔ bs1 = bs2`. -/
@[expose] def memcmpAbiSpec (stackNeed : Nat := 0) (dq1 dq2 : Dfrac)
    (bs1 bs2 : List (BitVec 8)) : AbiSpec where
  stackNeed := stackNeed
  pre := fun rb =>
    ⌜bs1.length = bs2.length ∧
      rb.x2 = BitVec.ofNat 64 bs1.length ∧
      rb.x0.toNat + bs1.length ≤ 2 ^ 64 ∧
      rb.x1.toNat + bs2.length ≤ 2 ^ 64⌝ ∗
    ptsTo rb.x0 dq1 bs1 ∗
    ptsTo rb.x1 dq2 bs2
  post := fun rb rb' =>
    ⌜rb'.x0.truncate 32 = 0#32 ↔ bs1 = bs2⌝ ∗
    ptsTo rb.x0 dq1 bs1 ∗
    ptsTo rb.x1 dq2 bs2

/-- First-class `memset` intrinsic in `MProg` returning `dst`. -/
@[expose] def fillRegionM (sym : SymId) (dst c n : BitVec 64) : MProg (BitVec 64) :=
  doCall1 sym [.i64 dst, .i64 c, .i64 n]

/-- First-class `memcpy` intrinsic in `MProg` returning `dst`. -/
@[expose] def copyRegionM (sym : SymId) (dst src n : BitVec 64) : MProg (BitVec 64) :=
  doCall1 sym [.i64 dst, .i64 src, .i64 n]

/-- First-class `memcmp`/`bcmp` intrinsic in `MProg` returning `x0` (`w0 == 0 ↔ bs1 = bs2`). -/
@[expose] def cmpRegionM (sym : SymId) (p1 p2 n : BitVec 64) : MProg (BitVec 64) :=
  doCall1 sym [.i64 p1, .i64 p2, .i64 n]

/-! ## Arbitrary-Length Region Slice Lookup & Non-Overlapping Copy Model -/

/-- Arbitrary-length byte-slice lookup in read-only regions. -/
@[expose] def readSliceRO (ro : List ReadRegion) (addr : BitVec 64) (len : Nat) :
    Option (List (BitVec 8)) :=
  match ro with
  | [] => none
  | (base, bs) :: rest =>
      let off := (addr - base).toNat
      if decide (off + len ≤ bs.length) then
        some ((bs.drop off).take len)
      else
        readSliceRO rest addr len

/-- Arbitrary-length byte-slice lookup in read-write regions. -/
@[expose] def readSliceRW (rw : List RWRegion) (addr : BitVec 64) (len : Nat) : ReadRWResult :=
  match rw with
  | [] => .miss
  | (base, obs) :: rest =>
      let off := (addr - base).toNat
      if decide (off + len ≤ obs.length) then
        match readOptBytes (readOptSlice obs off len) with
        | some bs => .hit bs
        | none => .uninit
      else
        readSliceRW rest addr len

/-- Arbitrary-length byte-slice lookup across `(ro, rw)` (`rw` first, falling back to `ro`). -/
@[expose] def readSliceState (ro : List ReadRegion) (rw : List RWRegion)
    (addr : BitVec 64) (len : Nat) : Option (List (BitVec 8)) :=
  match readSliceRW rw addr len with
  | .hit bs => some bs
  | .uninit => none
  | .miss => readSliceRO ro addr len

/-- Find the first `RWRegion` index containing `[addr, addr + len)`. -/
@[expose] def findRWRegionIdx (rw : List RWRegion) (addr : BitVec 64) (len : Nat) : Option Nat :=
  match rw with
  | [] => none
  | (base, obs) :: rest =>
      let off := (addr - base).toNat
      if decide (off + len ≤ obs.length) then some 0
      else (findRWRegionIdx rest addr len).map (· + 1)

/-- Non-overlapping region-level `memcpy` update on `(ro, rw)`:
    returns `some (srcBs, rw')` when `src` is readable of length `n`, `dst` is writable of length
    `n` in `rw`, and either `src` is in `ro`, `src` and `dst` lie in distinct `rw` regions, or
    they lie at non-overlapping offsets within the same `rw` region. -/
@[expose] def copyRegionNonOverlapRW (ro : List ReadRegion) (rw : List RWRegion)
    (dst src : BitVec 64) (n : Nat) : Option (List (BitVec 8) × List RWRegion) :=
  match readSliceRW rw src n with
  | .uninit => none
  | .miss =>
      match readSliceRO ro src n with
      | none => none
      | some srcBs =>
          (writeRWRegions rw dst srcBs).map fun rw' => (srcBs, rw')
  | .hit srcBs =>
      match findRWRegionIdx rw src n, findRWRegionIdx rw dst n with
      | some si, some di =>
          let nonOverlap :=
            if si != di then true
            else
              match rw[si]? with
              | some (base, _) =>
                  let sOff := (src - base).toNat
                  let dOff := (dst - base).toNat
                  decide (dOff + n ≤ sOff ∨ sOff + n ≤ dOff)
              | none => false
          if nonOverlap then
            (writeRWRegions rw dst srcBs).map fun rw' => (srcBs, rw')
          else none
      | _, _ => none

/-! ## Private Focusing, Half-Fraction, & VA-Bound Lemmas -/

private theorem entails_self_pure {P : SepProp} {φ : Prop} (h : P ⊢ ⌜φ⌝) :
    P ⊢ (⌜φ⌝ ∗ P) := by
  rw [← pers_and_eq_sepConj]
  exact sepAnd_intro h Entails.rfl

private theorem addr_eq_base_add_sub (base addr : BitVec 64) :
    addr = base + BitVec.ofNat 64 (addr - base).toNat := by
  have h1 : BitVec.ofNat 64 (addr - base).toNat = addr - base := by
    apply BitVec.eq_of_toNat_eq
    simp [BitVec.toNat_ofNat]
  rw [h1]
  bv_omega

private theorem bv64_add_ofNat_add (a : BitVec 64) (m n : Nat) :
    a + BitVec.ofNat 64 (m + n) = (a + BitVec.ofNat 64 m) + BitVec.ofNat 64 n := by
  apply BitVec.eq_of_toNat_eq
  simp only [BitVec.toNat_add, BitVec.toNat_ofNat]
  omega

private theorem va_bound_of_base_sub {base addr : BitVec 64} {len total : Nat}
    (hva : base.toNat + total ≤ USER_VA_LIMIT)
    (hbnd : (addr - base).toNat + len ≤ total) :
    addr.toNat + len ≤ 2 ^ 64 := by
  by_cases hlen : len = 0
  · subst hlen; have := addr.isLt; omega
  · have hlim : USER_VA_LIMIT ≤ 2 ^ 64 := by decide
    have hlt : base.toNat + (addr - base).toNat < 2 ^ 64 := by omega
    have haddr : addr = base + BitVec.ofNat 64 (addr - base).toNat := addr_eq_base_add_sub base addr
    have hto : addr.toNat = base.toNat + (addr - base).toNat := by
      conv => lhs; rw [haddr]
      simp only [BitVec.toNat_add, BitVec.toNat_ofNat]
      have hsub : (addr - base).toNat < 2 ^ 64 := (addr - base).isLt
      rw [Nat.mod_eq_of_lt hsub, Nat.mod_eq_of_lt hlt]
    omega

private theorem readOptBytes_len {obs : List (Option (BitVec 8))} {bs : List (BitVec 8)}
    (h : readOptBytes obs = some bs) : bs.length = obs.length := by
  induction obs generalizing bs with
  | nil => simp [readOptBytes] at h; subst h; rfl
  | cons o rest ih =>
      cases o with
      | none => simp [readOptBytes] at h
      | some b =>
          simp only [readOptBytes, Option.map_eq_some_iff] at h
          rcases h with ⟨bs', hbs', rfl⟩
          simp [ih hbs']

private theorem readOptBytes_eq_map_some {obs : List (Option (BitVec 8))} {bs : List (BitVec 8)}
    (h : readOptBytes obs = some bs) : obs = bs.map some := by
  induction obs generalizing bs with
  | nil => simp [readOptBytes] at h; subst h; rfl
  | cons o rest ih =>
      cases o with
      | none => simp [readOptBytes] at h
      | some b =>
          simp only [readOptBytes, Option.map_eq_some_iff] at h
          rcases h with ⟨bs', hbs', rfl⟩
          simp [ih hbs']

private theorem rwBytesOwn_split_three_eq {base addr : BitVec 64}
    {obs : List (Option (BitVec 8))} {len : Nat}
    (hbnd : (addr - base).toNat + len ≤ obs.length)
    (hlen64 : obs.length ≤ 2 ^ 64) :
    rwBytesOwn base obs =
      (rwBytesOwn base (obs.take (addr - base).toNat) ∗
       rwBytesOwn addr (readOptSlice obs (addr - base).toNat len) ∗
       rwBytesOwn (addr + BitVec.ofNat 64 len) (obs.drop ((addr - base).toNat + len))) := by
  generalize hoff : (addr - base).toNat = off at hbnd ⊢
  have h1 : obs = obs.take off ++ (readOptSlice obs off len ++ obs.drop (off + len)) := by
    simp only [readOptSlice]
    have hsplit1 : obs.drop off = (obs.drop off).take len ++ (obs.drop off).drop len :=
      (List.take_append_drop len (obs.drop off)).symm
    rw [List.drop_drop] at hsplit1
    rw [← hsplit1, List.take_append_drop]
  have hlen1 : (obs.take off).length = off := List.length_take_of_le (by omega)
  have hlen2 : (readOptSlice obs off len).length = len := by
    simp only [readOptSlice, List.length_take, List.length_drop]; omega
  have hlen3 : (obs.drop (off + len)).length = obs.length - (off + len) := List.length_drop
  have haddr : base + BitVec.ofNat 64 off = addr := by
    rw [← hoff]; exact (addr_eq_base_add_sub base addr).symm
  conv => lhs; rw [h1]
  rw [rwBytesOwn_append (by simp only [List.length_append, hlen1, hlen2, hlen3]; omega)]
  rw [hlen1, haddr]
  rw [rwBytesOwn_append (by simp only [hlen2, hlen3]; omega)]
  rw [hlen2]

private theorem writeRWRegions_va_bound {rw rw' : List RWRegion} {addr : BitVec 64}
    {patch : List (BitVec 8)}
    (hw : writeRWRegions rw addr patch = some rw') :
    rwRegionsOwn rw ⊢ ⌜addr.toNat + patch.length ≤ 2 ^ 64⌝ := by
  induction rw generalizing rw' with
  | nil => simp [writeRWRegions] at hw
  | cons hd rest ih =>
      rcases hd with ⟨base, obs⟩
      simp only [writeRWRegions] at hw
      split at hw
      · rename_i hbnd
        have hbnd' : (addr - base).toNat + patch.length ≤ obs.length := by
          simpa using hbnd
        by_cases hlen : patch.length = 0
        · exact pure_intro (by have := addr.isLt; omega)
        · have hpos : 0 < obs.length := by omega
          calc rwRegionsOwn ((base, obs) :: rest)
            _ = rwBytesOwn base obs ∗ rwRegionsOwn rest := rfl
            _ ⊢ rwBytesOwn base obs := sepConj_elim_left _ _
            _ ⊢ ⌜base.toNat + obs.length ≤ USER_VA_LIMIT⌝ := rwBytesOwn_va_bound hpos
            _ ⊢ ⌜addr.toNat + patch.length ≤ 2 ^ 64⌝ :=
                pure_elim fun hva => pure_intro (va_bound_of_base_sub hva hbnd')
      · simp only [Option.map_eq_some_iff] at hw
        rcases hw with ⟨rwRest', hwRest, _⟩
        exact (sepConj_elim_right _ _).trans (ih hwRest)

private theorem readSliceRO_sound {ro : List SepRegion} {addr : BitVec 64} {len : Nat}
    {bs : List (BitVec 8)}
    (hread : readSliceRO (sepRegionsToMem ro) addr len = some bs) :
    ∃ (dq : Dfrac) (R : SepProp),
      bs.length = len ∧
      (regionsOwn ro ⊢ ptsTo addr dq bs ∗ R) ∧
      (ptsTo addr dq bs ∗ R ⊢ regionsOwn ro) ∧
      (regionsOwn ro ⊢ ⌜addr.toNat + len ≤ 2 ^ 64⌝) := by
  induction ro with
  | nil => simp [sepRegionsToMem, readSliceRO] at hread
  | cons hd rest ih =>
      rcases hd with ⟨base, dq, fullBs⟩
      simp only [sepRegionsToMem, List.map_cons, readSliceRO] at hread
      split at hread
      · rename_i hbnd
        have hbnd' : (addr - base).toNat + len ≤ fullBs.length := by simpa using hbnd
        injection hread with hEq
        subst hEq
        have hlen : ((fullBs.drop (addr - base).toNat).take len).length = len := by
          simp only [List.length_take, List.length_drop]; omega
        let off := (addr - base).toNat
        have haddr : base + BitVec.ofNat 64 off = addr := (addr_eq_base_add_sub base addr).symm
        have hva : regionsOwn ((base, dq, fullBs) :: rest) ⊢ ⌜addr.toNat + len ≤ 2 ^ 64⌝ := by
          by_cases h0 : len = 0
          · exact pure_intro (by have := addr.isLt; omega)
          · have hne : fullBs ≠ [] := by intro hnil; subst hnil; simp at hbnd'; omega
            calc regionsOwn ((base, dq, fullBs) :: rest)
              _ = ptsTo base dq fullBs ∗ regionsOwn rest := rfl
              _ ⊢ ptsTo base dq fullBs := sepConj_elim_left _ _
              _ ⊢ ⌜base.toNat + fullBs.length ≤ USER_VA_LIMIT⌝ := ptsTo_va_bound hne
              _ ⊢ ⌜addr.toNat + len ≤ 2 ^ 64⌝ :=
                  pure_elim fun h => pure_intro (va_bound_of_base_sub h hbnd')
        refine ⟨dq, ptsTo base dq (fullBs.take off) ∗
            ptsTo (base + BitVec.ofNat 64 (off + len)) dq (fullBs.drop (off + len)) ∗
            regionsOwn rest, hlen, ?_, ?_, hva⟩
        · by_cases h0 : fullBs.length = 0
          · have hnil : fullBs = [] := List.eq_nil_of_length_eq_zero h0
            subst hnil; simp [regionsOwn, ptsTo_nil]; exact Entails.rfl
          · have hne : fullBs ≠ [] := fun h => h0 (by simp [h])
            have h64 : ptsTo base dq fullBs ⊢ ⌜fullBs.length ≤ 2 ^ 64⌝ :=
              (ptsTo_va_bound hne).trans (pure_elim fun h => pure_intro (by
                have hlim : USER_VA_LIMIT ≤ 2 ^ 64 := by decide
                omega))
            have hstep : ptsTo base dq fullBs ⊢ ⌜fullBs.length ≤ 2 ^ 64⌝ ∗ ptsTo base dq fullBs :=
              entails_self_pure h64
            refine (sepConj_mono hstep Entails.rfl).trans ?_
            rw [sepConj_assoc]
            refine pure_sepConj_elim_left fun hlen64 => ?_
            rw [ptsTo_split_three_eq hbnd' hlen64, haddr]
            sep_perm
        · by_cases h0 : fullBs.length = 0
          · have hnil : fullBs = [] := List.eq_nil_of_length_eq_zero h0
            subst hnil; simp [regionsOwn, ptsTo_nil]; exact Entails.rfl
          · have h64 : fullBs.length ≤ 2 ^ 64 →
                (ptsTo addr dq ((fullBs.drop off).take len) ∗
                 ptsTo base dq (fullBs.take off) ∗
                 ptsTo (base + BitVec.ofNat 64 (off + len)) dq (fullBs.drop (off + len)) ∗
                 regionsOwn rest) ⊢ regionsOwn ((base, dq, fullBs) :: rest) := by
              intro hlen64
              show _ ⊢ ptsTo base dq fullBs ∗ regionsOwn rest
              rw [ptsTo_split_three_eq hbnd' hlen64, haddr]
              sep_perm
            by_cases h1 : 0 < len
            · have hne : (fullBs.drop off).take len ≠ [] := by
                intro h
                have h0' : ((fullBs.drop off).take len).length = 0 := by simp [h]
                have hlen' : ((fullBs.drop off).take len).length = len := hlen
                omega
              have hva1 := ptsTo_va_bound (addr := addr) (dq := dq) hne
              have hlen_take : ptsTo base dq (fullBs.take off) ⊢
                  ⌜(fullBs.take off).length ≤ USER_VA_LIMIT⌝ := by
                by_cases ht : fullBs.take off = []
                · rw [ht]; exact pure_intro (by simp)
                · exact (ptsTo_va_bound ht).trans (pure_elim fun h => pure_intro (by omega))
              have hlen_mid : ptsTo addr dq ((fullBs.drop off).take len) ⊢
                  ⌜((fullBs.drop off).take len).length ≤ USER_VA_LIMIT⌝ :=
                hva1.trans (pure_elim fun h => pure_intro (by omega))
              have hlen_drop :
                  ptsTo (base + BitVec.ofNat 64 (off + len)) dq (fullBs.drop (off + len)) ⊢
                  ⌜(fullBs.drop (off + len)).length ≤ USER_VA_LIMIT⌝ := by
                by_cases hd : fullBs.drop (off + len) = []
                · rw [hd]; exact pure_intro (by simp)
                · exact (ptsTo_va_bound hd).trans (pure_elim fun h => pure_intro (by omega))
              have hsum : (ptsTo addr dq ((fullBs.drop off).take len) ∗
                  ptsTo base dq (fullBs.take off) ∗
                  ptsTo (base + BitVec.ofNat 64 (off + len)) dq (fullBs.drop (off + len)) ∗
                  regionsOwn rest) ⊢ ⌜fullBs.length ≤ 2 ^ 64⌝ := by
                have ha := sepConj_mono (entails_self_pure hlen_mid)
                  (sepConj_mono (entails_self_pure hlen_take)
                    (sepConj_mono (entails_self_pure hlen_drop)
                      (Entails.rfl (P := regionsOwn rest))))
                refine ha.trans ?_
                have hlim : 3 * USER_VA_LIMIT ≤ 2 ^ 64 := by decide
                have hp : (⌜((fullBs.drop off).take len).length ≤ USER_VA_LIMIT⌝ ∗
                    ⌜(fullBs.take off).length ≤ USER_VA_LIMIT⌝ ∗
                    ⌜(fullBs.drop (off + len)).length ≤ USER_VA_LIMIT⌝) ⊢
                    ⌜fullBs.length ≤ 2 ^ 64⌝ := by
                  refine pure_sepConj_elim_left fun hm => pure_sepConj_elim_left fun ht =>
                    pure_elim fun hd => pure_intro ?_
                  simp only [List.length_take, List.length_drop] at hm ht hd
                  omega
                calc (⌜((fullBs.drop off).take len).length ≤ USER_VA_LIMIT⌝ ∗
                      ptsTo addr dq ((fullBs.drop off).take len)) ∗
                    (⌜(fullBs.take off).length ≤ USER_VA_LIMIT⌝ ∗
                      ptsTo base dq (fullBs.take off)) ∗
                    (⌜(fullBs.drop (off + len)).length ≤ USER_VA_LIMIT⌝ ∗
                      ptsTo (base + BitVec.ofNat 64 (off + len)) dq (fullBs.drop (off + len))) ∗
                    regionsOwn rest
                  _ ⊢ (⌜((fullBs.drop off).take len).length ≤ USER_VA_LIMIT⌝ ∗
                       ⌜(fullBs.take off).length ≤ USER_VA_LIMIT⌝ ∗
                       ⌜(fullBs.drop (off + len)).length ≤ USER_VA_LIMIT⌝) ∗
                      (ptsTo addr dq ((fullBs.drop off).take len) ∗
                       ptsTo base dq (fullBs.take off) ∗
                       ptsTo (base + BitVec.ofNat 64 (off + len)) dq (fullBs.drop (off + len)) ∗
                       regionsOwn rest) := by sep_perm
                  _ ⊢ ⌜((fullBs.drop off).take len).length ≤ USER_VA_LIMIT⌝ ∗
                       ⌜(fullBs.take off).length ≤ USER_VA_LIMIT⌝ ∗
                       ⌜(fullBs.drop (off + len)).length ≤ USER_VA_LIMIT⌝ := sepConj_elim_left _ _
                  _ ⊢ ⌜fullBs.length ≤ 2 ^ 64⌝ := hp
              exact (entails_self_pure hsum).trans (pure_sepConj_elim_left h64)
            · have hlen0 : len = 0 := by omega
              subst hlen0
              have hlen_take : ptsTo base dq (fullBs.take off) ⊢
                  ⌜(fullBs.take off).length ≤ USER_VA_LIMIT⌝ := by
                by_cases ht : fullBs.take off = []
                · rw [ht]; exact pure_intro (by simp)
                · exact (ptsTo_va_bound ht).trans (pure_elim fun h => pure_intro (by omega))
              have hlen_drop :
                  ptsTo (base + BitVec.ofNat 64 (off + 0)) dq (fullBs.drop (off + 0)) ⊢
                  ⌜(fullBs.drop (off + 0)).length ≤ USER_VA_LIMIT⌝ := by
                by_cases hd : fullBs.drop (off + 0) = []
                · rw [hd]; exact pure_intro (by simp)
                · exact (ptsTo_va_bound hd).trans (pure_elim fun h => pure_intro (by omega))
              have hsum : (ptsTo addr dq ((fullBs.drop off).take 0) ∗
                  ptsTo base dq (fullBs.take off) ∗
                  ptsTo (base + BitVec.ofNat 64 (off + 0)) dq (fullBs.drop (off + 0)) ∗
                  regionsOwn rest) ⊢ ⌜fullBs.length ≤ 2 ^ 64⌝ := by
                have ha := sepConj_mono (Entails.rfl (P := ptsTo addr dq ((fullBs.drop off).take 0)))
                  (sepConj_mono (entails_self_pure hlen_take)
                    (sepConj_mono (entails_self_pure hlen_drop)
                      (Entails.rfl (P := regionsOwn rest))))
                refine ha.trans ?_
                have hlim : 2 * USER_VA_LIMIT ≤ 2 ^ 64 := by decide
                have hp : (⌜(fullBs.take off).length ≤ USER_VA_LIMIT⌝ ∗
                    ⌜(fullBs.drop (off + 0)).length ≤ USER_VA_LIMIT⌝) ⊢
                    ⌜fullBs.length ≤ 2 ^ 64⌝ := by
                  refine pure_sepConj_elim_left fun ht => pure_elim fun hd => pure_intro ?_
                  simp only [List.length_take, List.length_drop] at ht hd
                  omega
                calc ptsTo addr dq ((fullBs.drop off).take 0) ∗
                    (⌜(fullBs.take off).length ≤ USER_VA_LIMIT⌝ ∗
                      ptsTo base dq (fullBs.take off)) ∗
                    (⌜(fullBs.drop (off + 0)).length ≤ USER_VA_LIMIT⌝ ∗
                      ptsTo (base + BitVec.ofNat 64 (off + 0)) dq (fullBs.drop (off + 0))) ∗
                    regionsOwn rest
                  _ ⊢ (⌜(fullBs.take off).length ≤ USER_VA_LIMIT⌝ ∗
                       ⌜(fullBs.drop (off + 0)).length ≤ USER_VA_LIMIT⌝) ∗
                      (ptsTo addr dq ((fullBs.drop off).take 0) ∗
                       ptsTo base dq (fullBs.take off) ∗
                       ptsTo (base + BitVec.ofNat 64 (off + 0)) dq (fullBs.drop (off + 0)) ∗
                       regionsOwn rest) := by sep_perm
                  _ ⊢ ⌜(fullBs.take off).length ≤ USER_VA_LIMIT⌝ ∗
                       ⌜(fullBs.drop (off + 0)).length ≤ USER_VA_LIMIT⌝ := sepConj_elim_left _ _
                  _ ⊢ ⌜fullBs.length ≤ 2 ^ 64⌝ := hp
              exact (entails_self_pure hsum).trans (pure_sepConj_elim_left h64)
      · rcases ih hread with ⟨dq', R', hlen', h1, h2, hva'⟩
        refine ⟨dq', ptsTo base dq fullBs ∗ R', hlen', ?_, ?_, (sepConj_elim_right _ _).trans hva'⟩
        · calc regionsOwn ((base, dq, fullBs) :: rest)
            _ = ptsTo base dq fullBs ∗ regionsOwn rest := rfl
            _ ⊢ ptsTo base dq fullBs ∗ (ptsTo addr dq' bs ∗ R') := sepConj_mono Entails.rfl h1
            _ ⊢ ptsTo addr dq' bs ∗ ptsTo base dq fullBs ∗ R' := by sep_perm
        · calc ptsTo addr dq' bs ∗ ptsTo base dq fullBs ∗ R'
            _ ⊢ ptsTo base dq fullBs ∗ (ptsTo addr dq' bs ∗ R') := by sep_perm
            _ ⊢ ptsTo base dq fullBs ∗ regionsOwn rest := sepConj_mono Entails.rfl h2

private theorem readSliceRW_sound {rw : List RWRegion} {addr : BitVec 64} {len : Nat}
    {bs : List (BitVec 8)}
    (hread : readSliceRW rw addr len = .hit bs) :
    ∃ R : SepProp,
      bs.length = len ∧
      (rwRegionsOwn rw ⊢ ptsTo addr .full bs ∗ R) ∧
      (ptsTo addr .full bs ∗ R ⊢ rwRegionsOwn rw) ∧
      (rwRegionsOwn rw ⊢ ⌜addr.toNat + len ≤ 2 ^ 64⌝) := by
  induction rw with
  | nil => simp [readSliceRW] at hread
  | cons hd rest ih =>
      rcases hd with ⟨base, obs⟩
      dsimp only [readSliceRW] at hread
      split at hread
      · rename_i hbnd
        have hbnd' : (addr - base).toNat + len ≤ obs.length := by simpa using hbnd
        cases hopt : readOptBytes (readOptSlice obs (addr - base).toNat len) with
        | none => rw [hopt] at hread; cases hread
        | some bs' =>
            rw [hopt] at hread; cases hread
            have hlenSlice : (readOptSlice obs (addr - base).toNat len).length = len := by
              simp only [readOptSlice, List.length_take, List.length_drop]; omega
            have hlen : bs.length = len := (readOptBytes_len hopt).trans hlenSlice
            have hmap : readOptSlice obs (addr - base).toNat len = bs.map some :=
              readOptBytes_eq_map_some hopt
            let off := (addr - base).toNat
            have hva : rwRegionsOwn ((base, obs) :: rest) ⊢ ⌜addr.toNat + len ≤ 2 ^ 64⌝ := by
              by_cases h0 : len = 0
              · exact pure_intro (by have := addr.isLt; omega)
              · have hpos : 0 < obs.length := by omega
                exact (sepConj_elim_left _ _).trans
                  ((rwBytesOwn_va_bound hpos).trans
                    (pure_elim fun h => pure_intro (va_bound_of_base_sub h hbnd')))
            refine ⟨rwBytesOwn base (obs.take off) ∗
                rwBytesOwn (addr + BitVec.ofNat 64 len) (obs.drop (off + len)) ∗
                rwRegionsOwn rest, hlen, ?_, ?_, hva⟩
            · have h64 : rwBytesOwn base obs ⊢ ⌜obs.length ≤ 2 ^ 64⌝ := by
                show ⌜obs.length ≤ 2 ^ 64⌝ ∗ rwBytesOwnAux base obs ⊢ _
                exact sepConj_elim_left _ _
              have hstep := entails_self_pure h64
              refine (sepConj_mono hstep Entails.rfl).trans ?_
              rw [sepConj_assoc]
              refine pure_sepConj_elim_left fun hlen64 => ?_
              rw [rwBytesOwn_split_three_eq hbnd' hlen64, hmap]
              calc (rwBytesOwn base (obs.take off) ∗ rwBytesOwn addr (bs.map some) ∗
                    rwBytesOwn (addr + BitVec.ofNat 64 len) (obs.drop (off + len))) ∗
                    rwRegionsOwn rest
                _ ⊢ rwBytesOwn addr (bs.map some) ∗
                    (rwBytesOwn base (obs.take off) ∗
                     rwBytesOwn (addr + BitVec.ofNat 64 len) (obs.drop (off + len)) ∗
                     rwRegionsOwn rest) := by sep_perm
                _ ⊢ ptsTo addr .full bs ∗ _ := sepConj_mono (rwBytesOwn_to_ptsTo addr bs) Entails.rfl
            · have h64_from_parts : (ptsTo addr .full bs ∗
                  rwBytesOwn base (obs.take off) ∗
                  rwBytesOwn (addr + BitVec.ofNat 64 len) (obs.drop (off + len)) ∗
                  rwRegionsOwn rest) ⊢ ⌜obs.length ≤ 2 ^ 64⌝ := by
                have hlim : 3 * USER_VA_LIMIT ≤ 2 ^ 64 := by decide
                have h1 : ptsTo addr .full bs ⊢ ⌜bs.length ≤ USER_VA_LIMIT⌝ := by
                  by_cases hne : bs = []
                  · subst hne; exact pure_intro (by simp)
                  · exact (ptsTo_va_bound hne).trans (pure_elim fun h => pure_intro (by omega))
                have h2 : rwBytesOwn base (obs.take off) ⊢
                    ⌜(obs.take off).length ≤ USER_VA_LIMIT⌝ := by
                  by_cases hpos : 0 < (obs.take off).length
                  · exact (rwBytesOwn_va_bound hpos).trans (pure_elim fun h => pure_intro (by omega))
                  · exact pure_intro (by omega)
                have h3 : rwBytesOwn (addr + BitVec.ofNat 64 len) (obs.drop (off + len)) ⊢
                    ⌜(obs.drop (off + len)).length ≤ USER_VA_LIMIT⌝ := by
                  by_cases hpos : 0 < (obs.drop (off + len)).length
                  · exact (rwBytesOwn_va_bound hpos).trans (pure_elim fun h => pure_intro (by omega))
                  · exact pure_intro (by omega)
                have ha := sepConj_mono (entails_self_pure h1)
                  (sepConj_mono (entails_self_pure h2)
                    (sepConj_mono (entails_self_pure h3) (Entails.rfl (P := rwRegionsOwn rest))))
                refine ha.trans ?_
                calc (⌜bs.length ≤ USER_VA_LIMIT⌝ ∗ ptsTo addr .full bs) ∗
                    (⌜(obs.take off).length ≤ USER_VA_LIMIT⌝ ∗ rwBytesOwn base (obs.take off)) ∗
                    (⌜(obs.drop (off + len)).length ≤ USER_VA_LIMIT⌝ ∗
                      rwBytesOwn (addr + BitVec.ofNat 64 len) (obs.drop (off + len))) ∗
                    rwRegionsOwn rest
                  _ ⊢ (⌜bs.length ≤ USER_VA_LIMIT⌝ ∗
                       ⌜(obs.take off).length ≤ USER_VA_LIMIT⌝ ∗
                       ⌜(obs.drop (off + len)).length ≤ USER_VA_LIMIT⌝) ∗
                      (ptsTo addr .full bs ∗ rwBytesOwn base (obs.take off) ∗
                       rwBytesOwn (addr + BitVec.ofNat 64 len) (obs.drop (off + len)) ∗
                       rwRegionsOwn rest) := by sep_perm
                  _ ⊢ ⌜bs.length ≤ USER_VA_LIMIT⌝ ∗
                       ⌜(obs.take off).length ≤ USER_VA_LIMIT⌝ ∗
                       ⌜(obs.drop (off + len)).length ≤ USER_VA_LIMIT⌝ := sepConj_elim_left _ _
                  _ ⊢ ⌜obs.length ≤ 2 ^ 64⌝ := by
                      refine pure_sepConj_elim_left fun hm => pure_sepConj_elim_left fun ht =>
                        pure_elim fun hd => pure_intro ?_
                      simp only [List.length_take, List.length_drop] at ht hd
                      omega
              refine (entails_self_pure h64_from_parts).trans (pure_sepConj_elim_left fun hlen64 => ?_)
              show _ ⊢ rwBytesOwn base obs ∗ rwRegionsOwn rest
              rw [rwBytesOwn_split_three_eq hbnd' hlen64, hmap]
              calc ptsTo addr .full bs ∗ rwBytesOwn base (obs.take off) ∗
                    rwBytesOwn (addr + BitVec.ofNat 64 len) (obs.drop (off + len)) ∗
                    rwRegionsOwn rest
                _ ⊢ rwBytesOwn addr (bs.map some) ∗ rwBytesOwn base (obs.take off) ∗
                    rwBytesOwn (addr + BitVec.ofNat 64 len) (obs.drop (off + len)) ∗
                    rwRegionsOwn rest := sepConj_mono (ptsTo_to_rwBytesOwn addr bs) Entails.rfl
                _ ⊢ (rwBytesOwn base (obs.take off) ∗ rwBytesOwn addr (bs.map some) ∗
                    rwBytesOwn (addr + BitVec.ofNat 64 len) (obs.drop (off + len))) ∗
                    rwRegionsOwn rest := by sep_perm
      · rcases ih hread with ⟨R', hlen', h1, h2, hva'⟩
        refine ⟨rwBytesOwn base obs ∗ R', hlen', ?_, ?_, (sepConj_elim_right _ _).trans hva'⟩
        · calc rwRegionsOwn ((base, obs) :: rest)
            _ = rwBytesOwn base obs ∗ rwRegionsOwn rest := rfl
            _ ⊢ rwBytesOwn base obs ∗ (ptsTo addr .full bs ∗ R') := sepConj_mono Entails.rfl h1
            _ ⊢ ptsTo addr .full bs ∗ rwBytesOwn base obs ∗ R' := by sep_perm
        · calc ptsTo addr .full bs ∗ rwBytesOwn base obs ∗ R'
            _ ⊢ rwBytesOwn base obs ∗ (ptsTo addr .full bs ∗ R') := by sep_perm
            _ ⊢ rwBytesOwn base obs ∗ rwRegionsOwn rest := sepConj_mono Entails.rfl h2

private theorem readSliceState_sound {ro : List SepRegion} {rw : List RWRegion}
    {addr : BitVec 64} {len : Nat} {bs : List (BitVec 8)}
    (hread : readSliceState (sepRegionsToMem ro) rw addr len = some bs) :
    ∃ (dq : Dfrac) (R : SepProp),
      bs.length = len ∧
      (rwRegionsOwn rw ∗ regionsOwn ro ⊢ ptsTo addr dq bs ∗ R) ∧
      (ptsTo addr dq bs ∗ R ⊢ rwRegionsOwn rw ∗ regionsOwn ro) ∧
      (rwRegionsOwn rw ∗ regionsOwn ro ⊢ ⌜addr.toNat + len ≤ 2 ^ 64⌝) := by
  simp only [readSliceState] at hread
  cases h : readSliceRW rw addr len with
  | uninit => simp [h] at hread
  | hit bs' =>
      simp [h] at hread; cases hread
      rcases readSliceRW_sound h with ⟨R, hlen, h1, h2, hva⟩
      refine ⟨.full, R ∗ regionsOwn ro, hlen, ?_, ?_, (sepConj_elim_left _ _).trans hva⟩
      · calc rwRegionsOwn rw ∗ regionsOwn ro
          _ ⊢ (ptsTo addr .full bs ∗ R) ∗ regionsOwn ro := sepConj_mono h1 Entails.rfl
          _ ⊢ ptsTo addr .full bs ∗ R ∗ regionsOwn ro := by sep_perm
      · calc ptsTo addr .full bs ∗ R ∗ regionsOwn ro
          _ ⊢ (ptsTo addr .full bs ∗ R) ∗ regionsOwn ro := by sep_perm
          _ ⊢ rwRegionsOwn rw ∗ regionsOwn ro := sepConj_mono h2 Entails.rfl
  | miss =>
      simp [h] at hread
      rcases readSliceRO_sound hread with ⟨dq, R, hlen, h1, h2, hva⟩
      refine ⟨dq, rwRegionsOwn rw ∗ R, hlen, ?_, ?_, (sepConj_elim_right _ _).trans hva⟩
      · calc rwRegionsOwn rw ∗ regionsOwn ro
          _ ⊢ rwRegionsOwn rw ∗ (ptsTo addr dq bs ∗ R) := sepConj_mono Entails.rfl h1
          _ ⊢ ptsTo addr dq bs ∗ rwRegionsOwn rw ∗ R := by sep_perm
      · calc ptsTo addr dq bs ∗ rwRegionsOwn rw ∗ R
          _ ⊢ rwRegionsOwn rw ∗ (ptsTo addr dq bs ∗ R) := by sep_perm
          _ ⊢ rwRegionsOwn rw ∗ regionsOwn ro := sepConj_mono Entails.rfl h2

private def halfDfrac : Dfrac → Dfrac
  | .own q => .own ⟨q.1 / 2, by have := q.2; grind⟩
  | .discarded => .discarded

private theorem ptsTo_half_split (addr : BitVec 64) (dq : Dfrac) (bs : List (BitVec 8)) :
    ptsTo addr dq bs = (ptsTo addr (halfDfrac dq) bs ∗ ptsTo addr (halfDfrac dq) bs) := by
  cases dq with
  | own q =>
      have hq : q = ⟨q.1 / 2, by have := q.2; grind⟩ + ⟨q.1 / 2, by have := q.2; grind⟩ := by
        cases q with
        | mk val pos =>
            change Qp.mk val pos = Qp.mk (val / 2 + val / 2) _
            congr 1; grind
      conv => lhs; rw [hq]
      exact ptsTo_split_own addr _ _ bs
  | discarded =>
      exact pers_dup (ptsTo addr .discarded bs)

private def halfSepRegions (ro : List SepRegion) : List SepRegion :=
  ro.map fun (a, dq, bs) => (a, halfDfrac dq, bs)

private theorem regionsOwn_half_split (ro : List SepRegion) :
    regionsOwn ro = (regionsOwn (halfSepRegions ro) ∗ regionsOwn (halfSepRegions ro)) := by
  induction ro with
  | nil => simp [halfSepRegions, regionsOwn]
  | cons hd rest ih =>
      rcases hd with ⟨a, dq, bs⟩
      simp only [halfSepRegions, List.map_cons, regionsOwn]
      rw [ptsTo_half_split a dq bs, ih]
      sep_perm

private theorem sepRegionsToMem_half (ro : List SepRegion) :
    sepRegionsToMem (halfSepRegions ro) = sepRegionsToMem ro := by
  induction ro with
  | nil => rfl
  | cons hd rest ih =>
      rcases hd with ⟨a, dq, bs⟩
      simp [halfSepRegions, sepRegionsToMem]

private def rwHalfOwn (base : BitVec 64) : List (Option (BitVec 8)) → SepProp
  | [] => emp
  | some b :: rest => ptsTo base (.own Qp.half) [b] ∗ rwHalfOwn (base + 1#64) rest
  | none :: rest => rwHalfOwn (base + 1#64) rest

private theorem rwHalfOwn_append (base : BitVec 64) (obs1 obs2 : List (Option (BitVec 8))) :
    rwHalfOwn base (obs1 ++ obs2) =
      (rwHalfOwn base obs1 ∗ rwHalfOwn (base + BitVec.ofNat 64 obs1.length) obs2) := by
  induction obs1 generalizing base with
  | nil => simp [rwHalfOwn]
  | cons o rest ih =>
      have haddr : (base + 1#64) + BitVec.ofNat 64 rest.length =
          base + BitVec.ofNat 64 (rest.length + 1) := by
        have : BitVec.ofNat 64 (rest.length + 1) = 1#64 + BitVec.ofNat 64 rest.length := by
          apply BitVec.eq_of_toNat_eq; simp; omega
        rw [this]; bv_omega
      cases o with
      | some b =>
          simp only [List.cons_append, rwHalfOwn, List.length_cons, ih (base + 1#64), haddr]
          sep_perm
      | none =>
          simp only [List.cons_append, rwHalfOwn, List.length_cons, ih (base + 1#64), haddr]

private theorem rwHalfOwn_map_some (base : BitVec 64) (bs : List (BitVec 8))
    (h64 : bs.length ≤ 2 ^ 64) :
    rwHalfOwn base (bs.map some) = ptsTo base (.own Qp.half) bs := by
  induction bs generalizing base with
  | nil => simp [rwHalfOwn, ptsTo_nil]
  | cons b rest ih =>
      simp only [List.map_cons, rwHalfOwn]
      have hsplit := ptsTo_split_at_eq (base := base) (dq := .own Qp.half) (bs := b :: rest)
        (k := 1) (by simp) h64
      simp only [List.take_succ_cons, List.take_zero, List.drop_succ_cons, List.drop_zero] at hsplit
      rw [hsplit, ih (base + 1#64) (by simp at h64; omega)]

private theorem rwBytesOwnAux_split_half (base : BitVec 64) (obs : List (Option (BitVec 8))) :
    ∃ R : SepProp,
      rwBytesOwnAux base obs = (rwHalfOwn base obs ∗ rwHalfOwn base obs ∗ R) := by
  induction obs generalizing base with
  | nil => exact ⟨emp, by simp [rwBytesOwnAux, rwHalfOwn]⟩
  | cons o rest ih =>
      rcases ih (base + 1#64) with ⟨R, hR⟩
      cases o with
      | some b =>
          refine ⟨R, ?_⟩
          simp only [rwBytesOwnAux, rwHalfOwn]
          rw [hR]
          have hf : Qp.full = Qp.half + Qp.half := Qp.full_eq_half_add_half
          change ptsTo base (.own Qp.full) [b] ∗ _ = _
          rw [hf, ptsTo_split_own]
          sep_perm
      | none =>
          refine ⟨ptsToUninit base 1 ∗ R, ?_⟩
          simp only [rwBytesOwnAux, rwHalfOwn]
          rw [hR]
          sep_perm

private def rwRegionsHalfOwn : List RWRegion → SepProp
  | [] => emp
  | (base, obs) :: rest => ⌜obs.length ≤ 2 ^ 64⌝ ∗ rwHalfOwn base obs ∗ rwRegionsHalfOwn rest

private theorem rwRegionsOwn_split_half (rw : List RWRegion) :
    ∃ R : SepProp, rwRegionsOwn rw = (rwRegionsHalfOwn rw ∗ rwRegionsHalfOwn rw ∗ R) := by
  induction rw with
  | nil => exact ⟨emp, by simp [rwRegionsOwn, rwRegionsHalfOwn]⟩
  | cons hd rest ih =>
      rcases hd with ⟨base, obs⟩
      rcases rwBytesOwnAux_split_half base obs with ⟨R1, h1⟩
      rcases ih with ⟨R2, h2⟩
      refine ⟨R1 ∗ R2, ?_⟩
      simp only [rwRegionsOwn, rwBytesOwn, rwRegionsHalfOwn]
      rw [h1, h2]
      have hdup : (⌜obs.length ≤ 2 ^ 64⌝ : SepProp) =
          (⌜obs.length ≤ 2 ^ 64⌝ ∗ ⌜obs.length ≤ 2 ^ 64⌝) := pers_dup _
      conv => lhs; rw [hdup]
      sep_perm

private theorem readSliceRW_half_sound {rw : List RWRegion} {addr : BitVec 64} {len : Nat}
    {bs : List (BitVec 8)}
    (hread : readSliceRW rw addr len = .hit bs) :
    ∃ R : SepProp,
      bs.length = len ∧
      (rwRegionsHalfOwn rw ⊢ ptsTo addr (.own Qp.half) bs ∗ R) ∧
      (ptsTo addr (.own Qp.half) bs ∗ R ⊢ rwRegionsHalfOwn rw) := by
  induction rw with
  | nil => simp [readSliceRW] at hread
  | cons hd rest ih =>
      rcases hd with ⟨base, obs⟩
      dsimp only [readSliceRW] at hread
      split at hread
      · rename_i hbnd
        have hbnd' : (addr - base).toNat + len ≤ obs.length := by simpa using hbnd
        cases hopt : readOptBytes (readOptSlice obs (addr - base).toNat len) with
        | none => rw [hopt] at hread; cases hread
        | some bs' =>
            rw [hopt] at hread; cases hread
            have hlenSlice : (readOptSlice obs (addr - base).toNat len).length = len := by
              simp only [readOptSlice, List.length_take, List.length_drop]; omega
            have hlen : bs.length = len := (readOptBytes_len hopt).trans hlenSlice
            have hmap : readOptSlice obs (addr - base).toNat len = bs.map some :=
              readOptBytes_eq_map_some hopt
            let off := (addr - base).toNat
            have haddr : base + BitVec.ofNat 64 off = addr := (addr_eq_base_add_sub base addr).symm
            have hsplit : obs = obs.take off ++ (readOptSlice obs off len ++ obs.drop (off + len)) := by
              simp only [readOptSlice]
              have hs := (List.take_append_drop len (obs.drop off)).symm
              rw [List.drop_drop] at hs
              rw [← hs, List.take_append_drop]
            have hlen1 : (obs.take off).length = off := List.length_take_of_le (by omega)
            have hdecomp : rwHalfOwn base obs =
                (rwHalfOwn base (obs.take off) ∗
                 rwHalfOwn addr (bs.map some) ∗
                 rwHalfOwn (addr + BitVec.ofNat 64 len) (obs.drop (off + len))) := by
              conv => lhs; rw [hsplit]
              rw [rwHalfOwn_append, hlen1, haddr, rwHalfOwn_append, hlenSlice, hmap]
            refine ⟨⌜obs.length ≤ 2 ^ 64⌝ ∗ rwHalfOwn base (obs.take off) ∗
                rwHalfOwn (addr + BitVec.ofNat 64 len) (obs.drop (off + len)) ∗
                rwRegionsHalfOwn rest, hlen, ?_, ?_⟩
            · simp only [rwRegionsHalfOwn]
              refine pure_sepConj_elim_left fun h64 => ?_
              rw [hdecomp, rwHalfOwn_map_some addr bs (by omega)]
              exact (pure_sepConj_intro_left h64 Entails.rfl).trans (by sep_perm)
            · simp only [rwRegionsHalfOwn]
              calc ptsTo addr (.own Qp.half) bs ∗ ⌜obs.length ≤ 2 ^ 64⌝ ∗
                    rwHalfOwn base (obs.take off) ∗
                    rwHalfOwn (addr + BitVec.ofNat 64 len) (obs.drop (off + len)) ∗
                    rwRegionsHalfOwn rest
                _ ⊢ ⌜obs.length ≤ 2 ^ 64⌝ ∗
                    (ptsTo addr (.own Qp.half) bs ∗ rwHalfOwn base (obs.take off) ∗
                     rwHalfOwn (addr + BitVec.ofNat 64 len) (obs.drop (off + len)) ∗
                     rwRegionsHalfOwn rest) := by sep_perm
                _ ⊢ ⌜obs.length ≤ 2 ^ 64⌝ ∗ rwHalfOwn base obs ∗ rwRegionsHalfOwn rest := by
                    refine pure_sepConj_elim_left fun h64 => ?_
                    rw [hdecomp, rwHalfOwn_map_some addr bs (by omega)]
                    exact pure_sepConj_intro_left h64 (by sep_perm)
      · rcases ih hread with ⟨R', hlen', h1, h2⟩
        refine ⟨⌜obs.length ≤ 2 ^ 64⌝ ∗ rwHalfOwn base obs ∗ R', hlen', ?_, ?_⟩
        · simp only [rwRegionsHalfOwn]
          calc ⌜obs.length ≤ 2 ^ 64⌝ ∗ rwHalfOwn base obs ∗ rwRegionsHalfOwn rest
            _ ⊢ ⌜obs.length ≤ 2 ^ 64⌝ ∗ rwHalfOwn base obs ∗ (ptsTo addr (.own Qp.half) bs ∗ R') :=
                sepConj_mono Entails.rfl (sepConj_mono Entails.rfl h1)
            _ ⊢ ptsTo addr (.own Qp.half) bs ∗ ⌜obs.length ≤ 2 ^ 64⌝ ∗ rwHalfOwn base obs ∗ R' := by
                sep_perm
        · simp only [rwRegionsHalfOwn]
          calc ptsTo addr (.own Qp.half) bs ∗ ⌜obs.length ≤ 2 ^ 64⌝ ∗ rwHalfOwn base obs ∗ R'
            _ ⊢ ⌜obs.length ≤ 2 ^ 64⌝ ∗ rwHalfOwn base obs ∗ (ptsTo addr (.own Qp.half) bs ∗ R') := by
                sep_perm
            _ ⊢ ⌜obs.length ≤ 2 ^ 64⌝ ∗ rwHalfOwn base obs ∗ rwRegionsHalfOwn rest :=
                sepConj_mono Entails.rfl (sepConj_mono Entails.rfl h2)

/-- Simultaneous read focusing for two possibly overlapping slices (`p1`, `p2`) from `(ro, rw)`. -/
private theorem readSliceState_pair_sound {ro : List SepRegion} {rw : List RWRegion}
    {p1 p2 : BitVec 64} {len : Nat} {bs1 bs2 : List (BitVec 8)}
    (h1 : readSliceState (sepRegionsToMem ro) rw p1 len = some bs1)
    (h2 : readSliceState (sepRegionsToMem ro) rw p2 len = some bs2) :
    ∃ (dq1 dq2 : Dfrac) (R : SepProp),
      bs1.length = len ∧ bs2.length = len ∧
      (rwRegionsOwn rw ∗ regionsOwn ro ⊢ ptsTo p1 dq1 bs1 ∗ ptsTo p2 dq2 bs2 ∗ R) ∧
      (ptsTo p1 dq1 bs1 ∗ ptsTo p2 dq2 bs2 ∗ R ⊢ rwRegionsOwn rw ∗ regionsOwn ro) ∧
      (rwRegionsOwn rw ∗ regionsOwn ro ⊢ ⌜p1.toNat + len ≤ 2 ^ 64 ∧ p2.toNat + len ≤ 2 ^ 64⌝) := by
  have hsingle : ∀ (p : BitVec 64) (bs : List (BitVec 8)),
      readSliceState (sepRegionsToMem ro) rw p len = some bs →
      ∃ (dq : Dfrac) (R : SepProp),
        bs.length = len ∧
        (rwRegionsHalfOwn rw ∗ regionsOwn (halfSepRegions ro) ⊢ ptsTo p dq bs ∗ R) ∧
        (ptsTo p dq bs ∗ R ⊢ rwRegionsHalfOwn rw ∗ regionsOwn (halfSepRegions ro)) := by
    intro p bs hr
    simp only [readSliceState] at hr
    cases hrw : readSliceRW rw p len with
    | uninit => simp [hrw] at hr
    | hit bs' =>
        simp [hrw] at hr; cases hr
        rcases readSliceRW_half_sound hrw with ⟨R, hlen, ha, hb⟩
        exact ⟨.own Qp.half, R ∗ regionsOwn (halfSepRegions ro), hlen,
          (sepConj_mono ha Entails.rfl).trans (by sep_perm),
          (by sep_perm : _ ⊢ (ptsTo p (.own Qp.half) bs ∗ R) ∗ _).trans (sepConj_mono hb Entails.rfl)⟩
    | miss =>
        simp [hrw] at hr
        rw [← sepRegionsToMem_half ro] at hr
        rcases readSliceRO_sound hr with ⟨dq, R, hlen, ha, hb, _⟩
        exact ⟨dq, rwRegionsHalfOwn rw ∗ R, hlen,
          (sepConj_mono Entails.rfl ha).trans (by sep_perm),
          (by sep_perm : _ ⊢ rwRegionsHalfOwn rw ∗ (ptsTo p dq bs ∗ R)).trans
            (sepConj_mono Entails.rfl hb)⟩
  rcases hsingle p1 bs1 h1 with ⟨dq1, R1, hlen1, ha1, hb1⟩
  rcases hsingle p2 bs2 h2 with ⟨dq2, R2, hlen2, ha2, hb2⟩
  rcases rwRegionsOwn_split_half rw with ⟨Rrem, hsplitRW⟩
  rcases readSliceState_sound h1 with ⟨_, _, _, _, _, hva1⟩
  rcases readSliceState_sound h2 with ⟨_, _, _, _, _, hva2⟩
  have hva : rwRegionsOwn rw ∗ regionsOwn ro ⊢
      ⌜p1.toNat + len ≤ 2 ^ 64 ∧ p2.toNat + len ≤ 2 ^ 64⌝ := by
    rw [← pure_sepConj_pure]
    exact (entails_self_pure hva1).trans (sepConj_mono Entails.rfl hva2)
  refine ⟨dq1, dq2, R1 ∗ R2 ∗ Rrem, hlen1, hlen2, ?_, ?_, hva⟩
  · rw [hsplitRW, regionsOwn_half_split ro]
    calc (rwRegionsHalfOwn rw ∗ rwRegionsHalfOwn rw ∗ Rrem) ∗
          (regionsOwn (halfSepRegions ro) ∗ regionsOwn (halfSepRegions ro))
      _ ⊢ (rwRegionsHalfOwn rw ∗ regionsOwn (halfSepRegions ro)) ∗
          (rwRegionsHalfOwn rw ∗ regionsOwn (halfSepRegions ro)) ∗ Rrem := by sep_perm
      _ ⊢ (ptsTo p1 dq1 bs1 ∗ R1) ∗ (ptsTo p2 dq2 bs2 ∗ R2) ∗ Rrem :=
          sepConj_mono ha1 (sepConj_mono ha2 Entails.rfl)
      _ ⊢ ptsTo p1 dq1 bs1 ∗ ptsTo p2 dq2 bs2 ∗ R1 ∗ R2 ∗ Rrem := by sep_perm
  · rw [hsplitRW, regionsOwn_half_split ro]
    calc ptsTo p1 dq1 bs1 ∗ ptsTo p2 dq2 bs2 ∗ R1 ∗ R2 ∗ Rrem
      _ ⊢ (ptsTo p1 dq1 bs1 ∗ R1) ∗ (ptsTo p2 dq2 bs2 ∗ R2) ∗ Rrem := by sep_perm
      _ ⊢ (rwRegionsHalfOwn rw ∗ regionsOwn (halfSepRegions ro)) ∗
          (rwRegionsHalfOwn rw ∗ regionsOwn (halfSepRegions ro)) ∗ Rrem :=
          sepConj_mono hb1 (sepConj_mono hb2 Entails.rfl)
      _ ⊢ (rwRegionsHalfOwn rw ∗ rwRegionsHalfOwn rw ∗ Rrem) ∗
          (regionsOwn (halfSepRegions ro) ∗ regionsOwn (halfSepRegions ro)) := by sep_perm

private theorem writeRWRegions_idx_sound {rw rw' : List RWRegion} {addr : BitVec 64}
    {patch : List (BitVec 8)} {i : Nat}
    (hidx : findRWRegionIdx rw addr patch.length = some i)
    (hw : writeRWRegions rw addr patch = some rw') :
    ∃ hlt : i < rw.length,
      rw' = rw.take i ++ [(rw[i].1, writeOptSlice rw[i].2 (addr - rw[i].1).toNat (patch.map some))] ++
        rw.drop (i + 1) := by
  induction rw generalizing rw' i with
  | nil => simp [findRWRegionIdx] at hidx
  | cons hd rest ih =>
      rcases hd with ⟨base, obs⟩
      dsimp only [findRWRegionIdx, writeRWRegions] at hidx hw
      split at hidx
      · rename_i hbnd
        rw [ite_eq_left hbnd] at hw
        cases hidx; cases hw
        exact ⟨Nat.zero_lt_succ _, rfl⟩
      · rename_i hbnd
        rw [ite_eq_right (fun h => absurd h hbnd)] at hw
        simp only [Option.map_eq_some_iff] at hidx hw
        rcases hidx with ⟨i', hi', rfl⟩
        rcases hw with ⟨rwRest', hwRest, rfl⟩
        rcases ih hi' hwRest with ⟨hlt, hEq⟩
        refine ⟨Nat.succ_lt_succ hlt, ?_⟩
        simp only [List.take_succ_cons, List.drop_succ_cons, List.getElem_cons_succ,
          List.cons_append]
        exact congrArg ((base, obs) :: ·) hEq

private theorem readSliceRW_idx_sound {rw : List RWRegion} {addr : BitVec 64} {len : Nat}
    {bs : List (BitVec 8)} {i : Nat}
    (hidx : findRWRegionIdx rw addr len = some i)
    (hr : readSliceRW rw addr len = .hit bs) :
    ∃ hlt : i < rw.length,
      (addr - rw[i].1).toNat + len ≤ rw[i].2.length ∧
      readOptBytes (readOptSlice rw[i].2 (addr - rw[i].1).toNat len) = some bs ∧
      bs.length = len := by
  induction rw generalizing i with
  | nil => simp [findRWRegionIdx] at hidx
  | cons hd rest ih =>
      rcases hd with ⟨base, obs⟩
      dsimp only [findRWRegionIdx, readSliceRW] at hidx hr
      split at hidx
      · rename_i hbnd
        rw [ite_eq_left hbnd] at hr
        cases hidx
        cases hopt : readOptBytes (readOptSlice obs (addr - base).toNat len) with
        | none => rw [hopt] at hr; cases hr
        | some bs' =>
            rw [hopt] at hr; cases hr
            have hbnd' : (addr - base).toNat + len ≤ obs.length := by simpa using hbnd
            have hlenSlice : (readOptSlice obs (addr - base).toNat len).length = len := by
              simp only [readOptSlice, List.length_take, List.length_drop]; omega
            exact ⟨Nat.zero_lt_succ _, hbnd', hopt, (readOptBytes_len hopt).trans hlenSlice⟩
      · rename_i hbnd
        rw [ite_eq_right (fun h => absurd h hbnd)] at hr
        simp only [Option.map_eq_some_iff] at hidx
        rcases hidx with ⟨i', hi', rfl⟩
        rcases ih hi' hr with ⟨hlt, hbnd', hopt, hlen⟩
        exact ⟨Nat.succ_lt_succ hlt, hbnd', hopt, hlen⟩

private theorem rwBytesOwn_focus_single_write {base dst : BitVec 64}
    {obs : List (Option (BitVec 8))} {patch : List (BitVec 8)}
    (hbnd : (dst - base).toNat + patch.length ≤ obs.length) :
    ∃ R : SepProp,
      (rwBytesOwn base obs ⊢ |==> (ptsToUninit dst patch.length ∗ R)) ∧
      (ptsTo dst .full patch ∗ R ⊢
        rwBytesOwn base (writeOptSlice obs (dst - base).toNat (patch.map some))) := by
  have hw : writeRWRegions [(base, obs)] dst patch =
      some [(base, writeOptSlice obs (dst - base).toNat (patch.map some))] := by
    dsimp only [writeRWRegions]
    have hdec : decide ((dst - base).toNat + patch.length ≤ obs.length) = true := by
      simpa using hbnd
    simp only [hdec, ↓reduceIte]
  rcases writeRWRegions_sound hw with ⟨R, h1, h2⟩
  simp only [rwRegionsOwn, sepConj_emp] at h1 h2
  exact ⟨R, h1, h2⟩

private theorem rwBytesOwn_focus_single_read {base src : BitVec 64}
    {obs : List (Option (BitVec 8))} {len : Nat} {bs : List (BitVec 8)}
    (hbnd : (src - base).toNat + len ≤ obs.length)
    (hopt : readOptBytes (readOptSlice obs (src - base).toNat len) = some bs) :
    ∃ R : SepProp,
      (rwBytesOwn base obs ⊢ ptsTo src .full bs ∗ R) ∧
      (ptsTo src .full bs ∗ R ⊢ rwBytesOwn base obs) := by
  have hr : readSliceRW [(base, obs)] src len = .hit bs := by
    dsimp only [readSliceRW]
    have hdec : decide ((src - base).toNat + len ≤ obs.length) = true := by
      simpa using hbnd
    simp only [hdec, ↓reduceIte, hopt]
  rcases readSliceRW_sound hr with ⟨R, _, h1, h2, _⟩
  simp only [rwRegionsOwn, sepConj_emp] at h1 h2
  exact ⟨R, h1, h2⟩

private theorem rwBytesOwn_focus_intra_nonoverlap {base dst src : BitVec 64}
    {obs : List (Option (BitVec 8))} {n : Nat} {srcBs : List (BitVec 8)}
    (hd : (dst - base).toNat + n ≤ obs.length)
    (hs : (src - base).toNat + n ≤ obs.length)
    (hopt : readOptBytes (readOptSlice obs (src - base).toNat n) = some srcBs)
    (hlen : srcBs.length = n)
    (hdisj : (dst - base).toNat + n ≤ (src - base).toNat ∨
             (src - base).toNat + n ≤ (dst - base).toNat) :
    ∃ R : SepProp,
      (rwBytesOwn base obs ⊢ |==> (ptsToUninit dst n ∗ ptsTo src .full srcBs ∗ R)) ∧
      (ptsTo dst .full srcBs ∗ ptsTo src .full srcBs ∗ R ⊢
        rwBytesOwn base (writeOptSlice obs (dst - base).toNat (srcBs.map some))) := by
  let dOff := (dst - base).toNat
  let sOff := (src - base).toNat
  have hdstAddr : base + BitVec.ofNat 64 dOff = dst := (addr_eq_base_add_sub base dst).symm
  have hsrcAddr : base + BitVec.ofNat 64 sOff = src := (addr_eq_base_add_sub base src).symm
  have hmap : readOptSlice obs sOff n = srcBs.map some := readOptBytes_eq_map_some hopt
  cases hdisj with
  | inl hds =>
      let p1 := obs.take dOff
      let p2 := readOptSlice obs dOff n
      let p3 := readOptSlice obs (dOff + n) (sOff - (dOff + n))
      let p4 := readOptSlice obs sOff n
      let p5 := obs.drop (sOff + n)
      have hp1 : p1.length = dOff := List.length_take_of_le (by omega)
      have hp2 : p2.length = n := by simp [p2, readOptSlice]; omega
      have hp3 : p3.length = sOff - (dOff + n) := by simp [p3, readOptSlice]; omega
      have hp4 : p4.length = n := by simp [p4, readOptSlice]; omega
      have hsplit : obs = p1 ++ p2 ++ p3 ++ p4 ++ p5 := by
        simp only [p1, p2, p3, p4, p5, readOptSlice]
        have h45 : obs.drop sOff = (obs.drop sOff).take n ++ obs.drop (sOff + n) := by
          rw [← List.drop_drop, List.take_append_drop]
        have h345 : obs.drop (dOff + n) =
            (obs.drop (dOff + n)).take (sOff - (dOff + n)) ++ obs.drop sOff := by
          have hadd : dOff + n + (sOff - (dOff + n)) = sOff := by omega
          have h := (List.take_append_drop (sOff - (dOff + n)) (obs.drop (dOff + n))).symm
          rw [List.drop_drop, hadd] at h
          exact h
        have h2345 : obs.drop dOff = (obs.drop dOff).take n ++ obs.drop (dOff + n) := by
          rw [← List.drop_drop, List.take_append_drop]
        rw [List.append_assoc, List.append_assoc, List.append_assoc, ← h45, ← h345, ← h2345,
          List.take_append_drop]
      have hwriteEq : writeOptSlice obs dOff (srcBs.map some) =
          p1 ++ srcBs.map some ++ p3 ++ p4 ++ p5 := by
        simp only [writeOptSlice, List.length_map, hlen]
        have h345 : obs.drop (dOff + n) = p3 ++ p4 ++ p5 := by
          simp only [p3, p4, p5, readOptSlice]
          have h45 : obs.drop sOff = (obs.drop sOff).take n ++ obs.drop (sOff + n) := by
            rw [← List.drop_drop, List.take_append_drop]
          have hadd : dOff + n + (sOff - (dOff + n)) = sOff := by omega
          have h := (List.take_append_drop (sOff - (dOff + n)) (obs.drop (dOff + n))).symm
          rw [List.drop_drop, hadd] at h
          rw [List.append_assoc, ← h45]
          exact h
        rw [h345]; simp only [p1, List.append_assoc]
      have hbase3 : base + BitVec.ofNat 64 (dOff + n) = dst + BitVec.ofNat 64 n := by
        rw [bv64_add_ofNat_add, hdstAddr]
      have hbase5 : base + BitVec.ofNat 64 (sOff + n) = src + BitVec.ofNat 64 n := by
        rw [bv64_add_ofNat_add, hsrcAddr]
      have h5split : ∀ mid : List (Option (BitVec 8)), mid.length = n → obs.length ≤ 2 ^ 64 →
          rwBytesOwn base (p1 ++ mid ++ p3 ++ p4 ++ p5) =
          (rwBytesOwn base p1 ∗ rwBytesOwn dst mid ∗
           rwBytesOwn (dst + BitVec.ofNat 64 n) p3 ∗
           rwBytesOwn src p4 ∗
           rwBytesOwn (src + BitVec.ofNat 64 n) p5) := by
        intro mid hmid h64
        have htot : (p1 ++ mid ++ p3 ++ p4 ++ p5).length = obs.length := by
          simp only [List.length_append, hp1, hmid, hp3, hp4, p5, List.length_drop]; omega
        rw [rwBytesOwn_append (by simp only [List.length_append] at htot ⊢; omega)]
        have hlen1234 : (p1 ++ mid ++ p3 ++ p4).length = sOff + n := by
          simp only [List.length_append, hp1, hmid, hp3, hp4]; omega
        rw [hlen1234, hbase5]
        rw [rwBytesOwn_append (by simp only [List.length_append] at hlen1234 ⊢; omega)]
        have hlen123 : (p1 ++ mid ++ p3).length = sOff := by
          simp only [List.length_append, hp1, hmid, hp3]; omega
        rw [hlen123, hsrcAddr]
        rw [rwBytesOwn_append (by simp only [List.length_append] at hlen123 ⊢; omega)]
        have hlen12 : (p1 ++ mid).length = dOff + n := by
          simp only [List.length_append, hp1, hmid]
        rw [hlen12, hbase3]
        rw [rwBytesOwn_append (by simp only [hp1, hmid]; omega)]
        rw [hp1, hdstAddr]
        sep_perm
      refine ⟨⌜obs.length ≤ 2 ^ 64⌝ ∗ rwBytesOwn base p1 ∗
          rwBytesOwn (dst + BitVec.ofNat 64 n) p3 ∗
          rwBytesOwn (src + BitVec.ofNat 64 n) p5, ?_, ?_⟩
      · have h64 : rwBytesOwn base obs ⊢ ⌜obs.length ≤ 2 ^ 64⌝ := sepConj_elim_left _ _
        refine (entails_self_pure h64).trans (pure_sepConj_elim_left fun hlen64 => ?_)
        have hlhs : rwBytesOwn base obs =
            (rwBytesOwn base p1 ∗ rwBytesOwn dst p2 ∗ rwBytesOwn (dst + BitVec.ofNat 64 n) p3 ∗
             rwBytesOwn src p4 ∗ rwBytesOwn (src + BitVec.ofNat 64 n) p5) := by
          conv => lhs; rw [hsplit]
          exact h5split p2 hp2 hlen64
        rw [hlhs]
        have hdu : rwBytesOwn dst p2 ⊢ |==> ptsToUninit dst n := by
          rw [← hp2]; exact rwBytesOwn_to_ptsToUninit dst p2
        have hsr : rwBytesOwn src p4 ⊢ ptsTo src .full srcBs := by
          change rwBytesOwn src (readOptSlice obs sOff n) ⊢ _
          rw [hmap]; exact rwBytesOwn_to_ptsTo src srcBs
        calc rwBytesOwn base p1 ∗ rwBytesOwn dst p2 ∗ rwBytesOwn (dst + BitVec.ofNat 64 n) p3 ∗
              rwBytesOwn src p4 ∗ rwBytesOwn (src + BitVec.ofNat 64 n) p5
          _ ⊢ rwBytesOwn dst p2 ∗ (rwBytesOwn src p4 ∗ rwBytesOwn base p1 ∗
              rwBytesOwn (dst + BitVec.ofNat 64 n) p3 ∗ rwBytesOwn (src + BitVec.ofNat 64 n) p5) := by
              sep_perm
          _ ⊢ (|==> ptsToUninit dst n) ∗ (ptsTo src .full srcBs ∗ rwBytesOwn base p1 ∗
              rwBytesOwn (dst + BitVec.ofNat 64 n) p3 ∗ rwBytesOwn (src + BitVec.ofNat 64 n) p5) :=
              sepConj_mono hdu (sepConj_mono hsr Entails.rfl)
          _ ⊢ |==> (ptsToUninit dst n ∗ ptsTo src .full srcBs ∗
              rwBytesOwn base p1 ∗ rwBytesOwn (dst + BitVec.ofNat 64 n) p3 ∗
              rwBytesOwn (src + BitVec.ofNat 64 n) p5) := bupd_frame_r _ _
          _ ⊢ |==> (ptsToUninit dst n ∗ ptsTo src .full srcBs ∗ ⌜obs.length ≤ 2 ^ 64⌝ ∗
              rwBytesOwn base p1 ∗ rwBytesOwn (dst + BitVec.ofNat 64 n) p3 ∗
              rwBytesOwn (src + BitVec.ofNat 64 n) p5) :=
              bupd_mono ((pure_sepConj_intro_left hlen64 Entails.rfl).trans (by sep_perm))
      · refine (by sep_perm : _ ⊢ ⌜obs.length ≤ 2 ^ 64⌝ ∗
            (ptsTo dst .full srcBs ∗ ptsTo src .full srcBs ∗ rwBytesOwn base p1 ∗
             rwBytesOwn (dst + BitVec.ofNat 64 n) p3 ∗
             rwBytesOwn (src + BitVec.ofNat 64 n) p5)).trans ?_
        refine pure_sepConj_elim_left fun hlen64 => ?_
        rw [hwriteEq, h5split (srcBs.map some) (by simp [hlen]) hlen64]
        have hsr : ptsTo src .full srcBs ⊢ rwBytesOwn src p4 := by
          change _ ⊢ rwBytesOwn src (readOptSlice obs sOff n)
          rw [hmap]; exact ptsTo_to_rwBytesOwn src srcBs
        calc ptsTo dst .full srcBs ∗ ptsTo src .full srcBs ∗ rwBytesOwn base p1 ∗
              rwBytesOwn (dst + BitVec.ofNat 64 n) p3 ∗ rwBytesOwn (src + BitVec.ofNat 64 n) p5
          _ ⊢ rwBytesOwn dst (srcBs.map some) ∗ rwBytesOwn src p4 ∗ rwBytesOwn base p1 ∗
              rwBytesOwn (dst + BitVec.ofNat 64 n) p3 ∗ rwBytesOwn (src + BitVec.ofNat 64 n) p5 :=
              sepConj_mono (ptsTo_to_rwBytesOwn dst srcBs) (sepConj_mono hsr Entails.rfl)
          _ ⊢ _ := by sep_perm
  | inr hsd =>
      let p1 := obs.take sOff
      let p2 := readOptSlice obs sOff n
      let p3 := readOptSlice obs (sOff + n) (dOff - (sOff + n))
      let p4 := readOptSlice obs dOff n
      let p5 := obs.drop (dOff + n)
      have hp1 : p1.length = sOff := List.length_take_of_le (by omega)
      have hp2 : p2.length = n := by simp [p2, readOptSlice]; omega
      have hp3 : p3.length = dOff - (sOff + n) := by simp [p3, readOptSlice]; omega
      have hp4 : p4.length = n := by simp [p4, readOptSlice]; omega
      have hsplit : obs = p1 ++ p2 ++ p3 ++ p4 ++ p5 := by
        simp only [p1, p2, p3, p4, p5, readOptSlice]
        have h45 : obs.drop dOff = (obs.drop dOff).take n ++ obs.drop (dOff + n) := by
          rw [← List.drop_drop, List.take_append_drop]
        have h345 : obs.drop (sOff + n) =
            (obs.drop (sOff + n)).take (dOff - (sOff + n)) ++ obs.drop dOff := by
          have hadd : sOff + n + (dOff - (sOff + n)) = dOff := by omega
          have h := (List.take_append_drop (dOff - (sOff + n)) (obs.drop (sOff + n))).symm
          rw [List.drop_drop, hadd] at h
          exact h
        have h2345 : obs.drop sOff = (obs.drop sOff).take n ++ obs.drop (sOff + n) := by
          rw [← List.drop_drop, List.take_append_drop]
        rw [List.append_assoc, List.append_assoc, List.append_assoc, ← h45, ← h345, ← h2345,
          List.take_append_drop]
      have hwriteEq : writeOptSlice obs dOff (srcBs.map some) =
          p1 ++ p2 ++ p3 ++ srcBs.map some ++ p5 := by
        simp only [writeOptSlice, List.length_map, hlen]
        have h123 : obs.take dOff = p1 ++ p2 ++ p3 := by
          have h123len : (p1 ++ p2 ++ p3).length = dOff := by
            simp only [List.length_append, hp1, hp2, hp3]; omega
          have hsp2 : obs = (p1 ++ p2 ++ p3) ++ (p4 ++ p5) := by
            simpa [List.append_assoc] using hsplit
          rw [hsp2, List.take_left' h123len]
        rw [h123]
      have hbase3 : base + BitVec.ofNat 64 (sOff + n) = src + BitVec.ofNat 64 n := by
        rw [bv64_add_ofNat_add, hsrcAddr]
      have hbase5 : base + BitVec.ofNat 64 (dOff + n) = dst + BitVec.ofNat 64 n := by
        rw [bv64_add_ofNat_add, hdstAddr]
      have h5split : ∀ mid : List (Option (BitVec 8)), mid.length = n → obs.length ≤ 2 ^ 64 →
          rwBytesOwn base (p1 ++ p2 ++ p3 ++ mid ++ p5) =
          (rwBytesOwn base p1 ∗ rwBytesOwn src p2 ∗
           rwBytesOwn (src + BitVec.ofNat 64 n) p3 ∗
           rwBytesOwn dst mid ∗
           rwBytesOwn (dst + BitVec.ofNat 64 n) p5) := by
        intro mid hmid h64
        have htot : (p1 ++ p2 ++ p3 ++ mid ++ p5).length = obs.length := by
          simp only [List.length_append, hp1, hp2, hp3, hmid, p5, List.length_drop]; omega
        rw [rwBytesOwn_append (by simp only [List.length_append] at htot ⊢; omega)]
        have hlen1234 : (p1 ++ p2 ++ p3 ++ mid).length = dOff + n := by
          simp only [List.length_append, hp1, hp2, hp3, hmid]; omega
        rw [hlen1234, hbase5]
        rw [rwBytesOwn_append (by simp only [List.length_append] at hlen1234 ⊢; omega)]
        have hlen123 : (p1 ++ p2 ++ p3).length = dOff := by
          simp only [List.length_append, hp1, hp2, hp3]; omega
        rw [hlen123, hdstAddr]
        rw [rwBytesOwn_append (by simp only [List.length_append] at hlen123 ⊢; omega)]
        have hlen12 : (p1 ++ p2).length = sOff + n := by
          simp only [List.length_append, hp1, hp2]
        rw [hlen12, hbase3]
        rw [rwBytesOwn_append (by simp only [hp1, hp2]; omega)]
        rw [hp1, hsrcAddr]
        sep_perm
      refine ⟨⌜obs.length ≤ 2 ^ 64⌝ ∗ rwBytesOwn base p1 ∗
          rwBytesOwn (src + BitVec.ofNat 64 n) p3 ∗
          rwBytesOwn (dst + BitVec.ofNat 64 n) p5, ?_, ?_⟩
      · have h64 : rwBytesOwn base obs ⊢ ⌜obs.length ≤ 2 ^ 64⌝ := sepConj_elim_left _ _
        refine (entails_self_pure h64).trans (pure_sepConj_elim_left fun hlen64 => ?_)
        have hlhs : rwBytesOwn base obs =
            (rwBytesOwn base p1 ∗ rwBytesOwn src p2 ∗ rwBytesOwn (src + BitVec.ofNat 64 n) p3 ∗
             rwBytesOwn dst p4 ∗ rwBytesOwn (dst + BitVec.ofNat 64 n) p5) := by
          conv => lhs; rw [hsplit]
          exact h5split p4 hp4 hlen64
        rw [hlhs]
        have hdu : rwBytesOwn dst p4 ⊢ |==> ptsToUninit dst n := by
          rw [← hp4]; exact rwBytesOwn_to_ptsToUninit dst p4
        have hsr : rwBytesOwn src p2 ⊢ ptsTo src .full srcBs := by
          change rwBytesOwn src (readOptSlice obs sOff n) ⊢ _
          rw [hmap]; exact rwBytesOwn_to_ptsTo src srcBs
        calc rwBytesOwn base p1 ∗ rwBytesOwn src p2 ∗ rwBytesOwn (src + BitVec.ofNat 64 n) p3 ∗
              rwBytesOwn dst p4 ∗ rwBytesOwn (dst + BitVec.ofNat 64 n) p5
          _ ⊢ rwBytesOwn dst p4 ∗ (rwBytesOwn src p2 ∗ rwBytesOwn base p1 ∗
              rwBytesOwn (src + BitVec.ofNat 64 n) p3 ∗ rwBytesOwn (dst + BitVec.ofNat 64 n) p5) := by
              sep_perm
          _ ⊢ (|==> ptsToUninit dst n) ∗ (ptsTo src .full srcBs ∗ rwBytesOwn base p1 ∗
              rwBytesOwn (src + BitVec.ofNat 64 n) p3 ∗ rwBytesOwn (dst + BitVec.ofNat 64 n) p5) :=
              sepConj_mono hdu (sepConj_mono hsr Entails.rfl)
          _ ⊢ |==> (ptsToUninit dst n ∗ ptsTo src .full srcBs ∗
              rwBytesOwn base p1 ∗ rwBytesOwn (src + BitVec.ofNat 64 n) p3 ∗
              rwBytesOwn (dst + BitVec.ofNat 64 n) p5) := bupd_frame_r _ _
          _ ⊢ |==> (ptsToUninit dst n ∗ ptsTo src .full srcBs ∗ ⌜obs.length ≤ 2 ^ 64⌝ ∗
              rwBytesOwn base p1 ∗ rwBytesOwn (src + BitVec.ofNat 64 n) p3 ∗
              rwBytesOwn (dst + BitVec.ofNat 64 n) p5) :=
              bupd_mono ((pure_sepConj_intro_left hlen64 Entails.rfl).trans (by sep_perm))
      · refine (by sep_perm : _ ⊢ ⌜obs.length ≤ 2 ^ 64⌝ ∗
            (ptsTo dst .full srcBs ∗ ptsTo src .full srcBs ∗ rwBytesOwn base p1 ∗
             rwBytesOwn (src + BitVec.ofNat 64 n) p3 ∗
             rwBytesOwn (dst + BitVec.ofNat 64 n) p5)).trans ?_
        refine pure_sepConj_elim_left fun hlen64 => ?_
        rw [hwriteEq, h5split (srcBs.map some) (by simp [hlen]) hlen64]
        have hsr : ptsTo src .full srcBs ⊢ rwBytesOwn src p2 := by
          change _ ⊢ rwBytesOwn src (readOptSlice obs sOff n)
          rw [hmap]; exact ptsTo_to_rwBytesOwn src srcBs
        calc ptsTo dst .full srcBs ∗ ptsTo src .full srcBs ∗ rwBytesOwn base p1 ∗
              rwBytesOwn (src + BitVec.ofNat 64 n) p3 ∗ rwBytesOwn (dst + BitVec.ofNat 64 n) p5
          _ ⊢ rwBytesOwn dst (srcBs.map some) ∗ rwBytesOwn src p2 ∗ rwBytesOwn base p1 ∗
              rwBytesOwn (src + BitVec.ofNat 64 n) p3 ∗ rwBytesOwn (dst + BitVec.ofNat 64 n) p5 :=
              sepConj_mono (ptsTo_to_rwBytesOwn dst srcBs) (sepConj_mono hsr Entails.rfl)
          _ ⊢ _ := by sep_perm

private theorem rwRegionsOwn_split_elem (rw : List RWRegion) {i : Nat} (hi : i < rw.length) :
    rwRegionsOwn rw =
      (rwRegionsOwn (rw.take i) ∗ rwBytesOwn rw[i].1 rw[i].2 ∗ rwRegionsOwn (rw.drop (i + 1))) := by
  have hsplit : rw = rw.take i ++ [rw[i]] ++ rw.drop (i + 1) := by
    have := List.take_append_drop i rw
    have hdrop : rw.drop i = rw[i] :: rw.drop (i + 1) := List.drop_eq_getElem_cons hi
    rw [hdrop] at this
    rw [List.append_assoc]; exact this.symm
  conv => lhs; rw [hsplit]
  rw [rwRegionsOwn_append, rwRegionsOwn_append]
  simp only [rwRegionsOwn, sepConj_emp]
  sep_perm

private theorem rwRegionsOwn_split_two (rw : List RWRegion) {i j : Nat}
    (hi : i < rw.length) (hj : j < rw.length) (hij : i < j) :
    rwRegionsOwn rw =
      (rwRegionsOwn (rw.take i) ∗ rwBytesOwn rw[i].1 rw[i].2 ∗
       rwRegionsOwn ((rw.drop (i + 1)).take (j - i - 1)) ∗
       rwBytesOwn rw[j].1 rw[j].2 ∗ rwRegionsOwn (rw.drop (j + 1))) := by
  rw [rwRegionsOwn_split_elem rw hi]
  have hj' : j - i - 1 < (rw.drop (i + 1)).length := by simp; omega
  have hget : (rw.drop (i + 1))[j - i - 1] = rw[j] := by
    simp only [List.getElem_drop]
    congr 1; omega
  have hdrop : (rw.drop (i + 1)).drop (j - i - 1 + 1) = rw.drop (j + 1) := by
    rw [List.drop_drop]; congr 1; omega
  rw [rwRegionsOwn_split_elem (rw.drop (i + 1)) hj', hget, hdrop]

private theorem findRWRegionIdx_bound {rw : List RWRegion} {addr : BitVec 64} {n i : Nat}
    (hidx : findRWRegionIdx rw addr n = some i) (hi : i < rw.length) :
    (addr - rw[i].1).toNat + n ≤ rw[i].2.length := by
  induction rw generalizing i with
  | nil => simp at hi
  | cons hd rest ih =>
      rcases hd with ⟨b, o⟩
      dsimp only [findRWRegionIdx] at hidx
      split at hidx
      · rename_i hb
        cases hidx
        simpa using hb
      · simp only [Option.map_eq_some_iff] at hidx
        rcases hidx with ⟨i', hi', rfl⟩
        exact ih hi' (Nat.lt_of_succ_lt_succ hi)

private theorem copyRegionNonOverlapRW_sound {ro : List SepRegion} {rw rw' : List RWRegion}
    {dst src : BitVec 64} {n : Nat} {srcBs : List (BitVec 8)}
    (hcopy : copyRegionNonOverlapRW (sepRegionsToMem ro) rw dst src n = some (srcBs, rw')) :
    ∃ (dq : Dfrac) (R : SepProp),
      srcBs.length = n ∧
      (rwRegionsOwn rw ∗ regionsOwn ro ⊢ |==> (ptsToUninit dst n ∗ ptsTo src dq srcBs ∗ R)) ∧
      (ptsTo dst .full srcBs ∗ ptsTo src dq srcBs ∗ R ⊢ rwRegionsOwn rw' ∗ regionsOwn ro) ∧
      (rwRegionsOwn rw ∗ regionsOwn ro ⊢ ⌜dst.toNat + n ≤ 2 ^ 64 ∧ src.toNat + n ≤ 2 ^ 64⌝) := by
  dsimp only [copyRegionNonOverlapRW] at hcopy
  cases hsr : readSliceRW rw src n with
  | uninit => rw [hsr] at hcopy; cases hcopy
  | miss =>
      rw [hsr] at hcopy
      cases hro : readSliceRO (sepRegionsToMem ro) src n with
      | none => rw [hro] at hcopy; cases hcopy
      | some bs =>
          rw [hro] at hcopy
          simp only [Option.map_eq_some_iff] at hcopy
          rcases hcopy with ⟨rw1, hw, hpair⟩
          cases hpair
          rcases readSliceRO_sound hro with ⟨dq, Rro, hlen, hro1, hro2, hvaSrc⟩
          rcases writeRWRegions_sound hw with ⟨Rrw, hrw1, hrw2⟩
          have hvaDst := writeRWRegions_va_bound hw
          rw [hlen] at hrw1 hvaDst
          have hva : rwRegionsOwn rw ∗ regionsOwn ro ⊢
              ⌜dst.toNat + n ≤ 2 ^ 64 ∧ src.toNat + n ≤ 2 ^ 64⌝ := by
            rw [← pure_sepConj_pure]
            exact sepConj_mono hvaDst hvaSrc
          refine ⟨dq, Rrw ∗ Rro, hlen, ?_, ?_, hva⟩
          · calc rwRegionsOwn rw ∗ regionsOwn ro
              _ ⊢ (|==> (ptsToUninit dst n ∗ Rrw)) ∗ (ptsTo src dq srcBs ∗ Rro) :=
                  sepConj_mono hrw1 hro1
              _ ⊢ |==> ((ptsToUninit dst n ∗ Rrw) ∗ (ptsTo src dq srcBs ∗ Rro)) :=
                  bupd_frame_r _ _
              _ ⊢ |==> (ptsToUninit dst n ∗ ptsTo src dq srcBs ∗ Rrw ∗ Rro) :=
                  bupd_mono (by sep_perm)
          · calc ptsTo dst .full srcBs ∗ ptsTo src dq srcBs ∗ Rrw ∗ Rro
              _ ⊢ (ptsTo dst .full srcBs ∗ Rrw) ∗ (ptsTo src dq srcBs ∗ Rro) := by sep_perm
              _ ⊢ rwRegionsOwn rw' ∗ regionsOwn ro := sepConj_mono hrw2 hro2
  | hit bs =>
      rw [hsr] at hcopy
      cases hsi : findRWRegionIdx rw src n with
      | none => rw [hsi] at hcopy; cases hcopy
      | some si =>
          cases hdi : findRWRegionIdx rw dst n with
          | none => rw [hsi, hdi] at hcopy; cases hcopy
          | some di =>
              rw [hsi, hdi] at hcopy
              dsimp only at hcopy
              cases hnoCond : (if (si != di) = true then true
                else match rw[si]? with
                | some (base, _) =>
                    decide ((dst - base).toNat + n ≤ (src - base).toNat ∨
                            (src - base).toNat + n ≤ (dst - base).toNat)
                | none => false) with
              | false => rw [hnoCond] at hcopy; cases hcopy
              | true =>
                  rw [hnoCond] at hcopy
                  simp only [↓reduceIte, Option.map_eq_some_iff] at hcopy
                  rcases hcopy with ⟨rw1, hw, hpair⟩
                  cases hpair
                  have hno := hnoCond
                  rcases readSliceRW_idx_sound hsi hsr with ⟨hsiLt, hsBnd, hsOpt, hlen⟩
                  have hdi' : findRWRegionIdx rw dst srcBs.length = some di := by rwa [hlen]
                  rcases writeRWRegions_idx_sound hdi' hw with ⟨hdiLt, hrwEq⟩
                  have hvaDst := writeRWRegions_va_bound hw
                  rw [hlen] at hvaDst
                  rcases readSliceRW_sound hsr with ⟨_, _, _, _, hvaSrc⟩
                  have hva : rwRegionsOwn rw ∗ regionsOwn ro ⊢
                      ⌜dst.toNat + n ≤ 2 ^ 64 ∧ src.toNat + n ≤ 2 ^ 64⌝ := by
                    rw [← pure_sepConj_pure]
                    exact (sepConj_elim_left _ _).trans
                      ((entails_self_pure hvaDst).trans (sepConj_mono Entails.rfl hvaSrc))
                  have hdBnd : (dst - rw[di].1).toNat + srcBs.length ≤ rw[di].2.length := by
                    rw [hlen]; exact findRWRegionIdx_bound hdi hdiLt
                  by_cases hsame : si = di
                  · subst hsame
                    simp only [bne_self_eq_false, Bool.false_eq_true, ↓reduceIte,
                      List.getElem?_eq_getElem hsiLt, decide_eq_true_eq] at hno
                    rcases rwBytesOwn_focus_intra_nonoverlap (by omega) hsBnd hsOpt hlen hno with
                      ⟨Rloc, h1, h2⟩
                    refine ⟨.full, Rloc ∗ rwRegionsOwn (rw.take si) ∗
                        rwRegionsOwn (rw.drop (si + 1)) ∗ regionsOwn ro, hlen, ?_, ?_, hva⟩
                    · rw [rwRegionsOwn_split_elem rw hsiLt]
                      calc (rwRegionsOwn (rw.take si) ∗ rwBytesOwn rw[si].1 rw[si].2 ∗
                            rwRegionsOwn (rw.drop (si + 1))) ∗ regionsOwn ro
                        _ ⊢ rwBytesOwn rw[si].1 rw[si].2 ∗
                            (rwRegionsOwn (rw.take si) ∗ rwRegionsOwn (rw.drop (si + 1)) ∗
                              regionsOwn ro) := by sep_perm
                        _ ⊢ (|==> (ptsToUninit dst n ∗ ptsTo src .full srcBs ∗ Rloc)) ∗
                            (rwRegionsOwn (rw.take si) ∗ rwRegionsOwn (rw.drop (si + 1)) ∗
                              regionsOwn ro) := sepConj_mono h1 Entails.rfl
                        _ ⊢ |==> ((ptsToUninit dst n ∗ ptsTo src .full srcBs ∗ Rloc) ∗
                            (rwRegionsOwn (rw.take si) ∗ rwRegionsOwn (rw.drop (si + 1)) ∗
                              regionsOwn ro)) := bupd_frame_r _ _
                        _ ⊢ |==> _ := bupd_mono (by sep_perm)
                    · rw [hrwEq, rwRegionsOwn_append, rwRegionsOwn_append]
                      simp only [rwRegionsOwn, sepConj_emp]
                      calc ptsTo dst .full srcBs ∗ ptsTo src .full srcBs ∗
                            Rloc ∗ rwRegionsOwn (rw.take si) ∗ rwRegionsOwn (rw.drop (si + 1)) ∗
                            regionsOwn ro
                        _ ⊢ (ptsTo dst .full srcBs ∗ ptsTo src .full srcBs ∗ Rloc) ∗
                            rwRegionsOwn (rw.take si) ∗ rwRegionsOwn (rw.drop (si + 1)) ∗
                            regionsOwn ro := by sep_perm
                        _ ⊢ rwBytesOwn rw[si].1
                              (writeOptSlice rw[si].2 (dst - rw[si].1).toNat (srcBs.map some)) ∗
                            rwRegionsOwn (rw.take si) ∗ rwRegionsOwn (rw.drop (si + 1)) ∗
                            regionsOwn ro := sepConj_mono h2 Entails.rfl
                        _ ⊢ _ := by sep_perm
                  · rcases rwBytesOwn_focus_single_write hdBnd with ⟨Rd, hd1, hd2⟩
                    rw [hlen] at hd1
                    rcases rwBytesOwn_focus_single_read hsBnd hsOpt with ⟨Rs, hs1, hs2⟩
                    by_cases hlt : si < di
                    · refine ⟨.full, Rd ∗ Rs ∗ rwRegionsOwn (rw.take si) ∗
                          rwRegionsOwn ((rw.drop (si + 1)).take (di - si - 1)) ∗
                          rwRegionsOwn (rw.drop (di + 1)) ∗ regionsOwn ro, hlen, ?_, ?_, hva⟩
                      · rw [rwRegionsOwn_split_two rw hsiLt hdiLt hlt]
                        calc (rwRegionsOwn (rw.take si) ∗ rwBytesOwn rw[si].1 rw[si].2 ∗
                              rwRegionsOwn ((rw.drop (si + 1)).take (di - si - 1)) ∗
                              rwBytesOwn rw[di].1 rw[di].2 ∗ rwRegionsOwn (rw.drop (di + 1))) ∗
                              regionsOwn ro
                          _ ⊢ rwBytesOwn rw[di].1 rw[di].2 ∗ rwBytesOwn rw[si].1 rw[si].2 ∗
                              (rwRegionsOwn (rw.take si) ∗
                               rwRegionsOwn ((rw.drop (si + 1)).take (di - si - 1)) ∗
                               rwRegionsOwn (rw.drop (di + 1)) ∗ regionsOwn ro) := by sep_perm
                          _ ⊢ (|==> (ptsToUninit dst n ∗ Rd)) ∗ (ptsTo src .full srcBs ∗ Rs) ∗
                              (rwRegionsOwn (rw.take si) ∗
                               rwRegionsOwn ((rw.drop (si + 1)).take (di - si - 1)) ∗
                               rwRegionsOwn (rw.drop (di + 1)) ∗ regionsOwn ro) :=
                              sepConj_mono hd1 (sepConj_mono hs1 Entails.rfl)
                          _ ⊢ |==> ((ptsToUninit dst n ∗ Rd) ∗ (ptsTo src .full srcBs ∗ Rs) ∗
                              (rwRegionsOwn (rw.take si) ∗
                               rwRegionsOwn ((rw.drop (si + 1)).take (di - si - 1)) ∗
                               rwRegionsOwn (rw.drop (di + 1)) ∗ regionsOwn ro)) :=
                              bupd_frame_r _ _
                          _ ⊢ |==> _ := bupd_mono (by sep_perm)
                      · rw [hrwEq, rwRegionsOwn_append, rwRegionsOwn_append]
                        simp only [rwRegionsOwn, sepConj_emp]
                        have hsiTake : si < (rw.take di).length := by rw [List.length_take]; omega
                        have hgetTake : (rw.take di)[si] = rw[si] := List.getElem_take
                        have htakeTake : (rw.take di).take si = rw.take si := by
                          rw [List.take_take, Nat.min_eq_left (by omega)]
                        have hdropTake : (rw.take di).drop (si + 1) =
                            (rw.drop (si + 1)).take (di - si - 1) := by
                          rw [List.drop_take, Nat.sub_add_eq]
                        rw [rwRegionsOwn_split_elem (rw.take di) hsiTake, hgetTake, htakeTake,
                          hdropTake]
                        calc ptsTo dst .full srcBs ∗ ptsTo src .full srcBs ∗ Rd ∗ Rs ∗
                              rwRegionsOwn (rw.take si) ∗
                              rwRegionsOwn ((rw.drop (si + 1)).take (di - si - 1)) ∗
                              rwRegionsOwn (rw.drop (di + 1)) ∗ regionsOwn ro
                          _ ⊢ (ptsTo dst .full srcBs ∗ Rd) ∗ (ptsTo src .full srcBs ∗ Rs) ∗
                              rwRegionsOwn (rw.take si) ∗
                              rwRegionsOwn ((rw.drop (si + 1)).take (di - si - 1)) ∗
                              rwRegionsOwn (rw.drop (di + 1)) ∗ regionsOwn ro := by sep_perm
                          _ ⊢ rwBytesOwn rw[di].1
                                (writeOptSlice rw[di].2 (dst - rw[di].1).toNat (srcBs.map some)) ∗
                              rwBytesOwn rw[si].1 rw[si].2 ∗
                              rwRegionsOwn (rw.take si) ∗
                              rwRegionsOwn ((rw.drop (si + 1)).take (di - si - 1)) ∗
                              rwRegionsOwn (rw.drop (di + 1)) ∗ regionsOwn ro :=
                              sepConj_mono hd2 (sepConj_mono hs2 Entails.rfl)
                          _ ⊢ _ := by sep_perm
                    · have hlt' : di < si := by omega
                      refine ⟨.full, Rd ∗ Rs ∗ rwRegionsOwn (rw.take di) ∗
                          rwRegionsOwn ((rw.drop (di + 1)).take (si - di - 1)) ∗
                          rwRegionsOwn (rw.drop (si + 1)) ∗ regionsOwn ro, hlen, ?_, ?_, hva⟩
                      · rw [rwRegionsOwn_split_two rw hdiLt hsiLt hlt']
                        calc (rwRegionsOwn (rw.take di) ∗ rwBytesOwn rw[di].1 rw[di].2 ∗
                              rwRegionsOwn ((rw.drop (di + 1)).take (si - di - 1)) ∗
                              rwBytesOwn rw[si].1 rw[si].2 ∗ rwRegionsOwn (rw.drop (si + 1))) ∗
                              regionsOwn ro
                          _ ⊢ rwBytesOwn rw[di].1 rw[di].2 ∗ rwBytesOwn rw[si].1 rw[si].2 ∗
                              (rwRegionsOwn (rw.take di) ∗
                               rwRegionsOwn ((rw.drop (di + 1)).take (si - di - 1)) ∗
                               rwRegionsOwn (rw.drop (si + 1)) ∗ regionsOwn ro) := by sep_perm
                          _ ⊢ (|==> (ptsToUninit dst n ∗ Rd)) ∗ (ptsTo src .full srcBs ∗ Rs) ∗
                              (rwRegionsOwn (rw.take di) ∗
                               rwRegionsOwn ((rw.drop (di + 1)).take (si - di - 1)) ∗
                               rwRegionsOwn (rw.drop (si + 1)) ∗ regionsOwn ro) :=
                              sepConj_mono hd1 (sepConj_mono hs1 Entails.rfl)
                          _ ⊢ |==> ((ptsToUninit dst n ∗ Rd) ∗ (ptsTo src .full srcBs ∗ Rs) ∗
                              (rwRegionsOwn (rw.take di) ∗
                               rwRegionsOwn ((rw.drop (di + 1)).take (si - di - 1)) ∗
                               rwRegionsOwn (rw.drop (si + 1)) ∗ regionsOwn ro)) :=
                              bupd_frame_r _ _
                          _ ⊢ |==> _ := bupd_mono (by sep_perm)
                      · rw [hrwEq, rwRegionsOwn_append, rwRegionsOwn_append]
                        simp only [rwRegionsOwn, sepConj_emp]
                        have hsiDrop : si - di - 1 < (rw.drop (di + 1)).length := by simp; omega
                        have hgetDrop : (rw.drop (di + 1))[si - di - 1] = rw[si] := by
                          simp only [List.getElem_drop]; congr 1; omega
                        have hdropDrop : (rw.drop (di + 1)).drop (si - di - 1 + 1) =
                            rw.drop (si + 1) := by
                          rw [List.drop_drop]; congr 1; omega
                        rw [rwRegionsOwn_split_elem (rw.drop (di + 1)) hsiDrop, hgetDrop, hdropDrop]
                        calc ptsTo dst .full srcBs ∗ ptsTo src .full srcBs ∗ Rd ∗ Rs ∗
                              rwRegionsOwn (rw.take di) ∗
                              rwRegionsOwn ((rw.drop (di + 1)).take (si - di - 1)) ∗
                              rwRegionsOwn (rw.drop (si + 1)) ∗ regionsOwn ro
                          _ ⊢ (ptsTo dst .full srcBs ∗ Rd) ∗ (ptsTo src .full srcBs ∗ Rs) ∗
                              rwRegionsOwn (rw.take di) ∗
                              rwRegionsOwn ((rw.drop (di + 1)).take (si - di - 1)) ∗
                              rwRegionsOwn (rw.drop (si + 1)) ∗ regionsOwn ro := by sep_perm
                          _ ⊢ rwBytesOwn rw[di].1
                                (writeOptSlice rw[di].2 (dst - rw[di].1).toNat (srcBs.map some)) ∗
                              rwBytesOwn rw[si].1 rw[si].2 ∗
                              rwRegionsOwn (rw.take di) ∗
                              rwRegionsOwn ((rw.drop (di + 1)).take (si - di - 1)) ∗
                              rwRegionsOwn (rw.drop (si + 1)) ∗ regionsOwn ro :=
                              sepConj_mono hd2 (sepConj_mono hs2 Entails.rfl)
                          _ ⊢ _ := by sep_perm

/-! ## Region-Level `MProgOk` Rules for `memset`, `memcpy`, & `memcmp`/`bcmp` -/

/-- Direct `MProgOk` rule for `memset(dst, c, n)`: discharges the call purely via
    `writeRWRegions rw dst (List.replicate n.toNat (c.truncate 8)) = some rw'` with zero manual
    `SepProp` framing, zero VA-bound side conditions, and exact `r0 = dst`. -/
theorem MProgOk.call_memset {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {α : Type}
    {sym : SymId} {stackNeed : Nat} {dst c n : BitVec 64}
    {k : List Val → MProg α} {rw rw' : List RWRegion} {P : SepProp}
    {Q : α → List RWRegion → SepProp}
    (hcall : callees.hasCall sym (abiCallSpec 3 1 (memsetUninitAbiSpec stackNeed)))
    (hfill : writeRWRegions rw dst (List.replicate n.toNat (c.truncate 8)) = some rw')
    (hk : MProgOk callees ro tailPost (k [.i64 dst]) rw' P Q) :
    MProgOk callees ro tailPost (.call sym [.i64 dst, .i64 c, .i64 n] 1 k) rw P Q := by
  rcases writeRWRegions_sound hfill with ⟨R, h1, h2⟩
  have hva := writeRWRegions_va_bound hfill
  simp only [List.length_replicate] at h1 hva
  refine .call hcall (R := R ∗ regionsOwn ro ∗ P)
    (rwOf := fun _ => rw')
    (pOf := fun rv => ⌜rv = [.i64 dst]⌝ ∗ P) ?_ ?_ ?_
  · simp only [abiCallSpec, abiCallPre_3, memsetUninitAbiSpec]
    calc rwRegionsOwn rw ∗ regionsOwn ro ∗ P
      _ ⊢ (⌜dst.toNat + n.toNat ≤ 2 ^ 64⌝ ∗ rwRegionsOwn rw) ∗ regionsOwn ro ∗ P :=
          sepConj_mono (entails_self_pure hva) Entails.rfl
      _ ⊢ ⌜dst.toNat + n.toNat ≤ 2 ^ 64⌝ ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ P) := by sep_perm
      _ ⊢ |==> ((⌜dst.toNat + n.toNat ≤ 2 ^ 64⌝ ∗ ptsToUninit dst n.toNat) ∗
            R ∗ regionsOwn ro ∗ P) := by
          refine pure_sepConj_elim_left fun hbound => ?_
          calc rwRegionsOwn rw ∗ regionsOwn ro ∗ P
            _ ⊢ (|==> (ptsToUninit dst n.toNat ∗ R)) ∗ (regionsOwn ro ∗ P) :=
                sepConj_mono h1 Entails.rfl
            _ ⊢ |==> ((ptsToUninit dst n.toNat ∗ R) ∗ (regionsOwn ro ∗ P)) := bupd_frame_r _ _
            _ ⊢ |==> ((⌜dst.toNat + n.toNat ≤ 2 ^ 64⌝ ∗ ptsToUninit dst n.toNat) ∗
                  R ∗ regionsOwn ro ∗ P) :=
                bupd_mono ((pure_sepConj_intro_left hbound Entails.rfl).trans (by sep_perm))
  · intro rv hlen hall
    rcases rv with _ | ⟨v0, rest⟩
    · simp at hlen
    · rcases rest with _ | ⟨_, _⟩
      · rcases hall v0 (by simp) with ⟨r0, rfl⟩
        simp only [abiCallSpec, abiCallPost, regsOfArgs, memsetUninitAbiSpec]
        refine Entails.trans ?_ (bupd_intro _)
        calc (ptsTo dst .full (List.replicate n.toNat (c.truncate 8)) ∗ ⌜r0 = dst⌝) ∗
              R ∗ regionsOwn ro ∗ P
          _ ⊢ ⌜r0 = dst⌝ ∗ ((ptsTo dst .full (List.replicate n.toNat (c.truncate 8)) ∗ R) ∗
              regionsOwn ro ∗ P) := by sep_perm
          _ ⊢ rwRegionsOwn rw' ∗ regionsOwn ro ∗ (⌜[Val.i64 r0] = [Val.i64 dst]⌝ ∗ P) := by
              refine pure_sepConj_elim_left fun hr0 => ?_
              subst hr0
              refine (sepConj_mono h2 Entails.rfl).trans ?_
              exact (pure_sepConj_intro_left (φ := [Val.i64 r0] = [Val.i64 r0]) rfl Entails.rfl).trans
                (by sep_perm)
      · simp at hlen
  · intro rv _ _
    exact .pure_left fun heq => by subst heq; exact hk

/-- Continuation rule for `fillRegionM` (`memset`). -/
theorem MProgOk.fillRegionM_bind {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {α : Type}
    {sym : SymId} {stackNeed : Nat} {dst c n : BitVec 64}
    {k : BitVec 64 → MProg α} {rw rw' : List RWRegion} {P : SepProp}
    {Q : α → List RWRegion → SepProp}
    (hcall : callees.hasCall sym (abiCallSpec 3 1 (memsetUninitAbiSpec stackNeed)))
    (hfill : writeRWRegions rw dst (List.replicate n.toNat (c.truncate 8)) = some rw')
    (hk : MProgOk callees ro tailPost (k dst) rw' P Q) :
    MProgOk callees ro tailPost ((fillRegionM sym dst c n).bind k) rw P Q := by
  simp only [fillRegionM, doCall1, MProg.call_bind]
  exact MProgOk.call_memset hcall hfill (by simpa using hk)

/-- Direct `MProgOk` rule for `memcpy(dst, src, n)`: discharges the call purely via
    `copyRegionNonOverlapRW`, handling `ro → rw`, distinct `rw → rw`, and intra-region
    non-overlapping `rw → rw` copies uniformly with zero manual `SepProp` framing. -/
theorem MProgOk.call_memcpy {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {α : Type}
    {sym : SymId} {stackNeed : Nat} {dst src n : BitVec 64}
    {k : List Val → MProg α} {rw rw' : List RWRegion} {srcBs : List (BitVec 8)}
    {P : SepProp} {Q : α → List RWRegion → SepProp}
    (hcall : ∀ dq bs, callees.hasCall sym (abiCallSpec 3 1 (memcpyUninitAbiSpec stackNeed dq bs)))
    (hcopy : copyRegionNonOverlapRW (sepRegionsToMem ro) rw dst src n.toNat = some (srcBs, rw'))
    (hk : MProgOk callees ro tailPost (k [.i64 dst]) rw' P Q) :
    MProgOk callees ro tailPost (.call sym [.i64 dst, .i64 src, .i64 n] 1 k) rw P Q := by
  rcases copyRegionNonOverlapRW_sound hcopy with ⟨dq, R, hlen, h1, h2, hva⟩
  refine .call (hcall dq srcBs) (R := R ∗ P)
    (rwOf := fun _ => rw')
    (pOf := fun rv => ⌜rv = [.i64 dst]⌝ ∗ P) ?_ ?_ ?_
  · simp only [abiCallSpec, abiCallPre_3, memcpyUninitAbiSpec]
    calc rwRegionsOwn rw ∗ regionsOwn ro ∗ P
      _ ⊢ (rwRegionsOwn rw ∗ regionsOwn ro) ∗ P := by sep_perm
      _ ⊢ (⌜dst.toNat + n.toNat ≤ 2 ^ 64 ∧ src.toNat + n.toNat ≤ 2 ^ 64⌝ ∗
           (rwRegionsOwn rw ∗ regionsOwn ro)) ∗ P :=
          sepConj_mono (entails_self_pure hva) Entails.rfl
      _ ⊢ ⌜dst.toNat + n.toNat ≤ 2 ^ 64 ∧ src.toNat + n.toNat ≤ 2 ^ 64⌝ ∗
          ((rwRegionsOwn rw ∗ regionsOwn ro) ∗ P) := by sep_perm
      _ ⊢ |==> ((⌜srcBs.length = n.toNat ∧ dst.toNat + n.toNat ≤ 2 ^ 64 ∧
            src.toNat + n.toNat ≤ 2 ^ 64⌝ ∗
          ptsToUninit dst n.toNat ∗ ptsTo src dq srcBs) ∗ R ∗ P) := by
          refine pure_sepConj_elim_left fun ⟨hdva, hsva⟩ => ?_
          calc (rwRegionsOwn rw ∗ regionsOwn ro) ∗ P
            _ ⊢ (|==> (ptsToUninit dst n.toNat ∗ ptsTo src dq srcBs ∗ R)) ∗ P :=
                sepConj_mono h1 Entails.rfl
            _ ⊢ |==> ((ptsToUninit dst n.toNat ∗ ptsTo src dq srcBs ∗ R) ∗ P) := bupd_frame_r _ _
            _ ⊢ |==> _ := by
                have hpure : srcBs.length = n.toNat ∧ dst.toNat + n.toNat ≤ 2 ^ 64 ∧
                    src.toNat + n.toNat ≤ 2 ^ 64 := ⟨hlen, hdva, hsva⟩
                exact bupd_mono ((pure_sepConj_intro_left hpure Entails.rfl).trans (by sep_perm))
  · intro rv hrlen hall
    rcases rv with _ | ⟨v0, rest⟩
    · simp at hrlen
    · rcases rest with _ | ⟨_, _⟩
      · rcases hall v0 (by simp) with ⟨r0, rfl⟩
        simp only [abiCallSpec, abiCallPost, regsOfArgs, memcpyUninitAbiSpec]
        refine Entails.trans ?_ (bupd_intro _)
        calc (ptsTo dst .full srcBs ∗ ptsTo src dq srcBs ∗ ⌜r0 = dst⌝) ∗ R ∗ P
          _ ⊢ ⌜r0 = dst⌝ ∗ ((ptsTo dst .full srcBs ∗ ptsTo src dq srcBs ∗ R) ∗ P) := by sep_perm
          _ ⊢ rwRegionsOwn rw' ∗ regionsOwn ro ∗ (⌜[Val.i64 r0] = [Val.i64 dst]⌝ ∗ P) := by
              refine pure_sepConj_elim_left fun hr0 => ?_
              subst hr0
              refine (sepConj_mono h2 Entails.rfl).trans ?_
              exact (pure_sepConj_intro_left (φ := [Val.i64 r0] = [Val.i64 r0]) rfl Entails.rfl).trans
                (by sep_perm)
      · simp at hrlen
  · intro rv _ _
    exact .pure_left fun heq => by subst heq; exact hk

/-- Continuation rule for `copyRegionM` (`memcpy`). -/
theorem MProgOk.copyRegionM_bind {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {α : Type}
    {sym : SymId} {stackNeed : Nat} {dst src n : BitVec 64}
    {k : BitVec 64 → MProg α} {rw rw' : List RWRegion} {srcBs : List (BitVec 8)}
    {P : SepProp} {Q : α → List RWRegion → SepProp}
    (hcall : ∀ dq bs, callees.hasCall sym (abiCallSpec 3 1 (memcpyUninitAbiSpec stackNeed dq bs)))
    (hcopy : copyRegionNonOverlapRW (sepRegionsToMem ro) rw dst src n.toNat = some (srcBs, rw'))
    (hk : MProgOk callees ro tailPost (k dst) rw' P Q) :
    MProgOk callees ro tailPost ((copyRegionM sym dst src n).bind k) rw P Q := by
  simp only [copyRegionM, doCall1, MProg.call_bind]
  exact MProgOk.call_memcpy hcall hcopy (by simpa using hk)

/-- Direct `MProgOk` rule for `memcmp`/`bcmp(p1, p2, n)`: discharges the call purely via
    `readSliceState` on `p1` and `p2` with zero manual `SepProp` framing, even when `p1` and
    `p2` overlap or are equal. -/
theorem MProgOk.call_memcmp {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {α : Type}
    {sym : SymId} {stackNeed : Nat} {p1 p2 n : BitVec 64}
    {k : List Val → MProg α} {rw : List RWRegion} {bs1 bs2 : List (BitVec 8)}
    {P : SepProp} {Q : α → List RWRegion → SepProp}
    (hcall : ∀ dq1 dq2 b1 b2,
      callees.hasCall sym (abiCallSpec 3 1 (memcmpAbiSpec stackNeed dq1 dq2 b1 b2)))
    (h1 : readSliceState (sepRegionsToMem ro) rw p1 n.toNat = some bs1)
    (h2 : readSliceState (sepRegionsToMem ro) rw p2 n.toNat = some bs2)
    (hk : ∀ r0 : BitVec 64, (r0.truncate 32 = 0#32 ↔ bs1 = bs2) →
      MProgOk callees ro tailPost (k [.i64 r0]) rw P Q) :
    MProgOk callees ro tailPost (.call sym [.i64 p1, .i64 p2, .i64 n] 1 k) rw P Q := by
  rcases readSliceState_pair_sound h1 h2 with ⟨dq1, dq2, R, hlen1, hlen2, ha, hb, hva⟩
  refine .call (hcall dq1 dq2 bs1 bs2) (R := R ∗ P)
    (rwOf := fun _ => rw)
    (pOf := fun rv =>
      (∃ₛ r0 : BitVec 64, ⌜rv = [.i64 r0] ∧ (r0.truncate 32 = 0#32 ↔ bs1 = bs2)⌝) ∗ P)
    ?_ ?_ ?_
  · simp only [abiCallSpec, abiCallPre_3, memcmpAbiSpec]
    calc rwRegionsOwn rw ∗ regionsOwn ro ∗ P
      _ ⊢ (rwRegionsOwn rw ∗ regionsOwn ro) ∗ P := by sep_perm
      _ ⊢ (⌜p1.toNat + n.toNat ≤ 2 ^ 64 ∧ p2.toNat + n.toNat ≤ 2 ^ 64⌝ ∗
           (rwRegionsOwn rw ∗ regionsOwn ro)) ∗ P :=
          sepConj_mono (entails_self_pure hva) Entails.rfl
      _ ⊢ ⌜p1.toNat + n.toNat ≤ 2 ^ 64 ∧ p2.toNat + n.toNat ≤ 2 ^ 64⌝ ∗
          ((rwRegionsOwn rw ∗ regionsOwn ro) ∗ P) := by sep_perm
      _ ⊢ |==> _ := by
          refine pure_sepConj_elim_left fun ⟨hva1, hva2⟩ => ?_
          have hpure : bs1.length = bs2.length ∧ n = BitVec.ofNat 64 bs1.length ∧
              p1.toNat + bs1.length ≤ 2 ^ 64 ∧ p2.toNat + bs2.length ≤ 2 ^ 64 := by
            refine ⟨by omega, ?_, by omega, by omega⟩
            rw [hlen1]; simp
          refine Entails.trans ?_ (bupd_intro _)
          calc (rwRegionsOwn rw ∗ regionsOwn ro) ∗ P
            _ ⊢ (ptsTo p1 dq1 bs1 ∗ ptsTo p2 dq2 bs2 ∗ R) ∗ P := sepConj_mono ha Entails.rfl
            _ ⊢ _ := (pure_sepConj_intro_left hpure Entails.rfl).trans (by sep_perm)
  · intro rv hrlen hall
    rcases rv with _ | ⟨v0, rest⟩
    · simp at hrlen
    · rcases rest with _ | ⟨_, _⟩
      · rcases hall v0 (by simp) with ⟨r0, rfl⟩
        simp only [abiCallSpec, abiCallPost, regsOfArgs, memcmpAbiSpec]
        refine Entails.trans ?_ (bupd_intro _)
        calc (⌜r0.truncate 32 = 0#32 ↔ bs1 = bs2⌝ ∗ ptsTo p1 dq1 bs1 ∗ ptsTo p2 dq2 bs2) ∗ R ∗ P
          _ ⊢ ⌜r0.truncate 32 = 0#32 ↔ bs1 = bs2⌝ ∗
              ((ptsTo p1 dq1 bs1 ∗ ptsTo p2 dq2 bs2 ∗ R) ∗ P) := by sep_perm
          _ ⊢ rwRegionsOwn rw ∗ regionsOwn ro ∗
              ((∃ₛ r : BitVec 64,
                ⌜[Val.i64 r0] = [Val.i64 r] ∧ (r.truncate 32 = 0#32 ↔ bs1 = bs2)⌝) ∗ P) := by
              refine pure_sepConj_elim_left fun hiff => ?_
              refine (sepConj_mono hb Entails.rfl).trans ?_
              have hp : [Val.i64 r0] = [Val.i64 r0] ∧ (r0.truncate 32 = 0#32 ↔ bs1 = bs2) :=
                ⟨rfl, hiff⟩
              have hex : (emp : SepProp) ⊢
                  ∃ₛ r : BitVec 64,
                    ⌜[Val.i64 r0] = [Val.i64 r] ∧ (r.truncate 32 = 0#32 ↔ bs1 = bs2)⌝ :=
                (pure_intro hp).trans
                  (sepExists_intro (fun r : BitVec 64 =>
                    (⌜[Val.i64 r0] = [Val.i64 r] ∧ (r.truncate 32 = 0#32 ↔ bs1 = bs2)⌝ : SepProp)) r0)
              calc (rwRegionsOwn rw ∗ regionsOwn ro) ∗ P
                _ ⊢ emp ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ P) := by sep_perm
                _ ⊢ (∃ₛ r : BitVec 64,
                      ⌜[Val.i64 r0] = [Val.i64 r] ∧ (r.truncate 32 = 0#32 ↔ bs1 = bs2)⌝) ∗
                    (rwRegionsOwn rw ∗ regionsOwn ro ∗ P) := sepConj_mono hex Entails.rfl
                _ ⊢ _ := by sep_perm
      · simp at hrlen
  · intro rv _ _
    rw [sepExists_sepConj_left]
    refine .exists_left fun r0 => .pure_left fun ⟨heq, hiff⟩ => ?_
    subst heq
    exact hk r0 hiff

/-- Continuation rule for `cmpRegionM` (`memcmp`/`bcmp`). -/
theorem MProgOk.cmpRegionM_bind {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {α : Type}
    {sym : SymId} {stackNeed : Nat} {p1 p2 n : BitVec 64}
    {k : BitVec 64 → MProg α} {rw : List RWRegion} {bs1 bs2 : List (BitVec 8)}
    {P : SepProp} {Q : α → List RWRegion → SepProp}
    (hcall : ∀ dq1 dq2 b1 b2,
      callees.hasCall sym (abiCallSpec 3 1 (memcmpAbiSpec stackNeed dq1 dq2 b1 b2)))
    (h1 : readSliceState (sepRegionsToMem ro) rw p1 n.toNat = some bs1)
    (h2 : readSliceState (sepRegionsToMem ro) rw p2 n.toNat = some bs2)
    (hk : ∀ r0 : BitVec 64, (r0.truncate 32 = 0#32 ↔ bs1 = bs2) →
      MProgOk callees ro tailPost (k r0) rw P Q) :
    MProgOk callees ro tailPost ((cmpRegionM sym p1 p2 n).bind k) rw P Q := by
  simp only [cmpRegionM, doCall1, MProg.call_bind]
  exact MProgOk.call_memcmp hcall h1 h2 (fun r0 hiff => by simpa using hk r0 hiff)

/-! ## Indexed Multi-Region `MProgOk` Rules (`memcpy`, `memcmp`, & Read-Only Slice Borrow) -/

private theorem regionsOwn_append (r1 r2 : List SepRegion) :
    regionsOwn (r1 ++ r2) = (regionsOwn r1 ∗ regionsOwn r2) := by
  induction r1 with
  | nil => simp [regionsOwn]
  | cons hd rest ih =>
      rcases hd with ⟨a, dq, bs⟩
      simp only [List.cons_append, regionsOwn, ih]
      sep_perm

private theorem regionsOwn_split_elem (ro : List SepRegion) {i : Nat} (hi : i < ro.length) :
    regionsOwn ro =
      (regionsOwn (ro.take i) ∗ ptsTo ro[i].1 ro[i].2.1 ro[i].2.2 ∗ regionsOwn (ro.drop (i + 1))) := by
  have hsplit : ro = ro.take i ++ [ro[i]] ++ ro.drop (i + 1) := by
    have := List.take_append_drop i ro
    have hdrop : ro.drop i = ro[i] :: ro.drop (i + 1) := List.drop_eq_getElem_cons hi
    rw [hdrop] at this
    rw [List.append_assoc]; exact this.symm
  conv => lhs; rw [hsplit]
  rw [regionsOwn_append, regionsOwn_append]
  simp only [regionsOwn, sepConj_emp]
  sep_perm

private theorem ptsTo_focus_slice_va {base addr : BitVec 64} {dq : Dfrac}
    {fullBs : List (BitVec 8)} {len : Nat}
    (hbnd : (addr - base).toNat + len ≤ fullBs.length) :
    ∃ (dq' : Dfrac) (R : SepProp),
      ((fullBs.drop (addr - base).toNat).take len).length = len ∧
      (ptsTo base dq fullBs ⊢ ptsTo addr dq' ((fullBs.drop (addr - base).toNat).take len) ∗ R) ∧
      (ptsTo addr dq' ((fullBs.drop (addr - base).toNat).take len) ∗ R ⊢ ptsTo base dq fullBs) ∧
      (ptsTo base dq fullBs ⊢ ⌜addr.toNat + len ≤ 2 ^ 64⌝) := by
  have hr : readSliceRO (sepRegionsToMem [(base, dq, fullBs)]) addr len =
      some ((fullBs.drop (addr - base).toNat).take len) := by
    simp only [sepRegionsToMem, List.map_cons, List.map_nil, readSliceRO, hbnd, decide_true,
      ↓reduceIte]
  rcases readSliceRO_sound hr with ⟨dq', R, hlen, h1, h2, hva⟩
  dsimp only [regionsOwn] at h1 h2 hva
  rw [sepConj_emp] at h1 h2 hva
  exact ⟨dq', R, hlen, h1, h2, hva⟩

private theorem rwBytesOwn_focus_single_write_va {base dst : BitVec 64}
    {obs : List (Option (BitVec 8))} {patch : List (BitVec 8)}
    (hbnd : (dst - base).toNat + patch.length ≤ obs.length) :
    ∃ R : SepProp,
      (rwBytesOwn base obs ⊢ |==> (ptsToUninit dst patch.length ∗ R)) ∧
      (ptsTo dst .full patch ∗ R ⊢
        rwBytesOwn base (writeOptSlice obs (dst - base).toNat (patch.map some))) ∧
      (rwBytesOwn base obs ⊢ ⌜dst.toNat + patch.length ≤ 2 ^ 64⌝) := by
  have hw : writeRWRegions [(base, obs)] dst patch =
      some [(base, writeOptSlice obs (dst - base).toNat (patch.map some))] := by
    dsimp only [writeRWRegions]
    have hdec : decide ((dst - base).toNat + patch.length ≤ obs.length) = true := by simpa using hbnd
    simp only [hdec, ↓reduceIte]
  rcases writeRWRegions_sound hw with ⟨R, h1, h2⟩
  have hva := writeRWRegions_va_bound hw
  simp only [rwRegionsOwn, sepConj_emp] at h1 h2 hva
  exact ⟨R, h1, h2, hva⟩

private theorem rwBytesOwn_focus_single_read_va {base src : BitVec 64}
    {obs : List (Option (BitVec 8))} {len : Nat} {bs : List (BitVec 8)}
    (hbnd : (src - base).toNat + len ≤ obs.length)
    (hopt : readOptBytes (readOptSlice obs (src - base).toNat len) = some bs) :
    ∃ R : SepProp,
      bs.length = len ∧
      (rwBytesOwn base obs ⊢ ptsTo src .full bs ∗ R) ∧
      (ptsTo src .full bs ∗ R ⊢ rwBytesOwn base obs) ∧
      (rwBytesOwn base obs ⊢ ⌜src.toNat + len ≤ 2 ^ 64⌝) := by
  have hr : readSliceRW [(base, obs)] src len = .hit bs := by
    dsimp only [readSliceRW]
    have hdec : decide ((src - base).toNat + len ≤ obs.length) = true := by simpa using hbnd
    simp only [hdec, ↓reduceIte, hopt]
  rcases readSliceRW_sound hr with ⟨R, hlen, h1, h2, hva⟩
  simp only [rwRegionsOwn, sepConj_emp] at h1 h2 hva
  exact ⟨R, hlen, h1, h2, hva⟩

private theorem rwRegionsOwn_set_eq (rw : List RWRegion) {i : Nat} (hi : i < rw.length)
    (reg : RWRegion) :
    rwRegionsOwn (rw.set i reg) =
      (rwRegionsOwn (rw.take i) ∗ rwBytesOwn reg.1 reg.2 ∗ rwRegionsOwn (rw.drop (i + 1))) := by
  have hlen : i < (rw.set i reg).length := by simp [hi]
  rw [rwRegionsOwn_split_elem (rw.set i reg) hlen]
  have htake : (rw.set i reg).take i = rw.take i := by
    apply List.ext_getElem
    · simp
    · intro k hk1 _
      simp only [List.getElem_take, List.getElem_set]
      have hne : i ≠ k := by simp at hk1; omega
      simp [hne]
  have hdrop : (rw.set i reg).drop (i + 1) = rw.drop (i + 1) := by
    apply List.ext_getElem
    · simp
    · intro k _ _
      simp only [List.getElem_drop, List.getElem_set]
      have hne : i ≠ i + 1 + k := by omega
      simp [hne]
  rw [htake, hdrop, List.getElem_set_self hlen]

/-- Indexed `ro → rw` `memcpy` rule: copies `n.toNat` bytes from `ro[si]` at `src` into `rw[di]`
    at `dst` with zero disjointness or `SepProp` framing obligations. -/
theorem MProgOk.call_memcpy_ro_rw {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {α : Type}
    {sym : SymId} {stackNeed : Nat} {dst src n : BitVec 64}
    {k : List Val → MProg α} {rw : List RWRegion}
    {si di : Nat} (hsi : si < ro.length) (hdi : di < rw.length)
    {P : SepProp} {Q : α → List RWRegion → SepProp}
    (hcall : ∀ dq bs, callees.hasCall sym (abiCallSpec 3 1 (memcpyUninitAbiSpec stackNeed dq bs)))
    (hsBnd : (src - ro[si].1).toNat + n.toNat ≤ ro[si].2.2.length)
    (hdBnd : (dst - rw[di].1).toNat + n.toNat ≤ rw[di].2.length)
    (hk : MProgOk callees ro tailPost (k [.i64 dst])
      (rw.set di (rw[di].1, writeOptSlice rw[di].2 (dst - rw[di].1).toNat
        (((ro[si].2.2.drop (src - ro[si].1).toNat).take n.toNat).map some)))
      P Q) :
    MProgOk callees ro tailPost (.call sym [.i64 dst, .i64 src, .i64 n] 1 k) rw P Q := by
  let srcBs := (ro[si].2.2.drop (src - ro[si].1).toNat).take n.toNat
  rcases ptsTo_focus_slice_va hsBnd with ⟨dq', Rro, hlen, hro1, hro2, hvaSrc⟩
  rcases rwBytesOwn_focus_single_write_va (base := rw[di].1) (dst := dst) (obs := rw[di].2)
    (patch := srcBs) (by rw [hlen]; exact hdBnd) with ⟨Rrw, hrw1, hrw2, hvaDst⟩
  rw [hlen] at hrw1 hvaDst
  refine .call (hcall dq' srcBs)
    (R := Rrw ∗ Rro ∗ rwRegionsOwn (rw.take di) ∗ rwRegionsOwn (rw.drop (di + 1)) ∗
      regionsOwn (ro.take si) ∗ regionsOwn (ro.drop (si + 1)) ∗ P)
    (rwOf := fun _ =>
      rw.set di (rw[di].1, writeOptSlice rw[di].2 (dst - rw[di].1).toNat (srcBs.map some)))
    (pOf := fun rv => ⌜rv = [.i64 dst]⌝ ∗ P) ?_ ?_ ?_
  · simp only [abiCallSpec, abiCallPre_3, memcpyUninitAbiSpec]
    rw [rwRegionsOwn_split_elem rw hdi, regionsOwn_split_elem ro hsi]
    calc (rwRegionsOwn (rw.take di) ∗ rwBytesOwn rw[di].1 rw[di].2 ∗ rwRegionsOwn (rw.drop (di + 1))) ∗
          (regionsOwn (ro.take si) ∗ ptsTo ro[si].1 ro[si].2.1 ro[si].2.2 ∗
            regionsOwn (ro.drop (si + 1))) ∗ P
      _ ⊢ (rwBytesOwn rw[di].1 rw[di].2 ∗ ptsTo ro[si].1 ro[si].2.1 ro[si].2.2) ∗
          (rwRegionsOwn (rw.take di) ∗ rwRegionsOwn (rw.drop (di + 1)) ∗
           regionsOwn (ro.take si) ∗ regionsOwn (ro.drop (si + 1)) ∗ P) := by sep_perm
      _ ⊢ ((⌜dst.toNat + n.toNat ≤ 2 ^ 64⌝ ∗ rwBytesOwn rw[di].1 rw[di].2) ∗
           (⌜src.toNat + n.toNat ≤ 2 ^ 64⌝ ∗ ptsTo ro[si].1 ro[si].2.1 ro[si].2.2)) ∗
          (rwRegionsOwn (rw.take di) ∗ rwRegionsOwn (rw.drop (di + 1)) ∗
           regionsOwn (ro.take si) ∗ regionsOwn (ro.drop (si + 1)) ∗ P) :=
          sepConj_mono (sepConj_mono (entails_self_pure hvaDst) (entails_self_pure hvaSrc)) Entails.rfl
      _ ⊢ ⌜dst.toNat + n.toNat ≤ 2 ^ 64⌝ ∗ ⌜src.toNat + n.toNat ≤ 2 ^ 64⌝ ∗
          (rwBytesOwn rw[di].1 rw[di].2 ∗ ptsTo ro[si].1 ro[si].2.1 ro[si].2.2 ∗
           rwRegionsOwn (rw.take di) ∗ rwRegionsOwn (rw.drop (di + 1)) ∗
           regionsOwn (ro.take si) ∗ regionsOwn (ro.drop (si + 1)) ∗ P) := by sep_perm
      _ ⊢ |==> _ := by
          refine pure_sepConj_elim_left fun hdva => pure_sepConj_elim_left fun hsva => ?_
          have hpure : srcBs.length = n.toNat ∧ dst.toNat + n.toNat ≤ 2 ^ 64 ∧
              src.toNat + n.toNat ≤ 2 ^ 64 := ⟨hlen, hdva, hsva⟩
          calc rwBytesOwn rw[di].1 rw[di].2 ∗ ptsTo ro[si].1 ro[si].2.1 ro[si].2.2 ∗
                rwRegionsOwn (rw.take di) ∗ rwRegionsOwn (rw.drop (di + 1)) ∗
                regionsOwn (ro.take si) ∗ regionsOwn (ro.drop (si + 1)) ∗ P
            _ ⊢ (|==> (ptsToUninit dst n.toNat ∗ Rrw)) ∗ (ptsTo src dq' srcBs ∗ Rro) ∗
                (rwRegionsOwn (rw.take di) ∗ rwRegionsOwn (rw.drop (di + 1)) ∗
                 regionsOwn (ro.take si) ∗ regionsOwn (ro.drop (si + 1)) ∗ P) :=
                sepConj_mono hrw1 (sepConj_mono hro1 Entails.rfl)
            _ ⊢ |==> ((ptsToUninit dst n.toNat ∗ Rrw) ∗ (ptsTo src dq' srcBs ∗ Rro) ∗
                (rwRegionsOwn (rw.take di) ∗ rwRegionsOwn (rw.drop (di + 1)) ∗
                 regionsOwn (ro.take si) ∗ regionsOwn (ro.drop (si + 1)) ∗ P)) := bupd_frame_r _ _
            _ ⊢ |==> _ := bupd_mono ((pure_sepConj_intro_left hpure Entails.rfl).trans (by sep_perm))
  · intro rv hrlen hall
    rcases rv with _ | ⟨v0, _ | _⟩ <;> simp at hrlen
    rcases hall v0 (by simp) with ⟨r0, rfl⟩
    simp only [abiCallSpec, abiCallPost, regsOfArgs, memcpyUninitAbiSpec]
    refine Entails.trans ?_ (bupd_intro _)
    rw [rwRegionsOwn_set_eq rw hdi, regionsOwn_split_elem ro hsi]
    calc (ptsTo dst .full srcBs ∗ ptsTo src dq' srcBs ∗ ⌜r0 = dst⌝) ∗
          (Rrw ∗ Rro ∗ rwRegionsOwn (rw.take di) ∗ rwRegionsOwn (rw.drop (di + 1)) ∗
           regionsOwn (ro.take si) ∗ regionsOwn (ro.drop (si + 1)) ∗ P)
      _ ⊢ ⌜r0 = dst⌝ ∗ ((ptsTo dst .full srcBs ∗ Rrw) ∗ (ptsTo src dq' srcBs ∗ Rro) ∗
          rwRegionsOwn (rw.take di) ∗ rwRegionsOwn (rw.drop (di + 1)) ∗
          regionsOwn (ro.take si) ∗ regionsOwn (ro.drop (si + 1)) ∗ P) := by sep_perm
      _ ⊢ _ := by
          refine pure_sepConj_elim_left fun hr0 => ?_
          subst hr0
          refine (sepConj_mono hrw2 (sepConj_mono hro2 Entails.rfl)).trans ?_
          exact (pure_sepConj_intro_left (φ := [Val.i64 r0] = [Val.i64 r0]) rfl Entails.rfl).trans
            (by sep_perm)
  · intro rv _ _
    exact .pure_left fun heq => by subst heq; exact hk

/-- Indexed distinct `rw[si] → rw[di]` `memcpy` rule (`si < di`, e.g. stack alloca `0` → caller
    output buffer `1`) with zero disjointness or `SepProp` framing obligations. -/
theorem MProgOk.call_memcpy_rw_rw_lt {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {α : Type}
    {sym : SymId} {stackNeed : Nat} {dst src n : BitVec 64}
    {k : List Val → MProg α} {rw : List RWRegion} {srcBs : List (BitVec 8)}
    {si di : Nat} (hsi : si < rw.length) (hdi : di < rw.length) (hlt : si < di)
    {P : SepProp} {Q : α → List RWRegion → SepProp}
    (hcall : ∀ dq bs, callees.hasCall sym (abiCallSpec 3 1 (memcpyUninitAbiSpec stackNeed dq bs)))
    (hsBnd : (src - rw[si].1).toNat + n.toNat ≤ rw[si].2.length)
    (hsOpt : readOptBytes (readOptSlice rw[si].2 (src - rw[si].1).toNat n.toNat) = some srcBs)
    (hdBnd : (dst - rw[di].1).toNat + n.toNat ≤ rw[di].2.length)
    (hk : MProgOk callees ro tailPost (k [.i64 dst])
      (rw.set di (rw[di].1, writeOptSlice rw[di].2 (dst - rw[di].1).toNat (srcBs.map some)))
      P Q) :
    MProgOk callees ro tailPost (.call sym [.i64 dst, .i64 src, .i64 n] 1 k) rw P Q := by
  rcases rwBytesOwn_focus_single_read_va hsBnd hsOpt with ⟨Rs, hlen, hs1, hs2, hvaSrc⟩
  rcases rwBytesOwn_focus_single_write_va (base := rw[di].1) (dst := dst) (obs := rw[di].2)
    (patch := srcBs) (by rw [hlen]; exact hdBnd) with ⟨Rd, hd1, hd2, hvaDst⟩
  rw [hlen] at hd1 hvaDst
  let Mid := rwRegionsOwn (rw.take si) ∗ rwRegionsOwn ((rw.drop (si + 1)).take (di - si - 1)) ∗
    rwRegionsOwn (rw.drop (di + 1)) ∗ regionsOwn ro ∗ P
  refine .call (hcall .full srcBs) (R := Rd ∗ Rs ∗ Mid)
    (rwOf := fun _ =>
      rw.set di (rw[di].1, writeOptSlice rw[di].2 (dst - rw[di].1).toNat (srcBs.map some)))
    (pOf := fun rv => ⌜rv = [.i64 dst]⌝ ∗ P) ?_ ?_ ?_
  · simp only [abiCallSpec, abiCallPre_3, memcpyUninitAbiSpec]
    rw [rwRegionsOwn_split_two rw hsi hdi hlt]
    calc (rwRegionsOwn (rw.take si) ∗ rwBytesOwn rw[si].1 rw[si].2 ∗
          rwRegionsOwn ((rw.drop (si + 1)).take (di - si - 1)) ∗
          rwBytesOwn rw[di].1 rw[di].2 ∗ rwRegionsOwn (rw.drop (di + 1))) ∗ regionsOwn ro ∗ P
      _ ⊢ (rwBytesOwn rw[di].1 rw[di].2 ∗ rwBytesOwn rw[si].1 rw[si].2) ∗ Mid := by
          dsimp only [Mid]; sep_perm
      _ ⊢ ((⌜dst.toNat + n.toNat ≤ 2 ^ 64⌝ ∗ rwBytesOwn rw[di].1 rw[di].2) ∗
           (⌜src.toNat + n.toNat ≤ 2 ^ 64⌝ ∗ rwBytesOwn rw[si].1 rw[si].2)) ∗ Mid :=
          sepConj_mono (sepConj_mono (entails_self_pure hvaDst) (entails_self_pure hvaSrc)) Entails.rfl
      _ ⊢ ⌜dst.toNat + n.toNat ≤ 2 ^ 64⌝ ∗ ⌜src.toNat + n.toNat ≤ 2 ^ 64⌝ ∗
          (rwBytesOwn rw[di].1 rw[di].2 ∗ rwBytesOwn rw[si].1 rw[si].2 ∗ Mid) := by sep_perm
      _ ⊢ |==> _ := by
          refine pure_sepConj_elim_left fun hdva => pure_sepConj_elim_left fun hsva => ?_
          have hpure : srcBs.length = n.toNat ∧ dst.toNat + n.toNat ≤ 2 ^ 64 ∧
              src.toNat + n.toNat ≤ 2 ^ 64 := ⟨hlen, hdva, hsva⟩
          calc rwBytesOwn rw[di].1 rw[di].2 ∗ rwBytesOwn rw[si].1 rw[si].2 ∗ Mid
            _ ⊢ (|==> (ptsToUninit dst n.toNat ∗ Rd)) ∗ (ptsTo src .full srcBs ∗ Rs) ∗ Mid :=
                sepConj_mono hd1 (sepConj_mono hs1 Entails.rfl)
            _ ⊢ |==> ((ptsToUninit dst n.toNat ∗ Rd) ∗ (ptsTo src .full srcBs ∗ Rs) ∗ Mid) :=
                bupd_frame_r _ _
            _ ⊢ |==> _ := bupd_mono ((pure_sepConj_intro_left hpure Entails.rfl).trans (by sep_perm))
  · intro rv hrlen hall
    rcases rv with _ | ⟨v0, _ | _⟩ <;> simp at hrlen
    rcases hall v0 (by simp) with ⟨r0, rfl⟩
    simp only [abiCallSpec, abiCallPost, regsOfArgs, memcpyUninitAbiSpec]
    refine Entails.trans ?_ (bupd_intro _)
    rw [rwRegionsOwn_set_eq rw hdi]
    have hsiTake : si < (rw.take di).length := by rw [List.length_take]; omega
    have hgetTake : (rw.take di)[si] = rw[si] := List.getElem_take
    have htakeTake : (rw.take di).take si = rw.take si := by
      rw [List.take_take, Nat.min_eq_left (by omega)]
    have hdropTake : (rw.take di).drop (si + 1) = (rw.drop (si + 1)).take (di - si - 1) := by
      rw [List.drop_take, Nat.sub_add_eq]
    rw [rwRegionsOwn_split_elem (rw.take di) hsiTake, hgetTake, htakeTake, hdropTake]
    calc (ptsTo dst .full srcBs ∗ ptsTo src .full srcBs ∗ ⌜r0 = dst⌝) ∗ Rd ∗ Rs ∗ Mid
      _ ⊢ ⌜r0 = dst⌝ ∗ ((ptsTo dst .full srcBs ∗ Rd) ∗ (ptsTo src .full srcBs ∗ Rs) ∗ Mid) := by
          sep_perm
      _ ⊢ _ := by
          refine pure_sepConj_elim_left fun hr0 => ?_
          subst hr0
          refine (sepConj_mono hd2 (sepConj_mono hs2 Entails.rfl)).trans ?_
          exact (pure_sepConj_intro_left (φ := [Val.i64 r0] = [Val.i64 r0]) rfl Entails.rfl).trans
            (by dsimp only [Mid]; sep_perm)
  · intro rv _ _
    exact .pure_left fun heq => by subst heq; exact hk

/-- Indexed `rw[i]` vs `ro[j]` `memcmp`/`bcmp` rule with zero disjointness or `SepProp` framing
    obligations. -/
theorem MProgOk.call_memcmp_rw_ro {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {α : Type}
    {sym : SymId} {stackNeed : Nat} {p1 p2 n : BitVec 64}
    {k : List Val → MProg α} {rw : List RWRegion} {bs1 : List (BitVec 8)}
    {i j : Nat} (hi : i < rw.length) (hj : j < ro.length)
    {P : SepProp} {Q : α → List RWRegion → SepProp}
    (hcall : ∀ dq1 dq2 b1 b2,
      callees.hasCall sym (abiCallSpec 3 1 (memcmpAbiSpec stackNeed dq1 dq2 b1 b2)))
    (h1Bnd : (p1 - rw[i].1).toNat + n.toNat ≤ rw[i].2.length)
    (h1Opt : readOptBytes (readOptSlice rw[i].2 (p1 - rw[i].1).toNat n.toNat) = some bs1)
    (h2Bnd : (p2 - ro[j].1).toNat + n.toNat ≤ ro[j].2.2.length)
    (hk : ∀ r0 : BitVec 64,
      (r0.truncate 32 = 0#32 ↔ bs1 = (ro[j].2.2.drop (p2 - ro[j].1).toNat).take n.toNat) →
      MProgOk callees ro tailPost (k [.i64 r0]) rw P Q) :
    MProgOk callees ro tailPost (.call sym [.i64 p1, .i64 p2, .i64 n] 1 k) rw P Q := by
  let bs2 := (ro[j].2.2.drop (p2 - ro[j].1).toNat).take n.toNat
  rcases rwBytesOwn_focus_single_read_va h1Bnd h1Opt with ⟨R1, hlen1, ha1, hb1, hva1⟩
  rcases ptsTo_focus_slice_va h2Bnd with ⟨dq2, R2, hlen2, ha2, hb2, hva2⟩
  have hlen2' : bs2.length = n.toNat := hlen2
  refine .call (hcall .full dq2 bs1 bs2)
    (R := R1 ∗ R2 ∗ rwRegionsOwn (rw.take i) ∗ rwRegionsOwn (rw.drop (i + 1)) ∗
      regionsOwn (ro.take j) ∗ regionsOwn (ro.drop (j + 1)) ∗ P)
    (rwOf := fun _ => rw)
    (pOf := fun rv =>
      (∃ₛ r0 : BitVec 64, ⌜rv = [.i64 r0] ∧ (r0.truncate 32 = 0#32 ↔ bs1 = bs2)⌝) ∗ P)
    ?_ ?_ ?_
  · simp only [abiCallSpec, abiCallPre_3, memcmpAbiSpec]
    rw [rwRegionsOwn_split_elem rw hi, regionsOwn_split_elem ro hj]
    calc (rwRegionsOwn (rw.take i) ∗ rwBytesOwn rw[i].1 rw[i].2 ∗ rwRegionsOwn (rw.drop (i + 1))) ∗
          (regionsOwn (ro.take j) ∗ ptsTo ro[j].1 ro[j].2.1 ro[j].2.2 ∗
            regionsOwn (ro.drop (j + 1))) ∗ P
      _ ⊢ (rwBytesOwn rw[i].1 rw[i].2 ∗ ptsTo ro[j].1 ro[j].2.1 ro[j].2.2) ∗
          (rwRegionsOwn (rw.take i) ∗ rwRegionsOwn (rw.drop (i + 1)) ∗
           regionsOwn (ro.take j) ∗ regionsOwn (ro.drop (j + 1)) ∗ P) := by sep_perm
      _ ⊢ ((⌜p1.toNat + n.toNat ≤ 2 ^ 64⌝ ∗ rwBytesOwn rw[i].1 rw[i].2) ∗
           (⌜p2.toNat + n.toNat ≤ 2 ^ 64⌝ ∗ ptsTo ro[j].1 ro[j].2.1 ro[j].2.2)) ∗
          (rwRegionsOwn (rw.take i) ∗ rwRegionsOwn (rw.drop (i + 1)) ∗
           regionsOwn (ro.take j) ∗ regionsOwn (ro.drop (j + 1)) ∗ P) :=
          sepConj_mono (sepConj_mono (entails_self_pure hva1) (entails_self_pure hva2)) Entails.rfl
      _ ⊢ ⌜p1.toNat + n.toNat ≤ 2 ^ 64⌝ ∗ ⌜p2.toNat + n.toNat ≤ 2 ^ 64⌝ ∗
          (rwBytesOwn rw[i].1 rw[i].2 ∗ ptsTo ro[j].1 ro[j].2.1 ro[j].2.2 ∗
           rwRegionsOwn (rw.take i) ∗ rwRegionsOwn (rw.drop (i + 1)) ∗
           regionsOwn (ro.take j) ∗ regionsOwn (ro.drop (j + 1)) ∗ P) := by sep_perm
      _ ⊢ |==> _ := by
          refine pure_sepConj_elim_left fun hp1 => pure_sepConj_elim_left fun hp2 => ?_
          have hpure : bs1.length = bs2.length ∧ n = BitVec.ofNat 64 bs1.length ∧
              p1.toNat + bs1.length ≤ 2 ^ 64 ∧ p2.toNat + bs2.length ≤ 2 ^ 64 := by
            refine ⟨by omega, ?_, by omega, by omega⟩
            rw [hlen1]; simp
          refine Entails.trans ?_ (bupd_intro _)
          calc rwBytesOwn rw[i].1 rw[i].2 ∗ ptsTo ro[j].1 ro[j].2.1 ro[j].2.2 ∗
                rwRegionsOwn (rw.take i) ∗ rwRegionsOwn (rw.drop (i + 1)) ∗
                regionsOwn (ro.take j) ∗ regionsOwn (ro.drop (j + 1)) ∗ P
            _ ⊢ (ptsTo p1 .full bs1 ∗ R1) ∗ (ptsTo p2 dq2 bs2 ∗ R2) ∗
                (rwRegionsOwn (rw.take i) ∗ rwRegionsOwn (rw.drop (i + 1)) ∗
                 regionsOwn (ro.take j) ∗ regionsOwn (ro.drop (j + 1)) ∗ P) :=
                sepConj_mono ha1 (sepConj_mono ha2 Entails.rfl)
            _ ⊢ _ := (pure_sepConj_intro_left hpure Entails.rfl).trans (by sep_perm)
  · intro rv hrlen hall
    rcases rv with _ | ⟨v0, _ | _⟩ <;> simp at hrlen
    rcases hall v0 (by simp) with ⟨r0, rfl⟩
    simp only [abiCallSpec, abiCallPost, regsOfArgs, memcmpAbiSpec]
    refine Entails.trans ?_ (bupd_intro _)
    rw [rwRegionsOwn_split_elem rw hi, regionsOwn_split_elem ro hj]
    calc (⌜r0.truncate 32 = 0#32 ↔ bs1 = bs2⌝ ∗ ptsTo p1 .full bs1 ∗ ptsTo p2 dq2 bs2) ∗
          (R1 ∗ R2 ∗ rwRegionsOwn (rw.take i) ∗ rwRegionsOwn (rw.drop (i + 1)) ∗
           regionsOwn (ro.take j) ∗ regionsOwn (ro.drop (j + 1)) ∗ P)
      _ ⊢ ⌜r0.truncate 32 = 0#32 ↔ bs1 = bs2⌝ ∗
          ((ptsTo p1 .full bs1 ∗ R1) ∗ (ptsTo p2 dq2 bs2 ∗ R2) ∗
           rwRegionsOwn (rw.take i) ∗ rwRegionsOwn (rw.drop (i + 1)) ∗
           regionsOwn (ro.take j) ∗ regionsOwn (ro.drop (j + 1)) ∗ P) := by sep_perm
      _ ⊢ _ := by
          refine pure_sepConj_elim_left fun hiff => ?_
          refine (sepConj_mono hb1 (sepConj_mono hb2 Entails.rfl)).trans ?_
          have hp : [Val.i64 r0] = [Val.i64 r0] ∧ (r0.truncate 32 = 0#32 ↔ bs1 = bs2) :=
            ⟨rfl, hiff⟩
          have hex : (emp : SepProp) ⊢
              ∃ₛ r : BitVec 64,
                ⌜[Val.i64 r0] = [Val.i64 r] ∧ (r.truncate 32 = 0#32 ↔ bs1 = bs2)⌝ :=
            (pure_intro hp).trans
              (sepExists_intro (fun r : BitVec 64 =>
                (⌜[Val.i64 r0] = [Val.i64 r] ∧ (r.truncate 32 = 0#32 ↔ bs1 = bs2)⌝ : SepProp)) r0)
          calc rwBytesOwn rw[i].1 rw[i].2 ∗ ptsTo ro[j].1 ro[j].2.1 ro[j].2.2 ∗
                rwRegionsOwn (rw.take i) ∗ rwRegionsOwn (rw.drop (i + 1)) ∗
                regionsOwn (ro.take j) ∗ regionsOwn (ro.drop (j + 1)) ∗ P
            _ ⊢ emp ∗ (rwBytesOwn rw[i].1 rw[i].2 ∗ ptsTo ro[j].1 ro[j].2.1 ro[j].2.2 ∗
                rwRegionsOwn (rw.take i) ∗ rwRegionsOwn (rw.drop (i + 1)) ∗
                regionsOwn (ro.take j) ∗ regionsOwn (ro.drop (j + 1)) ∗ P) := by sep_perm
            _ ⊢ (∃ₛ r : BitVec 64,
                  ⌜[Val.i64 r0] = [Val.i64 r] ∧ (r.truncate 32 = 0#32 ↔ bs1 = bs2)⌝) ∗
                (rwBytesOwn rw[i].1 rw[i].2 ∗ ptsTo ro[j].1 ro[j].2.1 ro[j].2.2 ∗
                 rwRegionsOwn (rw.take i) ∗ rwRegionsOwn (rw.drop (i + 1)) ∗
                 regionsOwn (ro.take j) ∗ regionsOwn (ro.drop (j + 1)) ∗ P) :=
                sepConj_mono hex Entails.rfl
            _ ⊢ _ := by sep_perm
  · intro rv _ _
    rw [sepExists_sepConj_left]
    refine .exists_left fun r0 => .pure_left fun ⟨heq, hiff⟩ => ?_
    subst heq
    exact hk r0 hiff

/-- Indexed read-only slice-borrow call rule (`&[u8]` borrow from `rw[i]`): discharges a callee
    that reads `ptsTo addr .full bs` from `rw[i]` and preserves it unchanged, returning `PostVal rv`,
    with zero manual `SepProp` splitting/rejoining at the call site. -/
theorem MProgOk.call_rw_slice_borrow {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {α : Type}
    {sym : SymId} {args : List Val} {rc : Nat} {k : List Val → MProg α}
    {rw : List RWRegion} {i : Nat} (hi : i < rw.length)
    {addr : BitVec 64} {len : Nat} {bs : List (BitVec 8)}
    {P : SepProp} {Q : α → List RWRegion → SepProp}
    {spec : IRCallSpec} {PostVal : List Val → Prop}
    (hcall : callees.hasCall sym spec)
    (hbnd : (addr - rw[i].1).toNat + len ≤ rw[i].2.length)
    (hopt : readOptBytes (readOptSlice rw[i].2 (addr - rw[i].1).toNat len) = some bs)
    (hpre : ptsTo addr .full bs ⊢ |==> spec.pre args)
    (hpost : ∀ rv : List Val, WellTypedRetVals rc rv →
      spec.post args rv ⊢ |==> (⌜PostVal rv⌝ ∗ ptsTo addr .full bs))
    (hk : ∀ rv : List Val, WellTypedRetVals rc rv → PostVal rv →
      MProgOk callees ro tailPost (k rv) rw P Q) :
    MProgOk callees ro tailPost (.call sym args rc k) rw P Q := by
  rcases rwBytesOwn_focus_single_read_va hbnd hopt with ⟨R1, _, ha1, hb1, _⟩
  refine .call hcall
    (R := R1 ∗ rwRegionsOwn (rw.take i) ∗ rwRegionsOwn (rw.drop (i + 1)) ∗ regionsOwn ro ∗ P)
    (rwOf := fun _ => rw)
    (pOf := fun rv => ⌜PostVal rv⌝ ∗ P) ?_ ?_ ?_
  · rw [rwRegionsOwn_split_elem rw hi]
    calc (rwRegionsOwn (rw.take i) ∗ rwBytesOwn rw[i].1 rw[i].2 ∗ rwRegionsOwn (rw.drop (i + 1))) ∗
          regionsOwn ro ∗ P
      _ ⊢ rwBytesOwn rw[i].1 rw[i].2 ∗
          (rwRegionsOwn (rw.take i) ∗ rwRegionsOwn (rw.drop (i + 1)) ∗ regionsOwn ro ∗ P) := by
          sep_perm
      _ ⊢ (ptsTo addr .full bs ∗ R1) ∗
          (rwRegionsOwn (rw.take i) ∗ rwRegionsOwn (rw.drop (i + 1)) ∗ regionsOwn ro ∗ P) :=
          sepConj_mono ha1 Entails.rfl
      _ ⊢ ptsTo addr .full bs ∗
          (R1 ∗ rwRegionsOwn (rw.take i) ∗ rwRegionsOwn (rw.drop (i + 1)) ∗ regionsOwn ro ∗ P) := by
          sep_perm
      _ ⊢ (|==> spec.pre args) ∗
          (R1 ∗ rwRegionsOwn (rw.take i) ∗ rwRegionsOwn (rw.drop (i + 1)) ∗ regionsOwn ro ∗ P) :=
          sepConj_mono hpre Entails.rfl
      _ ⊢ |==> _ := bupd_frame_r _ _
  · intro rv hrlen hall
    rw [rwRegionsOwn_split_elem rw hi]
    calc spec.post args rv ∗
          (R1 ∗ rwRegionsOwn (rw.take i) ∗ rwRegionsOwn (rw.drop (i + 1)) ∗ regionsOwn ro ∗ P)
      _ ⊢ (|==> (⌜PostVal rv⌝ ∗ ptsTo addr .full bs)) ∗
          (R1 ∗ rwRegionsOwn (rw.take i) ∗ rwRegionsOwn (rw.drop (i + 1)) ∗ regionsOwn ro ∗ P) :=
          sepConj_mono (hpost rv ⟨hrlen, hall⟩) Entails.rfl
      _ ⊢ |==> ((⌜PostVal rv⌝ ∗ ptsTo addr .full bs) ∗
          (R1 ∗ rwRegionsOwn (rw.take i) ∗ rwRegionsOwn (rw.drop (i + 1)) ∗ regionsOwn ro ∗ P)) :=
          bupd_frame_r _ _
      _ ⊢ |==> _ := bupd_mono (by
          calc (⌜PostVal rv⌝ ∗ ptsTo addr .full bs) ∗
                (R1 ∗ rwRegionsOwn (rw.take i) ∗ rwRegionsOwn (rw.drop (i + 1)) ∗
                  regionsOwn ro ∗ P)
            _ ⊢ (ptsTo addr .full bs ∗ R1) ∗
                (rwRegionsOwn (rw.take i) ∗ rwRegionsOwn (rw.drop (i + 1)) ∗ regionsOwn ro ∗
                  ⌜PostVal rv⌝ ∗ P) := by sep_perm
            _ ⊢ rwBytesOwn rw[i].1 rw[i].2 ∗
                (rwRegionsOwn (rw.take i) ∗ rwRegionsOwn (rw.drop (i + 1)) ∗ regionsOwn ro ∗
                  ⌜PostVal rv⌝ ∗ P) := sepConj_mono hb1 Entails.rfl
            _ ⊢ _ := by sep_perm)
  · intro rv hrlen hall
    exact .pure_left fun hpv => hk rv ⟨hrlen, hall⟩ hpv

end VDec.Transfer
