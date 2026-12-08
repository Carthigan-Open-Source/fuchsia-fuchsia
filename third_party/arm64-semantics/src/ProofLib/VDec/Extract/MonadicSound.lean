/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Extract.Monadic
public import ProofLib.VDec.Extract.StateSound
public meta import Lean
import ProofLib.Sep.Tactics

/-!
# Once-and-for-All Soundness of `VDec.Extract.Monadic` (`VDec.Extract.MonadicSound`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**: Defines the effect-polymorphic weakest-precondition judgment `MProgOk` over
  `MProg`, proves scoped stack-`alloca` conversion/reclamation lemmas between `allocasUninit`
  and `rwRegionsOwn`, proves compositional rules (`MProgOk.bind`, `MProgOk.conseq`,
  `MProgOk.frame`, `MProgOk.of_evalMProgPure`, `MProgOk.ret_reclaim`), and establishes
  once-and-for-all soundness of `evalMonadicOps` and `evalMonadicFuel` into `VDec.IR.wpOps` and
  `VDec.IR.IRReaches`.
-/

public section

set_option autoImplicit false

namespace VDec.Extract

open Arm64 Carbon VDec.IR

/-! ## Scoped Stack-`alloca` & `rwRegionsOwn` Structural Lemmas -/

/-- `rwRegionsOwn` distributes over list append. -/
theorem rwRegionsOwn_append (rw1 rw2 : List RWRegion) :
    rwRegionsOwn (rw1 ++ rw2) = (rwRegionsOwn rw1 ∗ rwRegionsOwn rw2) := by
  induction rw1 with
  | nil => simp [rwRegionsOwn]
  | cons hd rest ih =>
      rcases hd with ⟨base, obs⟩
      simp only [List.cons_append, rwRegionsOwn, ih, sepConj_assoc]

/-- Split `rwRegionsOwn rw` at prefix length `n`. -/
theorem rwRegionsOwn_split_take_drop (rw : List RWRegion) (n : Nat) :
    rwRegionsOwn rw = (rwRegionsOwn (rw.take n) ∗ rwRegionsOwn (rw.drop n)) := by
  rw [← rwRegionsOwn_append, List.take_append_drop]

/-- Convert entry `allocasUninit` ownership directly into `rwRegionsOwn (allocasToRWRegions ...)`. -/
theorem allocasUninit_to_rwRegionsOwn (ab : AllocaId → BitVec 64) :
    ∀ (allocas : List Nat) (idx : Nat),
      allocasUninit ab allocas idx ⊢ rwRegionsOwn (allocasToRWRegions ab allocas idx)
  | [], _ => Entails.rfl
  | sz :: rest, idx =>
      sepConj_mono (ptsToUninit_to_rwBytesOwn (ab idx) sz)
        (allocasUninit_to_rwRegionsOwn ab rest (idx + 1))

/-- Reclaim the leading `allocas.length` stack-alloca regions of `rw` back into `allocasUninit`
    via a frame-preserving basic update, preserving the remaining regions `rw.drop allocas.length`. -/
theorem AllocaRegionsMatchFrom_reclaim {ab : AllocaId → BitVec 64} :
    ∀ {allocas : List Nat} {idx : Nat} {rw : List RWRegion},
      AllocaRegionsMatchFrom ab allocas idx rw →
      rwRegionsOwn rw ⊢ |==> (allocasUninit ab allocas idx ∗ rwRegionsOwn (rw.drop allocas.length))
  | [], _, rw, _ => by
      simp only [allocasUninit, List.length_nil, List.drop_zero, emp_sepConj]
      exact bupd_intro (rwRegionsOwn rw)
  | _ :: _, _, [], h => False.elim h
  | sz :: rest, idx, (base, obs) :: rwRest, ⟨hbase, hlen, hrest⟩ => by
      subst hbase
      simp only [rwRegionsOwn, allocasUninit, List.length_cons, List.drop_succ_cons]
      have h1 : rwBytesOwn (ab idx) obs ⊢ |==> ptsToUninit (ab idx) sz := by
        simpa [hlen] using rwBytesOwn_to_ptsToUninit (ab idx) obs
      have h2 := AllocaRegionsMatchFrom_reclaim hrest
      exact Entails.trans (sepConj_mono h1 h2)
        (Entails.trans (bupd_sepConj _ _)
          (bupd_mono (by sep_perm)))

/-- Reclaim the leading `allocas.length` stack-alloca regions of `rw` at index `0`. -/
theorem AllocaRegionsMatch_reclaim {ab : AllocaId → BitVec 64} {allocas : List Nat}
    {rw : List RWRegion} (hm : AllocaRegionsMatch ab allocas rw) :
    rwRegionsOwn rw ⊢ |==> (allocasUninit ab allocas 0 ∗ rwRegionsOwn (rw.drop allocas.length)) :=
  AllocaRegionsMatchFrom_reclaim hm

/-- Exact-prefix variant: reclaim a prefix of `rwRegionsOwn` matching `allocas` into `allocasUninit`. -/
theorem rwRegionsOwn_to_allocasUninit {ab : AllocaId → BitVec 64} {allocas : List Nat}
    {idx : Nat} {rwPrefix : List RWRegion}
    (hlen : rwPrefix.length = allocas.length)
    (hm : AllocaRegionsMatchFrom ab allocas idx rwPrefix) :
    rwRegionsOwn rwPrefix ⊢ |==> allocasUninit ab allocas idx := by
  have h := AllocaRegionsMatchFrom_reclaim hm
  have hdrop : rwPrefix.drop allocas.length = [] := by
    rw [← hlen, List.drop_length]
  simpa [hdrop, rwRegionsOwn] using h

/-- Every positive-length caller RW region in `rw` is spatially disjoint from every
    positive-length stack alloca in `allocas` placed at `ab`. -/
@[expose] def CallerRWDisjointAlloca (rw : List RWRegion) (allocas : List Nat)
    (ab : AllocaId → BitVec 64) : Prop :=
  ∀ (r : RWRegion), r ∈ rw → 0 < r.2.length →
    ∀ (i sz : Nat), allocas[i]? = some sz → 0 < sz →
      (ab i).toNat + sz ≤ r.1.toNat ∨ r.1.toNat + r.2.length ≤ (ab i).toNat

private theorem rwBytesOwn_ptsToUninit_disjoint (a1 : BitVec 64) (obs : List (Option (BitVec 8)))
    (a2 : BitVec 64) (sz : Nat) :
    rwBytesOwn a1 obs ∗ ptsToUninit a2 sz ⊢
      ⌜0 < obs.length → 0 < sz →
        a2.toNat + sz ≤ a1.toNat ∨ a1.toNat + obs.length ≤ a2.toNat⌝ := by
  refine Entails.trans (sepConj_mono_left (ptsToUninit a2 sz) (rwBytesOwn_to_ptsToUninit a1 obs)) ?_
  refine Entails.trans (bupd_frame_r _ _) ?_
  refine Entails.trans (bupd_mono ptsToUninit_disjoint_uninit) ?_
  refine Entails.trans bupd_pure_elim_sep ?_
  exact pure_elim fun h => pure_intro fun h1 h2 => by omega

private theorem rwBytesOwn_allocasUninit_disjoint_from (base : BitVec 64)
    (obs : List (Option (BitVec 8))) (ab : AllocaId → BitVec 64) :
    ∀ (allocas : List Nat) (idx : Nat),
      rwBytesOwn base obs ∗ allocasUninit ab allocas idx ⊢
        ⌜0 < obs.length → ∀ (i sz : Nat), allocas[i]? = some sz → 0 < sz →
          (ab (idx + i)).toNat + sz ≤ base.toNat ∨ base.toNat + obs.length ≤ (ab (idx + i)).toNat⌝
  | [], _ => pure_intro fun _ _ _ hi => by simp at hi
  | sz0 :: rest, idx => by
      simp only [allocasUninit]
      have hhd : rwBytesOwn base obs ∗ ptsToUninit (ab idx) sz0 ∗ allocasUninit ab rest (idx + 1) ⊢
          ⌜0 < obs.length → 0 < sz0 →
            (ab idx).toNat + sz0 ≤ base.toNat ∨ base.toNat + obs.length ≤ (ab idx).toNat⌝ :=
        Entails.trans (by sep_perm)
          (Entails.trans (sepConj_elim_left _ _)
            (rwBytesOwn_ptsToUninit_disjoint base obs (ab idx) sz0))
      refine Entails.trans (assert_pure_left hhd) ?_
      refine pure_sepConj_elim_left fun h0 => ?_
      have htl : rwBytesOwn base obs ∗ ptsToUninit (ab idx) sz0 ∗ allocasUninit ab rest (idx + 1) ⊢
          ⌜0 < obs.length → ∀ (i sz : Nat), rest[i]? = some sz → 0 < sz →
            (ab (idx + 1 + i)).toNat + sz ≤ base.toNat ∨
              base.toNat + obs.length ≤ (ab (idx + 1 + i)).toNat⌝ :=
        Entails.trans (by sep_perm)
          (Entails.trans (sepConj_elim_left _ _)
            (rwBytesOwn_allocasUninit_disjoint_from base obs ab rest (idx + 1)))
      refine Entails.trans htl ?_
      refine pure_elim fun hrest => pure_intro fun hobs i sz hi hsz => ?_
      cases i with
      | zero =>
          simp only [List.getElem?_cons_zero, Option.some.injEq] at hi
          subst hi
          simpa only [Nat.add_zero] using h0 hobs hsz
      | succ j =>
          simp only [List.getElem?_cons_succ] at hi
          have hidx : idx + 1 + j = idx + (j + 1) := by omega
          simpa only [hidx] using hrest hobs j sz hi hsz

/-- Separating conjunction of caller RW regions and stack `allocasUninit` entails pairwise spatial
    disjointness (`CallerRWDisjointAlloca`). -/
theorem rwRegionsOwn_allocasUninit_disjoint :
    ∀ (rw : List RWRegion) (allocas : List Nat) (ab : AllocaId → BitVec 64),
      rwRegionsOwn rw ∗ allocasUninit ab allocas 0 ⊢
        ⌜CallerRWDisjointAlloca rw allocas ab⌝
  | [], _, _ => pure_intro fun _ hr => False.elim (List.not_mem_nil hr)
  | (base, obs) :: rest, allocas, ab => by
      simp only [rwRegionsOwn]
      have hhd : (rwBytesOwn base obs ∗ rwRegionsOwn rest) ∗ allocasUninit ab allocas 0 ⊢
          ⌜0 < obs.length → ∀ (i sz : Nat), allocas[i]? = some sz → 0 < sz →
            (ab i).toNat + sz ≤ base.toNat ∨ base.toNat + obs.length ≤ (ab i).toNat⌝ := by
        have hperm : (rwBytesOwn base obs ∗ rwRegionsOwn rest) ∗ allocasUninit ab allocas 0 ⊢
            (rwBytesOwn base obs ∗ allocasUninit ab allocas 0) ∗ rwRegionsOwn rest := by sep_perm
        refine Entails.trans hperm (Entails.trans (sepConj_elim_left _ _) ?_)
        simpa only [Nat.zero_add] using
          rwBytesOwn_allocasUninit_disjoint_from base obs ab allocas 0
      refine Entails.trans (assert_pure_left hhd) ?_
      refine pure_sepConj_elim_left fun h0 => ?_
      have htl : (rwBytesOwn base obs ∗ rwRegionsOwn rest) ∗ allocasUninit ab allocas 0 ⊢
          ⌜CallerRWDisjointAlloca rest allocas ab⌝ := by
        have hperm : (rwBytesOwn base obs ∗ rwRegionsOwn rest) ∗ allocasUninit ab allocas 0 ⊢
            (rwRegionsOwn rest ∗ allocasUninit ab allocas 0) ∗ rwBytesOwn base obs := by sep_perm
        exact Entails.trans hperm
          (Entails.trans (sepConj_elim_left _ _)
            (rwRegionsOwn_allocasUninit_disjoint rest allocas ab))
      refine Entails.trans htl ?_
      refine pure_elim fun hrest => pure_intro fun r hr hlen i sz hi hsz => ?_
      rcases List.mem_cons.mp hr with rfl | hmem
      · exact h0 hlen i sz hi hsz
      · exact hrest r hmem hlen i sz hi hsz

/-- Any `rw` whose leading prefix matches `allocas` at `ab` entails that all remaining caller RW
    regions (`rw.drop allocas.length`) are spatially disjoint from `allocas`. -/
theorem rwRegionsOwn_caller_disjoint_alloca {ab : AllocaId → BitVec 64}
    {allocas : List Nat} {rw : List RWRegion}
    (hmatch : AllocaRegionsMatch ab allocas rw) :
    rwRegionsOwn rw ⊢ ⌜CallerRWDisjointAlloca (rw.drop allocas.length) allocas ab⌝ :=
  Entails.trans (AllocaRegionsMatch_reclaim hmatch)
    (Entails.trans
      (bupd_mono (Entails.trans (by sep_perm)
        (rwRegionsOwn_allocasUninit_disjoint (rw.drop allocas.length) allocas ab)))
      bupd_pure_elim_sep)

/-- Every positive-length caller RO region in `ro` is spatially disjoint from every
    positive-length stack alloca in `allocas` placed at `ab`. -/
@[expose] def CallerRODisjointAlloca (ro : List ReadRegion) (allocas : List Nat)
    (ab : AllocaId → BitVec 64) : Prop :=
  ∀ (s : ReadRegion), s ∈ ro → 0 < s.2.length →
    ∀ (i sz : Nat), allocas[i]? = some sz → 0 < sz →
      (ab i).toNat + sz ≤ s.1.toNat ∨ s.1.toNat + s.2.length ≤ (ab i).toNat

private theorem ptsTo_ptsToUninit_disjoint (a1 : BitVec 64) (dq : Dfrac) (bs : List (BitVec 8))
    (a2 : BitVec 64) (sz : Nat) :
    ptsTo a1 dq bs ∗ ptsToUninit a2 sz ⊢
      ⌜0 < bs.length → 0 < sz →
        a2.toNat + sz ≤ a1.toNat ∨ a1.toNat + bs.length ≤ a2.toNat⌝ := by
  have h1 : ptsTo a1 dq bs ∗ ptsToUninit a2 sz ⊢
      rwBytesOwn a2 (List.replicate sz none) ∗ ptsTo a1 dq bs :=
    Entails.trans (sepConj_mono_right (ptsTo a1 dq bs) (ptsToUninit_to_rwBytesOwn a2 sz))
      (by sep_perm)
  refine Entails.trans h1 (Entails.trans (rwBytesOwn_disjoint_ptsTo a2 (List.replicate sz none) a1 dq bs) ?_)
  refine pure_elim fun h => pure_intro fun hbs hsz => ?_
  simp only [List.length_replicate] at h
  omega

private theorem ptsTo_allocasUninit_disjoint_from (base : BitVec 64) (dq : Dfrac)
    (bs : List (BitVec 8)) (ab : AllocaId → BitVec 64) :
    ∀ (allocas : List Nat) (idx : Nat),
      ptsTo base dq bs ∗ allocasUninit ab allocas idx ⊢
        ⌜0 < bs.length → ∀ (i sz : Nat), allocas[i]? = some sz → 0 < sz →
          (ab (idx + i)).toNat + sz ≤ base.toNat ∨ base.toNat + bs.length ≤ (ab (idx + i)).toNat⌝
  | [], _ => pure_intro fun _ _ _ hi => by simp at hi
  | sz0 :: rest, idx => by
      simp only [allocasUninit]
      have hhd : ptsTo base dq bs ∗ ptsToUninit (ab idx) sz0 ∗ allocasUninit ab rest (idx + 1) ⊢
          ⌜0 < bs.length → 0 < sz0 →
            (ab idx).toNat + sz0 ≤ base.toNat ∨ base.toNat + bs.length ≤ (ab idx).toNat⌝ :=
        Entails.trans (by sep_perm)
          (Entails.trans (sepConj_elim_left _ _)
            (ptsTo_ptsToUninit_disjoint base dq bs (ab idx) sz0))
      refine Entails.trans (assert_pure_left hhd) ?_
      refine pure_sepConj_elim_left fun h0 => ?_
      have htl : ptsTo base dq bs ∗ ptsToUninit (ab idx) sz0 ∗ allocasUninit ab rest (idx + 1) ⊢
          ⌜0 < bs.length → ∀ (i sz : Nat), rest[i]? = some sz → 0 < sz →
            (ab (idx + 1 + i)).toNat + sz ≤ base.toNat ∨
              base.toNat + bs.length ≤ (ab (idx + 1 + i)).toNat⌝ :=
        Entails.trans (by sep_perm)
          (Entails.trans (sepConj_elim_left _ _)
            (ptsTo_allocasUninit_disjoint_from base dq bs ab rest (idx + 1)))
      refine Entails.trans htl ?_
      refine pure_elim fun hrest => pure_intro fun hbs i sz hi hsz => ?_
      cases i with
      | zero =>
          simp only [List.getElem?_cons_zero, Option.some.injEq] at hi
          subst hi
          simpa only [Nat.add_zero] using h0 hbs hsz
      | succ j =>
          simp only [List.getElem?_cons_succ] at hi
          have hidx : idx + 1 + j = idx + (j + 1) := by omega
          simpa only [hidx] using hrest hbs j sz hi hsz

/-- Separating conjunction of caller RO regions and stack `allocasUninit` entails pairwise spatial
    disjointness (`CallerRODisjointAlloca`). -/
theorem regionsOwn_allocasUninit_disjoint :
    ∀ (ro : List SepRegion) (allocas : List Nat) (ab : AllocaId → BitVec 64),
      regionsOwn ro ∗ allocasUninit ab allocas 0 ⊢
        ⌜CallerRODisjointAlloca (sepRegionsToMem ro) allocas ab⌝
  | [], _, _ => pure_intro fun _ hs => False.elim (List.not_mem_nil hs)
  | (base, dq, bs) :: rest, allocas, ab => by
      simp only [regionsOwn, sepRegionsToMem, List.map_cons]
      have hhd : (ptsTo base dq bs ∗ regionsOwn rest) ∗ allocasUninit ab allocas 0 ⊢
          ⌜0 < bs.length → ∀ (i sz : Nat), allocas[i]? = some sz → 0 < sz →
            (ab i).toNat + sz ≤ base.toNat ∨ base.toNat + bs.length ≤ (ab i).toNat⌝ := by
        have hperm : (ptsTo base dq bs ∗ regionsOwn rest) ∗ allocasUninit ab allocas 0 ⊢
            (ptsTo base dq bs ∗ allocasUninit ab allocas 0) ∗ regionsOwn rest := by sep_perm
        refine Entails.trans hperm (Entails.trans (sepConj_elim_left _ _) ?_)
        simpa only [Nat.zero_add] using
          ptsTo_allocasUninit_disjoint_from base dq bs ab allocas 0
      refine Entails.trans (assert_pure_left hhd) ?_
      refine pure_sepConj_elim_left fun h0 => ?_
      have htl : (ptsTo base dq bs ∗ regionsOwn rest) ∗ allocasUninit ab allocas 0 ⊢
          ⌜CallerRODisjointAlloca (sepRegionsToMem rest) allocas ab⌝ := by
        have hperm : (ptsTo base dq bs ∗ regionsOwn rest) ∗ allocasUninit ab allocas 0 ⊢
            (regionsOwn rest ∗ allocasUninit ab allocas 0) ∗ ptsTo base dq bs := by sep_perm
        exact Entails.trans hperm
          (Entails.trans (sepConj_elim_left _ _)
            (regionsOwn_allocasUninit_disjoint rest allocas ab))
      refine Entails.trans htl ?_
      refine pure_elim fun hrest => pure_intro fun s hs hlen i sz hi hsz => ?_
      rcases List.mem_cons.mp hs with rfl | hmem
      · exact h0 hlen i sz hi hsz
      · exact hrest s hmem hlen i sz hi hsz

/-- Convert materialized byte buffers `bss` for stack allocas placed at `ab` starting at `idx`
    into initialized `RWRegion.init (ab (idx + i)) bs_i` entries. -/
@[expose] def allocasInitToRWRegions (ab : AllocaId → BitVec 64) :
    List (List (BitVec 8)) → Nat → List RWRegion
  | [], _ => []
  | bs :: rest, idx => RWRegion.init (ab idx) bs :: allocasInitToRWRegions ab rest (idx + 1)

/-- `bss` supplies one concrete byte buffer of exact length `sz` for each entry in `allocas`. -/
@[expose] def AllocasBytesMatch : List Nat → List (List (BitVec 8)) → Prop
  | [], [] => True
  | sz :: sRest, bs :: bRest => bs.length = sz ∧ AllocasBytesMatch sRest bRest
  | _, _ => False

@[simp] theorem allocasInitToRWRegions_length (ab : AllocaId → BitVec 64) :
    ∀ (bss : List (List (BitVec 8))) (idx : Nat),
      (allocasInitToRWRegions ab bss idx).length = bss.length
  | [], _ => rfl
  | _ :: rest, idx => congrArg Nat.succ (allocasInitToRWRegions_length ab rest (idx + 1))

theorem AllocasBytesMatch.length_eq :
    ∀ {allocas : List Nat} {bss : List (List (BitVec 8))},
      AllocasBytesMatch allocas bss → bss.length = allocas.length
  | [], [], _ => rfl
  | _ :: _, _ :: _, ⟨_, hrest⟩ => congrArg Nat.succ (AllocasBytesMatch.length_eq hrest)
  | [], _ :: _, h => False.elim h
  | _ :: _, [], h => False.elim h

theorem AllocaRegionsMatchFrom_allocasInitToRWRegions (ab : AllocaId → BitVec 64)
    (tail : List RWRegion) :
    ∀ {allocas : List Nat} {bss : List (List (BitVec 8))} (idx : Nat),
      AllocasBytesMatch allocas bss →
      AllocaRegionsMatchFrom ab allocas idx (allocasInitToRWRegions ab bss idx ++ tail)
  | [], [], _, _ => trivial
  | [], _ :: _, _, h => False.elim h
  | _ :: _, [], _, h => False.elim h
  | sz :: sRest, bs :: bRest, idx, ⟨hlen, hrest⟩ =>
      ⟨rfl, by simp [hlen],
        AllocaRegionsMatchFrom_allocasInitToRWRegions ab tail (idx + 1) hrest⟩

theorem AllocaRegionsMatch_allocasInitToRWRegions (ab : AllocaId → BitVec 64)
    (tail : List RWRegion) {allocas : List Nat} {bss : List (List (BitVec 8))}
    (hm : AllocasBytesMatch allocas bss) :
    AllocaRegionsMatch ab allocas (allocasInitToRWRegions ab bss 0 ++ tail) :=
  AllocaRegionsMatchFrom_allocasInitToRWRegions ab tail 0 hm

/-- Separating conjunction of materialized full `ptsTo` buffers for `allocas` starting at `idx`. -/
@[expose] def allocasPtsTo (ab : AllocaId → BitVec 64) :
    List (List (BitVec 8)) → Nat → SepProp
  | [], _ => emp
  | bs :: rest, idx => ptsTo (ab idx) .full bs ∗ allocasPtsTo ab rest (idx + 1)

/-- Convert materialized full `allocasPtsTo` buffers back into `allocasUninit` via `ptsTo_uninit_of_full`
    and `bupd`. -/
theorem allocasPtsTo_to_allocasUninit (ab : AllocaId → BitVec 64) :
    ∀ {allocas : List Nat} {bss : List (List (BitVec 8))} (idx : Nat),
      AllocasBytesMatch allocas bss →
      allocasPtsTo ab bss idx ⊢ |==> allocasUninit ab allocas idx
  | [], [], _, _ => bupd_intro emp
  | [], _ :: _, _, h => False.elim h
  | _ :: _, [], _, h => False.elim h
  | sz :: sRest, bs :: bRest, idx, ⟨hlen, hrest⟩ => by
      simp only [allocasPtsTo, allocasUninit]
      have h1 : ptsTo (ab idx) .full bs ⊢ |==> ptsToUninit (ab idx) sz := by
        simpa [hlen] using ptsTo_uninit_of_full (ab idx) bs
      have h2 := allocasPtsTo_to_allocasUninit ab (idx + 1) hrest
      exact Entails.trans (sepConj_mono h1 h2) (bupd_sepConj _ _)

/-- Materialize `allocasUninit ab allocas idx` into initialized `RWRegion.init (ab (idx + i)) bs_i`
    buffers inside `IRReaches`, preserving frame `R`. -/
theorem IRReaches.materialize_allocasFrom {fn : IRFn} {callees : CalleeEnv}
    {ab : AllocaId → BitVec 64} {post tailPost : List Val → SepProp}
    {bid : BlockId} {args : List Val} {R : SepProp} :
    ∀ (allocas : List Nat) (idx : Nat),
      (∀ bss : List (List (BitVec 8)), AllocasBytesMatch allocas bss →
        IRReaches fn callees ab post bid args
          (rwRegionsOwn (allocasInitToRWRegions ab bss idx) ∗ R) tailPost) →
      IRReaches fn callees ab post bid args (allocasUninit ab allocas idx ∗ R) tailPost
  | [], _, h => h [] trivial
  | sz :: rest, idx, h => by
      simp only [allocasUninit]
      refine IRReaches.materialize_uninit_pre (ab idx) sz (by sep_perm) fun bs hbs => ?_
      refine IRReaches.conseq (by sep_perm)
        (IRReaches.materialize_allocasFrom rest (idx + 1) fun bss hbss => ?_)
      refine IRReaches.conseq ?_ (h (bs :: bss) ⟨hbs, hbss⟩)
      simp only [allocasInitToRWRegions, rwRegionsOwn, RWRegion.init]
      exact Entails.trans (by sep_perm)
        (Entails.trans (sepConj_mono_left _ (ptsTo_to_rwBytesOwn (ab idx) bs)) (by sep_perm))

/-- Materialize `allocasUninit ab allocas 0` into concrete `RWRegion.init` buffers inside
    `IRReaches`, preserving frame `R`. -/
theorem IRReaches.materialize_allocas {fn : IRFn} {callees : CalleeEnv}
    {ab : AllocaId → BitVec 64} {post tailPost : List Val → SepProp}
    {bid : BlockId} {args : List Val} {R : SepProp} (allocas : List Nat)
    (h : ∀ bss : List (List (BitVec 8)), AllocasBytesMatch allocas bss →
      IRReaches fn callees ab post bid args
        (rwRegionsOwn (allocasInitToRWRegions ab bss 0) ∗ R) tailPost) :
    IRReaches fn callees ab post bid args (allocasUninit ab allocas 0 ∗ R) tailPost :=
  IRReaches.materialize_allocasFrom allocas 0 h

/-! ## Contiguous 16-Byte Read & Length Helpers -/

private theorem encodeStoreVal_length (w : MemWidth) (v : Val) :
    (encodeStoreVal w v).length = w.bytes := by
  cases w <;> rfl

private theorem leBytes64_length (v : BitVec 64) : (Arm64.leBytes64 v).length = 8 := rfl

private theorem leBytes128_length (v : BitVec 128) : (Arm64.leBytes128 v).length = 16 := rfl

private theorem val_as64_truncate32 (v : Val) : v.as64.truncate 32 = v.as32 := by
  cases v with
  | i64 x => rfl
  | i32 x =>
      simp only [Val.as64, Val.as32]
      apply BitVec.eq_of_toNat_eq
      change (BitVec.setWidth 32 (BitVec.setWidth 64 x)).toNat = x.toNat
      simp only [BitVec.toNat_setWidth]
      omega
  | v128 _ => rfl
  | flags _ => rfl

private theorem encodeAtomicRmwBytes_i64_as64 (op : AtomicRmwOp) (w : MemWidth)
    (oldBs : List (BitVec 8)) (v : Val) :
    encodeAtomicRmwBytes op w oldBs (.i64 v.as64) = encodeAtomicRmwBytes op w oldBs v := rfl

private theorem encodeCasBytes_i64_as64 (w : MemWidth) (oldBs : List (BitVec 8))
    (cmp newVal : Val) :
    encodeCasBytes w oldBs (.i64 cmp.as64) (.i64 newVal.as64) =
      encodeCasBytes w oldBs cmp newVal := by
  cases w
  · simp only [encodeCasBytes, casExpectedVal, encodeStoreVal, Val.as32, val_as64_truncate32]
  · simp only [encodeCasBytes, casExpectedVal, encodeStoreVal, Val.as32, val_as64_truncate32]
  · simp only [encodeCasBytes, casExpectedVal, encodeStoreVal, Val.as32, val_as64_truncate32]
  · rfl

private theorem encodeAtomicRmwBytes_length (op : AtomicRmwOp) (w : MemWidth)
    (oldBs : List (BitVec 8)) (arg : Val) :
    (encodeAtomicRmwBytes op w oldBs arg).length = w.bytes :=
  encodeStoreVal_length w _

private theorem encodeCasBytes_length {w : MemWidth} {oldBs : List (BitVec 8)}
    (h : oldBs.length = w.bytes) (cmp newVal : Val) :
    (encodeCasBytes w oldBs cmp newVal).length = w.bytes := by
  unfold encodeCasBytes
  split
  · exact encodeStoreVal_length w newVal
  · exact h

/-- Contiguous 16-byte focusing corollary of `readStateMem16_sound` (used for `.loadQ`). -/
theorem readStateMem16_sound_contiguous {ro : List SepRegion} {rw : List RWRegion}
    {addr : BitVec 64} {bs : List (BitVec 8)}
    (hread : readStateMem16 (sepRegionsToMem ro) rw addr = some bs) :
    ∃ (dq : Dfrac) (R : SepProp),
      bs.length = 16 ∧
      (rwRegionsOwn rw ∗ regionsOwn ro ⊢ ptsTo addr dq bs ∗ R) ∧
      (ptsTo addr dq bs ∗ R ⊢ rwRegionsOwn rw ∗ regionsOwn ro) := by
  obtain ⟨dq, R, hlen1, hlen2, hsplit, hunsplit⟩ := readStateMem16_sound hread
  have hlen : bs.length = 16 := by
    have htd : bs.take 8 ++ bs.drop 8 = bs := List.take_append_drop 8 bs
    have hsum : (bs.take 8).length + (bs.drop 8).length = bs.length := by
      rw [← List.length_append, htd]
    omega
  have happ : ptsTo addr dq bs =
      (ptsTo addr dq (bs.take 8) ∗ ptsTo (addr + 8#64) dq (bs.drop 8)) := by
    have htd : bs.take 8 ++ bs.drop 8 = bs := List.take_append_drop 8 bs
    have h64 : (bs.take 8).length + (bs.drop 8).length ≤ 2 ^ 64 := by omega
    have h := ptsTo_append (addr := addr) (dq := dq) (bs1 := bs.take 8) (bs2 := bs.drop 8) h64
    rw [htd, hlen1] at h
    exact h
  refine ⟨dq, R, hlen, ?_, ?_⟩
  · rw [happ]
    exact Entails.trans hsplit (by sep_perm)
  · rw [happ]
    exact Entails.trans (by sep_perm) hunsplit

private theorem rwRegionsOwn_ptsTo_readRWRegions16_miss (rw : List RWRegion)
    (base : BitVec 64) (dq : Dfrac) (bs : List (BitVec 8)) :
    (rwRegionsOwn rw ∗ ptsTo base dq bs) ⊢
      ⌜∀ off, off + 16 ≤ bs.length →
        readRWRegions16 rw (base + BitVec.ofNat 64 off) = .miss⌝ := by
  induction rw with
  | nil => exact pure_intro fun _ _ => rfl
  | cons hd rest ih =>
      rcases hd with ⟨a1, obs⟩
      have h1 : (rwRegionsOwn ((a1, obs) :: rest) ∗ ptsTo base dq bs) ⊢
          ⌜∀ off w, 0 < w → off + w ≤ bs.length →
            ¬ ((base + BitVec.ofNat 64 off - a1).toNat + w ≤ obs.length)⌝ := by
        refine Entails.trans (by simp only [rwRegionsOwn]; sep_perm :
          rwRegionsOwn ((a1, obs) :: rest) ∗ ptsTo base dq bs ⊢
            (rwBytesOwn a1 obs ∗ ptsTo base dq bs) ∗ rwRegionsOwn rest) ?_
        exact Entails.trans (sepConj_elim_left _ _) (rwBytesOwn_ptsTo_noOverlap a1 obs base dq bs)
      have h2 : (rwRegionsOwn ((a1, obs) :: rest) ∗ ptsTo base dq bs) ⊢
          ⌜∀ off, off + 16 ≤ bs.length →
            readRWRegions16 rest (base + BitVec.ofNat 64 off) = .miss⌝ := by
        refine Entails.trans (by simp only [rwRegionsOwn]; sep_perm :
          rwRegionsOwn ((a1, obs) :: rest) ∗ ptsTo base dq bs ⊢
            (rwRegionsOwn rest ∗ ptsTo base dq bs) ∗ rwBytesOwn a1 obs) ?_
        exact Entails.trans (sepConj_elim_left _ _) ih
      refine Entails.trans (assert_pure_left h1) ?_
      apply pure_sepConj_elim_left; intro hno
      refine Entails.trans (assert_pure_left h2) ?_
      apply pure_sepConj_elim_left; intro hrest
      exact pure_intro fun off hoff => by
        have hm := hno off 16 (by omega) hoff
        simp only [readRWRegions16, hm, decide_false, Bool.false_eq_true, ↓reduceIte, hrest off hoff]

private theorem ptsTo_ptsTo_readSlice16_agree
    (a1 : BitVec 64) (dq1 : Dfrac) (bs1 : List (BitVec 8))
    (a2 : BitVec 64) (dq2 : Dfrac) (bs2 : List (BitVec 8)) :
    (ptsTo a1 dq1 bs1 ∗ ptsTo a2 dq2 bs2) ⊢
      ⌜∀ off2, off2 + 16 ≤ bs2.length →
        (a2 + BitVec.ofNat 64 off2 - a1).toNat + 16 ≤ bs1.length →
        Carbon.Pure.readSlice bs1 (a2 + BitVec.ofNat 64 off2 - a1).toNat 16 =
          Carbon.Pure.readSlice bs2 off2 16⌝ := by
  by_cases h : ∀ off2, off2 + 16 ≤ bs2.length →
      (a2 + BitVec.ofNat 64 off2 - a1).toNat + 16 ≤ bs1.length →
      Carbon.Pure.readSlice bs1 (a2 + BitVec.ofNat 64 off2 - a1).toNat 16 =
        Carbon.Pure.readSlice bs2 off2 16
  · exact pure_intro h
  · have ⟨off2, hnot⟩ := Classical.not_forall.mp h
    have ⟨hoff2, hnot1⟩ := Classical.not_imp.mp hnot
    have ⟨hoff1, hne⟩ := Classical.not_imp.mp hnot1
    have hlen1 : (ptsTo a1 dq1 bs1 ∗ ptsTo a2 dq2 bs2) ⊢ ⌜bs1.length ≤ 2 ^ 64⌝ :=
      Entails.trans (sepConj_elim_left _ _) (ptsTo_length_le a1 dq1 bs1)
    have hlen2 : (ptsTo a1 dq1 bs1 ∗ ptsTo a2 dq2 bs2) ⊢ ⌜bs2.length ≤ 2 ^ 64⌝ :=
      Entails.trans (sepConj_elim_right _ _) (ptsTo_length_le a2 dq2 bs2)
    refine Entails.trans (assert_pure_left hlen1) ?_
    apply pure_sepConj_elim_left; intro hb1
    refine Entails.trans (assert_pure_left hlen2) ?_
    apply pure_sepConj_elim_left; intro hb2
    let addr := a2 + BitVec.ofNat 64 off2
    let off1 := (addr - a1).toNat
    have hoff1' : off1 + 16 ≤ bs1.length := hoff1
    have haddrEq : a1 + BitVec.ofNat 64 off1 = addr := by
      have hof : BitVec.ofNat 64 (addr - a1).toNat = addr - a1 :=
        BitVec.eq_of_toNat_eq (by simp)
      change a1 + BitVec.ofNat 64 (addr - a1).toNat = addr
      rw [hof, BitVec.add_comm, BitVec.sub_add_cancel]
    have hs1 := ptsTo_split_three_eq (base := a1) (dq := dq1) (bs := bs1) (off := off1) (len := 16) hoff1' hb1
    have hs2 := ptsTo_split_three_eq (base := a2) (dq := dq2) (bs := bs2) (off := off2) (len := 16) hoff2 hb2
    rw [haddrEq] at hs1
    have hsliceLen : ((bs1.drop off1).take 16).length = ((bs2.drop off2).take 16).length := by
      simp [List.length_take, List.length_drop]; omega
    have hcomb : (ptsTo a1 dq1 bs1 ∗ ptsTo a2 dq2 bs2) ⊢
        (ptsTo addr dq1 ((bs1.drop off1).take 16) ∗ ptsTo addr dq2 ((bs2.drop off2).take 16)) ∗
          (ptsTo a1 dq1 (bs1.take off1) ∗ ptsTo (a1 + BitVec.ofNat 64 (off1 + 16)) dq1 (bs1.drop (off1 + 16)) ∗
           ptsTo a2 dq2 (bs2.take off2) ∗ ptsTo (a2 + BitVec.ofNat 64 (off2 + 16)) dq2 (bs2.drop (off2 + 16))) := by
      rw [hs1, hs2]; sep_perm
    have hag : (ptsTo a1 dq1 bs1 ∗ ptsTo a2 dq2 bs2) ⊢
        ⌜(bs1.drop off1).take 16 = (bs2.drop off2).take 16⌝ :=
      Entails.trans hcomb (Entails.trans (sepConj_elim_left _ _) (ptsTo_agree hsliceLen))
    exact Entails.trans hag (pure_elim fun heq => absurd heq hne)

private theorem ptsTo_regionsOwn_readSlice16_agree
    (a0 : BitVec 64) (dq0 : Dfrac) (bs0 : List (BitVec 8)) (rest : List SepRegion) :
    (ptsTo a0 dq0 bs0 ∗ regionsOwn rest) ⊢
      ⌜∀ base dq bs, (base, dq, bs) ∈ rest →
        ∀ off, off + 16 ≤ bs.length →
          (base + BitVec.ofNat 64 off - a0).toNat + 16 ≤ bs0.length →
          Carbon.Pure.readSlice bs0 (base + BitVec.ofNat 64 off - a0).toNat 16 =
            Carbon.Pure.readSlice bs off 16⌝ := by
  induction rest with
  | nil => exact pure_intro fun _ _ _ h => nomatch h
  | cons hd tl ih =>
      rcases hd with ⟨a1, dq1, bs1⟩
      have h1 : (ptsTo a0 dq0 bs0 ∗ regionsOwn ((a1, dq1, bs1) :: tl)) ⊢
          ⌜∀ off, off + 16 ≤ bs1.length →
            (a1 + BitVec.ofNat 64 off - a0).toNat + 16 ≤ bs0.length →
            Carbon.Pure.readSlice bs0 (a1 + BitVec.ofNat 64 off - a0).toNat 16 =
              Carbon.Pure.readSlice bs1 off 16⌝ := by
        refine Entails.trans (by simp only [regionsOwn]; sep_perm :
          ptsTo a0 dq0 bs0 ∗ regionsOwn ((a1, dq1, bs1) :: tl) ⊢
            (ptsTo a0 dq0 bs0 ∗ ptsTo a1 dq1 bs1) ∗ regionsOwn tl) ?_
        exact Entails.trans (sepConj_elim_left _ _) (ptsTo_ptsTo_readSlice16_agree a0 dq0 bs0 a1 dq1 bs1)
      have h2 : (ptsTo a0 dq0 bs0 ∗ regionsOwn ((a1, dq1, bs1) :: tl)) ⊢
          ⌜∀ base dq bs, (base, dq, bs) ∈ tl →
            ∀ off, off + 16 ≤ bs.length →
              (base + BitVec.ofNat 64 off - a0).toNat + 16 ≤ bs0.length →
              Carbon.Pure.readSlice bs0 (base + BitVec.ofNat 64 off - a0).toNat 16 =
                Carbon.Pure.readSlice bs off 16⌝ := by
        refine Entails.trans (by simp only [regionsOwn]; sep_perm :
          ptsTo a0 dq0 bs0 ∗ regionsOwn ((a1, dq1, bs1) :: tl) ⊢
            (ptsTo a0 dq0 bs0 ∗ regionsOwn tl) ∗ ptsTo a1 dq1 bs1) ?_
        exact Entails.trans (sepConj_elim_left _ _) ih
      refine Entails.trans (assert_pure_left h1) ?_
      apply pure_sepConj_elim_left; intro hhd
      refine Entails.trans (assert_pure_left h2) ?_
      apply pure_sepConj_elim_left; intro htl
      exact pure_intro fun base dq bs hmem off hoff hcov => by
        rcases List.mem_cons.mp hmem with heq | hmemTl
        · injection heq with hba hrest; injection hrest with hdq hbs
          subst hba hdq hbs
          exact hhd off hoff hcov
        · exact htl base dq bs hmemTl off hoff hcov

/-- From `regionsOwn ro`, any 16-byte in-bounds read at offset `off` inside any `(base, dq, bs) ∈ ro`
    (even with multiple `.discarded` `.rodata` tables in `ro`) evaluates `readMemRegions16` to
    `some (Carbon.Pure.readSlice bs off 16)` via `ptsTo_agree`. -/
theorem regionsOwn_readMemRegions16 (ro : List SepRegion) :
    regionsOwn ro ⊢
      ⌜∀ base dq bs, (base, dq, bs) ∈ ro →
        ∀ off, off + 16 ≤ bs.length →
          readMemRegions16 (sepRegionsToMem ro) (base + BitVec.ofNat 64 off) =
            some (Carbon.Pure.readSlice bs off 16)⌝ := by
  induction ro with
  | nil => exact pure_intro fun _ _ _ h => nomatch h
  | cons hd rest ih =>
      rcases hd with ⟨a0, dq0, bs0⟩
      have hlen0 : regionsOwn ((a0, dq0, bs0) :: rest) ⊢ ⌜bs0.length ≤ 2 ^ 64⌝ := by
        simp only [regionsOwn]
        exact Entails.trans (sepConj_elim_left _ _) (ptsTo_length_le a0 dq0 bs0)
      have hrestP : regionsOwn ((a0, dq0, bs0) :: rest) ⊢
          ⌜∀ base dq bs, (base, dq, bs) ∈ rest →
            ∀ off, off + 16 ≤ bs.length →
              readMemRegions16 (sepRegionsToMem rest) (base + BitVec.ofNat 64 off) =
                some (Carbon.Pure.readSlice bs off 16)⌝ := by
        simp only [regionsOwn]
        exact Entails.trans (sepConj_elim_right _ _) ih
      have hagP := ptsTo_regionsOwn_readSlice16_agree a0 dq0 bs0 rest
      refine Entails.trans (assert_pure_left hlen0) ?_
      apply pure_sepConj_elim_left; intro hb0
      refine Entails.trans (assert_pure_left hrestP) ?_
      apply pure_sepConj_elim_left; intro hrest
      refine Entails.trans (assert_pure_left hagP) ?_
      apply pure_sepConj_elim_left; intro hag
      exact pure_intro fun base dq bs hmem off hoff => by
        simp only [sepRegionsToMem, List.map_cons, readMemRegions16]
        rcases List.mem_cons.mp hmem with heq | hmemRest
        · injection heq with hba hrestEq; injection hrestEq with hdq hbs
          subst hba hdq hbs
          have hoffLt : off < 2 ^ 64 := by omega
          have hsub : (base + BitVec.ofNat 64 off - base).toNat = off := by
            rw [BitVec.add_comm, BitVec.add_sub_cancel, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hoffLt]
          simp only [hsub, hoff, decide_true, ↓reduceIte]
        · by_cases hcov : (base + BitVec.ofNat 64 off - a0).toNat + 16 ≤ bs0.length
          · simp only [hcov, decide_true, ↓reduceIte]
            exact congrArg some (hag base dq bs hmemRest off hoff hcov)
          · simp only [hcov, decide_false, Bool.false_eq_true, ↓reduceIte]
            exact hrest base dq bs hmemRest off hoff

private theorem rwRegionsOwn_regionsOwn_readRWRegions16_miss
    (rw : List RWRegion) (ro : List SepRegion) :
    (rwRegionsOwn rw ∗ regionsOwn ro) ⊢
      ⌜∀ base dq bs, (base, dq, bs) ∈ ro →
        ∀ off, off + 16 ≤ bs.length →
          readRWRegions16 rw (base + BitVec.ofNat 64 off) = .miss⌝ := by
  induction ro with
  | nil => exact pure_intro fun _ _ _ h => nomatch h
  | cons hd rest ih =>
      rcases hd with ⟨a0, dq0, bs0⟩
      have h1 : (rwRegionsOwn rw ∗ regionsOwn ((a0, dq0, bs0) :: rest)) ⊢
          ⌜∀ off, off + 16 ≤ bs0.length →
            readRWRegions16 rw (a0 + BitVec.ofNat 64 off) = .miss⌝ := by
        refine Entails.trans (by simp only [regionsOwn]; sep_perm :
          rwRegionsOwn rw ∗ regionsOwn ((a0, dq0, bs0) :: rest) ⊢
            (rwRegionsOwn rw ∗ ptsTo a0 dq0 bs0) ∗ regionsOwn rest) ?_
        exact Entails.trans (sepConj_elim_left _ _) (rwRegionsOwn_ptsTo_readRWRegions16_miss rw a0 dq0 bs0)
      have h2 : (rwRegionsOwn rw ∗ regionsOwn ((a0, dq0, bs0) :: rest)) ⊢
          ⌜∀ base dq bs, (base, dq, bs) ∈ rest →
            ∀ off, off + 16 ≤ bs.length →
              readRWRegions16 rw (base + BitVec.ofNat 64 off) = .miss⌝ := by
        refine Entails.trans (by simp only [regionsOwn]; sep_perm :
          rwRegionsOwn rw ∗ regionsOwn ((a0, dq0, bs0) :: rest) ⊢
            (rwRegionsOwn rw ∗ regionsOwn rest) ∗ ptsTo a0 dq0 bs0) ?_
        exact Entails.trans (sepConj_elim_left _ _) ih
      refine Entails.trans (assert_pure_left h1) ?_
      apply pure_sepConj_elim_left; intro hhd
      refine Entails.trans (assert_pure_left h2) ?_
      apply pure_sepConj_elim_left; intro htl
      exact pure_intro fun base dq bs hmem off hoff => by
        rcases List.mem_cons.mp hmem with heq | hmemRest
        · injection heq with hba hrestEq; injection hrestEq with hdq hbs
          subst hba hdq hbs
          exact hhd off hoff
        · exact htl base dq bs hmemRest off hoff

/-- Direct `readStateMem16` evaluation theorem for arbitrary `.rodata` / read-only tables in `ro`
    co-occurring with mutable `rw` regions: combines RW-vs-RO disjointness (`rwBytesOwn_ptsTo_noOverlap`)
    and multi-table RO agreement (`ptsTo_agree`, supporting `.discarded` tables) once and for all. -/
theorem rwRegionsOwn_regionsOwn_readStateMem16 (rw : List RWRegion) (ro : List SepRegion) :
    (rwRegionsOwn rw ∗ regionsOwn ro) ⊢
      ⌜∀ base dq bs, (base, dq, bs) ∈ ro →
        ∀ off, off + 16 ≤ bs.length →
          readStateMem16 (sepRegionsToMem ro) rw (base + BitVec.ofNat 64 off) =
            some (Carbon.Pure.readSlice bs off 16)⌝ := by
  have hmiss := rwRegionsOwn_regionsOwn_readRWRegions16_miss rw ro
  have hro : (rwRegionsOwn rw ∗ regionsOwn ro) ⊢
      ⌜∀ base dq bs, (base, dq, bs) ∈ ro →
        ∀ off, off + 16 ≤ bs.length →
          readMemRegions16 (sepRegionsToMem ro) (base + BitVec.ofNat 64 off) =
            some (Carbon.Pure.readSlice bs off 16)⌝ :=
    Entails.trans (sepConj_elim_right _ _) (regionsOwn_readMemRegions16 ro)
  refine Entails.trans (assert_pure_left hmiss) ?_
  apply pure_sepConj_elim_left; intro hmiss'
  refine Entails.trans (assert_pure_left hro) ?_
  apply pure_sepConj_elim_left; intro hro'
  exact pure_intro fun base dq bs hmem off hoff => by
    simp only [readStateMem16, hmiss' base dq bs hmem off hoff, hro' base dq bs hmem off hoff]

/-! ## General RO Consistency (`ROConsistent`) & Multi-Region RO Focusing -/

/-- Pairwise byte-agreement and 64-bit length bounds across a heterogeneous list of read-only
    `SepRegion`s (such as `.discarded` vtables or tables ahead of fractional `ptsTo` buffers):
    whenever two regions in `ro` overlap on a contiguous `len`-byte slice at `addr`, they agree
    on the slice bytes. -/
@[expose] def ROConsistent (ro : List SepRegion) : Prop :=
  (∀ base dq bs, (base, dq, bs) ∈ ro → bs.length ≤ 2 ^ 64) ∧
  (∀ base1 dq1 bs1 base2 dq2 bs2,
    (base1, dq1, bs1) ∈ ro → (base2, dq2, bs2) ∈ ro →
    ∀ (addr : BitVec 64) (len : Nat),
      (addr - base1).toNat + len ≤ bs1.length →
      (addr - base2).toNat + len ≤ bs2.length →
      Carbon.Pure.readSlice bs1 (addr - base1).toNat len =
        Carbon.Pure.readSlice bs2 (addr - base2).toNat len)

theorem ROConsistent.tail {hd : SepRegion} {rest : List SepRegion}
    (h : ROConsistent (hd :: rest)) : ROConsistent rest :=
  ⟨fun base dq bs hmem => h.1 base dq bs (List.mem_cons_of_mem _ hmem),
   fun b1 d1 bs1 b2 d2 bs2 h1 h2 =>
     h.2 b1 d1 bs1 b2 d2 bs2 (List.mem_cons_of_mem _ h1) (List.mem_cons_of_mem _ h2)⟩

private theorem ptsTo_ptsTo_readSlice_agree
    (a1 : BitVec 64) (dq1 : Dfrac) (bs1 : List (BitVec 8))
    (a2 : BitVec 64) (dq2 : Dfrac) (bs2 : List (BitVec 8)) :
    (ptsTo a1 dq1 bs1 ∗ ptsTo a2 dq2 bs2) ⊢
      ⌜∀ (addr : BitVec 64) (len : Nat),
        (addr - a1).toNat + len ≤ bs1.length →
        (addr - a2).toNat + len ≤ bs2.length →
        Carbon.Pure.readSlice bs1 (addr - a1).toNat len =
          Carbon.Pure.readSlice bs2 (addr - a2).toNat len⌝ := by
  by_cases h : ∀ (addr : BitVec 64) (len : Nat),
      (addr - a1).toNat + len ≤ bs1.length →
      (addr - a2).toNat + len ≤ bs2.length →
      Carbon.Pure.readSlice bs1 (addr - a1).toNat len =
        Carbon.Pure.readSlice bs2 (addr - a2).toNat len
  · exact pure_intro h
  · have ⟨addr, hnot0⟩ := Classical.not_forall.mp h
    have ⟨len, hnot1⟩ := Classical.not_forall.mp hnot0
    have ⟨hoff1, hnot2⟩ := Classical.not_imp.mp hnot1
    have ⟨hoff2, hne⟩ := Classical.not_imp.mp hnot2
    have hlen1 : (ptsTo a1 dq1 bs1 ∗ ptsTo a2 dq2 bs2) ⊢ ⌜bs1.length ≤ 2 ^ 64⌝ :=
      Entails.trans (sepConj_elim_left _ _) (ptsTo_length_le a1 dq1 bs1)
    have hlen2 : (ptsTo a1 dq1 bs1 ∗ ptsTo a2 dq2 bs2) ⊢ ⌜bs2.length ≤ 2 ^ 64⌝ :=
      Entails.trans (sepConj_elim_right _ _) (ptsTo_length_le a2 dq2 bs2)
    refine Entails.trans (assert_pure_left hlen1) ?_
    apply pure_sepConj_elim_left; intro hb1
    refine Entails.trans (assert_pure_left hlen2) ?_
    apply pure_sepConj_elim_left; intro hb2
    let off1 := (addr - a1).toNat
    let off2 := (addr - a2).toNat
    have haddr1 : a1 + BitVec.ofNat 64 off1 = addr := by
      have hof : BitVec.ofNat 64 (addr - a1).toNat = addr - a1 :=
        BitVec.eq_of_toNat_eq (by simp)
      change a1 + BitVec.ofNat 64 (addr - a1).toNat = addr
      rw [hof, BitVec.add_comm, BitVec.sub_add_cancel]
    have haddr2 : a2 + BitVec.ofNat 64 off2 = addr := by
      have hof : BitVec.ofNat 64 (addr - a2).toNat = addr - a2 :=
        BitVec.eq_of_toNat_eq (by simp)
      change a2 + BitVec.ofNat 64 (addr - a2).toNat = addr
      rw [hof, BitVec.add_comm, BitVec.sub_add_cancel]
    have hs1 := ptsTo_split_three_eq (base := a1) (dq := dq1) (bs := bs1) (off := off1) (len := len) hoff1 hb1
    have hs2 := ptsTo_split_three_eq (base := a2) (dq := dq2) (bs := bs2) (off := off2) (len := len) hoff2 hb2
    rw [haddr1] at hs1
    rw [haddr2] at hs2
    have hsliceLen : ((bs1.drop off1).take len).length = ((bs2.drop off2).take len).length := by
      simp [List.length_take, List.length_drop]; omega
    have hcomb : (ptsTo a1 dq1 bs1 ∗ ptsTo a2 dq2 bs2) ⊢
        (ptsTo addr dq1 ((bs1.drop off1).take len) ∗ ptsTo addr dq2 ((bs2.drop off2).take len)) ∗
          (ptsTo a1 dq1 (bs1.take off1) ∗ ptsTo (a1 + BitVec.ofNat 64 (off1 + len)) dq1 (bs1.drop (off1 + len)) ∗
           ptsTo a2 dq2 (bs2.take off2) ∗ ptsTo (a2 + BitVec.ofNat 64 (off2 + len)) dq2 (bs2.drop (off2 + len))) := by
      rw [hs1, hs2]; sep_perm
    have hag : (ptsTo a1 dq1 bs1 ∗ ptsTo a2 dq2 bs2) ⊢
        ⌜(bs1.drop off1).take len = (bs2.drop off2).take len⌝ :=
      Entails.trans hcomb (Entails.trans (sepConj_elim_left _ _) (ptsTo_agree hsliceLen))
    exact Entails.trans hag (pure_elim fun heq => absurd heq hne)

private theorem ptsTo_regionsOwn_readSlice_agree
    (a0 : BitVec 64) (dq0 : Dfrac) (bs0 : List (BitVec 8)) (rest : List SepRegion) :
    (ptsTo a0 dq0 bs0 ∗ regionsOwn rest) ⊢
      ⌜∀ base dq bs, (base, dq, bs) ∈ rest →
        ∀ (addr : BitVec 64) (len : Nat),
          (addr - a0).toNat + len ≤ bs0.length →
          (addr - base).toNat + len ≤ bs.length →
          Carbon.Pure.readSlice bs0 (addr - a0).toNat len =
            Carbon.Pure.readSlice bs (addr - base).toNat len⌝ := by
  induction rest with
  | nil => exact pure_intro fun _ _ _ h => nomatch h
  | cons hd tl ih =>
      rcases hd with ⟨a1, dq1, bs1⟩
      have h1 : (ptsTo a0 dq0 bs0 ∗ regionsOwn ((a1, dq1, bs1) :: tl)) ⊢
          ⌜∀ (addr : BitVec 64) (len : Nat),
            (addr - a0).toNat + len ≤ bs0.length →
            (addr - a1).toNat + len ≤ bs1.length →
            Carbon.Pure.readSlice bs0 (addr - a0).toNat len =
              Carbon.Pure.readSlice bs1 (addr - a1).toNat len⌝ := by
        refine Entails.trans (by simp only [regionsOwn]; sep_perm :
          ptsTo a0 dq0 bs0 ∗ regionsOwn ((a1, dq1, bs1) :: tl) ⊢
            (ptsTo a0 dq0 bs0 ∗ ptsTo a1 dq1 bs1) ∗ regionsOwn tl) ?_
        exact Entails.trans (sepConj_elim_left _ _) (ptsTo_ptsTo_readSlice_agree a0 dq0 bs0 a1 dq1 bs1)
      have h2 : (ptsTo a0 dq0 bs0 ∗ regionsOwn ((a1, dq1, bs1) :: tl)) ⊢
          ⌜∀ base dq bs, (base, dq, bs) ∈ tl →
            ∀ (addr : BitVec 64) (len : Nat),
              (addr - a0).toNat + len ≤ bs0.length →
              (addr - base).toNat + len ≤ bs.length →
              Carbon.Pure.readSlice bs0 (addr - a0).toNat len =
                Carbon.Pure.readSlice bs (addr - base).toNat len⌝ := by
        refine Entails.trans (by simp only [regionsOwn]; sep_perm :
          ptsTo a0 dq0 bs0 ∗ regionsOwn ((a1, dq1, bs1) :: tl) ⊢
            (ptsTo a0 dq0 bs0 ∗ regionsOwn tl) ∗ ptsTo a1 dq1 bs1) ?_
        exact Entails.trans (sepConj_elim_left _ _) ih
      refine Entails.trans (assert_pure_left h1) ?_
      apply pure_sepConj_elim_left; intro hhd
      refine Entails.trans h2 ?_
      refine pure_elim fun htl => pure_intro fun base dq bs hmem addr len hc0 hc1 => ?_
      rcases List.mem_cons.mp hmem with heq | hmemTl
      · injection heq with hba hrest; injection hrest with hdq hbs
        subst hba hdq hbs
        exact hhd addr len hc0 hc1
      · exact htl base dq bs hmemTl addr len hc0 hc1

/-- `regionsOwn ro` entails `ROConsistent ro`. -/
theorem regionsOwn_roConsistent_pure (ro : List SepRegion) :
    regionsOwn ro ⊢ ⌜ROConsistent ro⌝ := by
  induction ro with
  | nil =>
      exact pure_intro
        ⟨fun _ _ _ h => False.elim (List.not_mem_nil h),
         fun _ _ _ _ _ _ h => False.elim (List.not_mem_nil h)⟩
  | cons hd rest ih =>
      rcases hd with ⟨a0, dq0, bs0⟩
      have hlen0 : regionsOwn ((a0, dq0, bs0) :: rest) ⊢ ⌜bs0.length ≤ 2 ^ 64⌝ := by
        simp only [regionsOwn]
        exact Entails.trans (sepConj_elim_left _ _) (ptsTo_length_le a0 dq0 bs0)
      have hrestP : regionsOwn ((a0, dq0, bs0) :: rest) ⊢ ⌜ROConsistent rest⌝ := by
        simp only [regionsOwn]
        exact Entails.trans (sepConj_elim_right _ _) ih
      have hagP : regionsOwn ((a0, dq0, bs0) :: rest) ⊢
          ⌜∀ base dq bs, (base, dq, bs) ∈ rest →
            ∀ (addr : BitVec 64) (len : Nat),
              (addr - a0).toNat + len ≤ bs0.length →
              (addr - base).toNat + len ≤ bs.length →
              Carbon.Pure.readSlice bs0 (addr - a0).toNat len =
                Carbon.Pure.readSlice bs (addr - base).toNat len⌝ :=
        ptsTo_regionsOwn_readSlice_agree a0 dq0 bs0 rest
      refine Entails.trans (assert_pure_left hlen0) ?_
      apply pure_sepConj_elim_left; intro hb0
      refine Entails.trans (assert_pure_left hrestP) ?_
      apply pure_sepConj_elim_left; intro hrest
      refine Entails.trans hagP ?_
      refine pure_elim fun hag => pure_intro ⟨?_, ?_⟩
      · intro base dq bs hmem
        rcases List.mem_cons.mp hmem with heq | hmemRest
        · injection heq with _ hrestEq; injection hrestEq with _ hbs
          subst hbs; exact hb0
        · exact hrest.1 base dq bs hmemRest
      · intro b1 d1 bs1 b2 d2 bs2 h1 h2 addr len hc1 hc2
        rcases List.mem_cons.mp h1 with heq1 | hr1 <;> rcases List.mem_cons.mp h2 with heq2 | hr2
        · injection heq1 with hb1 h1'; injection h1' with _ hbs1
          injection heq2 with hb2 h2'; injection h2' with _ hbs2
          subst hb1 hbs1 hb2 hbs2; rfl
        · injection heq1 with hb1 h1'; injection h1' with _ hbs1
          subst hb1 hbs1
          exact hag b2 d2 bs2 hr2 addr len hc1 hc2
        · injection heq2 with hb2 h2'; injection h2' with _ hbs2
          subst hb2 hbs2
          exact (hag b1 d1 bs1 hr1 addr len hc2 hc1).symm
        · exact hrest.2 b1 d1 bs1 b2 d2 bs2 hr1 hr2 addr len hc1 hc2

/-- Extract `ROConsistent ro` from `regionsOwn ro` while preserving ownership. -/
theorem regionsOwn_roConsistent (ro : List SepRegion) :
    regionsOwn ro ⊢ ⌜ROConsistent ro⌝ ∗ regionsOwn ro :=
  assert_pure_left (regionsOwn_roConsistent_pure ro)

/-- Under `ROConsistent ro`, any `w`-byte in-bounds read at `addr` inside ANY `(base, dq, bs) ∈ ro`
    evaluates `readMemRegions` to `some (Carbon.Pure.readSlice bs (addr - base).toNat w.bytes)`
    even when earlier `.discarded` regions overlap it. -/
theorem ROConsistent.readMemRegions_mem {ro : List SepRegion}
    (hcon : ROConsistent ro) {base : BitVec 64} {dq : Dfrac} {bs : List (BitVec 8)}
    (hmem : (base, dq, bs) ∈ ro) {addr : BitVec 64} {w : MemWidth}
    (hbnd : (addr - base).toNat + w.bytes ≤ bs.length) :
    readMemRegions (sepRegionsToMem ro) addr w =
      some (Carbon.Pure.readSlice bs (addr - base).toNat w.bytes) := by
  induction ro with
  | nil => exact False.elim (List.not_mem_nil hmem)
  | cons hd rest ih =>
      rcases hd with ⟨a0, dq0, bs0⟩
      simp only [sepRegionsToMem, List.map_cons, readMemRegions]
      by_cases hcov : (addr - a0).toNat + w.bytes ≤ bs0.length
      · simp only [hcov, decide_true, ↓reduceIte]
        exact congrArg some
          (hcon.2 a0 dq0 bs0 base dq bs (List.mem_cons_self ..) hmem addr w.bytes hcov hbnd)
      · simp only [hcov, decide_false, Bool.false_eq_true, ↓reduceIte]
        rcases List.mem_cons.mp hmem with heq | hmemRest
        · injection heq with hba hrestEq; injection hrestEq with _ hbs
          subst hba hbs
          exact absurd hbnd hcov
        · exact ih hcon.tail hmemRest

/-- 16-byte counterpart of `ROConsistent.readMemRegions_mem`. -/
theorem ROConsistent.readMemRegions16_mem {ro : List SepRegion}
    (hcon : ROConsistent ro) {base : BitVec 64} {dq : Dfrac} {bs : List (BitVec 8)}
    (hmem : (base, dq, bs) ∈ ro) {addr : BitVec 64}
    (hbnd : (addr - base).toNat + 16 ≤ bs.length) :
    readMemRegions16 (sepRegionsToMem ro) addr =
      some (Carbon.Pure.readSlice bs (addr - base).toNat 16) := by
  induction ro with
  | nil => exact False.elim (List.not_mem_nil hmem)
  | cons hd rest ih =>
      rcases hd with ⟨a0, dq0, bs0⟩
      simp only [sepRegionsToMem, List.map_cons, readMemRegions16]
      by_cases hcov : (addr - a0).toNat + 16 ≤ bs0.length
      · simp only [hcov, decide_true, ↓reduceIte]
        exact congrArg some
          (hcon.2 a0 dq0 bs0 base dq bs (List.mem_cons_self ..) hmem addr 16 hcov hbnd)
      · simp only [hcov, decide_false, Bool.false_eq_true, ↓reduceIte]
        rcases List.mem_cons.mp hmem with heq | hmemRest
        · injection heq with hba hrestEq; injection hrestEq with _ hbs
          subst hba hbs
          exact absurd hbnd hcov
        · exact ih hcon.tail hmemRest

/-- 32-byte counterpart of `ROConsistent.readMemRegions_mem`. -/
theorem ROConsistent.readMemRegions32_mem {ro : List SepRegion}
    (hcon : ROConsistent ro) {base : BitVec 64} {dq : Dfrac} {bs : List (BitVec 8)}
    (hmem : (base, dq, bs) ∈ ro) {addr : BitVec 64}
    (hbnd : (addr - base).toNat + 32 ≤ bs.length) :
    readMemRegions32 (sepRegionsToMem ro) addr =
      some (Carbon.Pure.readSlice bs (addr - base).toNat 32) := by
  induction ro with
  | nil => exact False.elim (List.not_mem_nil hmem)
  | cons hd rest ih =>
      rcases hd with ⟨a0, dq0, bs0⟩
      simp only [sepRegionsToMem, List.map_cons, readMemRegions32]
      by_cases hcov : (addr - a0).toNat + 32 ≤ bs0.length
      · simp only [hcov, decide_true, ↓reduceIte]
        exact congrArg some
          (hcon.2 a0 dq0 bs0 base dq bs (List.mem_cons_self ..) hmem addr 32 hcov hbnd)
      · simp only [hcov, decide_false, Bool.false_eq_true, ↓reduceIte]
        rcases List.mem_cons.mp hmem with heq | hmemRest
        · injection heq with hba hrestEq; injection hrestEq with _ hbs
          subst hba hbs
          exact absurd hbnd hcov
        · exact ih hcon.tail hmemRest

/-- Arbitrary-length counterpart of `ROConsistent.readMemRegions_mem`. -/
theorem ROConsistent.readMemRegionsN_mem {ro : List SepRegion}
    (hcon : ROConsistent ro) {base : BitVec 64} {dq : Dfrac} {bs : List (BitVec 8)}
    (hmem : (base, dq, bs) ∈ ro) {addr : BitVec 64} {len : Nat}
    (hbnd : (addr - base).toNat + len ≤ bs.length) :
    readMemRegionsN (sepRegionsToMem ro) addr len =
      some (Carbon.Pure.readSlice bs (addr - base).toNat len) := by
  induction ro with
  | nil => exact False.elim (List.not_mem_nil hmem)
  | cons hd rest ih =>
      rcases hd with ⟨a0, dq0, bs0⟩
      simp only [sepRegionsToMem, List.map_cons, readMemRegionsN]
      by_cases hcov : (addr - a0).toNat + len ≤ bs0.length
      · simp only [hcov, decide_true, ↓reduceIte]
        exact congrArg some
          (hcon.2 a0 dq0 bs0 base dq bs (List.mem_cons_self ..) hmem addr len hcov hbnd)
      · simp only [hcov, decide_false, Bool.false_eq_true, ↓reduceIte]
        rcases List.mem_cons.mp hmem with heq | hmemRest
        · injection heq with hba hrestEq; injection hrestEq with _ hbs
          subst hba hbs
          exact absurd hbnd hcov
        · exact ih hcon.tail hmemRest

/-- General-width `readStateMem` evaluation for any `(base, dq, bs) ∈ ro` given `ROConsistent ro`
    and `readRWRegions rw addr w = .miss`. -/
theorem ROConsistent.readStateMem_mem {ro : List SepRegion} {rw : List RWRegion}
    (hcon : ROConsistent ro) {base : BitVec 64} {dq : Dfrac} {bs : List (BitVec 8)}
    (hmem : (base, dq, bs) ∈ ro) {addr : BitVec 64} {w : MemWidth}
    (hmiss : readRWRegions rw addr w = .miss)
    (hbnd : (addr - base).toNat + w.bytes ≤ bs.length) :
    readStateMem (sepRegionsToMem ro) rw addr w =
      some (Carbon.Pure.readSlice bs (addr - base).toNat w.bytes) := by
  simp only [readStateMem, hmiss, hcon.readMemRegions_mem hmem hbnd]

/-- 16-byte `readStateMem16` evaluation for any `(base, dq, bs) ∈ ro` given `ROConsistent ro`
    and `readRWRegions16 rw addr = .miss`. -/
theorem ROConsistent.readStateMem16_mem {ro : List SepRegion} {rw : List RWRegion}
    (hcon : ROConsistent ro) {base : BitVec 64} {dq : Dfrac} {bs : List (BitVec 8)}
    (hmem : (base, dq, bs) ∈ ro) {addr : BitVec 64}
    (hmiss : readRWRegions16 rw addr = .miss)
    (hbnd : (addr - base).toNat + 16 ≤ bs.length) :
    readStateMem16 (sepRegionsToMem ro) rw addr =
      some (Carbon.Pure.readSlice bs (addr - base).toNat 16) := by
  simp only [readStateMem16, hmiss, hcon.readMemRegions16_mem hmem hbnd]

/-- Direct arbitrary-width `readStateMem` evaluation law for ANY `(base, dq, bs) ∈ ro`
    co-occurring with mutable `rw` regions: combines `RWRODisjoint` and `ROConsistent` once and
    for all. -/
theorem rwRegionsOwn_regionsOwn_readStateMem (rw : List RWRegion) (ro : List SepRegion) :
    (rwRegionsOwn rw ∗ regionsOwn ro) ⊢
      ⌜∀ base dq bs, (base, dq, bs) ∈ ro →
        ∀ (addr : BitVec 64) (w : MemWidth),
          (addr - base).toNat + w.bytes ≤ bs.length →
          readStateMem (sepRegionsToMem ro) rw addr w =
            some (Carbon.Pure.readSlice bs (addr - base).toNat w.bytes)⌝ := by
  have hdisj := rwRegionsOwn_regionsOwn_disjoint rw ro
  have hcon : (rwRegionsOwn rw ∗ regionsOwn ro) ⊢ ⌜ROConsistent ro⌝ :=
    Entails.trans (sepConj_elim_right _ _) (regionsOwn_roConsistent_pure ro)
  refine Entails.trans (assert_pure_left hdisj) ?_
  apply pure_sepConj_elim_left; intro hd
  refine Entails.trans hcon ?_
  refine pure_elim fun hc => pure_intro fun base dq bs hmem addr w hbnd => ?_
  have hmemRead : (base, bs) ∈ sepRegionsToMem ro :=
    List.mem_map.mpr ⟨(base, dq, bs), hmem, rfl⟩
  have hmiss := readRWRegions_miss_of_rwRODisjoint hd hmemRead hbnd
  exact hc.readStateMem_mem hmem hmiss hbnd

/-- Address-indexed 16-byte counterpart of `rwRegionsOwn_regionsOwn_readStateMem`. -/
theorem rwRegionsOwn_regionsOwn_readStateMem16_addr (rw : List RWRegion) (ro : List SepRegion) :
    (rwRegionsOwn rw ∗ regionsOwn ro) ⊢
      ⌜∀ base dq bs, (base, dq, bs) ∈ ro →
        ∀ (addr : BitVec 64),
          (addr - base).toNat + 16 ≤ bs.length →
          readStateMem16 (sepRegionsToMem ro) rw addr =
            some (Carbon.Pure.readSlice bs (addr - base).toNat 16)⌝ := by
  have hdisj := rwRegionsOwn_regionsOwn_disjoint rw ro
  have hcon : (rwRegionsOwn rw ∗ regionsOwn ro) ⊢ ⌜ROConsistent ro⌝ :=
    Entails.trans (sepConj_elim_right _ _) (regionsOwn_roConsistent_pure ro)
  refine Entails.trans (assert_pure_left hdisj) ?_
  apply pure_sepConj_elim_left; intro hd
  refine Entails.trans hcon ?_
  refine pure_elim fun hc => pure_intro fun base dq bs hmem addr hbnd => ?_
  have hmemRead : (base, bs) ∈ sepRegionsToMem ro :=
    List.mem_map.mpr ⟨(base, dq, bs), hmem, rfl⟩
  have hmiss := readRWRegions16_miss_of_rwRODisjoint hd hmemRead hbnd
  exact hc.readStateMem16_mem hmem hmiss hbnd

/-- Extract a single `ptsTo base dq bs` resource from `regionsOwn ro` (affine weakening). -/
theorem regionsOwn_mem_elim {ro : List SepRegion} {base : BitVec 64} {dq : Dfrac}
    {bs : List (BitVec 8)} (hmem : (base, dq, bs) ∈ ro) :
    regionsOwn ro ⊢ ptsTo base dq bs := by
  induction ro with
  | nil => exact False.elim (List.not_mem_nil hmem)
  | cons hd rest ih =>
      rcases hd with ⟨a0, dq0, bs0⟩
      simp only [regionsOwn]
      rcases List.mem_cons.mp hmem with heq | htl
      · injection heq with hb hrest; injection hrest with hdq hbs
        subst hb hdq hbs
        exact sepConj_elim_left _ _
      · exact Entails.trans (sepConj_elim_right _ _) (ih htl)

/-- Duplicate any `.discarded` entry `(base, .discarded, bs) ∈ ro` out of `regionsOwn ro`
    while preserving `regionsOwn ro` intact. -/
theorem regionsOwn_dup_discarded {ro : List SepRegion} {base : BitVec 64} {bs : List (BitVec 8)}
    (hmem : (base, .discarded, bs) ∈ ro) :
    regionsOwn ro ⊢ ptsTo base .discarded bs ∗ regionsOwn ro := by
  induction ro with
  | nil => exact False.elim (List.not_mem_nil hmem)
  | cons hd rest ih =>
      rcases hd with ⟨a0, dq0, bs0⟩
      simp only [regionsOwn]
      rcases List.mem_cons.mp hmem with heq | htl
      · injection heq with hb hrest; injection hrest with hdq hbs
        subst hb hdq hbs
        exact Entails.of_eq (pers_dup_left (ptsTo base .discarded bs) (regionsOwn rest))
      · exact Entails.trans (sepConj_mono_right (ptsTo a0 dq0 bs0) (ih htl)) (by sep_perm)

/-- Focus any entry `s ∈ ro` out of `regionsOwn ro` with an exact residual frame `R` that
    recombines back into `regionsOwn ro`. -/
theorem regionsOwn_focus_mem {ro : List SepRegion} {s : SepRegion} (hmem : s ∈ ro) :
    ∃ R : SepProp,
      (regionsOwn ro ⊢ ptsTo s.1 s.2.1 s.2.2 ∗ R) ∧
      (ptsTo s.1 s.2.1 s.2.2 ∗ R ⊢ regionsOwn ro) := by
  induction ro with
  | nil => exact False.elim (List.not_mem_nil hmem)
  | cons hd rest ih =>
      rcases hd with ⟨a0, dq0, bs0⟩
      rcases List.mem_cons.mp hmem with rfl | htl
      · exact ⟨regionsOwn rest, Entails.rfl, Entails.rfl⟩
      · obtain ⟨R, hfwd, hbwd⟩ := ih htl
        refine ⟨ptsTo a0 dq0 bs0 ∗ R, ?_, ?_⟩
        · simp only [regionsOwn]
          exact Entails.trans (sepConj_mono_right (ptsTo a0 dq0 bs0) hfwd) (by sep_perm)
        · simp only [regionsOwn]
          exact Entails.trans (by sep_perm) (sepConj_mono_right (ptsTo a0 dq0 bs0) hbwd)

/-- Extract `RWRegionsDisjoint rw`, `RWRODisjoint rw (sepRegionsToMem ro)`,
    `CallerRWDisjointAlloca rw allocas ab`, `CallerRODisjointAlloca (sepRegionsToMem ro) allocas ab`,
    and `ROConsistent ro` simultaneously from `rwRegionsOwn rw ∗ regionsOwn ro ∗ allocasUninit ab allocas 0`
    while preserving full ownership. -/
theorem rwRegionsOwn_regionsOwn_allocasUninit_extract_disjoint
    (rw : List RWRegion) (ro : List SepRegion)
    (allocas : List Nat) (ab : AllocaId → BitVec 64) :
    (rwRegionsOwn rw ∗ regionsOwn ro ∗ allocasUninit ab allocas 0) ⊢
      ⌜RWRegionsDisjoint rw ∧
       RWRODisjoint rw (sepRegionsToMem ro) ∧
       CallerRWDisjointAlloca rw allocas ab ∧
       CallerRODisjointAlloca (sepRegionsToMem ro) allocas ab ∧
       ROConsistent ro⌝ ∗
        (rwRegionsOwn rw ∗ regionsOwn ro ∗ allocasUninit ab allocas 0) := by
  have hcomb : (rwRegionsOwn rw ∗ regionsOwn ro ∗ allocasUninit ab allocas 0) ⊢
      ⌜RWRegionsDisjoint rw ∧
       RWRODisjoint rw (sepRegionsToMem ro) ∧
       CallerRWDisjointAlloca rw allocas ab ∧
       CallerRODisjointAlloca (sepRegionsToMem ro) allocas ab ∧
       ROConsistent ro⌝ := by
    have h1 : (rwRegionsOwn rw ∗ regionsOwn ro ∗ allocasUninit ab allocas 0) ⊢
        ⌜RWRegionsDisjoint rw ∧ RWRODisjoint rw (sepRegionsToMem ro)⌝ := by
      have h := rwRegionsOwn_regionsOwn_extract_disjoint rw ro
      exact Entails.trans (by sep_perm)
        (Entails.trans (sepConj_elim_left _ _)
          (Entails.trans h (sepConj_elim_left _ _)))
    have h2 : (rwRegionsOwn rw ∗ regionsOwn ro ∗ allocasUninit ab allocas 0) ⊢
        ⌜CallerRWDisjointAlloca rw allocas ab⌝ :=
      Entails.trans (by sep_perm)
        (Entails.trans (sepConj_elim_left _ _)
          (rwRegionsOwn_allocasUninit_disjoint rw allocas ab))
    have h3 : (rwRegionsOwn rw ∗ regionsOwn ro ∗ allocasUninit ab allocas 0) ⊢
        ⌜CallerRODisjointAlloca (sepRegionsToMem ro) allocas ab⌝ :=
      Entails.trans (by sep_perm)
        (Entails.trans (sepConj_elim_left _ _)
          (regionsOwn_allocasUninit_disjoint ro allocas ab))
    have h4 : (rwRegionsOwn rw ∗ regionsOwn ro ∗ allocasUninit ab allocas 0) ⊢
        ⌜ROConsistent ro⌝ :=
      Entails.trans (by sep_perm)
        (Entails.trans (sepConj_elim_left _ _) (regionsOwn_roConsistent_pure ro))
    refine Entails.trans (assert_pure_left h1) ?_
    apply pure_sepConj_elim_left; intro ⟨hdRW, hdRO⟩
    refine Entails.trans (assert_pure_left h2) ?_
    apply pure_sepConj_elim_left; intro hcw
    refine Entails.trans (assert_pure_left h3) ?_
    apply pure_sepConj_elim_left; intro hco
    refine Entails.trans h4 ?_
    exact pure_elim fun hcon => pure_intro ⟨hdRW, hdRO, hcw, hco, hcon⟩
  exact assert_pure_left hcomb

/-! ## Inductive Weakest-Precondition Judgment `MProgOk` -/

/-- Precondition shape at a tail call: `pre ∗ R` when no separate stack-alloca reclamation is
    needed (`none`), or `pre ∗ reclaim ∗ R` when `some reclaim` must be reclaimed before
    transferring control to the tail callee. -/
@[expose, reducible] def tailPreWith (pre R : SepProp) : Option SepProp → SepProp
  | none => pre ∗ R
  | some reclaim => pre ∗ reclaim ∗ R

/-- Stack-alloca tail-reclaim resource for `allocas` placed at `ab`: `none` when `allocas = []`,
    `some (allocasUninit ab allocas 0)` when `allocas` is non-empty. -/
@[expose, reducible] def allocaTailReclaim (ab : AllocaId → BitVec 64) (allocas : List Nat) :
    Option SepProp :=
  match allocas with
  | [] => none
  | _ :: _ => some (allocasUninit ab allocas 0)

/-- Expected tail-call postcondition for a function with stack `allocas` and postcondition `post`:
    matches `IRFnOk`'s `tailPost` (`fun rv => post rv ∗ allocasUninit ab [] 0` when empty,
    `post` directly when non-empty). -/
@[expose, reducible] def allocaTailPost (ab : AllocaId → BitVec 64) (allocas : List Nat)
    (post : List Val → SepProp) : List Val → SepProp :=
  match allocas with
  | [] => fun rv => post rv ∗ allocasUninit ab [] 0
  | _ :: _ => post

/-- Core effect-polymorphic weakest-precondition judgment for `MProg` with explicit `tailPost` and
    `tailReclaim` parameters so structural `induction` works cleanly on arbitrary expressions. -/
inductive MProgOkCore (callees : CalleeEnv) (ro : List SepRegion)
    (tailPost : List Val → SepProp) (tailReclaim : Option SepProp) :
    {α : Type} → MProg α → List RWRegion → SepProp → (α → List RWRegion → SepProp) → Prop where
  | ret {α : Type} {a : α} {rw : List RWRegion} {P : SepProp}
      {Q : α → List RWRegion → SepProp} :
      (rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> Q a rw) →
      MProgOkCore callees ro tailPost tailReclaim (.ret a) rw P Q
  | undef64 {α : Type} {k : BitVec 64 → MProg α}
      {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp} :
      (∀ v : BitVec 64, MProgOkCore callees ro tailPost tailReclaim (k v) rw P Q) →
      MProgOkCore callees ro tailPost tailReclaim (.undef64 k) rw P Q
  | readMem {α : Type} {addr : BitVec 64} {w : MemWidth} {k : List (BitVec 8) → MProg α}
      {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
      {bs : List (BitVec 8)} :
      readStateMem (sepRegionsToMem ro) rw addr w = some bs →
      MProgOkCore callees ro tailPost tailReclaim (k bs) rw P Q →
      MProgOkCore callees ro tailPost tailReclaim (.readMem addr w k) rw P Q
  | readMemPtsTo {α : Type} {addr : BitVec 64} {w : MemWidth} {k : List (BitVec 8) → MProg α}
      {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
      {dq : Dfrac} {bs : List (BitVec 8)} :
      bs.length = w.bytes →
      (P ⊢ ptsTo addr dq bs ∗ R) →
      MProgOkCore callees ro tailPost tailReclaim (k bs) rw (ptsTo addr dq bs ∗ R) Q →
      MProgOkCore callees ro tailPost tailReclaim (.readMem addr w k) rw P Q
  | readMem16 {α : Type} {addr : BitVec 64} {k : List (BitVec 8) → MProg α}
      {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
      {bs : List (BitVec 8)} :
      readStateMem16 (sepRegionsToMem ro) rw addr = some bs →
      MProgOkCore callees ro tailPost tailReclaim (k bs) rw P Q →
      MProgOkCore callees ro tailPost tailReclaim (.readMem16 addr k) rw P Q
  | readMem16PtsTo {α : Type} {addr : BitVec 64} {k : List (BitVec 8) → MProg α}
      {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
      {dq : Dfrac} {bs : List (BitVec 8)} :
      bs.length = 16 →
      (P ⊢ ptsTo addr dq bs ∗ R) →
      MProgOkCore callees ro tailPost tailReclaim (k bs) rw (ptsTo addr dq bs ∗ R) Q →
      MProgOkCore callees ro tailPost tailReclaim (.readMem16 addr k) rw P Q
  | readMem32 {α : Type} {addr : BitVec 64} {k : List (BitVec 8) → MProg α}
      {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
      {bs : List (BitVec 8)} :
      readStateMem32 (sepRegionsToMem ro) rw addr = some bs →
      MProgOkCore callees ro tailPost tailReclaim (k bs) rw P Q →
      MProgOkCore callees ro tailPost tailReclaim (.readMem32 addr k) rw P Q
  | readMemN {α : Type} {addr : BitVec 64} {len : Nat} {k : List (BitVec 8) → MProg α}
      {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
      {bs : List (BitVec 8)} :
      readStateMemN (sepRegionsToMem ro) rw addr len = some bs →
      MProgOkCore callees ro tailPost tailReclaim (k bs) rw P Q →
      MProgOkCore callees ro tailPost tailReclaim (.readMemN addr len k) rw P Q
  | writeMem {α : Type} {addr : BitVec 64} {patch : List (BitVec 8)} {k : MProg α}
      {rw rw' : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp} :
      writeRWRegions rw addr patch = some rw' →
      MProgOkCore callees ro tailPost tailReclaim k rw' P Q →
      MProgOkCore callees ro tailPost tailReclaim (.writeMem addr patch k) rw P Q
  | readAtomic {α : Type} {addr : BitVec 64} {w : MemWidth} {k : List (BitVec 8) → MProg α}
      {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
      {bs : List (BitVec 8)} :
      w.isAligned addr = true →
      readStateMem (sepRegionsToMem ro) rw addr w = some bs →
      MProgOkCore callees ro tailPost tailReclaim (k bs) rw P Q →
      MProgOkCore callees ro tailPost tailReclaim (.readAtomic addr w k) rw P Q
  | writeAtomic {α : Type} {addr : BitVec 64} {w : MemWidth} {patch : List (BitVec 8)}
      {k : MProg α} {rw rw' : List RWRegion} {P : SepProp}
      {Q : α → List RWRegion → SepProp} :
      w.isAligned addr = true →
      patch.length = w.bytes →
      writeRWRegions rw addr patch = some rw' →
      MProgOkCore callees ro tailPost tailReclaim k rw' P Q →
      MProgOkCore callees ro tailPost tailReclaim (.writeAtomic addr w patch k) rw P Q
  | atomicRmwOp {α : Type} {op : AtomicRmwOp} {w : MemWidth} {addr val : BitVec 64}
      {k : List (BitVec 8) → MProg α} {rw rw' : List RWRegion} {P : SepProp}
      {Q : α → List RWRegion → SepProp} {oldBs : List (BitVec 8)} :
      w.isAligned addr = true →
      readRWRegions rw addr w = .hit oldBs →
      writeRWRegions rw addr (encodeAtomicRmwBytes op w oldBs (.i64 val)) = some rw' →
      MProgOkCore callees ro tailPost tailReclaim (k oldBs) rw' P Q →
      MProgOkCore callees ro tailPost tailReclaim (.atomicRmwOp op w addr val k) rw P Q
  | casOp {α : Type} {w : MemWidth} {addr cmp newVal : BitVec 64}
      {k : List (BitVec 8) → MProg α} {rw rw' : List RWRegion} {P : SepProp}
      {Q : α → List RWRegion → SepProp} {oldBs : List (BitVec 8)} :
      w.isAligned addr = true →
      readRWRegions rw addr w = .hit oldBs →
      writeRWRegions rw addr (encodeCasBytes w oldBs (.i64 cmp) (.i64 newVal)) = some rw' →
      MProgOkCore callees ro tailPost tailReclaim (k oldBs) rw' P Q →
      MProgOkCore callees ro tailPost tailReclaim (.casOp w addr cmp newVal k) rw P Q
  | stxrOp {α : Type} {w : MemWidth} {addr : BitVec 64} {patch : List (BitVec 8)}
      {k : BitVec 32 → MProg α} {rw rw' : List RWRegion} {P R : SepProp}
      {Q : α → List RWRegion → SepProp} {fuel : Nat} {oldBs : List (BitVec 8)} :
      w.isAligned addr = true →
      patch.length = w.bytes →
      readRWRegions rw addr w = .hit oldBs →
      writeRWRegions rw addr patch = some rw' →
      (P ⊢ exclFuel fuel ∗ R) →
      MProgOkCore callees ro tailPost tailReclaim (k 0#32) rw' (exclFuel fuel ∗ R) Q →
      (0 < fuel → MProgOkCore callees ro tailPost tailReclaim (k 1#32) rw (exclFuel (fuel - 1) ∗ R) Q) →
      MProgOkCore callees ro tailPost tailReclaim (.stxrOp w addr patch k) rw P Q
  | call {α : Type} {sym : SymId} {args : List Val} {rc : Nat} {k : List Val → MProg α}
      {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
      {spec : IRCallSpec} {R : SepProp}
      {rwOf : List Val → List RWRegion} {pOf : List Val → SepProp} :
      callees.hasCall sym spec →
      (rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> (spec.pre args ∗ R)) →
      (∀ rv : List Val, rv.length = rc → (∀ v ∈ rv, ∃ x : BitVec 64, v = .i64 x) →
        spec.post args rv ∗ R ⊢ |==> (rwRegionsOwn (rwOf rv) ∗ regionsOwn ro ∗ pOf rv)) →
      (∀ rv : List Val, rv.length = rc → (∀ v ∈ rv, ∃ x : BitVec 64, v = .i64 x) →
        MProgOkCore callees ro tailPost tailReclaim (k rv) (rwOf rv) (pOf rv) Q) →
      MProgOkCore callees ro tailPost tailReclaim (.call sym args rc k) rw P Q
  | callIndirect {α : Type} {target : BitVec 64} {args : List Val} {rc : Nat}
      {k : List Val → MProg α} {rw : List RWRegion} {P : SepProp}
      {Q : α → List RWRegion → SepProp} {spec : IRCallSpec} {R : SepProp}
      {rwOf : List Val → List RWRegion} {pOf : List Val → SepProp} :
      callees.hasCallAddr target spec →
      (rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> (spec.pre args ∗ R)) →
      (∀ rv : List Val, rv.length = rc → (∀ v ∈ rv, ∃ x : BitVec 64, v = .i64 x) →
        spec.post args rv ∗ R ⊢ |==> (rwRegionsOwn (rwOf rv) ∗ regionsOwn ro ∗ pOf rv)) →
      (∀ rv : List Val, rv.length = rc → (∀ v ∈ rv, ∃ x : BitVec 64, v = .i64 x) →
        MProgOkCore callees ro tailPost tailReclaim (k rv) (rwOf rv) (pOf rv) Q) →
      MProgOkCore callees ro tailPost tailReclaim (.callIndirect target args rc k) rw P Q
  | tailCall {α : Type} {sym : SymId} {args : List Val} {rw : List RWRegion}
      {P : SepProp} {Q : α → List RWRegion → SepProp}
      {spec : IRCallSpec} {R : SepProp} :
      callees.hasCall sym spec →
      (rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> tailPreWith (spec.pre args) R tailReclaim) →
      (∀ rv : List Val, spec.post args rv ∗ R ⊢ |==> tailPost rv) →
      MProgOkCore callees ro tailPost tailReclaim (.tailCall sym args) rw P Q
  | tailCallIndirect {α : Type} {target : BitVec 64} {args : List Val} {rw : List RWRegion}
      {P : SepProp} {Q : α → List RWRegion → SepProp}
      {spec : IRCallSpec} {R : SepProp} :
      callees.hasCallAddr target spec →
      (rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> tailPreWith (spec.pre args) R tailReclaim) →
      (∀ rv : List Val, spec.post args rv ∗ R ⊢ |==> tailPost rv) →
      MProgOkCore callees ro tailPost tailReclaim (.tailCallIndirect target args) rw P Q
  | callNoRet {α : Type} {sym : SymId} {args : List Val} {rw : List RWRegion}
      {P : SepProp} {Q : α → List RWRegion → SepProp}
      {spec : IRCallSpec} {R : SepProp} :
      callees.hasCall sym spec →
      (rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> (spec.pre args ∗ R)) →
      (∀ rv : List Val, spec.post args rv ⊢ ⌜False⌝) →
      MProgOkCore callees ro tailPost tailReclaim (.callNoRet sym args) rw P Q
  | bupd {α : Type} {p : MProg α} {rw rw' : List RWRegion} {P P' : SepProp}
      {Q : α → List RWRegion → SepProp} :
      (rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> (rwRegionsOwn rw' ∗ regionsOwn ro ∗ P')) →
      MProgOkCore callees ro tailPost tailReclaim p rw' P' Q →
      MProgOkCore callees ro tailPost tailReclaim p rw P Q
  | pure_left {α : Type} {p : MProg α} {rw : List RWRegion} {φ : Prop} {P : SepProp}
      {Q : α → List RWRegion → SepProp} :
      (φ → MProgOkCore callees ro tailPost tailReclaim p rw P Q) →
      MProgOkCore callees ro tailPost tailReclaim p rw (⌜φ⌝ ∗ P) Q
  | exists_left {α β : Type} {p : MProg α} {rw : List RWRegion} {Φ : β → SepProp}
      {Q : α → List RWRegion → SepProp} :
      (∀ x : β, MProgOkCore callees ro tailPost tailReclaim p rw (Φ x) Q) →
      MProgOkCore callees ro tailPost tailReclaim p rw (∃ₛ x, Φ x) Q
  | materialize_uninit {α : Type} {p : MProg α} {rw : List RWRegion} {R : SepProp}
      {Q : α → List RWRegion → SepProp} (addr : BitVec 64) (len : Nat) :
      (∀ bs : List (BitVec 8), bs.length = len →
        MProgOkCore callees ro tailPost tailReclaim p rw (ptsTo addr .full bs ∗ R) Q) →
      MProgOkCore callees ro tailPost tailReclaim p rw (ptsToUninit addr len ∗ R) Q

/-- Effect-polymorphic weakest-precondition judgment for `MProg` over callee environment `callees`,
    read-only regions `ro`, tail-call postcondition `tailPost`, current read-write regions `rw`,
    residual separation-logic frame `P`, return postcondition `Q`, and optional stack-alloca
    tail-reclaim resource `tailReclaim` (defaulting to `none`).

    Straight-line `readMem` / `readMem16` / `writeMem` steps execute purely on `(ro, rw)` with
    zero separation-logic obligations; only `call` / `callIndirect` / `tailCall` /
    `tailCallIndirect` / `callNoRet` and `ret` interface with `Carbon.SepProp`. -/
abbrev MProgOk (callees : CalleeEnv) (ro : List SepRegion)
    (tailPost : List Val → SepProp := fun _ => ⌜False⌝)
    {α : Type} (p : MProg α) (rw : List RWRegion) (P : SepProp)
    (Q : α → List RWRegion → SepProp)
    (tailReclaim : Option SepProp := none) : Prop :=
  MProgOkCore callees ro tailPost tailReclaim p rw P Q

theorem MProgOk.ret {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {a : α} {rw : List RWRegion} {P : SepProp}
    {Q : α → List RWRegion → SepProp}
    (h : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> Q a rw) :
    MProgOk callees ro tailPost (.ret a) rw P Q tailReclaim :=
  MProgOkCore.ret h

theorem MProgOk.undef64 {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {k : BitVec 64 → MProg α} {rw : List RWRegion} {P : SepProp}
    {Q : α → List RWRegion → SepProp}
    (h : ∀ v : BitVec 64, MProgOk callees ro tailPost (k v) rw P Q tailReclaim) :
    MProgOk callees ro tailPost (.undef64 k) rw P Q tailReclaim :=
  MProgOkCore.undef64 h

theorem MProgOk.readMem {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {w : MemWidth} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
    {bs : List (BitVec 8)}
    (hr : readStateMem (sepRegionsToMem ro) rw addr w = some bs)
    (hk : MProgOk callees ro tailPost (k bs) rw P Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem addr w k) rw P Q tailReclaim :=
  MProgOkCore.readMem hr hk

theorem MProgOk.readMemPtsTo {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {w : MemWidth} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {dq : Dfrac} {bs : List (BitVec 8)}
    (hlen : bs.length = w.bytes)
    (hpre : P ⊢ ptsTo addr dq bs ∗ R)
    (hk : MProgOk callees ro tailPost (k bs) rw (ptsTo addr dq bs ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem addr w k) rw P Q tailReclaim :=
  MProgOkCore.readMemPtsTo hlen hpre hk

theorem MProgOk.readMem16PtsTo {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {dq : Dfrac} {bs : List (BitVec 8)}
    (hlen : bs.length = 16)
    (hpre : P ⊢ ptsTo addr dq bs ∗ R)
    (hk : MProgOk callees ro tailPost (k bs) rw (ptsTo addr dq bs ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem16 addr k) rw P Q tailReclaim :=
  MProgOkCore.readMem16PtsTo hlen hpre hk

theorem MProgOk.readMem16 {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
    {bs : List (BitVec 8)}
    (hr : readStateMem16 (sepRegionsToMem ro) rw addr = some bs)
    (hk : MProgOk callees ro tailPost (k bs) rw P Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem16 addr k) rw P Q tailReclaim :=
  MProgOkCore.readMem16 hr hk

theorem MProgOk.readMem32 {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
    {bs : List (BitVec 8)}
    (hr : readStateMem32 (sepRegionsToMem ro) rw addr = some bs)
    (hk : MProgOk callees ro tailPost (k bs) rw P Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem32 addr k) rw P Q tailReclaim :=
  MProgOkCore.readMem32 hr hk

theorem MProgOk.readMemN {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {len : Nat} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
    {bs : List (BitVec 8)}
    (hr : readStateMemN (sepRegionsToMem ro) rw addr len = some bs)
    (hk : MProgOk callees ro tailPost (k bs) rw P Q tailReclaim) :
    MProgOk callees ro tailPost (.readMemN addr len k) rw P Q tailReclaim :=
  MProgOkCore.readMemN hr hk

theorem MProgOk.writeMem {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {patch : List (BitVec 8)} {k : MProg α}
    {rw rw' : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
    (hw : writeRWRegions rw addr patch = some rw')
    (hk : MProgOk callees ro tailPost k rw' P Q tailReclaim) :
    MProgOk callees ro tailPost (.writeMem addr patch k) rw P Q tailReclaim :=
  MProgOkCore.writeMem hw hk

theorem MProgOk.readAtomic {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {w : MemWidth} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
    {bs : List (BitVec 8)}
    (hal : w.isAligned addr = true)
    (hr : readStateMem (sepRegionsToMem ro) rw addr w = some bs)
    (hk : MProgOk callees ro tailPost (k bs) rw P Q tailReclaim) :
    MProgOk callees ro tailPost (.readAtomic addr w k) rw P Q tailReclaim :=
  MProgOkCore.readAtomic hal hr hk

theorem MProgOk.writeAtomic {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {w : MemWidth} {patch : List (BitVec 8)}
    {k : MProg α} {rw rw' : List RWRegion} {P : SepProp}
    {Q : α → List RWRegion → SepProp}
    (hal : w.isAligned addr = true)
    (hlen : patch.length = w.bytes)
    (hw : writeRWRegions rw addr patch = some rw')
    (hk : MProgOk callees ro tailPost k rw' P Q tailReclaim) :
    MProgOk callees ro tailPost (.writeAtomic addr w patch k) rw P Q tailReclaim :=
  MProgOkCore.writeAtomic hal hlen hw hk

theorem MProgOk.atomicRmwOp {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {op : AtomicRmwOp} {w : MemWidth} {addr val : BitVec 64}
    {k : List (BitVec 8) → MProg α} {rw rw' : List RWRegion} {P : SepProp}
    {Q : α → List RWRegion → SepProp} {oldBs : List (BitVec 8)}
    (hal : w.isAligned addr = true)
    (hr : readRWRegions rw addr w = .hit oldBs)
    (hw : writeRWRegions rw addr (encodeAtomicRmwBytes op w oldBs (.i64 val)) = some rw')
    (hk : MProgOk callees ro tailPost (k oldBs) rw' P Q tailReclaim) :
    MProgOk callees ro tailPost (.atomicRmwOp op w addr val k) rw P Q tailReclaim :=
  MProgOkCore.atomicRmwOp hal hr hw hk

theorem MProgOk.casOp {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {w : MemWidth} {addr cmp newVal : BitVec 64}
    {k : List (BitVec 8) → MProg α} {rw rw' : List RWRegion} {P : SepProp}
    {Q : α → List RWRegion → SepProp} {oldBs : List (BitVec 8)}
    (hal : w.isAligned addr = true)
    (hr : readRWRegions rw addr w = .hit oldBs)
    (hw : writeRWRegions rw addr (encodeCasBytes w oldBs (.i64 cmp) (.i64 newVal)) = some rw')
    (hk : MProgOk callees ro tailPost (k oldBs) rw' P Q tailReclaim) :
    MProgOk callees ro tailPost (.casOp w addr cmp newVal k) rw P Q tailReclaim :=
  MProgOkCore.casOp hal hr hw hk

theorem MProgOk.stxrOp {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {w : MemWidth} {addr : BitVec 64} {patch : List (BitVec 8)}
    {k : BitVec 32 → MProg α} {rw rw' : List RWRegion} {P R : SepProp}
    {Q : α → List RWRegion → SepProp} {fuel : Nat} {oldBs : List (BitVec 8)}
    (hal : w.isAligned addr = true)
    (hlen : patch.length = w.bytes)
    (hr : readRWRegions rw addr w = .hit oldBs)
    (hw : writeRWRegions rw addr patch = some rw')
    (hfuel : P ⊢ exclFuel fuel ∗ R)
    (hkS : MProgOk callees ro tailPost (k 0#32) rw' (exclFuel fuel ∗ R) Q tailReclaim)
    (hkF : 0 < fuel → MProgOk callees ro tailPost (k 1#32) rw (exclFuel (fuel - 1) ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.stxrOp w addr patch k) rw P Q tailReclaim :=
  MProgOkCore.stxrOp hal hlen hr hw hfuel hkS hkF

theorem MProgOk.call {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {sym : SymId} {args : List Val} {rc : Nat} {k : List Val → MProg α}
    {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
    {spec : IRCallSpec} {R : SepProp}
    {rwOf : List Val → List RWRegion} {pOf : List Val → SepProp}
    (hcall : callees.hasCall sym spec)
    (hpre : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> (spec.pre args ∗ R))
    (hpost : ∀ rv : List Val, rv.length = rc → (∀ v ∈ rv, ∃ x : BitVec 64, v = .i64 x) →
      spec.post args rv ∗ R ⊢ |==> (rwRegionsOwn (rwOf rv) ∗ regionsOwn ro ∗ pOf rv))
    (hk : ∀ rv : List Val, rv.length = rc → (∀ v ∈ rv, ∃ x : BitVec 64, v = .i64 x) →
      MProgOk callees ro tailPost (k rv) (rwOf rv) (pOf rv) Q tailReclaim) :
    MProgOk callees ro tailPost (.call sym args rc k) rw P Q tailReclaim :=
  MProgOkCore.call hcall hpre hpost hk

theorem MProgOk.callIndirect {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {target : BitVec 64} {args : List Val} {rc : Nat}
    {k : List Val → MProg α} {rw : List RWRegion} {P : SepProp}
    {Q : α → List RWRegion → SepProp} {spec : IRCallSpec} {R : SepProp}
    {rwOf : List Val → List RWRegion} {pOf : List Val → SepProp}
    (hcall : callees.hasCallAddr target spec)
    (hpre : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> (spec.pre args ∗ R))
    (hpost : ∀ rv : List Val, rv.length = rc → (∀ v ∈ rv, ∃ x : BitVec 64, v = .i64 x) →
      spec.post args rv ∗ R ⊢ |==> (rwRegionsOwn (rwOf rv) ∗ regionsOwn ro ∗ pOf rv))
    (hk : ∀ rv : List Val, rv.length = rc → (∀ v ∈ rv, ∃ x : BitVec 64, v = .i64 x) →
      MProgOk callees ro tailPost (k rv) (rwOf rv) (pOf rv) Q tailReclaim) :
    MProgOk callees ro tailPost (.callIndirect target args rc k) rw P Q tailReclaim :=
  MProgOkCore.callIndirect hcall hpre hpost hk

theorem MProgOk.tailCall {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {sym : SymId} {args : List Val} {rw : List RWRegion}
    {P : SepProp} {Q : α → List RWRegion → SepProp}
    {spec : IRCallSpec} {R : SepProp}
    (hcall : callees.hasCall sym spec)
    (hpre : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> tailPreWith (spec.pre args) R tailReclaim)
    (hret : ∀ rv : List Val, spec.post args rv ∗ R ⊢ |==> tailPost rv) :
    MProgOk callees ro tailPost (.tailCall sym args) rw P Q tailReclaim :=
  MProgOkCore.tailCall hcall hpre hret

theorem MProgOk.tailCallIndirect {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {target : BitVec 64} {args : List Val} {rw : List RWRegion}
    {P : SepProp} {Q : α → List RWRegion → SepProp}
    {spec : IRCallSpec} {R : SepProp}
    (hcall : callees.hasCallAddr target spec)
    (hpre : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> tailPreWith (spec.pre args) R tailReclaim)
    (hret : ∀ rv : List Val, spec.post args rv ∗ R ⊢ |==> tailPost rv) :
    MProgOk callees ro tailPost (.tailCallIndirect target args) rw P Q tailReclaim :=
  MProgOkCore.tailCallIndirect hcall hpre hret

theorem MProgOk.callNoRet {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {sym : SymId} {args : List Val} {rw : List RWRegion}
    {P : SepProp} {Q : α → List RWRegion → SepProp}
    {spec : IRCallSpec} {R : SepProp}
    (hcall : callees.hasCall sym spec)
    (hpre : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> (spec.pre args ∗ R))
    (hfalse : ∀ rv : List Val, spec.post args rv ⊢ ⌜False⌝) :
    MProgOk callees ro tailPost (.callNoRet sym args) rw P Q tailReclaim :=
  MProgOkCore.callNoRet hcall hpre hfalse

theorem MProgOk.bupd {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {rw rw' : List RWRegion} {P P' : SepProp}
    {Q : α → List RWRegion → SepProp}
    (hupd : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> (rwRegionsOwn rw' ∗ regionsOwn ro ∗ P'))
    (hok : MProgOk callees ro tailPost p rw' P' Q tailReclaim) :
    MProgOk callees ro tailPost p rw P Q tailReclaim :=
  MProgOkCore.bupd hupd hok

theorem MProgOk.pure_left {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {rw : List RWRegion} {φ : Prop} {P : SepProp}
    {Q : α → List RWRegion → SepProp}
    (h : φ → MProgOk callees ro tailPost p rw P Q tailReclaim) :
    MProgOk callees ro tailPost p rw (⌜φ⌝ ∗ P) Q tailReclaim :=
  MProgOkCore.pure_left h

theorem MProgOk.exists_left {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α β : Type} {p : MProg α} {rw : List RWRegion} {Φ : β → SepProp}
    {Q : α → List RWRegion → SepProp}
    (h : ∀ x : β, MProgOk callees ro tailPost p rw (Φ x) Q tailReclaim) :
    MProgOk callees ro tailPost p rw (∃ₛ x, Φ x) Q tailReclaim :=
  MProgOkCore.exists_left h

/-- Materialize `ptsToUninit addr len` into `ptsTo addr .full bs` (`bs.length = len`) inside
    `MProgOk`, preserving residual frame `R`. -/
theorem MProgOk.materialize_uninit {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {rw : List RWRegion} {R : SepProp}
    {Q : α → List RWRegion → SepProp}
    (addr : BitVec 64) (len : Nat)
    (h : ∀ bs : List (BitVec 8), bs.length = len →
      MProgOk callees ro tailPost p rw (ptsTo addr .full bs ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost p rw (ptsToUninit addr len ∗ R) Q tailReclaim :=
  MProgOkCore.materialize_uninit addr len h

/-! ## Derived Structural, Composition, & Ergonomic Rules -/

private theorem bupd_entails_trans {A B C : SepProp}
    (h1 : A ⊢ |==> B) (h2 : B ⊢ |==> C) : A ⊢ |==> C :=
  Entails.trans h1 (Entails.trans (bupd_mono h2) (Entails.of_eq (bupd_trans C)))

/-- Precondition basic-update rule on the residual frame `P`. -/
theorem MProgOk.bupd_pre {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {rw : List RWRegion}
    {P P' : SepProp} {Q : α → List RWRegion → SepProp}
    (hupd : P ⊢ |==> P')
    (hok : MProgOk callees ro tailPost p rw P' Q tailReclaim) :
    MProgOk callees ro tailPost p rw P Q tailReclaim :=
  .bupd
    (Entails.trans (sepConj_mono_right (rwRegionsOwn rw) (sepConj_mono_right (regionsOwn ro) hupd))
      (Entails.trans (sepConj_mono_right (rwRegionsOwn rw) (bupd_frame_l _ _))
        (bupd_frame_l _ _)))
    hok

/-- Precondition consequence rule on the residual frame `P`. -/
theorem MProgOk.conseq_pre {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {rw : List RWRegion}
    {P P' : SepProp} {Q : α → List RWRegion → SepProp}
    (hpre : P ⊢ P')
    (hok : MProgOk callees ro tailPost p rw P' Q tailReclaim) :
    MProgOk callees ro tailPost p rw P Q tailReclaim :=
  MProgOk.bupd_pre (Entails.trans hpre (bupd_intro P')) hok

/-- Alias for `MProgOk.conseq_pre`: precondition monotonicity on the residual frame `P`. -/
theorem MProgOk.mono_pre {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {rw : List RWRegion}
    {P P' : SepProp} {Q : α → List RWRegion → SepProp}
    (hpre : P ⊢ P')
    (hok : MProgOk callees ro tailPost p rw P' Q tailReclaim) :
    MProgOk callees ro tailPost p rw P Q tailReclaim :=
  MProgOk.conseq_pre hpre hok

/-- Full precondition consequence rule over `rwRegionsOwn rw ∗ regionsOwn ro ∗ P` (without `|==>`). -/
theorem MProgOk.mono_pre_full {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {rw rw' : List RWRegion}
    {P P' : SepProp} {Q : α → List RWRegion → SepProp}
    (hpre : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ rwRegionsOwn rw' ∗ regionsOwn ro ∗ P')
    (hok : MProgOk callees ro tailPost p rw' P' Q tailReclaim) :
    MProgOk callees ro tailPost p rw P Q tailReclaim :=
  MProgOk.bupd (Entails.trans hpre (bupd_intro _)) hok

/-- Materialize `ptsToUninit addr len` from any residual frame `P ⊢ ptsToUninit addr len ∗ R`
    inside `MProgOk`. -/
theorem MProgOk.materialize_uninit_pre {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {rw : List RWRegion} {P R : SepProp}
    {Q : α → List RWRegion → SepProp}
    (addr : BitVec 64) (len : Nat)
    (hent : P ⊢ ptsToUninit addr len ∗ R)
    (h : ∀ bs : List (BitVec 8), bs.length = len →
      MProgOk callees ro tailPost p rw (ptsTo addr .full bs ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost p rw P Q tailReclaim :=
  MProgOk.conseq_pre hent (MProgOk.materialize_uninit addr len h)

/-- Materialize `allocasUninit ab allocas idx` from the residual frame of `MProgOk` into
    initialized `RWRegion.init` buffers prepended to `rw`. -/
theorem MProgOk.materialize_allocasFrom {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {ab : AllocaId → BitVec 64}
    {rw : List RWRegion} {R : SepProp} {Q : α → List RWRegion → SepProp} :
    ∀ (allocas : List Nat) (idx : Nat),
      (∀ bss : List (List (BitVec 8)), AllocasBytesMatch allocas bss →
        MProgOk callees ro tailPost p (allocasInitToRWRegions ab bss idx ++ rw) R Q tailReclaim) →
      MProgOk callees ro tailPost p rw (allocasUninit ab allocas idx ∗ R) Q tailReclaim
  | [], _, h => MProgOk.conseq_pre (by simp only [allocasUninit, emp_sepConj]; exact Entails.rfl) (h [] trivial)
  | sz :: rest, idx, h => by
      simp only [allocasUninit]
      refine MProgOk.materialize_uninit_pre (ab idx) sz (by sep_perm) fun bs hbs => ?_
      refine MProgOk.conseq_pre (P' := allocasUninit ab rest (idx + 1) ∗ (ptsTo (ab idx) .full bs ∗ R))
        (by sep_perm)
        (MProgOk.materialize_allocasFrom rest (idx + 1) fun bss hbss => ?_)
      refine MProgOk.mono_pre_full ?_ (h (bs :: bss) ⟨hbs, hbss⟩)
      simp only [allocasInitToRWRegions, List.cons_append, rwRegionsOwn, RWRegion.init]
      exact Entails.trans (by sep_perm)
        (Entails.trans (sepConj_mono_left _ (ptsTo_to_rwBytesOwn (ab idx) bs)) (by sep_perm))

/-- Materialize `allocasUninit ab allocas 0` from the residual frame of `MProgOk` into
    initialized `RWRegion.init` buffers prepended to `rw`. -/
theorem MProgOk.materialize_allocas {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {ab : AllocaId → BitVec 64}
    {rw : List RWRegion} {R : SepProp} {Q : α → List RWRegion → SepProp}
    (allocas : List Nat)
    (h : ∀ bss : List (List (BitVec 8)), AllocasBytesMatch allocas bss →
      MProgOk callees ro tailPost p (allocasInitToRWRegions ab bss 0 ++ rw) R Q tailReclaim) :
    MProgOk callees ro tailPost p rw (allocasUninit ab allocas 0 ∗ R) Q tailReclaim :=
  MProgOk.materialize_allocasFrom allocas 0 h

/-- Extract a pure fact `φ` entailed by `rwRegionsOwn rw ∗ regionsOwn ro ∗ P` without consuming
    any ownership. -/
theorem MProgOk.assert_pure {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {rw : List RWRegion} {P : SepProp}
    {Q : α → List RWRegion → SepProp} {φ : Prop}
    (hφ : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ ⌜φ⌝)
    (hok : φ → MProgOk callees ro tailPost p rw P Q tailReclaim) :
    MProgOk callees ro tailPost p rw P Q tailReclaim := by
  refine .bupd ?_ (.pure_left hok)
  exact Entails.trans (assert_pure_left hφ)
    (Entails.trans (by sep_perm) (bupd_intro _))

/-- Extract `CallerRWDisjointAlloca (rw.drop allocas.length) allocas ab` inside `MProgOk`
    whenever the leading regions of `rw` match `allocas` at `ab`. -/
theorem MProgOk.extract_caller_rw_disjoint {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {ab : AllocaId → BitVec 64} {allocas : List Nat}
    {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
    (hmatch : AllocaRegionsMatch ab allocas rw)
    (hok : CallerRWDisjointAlloca (rw.drop allocas.length) allocas ab →
      MProgOk callees ro tailPost p rw P Q tailReclaim) :
    MProgOk callees ro tailPost p rw P Q tailReclaim :=
  MProgOk.assert_pure
    (Entails.trans (sepConj_elim_left _ _) (rwRegionsOwn_caller_disjoint_alloca hmatch))
    hok

/-- Extract `CallerRWDisjointAlloca callerRW allocas ab` at entry when `rw` is
    `allocasToRWRegions ab allocas 0 ++ callerRW`. -/
theorem MProgOk.extract_caller_rw_disjoint_append {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {ab : AllocaId → BitVec 64} {allocas : List Nat}
    {callerRW : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
    (hok : CallerRWDisjointAlloca callerRW allocas ab →
      MProgOk callees ro tailPost p
        (allocasToRWRegions ab allocas 0 ++ callerRW) P Q tailReclaim) :
    MProgOk callees ro tailPost p
      (allocasToRWRegions ab allocas 0 ++ callerRW) P Q tailReclaim := by
  refine MProgOk.extract_caller_rw_disjoint
    (AllocaRegionsMatch_allocasToRWRegions ab allocas callerRW) fun hdisj => ?_
  have hdrop : (allocasToRWRegions ab allocas 0 ++ callerRW).drop allocas.length = callerRW := by
    rw [← allocasToRWRegions_length ab allocas 0, List.drop_left]
  rw [hdrop] at hdisj
  exact hok hdisj

/-- Extract `CallerRWDisjointAlloca callerRW allocas ab` at entry when `rw` is
    `allocasInitToRWRegions ab bss 0 ++ callerRW` with `AllocasBytesMatch allocas bss`. -/
theorem MProgOk.extract_caller_rw_disjoint_init_append {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {ab : AllocaId → BitVec 64} {allocas : List Nat}
    {bss : List (List (BitVec 8))} {callerRW : List RWRegion} {P : SepProp}
    {Q : α → List RWRegion → SepProp}
    (hm : AllocasBytesMatch allocas bss)
    (hok : CallerRWDisjointAlloca callerRW allocas ab →
      MProgOk callees ro tailPost p
        (allocasInitToRWRegions ab bss 0 ++ callerRW) P Q tailReclaim) :
    MProgOk callees ro tailPost p
      (allocasInitToRWRegions ab bss 0 ++ callerRW) P Q tailReclaim := by
  refine MProgOk.extract_caller_rw_disjoint
    (AllocaRegionsMatch_allocasInitToRWRegions ab callerRW hm) fun hdisj => ?_
  have hlen : (allocasInitToRWRegions ab bss 0).length = allocas.length := by
    rw [allocasInitToRWRegions_length, hm.length_eq]
  have hdrop : (allocasInitToRWRegions ab bss 0 ++ callerRW).drop allocas.length = callerRW := by
    rw [← hlen, List.drop_left]
  rw [hdrop] at hdisj
  exact hok hdisj

/-- Extract `ROConsistent ro` into the local context of an `MProgOk` proof without consuming
    any ownership. -/
theorem MProgOk.extract_ro_consistent {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {rw : List RWRegion} {P : SepProp}
    {Q : α → List RWRegion → SepProp}
    (hk : ROConsistent ro → MProgOk callees ro tailPost p rw P Q tailReclaim) :
    MProgOk callees ro tailPost p rw P Q tailReclaim :=
  MProgOk.assert_pure
    (Entails.trans (by sep_perm : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢
        regionsOwn ro ∗ (rwRegionsOwn rw ∗ P))
      (Entails.trans (sepConj_elim_left _ _) (regionsOwn_roConsistent_pure ro)))
    hk

/-- Extract `RWRegionsDisjoint rw`, `RWRODisjoint rw (sepRegionsToMem ro)`, and `ROConsistent ro`
    simultaneously into the local context of an `MProgOk` proof without consuming any ownership. -/
theorem MProgOk.extract_disjoint {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {rw : List RWRegion} {P : SepProp}
    {Q : α → List RWRegion → SepProp}
    (hk : RWRegionsDisjoint rw → RWRODisjoint rw (sepRegionsToMem ro) → ROConsistent ro →
      MProgOk callees ro tailPost p rw P Q tailReclaim) :
    MProgOk callees ro tailPost p rw P Q tailReclaim :=
  MProgOk.assert_pure
    (Entails.trans (by sep_perm : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢
        (rwRegionsOwn rw ∗ regionsOwn ro) ∗ P)
      (Entails.trans (sepConj_elim_left _ _)
        (Entails.trans (rwRegionsOwn_regionsOwn_extract_disjoint rw ro)
          (sepConj_elim_left _ _))))
    fun ⟨hdRW, hdRO⟩ => MProgOk.extract_ro_consistent fun hcon => hk hdRW hdRO hcon

/-- Extract the arbitrary-width `readStateMem` evaluation law for all regions in `ro` directly
    into the local context of an `MProgOk` proof without consuming any ownership. -/
theorem MProgOk.extract_ro_readStateMem {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {rw : List RWRegion} {P : SepProp}
    {Q : α → List RWRegion → SepProp}
    (hk : (∀ base dq bs, (base, dq, bs) ∈ ro →
        ∀ (addr : BitVec 64) (w : MemWidth),
          (addr - base).toNat + w.bytes ≤ bs.length →
          readStateMem (sepRegionsToMem ro) rw addr w =
            some (Carbon.Pure.readSlice bs (addr - base).toNat w.bytes)) →
      MProgOk callees ro tailPost p rw P Q tailReclaim) :
    MProgOk callees ro tailPost p rw P Q tailReclaim :=
  MProgOk.assert_pure
    (Entails.trans (by sep_perm : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢
        (rwRegionsOwn rw ∗ regionsOwn ro) ∗ P)
      (Entails.trans (sepConj_elim_left _ _) (rwRegionsOwn_regionsOwn_readStateMem rw ro)))
    hk

/-- Full consequence rule for `MProgOk` (strengthening `P`, weakening `Q` up to `|==>`, and
    weakening `tailPost`). -/
theorem MProgOk.conseq {callees : CalleeEnv} {ro : List SepRegion}
    {tail1 tail2 : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {rw : List RWRegion}
    {P1 P2 : SepProp} {Q1 Q2 : α → List RWRegion → SepProp}
    (hpre : P1 ⊢ P2)
    (hpost : ∀ a rw', Q1 a rw' ⊢ |==> Q2 a rw')
    (htail : ∀ rv, tail1 rv ⊢ tail2 rv)
    (hok : MProgOk callees ro tail1 p rw P2 Q1 tailReclaim) :
    MProgOk callees ro tail2 p rw P1 Q2 tailReclaim := by
  apply MProgOk.conseq_pre hpre
  clear hpre P1
  induction hok with
  | ret h => exact .ret (bupd_entails_trans h (hpost _ _))
  | undef64 _ ih => exact .undef64 fun v => ih v hpost
  | readMem hr _ ih => exact .readMem hr (ih hpost)
  | readMemPtsTo hlen hpre' _ ih => exact .readMemPtsTo hlen hpre' (ih hpost)
  | readMem16 hr _ ih => exact .readMem16 hr (ih hpost)
  | readMem16PtsTo hlen hpre' _ ih => exact .readMem16PtsTo hlen hpre' (ih hpost)
  | readMem32 hr _ ih => exact .readMem32 hr (ih hpost)
  | readMemN hr _ ih => exact .readMemN hr (ih hpost)
  | writeMem hw _ ih => exact .writeMem hw (ih hpost)
  | readAtomic hal hr _ ih => exact .readAtomic hal hr (ih hpost)
  | writeAtomic hal hlen hw _ ih => exact .writeAtomic hal hlen hw (ih hpost)
  | atomicRmwOp hal hr hw _ ih => exact .atomicRmwOp hal hr hw (ih hpost)
  | casOp hal hr hw _ ih => exact .casOp hal hr hw (ih hpost)
  | stxrOp hal hlen hr hw hfuel _ _ ihS ihF =>
      exact .stxrOp hal hlen hr hw hfuel (ihS hpost) (fun hpos => ihF hpos hpost)
  | call hcall hpre' hpost' _ ih =>
      exact .call hcall hpre' hpost' fun rv hlen hvals => ih rv hlen hvals hpost
  | callIndirect hcall hpre' hpost' _ ih =>
      exact .callIndirect hcall hpre' hpost' fun rv hlen hvals => ih rv hlen hvals hpost
  | tailCall hcall hpre' hret =>
      exact .tailCall hcall hpre' fun rv => Entails.trans (hret rv) (bupd_mono (htail rv))
  | tailCallIndirect hcall hpre' hret =>
      exact .tailCallIndirect hcall hpre' fun rv => Entails.trans (hret rv) (bupd_mono (htail rv))
  | callNoRet hcall hpre' hfalse =>
      exact .callNoRet hcall hpre' hfalse
  | bupd hupd _ ih => exact .bupd hupd (ih hpost)
  | pure_left _ ih => exact .pure_left fun hφ => ih hφ hpost
  | exists_left _ ih => exact .exists_left fun x => ih x hpost
  | materialize_uninit addr len _ ih =>
      exact .materialize_uninit addr len fun bs hbs => ih bs hbs hpost

/-- Postcondition monotonicity rule for `MProgOk` (up to `|==>`). -/
theorem MProgOk.mono_post {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {rw : List RWRegion}
    {P : SepProp} {Q1 Q2 : α → List RWRegion → SepProp}
    (hpost : ∀ a rw', Q1 a rw' ⊢ |==> Q2 a rw')
    (hok : MProgOk callees ro tailPost p rw P Q1 tailReclaim) :
    MProgOk callees ro tailPost p rw P Q2 tailReclaim :=
  MProgOk.conseq Entails.rfl hpost (fun _ => Entails.rfl) hok

/-- Monadic bind composition rule for `MProgOk`. -/
theorem MProgOk.bind {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α β : Type} {p : MProg α} {f : α → MProg β}
    {rw : List RWRegion} {P : SepProp}
    {Q1 : α → List RWRegion → SepProp} {Q2 : β → List RWRegion → SepProp}
    (hp : MProgOk callees ro tailPost p rw P
      (fun a rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ Q1 a rw') tailReclaim)
    (hk : ∀ a rw', MProgOk callees ro tailPost (f a) rw' (Q1 a rw') Q2 tailReclaim) :
    MProgOk callees ro tailPost (p.bind f) rw P Q2 tailReclaim := by
  generalize hQ : (fun a rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ Q1 a rw') = Qmid at hp
  induction hp with
  | ret h =>
      subst hQ
      exact .bupd h (hk _ _)
  | undef64 _ ih =>
      exact .undef64 fun v => ih v hQ
  | readMem hr _ ih =>
      exact .readMem hr (ih hQ)
  | readMemPtsTo hlen hpre' _ ih =>
      exact .readMemPtsTo hlen hpre' (ih hQ)
  | readMem16 hr _ ih =>
      exact .readMem16 hr (ih hQ)
  | readMem16PtsTo hlen hpre' _ ih =>
      exact .readMem16PtsTo hlen hpre' (ih hQ)
  | readMem32 hr _ ih =>
      exact .readMem32 hr (ih hQ)
  | readMemN hr _ ih =>
      exact .readMemN hr (ih hQ)
  | writeMem hw _ ih =>
      exact .writeMem hw (ih hQ)
  | readAtomic hal hr _ ih =>
      exact .readAtomic hal hr (ih hQ)
  | writeAtomic hal hlen hw _ ih =>
      exact .writeAtomic hal hlen hw (ih hQ)
  | atomicRmwOp hal hr hw _ ih =>
      exact .atomicRmwOp hal hr hw (ih hQ)
  | casOp hal hr hw _ ih =>
      exact .casOp hal hr hw (ih hQ)
  | stxrOp hal hlen hr hw hfuel _ _ ihS ihF =>
      exact .stxrOp hal hlen hr hw hfuel (ihS hQ) (fun hpos => ihF hpos hQ)
  | call hcall hpre hpost _ ih =>
      exact .call hcall hpre hpost fun rv hlen hvals => ih rv hlen hvals hQ
  | callIndirect hcall hpre hpost _ ih =>
      exact .callIndirect hcall hpre hpost fun rv hlen hvals => ih rv hlen hvals hQ
  | tailCall hcall hpre hret =>
      exact .tailCall hcall hpre hret
  | tailCallIndirect hcall hpre hret =>
      exact .tailCallIndirect hcall hpre hret
  | callNoRet hcall hpre hfalse =>
      exact .callNoRet hcall hpre hfalse
  | bupd hupd _ ih =>
      exact .bupd hupd (ih hQ)
  | pure_left _ ih =>
      exact .pure_left fun hφ => ih hφ hQ
  | exists_left _ ih =>
      exact .exists_left fun x => ih x hQ
  | materialize_uninit addr len _ ih =>
      exact .materialize_uninit addr len fun bs hbs => ih bs hbs hQ

/-- Frame rule for `MProgOk`: an arbitrary `F : SepProp` can be framed across any `MProgOk`. -/
theorem MProgOk.frame {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {rw : List RWRegion}
    {P : SepProp} {Q : α → List RWRegion → SepProp} (F : SepProp)
    (hok : MProgOk callees ro tailPost p rw P Q tailReclaim) :
    MProgOk callees ro (fun rv => tailPost rv ∗ F) p rw (P ∗ F)
      (fun a rw' => Q a rw' ∗ F) tailReclaim := by
  induction hok with
  | ret h =>
      refine .ret ?_
      exact Entails.trans (by sep_perm)
        (Entails.trans (sepConj_mono_left F h) (bupd_frame_r _ _))
  | undef64 _ ih => exact .undef64 ih
  | readMem hr _ ih => exact .readMem hr ih
  | readMemPtsTo hlen hpre' _ ih =>
      exact .readMemPtsTo hlen
        (Entails.trans (sepConj_mono_left F hpre') (Entails.of_eq (sepConj_assoc _ _ _)))
        (.conseq_pre (Entails.of_eq (sepConj_assoc _ _ _).symm) ih)
  | readMem16 hr _ ih => exact .readMem16 hr ih
  | readMem16PtsTo hlen hpre' _ ih =>
      exact .readMem16PtsTo hlen
        (Entails.trans (sepConj_mono_left F hpre') (Entails.of_eq (sepConj_assoc _ _ _)))
        (.conseq_pre (Entails.of_eq (sepConj_assoc _ _ _).symm) ih)
  | readMem32 hr _ ih => exact .readMem32 hr ih
  | readMemN hr _ ih => exact .readMemN hr ih
  | writeMem hw _ ih => exact .writeMem hw ih
  | readAtomic hal hr _ ih => exact .readAtomic hal hr ih
  | writeAtomic hal hlen hw _ ih => exact .writeAtomic hal hlen hw ih
  | atomicRmwOp hal hr hw _ ih => exact .atomicRmwOp hal hr hw ih
  | casOp hal hr hw _ ih => exact .casOp hal hr hw ih
  | stxrOp hal hlen hr hw hfuel _ _ ihS ihF =>
      exact .stxrOp hal hlen hr hw
        (Entails.trans (sepConj_mono_left F hfuel) (by sep_perm))
        (.conseq_pre (by sep_perm) ihS)
        (fun hpos => .conseq_pre (by sep_perm) (ihF hpos))
  | call hcall hpre hpost _ ih =>
      exact .call hcall
        (Entails.trans (by sep_perm)
          (Entails.trans (sepConj_mono_left F hpre)
            (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm)))))
        (fun rv hlen hvals =>
          Entails.trans (by sep_perm)
            (Entails.trans (sepConj_mono_left F (hpost rv hlen hvals))
              (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm)))))
        ih
  | callIndirect hcall hpre hpost _ ih =>
      exact .callIndirect hcall
        (Entails.trans (by sep_perm)
          (Entails.trans (sepConj_mono_left F hpre)
            (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm)))))
        (fun rv hlen hvals =>
          Entails.trans (by sep_perm)
            (Entails.trans (sepConj_mono_left F (hpost rv hlen hvals))
              (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm)))))
        ih
  | @tailCall _ _ _ _ _ _ R hcall hpre hret =>
      exact .tailCall (R := R ∗ F) hcall
        (Entails.trans (by sep_perm)
          (Entails.trans (sepConj_mono_left F hpre)
            (Entails.trans (bupd_frame_r _ _)
              (bupd_mono (by cases tailReclaim <;> (simp only [tailPreWith]; sep_perm))))))
        (fun rv => Entails.trans (by sep_perm) (Entails.trans (sepConj_mono_left F (hret rv)) (bupd_frame_r _ _)))
  | @tailCallIndirect _ _ _ _ _ _ R hcall hpre hret =>
      exact .tailCallIndirect (R := R ∗ F) hcall
        (Entails.trans (by sep_perm)
          (Entails.trans (sepConj_mono_left F hpre)
            (Entails.trans (bupd_frame_r _ _)
              (bupd_mono (by cases tailReclaim <;> (simp only [tailPreWith]; sep_perm))))))
        (fun rv => Entails.trans (by sep_perm) (Entails.trans (sepConj_mono_left F (hret rv)) (bupd_frame_r _ _)))
  | callNoRet hcall hpre hfalse =>
      exact .callNoRet hcall
        (Entails.trans (by sep_perm)
          (Entails.trans (sepConj_mono_left F hpre)
            (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm)))))
        hfalse
  | bupd hupd _ ih =>
      refine .bupd ?_ ih
      exact Entails.trans (by sep_perm)
        (Entails.trans (sepConj_mono_left F hupd)
          (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm))))
  | pure_left _ ih =>
      refine .conseq_pre (by sep_perm) (.pure_left ih)
  | exists_left _ ih =>
      refine .conseq_pre (Entails.of_eq (sepExists_sepConj_left _ _)) (.exists_left ih)
  | materialize_uninit addr len _ ih =>
      refine .conseq_pre (by sep_perm)
        (.materialize_uninit addr len fun bs hbs =>
          .conseq_pre (by sep_perm) (ih bs hbs))

/-- Lift any successful call-free `evalMProgPure` run directly into `MProgOk` with zero
    intermediate separation logic. -/
theorem MProgOk.of_evalMProgPure {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α}
    {rw rw' : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp} {a : α}
    (heval : evalMProgPure (sepRegionsToMem ro) p rw = some (a, rw'))
    (hpost : rwRegionsOwn rw' ∗ regionsOwn ro ∗ P ⊢ |==> Q a rw') :
    MProgOk callees ro tailPost p rw P Q tailReclaim := by
  induction p generalizing rw with
  | ret x =>
      simp only [evalMProgPure, Option.some.injEq, Prod.mk.injEq] at heval
      rcases heval with ⟨rfl, rfl⟩
      exact .ret hpost
  | fail => simp [evalMProgPure] at heval
  | undef64 _ _ => simp [evalMProgPure] at heval
  | readMem addr w k ih =>
      simp only [evalMProgPure] at heval
      cases hr : readStateMem (sepRegionsToMem ro) rw addr w with
      | none => simp [hr] at heval
      | some bs =>
          simp only [hr] at heval
          exact .readMem hr (ih bs heval)
  | readMem16 addr k ih =>
      simp only [evalMProgPure] at heval
      cases hr : readStateMem16 (sepRegionsToMem ro) rw addr with
      | none => simp [hr] at heval
      | some bs =>
          simp only [hr] at heval
          exact .readMem16 hr (ih bs heval)
  | readMem32 addr k ih =>
      simp only [evalMProgPure] at heval
      cases hr : readStateMem32 (sepRegionsToMem ro) rw addr with
      | none => simp [hr] at heval
      | some bs =>
          simp only [hr] at heval
          exact .readMem32 hr (ih bs heval)
  | readMemN addr len k ih =>
      simp only [evalMProgPure] at heval
      cases hr : readStateMemN (sepRegionsToMem ro) rw addr len with
      | none => simp [hr] at heval
      | some bs =>
          simp only [hr] at heval
          exact .readMemN hr (ih bs heval)
  | writeMem addr patch k ih =>
      simp only [evalMProgPure] at heval
      cases hw : writeRWRegions rw addr patch with
      | none => simp [hw] at heval
      | some rw1 =>
          simp only [hw] at heval
          exact .writeMem hw (ih heval)
  | readAtomic addr w k ih =>
      simp only [evalMProgPure] at heval
      cases hal : w.isAligned addr with
      | false => simp [hal] at heval
      | true =>
          simp only [hal, ↓reduceIte] at heval
          cases hr : readStateMem (sepRegionsToMem ro) rw addr w with
          | none => simp [hr] at heval
          | some bs =>
              simp only [hr] at heval
              exact .readAtomic hal hr (ih bs heval)
  | writeAtomic addr w patch k ih =>
      simp only [evalMProgPure] at heval
      cases hcond : (w.isAligned addr && patch.length == w.bytes) with
      | false => simp [hcond] at heval
      | true =>
          simp only [hcond, ↓reduceIte] at heval
          have hpair := Bool.and_eq_true_iff.mp hcond
          have hal : w.isAligned addr = true := hpair.1
          have hlen : patch.length = w.bytes := beq_iff_eq.mp hpair.2
          cases hw : writeRWRegions rw addr patch with
          | none => simp [hw] at heval
          | some rw1 =>
              simp only [hw] at heval
              exact .writeAtomic hal hlen hw (ih heval)
  | atomicRmwOp op w addr val k ih =>
      simp only [evalMProgPure] at heval
      cases hal : w.isAligned addr with
      | false => simp [hal] at heval
      | true =>
          simp only [hal, ↓reduceIte] at heval
          cases hr : readRWRegions rw addr w with
          | uninit => simp [hr] at heval
          | miss => simp [hr] at heval
          | hit oldBs =>
              simp only [hr] at heval
              cases hw : writeRWRegions rw addr (encodeAtomicRmwBytes op w oldBs (.i64 val)) with
              | none => simp [hw] at heval
              | some rw1 =>
                  simp only [hw] at heval
                  exact .atomicRmwOp hal hr hw (ih oldBs heval)
  | casOp w addr cmp newVal k ih =>
      simp only [evalMProgPure] at heval
      cases hal : w.isAligned addr with
      | false => simp [hal] at heval
      | true =>
          simp only [hal, ↓reduceIte] at heval
          cases hr : readRWRegions rw addr w with
          | uninit => simp [hr] at heval
          | miss => simp [hr] at heval
          | hit oldBs =>
              simp only [hr] at heval
              cases hw : writeRWRegions rw addr (encodeCasBytes w oldBs (.i64 cmp) (.i64 newVal)) with
              | none => simp [hw] at heval
              | some rw1 =>
                  simp only [hw] at heval
                  exact .casOp hal hr hw (ih oldBs heval)
  | stxrOp _ _ _ _ _ => simp [evalMProgPure] at heval
  | call _ _ _ _ => simp [evalMProgPure] at heval
  | callIndirect _ _ _ _ => simp [evalMProgPure] at heval
  | tailCall _ _ => simp [evalMProgPure] at heval
  | tailCallIndirect _ _ => simp [evalMProgPure] at heval
  | callNoRet _ _ => simp [evalMProgPure] at heval

/-! ## Transient Single-Region `ptsTo` / `ptsToU64` / `ptsToUninit` & Call-Bind Combinators -/

private theorem readStateMem_head_exact (ro : List ReadRegion) (rw : List RWRegion)
    (addr : BitVec 64) (w : MemWidth) (bs : List (BitVec 8))
    (hlen : bs.length = w.bytes) :
    readStateMem ro (RWRegion.init addr bs :: rw) addr w = some bs := by
  have htake : (bs.map some).take w.bytes = bs.map some :=
    List.take_of_length_le (by simp [hlen])
  simp only [readStateMem, readRWRegions, RWRegion.init, BitVec.sub_self, BitVec.toNat_zero,
    Nat.zero_add, List.length_map, hlen, Nat.le_refl, decide_true, ↓reduceIte,
    readOptSlice, List.drop_zero, htake, readOptBytes_map_some]

private theorem readStateMem16_head_exact (ro : List ReadRegion) (rw : List RWRegion)
    (addr : BitVec 64) (bs : List (BitVec 8)) (hlen : bs.length = 16) :
    readStateMem16 ro (RWRegion.init addr bs :: rw) addr = some bs := by
  have htake : (bs.map some).take 16 = bs.map some :=
    List.take_of_length_le (by simp [hlen])
  simp only [readStateMem16, readRWRegions16, RWRegion.init, BitVec.sub_self, BitVec.toNat_zero,
    Nat.zero_add, List.length_map, hlen, Nat.le_refl, decide_true, ↓reduceIte,
    readOptSlice, List.drop_zero, htake, readOptBytes_map_some]

private theorem writeRWRegions_head_exact (rw : List RWRegion)
    (addr : BitVec 64) (obs : List (Option (BitVec 8))) (patch : List (BitVec 8))
    (hlen : patch.length = obs.length) :
    writeRWRegions ((addr, obs) :: rw) addr patch = some (RWRegion.init addr patch :: rw) := by
  have hdrop : obs.drop (patch.map some).length = [] :=
    List.drop_eq_nil_of_le (by simp [hlen])
  simp only [writeRWRegions, RWRegion.init, BitVec.sub_self, BitVec.toNat_zero,
    Nat.zero_add, hlen, Nat.le_refl, decide_true, ↓reduceIte,
    writeOptSlice, List.take_zero, List.nil_append, hdrop, List.append_nil]

/-- Step `MProg.load` / `MProg.readMem` directly from a transient `ptsTo addr .full bs` resource
    in the residual frame `P`, keeping `rw` (e.g. `rw = []`) unchanged without pairwise `noOverlap`
    plumbing. -/
theorem mprog_load_ptsTo {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {w : MemWidth} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {bs : List (BitVec 8)}
    (hlen : bs.length = w.bytes)
    (hpre : P ⊢ ptsTo addr .full bs ∗ R)
    (hk : MProgOk callees ro tailPost (k bs) rw (ptsTo addr .full bs ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem addr w k) rw P Q tailReclaim := by
  refine MProgOk.bupd (rw' := RWRegion.init addr bs :: rw) (P' := R) ?_ ?_
  · refine Entails.trans ?_ (bupd_intro _)
    have h1 : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢
        ptsTo addr .full bs ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) :=
      Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ hpre)) (by sep_perm)
    have h2 : ptsTo addr .full bs ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) ⊢
        rwBytesOwn addr (bs.map some) ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) :=
      sepConj_mono (ptsTo_to_rwBytesOwn addr bs) Entails.rfl
    exact Entails.trans h1 (Entails.trans h2 (by simp only [rwRegionsOwn, RWRegion.init]; sep_perm))
  · refine MProgOk.readMem (readStateMem_head_exact (sepRegionsToMem ro) rw addr w bs hlen) ?_
    refine MProgOk.bupd (rw' := rw) (P' := ptsTo addr .full bs ∗ R) ?_ hk
    refine Entails.trans ?_ (bupd_intro _)
    have h1 : rwRegionsOwn (RWRegion.init addr bs :: rw) ∗ regionsOwn ro ∗ R ⊢
        rwBytesOwn addr (bs.map some) ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) := by
      simp only [rwRegionsOwn, RWRegion.init]; sep_perm
    have h2 : rwBytesOwn addr (bs.map some) ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) ⊢
        ptsTo addr .full bs ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) :=
      sepConj_mono (rwBytesOwn_to_ptsTo addr bs) Entails.rfl
    exact Entails.trans h1 (Entails.trans h2 (by sep_perm))

/-- Step 16-byte `MProg.load16` / `MProg.readMem16` directly from a transient 16-byte
    `ptsTo addr .full bs` resource in `P`, keeping `rw` (e.g. `rw = []`) unchanged. -/
theorem mprog_load16_ptsTo {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {bs : List (BitVec 8)}
    (hlen : bs.length = 16)
    (hpre : P ⊢ ptsTo addr .full bs ∗ R)
    (hk : MProgOk callees ro tailPost (k bs) rw (ptsTo addr .full bs ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem16 addr k) rw P Q tailReclaim := by
  refine MProgOk.bupd (rw' := RWRegion.init addr bs :: rw) (P' := R) ?_ ?_
  · refine Entails.trans ?_ (bupd_intro _)
    have h1 : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢
        ptsTo addr .full bs ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) :=
      Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ hpre)) (by sep_perm)
    have h2 : ptsTo addr .full bs ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) ⊢
        rwBytesOwn addr (bs.map some) ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) :=
      sepConj_mono (ptsTo_to_rwBytesOwn addr bs) Entails.rfl
    exact Entails.trans h1 (Entails.trans h2 (by simp only [rwRegionsOwn, RWRegion.init]; sep_perm))
  · refine MProgOk.readMem16 (readStateMem16_head_exact (sepRegionsToMem ro) rw addr bs hlen) ?_
    refine MProgOk.bupd (rw' := rw) (P' := ptsTo addr .full bs ∗ R) ?_ hk
    refine Entails.trans ?_ (bupd_intro _)
    have h1 : rwRegionsOwn (RWRegion.init addr bs :: rw) ∗ regionsOwn ro ∗ R ⊢
        rwBytesOwn addr (bs.map some) ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) := by
      simp only [rwRegionsOwn, RWRegion.init]; sep_perm
    have h2 : rwBytesOwn addr (bs.map some) ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) ⊢
        ptsTo addr .full bs ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) :=
      sepConj_mono (rwBytesOwn_to_ptsTo addr bs) Entails.rfl
    exact Entails.trans h1 (Entails.trans h2 (by sep_perm))

/-- Step `MProg.store` / `MProg.writeMem` directly into a transient `ptsToUninit addr n` resource
    in `P`, turning it into `ptsTo addr .full patch` while keeping `rw` (e.g. `rw = []`)
    unchanged. -/
theorem mprog_store_ptsToUninit {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {patch : List (BitVec 8)} {k : MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {n : Nat}
    (hlen : patch.length = n)
    (hpre : P ⊢ ptsToUninit addr n ∗ R)
    (hk : MProgOk callees ro tailPost k rw (ptsTo addr .full patch ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.writeMem addr patch k) rw P Q tailReclaim := by
  refine MProgOk.bupd (rw' := RWRegion.uninit addr n :: rw) (P' := R) ?_ ?_
  · refine Entails.trans ?_ (bupd_intro _)
    have h1 : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢
        ptsToUninit addr n ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) :=
      Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ hpre)) (by sep_perm)
    have h2 : ptsToUninit addr n ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) ⊢
        rwBytesOwn addr (List.replicate n none) ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) :=
      sepConj_mono (ptsToUninit_to_rwBytesOwn addr n) Entails.rfl
    exact Entails.trans h1 (Entails.trans h2 (by simp only [rwRegionsOwn, RWRegion.uninit]; sep_perm))
  · refine MProgOk.writeMem
      (writeRWRegions_head_exact rw addr (List.replicate n none) patch (by simp [hlen])) ?_
    refine MProgOk.bupd (rw' := rw) (P' := ptsTo addr .full patch ∗ R) ?_ hk
    refine Entails.trans ?_ (bupd_intro _)
    have h1 : rwRegionsOwn (RWRegion.init addr patch :: rw) ∗ regionsOwn ro ∗ R ⊢
        rwBytesOwn addr (patch.map some) ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) := by
      simp only [rwRegionsOwn, RWRegion.init]; sep_perm
    have h2 : rwBytesOwn addr (patch.map some) ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) ⊢
        ptsTo addr .full patch ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) :=
      sepConj_mono (rwBytesOwn_to_ptsTo addr patch) Entails.rfl
    exact Entails.trans h1 (Entails.trans h2 (by sep_perm))

/-- Step `MProg.store` / `MProg.writeMem` directly into an initialized transient
    `ptsTo addr .full oldBs` resource in `P`, updating its bytes to `patch` while keeping `rw`
    unchanged. -/
theorem mprog_store_ptsTo {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {patch : List (BitVec 8)} {k : MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {oldBs : List (BitVec 8)}
    (hlen : patch.length = oldBs.length)
    (hpre : P ⊢ ptsTo addr .full oldBs ∗ R)
    (hk : MProgOk callees ro tailPost k rw (ptsTo addr .full patch ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.writeMem addr patch k) rw P Q tailReclaim := by
  refine MProgOk.bupd (rw' := RWRegion.init addr oldBs :: rw) (P' := R) ?_ ?_
  · refine Entails.trans ?_ (bupd_intro _)
    have h1 : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢
        ptsTo addr .full oldBs ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) :=
      Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ hpre)) (by sep_perm)
    have h2 : ptsTo addr .full oldBs ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) ⊢
        rwBytesOwn addr (oldBs.map some) ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) :=
      sepConj_mono (ptsTo_to_rwBytesOwn addr oldBs) Entails.rfl
    exact Entails.trans h1 (Entails.trans h2 (by simp only [rwRegionsOwn, RWRegion.init]; sep_perm))
  · refine MProgOk.writeMem
      (writeRWRegions_head_exact rw addr (oldBs.map some) patch (by simp [hlen])) ?_
    refine MProgOk.bupd (rw' := rw) (P' := ptsTo addr .full patch ∗ R) ?_ hk
    refine Entails.trans ?_ (bupd_intro _)
    have h1 : rwRegionsOwn (RWRegion.init addr patch :: rw) ∗ regionsOwn ro ∗ R ⊢
        rwBytesOwn addr (patch.map some) ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) := by
      simp only [rwRegionsOwn, RWRegion.init]; sep_perm
    have h2 : rwBytesOwn addr (patch.map some) ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) ⊢
        ptsTo addr .full patch ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) :=
      sepConj_mono (rwBytesOwn_to_ptsTo addr patch) Entails.rfl
    exact Entails.trans h1 (Entails.trans h2 (by sep_perm))

/-- Step `MProg.load` / `MProg.readMem` directly from an arbitrary-`Dfrac` (`dq`) `ptsTo addr dq bs`
    resource in the residual frame `P`, keeping `ro` and `rw` unchanged (including `ro = []`,
    `rw = []`) with zero `noOverlap` plumbing. -/
theorem mprog_load_ptsTo_dq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {w : MemWidth} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {dq : Dfrac} {bs : List (BitVec 8)}
    (hlen : bs.length = w.bytes)
    (hpre : P ⊢ ptsTo addr dq bs ∗ R)
    (hk : MProgOk callees ro tailPost (k bs) rw (ptsTo addr dq bs ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem addr w k) rw P Q tailReclaim :=
  MProgOk.readMemPtsTo hlen hpre hk

/-- Step 16-byte `MProg.load16` / `MProg.readMem16` directly from an arbitrary-`Dfrac` (`dq`)
    16-byte `ptsTo addr dq bs` resource in the residual frame `P`. -/
theorem mprog_load16_ptsTo_dq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {dq : Dfrac} {bs : List (BitVec 8)}
    (hlen : bs.length = 16)
    (hpre : P ⊢ ptsTo addr dq bs ∗ R)
    (hk : MProgOk callees ro tailPost (k bs) rw (ptsTo addr dq bs ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem16 addr k) rw P Q tailReclaim :=
  MProgOk.readMem16PtsTo hlen hpre hk

/-- Step a 1-byte (`B8`) load from a fractional `ptsToU8 addr dq b` cell in `P`. -/
theorem mprog_load_u8_dq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {dq : Dfrac} {b : BitVec 8}
    (hpre : P ⊢ ptsToU8 addr dq b ∗ R)
    (hk : MProgOk callees ro tailPost (k [b]) rw (ptsToU8 addr dq b ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem addr .B8 k) rw P Q tailReclaim :=
  mprog_load_ptsTo_dq (bs := [b]) rfl
    (by simpa [ptsToU8] using hpre) (by simpa [ptsToU8] using hk)

/-- Step a 2-byte (`H16`) load from a fractional `ptsToU16 addr dq v` cell in `P`. -/
theorem mprog_load_u16_dq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {dq : Dfrac} {v : BitVec 16}
    (hpre : P ⊢ ptsToU16 addr dq v ∗ R)
    (hk : MProgOk callees ro tailPost (k (Arm64.leBytes16 v)) rw (ptsToU16 addr dq v ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem addr .H16 k) rw P Q tailReclaim :=
  mprog_load_ptsTo_dq (bs := Arm64.leBytes16 v) (by simp [Arm64.leBytes16])
    (by simpa [ptsToU16] using hpre) (by simpa [ptsToU16] using hk)

/-- Step a 4-byte (`W32`) load from a fractional `ptsToU32 addr dq v` cell in `P`. -/
theorem mprog_load_u32_dq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {dq : Dfrac} {v : BitVec 32}
    (hpre : P ⊢ ptsToU32 addr dq v ∗ R)
    (hk : MProgOk callees ro tailPost (k (Arm64.leBytes32 v)) rw (ptsToU32 addr dq v ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem addr .W32 k) rw P Q tailReclaim :=
  mprog_load_ptsTo_dq (bs := Arm64.leBytes32 v) (by simp [Arm64.leBytes32])
    (by simpa [ptsToU32] using hpre) (by simpa [ptsToU32] using hk)

/-- Step an 8-byte (`X64`) load from a fractional `ptsToU64 addr dq v` cell in `P`. -/
theorem mprog_load_u64_dq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {dq : Dfrac} {v : BitVec 64}
    (hpre : P ⊢ ptsToU64 addr dq v ∗ R)
    (hk : MProgOk callees ro tailPost (k (Arm64.leBytes64 v)) rw (ptsToU64 addr dq v ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem addr .X64 k) rw P Q tailReclaim :=
  mprog_load_ptsTo_dq (bs := Arm64.leBytes64 v) (by simp [Arm64.leBytes64])
    (by simpa [ptsToU64] using hpre) (by simpa [ptsToU64] using hk)

/-- Step a 16-byte (`loadQ` / `readMem16`) load from a fractional `ptsToU128 addr dq v` cell in `P`. -/
theorem mprog_load16_u128_dq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {dq : Dfrac} {v : BitVec 128}
    (hpre : P ⊢ ptsToU128 addr dq v ∗ R)
    (hk : MProgOk callees ro tailPost (k (Arm64.leBytes128 v)) rw (ptsToU128 addr dq v ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem16 addr k) rw P Q tailReclaim :=
  mprog_load16_ptsTo_dq (bs := Arm64.leBytes128 v) (by simp [Arm64.leBytes128])
    (by simpa [ptsToU128] using hpre) (by simpa [ptsToU128] using hk)

/-- Step a 16-byte (`loadPair64` / `readMem16`) load from two adjacent fractional
    `ptsToU64 addr dq v1 ∗ ptsToU64 (addr + 8#64) dq v2` cells in `P`. -/
theorem mprog_load16_u64_pair_dq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {dq : Dfrac} {v1 v2 : BitVec 64}
    (hpre : P ⊢ ptsToU64 addr dq v1 ∗ ptsToU64 (addr + 8#64) dq v2 ∗ R)
    (hk : MProgOk callees ro tailPost (k (Arm64.leBytes64 v1 ++ Arm64.leBytes64 v2)) rw
      (ptsToU64 addr dq v1 ∗ ptsToU64 (addr + 8#64) dq v2 ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem16 addr k) rw P Q tailReclaim := by
  have hjoin : ptsTo addr dq (Arm64.leBytes64 v1 ++ Arm64.leBytes64 v2) =
      (ptsToU64 addr dq v1 ∗ ptsToU64 (addr + 8#64) dq v2) := by
    have h := ptsTo_append (addr := addr) (dq := dq)
      (bs1 := Arm64.leBytes64 v1) (bs2 := Arm64.leBytes64 v2)
      (by simp [Arm64.leBytes64])
    simpa [ptsToU64] using h
  refine mprog_load16_ptsTo_dq (dq := dq) (R := R) (bs := Arm64.leBytes64 v1 ++ Arm64.leBytes64 v2)
    (by simp [Arm64.leBytes64]) ?_ ?_
  · rw [hjoin]; exact Entails.trans hpre (by sep_perm)
  · exact MProgOk.conseq_pre (by rw [hjoin]; sep_perm) hk

/-- Apply a basic update `A ⊢ |==> B` to a sub-resource `A` inside `P` (`P ⊢ A ∗ R`), preserving
    `rw`, `ro`, and frame `R`. -/
theorem mprog_bupd_sub {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {rw : List RWRegion} {P A B R : SepProp}
    {Q : α → List RWRegion → SepProp}
    (hpre : P ⊢ A ∗ R)
    (hupd : A ⊢ |==> B)
    (hk : MProgOk callees ro tailPost p rw (B ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost p rw P Q tailReclaim :=
  MProgOk.bupd_pre (Entails.trans hpre (Entails.trans (sepConj_mono_left R hupd) (bupd_frame_r B R))) hk

/-- Eliminate an existential `∃ₛ x, Φ x` from a sub-resource of `P` (`P ⊢ (∃ₛ x, Φ x) ∗ R`),
    preserving `rw`, `ro`, and frame `R`. -/
theorem mprog_exists_sub {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α β : Type} {p : MProg α} {rw : List RWRegion} {P R : SepProp}
    {Φ : β → SepProp} {Q : α → List RWRegion → SepProp}
    (hpre : P ⊢ (∃ₛ x, Φ x) ∗ R)
    (hk : ∀ x : β, MProgOk callees ro tailPost p rw (Φ x ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost p rw P Q tailReclaim :=
  MProgOk.conseq_pre hpre
    (MProgOk.conseq_pre (Entails.of_eq (sepExists_sepConj_left Φ R)) (MProgOk.exists_left hk))

/-- Extract a pure fact `φ` from `P` (`P ⊢ ⌜φ⌝ ∗ R`) into the Lean context while continuing with
    residual frame `R`. -/
theorem mprog_pull_pure {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {rw : List RWRegion} {φ : Prop} {P R : SepProp}
    {Q : α → List RWRegion → SepProp}
    (hpre : P ⊢ ⌜φ⌝ ∗ R)
    (hk : φ → MProgOk callees ro tailPost p rw R Q tailReclaim) :
    MProgOk callees ro tailPost p rw P Q tailReclaim :=
  MProgOk.conseq_pre hpre (MProgOk.pure_left hk)

/-- Non-destructively extract a pure fact `φ` implied by `P` (`P ⊢ ⌜φ⌝`) while keeping `P` intact. -/
theorem mprog_pull_pure_keep {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {rw : List RWRegion} {φ : Prop} {P : SepProp}
    {Q : α → List RWRegion → SepProp}
    (hφ : P ⊢ ⌜φ⌝)
    (hk : φ → MProgOk callees ro tailPost p rw P Q tailReclaim) :
    MProgOk callees ro tailPost p rw P Q tailReclaim :=
  mprog_pull_pure
    (Entails.trans (sepAnd_intro hφ Entails.rfl) (Entails.of_eq (pers_and_eq_sepConj ⌜φ⌝ P))) hk

/-- Step a 2-byte (`H16`) load directly from a transient `ptsToU16 addr .full v` cell in `P`. -/
theorem mprog_load_u16 {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {v : BitVec 16}
    (hpre : P ⊢ ptsToU16 addr .full v ∗ R)
    (hk : MProgOk callees ro tailPost (k (Arm64.leBytes16 v)) rw (ptsToU16 addr .full v ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem addr .H16 k) rw P Q tailReclaim :=
  mprog_load_ptsTo (bs := Arm64.leBytes16 v) (by simp [Arm64.leBytes16])
    (by simpa [ptsToU16] using hpre) (by simpa [ptsToU16] using hk)

/-- Step an 8-byte (`X64`) load directly from a transient `ptsToU64 addr .full v` cell in `P`. -/
theorem mprog_load_u64 {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {v : BitVec 64}
    (hpre : P ⊢ ptsToU64 addr .full v ∗ R)
    (hk : MProgOk callees ro tailPost (k (Arm64.leBytes64 v)) rw (ptsToU64 addr .full v ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem addr .X64 k) rw P Q tailReclaim :=
  mprog_load_ptsTo (bs := Arm64.leBytes64 v) (by simp [Arm64.leBytes64])
    (by simpa [ptsToU64] using hpre) (by simpa [ptsToU64] using hk)

/-- Step an 8-byte store directly into an initialized transient `ptsToU64 addr .full oldV` cell. -/
theorem mprog_store_u64 {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {v : BitVec 64} {k : MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {oldV : BitVec 64}
    (hpre : P ⊢ ptsToU64 addr .full oldV ∗ R)
    (hk : MProgOk callees ro tailPost k rw (ptsToU64 addr .full v ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.writeMem addr (Arm64.leBytes64 v) k) rw P Q tailReclaim :=
  mprog_store_ptsTo (oldBs := Arm64.leBytes64 oldV) (by simp [Arm64.leBytes64])
    (by simpa [ptsToU64] using hpre) (by simpa [ptsToU64] using hk)

/-- Step an 8-byte store directly into an uninitialized transient `ptsToUninit addr 8` cell,
    producing `ptsToU64 addr .full v`. -/
theorem mprog_store_u64_uninit {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {v : BitVec 64} {k : MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    (hpre : P ⊢ ptsToUninit addr 8 ∗ R)
    (hk : MProgOk callees ro tailPost k rw (ptsToU64 addr .full v ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.writeMem addr (Arm64.leBytes64 v) k) rw P Q tailReclaim :=
  mprog_store_ptsToUninit (n := 8) (by simp [Arm64.leBytes64]) hpre
    (by simpa [ptsToU64] using hk)

private theorem ptsToU64_pair_eq_ptsTo (addr : BitVec 64) (dq : Dfrac) (v1 v2 : BitVec 64) :
    (ptsToU64 addr dq v1 ∗ ptsToU64 (addr + 8#64) dq v2) =
      ptsTo addr dq (Arm64.leBytes64 v1 ++ Arm64.leBytes64 v2) := by
  have h := ptsTo_append (addr := addr) (dq := dq)
    (bs1 := Arm64.leBytes64 v1) (bs2 := Arm64.leBytes64 v2)
    (by rw [leBytes64_length, leBytes64_length]; omega)
  have hlen : (Arm64.leBytes64 v1).length = 8 := rfl
  simpa [ptsToU64, hlen] using h.symm

/-- Step `MProg.readMem` from ANY region `(base, dq, bs) ∈ ro` (including fractional `ptsTo`
    entries behind `.discarded` vtables or tables), automatically discharging RW-vs-RO
    disjointness and RO overlap agreement (`ROConsistent`) from `rwRegionsOwn rw ∗ regionsOwn ro`. -/
theorem mprog_load_ro_mem {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr base : BitVec 64} {dq : Dfrac} {bs : List (BitVec 8)}
    {w : MemWidth} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
    (hmem : (base, dq, bs) ∈ ro)
    (hbnd : (addr - base).toNat + w.bytes ≤ bs.length)
    (hk : MProgOk callees ro tailPost (k (Carbon.Pure.readSlice bs (addr - base).toNat w.bytes))
      rw P Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem addr w k) rw P Q tailReclaim :=
  MProgOk.extract_ro_readStateMem fun hread =>
    MProgOk.readMem (hread base dq bs hmem addr w hbnd) hk

/-- Step 16-byte `MProg.readMem16` from ANY region `(base, dq, bs) ∈ ro` (including fractional
    `ptsTo` entries behind `.discarded` vtables or tables), automatically discharging RW-vs-RO
    disjointness and RO overlap agreement (`ROConsistent`). -/
theorem mprog_load16_ro_mem {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr base : BitVec 64} {dq : Dfrac} {bs : List (BitVec 8)}
    {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
    (hmem : (base, dq, bs) ∈ ro)
    (hbnd : (addr - base).toNat + 16 ≤ bs.length)
    (hk : MProgOk callees ro tailPost (k (Carbon.Pure.readSlice bs (addr - base).toNat 16))
      rw P Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem16 addr k) rw P Q tailReclaim :=
  MProgOk.assert_pure
    (Entails.trans (by sep_perm : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢
        (rwRegionsOwn rw ∗ regionsOwn ro) ∗ P)
      (Entails.trans (sepConj_elim_left _ _) (rwRegionsOwn_regionsOwn_readStateMem16_addr rw ro)))
    fun hread => MProgOk.readMem16 (hread base dq bs hmem addr hbnd) hk

/-- Step `MProg.readMem` at `[addr, addr + w.bytes)` using `ptsTo_agree` against a `ptsTo base dq bs`
    in the residual frame `P` whenever some region `s ∈ ro` covers `[addr, addr + w.bytes)`.
    Even if `ro` has overlapping `.discarded` entries ahead of `s`, the returned bytes equal
    `Carbon.Pure.readSlice bs (addr - base).toNat w.bytes`. -/
theorem mprog_load_ro_agree {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr base : BitVec 64} {dq : Dfrac} {bs : List (BitVec 8)}
    {w : MemWidth} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    (hcov : ∃ s ∈ ro, (addr - s.1).toNat + w.bytes ≤ s.2.2.length)
    (hpre : P ⊢ ptsTo base dq bs ∗ R)
    (hbnd : (addr - base).toNat + w.bytes ≤ bs.length)
    (hk : MProgOk callees ro tailPost (k (Carbon.Pure.readSlice bs (addr - base).toNat w.bytes))
      rw P Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem addr w k) rw P Q tailReclaim := by
  obtain ⟨⟨rBase, rDq, rBs⟩, hmem, hrcov⟩ := hcov
  refine MProgOk.extract_ro_readStateMem fun hread => ?_
  have hr := hread rBase rDq rBs hmem addr w hrcov
  refine MProgOk.assert_pure (φ :=
      Carbon.Pure.readSlice rBs (addr - rBase).toNat w.bytes =
        Carbon.Pure.readSlice bs (addr - base).toNat w.bytes) ?_ fun hag => ?_
  · have hpair : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢
        ptsTo rBase rDq rBs ∗ ptsTo base dq bs :=
      Entails.trans (sepConj_elim_right _ _)
        (sepConj_mono (regionsOwn_mem_elim hmem)
          (Entails.trans hpre (sepConj_elim_left _ _)))
    exact Entails.trans hpair
      (Entails.trans (ptsTo_ptsTo_readSlice_agree rBase rDq rBs base dq bs)
        (pure_elim fun h => pure_intro (h addr w.bytes hrcov hbnd)))
  · rw [hag] at hr
    exact MProgOk.readMem hr hk

/-- 16-byte counterpart of `mprog_load_ro_agree`. -/
theorem mprog_load16_ro_agree {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr base : BitVec 64} {dq : Dfrac} {bs : List (BitVec 8)}
    {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    (hcov : ∃ s ∈ ro, (addr - s.1).toNat + 16 ≤ s.2.2.length)
    (hpre : P ⊢ ptsTo base dq bs ∗ R)
    (hbnd : (addr - base).toNat + 16 ≤ bs.length)
    (hk : MProgOk callees ro tailPost (k (Carbon.Pure.readSlice bs (addr - base).toNat 16))
      rw P Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem16 addr k) rw P Q tailReclaim := by
  obtain ⟨⟨rBase, rDq, rBs⟩, hmem, hrcov⟩ := hcov
  refine MProgOk.assert_pure
    (Entails.trans (by sep_perm : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢
        (rwRegionsOwn rw ∗ regionsOwn ro) ∗ P)
      (Entails.trans (sepConj_elim_left _ _) (rwRegionsOwn_regionsOwn_readStateMem16_addr rw ro)))
    fun hread => ?_
  have hr := hread rBase rDq rBs hmem addr hrcov
  refine MProgOk.assert_pure (φ :=
      Carbon.Pure.readSlice rBs (addr - rBase).toNat 16 =
        Carbon.Pure.readSlice bs (addr - base).toNat 16) ?_ fun hag => ?_
  · have hpair : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢
        ptsTo rBase rDq rBs ∗ ptsTo base dq bs :=
      Entails.trans (sepConj_elim_right _ _)
        (sepConj_mono (regionsOwn_mem_elim hmem)
          (Entails.trans hpre (sepConj_elim_left _ _)))
    exact Entails.trans hpair
      (Entails.trans (ptsTo_ptsTo_readSlice_agree rBase rDq rBs base dq bs)
        (pure_elim fun h => pure_intro (h addr 16 hrcov hbnd)))
  · rw [hag] at hr
    exact MProgOk.readMem16 hr hk

/-- Step a 16-byte (`loadPair64` / `readMem16`) load directly from two adjacent transient
    `ptsToU64 addr .full v1 ∗ ptsToU64 (addr + 8#64) .full v2` cells in `P`, returning
    `Arm64.leBytes64 v1 ++ Arm64.leBytes64 v2`. -/
theorem mprog_load16_u64_pair {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {v1 v2 : BitVec 64}
    (hpre : P ⊢ ptsToU64 addr .full v1 ∗ ptsToU64 (addr + 8#64) .full v2 ∗ R)
    (hk : MProgOk callees ro tailPost
      (k (Arm64.leBytes64 v1 ++ Arm64.leBytes64 v2)) rw
      (ptsToU64 addr .full v1 ∗ ptsToU64 (addr + 8#64) .full v2 ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem16 addr k) rw P Q tailReclaim := by
  have heq := ptsToU64_pair_eq_ptsTo addr .full v1 v2
  refine mprog_load16_ptsTo (bs := Arm64.leBytes64 v1 ++ Arm64.leBytes64 v2) (R := R)
    rfl ?_ ?_
  · rw [← heq]
    exact Entails.trans hpre (by sep_perm)
  · refine MProgOk.conseq_pre ?_ hk
    rw [← heq]
    sep_perm

/-- Fractional / `.discarded` RO counterpart of `mprog_load16_u64_pair`: steps `.readMem16 addr k`
    using agreement with `ptsToU64 addr dq v1 ∗ ptsToU64 (addr + 8#64) dq v2` in `P` whenever
    some region `s ∈ ro` covers `[addr, addr + 16)`. -/
theorem mprog_load16_u64_pair_ro {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {dq : Dfrac} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {v1 v2 : BitVec 64}
    (hcov : ∃ s ∈ ro, (addr - s.1).toNat + 16 ≤ s.2.2.length)
    (hpre : P ⊢ ptsToU64 addr dq v1 ∗ ptsToU64 (addr + 8#64) dq v2 ∗ R)
    (hk : MProgOk callees ro tailPost
      (k (Arm64.leBytes64 v1 ++ Arm64.leBytes64 v2)) rw P Q tailReclaim) :
    MProgOk callees ro tailPost (.readMem16 addr k) rw P Q tailReclaim := by
  have heq := ptsToU64_pair_eq_ptsTo addr dq v1 v2
  have hlen : (Arm64.leBytes64 v1 ++ Arm64.leBytes64 v2).length = 16 := rfl
  have hpre' : P ⊢ ptsTo addr dq (Arm64.leBytes64 v1 ++ Arm64.leBytes64 v2) ∗ R := by
    rw [← heq]
    exact Entails.trans hpre (by sep_perm)
  have hslice : Carbon.Pure.readSlice (Arm64.leBytes64 v1 ++ Arm64.leBytes64 v2)
      (addr - addr).toNat 16 = Arm64.leBytes64 v1 ++ Arm64.leBytes64 v2 := by
    simp only [BitVec.sub_self, BitVec.toNat_zero, Carbon.Pure.readSlice, List.drop_zero]
    exact List.take_of_length_le (by omega)
  refine mprog_load16_ro_agree hcov hpre'
    (by simp [BitVec.sub_self, hlen]) ?_
  rw [hslice]
  exact hk

/-- Step a 16-byte (`storePair64` / `writeMem`) store directly into two adjacent initialized
    transient `ptsToU64 addr .full old1 ∗ ptsToU64 (addr + 8#64) .full old2` cells in `P`,
    updating them to `v1` and `v2`. -/
theorem mprog_store16_u64_pair {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {v1 v2 : BitVec 64} {k : MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    {old1 old2 : BitVec 64}
    (hpre : P ⊢ ptsToU64 addr .full old1 ∗ ptsToU64 (addr + 8#64) .full old2 ∗ R)
    (hk : MProgOk callees ro tailPost k rw
      (ptsToU64 addr .full v1 ∗ ptsToU64 (addr + 8#64) .full v2 ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost
      (.writeMem addr (Arm64.leBytes64 v1 ++ Arm64.leBytes64 v2) k) rw P Q tailReclaim := by
  have heqOld := ptsToU64_pair_eq_ptsTo addr .full old1 old2
  have heqNew := ptsToU64_pair_eq_ptsTo addr .full v1 v2
  refine mprog_store_ptsTo (oldBs := Arm64.leBytes64 old1 ++ Arm64.leBytes64 old2) (R := R)
    rfl ?_ ?_
  · rw [← heqOld]
    exact Entails.trans hpre (by sep_perm)
  · refine MProgOk.conseq_pre ?_ hk
    rw [← heqNew]
    sep_perm

/-- Step a 16-byte (`storePair64` / `writeMem`) store directly into an uninitialized transient
    `ptsToUninit addr 16` cell in `P`, producing `ptsToU64 addr .full v1 ∗ ptsToU64 (addr + 8#64) .full v2`. -/
theorem mprog_store16_u64_pair_uninit {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {addr : BitVec 64} {v1 v2 : BitVec 64} {k : MProg α}
    {rw : List RWRegion} {P R : SepProp} {Q : α → List RWRegion → SepProp}
    (hpre : P ⊢ ptsToUninit addr 16 ∗ R)
    (hk : MProgOk callees ro tailPost k rw
      (ptsToU64 addr .full v1 ∗ ptsToU64 (addr + 8#64) .full v2 ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost
      (.writeMem addr (Arm64.leBytes64 v1 ++ Arm64.leBytes64 v2) k) rw P Q tailReclaim := by
  have heqNew := ptsToU64_pair_eq_ptsTo addr .full v1 v2
  refine mprog_store_ptsToUninit (n := 16) (R := R) rfl hpre ?_
  refine MProgOk.conseq_pre ?_ hk
  rw [← heqNew]
  sep_perm

/-- Ergonomic 0-return direct-call bind rule (`rc = 0`): frames `rw` and `ro` automatically,
    eliminates `rv = []`, and supports arbitrary `tailReclaim`. -/
theorem mprog_call0_bind {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {sym : SymId} {args : List Val} {k : List Val → MProg α}
    {rw : List RWRegion} {P R P' : SepProp}
    {Q : α → List RWRegion → SepProp} {spec : IRCallSpec}
    (hcall : callees.hasCall sym spec)
    (hpre : P ⊢ |==> (spec.pre args ∗ R))
    (hpost : spec.post args [] ∗ R ⊢ |==> P')
    (hk : MProgOk callees ro tailPost (k []) rw P' Q tailReclaim) :
    MProgOk callees ro tailPost (.call sym args 0 k) rw P Q tailReclaim := by
  refine MProgOk.call hcall (R := rwRegionsOwn rw ∗ regionsOwn ro ∗ R)
    (rwOf := fun _ => rw) (pOf := fun _ => P') ?_ ?_ ?_
  · have h1 : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢
        (rwRegionsOwn rw ∗ regionsOwn ro) ∗ |==> (spec.pre args ∗ R) :=
      Entails.trans (by sep_perm) (sepConj_mono_right (rwRegionsOwn rw ∗ regionsOwn ro) hpre)
    exact Entails.trans h1 (Entails.trans (bupd_frame_l _ _) (bupd_mono (by sep_perm)))
  · intro rv hlen _
    cases rv with
    | nil =>
        have h1 : spec.post args [] ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) ⊢
            (rwRegionsOwn rw ∗ regionsOwn ro) ∗ (spec.post args [] ∗ R) := by sep_perm
        have h2 : (rwRegionsOwn rw ∗ regionsOwn ro) ∗ (spec.post args [] ∗ R) ⊢
            (rwRegionsOwn rw ∗ regionsOwn ro) ∗ |==> P' :=
          sepConj_mono_right (rwRegionsOwn rw ∗ regionsOwn ro) hpost
        exact Entails.trans h1 (Entails.trans h2 (Entails.trans (bupd_frame_l _ _) (bupd_mono (by sep_perm))))
    | cons _ _ => simp at hlen
  · intro rv hlen _
    cases rv with
    | nil => exact hk
    | cons _ _ => simp at hlen

/-- Ergonomic 1-return direct-call bind rule (`rc = 1`): frames `rw` and `ro` automatically,
    unpacks `rv = [.i64 r0]` into `r0 : BitVec 64`, and supports arbitrary `tailReclaim`. -/
theorem mprog_call1_bind {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {sym : SymId} {args : List Val} {k : List Val → MProg α}
    {rw : List RWRegion} {P R : SepProp} {P' : BitVec 64 → SepProp}
    {Q : α → List RWRegion → SepProp} {spec : IRCallSpec}
    (hcall : callees.hasCall sym spec)
    (hpre : P ⊢ |==> (spec.pre args ∗ R))
    (hpost : ∀ r0 : BitVec 64, spec.post args [.i64 r0] ∗ R ⊢ |==> P' r0)
    (hk : ∀ r0 : BitVec 64, MProgOk callees ro tailPost (k [.i64 r0]) rw (P' r0) Q tailReclaim) :
    MProgOk callees ro tailPost (.call sym args 1 k) rw P Q tailReclaim := by
  refine MProgOk.call hcall (R := rwRegionsOwn rw ∗ regionsOwn ro ∗ R)
    (rwOf := fun _ => rw)
    (pOf := fun rv => match rv with | [.i64 r0] => P' r0 | _ => ⌜False⌝) ?_ ?_ ?_
  · have h1 : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢
        (rwRegionsOwn rw ∗ regionsOwn ro) ∗ |==> (spec.pre args ∗ R) :=
      Entails.trans (by sep_perm) (sepConj_mono_right (rwRegionsOwn rw ∗ regionsOwn ro) hpre)
    exact Entails.trans h1 (Entails.trans (bupd_frame_l _ _) (bupd_mono (by sep_perm)))
  · intro rv hlen hi64
    match rv with
    | [v] =>
        obtain ⟨r0, rfl⟩ := hi64 v (by simp)
        dsimp only
        have h1 : spec.post args [.i64 r0] ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) ⊢
            (rwRegionsOwn rw ∗ regionsOwn ro) ∗ (spec.post args [.i64 r0] ∗ R) := by sep_perm
        have h2 : (rwRegionsOwn rw ∗ regionsOwn ro) ∗ (spec.post args [.i64 r0] ∗ R) ⊢
            (rwRegionsOwn rw ∗ regionsOwn ro) ∗ |==> P' r0 :=
          sepConj_mono_right (rwRegionsOwn rw ∗ regionsOwn ro) (hpost r0)
        exact Entails.trans h1 (Entails.trans h2 (Entails.trans (bupd_frame_l _ _) (bupd_mono (by sep_perm))))
    | [] | _ :: _ :: _ => simp at hlen
  · intro rv hlen hi64
    match rv with
    | [v] =>
        obtain ⟨r0, rfl⟩ := hi64 v (by simp)
        exact hk r0
    | [] | _ :: _ :: _ => simp at hlen

/-- Ergonomic 2-return direct-call bind rule (`rc = 2`): frames `rw` and `ro` automatically,
    unpacks `rv = [.i64 r0, .i64 r1]` into `r0 r1 : BitVec 64`, and supports arbitrary `tailReclaim`. -/
theorem mprog_call2_bind {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {sym : SymId} {args : List Val} {k : List Val → MProg α}
    {rw : List RWRegion} {P R : SepProp} {P' : BitVec 64 → BitVec 64 → SepProp}
    {Q : α → List RWRegion → SepProp} {spec : IRCallSpec}
    (hcall : callees.hasCall sym spec)
    (hpre : P ⊢ |==> (spec.pre args ∗ R))
    (hpost : ∀ r0 r1 : BitVec 64, spec.post args [.i64 r0, .i64 r1] ∗ R ⊢ |==> P' r0 r1)
    (hk : ∀ r0 r1 : BitVec 64,
      MProgOk callees ro tailPost (k [.i64 r0, .i64 r1]) rw (P' r0 r1) Q tailReclaim) :
    MProgOk callees ro tailPost (.call sym args 2 k) rw P Q tailReclaim := by
  refine MProgOk.call hcall (R := rwRegionsOwn rw ∗ regionsOwn ro ∗ R)
    (rwOf := fun _ => rw)
    (pOf := fun rv => match rv with | [.i64 r0, .i64 r1] => P' r0 r1 | _ => ⌜False⌝) ?_ ?_ ?_
  · have h1 : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢
        (rwRegionsOwn rw ∗ regionsOwn ro) ∗ |==> (spec.pre args ∗ R) :=
      Entails.trans (by sep_perm) (sepConj_mono_right (rwRegionsOwn rw ∗ regionsOwn ro) hpre)
    exact Entails.trans h1 (Entails.trans (bupd_frame_l _ _) (bupd_mono (by sep_perm)))
  · intro rv hlen hi64
    match rv with
    | [v0, v1] =>
        obtain ⟨r0, rfl⟩ := hi64 v0 (by simp)
        obtain ⟨r1, rfl⟩ := hi64 v1 (by simp)
        dsimp only
        have h1 : spec.post args [.i64 r0, .i64 r1] ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) ⊢
            (rwRegionsOwn rw ∗ regionsOwn ro) ∗ (spec.post args [.i64 r0, .i64 r1] ∗ R) := by sep_perm
        have h2 : (rwRegionsOwn rw ∗ regionsOwn ro) ∗ (spec.post args [.i64 r0, .i64 r1] ∗ R) ⊢
            (rwRegionsOwn rw ∗ regionsOwn ro) ∗ |==> P' r0 r1 :=
          sepConj_mono_right (rwRegionsOwn rw ∗ regionsOwn ro) (hpost r0 r1)
        exact Entails.trans h1 (Entails.trans h2 (Entails.trans (bupd_frame_l _ _) (bupd_mono (by sep_perm))))
    | [] | [_] | _ :: _ :: _ :: _ => simp at hlen
  · intro rv hlen hi64
    match rv with
    | [v0, v1] =>
        obtain ⟨r0, rfl⟩ := hi64 v0 (by simp)
        obtain ⟨r1, rfl⟩ := hi64 v1 (by simp)
        exact hk r0 r1
    | [] | [_] | _ :: _ :: _ :: _ => simp at hlen

/-- Direct 0-return call combinator (`rc = 0`) that exposes `regionsOwn ro` to the callee
    precondition and restores `regionsOwn ro` from the callee postcondition, while framing
    `rwRegionsOwn rw` automatically. -/
theorem mprog_call0_with_ro {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {sym : SymId} {args : List Val} {k : List Val → MProg α}
    {rw : List RWRegion} {P R P' : SepProp}
    {Q : α → List RWRegion → SepProp} {spec : IRCallSpec}
    (hcall : callees.hasCall sym spec)
    (hpre : regionsOwn ro ∗ P ⊢ |==> (spec.pre args ∗ R))
    (hpost : spec.post args [] ∗ R ⊢ |==> (regionsOwn ro ∗ P'))
    (hk : MProgOk callees ro tailPost (k []) rw P' Q tailReclaim) :
    MProgOk callees ro tailPost (.call sym args 0 k) rw P Q tailReclaim := by
  refine MProgOk.call hcall (R := rwRegionsOwn rw ∗ R)
    (rwOf := fun _ => rw) (pOf := fun _ => P') ?_ ?_ ?_
  · have h1 : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢
        rwRegionsOwn rw ∗ |==> (spec.pre args ∗ R) :=
      sepConj_mono_right (rwRegionsOwn rw) hpre
    exact Entails.trans h1 (Entails.trans (bupd_frame_l _ _) (bupd_mono (by sep_perm)))
  · intro rv hlen _
    cases rv with
    | nil =>
        have h1 : spec.post args [] ∗ (rwRegionsOwn rw ∗ R) ⊢
            rwRegionsOwn rw ∗ (spec.post args [] ∗ R) := by sep_perm
        have h2 : rwRegionsOwn rw ∗ (spec.post args [] ∗ R) ⊢
            rwRegionsOwn rw ∗ |==> (regionsOwn ro ∗ P') :=
          sepConj_mono_right (rwRegionsOwn rw) hpost
        exact Entails.trans h1 (Entails.trans h2 (Entails.trans (bupd_frame_l _ _) (bupd_mono (by sep_perm))))
    | cons _ _ => simp at hlen
  · intro rv hlen _
    cases rv with
    | nil => exact hk
    | cons _ _ => simp at hlen

/-- Direct 1-return call combinator (`rc = 1`) that exposes `regionsOwn ro` to the callee
    precondition and restores `regionsOwn ro` from the callee postcondition, while framing
    `rwRegionsOwn rw` automatically. Use when a callee borrows a fractional `ptsTo` or
    duplicates a `.discarded` `ptsTo` out of `regionsOwn ro`. -/
theorem mprog_call1_with_ro {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {sym : SymId} {args : List Val} {k : List Val → MProg α}
    {rw : List RWRegion} {P R : SepProp} {P' : BitVec 64 → SepProp}
    {Q : α → List RWRegion → SepProp} {spec : IRCallSpec}
    (hcall : callees.hasCall sym spec)
    (hpre : regionsOwn ro ∗ P ⊢ |==> (spec.pre args ∗ R))
    (hpost : ∀ r0 : BitVec 64, spec.post args [.i64 r0] ∗ R ⊢ |==> (regionsOwn ro ∗ P' r0))
    (hk : ∀ r0 : BitVec 64, MProgOk callees ro tailPost (k [.i64 r0]) rw (P' r0) Q tailReclaim) :
    MProgOk callees ro tailPost (.call sym args 1 k) rw P Q tailReclaim := by
  refine MProgOk.call hcall (R := rwRegionsOwn rw ∗ R)
    (rwOf := fun _ => rw)
    (pOf := fun rv => match rv with | [.i64 r0] => P' r0 | _ => ⌜False⌝) ?_ ?_ ?_
  · have h1 : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢
        rwRegionsOwn rw ∗ |==> (spec.pre args ∗ R) :=
      sepConj_mono_right (rwRegionsOwn rw) hpre
    exact Entails.trans h1 (Entails.trans (bupd_frame_l _ _) (bupd_mono (by sep_perm)))
  · intro rv hlen hi64
    match rv with
    | [v] =>
        obtain ⟨r0, rfl⟩ := hi64 v (by simp)
        dsimp only
        have h1 : spec.post args [.i64 r0] ∗ (rwRegionsOwn rw ∗ R) ⊢
            rwRegionsOwn rw ∗ (spec.post args [.i64 r0] ∗ R) := by sep_perm
        have h2 : rwRegionsOwn rw ∗ (spec.post args [.i64 r0] ∗ R) ⊢
            rwRegionsOwn rw ∗ |==> (regionsOwn ro ∗ P' r0) :=
          sepConj_mono_right (rwRegionsOwn rw) (hpost r0)
        exact Entails.trans h1 (Entails.trans h2 (Entails.trans (bupd_frame_l _ _) (bupd_mono (by sep_perm))))
    | [] | _ :: _ :: _ => simp at hlen
  · intro rv hlen hi64
    match rv with
    | [v] =>
        obtain ⟨r0, rfl⟩ := hi64 v (by simp)
        exact hk r0
    | [] | _ :: _ :: _ => simp at hlen

/-- Direct 2-return call combinator (`rc = 2`) that exposes `regionsOwn ro` to the callee
    precondition and restores `regionsOwn ro` from the callee postcondition, while framing
    `rwRegionsOwn rw` automatically. -/
theorem mprog_call2_with_ro {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {sym : SymId} {args : List Val} {k : List Val → MProg α}
    {rw : List RWRegion} {P R : SepProp} {P' : BitVec 64 → BitVec 64 → SepProp}
    {Q : α → List RWRegion → SepProp} {spec : IRCallSpec}
    (hcall : callees.hasCall sym spec)
    (hpre : regionsOwn ro ∗ P ⊢ |==> (spec.pre args ∗ R))
    (hpost : ∀ r0 r1 : BitVec 64, spec.post args [.i64 r0, .i64 r1] ∗ R ⊢ |==> (regionsOwn ro ∗ P' r0 r1))
    (hk : ∀ r0 r1 : BitVec 64,
      MProgOk callees ro tailPost (k [.i64 r0, .i64 r1]) rw (P' r0 r1) Q tailReclaim) :
    MProgOk callees ro tailPost (.call sym args 2 k) rw P Q tailReclaim := by
  refine MProgOk.call hcall (R := rwRegionsOwn rw ∗ R)
    (rwOf := fun _ => rw)
    (pOf := fun rv => match rv with | [.i64 r0, .i64 r1] => P' r0 r1 | _ => ⌜False⌝) ?_ ?_ ?_
  · have h1 : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢
        rwRegionsOwn rw ∗ |==> (spec.pre args ∗ R) :=
      sepConj_mono_right (rwRegionsOwn rw) hpre
    exact Entails.trans h1 (Entails.trans (bupd_frame_l _ _) (bupd_mono (by sep_perm)))
  · intro rv hlen hi64
    match rv with
    | [v0, v1] =>
        obtain ⟨r0, rfl⟩ := hi64 v0 (by simp)
        obtain ⟨r1, rfl⟩ := hi64 v1 (by simp)
        dsimp only
        have h1 : spec.post args [.i64 r0, .i64 r1] ∗ (rwRegionsOwn rw ∗ R) ⊢
            rwRegionsOwn rw ∗ (spec.post args [.i64 r0, .i64 r1] ∗ R) := by sep_perm
        have h2 : rwRegionsOwn rw ∗ (spec.post args [.i64 r0, .i64 r1] ∗ R) ⊢
            rwRegionsOwn rw ∗ |==> (regionsOwn ro ∗ P' r0 r1) :=
          sepConj_mono_right (rwRegionsOwn rw) (hpost r0 r1)
        exact Entails.trans h1 (Entails.trans h2 (Entails.trans (bupd_frame_l _ _) (bupd_mono (by sep_perm))))
    | [] | [_] | _ :: _ :: _ :: _ => simp at hlen
  · intro rv hlen hi64
    match rv with
    | [v0, v1] =>
        obtain ⟨r0, rfl⟩ := hi64 v0 (by simp)
        obtain ⟨r1, rfl⟩ := hi64 v1 (by simp)
        exact hk r0 r1
    | [] | [_] | _ :: _ :: _ :: _ => simp at hlen

/-- Indirect 1-return call combinator (`blr`, `rc = 1`) that exposes `regionsOwn ro` to the
    callee precondition and restores `regionsOwn ro` from the callee postcondition, while
    framing `rwRegionsOwn rw` automatically. -/
theorem mprog_callIndirect1_with_ro {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {target : BitVec 64} {args : List Val} {k : List Val → MProg α}
    {rw : List RWRegion} {P R : SepProp} {P' : BitVec 64 → SepProp}
    {Q : α → List RWRegion → SepProp} {spec : IRCallSpec}
    (hcall : callees.hasCallAddr target spec)
    (hpre : regionsOwn ro ∗ P ⊢ |==> (spec.pre args ∗ R))
    (hpost : ∀ r0 : BitVec 64, spec.post args [.i64 r0] ∗ R ⊢ |==> (regionsOwn ro ∗ P' r0))
    (hk : ∀ r0 : BitVec 64, MProgOk callees ro tailPost (k [.i64 r0]) rw (P' r0) Q tailReclaim) :
    MProgOk callees ro tailPost (.callIndirect target args 1 k) rw P Q tailReclaim := by
  refine MProgOk.callIndirect hcall (R := rwRegionsOwn rw ∗ R)
    (rwOf := fun _ => rw)
    (pOf := fun rv => match rv with | [.i64 r0] => P' r0 | _ => ⌜False⌝) ?_ ?_ ?_
  · have h1 : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢
        rwRegionsOwn rw ∗ |==> (spec.pre args ∗ R) :=
      sepConj_mono_right (rwRegionsOwn rw) hpre
    exact Entails.trans h1 (Entails.trans (bupd_frame_l _ _) (bupd_mono (by sep_perm)))
  · intro rv hlen hi64
    match rv with
    | [v] =>
        obtain ⟨r0, rfl⟩ := hi64 v (by simp)
        dsimp only
        have h1 : spec.post args [.i64 r0] ∗ (rwRegionsOwn rw ∗ R) ⊢
            rwRegionsOwn rw ∗ (spec.post args [.i64 r0] ∗ R) := by sep_perm
        have h2 : rwRegionsOwn rw ∗ (spec.post args [.i64 r0] ∗ R) ⊢
            rwRegionsOwn rw ∗ |==> (regionsOwn ro ∗ P' r0) :=
          sepConj_mono_right (rwRegionsOwn rw) (hpost r0)
        exact Entails.trans h1 (Entails.trans h2 (Entails.trans (bupd_frame_l _ _) (bupd_mono (by sep_perm))))
    | [] | _ :: _ :: _ => simp at hlen
  · intro rv hlen hi64
    match rv with
    | [v] =>
        obtain ⟨r0, rfl⟩ := hi64 v (by simp)
        exact hk r0
    | [] | _ :: _ :: _ => simp at hlen

/-- Postcondition-reducing 0-return call step (used by `mprog_call`). -/
theorem mprog_call0_step {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {sym : SymId} {args : List Val} {k : List Val → MProg α}
    {rw : List RWRegion} {P R postP : SepProp}
    {Q : α → List RWRegion → SepProp} {spec : IRCallSpec}
    (hcall : callees.hasCall sym spec)
    (hpre : P ⊢ |==> (spec.pre args ∗ R))
    (hpostEq : spec.post args [] = postP)
    (hk : MProgOk callees ro tailPost (k []) rw (postP ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.call sym args 0 k) rw P Q tailReclaim :=
  mprog_call0_bind hcall hpre (by rw [hpostEq]; exact bupd_intro _) hk

/-- Empty-frame specialization of `mprog_call0_step` avoiding trailing `∗ emp`. -/
theorem mprog_call0_step_emp {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {sym : SymId} {args : List Val} {k : List Val → MProg α}
    {rw : List RWRegion} {P postP : SepProp}
    {Q : α → List RWRegion → SepProp} {spec : IRCallSpec}
    (hcall : callees.hasCall sym spec)
    (hpre : P ⊢ |==> (spec.pre args ∗ emp))
    (hpostEq : spec.post args [] = postP)
    (hk : MProgOk callees ro tailPost (k []) rw postP Q tailReclaim) :
    MProgOk callees ro tailPost (.call sym args 0 k) rw P Q tailReclaim :=
  mprog_call0_bind hcall hpre (by rw [hpostEq, sepConj_emp]; exact bupd_intro _) hk

/-- Postcondition-reducing 1-return call step (used by `mprog_call`). -/
theorem mprog_call1_step {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {sym : SymId} {args : List Val} {k : List Val → MProg α}
    {rw : List RWRegion} {P R : SepProp} {postP : BitVec 64 → SepProp}
    {Q : α → List RWRegion → SepProp} {spec : IRCallSpec}
    (hcall : callees.hasCall sym spec)
    (hpre : P ⊢ |==> (spec.pre args ∗ R))
    (hpostEq : ∀ r0 : BitVec 64, spec.post args [.i64 r0] = postP r0)
    (hk : ∀ r0 : BitVec 64, MProgOk callees ro tailPost (k [.i64 r0]) rw (postP r0 ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.call sym args 1 k) rw P Q tailReclaim :=
  mprog_call1_bind hcall hpre (fun r0 => by rw [hpostEq r0]; exact bupd_intro _) hk

/-- Empty-frame specialization of `mprog_call1_step` avoiding trailing `∗ emp`. -/
theorem mprog_call1_step_emp {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {sym : SymId} {args : List Val} {k : List Val → MProg α}
    {rw : List RWRegion} {P : SepProp} {postP : BitVec 64 → SepProp}
    {Q : α → List RWRegion → SepProp} {spec : IRCallSpec}
    (hcall : callees.hasCall sym spec)
    (hpre : P ⊢ |==> (spec.pre args ∗ emp))
    (hpostEq : ∀ r0 : BitVec 64, spec.post args [.i64 r0] = postP r0)
    (hk : ∀ r0 : BitVec 64, MProgOk callees ro tailPost (k [.i64 r0]) rw (postP r0) Q tailReclaim) :
    MProgOk callees ro tailPost (.call sym args 1 k) rw P Q tailReclaim :=
  mprog_call1_bind hcall hpre (fun r0 => by rw [hpostEq r0, sepConj_emp]; exact bupd_intro _) hk

/-- Postcondition-reducing 2-return call step (used by `mprog_call`). -/
theorem mprog_call2_step {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {sym : SymId} {args : List Val} {k : List Val → MProg α}
    {rw : List RWRegion} {P R : SepProp} {postP : BitVec 64 → BitVec 64 → SepProp}
    {Q : α → List RWRegion → SepProp} {spec : IRCallSpec}
    (hcall : callees.hasCall sym spec)
    (hpre : P ⊢ |==> (spec.pre args ∗ R))
    (hpostEq : ∀ r0 r1 : BitVec 64, spec.post args [.i64 r0, .i64 r1] = postP r0 r1)
    (hk : ∀ r0 r1 : BitVec 64,
      MProgOk callees ro tailPost (k [.i64 r0, .i64 r1]) rw (postP r0 r1 ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost (.call sym args 2 k) rw P Q tailReclaim :=
  mprog_call2_bind hcall hpre (fun r0 r1 => by rw [hpostEq r0 r1]; exact bupd_intro _) hk

/-- Empty-frame specialization of `mprog_call2_step` avoiding trailing `∗ emp`. -/
theorem mprog_call2_step_emp {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {sym : SymId} {args : List Val} {k : List Val → MProg α}
    {rw : List RWRegion} {P : SepProp} {postP : BitVec 64 → BitVec 64 → SepProp}
    {Q : α → List RWRegion → SepProp} {spec : IRCallSpec}
    (hcall : callees.hasCall sym spec)
    (hpre : P ⊢ |==> (spec.pre args ∗ emp))
    (hpostEq : ∀ r0 r1 : BitVec 64, spec.post args [.i64 r0, .i64 r1] = postP r0 r1)
    (hk : ∀ r0 r1 : BitVec 64,
      MProgOk callees ro tailPost (k [.i64 r0, .i64 r1]) rw (postP r0 r1) Q tailReclaim) :
    MProgOk callees ro tailPost (.call sym args 2 k) rw P Q tailReclaim :=
  mprog_call2_bind hcall hpre (fun r0 r1 => by rw [hpostEq r0 r1, sepConj_emp]; exact bupd_intro _) hk

/-! ## `MProgOk` Separation-Logic & Return Combinators -/

/-- Extract a leading pure conjunct inside a framed left conjunct `((⌜φ⌝ ∗ P) ∗ R)` — the exact
    shape left by `mprog_call` when a callee postcondition starts with `⌜φ⌝`. -/
theorem mprog_pure_left_sep {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {rw : List RWRegion} {φ : Prop} {P R : SepProp}
    {Q : α → List RWRegion → SepProp}
    (hk : φ → MProgOk callees ro tailPost p rw (P ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost p rw ((⌜φ⌝ ∗ P) ∗ R) Q tailReclaim :=
  .conseq_pre (by sep_perm) (.pure_left hk)

/-- Extract a pure conjunct `⌜φ⌝` from the residual frame `P` via an explicit entailment
    `P ⊢ ⌜φ⌝ ∗ P'`. -/
theorem mprog_pure_left_ent {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {rw : List RWRegion} {P P' : SepProp}
    {Q : α → List RWRegion → SepProp} {φ : Prop}
    (hpre : P ⊢ ⌜φ⌝ ∗ P')
    (hk : φ → MProgOk callees ro tailPost p rw P' Q tailReclaim) :
    MProgOk callees ro tailPost p rw P Q tailReclaim :=
  .conseq_pre hpre (.pure_left hk)

/-- Eliminate a separation-logic existential framed on the left `((∃ₛ x, Φ x) ∗ R)` — the exact
    shape left by `mprog_call` when a callee postcondition starts with `∃ₛ x`. -/
theorem mprog_exists_left_sep {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α β : Type} {p : MProg α} {rw : List RWRegion} {R : SepProp}
    {Φ : β → SepProp} {Q : α → List RWRegion → SepProp}
    (hk : ∀ x : β, MProgOk callees ro tailPost p rw (Φ x ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost p rw ((∃ₛ x, Φ x) ∗ R) Q tailReclaim :=
  .conseq_pre (Entails.of_eq (sepExists_sepConj_left Φ R)) (.exists_left hk)

/-- Eliminate a separation-logic existential `∃ₛ x, Φ x` from `P` via an explicit entailment
    `P ⊢ (∃ₛ x, Φ x) ∗ R`. -/
theorem mprog_exists_left_ent {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α β : Type} {p : MProg α} {rw : List RWRegion} {P R : SepProp}
    {Φ : β → SepProp} {Q : α → List RWRegion → SepProp}
    (hpre : P ⊢ (∃ₛ x, Φ x) ∗ R)
    (hk : ∀ x : β, MProgOk callees ro tailPost p rw (Φ x ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost p rw P Q tailReclaim :=
  .conseq_pre hpre (mprog_exists_left_sep hk)

/-- Split a separation-logic disjunction `P1 ∨ₛ P2` at the head of `MProgOk`. -/
theorem MProgOk.or_left {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {rw : List RWRegion} {P1 P2 : SepProp}
    {Q : α → List RWRegion → SepProp}
    (h1 : MProgOk callees ro tailPost p rw P1 Q tailReclaim)
    (h2 : MProgOk callees ro tailPost p rw P2 Q tailReclaim) :
    MProgOk callees ro tailPost p rw (P1 ∨ₛ P2) Q tailReclaim := by
  refine .conseq_pre (P' := ∃ₛ b : Bool, if b then P1 else P2) ?_
    (.exists_left (Φ := fun b : Bool => if b then P1 else P2) fun b => ?_)
  · exact sepOr_elim
      (sepExists_intro (Φ := fun b : Bool => if b then P1 else P2) true)
      (sepExists_intro (Φ := fun b : Bool => if b then P1 else P2) false)
  · cases b
    · exact h2
    · exact h1

/-- Split a separation-logic disjunction framed on the left `((P1 ∨ₛ P2) ∗ R)`. -/
theorem mprog_or_left_sep {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {rw : List RWRegion} {P1 P2 R : SepProp}
    {Q : α → List RWRegion → SepProp}
    (h1 : MProgOk callees ro tailPost p rw (P1 ∗ R) Q tailReclaim)
    (h2 : MProgOk callees ro tailPost p rw (P2 ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost p rw ((P1 ∨ₛ P2) ∗ R) Q tailReclaim :=
  .conseq_pre (Entails.of_eq (sepOr_sepConj_left P1 P2 R)) (.or_left h1 h2)

/-- Split a separation-logic disjunction `P1 ∨ₛ P2` from `P` via an explicit entailment
    `P ⊢ (P1 ∨ₛ P2) ∗ R`. -/
theorem mprog_or_left_ent {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {rw : List RWRegion} {P P1 P2 R : SepProp}
    {Q : α → List RWRegion → SepProp}
    (hpre : P ⊢ (P1 ∨ₛ P2) ∗ R)
    (h1 : MProgOk callees ro tailPost p rw (P1 ∗ R) Q tailReclaim)
    (h2 : MProgOk callees ro tailPost p rw (P2 ∗ R) Q tailReclaim) :
    MProgOk callees ro tailPost p rw P Q tailReclaim :=
  .conseq_pre hpre (mprog_or_left_sep h1 h2)

/-- Extract the multi-table `readStateMem16` evaluation law for all regions in `ro` directly into
    the local context of an `MProgOk` proof without consuming any ownership. -/
theorem MProgOk.extract_ro_readStateMem16 {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {rw : List RWRegion} {P : SepProp}
    {Q : α → List RWRegion → SepProp}
    (hk : (∀ base dq bs, (base, dq, bs) ∈ ro →
        ∀ off, off + 16 ≤ bs.length →
          readStateMem16 (sepRegionsToMem ro) rw (base + BitVec.ofNat 64 off) =
            some (Carbon.Pure.readSlice bs off 16)) →
      MProgOk callees ro tailPost p rw P Q tailReclaim) :
    MProgOk callees ro tailPost p rw P Q tailReclaim :=
  MProgOk.assert_pure
    (Entails.trans (by sep_perm : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢
        (rwRegionsOwn rw ∗ regionsOwn ro) ∗ P)
      (Entails.trans (sepConj_elim_left _ _) (rwRegionsOwn_regionsOwn_readStateMem16 rw ro)))
    hk

/-- Return from `MProgOk` with `rw = []` and `ro = []`, discharging `bupd_intro` and empty region
    resources automatically. -/
theorem mprog_ret_frame {callees : CalleeEnv}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {a : α} {P : SepProp} {Q : α → List RWRegion → SepProp}
    (hpost : P ⊢ Q a []) :
    MProgOk callees [] tailPost (.ret a) [] P Q tailReclaim := by
  refine .ret ?_
  simp only [rwRegionsOwn, regionsOwn, emp_sepConj]
  exact Entails.trans hpost (bupd_intro _)

/-- Return from `MProgOk` when `fn.allocas = []`, `rw = []`, and `ro = []`: strips
    `rwRegionsOwn []`, `regionsOwn []`, `allocasUninit ab [] 0`, and `bupd_intro`. -/
theorem mprog_ret_noalloca {callees : CalleeEnv}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {a : α} {ab : AllocaId → BitVec 64}
    {P : SepProp} {post : α → SepProp}
    (hpost : P ⊢ post a) :
    MProgOk callees [] tailPost (.ret a) [] P
      (fun rv _ => post rv ∗ allocasUninit ab [] 0) tailReclaim := by
  refine .ret ?_
  simp only [rwRegionsOwn, regionsOwn, emp_sepConj, allocasUninit, sepConj_emp]
  exact Entails.trans hpost (bupd_intro _)

/-- Return from `MProgOk` when `ro = []` and `rw` matches `allocas` (with no leftover caller `rw`):
    reclaims `allocas` into `allocasUninit ab allocas 0` and strips `regionsOwn []` + `bupd_intro`. -/
theorem mprog_ret_alloca {callees : CalleeEnv}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {a : α} {ab : AllocaId → BitVec 64} {allocas : List Nat}
    {rw : List RWRegion} {P : SepProp} {post : α → SepProp}
    (hmatch : AllocaRegionsMatch ab allocas rw)
    (hpost : P ⊢ post a)
    (hdrop : rw.drop allocas.length = [] := by rfl) :
    MProgOk callees [] tailPost (.ret a) rw P
      (fun rv _ => post rv ∗ allocasUninit ab allocas 0) tailReclaim := by
  refine .ret ?_
  have hrec := AllocaRegionsMatch_reclaim hmatch
  rw [hdrop] at hrec
  simp only [rwRegionsOwn, regionsOwn, emp_sepConj, sepConj_emp] at hrec ⊢
  have h1 : rwRegionsOwn rw ∗ P ⊢ |==> (allocasUninit ab allocas 0 ∗ P) :=
    Entails.trans (sepConj_mono_left P hrec) (bupd_frame_r _ _)
  exact Entails.trans h1 (bupd_mono (Entails.trans (sepConj_mono_right _ hpost) (by sep_perm)))

/-- Ergonomic return rule that automatically reclaims the leading `allocas.length` stack-alloca
    regions of `rw` into `allocasUninit ab allocas 0`. -/
theorem MProgOk.ret_reclaim {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {a : α}
    {ab : AllocaId → BitVec 64} {allocas : List Nat}
    {rw : List RWRegion} {P : SepProp} {post : α → SepProp}
    (hmatch : AllocaRegionsMatch ab allocas rw)
    (hpost : rwRegionsOwn (rw.drop allocas.length) ∗ regionsOwn ro ∗ P ⊢ |==> post a) :
    MProgOk callees ro tailPost (.ret a) rw P
      (fun x _ => post x ∗ allocasUninit ab allocas 0) tailReclaim := by
  refine .ret ?_
  have hrec := AllocaRegionsMatch_reclaim hmatch
  have h1 : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢
      |==> (allocasUninit ab allocas 0 ∗ (rwRegionsOwn (rw.drop allocas.length) ∗ regionsOwn ro ∗ P)) :=
    Entails.trans (sepConj_mono_left (regionsOwn ro ∗ P) hrec)
      (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm)))
  have h2 : allocasUninit ab allocas 0 ∗ (rwRegionsOwn (rw.drop allocas.length) ∗ regionsOwn ro ∗ P) ⊢
      |==> (post a ∗ allocasUninit ab allocas 0) :=
    Entails.trans (sepConj_mono_right (allocasUninit ab allocas 0) hpost)
      (Entails.trans (bupd_frame_l _ _) (bupd_mono (by sep_perm)))
  exact bupd_entails_trans h1 h2

/-- Ergonomic direct tail-call rule that reclaims leading `allocas` into `allocasUninit` before
    transferring control to the tail callee. Matches `IRFnOk`'s `tailPost` for both empty and
    non-empty `allocas`. -/
theorem MProgOk.tailCall_reclaim {callees : CalleeEnv} {ro : List SepRegion}
    {α : Type} {sym : SymId} {args : List Val}
    {ab : AllocaId → BitVec 64} {allocas : List Nat}
    {rw : List RWRegion} {P : SepProp} {post : List Val → SepProp}
    {Q : α → List RWRegion → SepProp} {spec : IRCallSpec} {R : SepProp}
    (hmatch : AllocaRegionsMatch ab allocas rw)
    (hcall : callees.hasCall sym spec)
    (hpre : rwRegionsOwn (rw.drop allocas.length) ∗ regionsOwn ro ∗ P ⊢ |==> (spec.pre args ∗ R))
    (hret : ∀ rv : List Val, spec.post args rv ∗ R ⊢ |==> post rv) :
    MProgOk callees ro (allocaTailPost ab allocas post) (.tailCall sym args) rw P Q
      (allocaTailReclaim ab allocas) := by
  cases allocas with
  | nil =>
      simp only [allocaTailPost, allocaTailReclaim]
      simp only [List.length_nil, List.drop_zero] at hpre
      refine .tailCall (R := R ∗ allocasUninit ab [] 0) hcall ?_ ?_
      · simp only [tailPreWith, allocasUninit, sepConj_emp]
        exact hpre
      · intro rv
        simp only [allocasUninit, sepConj_emp]
        exact hret rv
  | cons sz rest =>
      simp only [allocaTailPost, allocaTailReclaim]
      refine .tailCall (R := R) hcall ?_ hret
      simp only [tailPreWith]
      have hrec := AllocaRegionsMatch_reclaim hmatch
      have h1 : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢
          |==> (allocasUninit ab (sz :: rest) 0 ∗
            (rwRegionsOwn (rw.drop (sz :: rest).length) ∗ regionsOwn ro ∗ P)) :=
        Entails.trans (sepConj_mono_left (regionsOwn ro ∗ P) hrec)
          (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm)))
      have h2 : allocasUninit ab (sz :: rest) 0 ∗
          (rwRegionsOwn (rw.drop (sz :: rest).length) ∗ regionsOwn ro ∗ P) ⊢
          |==> (spec.pre args ∗ allocasUninit ab (sz :: rest) 0 ∗ R) :=
        Entails.trans (sepConj_mono_right (allocasUninit ab (sz :: rest) 0) hpre)
          (Entails.trans (bupd_frame_l _ _) (bupd_mono (by sep_perm)))
      exact bupd_entails_trans h1 h2

/-- Ergonomic indirect tail-call rule that reclaims leading `allocas` into `allocasUninit` before
    transferring control to the tail callee. Matches `IRFnOk`'s `tailPost` for both empty and
    non-empty `allocas`. -/
theorem MProgOk.tailCallIndirect_reclaim {callees : CalleeEnv} {ro : List SepRegion}
    {α : Type} {target : BitVec 64} {args : List Val}
    {ab : AllocaId → BitVec 64} {allocas : List Nat}
    {rw : List RWRegion} {P : SepProp} {post : List Val → SepProp}
    {Q : α → List RWRegion → SepProp} {spec : IRCallSpec} {R : SepProp}
    (hmatch : AllocaRegionsMatch ab allocas rw)
    (hcall : callees.hasCallAddr target spec)
    (hpre : rwRegionsOwn (rw.drop allocas.length) ∗ regionsOwn ro ∗ P ⊢ |==> (spec.pre args ∗ R))
    (hret : ∀ rv : List Val, spec.post args rv ∗ R ⊢ |==> post rv) :
    MProgOk callees ro (allocaTailPost ab allocas post)
      (.tailCallIndirect target args) rw P Q (allocaTailReclaim ab allocas) := by
  cases allocas with
  | nil =>
      simp only [allocaTailPost, allocaTailReclaim]
      simp only [List.length_nil, List.drop_zero] at hpre
      refine .tailCallIndirect (R := R ∗ allocasUninit ab [] 0) hcall ?_ ?_
      · simp only [tailPreWith, allocasUninit, sepConj_emp]
        exact hpre
      · intro rv
        simp only [allocasUninit, sepConj_emp]
        exact hret rv
  | cons sz rest =>
      simp only [allocaTailPost, allocaTailReclaim]
      refine .tailCallIndirect (R := R) hcall ?_ hret
      simp only [tailPreWith]
      have hrec := AllocaRegionsMatch_reclaim hmatch
      have h1 : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢
          |==> (allocasUninit ab (sz :: rest) 0 ∗
            (rwRegionsOwn (rw.drop (sz :: rest).length) ∗ regionsOwn ro ∗ P)) :=
        Entails.trans (sepConj_mono_left (regionsOwn ro ∗ P) hrec)
          (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm)))
      have h2 : allocasUninit ab (sz :: rest) 0 ∗
          (rwRegionsOwn (rw.drop (sz :: rest).length) ∗ regionsOwn ro ∗ P) ⊢
          |==> (spec.pre args ∗ allocasUninit ab (sz :: rest) 0 ∗ R) :=
        Entails.trans (sepConj_mono_right (allocasUninit ab (sz :: rest) 0) hpre)
          (Entails.trans (bupd_frame_l _ _) (bupd_mono (by sep_perm)))
      exact bupd_entails_trans h1 h2

/-! ## Inversion Helpers for `MProgOk` into `wpOps` -/

/-- One-step non-structural obligation for `MProgOk` on a concrete `MProg` constructor. -/
private def MProgOkStep (callees : CalleeEnv) (ro : List SepRegion)
    (tailPost : List Val → SepProp) (tailReclaim : Option SepProp) {α : Type} :
    MProg α → List RWRegion → SepProp → (α → List RWRegion → SepProp) → Prop
  | .ret a, rw, P, Q =>
      (rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> Q a rw)
  | .fail, _, _, _ => False
  | .undef64 k, rw, P, Q =>
      ∀ v : BitVec 64, MProgOk callees ro tailPost (k v) rw P Q tailReclaim
  | .readMem addr w k, rw, P, Q =>
      (∃ bs, readStateMem (sepRegionsToMem ro) rw addr w = some bs ∧
        MProgOk callees ro tailPost (k bs) rw P Q tailReclaim) ∨
      (∃ dq bs R, bs.length = w.bytes ∧ (P ⊢ ptsTo addr dq bs ∗ R) ∧
        MProgOk callees ro tailPost (k bs) rw (ptsTo addr dq bs ∗ R) Q tailReclaim)
  | .readMem16 addr k, rw, P, Q =>
      (∃ bs, readStateMem16 (sepRegionsToMem ro) rw addr = some bs ∧
        MProgOk callees ro tailPost (k bs) rw P Q tailReclaim) ∨
      (∃ dq bs R, bs.length = 16 ∧ (P ⊢ ptsTo addr dq bs ∗ R) ∧
        MProgOk callees ro tailPost (k bs) rw (ptsTo addr dq bs ∗ R) Q tailReclaim)
  | .readMem32 addr k, rw, P, Q =>
      ∃ bs, readStateMem32 (sepRegionsToMem ro) rw addr = some bs ∧
        MProgOk callees ro tailPost (k bs) rw P Q tailReclaim
  | .readMemN addr len k, rw, P, Q =>
      ∃ bs, readStateMemN (sepRegionsToMem ro) rw addr len = some bs ∧
        MProgOk callees ro tailPost (k bs) rw P Q tailReclaim
  | .writeMem addr patch k, rw, P, Q =>
      ∃ rw', writeRWRegions rw addr patch = some rw' ∧
        MProgOk callees ro tailPost k rw' P Q tailReclaim
  | .readAtomic addr w k, rw, P, Q =>
      ∃ bs, w.isAligned addr = true ∧
        readStateMem (sepRegionsToMem ro) rw addr w = some bs ∧
        MProgOk callees ro tailPost (k bs) rw P Q tailReclaim
  | .writeAtomic addr w patch k, rw, P, Q =>
      ∃ rw', w.isAligned addr = true ∧ patch.length = w.bytes ∧
        writeRWRegions rw addr patch = some rw' ∧
        MProgOk callees ro tailPost k rw' P Q tailReclaim
  | .atomicRmwOp op w addr val k, rw, P, Q =>
      ∃ oldBs rw', w.isAligned addr = true ∧
        readRWRegions rw addr w = .hit oldBs ∧
        writeRWRegions rw addr (encodeAtomicRmwBytes op w oldBs (.i64 val)) = some rw' ∧
        MProgOk callees ro tailPost (k oldBs) rw' P Q tailReclaim
  | .casOp w addr cmp newVal k, rw, P, Q =>
      ∃ oldBs rw', w.isAligned addr = true ∧
        readRWRegions rw addr w = .hit oldBs ∧
        writeRWRegions rw addr (encodeCasBytes w oldBs (.i64 cmp) (.i64 newVal)) = some rw' ∧
        MProgOk callees ro tailPost (k oldBs) rw' P Q tailReclaim
  | .stxrOp w addr patch k, rw, P, Q =>
      ∃ fuel oldBs rw' R, w.isAligned addr = true ∧ patch.length = w.bytes ∧
        readRWRegions rw addr w = .hit oldBs ∧
        writeRWRegions rw addr patch = some rw' ∧
        (P ⊢ exclFuel fuel ∗ R) ∧
        MProgOk callees ro tailPost (k 0#32) rw' (exclFuel fuel ∗ R) Q tailReclaim ∧
        (0 < fuel → MProgOk callees ro tailPost (k 1#32) rw (exclFuel (fuel - 1) ∗ R) Q tailReclaim)
  | .call sym args rc k, rw, P, Q =>
      ∃ (spec : IRCallSpec) (R : SepProp) (rwOf : List Val → List RWRegion)
        (pOf : List Val → SepProp),
        callees.hasCall sym spec ∧
        (rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> (spec.pre args ∗ R)) ∧
        (∀ rv : List Val, rv.length = rc → (∀ v ∈ rv, ∃ x : BitVec 64, v = .i64 x) →
          spec.post args rv ∗ R ⊢ |==> (rwRegionsOwn (rwOf rv) ∗ regionsOwn ro ∗ pOf rv)) ∧
        (∀ rv : List Val, rv.length = rc → (∀ v ∈ rv, ∃ x : BitVec 64, v = .i64 x) →
          MProgOk callees ro tailPost (k rv) (rwOf rv) (pOf rv) Q tailReclaim)
  | .callIndirect target args rc k, rw, P, Q =>
      ∃ (spec : IRCallSpec) (R : SepProp) (rwOf : List Val → List RWRegion)
        (pOf : List Val → SepProp),
        callees.hasCallAddr target spec ∧
        (rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> (spec.pre args ∗ R)) ∧
        (∀ rv : List Val, rv.length = rc → (∀ v ∈ rv, ∃ x : BitVec 64, v = .i64 x) →
          spec.post args rv ∗ R ⊢ |==> (rwRegionsOwn (rwOf rv) ∗ regionsOwn ro ∗ pOf rv)) ∧
        (∀ rv : List Val, rv.length = rc → (∀ v ∈ rv, ∃ x : BitVec 64, v = .i64 x) →
          MProgOk callees ro tailPost (k rv) (rwOf rv) (pOf rv) Q tailReclaim)
  | .tailCall sym args, rw, P, _ =>
      ∃ spec R, callees.hasCall sym spec ∧
        (rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> tailPreWith (spec.pre args) R tailReclaim) ∧
        (∀ rv : List Val, spec.post args rv ∗ R ⊢ |==> tailPost rv)
  | .tailCallIndirect target args, rw, P, _ =>
      ∃ spec R, callees.hasCallAddr target spec ∧
        (rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> tailPreWith (spec.pre args) R tailReclaim) ∧
        (∀ rv : List Val, spec.post args rv ∗ R ⊢ |==> tailPost rv)
  | .callNoRet sym args, rw, P, _ =>
      ∃ spec R, callees.hasCall sym spec ∧
        (rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> (spec.pre args ∗ R)) ∧
        (∀ rv : List Val, spec.post args rv ⊢ ⌜False⌝)

/-- Lift structural rules (`bupd`, `pure_left`, `exists_left`) of `MProgOk` into `wpOps`,
    exposing the first non-structural constructor on `p` via `MProgOkStep`. -/
private theorem mprogOk_lift_wpOps
    {callees : CalleeEnv} {ab : AllocaId → BitVec 64}
    {ro : List SepRegion} {tailPost : List Val → SepProp}
    {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {rw : List RWRegion} {P : SepProp}
    {Q : α → List RWRegion → SepProp}
    {ops : List Op} {env : List Val} {kWp : List Val → SepProp → Prop}
    (hok : MProgOk callees ro tailPost p rw P Q tailReclaim)
    (hstep : ∀ rw' P',
      MProgOkStep callees ro tailPost tailReclaim p rw' P' Q →
      wpOps callees ab ops env (rwRegionsOwn rw' ∗ regionsOwn ro ∗ P') kWp) :
    wpOps callees ab ops env (rwRegionsOwn rw ∗ regionsOwn ro ∗ P) kWp := by
  induction hok with
  | ret h => exact hstep _ _ h
  | undef64 hk => exact hstep _ _ hk
  | readMem hr hk => exact hstep _ _ (Or.inl ⟨_, hr, hk⟩)
  | readMemPtsTo hlen hpre hk => exact hstep _ _ (Or.inr ⟨_, _, _, hlen, hpre, hk⟩)
  | readMem16 hr hk => exact hstep _ _ (Or.inl ⟨_, hr, hk⟩)
  | readMem16PtsTo hlen hpre hk => exact hstep _ _ (Or.inr ⟨_, _, _, hlen, hpre, hk⟩)
  | readMem32 hr hk => exact hstep _ _ ⟨_, hr, hk⟩
  | readMemN hr hk => exact hstep _ _ ⟨_, hr, hk⟩
  | writeMem hw hk => exact hstep _ _ ⟨_, hw, hk⟩
  | readAtomic hal hr hk => exact hstep _ _ ⟨_, hal, hr, hk⟩
  | writeAtomic hal hlen hw hk => exact hstep _ _ ⟨_, hal, hlen, hw, hk⟩
  | atomicRmwOp hal hr hw hk => exact hstep _ _ ⟨_, _, hal, hr, hw, hk⟩
  | casOp hal hr hw hk => exact hstep _ _ ⟨_, _, hal, hr, hw, hk⟩
  | stxrOp hal hlen hr hw hfuel hkS hkF =>
      exact hstep _ _ ⟨_, _, _, _, hal, hlen, hr, hw, hfuel, hkS, hkF⟩
  | call hc hp hpost hn => exact hstep _ _ ⟨_, _, _, _, hc, hp, hpost, hn⟩
  | callIndirect hc hp hpost hn => exact hstep _ _ ⟨_, _, _, _, hc, hp, hpost, hn⟩
  | tailCall hc hp hr => exact hstep _ _ ⟨_, _, hc, hp, hr⟩
  | tailCallIndirect hc hp hr => exact hstep _ _ ⟨_, _, hc, hp, hr⟩
  | callNoRet hc hp hf => exact hstep _ _ ⟨_, _, hc, hp, hf⟩
  | bupd hupd _ ih => exact wpOps_bupd hupd (ih hstep)
  | pure_left _ ih =>
      rw [← sepConj_assoc, sepConj_comm (rwRegionsOwn _ ∗ regionsOwn ro), sepConj_assoc]
      exact wpOps_pure_left fun hφ => wpOps.conseq (by sep_perm) (ih hφ hstep)
  | exists_left _ ih =>
      rw [← sepConj_assoc, sepExists_sepConj_right]
      exact wpOps_exists_left fun x => wpOps.conseq (by sep_perm) (ih x hstep)
  | materialize_uninit addr len _ ih =>
      refine wpOps_materialize_uninit_pre addr len (by sep_perm) fun bs hbs => ?_
      exact wpOps.conseq (by sep_perm) (ih bs hbs hstep)

/-! ## Once-and-for-All Soundness of `evalMonadicOps` and `evalMonadicFuel` -/

/-- Soundness of straight-line monadic operation evaluation into `VDec.IR.wpOps`.
    Handles all `.pure` ops (including `.allocaAddr`), `.undef64`, `.load`, `.loadPair64`,
    `.loadD`, `.loadQ`, `.store`, `.storePair64`, `.storeD`, `.storeQ`, `.call`, and
    `.callIndirect`. -/
theorem evalMonadicOps_sound
    {callees : CalleeEnv} {ab : AllocaId → BitVec 64}
    {ro : List SepRegion} {tailPost : List Val → SepProp}
    {tailReclaim : Option SepProp}
    {α : Type} {ops : List Op} {env : List Val}
    {k : List Val → MProg α} {rw : List RWRegion} {P : SepProp}
    {Q : α → List RWRegion → SepProp}
    {kWp : List Val → SepProp → Prop}
    (hok : MProgOk callees ro tailPost
      ((evalMonadicOps callees.symAddr ab ops env).bind k) rw P Q tailReclaim)
    (hcont : ∀ env' rw' P',
      MProgOk callees ro tailPost (k env') rw' P' Q tailReclaim →
      wpOps callees ab [] env' (rwRegionsOwn rw' ∗ regionsOwn ro ∗ P') kWp) :
    wpOps callees ab ops env (rwRegionsOwn rw ∗ regionsOwn ro ∗ P) kWp := by
  induction ops generalizing env rw P with
  | nil =>
      exact hcont env rw P hok
  | cons op rest ih =>
      cases op with
      | pure pop argIdxs =>
          exact wpOps_pure_intro (ih hok)
      | undef64 =>
          simp only [evalMonadicOps, MProg.undef64_bind] at hok
          refine mprogOk_lift_wpOps hok fun rw' P' hnext => ?_
          exact wpOps_undef64_intro fun v => ih (hnext v)
      | load w signed out64 addrIdx =>
          simp only [evalMonadicOps, MProg.readMem_bind] at hok
          refine mprogOk_lift_wpOps hok fun rw' P' hstep => ?_
          rcases hstep with ⟨bs, hr, hnext⟩ | ⟨dq, bs, R, hlen, hpre, hnext⟩
          · obtain ⟨dq, Rmem, hlen, hsplit, hunsplit⟩ := readStateMem_sound hr
            refine wpOps_step ⟨dq, bs, Rmem ∗ P', hlen, ?_, ?_⟩
            · exact Entails.trans (by sep_perm)
                (Entails.trans (sepConj_mono_left P' hsplit) (by sep_perm))
            · refine wpOps.conseq ?_ (ih hnext)
              exact Entails.trans (by sep_perm)
                (Entails.trans (sepConj_mono_left P' hunsplit) (by sep_perm))
          · refine wpOps_step ⟨dq, bs, rwRegionsOwn rw' ∗ regionsOwn ro ∗ R, hlen, ?_, ?_⟩
            · exact Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ hpre)) (by sep_perm)
            · exact wpOps.conseq (by sep_perm) (ih hnext)
      | loadPair64 addrIdx =>
          simp only [evalMonadicOps, MProg.readMem16_bind] at hok
          refine mprogOk_lift_wpOps hok fun rw' P' hstep => ?_
          rcases hstep with ⟨bs, hr, hnext⟩ | ⟨dq, bs, R, hlen, hpre, hnext⟩
          · obtain ⟨dq, Rmem, hlen1, hlen2, hsplit, hunsplit⟩ := readStateMem16_sound hr
            refine wpOps_step ⟨dq, bs.take 8, bs.drop 8, Rmem ∗ P', hlen1, hlen2, ?_, ?_⟩
            · exact Entails.trans (by sep_perm)
                (Entails.trans (sepConj_mono_left P' hsplit) (by sep_perm))
            · refine wpOps.conseq ?_ (ih hnext)
              exact Entails.trans (by sep_perm)
                (Entails.trans (sepConj_mono_left P' hunsplit) (by sep_perm))
          · have hlen1 : (bs.take 8).length = 8 := by simp [hlen]
            have hlen2 : (bs.drop 8).length = 8 := by simp [hlen]
            have hjoin : ptsTo (envGet env addrIdx).as64 dq bs =
                (ptsTo (envGet env addrIdx).as64 dq (bs.take 8) ∗
                  ptsTo ((envGet env addrIdx).as64 + 8#64) dq (bs.drop 8)) := by
              have h := ptsTo_append (addr := (envGet env addrIdx).as64) (dq := dq)
                (bs1 := bs.take 8) (bs2 := bs.drop 8) (by simp [hlen1, hlen2])
              simpa [List.take_append_drop, hlen1] using h
            refine wpOps_step ⟨dq, bs.take 8, bs.drop 8, rwRegionsOwn rw' ∗ regionsOwn ro ∗ R,
              hlen1, hlen2, ?_, ?_⟩
            · exact Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ hpre))
                (by rw [hjoin]; sep_perm)
            · exact wpOps.conseq (by rw [hjoin]; sep_perm) (ih hnext)
      | loadD addrIdx =>
          simp only [evalMonadicOps, MProg.readMem_bind] at hok
          refine mprogOk_lift_wpOps hok fun rw' P' hstep => ?_
          rcases hstep with ⟨bs, hr, hnext⟩ | ⟨dq, bs, R, hlen, hpre, hnext⟩
          · obtain ⟨dq, Rmem, hlen, hsplit, hunsplit⟩ := readStateMem_sound hr
            refine wpOps_step ⟨dq, bs, Rmem ∗ P', hlen, ?_, ?_⟩
            · exact Entails.trans (by sep_perm)
                (Entails.trans (sepConj_mono_left P' hsplit) (by sep_perm))
            · refine wpOps.conseq ?_ (ih hnext)
              exact Entails.trans (by sep_perm)
                (Entails.trans (sepConj_mono_left P' hunsplit) (by sep_perm))
          · refine wpOps_step ⟨dq, bs, rwRegionsOwn rw' ∗ regionsOwn ro ∗ R, hlen, ?_, ?_⟩
            · exact Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ hpre)) (by sep_perm)
            · exact wpOps.conseq (by sep_perm) (ih hnext)
      | loadQ addrIdx =>
          simp only [evalMonadicOps, MProg.readMem16_bind] at hok
          refine mprogOk_lift_wpOps hok fun rw' P' hstep => ?_
          rcases hstep with ⟨bs, hr, hnext⟩ | ⟨dq, bs, R, hlen, hpre, hnext⟩
          · obtain ⟨dq, Rmem, hlen, hsplit, hunsplit⟩ := readStateMem16_sound_contiguous hr
            refine wpOps_step ⟨dq, bs, Rmem ∗ P', hlen, ?_, ?_⟩
            · exact Entails.trans (by sep_perm)
                (Entails.trans (sepConj_mono_left P' hsplit) (by sep_perm))
            · refine wpOps.conseq ?_ (ih hnext)
              exact Entails.trans (by sep_perm)
                (Entails.trans (sepConj_mono_left P' hunsplit) (by sep_perm))
          · refine wpOps_step ⟨dq, bs, rwRegionsOwn rw' ∗ regionsOwn ro ∗ R, hlen, ?_, ?_⟩
            · exact Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ hpre)) (by sep_perm)
            · exact wpOps.conseq (by sep_perm) (ih hnext)
      | loadPairQ addrIdx =>
          simp only [evalMonadicOps, MProg.readMem32_bind] at hok
          refine mprogOk_lift_wpOps hok fun rw' P' ⟨bs, hr, hnext⟩ => ?_
          obtain ⟨dq, Rmem, hlen1, hlen2, hsplit, hunsplit⟩ := readStateMem32_sound hr
          refine wpOps_step ⟨dq, bs.take 16, bs.drop 16, Rmem ∗ P', hlen1, hlen2, ?_, ?_⟩
          · exact Entails.trans (by sep_perm)
              (Entails.trans (sepConj_mono_left P' hsplit) (by sep_perm))
          · refine wpOps.conseq ?_ (ih hnext)
            exact Entails.trans (by sep_perm)
              (Entails.trans (sepConj_mono_left P' hunsplit) (by sep_perm))
      | loadVecN q n addrIdx =>
          simp only [evalMonadicOps, MProg.readMemN_bind] at hok
          refine mprogOk_lift_wpOps hok fun rw' P' ⟨bs, hr, hnext⟩ => ?_
          obtain ⟨dq, Rmem, hlen, hsplit, hunsplit⟩ := readStateMemN_sound hr
          refine wpOps_step ⟨dq, bs, Rmem ∗ P', hlen, ?_, ?_⟩
          · exact Entails.trans (by sep_perm)
              (Entails.trans (sepConj_mono_left P' hsplit) (by sep_perm))
          · refine wpOps.conseq ?_ (ih hnext)
            exact Entails.trans (by sep_perm)
              (Entails.trans (sepConj_mono_left P' hunsplit) (by sep_perm))
      | store w addrIdx valIdx =>
          simp only [evalMonadicOps, MProg.writeMem_bind] at hok
          refine mprogOk_lift_wpOps hok fun rw1 P' ⟨rw2, hw, hnext⟩ => ?_
          obtain ⟨Rmem, hsplit, hrecomb⟩ := writeRWRegions_sound hw
          rw [encodeStoreVal_length] at hsplit
          refine wpOps_bupd
            (Entails.trans (sepConj_mono_left (regionsOwn ro ∗ P') hsplit)
              (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm)))) ?_
          refine wpOps_step ⟨Rmem ∗ regionsOwn ro ∗ P', Or.inl Entails.rfl, ?_⟩
          refine wpOps.conseq ?_ (ih hnext)
          exact Entails.trans (by sep_perm)
            (Entails.trans (sepConj_mono_left (regionsOwn ro ∗ P') hrecomb) (by sep_perm))
      | storePair64 addrIdx val1Idx val2Idx =>
          simp only [evalMonadicOps, MProg.writeMem_bind] at hok
          refine mprogOk_lift_wpOps hok fun rw1 P' ⟨rw2, hw, hnext⟩ => ?_
          obtain ⟨Rmem, hsplit, hrecomb⟩ := writeRWRegions_sound hw
          have hlen16 : (Arm64.leBytes64 (envGet env val1Idx).as64 ++
              Arm64.leBytes64 (envGet env val2Idx).as64).length = 16 := rfl
          rw [hlen16] at hsplit
          refine wpOps_step ⟨Rmem ∗ regionsOwn ro ∗ P', ?_, ?_⟩
          · exact Entails.trans (sepConj_mono_left (regionsOwn ro ∗ P') hsplit)
              (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm)))
          · refine wpOps.conseq ?_ (ih hnext)
            have happ := ptsTo_append
              (addr := (envGet env addrIdx).as64) (dq := .full)
              (bs1 := Arm64.leBytes64 (envGet env val1Idx).as64)
              (bs2 := Arm64.leBytes64 (envGet env val2Idx).as64)
              (by rw [leBytes64_length, leBytes64_length]; omega)
            have h8 : (Arm64.leBytes64 (envGet env val1Idx).as64).length = 8 := rfl
            rw [h8] at happ
            have hjoin : ptsTo (envGet env addrIdx).as64 .full
                (Arm64.leBytes64 (envGet env val1Idx).as64) ∗
              ptsTo ((envGet env addrIdx).as64 + 8#64) .full
                (Arm64.leBytes64 (envGet env val2Idx).as64) ⊢
              ptsTo (envGet env addrIdx).as64 .full
                (Arm64.leBytes64 (envGet env val1Idx).as64 ++
                 Arm64.leBytes64 (envGet env val2Idx).as64) :=
              Entails.of_eq happ.symm
            exact Entails.trans (by sep_perm)
              (Entails.trans (sepConj_mono_left (Rmem ∗ regionsOwn ro ∗ P') hjoin)
                (Entails.trans (by sep_perm)
                  (Entails.trans (sepConj_mono_left (regionsOwn ro ∗ P') hrecomb) (by sep_perm))))
      | storeD addrIdx valIdx =>
          simp only [evalMonadicOps, MProg.writeMem_bind] at hok
          refine mprogOk_lift_wpOps hok fun rw1 P' ⟨rw2, hw, hnext⟩ => ?_
          obtain ⟨Rmem, hsplit, hrecomb⟩ := writeRWRegions_sound hw
          rw [leBytes64_length] at hsplit
          refine wpOps_bupd
            (Entails.trans (sepConj_mono_left (regionsOwn ro ∗ P') hsplit)
              (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm)))) ?_
          refine wpOps_step ⟨Rmem ∗ regionsOwn ro ∗ P', Or.inl Entails.rfl, ?_⟩
          refine wpOps.conseq ?_ (ih hnext)
          exact Entails.trans (by sep_perm)
            (Entails.trans (sepConj_mono_left (regionsOwn ro ∗ P') hrecomb) (by sep_perm))
      | storeQ addrIdx valIdx =>
          simp only [evalMonadicOps, MProg.writeMem_bind] at hok
          refine mprogOk_lift_wpOps hok fun rw1 P' ⟨rw2, hw, hnext⟩ => ?_
          obtain ⟨Rmem, hsplit, hrecomb⟩ := writeRWRegions_sound hw
          rw [leBytes128_length] at hsplit
          refine wpOps_bupd
            (Entails.trans (sepConj_mono_left (regionsOwn ro ∗ P') hsplit)
              (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm)))) ?_
          refine wpOps_step ⟨Rmem ∗ regionsOwn ro ∗ P', Or.inl Entails.rfl, ?_⟩
          refine wpOps.conseq ?_ (ih hnext)
          exact Entails.trans (by sep_perm)
            (Entails.trans (sepConj_mono_left (regionsOwn ro ∗ P') hrecomb) (by sep_perm))
      | storePairQ addrIdx val1Idx val2Idx =>
          simp only [evalMonadicOps, MProg.writeMem_bind] at hok
          refine mprogOk_lift_wpOps hok fun rw1 P' ⟨rw2, hw, hnext⟩ => ?_
          obtain ⟨Rmem, hsplit, hrecomb⟩ := writeRWRegions_sound hw
          have hlen32 : (Arm64.leBytes128 (envGet env val1Idx).as128 ++
              Arm64.leBytes128 (envGet env val2Idx).as128).length = 32 := rfl
          rw [hlen32] at hsplit
          refine wpOps_step ⟨Rmem ∗ regionsOwn ro ∗ P', ?_, ?_⟩
          · exact Entails.trans (sepConj_mono_left (regionsOwn ro ∗ P') hsplit)
              (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm)))
          · refine wpOps.conseq ?_ (ih hnext)
            have happ := ptsTo_append
              (addr := (envGet env addrIdx).as64) (dq := .full)
              (bs1 := Arm64.leBytes128 (envGet env val1Idx).as128)
              (bs2 := Arm64.leBytes128 (envGet env val2Idx).as128)
              (by rw [leBytes128_length, leBytes128_length]; omega)
            have h16 : (Arm64.leBytes128 (envGet env val1Idx).as128).length = 16 := rfl
            rw [h16] at happ
            have hjoin : ptsTo (envGet env addrIdx).as64 .full
                (Arm64.leBytes128 (envGet env val1Idx).as128) ∗
              ptsTo ((envGet env addrIdx).as64 + 16#64) .full
                (Arm64.leBytes128 (envGet env val2Idx).as128) ⊢
              ptsTo (envGet env addrIdx).as64 .full
                (Arm64.leBytes128 (envGet env val1Idx).as128 ++
                 Arm64.leBytes128 (envGet env val2Idx).as128) :=
              Entails.of_eq happ.symm
            exact Entails.trans (by sep_perm)
              (Entails.trans (sepConj_mono_left (Rmem ∗ regionsOwn ro ∗ P') hjoin)
                (Entails.trans (by sep_perm)
                  (Entails.trans (sepConj_mono_left (regionsOwn ro ∗ P') hrecomb) (by sep_perm))))
      | storeVecN q addrIdx valIdxs =>
          simp only [evalMonadicOps, MProg.writeMem_bind] at hok
          refine mprogOk_lift_wpOps hok fun rw1 P' ⟨rw2, hw, hnext⟩ => ?_
          obtain ⟨Rmem, hsplit, hrecomb⟩ := writeRWRegions_sound hw
          have hlenV : (encodeVecN q (envGetList env valIdxs)).length =
              valIdxs.length * (if q then 16 else 8) := by
            rw [length_encodeVecN]
            have hglen : ∀ ls : List Nat, (envGetList env ls).length = ls.length := by
              intro ls; induction ls with
              | nil => rfl
              | cons _ _ ihl => simp [envGetList, ihl]
            rw [hglen]
          rw [hlenV] at hsplit
          refine wpOps_bupd
            (Entails.trans (sepConj_mono_left (regionsOwn ro ∗ P') hsplit)
              (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm)))) ?_
          refine wpOps_step ⟨Rmem ∗ regionsOwn ro ∗ P', Or.inl Entails.rfl, ?_⟩
          refine wpOps.conseq ?_ (ih hnext)
          exact Entails.trans (by sep_perm)
            (Entails.trans (sepConj_mono_left (regionsOwn ro ∗ P') hrecomb) (by sep_perm))
      | loadAtomic w out64 addrIdx =>
          simp only [evalMonadicOps, MProg.readAtomic_bind] at hok
          refine mprogOk_lift_wpOps hok fun rw' P' ⟨bs, hal, hr, hnext⟩ => ?_
          obtain ⟨dq, Rmem, hlen, hsplit, hunsplit⟩ := readStateMem_sound hr
          refine wpOps_step ⟨hal, dq, bs, Rmem ∗ P', hlen, ?_, ?_⟩
          · exact Entails.trans (by sep_perm)
              (Entails.trans (sepConj_mono_left P' hsplit) (by sep_perm))
          · refine wpOps.conseq ?_ (ih hnext)
            exact Entails.trans (by sep_perm)
              (Entails.trans (sepConj_mono_left P' hunsplit) (by sep_perm))
      | storeAtomic w addrIdx valIdx =>
          simp only [evalMonadicOps, MProg.writeAtomic_bind] at hok
          refine mprogOk_lift_wpOps hok fun rw1 P' ⟨rw2, hal, hlen, hw, hnext⟩ => ?_
          obtain ⟨Rmem, hsplit, hrecomb⟩ := writeRWRegions_sound hw
          rw [hlen] at hsplit
          refine wpOps_step ⟨hal, Rmem ∗ regionsOwn ro ∗ P', ?_, ?_⟩
          · exact Entails.trans (sepConj_mono_left (regionsOwn ro ∗ P') hsplit)
              (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm)))
          · refine wpOps.conseq ?_ (ih hnext)
            exact Entails.trans (by sep_perm)
              (Entails.trans (sepConj_mono_left (regionsOwn ro ∗ P') hrecomb) (by sep_perm))
      | atomicRmw op w out64 addrIdx valIdx =>
          simp only [evalMonadicOps, MProg.atomicRmwOp_bind] at hok
          refine mprogOk_lift_wpOps hok fun rw1 P' ⟨oldBs, rw2, hal, hr, hw, hnext⟩ => ?_
          rw [encodeAtomicRmwBytes_i64_as64] at hw
          obtain ⟨Rmem, hlenOld, hsplit, _, hupd⟩ :=
            readWriteRWRegions_sound hr (encodeAtomicRmwBytes_length op w oldBs _) hw
          refine wpOps_step ⟨hal, oldBs, Rmem ∗ regionsOwn ro ∗ P', hlenOld, ?_, ?_⟩
          · exact Entails.trans (sepConj_mono_left (regionsOwn ro ∗ P') hsplit) (by sep_perm)
          · refine wpOps.conseq ?_ (ih hnext)
            exact Entails.trans (by sep_perm)
              (Entails.trans (sepConj_mono_left (regionsOwn ro ∗ P') hupd) (by sep_perm))
      | cas w out64 addrIdx cmpIdx newValIdx =>
          simp only [evalMonadicOps, MProg.casOp_bind] at hok
          refine mprogOk_lift_wpOps hok fun rw1 P' ⟨oldBs, rw2, hal, hr, hw, hnext⟩ => ?_
          rw [encodeCasBytes_i64_as64] at hw
          obtain ⟨_, hlenOld0, _, _⟩ := readRWRegions_sound hr
          obtain ⟨Rmem, hlenOld, hsplit, _, hupd⟩ :=
            readWriteRWRegions_sound hr (encodeCasBytes_length hlenOld0 _ _) hw
          refine wpOps_step ⟨hal, oldBs, Rmem ∗ regionsOwn ro ∗ P', hlenOld, ?_, ?_⟩
          · exact Entails.trans (sepConj_mono_left (regionsOwn ro ∗ P') hsplit) (by sep_perm)
          · refine wpOps.conseq ?_ (ih hnext)
            exact Entails.trans (by sep_perm)
              (Entails.trans (sepConj_mono_left (regionsOwn ro ∗ P') hupd) (by sep_perm))
      | stxr w addrIdx valIdx =>
          simp only [evalMonadicOps, MProg.stxrOp_bind] at hok
          refine mprogOk_lift_wpOps hok
            fun rw1 P' ⟨fuel, oldBs, rw2, R, hal, hlen, hr, hw, hfuel, hnextS, hnextF⟩ => ?_
          obtain ⟨Rmem, hlenOld, hsplit, hrest, hupd⟩ :=
            readWriteRWRegions_sound hr hlen hw
          refine wpOps_step ⟨hal, fuel, oldBs, Rmem ∗ regionsOwn ro ∗ R, hlenOld, ?_, ?_, ?_⟩
          · exact Entails.trans (sepConj_mono hsplit (sepConj_mono_right (regionsOwn ro) hfuel))
              (by sep_perm)
          · refine wpOps.conseq ?_ (ih hnextS)
            exact Entails.trans (by sep_perm)
              (Entails.trans (sepConj_mono_left (regionsOwn ro ∗ exclFuel fuel ∗ R) hupd)
                (by sep_perm))
          · intro hpos
            refine wpOps.conseq ?_ (ih (hnextF hpos))
            exact Entails.trans (by sep_perm)
              (Entails.trans (sepConj_mono_left (regionsOwn ro ∗ exclFuel (fuel - 1) ∗ R) hrest)
                (by sep_perm))
      | call sym argIdxs retCount =>
          simp only [evalMonadicOps, MProg.call_bind] at hok
          refine mprogOk_lift_wpOps hok fun rw' P' ⟨spec, R, rwOf, pOf, hc, hpre, hpost, hnext⟩ => ?_
          refine wpOps_bupd hpre ?_
          refine wpOps_call hc Entails.rfl ?_
          intro retVals hlen hvals
          exact wpOps_bupd (hpost retVals hlen hvals) (ih (hnext retVals hlen hvals))
      | callIndirect targetIdx argIdxs retCount =>
          simp only [evalMonadicOps, MProg.callIndirect_bind] at hok
          refine mprogOk_lift_wpOps hok fun rw' P' ⟨spec, R, rwOf, pOf, hc, hpre, hpost, hnext⟩ => ?_
          refine wpOps_bupd hpre ?_
          refine wpOps_step ⟨spec, R, hc, Entails.rfl, ?_⟩
          intro retVals hlen hvals
          exact wpOps_bupd (hpost retVals hlen hvals) (ih (hnext retVals hlen hvals))

/-- Lift structural rules of `MProgOk` directly into `IRReaches` (used for `.fail` / `.none`
    branches in `evalMonadicFuel_sound`). -/
private theorem mprogOk_fail_irReaches
    {fn : IRFn} {callees : CalleeEnv} {ab : AllocaId → BitVec 64}
    {ro : List SepRegion} {tailPost post irTailPost : List Val → SepProp}
    {tailReclaim : Option SepProp}
    {α : Type} {bid : BlockId} {args : List Val}
    {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
    (hok : MProgOk callees ro tailPost (.fail : MProg α) rw P Q tailReclaim) :
    IRReaches fn callees ab post bid args (rwRegionsOwn rw ∗ regionsOwn ro ∗ P) irTailPost := by
  generalize hp : (MProg.fail : MProg α) = p at hok
  induction hok with
  | ret _ => cases hp
  | undef64 _ => cases hp
  | readMem _ _ => cases hp
  | readMemPtsTo _ _ _ => cases hp
  | readMem16 _ _ => cases hp
  | readMem16PtsTo _ _ _ => cases hp
  | readMem32 _ _ => cases hp
  | readMemN _ _ => cases hp
  | writeMem _ _ => cases hp
  | readAtomic _ _ _ => cases hp
  | writeAtomic _ _ _ _ => cases hp
  | atomicRmwOp _ _ _ _ => cases hp
  | casOp _ _ _ _ => cases hp
  | stxrOp _ _ _ _ _ _ _ => cases hp
  | call _ _ _ _ => cases hp
  | callIndirect _ _ _ _ => cases hp
  | tailCall _ _ _ => cases hp
  | tailCallIndirect _ _ _ => cases hp
  | callNoRet _ _ _ => cases hp
  | bupd hupd _ ih => exact .bupd hupd (ih hp)
  | pure_left _ ih =>
      rw [← sepConj_assoc, sepConj_comm (rwRegionsOwn _ ∗ regionsOwn ro), sepConj_assoc]
      exact .pure_left fun hφ => .conseq (by sep_perm) (ih hφ hp)
  | exists_left _ ih =>
      rw [← sepConj_assoc, sepExists_sepConj_right]
      exact .exists_left fun x => .conseq (by sep_perm) (ih x hp)
  | materialize_uninit addr len _ ih =>
      refine IRReaches.materialize_uninit_pre addr len (by sep_perm) fun bs hbs => ?_
      exact .conseq (by sep_perm) (ih bs hbs hp)

/-- General once-and-for-all soundness of `evalMonadicFuel` into `VDec.IR.IRReaches` with an
    independent `irTailPost` postcondition for tail calls when `fn.allocas` is non-empty.
    Supports arbitrary CFG loops, escaped stack `alloca`s (including tail calls that reclaim
    non-empty `fn.allocas`), direct/indirect calls, tail calls, and non-returning calls. -/
theorem evalMonadicFuel_sound_tail
    {fn : IRFn} {callees : CalleeEnv} {ab : AllocaId → BitVec 64}
    {ro : List SepRegion} {tailPost post irTailPost : List Val → SepProp}
    {fuel : Nat} {bid : BlockId} {args : List Val}
    {rw : List RWRegion} {P : SepProp} {Q : List Val → List RWRegion → SepProp}
    (hok : MProgOk callees ro tailPost
      (evalMonadicFuel fn callees.symAddr ab fuel bid args) rw P Q
      (allocaTailReclaim ab fn.allocas))
    (hpost : ∀ rv rw', Q rv rw' ⊢ |==> post rv)
    (htail : ∀ rv, tailPost rv ⊢
      match fn.allocas with
      | [] => post rv
      | _ :: _ => irTailPost rv) :
    IRReaches fn callees ab post bid args (rwRegionsOwn rw ∗ regionsOwn ro ∗ P) irTailPost := by
  induction fuel generalizing bid args rw P with
  | zero =>
      exact mprogOk_fail_irReaches hok
  | succ fuel ih =>
      rw [evalMonadicFuel_succ] at hok
      cases hblk : fn.blocks[bid]? with
      | none =>
          simp only [hblk] at hok
          exact mprogOk_fail_irReaches hok
      | some blk =>
          simp only [hblk] at hok
          refine IRReachesCore.step_block hblk ?_ (fun _ _ _ h => h)
          refine evalMonadicOps_sound hok fun env' rw' P' hkTerm => ?_
          cases hterm : blk.term with
          | ret vs =>
              simp only [hterm] at hkTerm
              refine mprogOk_lift_wpOps hkTerm fun rw1 P1 hret => ?_
              exact wpOps_nil_intro (bupd_entails_trans hret (hpost _ _))
          | jump tgt jargs =>
              simp only [hterm] at hkTerm
              exact wpOps_nil_intro (ih hkTerm)
          | condBr c tTgt tArgs fTgt fArgs =>
              simp only [hterm] at hkTerm
              refine wpOps_nil_intro ⟨fun ht => ?_, fun hf => ?_⟩
              · simp only [ht, ↓reduceIte] at hkTerm
                exact ih hkTerm
              · simp only [hf, Bool.false_eq_true, ↓reduceIte] at hkTerm
                exact ih hkTerm
          | switch scrut cases =>
              simp only [hterm] at hkTerm
              cases hsw : lookupSwitch (envGet env' scrut).as64 cases with
              | none =>
                  simp only [hsw] at hkTerm
                  exact mprogOk_lift_wpOps hkTerm fun _ _ h => False.elim h
              | some arm =>
                  rcases arm with ⟨tgt, jargs⟩
                  simp only [hsw] at hkTerm
                  exact wpOps_nil_intro (wpSwitch_of_lookupSwitch hsw (ih hkTerm))
          | tailCall sym argIdxs =>
              simp only [hterm] at hkTerm
              refine mprogOk_lift_wpOps hkTerm fun rw1 P1 ⟨spec, R, hc, hpre, hret⟩ => ?_
              refine wpOps_bupd hpre (wpOps_nil_intro ?_)
              simp only [wpTerm]
              cases hall : fn.allocas with
              | nil =>
                  simp only [tailPreWith]
                  exact ⟨spec, R, hc, Entails.rfl, fun rv =>
                    Entails.trans (hret rv) (bupd_mono (by simpa only [hall] using htail rv))⟩
              | cons sz rest =>
                  simp only [tailPreWith]
                  exact ⟨spec, R, hc, Entails.rfl, fun rv =>
                    Entails.trans (hret rv) (bupd_mono (by simpa only [hall] using htail rv))⟩
          | tailCallIndirect tgt argIdxs =>
              simp only [hterm] at hkTerm
              refine mprogOk_lift_wpOps hkTerm fun rw1 P1 ⟨spec, R, hc, hpre, hret⟩ => ?_
              refine wpOps_bupd hpre (wpOps_nil_intro ?_)
              simp only [wpTerm]
              cases hall : fn.allocas with
              | nil =>
                  simp only [tailPreWith]
                  exact ⟨spec, R, hc, Entails.rfl, fun rv =>
                    Entails.trans (hret rv) (bupd_mono (by simpa only [hall] using htail rv))⟩
              | cons sz rest =>
                  simp only [tailPreWith]
                  exact ⟨spec, R, hc, Entails.rfl, fun rv =>
                    Entails.trans (hret rv) (bupd_mono (by simpa only [hall] using htail rv))⟩
          | callNoRet sym argIdxs =>
              simp only [hterm] at hkTerm
              refine mprogOk_lift_wpOps hkTerm fun rw1 P1 ⟨spec, R, hc, hpre, hfalse⟩ => ?_
              refine wpOps_bupd hpre (wpOps_nil_intro ?_)
              exact ⟨spec, R, hc, Entails.rfl, hfalse⟩
          | unreachable =>
              simp only [hterm] at hkTerm
              exact mprogOk_lift_wpOps hkTerm fun _ _ h => False.elim h

/-- Once-and-for-all soundness of `evalMonadicFuel` into `VDec.IR.IRReaches`.
    When `fn.allocas = []`, `tailPost` weakens into `post` and the result is
    `IRReaches ... post ... post`. When `fn.allocas` is non-empty, tail calls reclaim
    `allocasUninit ab fn.allocas 0` and target `tailPost` directly. -/
theorem evalMonadicFuel_sound
    {fn : IRFn} {callees : CalleeEnv} {ab : AllocaId → BitVec 64}
    {ro : List SepRegion} {tailPost post : List Val → SepProp}
    {fuel : Nat} {bid : BlockId} {args : List Val}
    {rw : List RWRegion} {P : SepProp} {Q : List Val → List RWRegion → SepProp}
    (hok : MProgOk callees ro tailPost
      (evalMonadicFuel fn callees.symAddr ab fuel bid args) rw P Q
      (allocaTailReclaim ab fn.allocas))
    (hpost : ∀ rv rw', Q rv rw' ⊢ |==> post rv)
    (htail : ∀ rv, tailPost rv ⊢
      match fn.allocas with
      | [] => post rv
      | _ :: _ => tailPost rv) :
    IRReaches fn callees ab post bid args (rwRegionsOwn rw ∗ regionsOwn ro ∗ P)
      (match fn.allocas with | [] => post | _ :: _ => tailPost) :=
  evalMonadicFuel_sound_tail hok hpost (fun rv => by
    cases hall : fn.allocas <;> simpa only [hall] using htail rv)

/-- Materialized-alloca soundness of `evalMonadicFuel` into `VDec.IR.IRReaches` with an
    independent tail-call postcondition `irTailPost`: materializes every `ptsToUninit` in
    `allocasUninit ab fn.allocas 0` into concrete `RWRegion.init (ab i) bs_i` buffers at entry
    (via `IRReaches.materialize_uninit`) and extracts `CallerRWDisjointAlloca rw fn.allocas ab`. -/
theorem evalMonadicFuel_sound_alloca_materialized_tail
    {fn : IRFn} {callees : CalleeEnv} {ab : AllocaId → BitVec 64}
    {ro : List SepRegion} {tailPost post irTailPost : List Val → SepProp}
    {fuel : Nat} {bid : BlockId} {args : List Val}
    {rw : List RWRegion} {P : SepProp} {Q : List Val → List RWRegion → SepProp}
    (hok : ∀ bss : List (List (BitVec 8)), AllocasBytesMatch fn.allocas bss →
      CallerRWDisjointAlloca rw fn.allocas ab →
      MProgOk callees ro tailPost
        (evalMonadicFuel fn callees.symAddr ab fuel bid args)
        (allocasInitToRWRegions ab bss 0 ++ rw) P Q
        (allocaTailReclaim ab fn.allocas))
    (hpost : ∀ rv rw', Q rv rw' ⊢ |==> (post rv ∗ allocasUninit ab fn.allocas 0))
    (htail : ∀ rv, tailPost rv ⊢
      match fn.allocas with
      | [] => post rv ∗ allocasUninit ab fn.allocas 0
      | _ :: _ => irTailPost rv) :
    IRReaches fn callees ab (fun rv => post rv ∗ allocasUninit ab fn.allocas 0) bid args
      ((rwRegionsOwn rw ∗ regionsOwn ro ∗ P) ∗ allocasUninit ab fn.allocas 0) irTailPost := by
  refine IRReaches.conseq (by sep_perm)
    (IRReaches.materialize_allocas fn.allocas fun bss hbss => ?_)
  have hEntry :
      rwRegionsOwn (allocasInitToRWRegions ab bss 0) ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ P) ⊢
        rwRegionsOwn (allocasInitToRWRegions ab bss 0 ++ rw) ∗ regionsOwn ro ∗ P := by
    rw [rwRegionsOwn_append]
    sep_perm
  refine IRReaches.conseq hEntry ?_
  exact evalMonadicFuel_sound_tail
    (MProgOk.extract_caller_rw_disjoint_init_append hbss fun hdisj => hok bss hbss hdisj)
    hpost htail

/-- Materialized-alloca soundness of `evalMonadicFuel` into `VDec.IR.IRReaches`: materializes
    every `ptsToUninit` in `allocasUninit ab fn.allocas 0` into concrete `RWRegion.init (ab i) bs_i`
    buffers at entry (via `IRReaches.materialize_uninit`), supplies `CallerRWDisjointAlloca`, and
    matches `IRFnOkAlloca`'s `allocaTailPost` shape directly (finish `.ret` with
    `MProgOk.ret_reclaim` / `mprog_ret_alloca` to forget materialized buffers back to
    `allocasUninit`). -/
theorem evalMonadicFuel_sound_alloca_materialized
    {fn : IRFn} {callees : CalleeEnv} {ab : AllocaId → BitVec 64}
    {ro : List SepRegion} {post : List Val → SepProp}
    {fuel : Nat} {bid : BlockId} {args : List Val}
    {rw : List RWRegion} {P : SepProp}
    (hok : ∀ bss : List (List (BitVec 8)), AllocasBytesMatch fn.allocas bss →
      CallerRWDisjointAlloca rw fn.allocas ab →
      MProgOk callees ro (allocaTailPost ab fn.allocas post)
        (evalMonadicFuel fn callees.symAddr ab fuel bid args)
        (allocasInitToRWRegions ab bss 0 ++ rw) P
        (fun rv _ => post rv ∗ allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas)) :
    IRReaches fn callees ab (fun rv => post rv ∗ allocasUninit ab fn.allocas 0) bid args
      ((rwRegionsOwn rw ∗ regionsOwn ro ∗ P) ∗ allocasUninit ab fn.allocas 0)
      (allocaTailPost ab fn.allocas post) :=
  evalMonadicFuel_sound_alloca_materialized_tail hok
    (fun _ _ => bupd_intro _)
    (fun _ => by cases fn.allocas <;> exact Entails.rfl)

/-- Once-and-for-all soundness of `evalMProgPure` on `evalMonadicFuel` into `IRReaches` with
    escaped stack `fn.allocas`: converts `allocasUninit ab fn.allocas 0` into leading
    `allocasToRWRegions`, runs `evalMProgPure`, and reclaims the leading alloca regions back into
    `allocasUninit ab fn.allocas 0`. -/
theorem evalMProgPure_sound {fn : IRFn} {callees : CalleeEnv}
    {ab : AllocaId → BitVec 64} {ro : List SepRegion} {post : List Val → SepProp}
    {fuel : Nat} {bid : BlockId} {args retVals : List Val}
    {rw rwAllOut : List RWRegion} {P : SepProp}
    (heval : evalMProgPure (sepRegionsToMem ro)
      (evalMonadicFuel fn callees.symAddr ab fuel bid args)
      (allocasToRWRegions ab fn.allocas 0 ++ rw) = some (retVals, rwAllOut))
    (hpost : rwRegionsOwn (rwAllOut.drop fn.allocas.length) ∗ regionsOwn ro ∗ P ⊢ |==> post retVals) :
    IRReaches fn callees ab (fun rv => post rv ∗ allocasUninit ab fn.allocas 0) bid args
      ((rwRegionsOwn rw ∗ regionsOwn ro ∗ P) ∗ allocasUninit ab fn.allocas 0)
      (allocaTailPost ab fn.allocas post) := by
  have hmatch : AllocaRegionsMatch ab fn.allocas rwAllOut :=
    AllocaRegionsMatch_evalMProgPure
      (AllocaRegionsMatch_allocasToRWRegions ab fn.allocas rw) heval
  have hEntry :
      (rwRegionsOwn rw ∗ regionsOwn ro ∗ P) ∗ allocasUninit ab fn.allocas 0 ⊢
        rwRegionsOwn (allocasToRWRegions ab fn.allocas 0 ++ rw) ∗ regionsOwn ro ∗ P := by
    rw [rwRegionsOwn_append]
    exact Entails.trans
      (sepConj_mono Entails.rfl (allocasUninit_to_rwRegionsOwn ab fn.allocas 0))
      (by sep_perm)
  refine IRReaches.conseq hEntry ?_
  refine evalMonadicFuel_sound_tail
    (MProgOk.of_evalMProgPure (tailPost := fun _ => ⌜False⌝) heval ?_)
    (fun _ _ => bupd_intro _)
    (fun _ => by cases fn.allocas <;> exact pure_elim False.elim)
  have hrec := AllocaRegionsMatch_reclaim hmatch
  have h1 :
      rwRegionsOwn rwAllOut ∗ regionsOwn ro ∗ P ⊢
        |==> (allocasUninit ab fn.allocas 0 ∗
          (rwRegionsOwn (rwAllOut.drop fn.allocas.length) ∗ regionsOwn ro ∗ P)) :=
    Entails.trans (sepConj_mono_left (regionsOwn ro ∗ P) hrec)
      (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm)))
  have h2 :
      allocasUninit ab fn.allocas 0 ∗
        (rwRegionsOwn (rwAllOut.drop fn.allocas.length) ∗ regionsOwn ro ∗ P) ⊢
        |==> (post retVals ∗ allocasUninit ab fn.allocas 0) :=
    Entails.trans (sepConj_mono_right (allocasUninit ab fn.allocas 0) hpost)
      (Entails.trans (bupd_frame_l _ _) (bupd_mono (by sep_perm)))
  exact bupd_entails_trans h1 h2

/-- Disjointness-aware soundness of `evalMProgPure` on `evalMonadicFuel`: extracts
    `RWRegionsDisjoint rw`, `RWRODisjoint rw (sepRegionsToMem ro)`,
    `CallerRWDisjointAlloca rw fn.allocas ab`, and
    `CallerRODisjointAlloca (sepRegionsToMem ro) fn.allocas ab` directly from
    `rwRegionsOwn rw ∗ regionsOwn ro ∗ allocasUninit ab fn.allocas 0` before evaluating
    `evalMProgPure`. -/
theorem evalMProgPure_sound_disjoint {fn : IRFn} {callees : CalleeEnv}
    {ab : AllocaId → BitVec 64} {ro : List SepRegion} {post : List Val → SepProp}
    {fuel : Nat} {bid : BlockId} {args retVals : List Val}
    {rw rwOut : List RWRegion} {P : SepProp}
    (heval :
      RWRegionsDisjoint rw →
      RWRODisjoint rw (sepRegionsToMem ro) →
      CallerRWDisjointAlloca rw fn.allocas ab →
      CallerRODisjointAlloca (sepRegionsToMem ro) fn.allocas ab →
      ∃ rwAllOut : List RWRegion,
        evalMProgPure (sepRegionsToMem ro)
          (evalMonadicFuel fn callees.symAddr ab fuel bid args)
          (allocasToRWRegions ab fn.allocas 0 ++ rw) = some (retVals, rwAllOut) ∧
        rwAllOut.drop fn.allocas.length = rwOut)
    (hpost : rwRegionsOwn rwOut ∗ regionsOwn ro ∗ P ⊢ |==> post retVals) :
    IRReaches fn callees ab (fun rv => post rv ∗ allocasUninit ab fn.allocas 0) bid args
      ((rwRegionsOwn rw ∗ regionsOwn ro ∗ P) ∗ allocasUninit ab fn.allocas 0)
      (allocaTailPost ab fn.allocas post) := by
  have hdisj :
      (rwRegionsOwn rw ∗ regionsOwn ro ∗ P) ∗ allocasUninit ab fn.allocas 0 ⊢
        ⌜RWRegionsDisjoint rw ∧
         RWRODisjoint rw (sepRegionsToMem ro) ∧
         CallerRWDisjointAlloca rw fn.allocas ab ∧
         CallerRODisjointAlloca (sepRegionsToMem ro) fn.allocas ab ∧
         ROConsistent ro⌝ ∗
          ((rwRegionsOwn rw ∗ regionsOwn ro ∗ P) ∗ allocasUninit ab fn.allocas 0) := by
    have h := sepConj_mono_left P
      (rwRegionsOwn_regionsOwn_allocasUninit_extract_disjoint rw ro fn.allocas ab)
    exact Entails.trans (by sep_perm) (Entails.trans h (by sep_perm))
  refine IRReaches.conseq hdisj (IRReaches.pure_left fun ⟨hdRW, hdRO, hcw, hco, _⟩ => ?_)
  obtain ⟨rwAllOut, hev, hdrop⟩ := heval hdRW hdRO hcw hco
  exact evalMProgPure_sound hev (by rw [hdrop]; exact hpost)

/-- Full disjointness + `ROConsistent` variant of `evalMProgPure_sound_disjoint`: additionally
    supplies `ROConsistent ro` as well as full `RWRegionsDisjoint` and `RWRODisjoint` over
    `allocasToRWRegions ab fn.allocas 0 ++ rw`. -/
theorem evalMProgPure_sound_disjoint_full {fn : IRFn} {callees : CalleeEnv}
    {ab : AllocaId → BitVec 64} {ro : List SepRegion} {post : List Val → SepProp}
    {fuel : Nat} {bid : BlockId} {args retVals : List Val}
    {rw rwOut : List RWRegion} {P : SepProp}
    (heval :
      RWRegionsDisjoint (allocasToRWRegions ab fn.allocas 0 ++ rw) →
      RWRODisjoint (allocasToRWRegions ab fn.allocas 0 ++ rw) (sepRegionsToMem ro) →
      RWRegionsDisjoint rw →
      RWRODisjoint rw (sepRegionsToMem ro) →
      CallerRWDisjointAlloca rw fn.allocas ab →
      CallerRODisjointAlloca (sepRegionsToMem ro) fn.allocas ab →
      ROConsistent ro →
      ∃ rwAllOut : List RWRegion,
        evalMProgPure (sepRegionsToMem ro)
          (evalMonadicFuel fn callees.symAddr ab fuel bid args)
          (allocasToRWRegions ab fn.allocas 0 ++ rw) = some (retVals, rwAllOut) ∧
        rwAllOut.drop fn.allocas.length = rwOut)
    (hpost : rwRegionsOwn rwOut ∗ regionsOwn ro ∗ P ⊢ |==> post retVals) :
    IRReaches fn callees ab (fun rv => post rv ∗ allocasUninit ab fn.allocas 0) bid args
      ((rwRegionsOwn rw ∗ regionsOwn ro ∗ P) ∗ allocasUninit ab fn.allocas 0)
      (allocaTailPost ab fn.allocas post) := by
  have hdisj :
      (rwRegionsOwn rw ∗ regionsOwn ro ∗ P) ∗ allocasUninit ab fn.allocas 0 ⊢
        ⌜RWRegionsDisjoint rw ∧
         RWRODisjoint rw (sepRegionsToMem ro) ∧
         CallerRWDisjointAlloca rw fn.allocas ab ∧
         CallerRODisjointAlloca (sepRegionsToMem ro) fn.allocas ab ∧
         ROConsistent ro⌝ ∗
          ((rwRegionsOwn rw ∗ regionsOwn ro ∗ P) ∗ allocasUninit ab fn.allocas 0) := by
    have h := sepConj_mono_left P
      (rwRegionsOwn_regionsOwn_allocasUninit_extract_disjoint rw ro fn.allocas ab)
    exact Entails.trans (by sep_perm) (Entails.trans h (by sep_perm))
  refine IRReaches.conseq hdisj (IRReaches.pure_left fun ⟨hdRW, hdRO, hcw, hco, hcon⟩ => ?_)
  have hEntry :
      (rwRegionsOwn rw ∗ regionsOwn ro ∗ P) ∗ allocasUninit ab fn.allocas 0 ⊢
        rwRegionsOwn (allocasToRWRegions ab fn.allocas 0 ++ rw) ∗ regionsOwn ro ∗ P := by
    rw [rwRegionsOwn_append]
    exact Entails.trans
      (sepConj_mono Entails.rfl (allocasUninit_to_rwRegionsOwn ab fn.allocas 0))
      (by sep_perm)
  refine IRReaches.conseq hEntry ?_
  have hdisjAll :
      rwRegionsOwn (allocasToRWRegions ab fn.allocas 0 ++ rw) ∗ regionsOwn ro ∗ P ⊢
        ⌜RWRegionsDisjoint (allocasToRWRegions ab fn.allocas 0 ++ rw) ∧
         RWRODisjoint (allocasToRWRegions ab fn.allocas 0 ++ rw) (sepRegionsToMem ro)⌝ ∗
          (rwRegionsOwn (allocasToRWRegions ab fn.allocas 0 ++ rw) ∗ regionsOwn ro ∗ P) := by
    have h := sepConj_mono_left P
      (rwRegionsOwn_regionsOwn_extract_disjoint (allocasToRWRegions ab fn.allocas 0 ++ rw) ro)
    exact Entails.trans (by sep_perm) (Entails.trans h (by sep_perm))
  refine IRReaches.conseq hdisjAll (IRReaches.pure_left fun ⟨hdAllRW, hdAllRO⟩ => ?_)
  obtain ⟨rwAllOut, hev, hdrop⟩ := heval hdAllRW hdAllRO hdRW hdRO hcw hco hcon
  have hmatch : AllocaRegionsMatch ab fn.allocas rwAllOut :=
    AllocaRegionsMatch_evalMProgPure
      (AllocaRegionsMatch_allocasToRWRegions ab fn.allocas rw) hev
  refine evalMonadicFuel_sound_tail
    (MProgOk.of_evalMProgPure (tailPost := fun _ => ⌜False⌝) hev ?_)
    (fun _ _ => bupd_intro _)
    (fun _ => by cases fn.allocas <;> exact pure_elim False.elim)
  have hrec := AllocaRegionsMatch_reclaim hmatch
  rw [hdrop] at hrec
  have h1 :
      rwRegionsOwn rwAllOut ∗ regionsOwn ro ∗ P ⊢
        |==> (allocasUninit ab fn.allocas 0 ∗ (rwRegionsOwn rwOut ∗ regionsOwn ro ∗ P)) :=
    Entails.trans (sepConj_mono_left (regionsOwn ro ∗ P) hrec)
      (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm)))
  have h2 :
      allocasUninit ab fn.allocas 0 ∗ (rwRegionsOwn rwOut ∗ regionsOwn ro ∗ P) ⊢
        |==> (post retVals ∗ allocasUninit ab fn.allocas 0) :=
    Entails.trans (sepConj_mono_right (allocasUninit ab fn.allocas 0) hpost)
      (Entails.trans (bupd_frame_l _ _) (bupd_mono (by sep_perm)))
  exact bupd_entails_trans h1 h2

/-! ## Non-Expanding Head-Step Tactic `mprog_step` -/

namespace Meta

open Lean Meta Elab Tactic

/-- Extract `(pIdx, args, fn)` if `target` is syntactically `MProgOk` or `MProgOkCore`. -/
meta def getMProgOkProg? (target : Expr) : Option (Expr × Array Expr × Nat) :=
  if target.isAppOfArity ``VDec.Extract.MProgOk 9 then
    some (target.getAppFn, target.getAppArgs, 4)
  else if target.isAppOfArity ``VDec.Extract.MProgOkCore 9 then
    some (target.getAppFn, target.getAppArgs, 5)
  else
    none

/-- Hoist a leading `let`-binding out of `MProgOk`'s program argument into the local context
    without zeta-expanding its value. -/
meta def hoistMProgLet (g : MVarId) (fn : Expr) (args : Array Expr) (pIdx : Nat)
    (n : Name) (ty val body : Expr) : MetaM MVarId := do
  let newInner := mkAppN fn (args.set! pIdx body)
  let newTarget := Expr.letE n ty val newInner false
  let mvar ← mkFreshExprSyntheticOpaqueMVar newTarget
  g.assign mvar
  let (_, g') ← mvar.mvarId!.intro1P
  return g'

/-- Perform one non-expanding head step on an `MProgOk` goal (or fall back to `mprog_bind_step`).
    Never runs `simp` or zeta-expands `let` bindings in `do`-blocks. -/
meta partial def mprogStepCore (arg? : Option (TSyntax `term)) : TacticM Unit := do
  let g ← getMainGoal
  let target ← g.withContext do instantiateMVars (← g.getType)
  let some (fn, args, pIdx) := getMProgOkProg? target
    | match arg? with
      | none => evalTactic (← `(tactic| mprog_bind_step))
      | some _ => throwError "mprog_step <proof>: expected an MProgOk goal"
  let p := args[pIdx]!
  -- 1. Leading `let` binding in `p`: hoist to local context without zeta expansion.
  if let Expr.letE n ty val body _ := p then
    let g' ← g.withContext do hoistMProgLet g fn args pIdx n ty val body
    replaceMainGoal [g']
    return
  -- 2. Normalize typeclass `Bind.bind` / `SeqRight.seqRight` / `Pure.pure` at the head of `p`.
  let headName := p.getAppFn.constName?
  if headName == some ``Bind.bind then
    evalTactic (← `(tactic| rw [MProg.bind_eq]))
    mprogStepCore arg?
    return
  if headName == some ``SeqRight.seqRight then
    evalTactic (← `(tactic| rw [MProg.seqRight_eq]))
    mprogStepCore arg?
    return
  if headName == some ``Pure.pure then
    evalTactic (← `(tactic| rw [MProg.pure_eq]))
    mprogStepCore arg?
    return
  -- 3. Head `MProg.bind p1 f`: step ONLY the head bind rule (never diving into `f`).
  if headName == some ``VDec.Extract.MProg.bind then
    let bArgs := p.getAppArgs
    if bArgs.size ≥ 4 then
      let p1 := bArgs[2]!
      let cont := bArgs[3]!
      if let Expr.letE n ty val body _ := p1 then
        let newBind := mkAppN p.getAppFn (bArgs.set! 2 body |>.set! 3 (cont.liftLooseBVars 0 1))
        let g' ← g.withContext do hoistMProgLet g fn args pIdx n ty val newBind
        replaceMainGoal [g']
        return
      match p1.getAppFn.constName? with
      | some ``Bind.bind =>
          evalTactic (← `(tactic| (rw [MProg.bind_eq]; rw [MProg.bind_assoc])))
          return
      | some ``SeqRight.seqRight =>
          evalTactic (← `(tactic| (rw [MProg.seqRight_eq]; rw [MProg.bind_assoc])))
          return
      | some ``Pure.pure =>
          evalTactic (← `(tactic| (rw [MProg.pure_eq]; rw [MProg.ret_bind])))
          return
      | some ``VDec.Extract.MProg.bind =>
          evalTactic (← `(tactic| rw [MProg.bind_assoc])); return
      | some ``VDec.Extract.MProg.ret =>
          evalTactic (← `(tactic| rw [MProg.ret_bind])); return
      | some ``VDec.Extract.MProg.fail =>
          evalTactic (← `(tactic| rw [MProg.fail_bind])); return
      | some ``VDec.Extract.MProg.undef64 =>
          evalTactic (← `(tactic| rw [MProg.undef64_bind])); return
      | some ``VDec.Extract.MProg.undef64M =>
          evalTactic (← `(tactic| rw [MProg.undef64M_bind])); return
      | some ``VDec.Extract.MProg.readMem =>
          evalTactic (← `(tactic| rw [MProg.readMem_bind])); return
      | some ``VDec.Extract.MProg.load =>
          evalTactic (← `(tactic| rw [MProg.load_bind])); return
      | some ``VDec.Extract.MProg.readMem16 =>
          evalTactic (← `(tactic| rw [MProg.readMem16_bind])); return
      | some ``VDec.Extract.MProg.load16 =>
          evalTactic (← `(tactic| rw [MProg.load16_bind])); return
      | some ``VDec.Extract.MProg.readMem32 =>
          evalTactic (← `(tactic| rw [MProg.readMem32_bind])); return
      | some ``VDec.Extract.MProg.load32 =>
          evalTactic (← `(tactic| rw [MProg.load32_bind])); return
      | some ``VDec.Extract.MProg.readMemN =>
          evalTactic (← `(tactic| rw [MProg.readMemN_bind])); return
      | some ``VDec.Extract.MProg.loadN =>
          evalTactic (← `(tactic| rw [MProg.loadN_bind])); return
      | some ``VDec.Extract.MProg.writeMem =>
          evalTactic (← `(tactic| rw [MProg.writeMem_bind])); return
      | some ``VDec.Extract.MProg.store =>
          evalTactic (← `(tactic| rw [MProg.store_bind])); return
      | some ``VDec.Extract.MProg.readAtomic =>
          evalTactic (← `(tactic| rw [MProg.readAtomic_bind])); return
      | some ``VDec.Extract.MProg.loadAtomic =>
          evalTactic (← `(tactic| rw [MProg.loadAtomic_bind])); return
      | some ``VDec.Extract.MProg.writeAtomic =>
          evalTactic (← `(tactic| rw [MProg.writeAtomic_bind])); return
      | some ``VDec.Extract.MProg.storeAtomic =>
          evalTactic (← `(tactic| rw [MProg.storeAtomic_bind])); return
      | some ``VDec.Extract.MProg.atomicRmwOp =>
          evalTactic (← `(tactic| rw [MProg.atomicRmwOp_bind])); return
      | some ``VDec.Extract.MProg.atomicRmw =>
          evalTactic (← `(tactic| rw [MProg.atomicRmw_bind])); return
      | some ``VDec.Extract.MProg.casOp =>
          evalTactic (← `(tactic| rw [MProg.casOp_bind])); return
      | some ``VDec.Extract.MProg.cas =>
          evalTactic (← `(tactic| rw [MProg.cas_bind])); return
      | some ``VDec.Extract.MProg.stxrOp =>
          evalTactic (← `(tactic| rw [MProg.stxrOp_bind])); return
      | some ``VDec.Extract.MProg.stxr =>
          evalTactic (← `(tactic| rw [MProg.stxr_bind])); return
      | some ``VDec.Extract.MProg.call =>
          evalTactic (← `(tactic| rw [MProg.call_bind])); return
      | some ``VDec.Extract.MProg.doCall =>
          evalTactic (← `(tactic| rw [MProg.doCall_bind])); return
      | some ``VDec.Extract.MProg.callIndirect =>
          evalTactic (← `(tactic| rw [MProg.callIndirect_bind])); return
      | some ``VDec.Extract.MProg.doCallIndirect =>
          evalTactic (← `(tactic| rw [MProg.doCallIndirect_bind])); return
      | some ``VDec.Extract.MProg.tailCall =>
          evalTactic (← `(tactic| rw [MProg.tailCall_bind])); return
      | some ``VDec.Extract.MProg.tailCallIndirect =>
          evalTactic (← `(tactic| rw [MProg.tailCallIndirect_bind])); return
      | some ``VDec.Extract.MProg.callNoRet =>
          evalTactic (← `(tactic| rw [MProg.callNoRet_bind])); return
      | _ =>
          throwError "mprog_step: cannot step head of MProg.bind ({p1.getAppFn})"
  -- 4. Head `MProg` effect constructors: apply the matching `MProgOk` rule directly.
  match headName, arg? with
  | some ``VDec.Extract.MProg.readMem, none =>
      evalTactic (← `(tactic| refine MProgOk.readMem ?_ ?_))
  | some ``VDec.Extract.MProg.readMem, some h =>
      evalTactic (← `(tactic| refine MProgOk.readMem $h ?_))
  | some ``VDec.Extract.MProg.load, none =>
      evalTactic (← `(tactic| (rw [MProg.load]; refine MProgOk.readMem ?_ ?_)))
  | some ``VDec.Extract.MProg.load, some h =>
      evalTactic (← `(tactic| (rw [MProg.load]; refine MProgOk.readMem $h ?_)))
  | some ``VDec.Extract.MProg.readMem16, none =>
      evalTactic (← `(tactic| refine MProgOk.readMem16 ?_ ?_))
  | some ``VDec.Extract.MProg.readMem16, some h =>
      evalTactic (← `(tactic| refine MProgOk.readMem16 $h ?_))
  | some ``VDec.Extract.MProg.load16, none =>
      evalTactic (← `(tactic| (rw [MProg.load16]; refine MProgOk.readMem16 ?_ ?_)))
  | some ``VDec.Extract.MProg.load16, some h =>
      evalTactic (← `(tactic| (rw [MProg.load16]; refine MProgOk.readMem16 $h ?_)))
  | some ``VDec.Extract.MProg.readMem32, none =>
      evalTactic (← `(tactic| refine MProgOk.readMem32 ?_ ?_))
  | some ``VDec.Extract.MProg.readMem32, some h =>
      evalTactic (← `(tactic| refine MProgOk.readMem32 $h ?_))
  | some ``VDec.Extract.MProg.load32, none =>
      evalTactic (← `(tactic| (rw [MProg.load32]; refine MProgOk.readMem32 ?_ ?_)))
  | some ``VDec.Extract.MProg.load32, some h =>
      evalTactic (← `(tactic| (rw [MProg.load32]; refine MProgOk.readMem32 $h ?_)))
  | some ``VDec.Extract.MProg.readMemN, none =>
      evalTactic (← `(tactic| refine MProgOk.readMemN ?_ ?_))
  | some ``VDec.Extract.MProg.readMemN, some h =>
      evalTactic (← `(tactic| refine MProgOk.readMemN $h ?_))
  | some ``VDec.Extract.MProg.loadN, none =>
      evalTactic (← `(tactic| (rw [MProg.loadN]; refine MProgOk.readMemN ?_ ?_)))
  | some ``VDec.Extract.MProg.loadN, some h =>
      evalTactic (← `(tactic| (rw [MProg.loadN]; refine MProgOk.readMemN $h ?_)))
  | some ``VDec.Extract.MProg.writeMem, none =>
      evalTactic (← `(tactic| refine MProgOk.writeMem ?_ ?_))
  | some ``VDec.Extract.MProg.writeMem, some h =>
      evalTactic (← `(tactic| refine MProgOk.writeMem $h ?_))
  | some ``VDec.Extract.MProg.store, none =>
      evalTactic (← `(tactic| (rw [MProg.store]; refine MProgOk.writeMem ?_ ?_)))
  | some ``VDec.Extract.MProg.store, some h =>
      evalTactic (← `(tactic| (rw [MProg.store]; refine MProgOk.writeMem $h ?_)))
  | some ``VDec.Extract.MProg.ret, none =>
      evalTactic (← `(tactic| refine MProgOk.ret ?_))
  | some ``VDec.Extract.MProg.ret, some h =>
      evalTactic (← `(tactic| exact MProgOk.ret $h))
  | _, none =>
      evalTactic (← `(tactic| mprog_bind_step))
  | _, some _ =>
      throwError "mprog_step <proof>: unsupported MProg head ({p.getAppFn})"

end Meta

/-- Non-expanding head-step tactic for `MProg` and `MProgOk`:
    - Hoists leading `let` bindings out of `MProgOk` into the local context without zeta expansion.
    - Steps head `MProg.bind` / `>>=` / `*>` / `pure` forms via targeted `rw` (never `simp`).
    - Steps head `MProgOk` constructors (`readMem`, `readMem16`, `readMem32`, `writeMem`, `ret`,
      and their smart constructors `load`, `load16`, `load32`, `store`), optionally taking a witness
      term `mprog_step h`.
    - Supports `mprog_step at hyp` for targeted head `MProg.bind` rewrites in hypotheses. -/
syntax "mprog_step" (ppSpace colGt term)? (" at " ident)? : tactic

elab_rules : tactic
  | `(tactic| mprog_step) => VDec.Extract.Meta.mprogStepCore none
  | `(tactic| mprog_step $h:term) => VDec.Extract.Meta.mprogStepCore (some h)
  | `(tactic| mprog_step at $hyp:ident) => do
      Lean.Elab.Tactic.evalTactic (← `(tactic| mprog_bind_step at $hyp:ident))

end VDec.Extract
