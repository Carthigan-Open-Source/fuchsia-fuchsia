/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Lift.FnAluArithSound

/-!
# Function-Level Environment Helpers & Block Entry Initialization (`VDec.Lift.FnBlockInitSound`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Exports**:
  - Environment lookup and symbolic-value preservation helpers.
  - Block-entry initialization soundness (`checkSymLocs_spec`, `initFnBlockState_spec`)
    and private frame ownership update (`framePrivateOwnAux_bupd`).
-/

public section

set_option autoImplicit false

namespace VDec.Lift

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR

/-! ## 2. Symbolic Value & Environment Helpers -/

theorem envGetList_cons' (env : List Val) (d : Nat) (ds : List Nat) :
    envGetList env (d :: ds) = envGet env d :: envGetList env ds := rfl

theorem envGetList_append' (env : List Val) (xs ys : List Nat) :
    envGetList env (xs ++ ys) = envGetList env xs ++ envGetList env ys := by
  induction xs with
  | nil => rfl
  | cons x rest ih => simp [ih]

theorem envGetList_length' (env : List Val) (ds : List Nat) :
    (envGetList env ds).length = ds.length := by
  induction ds with
  | nil => rfl
  | cons d rest ih => simp [ih]

theorem envGetList_getElem? (env : List Val) :
    ∀ (ds : List Nat) (k : Nat) (d : Nat),
      ds[k]? = some d →
      (envGetList env ds)[k]? = some (envGet env d)
  | [], _, _, h => by simp at h
  | d0 :: rest, 0, d, h => by
      simp only [List.getElem?_cons_zero, Option.some.injEq] at h; subst h; rfl
  | _ :: rest, k + 1, d, h => by
      simp only [List.getElem?_cons_succ] at h
      exact envGetList_getElem? env rest k d h

theorem envGet_append_left' {xs ys : List Val} {i : Nat} (hi : i < xs.length) :
    envGet (xs ++ ys) i = envGet xs i := by
  induction xs generalizing i with
  | nil => simp at hi
  | cons x xs ih =>
    cases i with
    | zero => rfl
    | succ i => exact ih (by simpa using hi)

theorem envGet_append_right' {xs ys : List Val} {i : Nat} (hi : xs.length ≤ i) :
    envGet (xs ++ ys) i = envGet ys (i - xs.length) := by
  induction xs generalizing i with
  | nil => simp
  | cons x xs ih =>
    cases i with
    | zero => simp at hi
    | succ i =>
      dsimp only [List.cons_append, envGet, List.length_cons]
      have hsub : i + 1 - (xs.length + 1) = i - xs.length := by omega
      rw [hsub]
      exact ih (by simpa using hi)

theorem envGet_reverse_of_getElem?' :
    ∀ (xs : List Val) (k : Nat) (v : Val),
      xs[k]? = some v →
      envGet xs.reverse (xs.length - 1 - k) = v := by
  intro xs
  induction xs with
  | nil => intro k v h; simp at h
  | cons x xs ih =>
    intro k v h
    rw [List.reverse_cons, List.length_cons]
    cases k with
    | zero =>
      simp only [List.getElem?_cons_zero, Option.some.injEq] at h
      subst h
      have hlen : xs.reverse.length ≤ xs.length + 1 - 1 - 0 := by simp
      rw [envGet_append_right' hlen]
      have h0 : xs.length + 1 - 1 - 0 - xs.reverse.length = 0 := by simp
      rw [h0]
    | succ k' =>
      simp only [List.getElem?_cons_succ] at h
      have hlt : k' < xs.length := (List.getElem?_eq_some_iff.mp h).1
      have hidx : xs.length + 1 - 1 - (k' + 1) < xs.reverse.length := by simp; omega
      rw [envGet_append_left' hidx]
      have heq : xs.length + 1 - 1 - (k' + 1) = xs.length - 1 - k' := by omega
      rw [heq]
      exact ih k' v h

theorem envGetList_shift' {env1 env2 : List Val} {n1 n2 : Nat} {ds : List Nat}
    (hle : n1 ≤ n2)
    (hpres : ∀ id, id < n1 → envGet env2 (toDeBruijn n2 id) = envGet env1 (toDeBruijn n1 id))
    (hbnd : ∀ d ∈ ds, d < n1) :
    envGetList env2 (ds.map (fun d => d + (n2 - n1))) = envGetList env1 ds := by
  induction ds with
  | nil => rfl
  | cons d rest ih =>
    have hd : d < n1 := hbnd d (List.mem_cons_self ..)
    have hrest := ih (fun x hx => hbnd x (List.mem_cons_of_mem _ hx))
    rw [List.map_cons, envGetList_cons', envGetList_cons', hrest]
    congr 1
    let id := n1 - 1 - d
    have hid : id < n1 := by omega
    have heq1 : toDeBruijn n1 id = d := by unfold toDeBruijn; omega
    have heq2 : toDeBruijn n2 id = d + (n2 - n1) := by unfold toDeBruijn; omega
    rw [← heq2, ← heq1]
    exact hpres id hid

theorem symValDenotes64_of_symbolic {pl : LinkPlacement} {rb0 : MachineRegs}
    {env1 env2 : List Val} {n1 n2 : Nat} {sv : SymVal} {v atomBase : BitVec 64}
    (hsym : sv.isSymbolic = true) :
    symValDenotes64 pl rb0 env1 n1 sv v atomBase ↔ symValDenotes64 pl rb0 env2 n2 sv v atomBase := by
  cases sv with
  | entrySp _ => exact Iff.rfl
  | savedCallee _ => exact Iff.rfl
  | savedD _ => exact Iff.rfl
  | symPage _ _ _ => exact Iff.rfl
  | gotPage _ _ => exact Iff.rfl
  | codeAnchor _ => exact Iff.rfl
  | codeTarget _ _ _ => simp [SymVal.isSymbolic] at hsym
  | ssa _ _ => simp [SymVal.isSymbolic] at hsym

theorem symValWf_of_symbolic {n : Nat} {sv : SymVal}
    (hsym : sv.isSymbolic = true) : symValWf n sv := by
  cases sv with
  | entrySp _ => trivial
  | savedCallee _ => trivial
  | savedD _ => trivial
  | symPage _ _ _ => trivial
  | gotPage _ _ => trivial
  | codeAnchor _ => trivial
  | codeTarget _ _ _ => simp [SymVal.isSymbolic] at hsym
  | ssa _ _ => simp [SymVal.isSymbolic] at hsym

theorem symValDenotes64_rev {pl : LinkPlacement} {rb0 : MachineRegs} {env env' : List Val} {n n' : Nat}
    {sv : SymVal} {v atomBase : BitVec 64}
    (hpres : ∀ id, id < n → envGet env' (toDeBruijn n' id) = envGet env (toDeBruijn n id))
    (hwf : symValWf n sv)
    (hd : symValDenotes64 pl rb0 env' n' sv v atomBase) :
    symValDenotes64 pl rb0 env n sv v atomBase := by
  cases sv with
  | entrySp _ => exact hd
  | savedCallee _ => exact hd
  | savedD _ => exact hd
  | symPage _ _ _ => exact hd
  | gotPage _ _ => exact hd
  | codeAnchor _ => exact hd
  | codeTarget anchorOff offId shift =>
    rcases hd with ⟨w, hget, hv⟩
    exact ⟨w, by rw [← hpres offId hwf]; exact hget, hv⟩
  | ssa id ty =>
    cases ty with
    | i64 => dsimp only [symValDenotes64] at hd ⊢; rw [← hpres id hwf]; exact hd
    | i32 =>
      rcases hd with ⟨w, hget, hv⟩
      exact ⟨w, by rw [← hpres id hwf]; exact hget, hv⟩
    | v128 | flags => exact hwf.elim

/-! ## 4. Block Entry Initialization & Edge Transition Soundness -/

theorem checkSymLocs_spec {st : FnLiftState} :
    ∀ {symLocs : List (Loc × SymVal)},
      checkSymLocs st symLocs = true →
      ∀ loc sv, (loc, sv) ∈ symLocs → sv.isSymbolic = true ∧ st.getLoc loc = some sv
  | [], _, _, _, hm => nomatch hm
  | (l0, sv0) :: rest, h, loc, sv, hm => by
      unfold checkSymLocs at h
      simp only [Bool.and_eq_true, beq_iff_eq] at h
      rcases List.mem_cons.mp hm with heq | hmem
      · rcases Prod.mk.inj heq with ⟨rfl, rfl⟩
        exact ⟨h.1.1, h.1.2⟩
      · exact checkSymLocs_spec h.2 loc sv hmem

private theorem fnSetLoc_spec {st0 stA : FnLiftState} {loc : Loc} {sv0 : SymVal}
    (hd : st0.gpr.HasDepth 5) (hvd : st0.vreg.HasDepth 5)
    (hset : st0.setLoc loc (some sv0) = some stA) :
    stA.gpr.HasDepth 5 ∧ stA.vreg.HasDepth 5 ∧ stA.spOff = st0.spOff ∧ stA.slots.length = st0.slots.length ∧
    stA.flags = st0.flags ∧ stA.nextId = st0.nextId ∧ stA.revOps = st0.revOps ∧
    (∀ (idx : BitVec 5) (sv : SymVal), idx.toNat < 31 → stA.gpr.get idx.toNat = some sv →
      st0.gpr.get idx.toNat = some sv ∨ (loc = .gpr idx ∧ sv = sv0)) ∧
    (∀ (idx : BitVec 5) (id : Nat), stA.vreg.get idx.toNat = some id →
      st0.vreg.get idx.toNat = some id ∨ (loc = .vreg idx ∧ sv0 = .ssa id .v128)) ∧
    (∀ (sid : Nat) (sv : SymVal), (stA.slots[sid]?).join = some sv →
      (st0.slots[sid]?).join = some sv ∨ (loc = .slot sid ∧ sv = sv0)) := by
  cases loc with
  | gpr idx0 =>
    unfold FnLiftState.setLoc at hset
    by_cases hlt : idx0.toNat < 31
    · simp only [decide_eq_true hlt, ↓reduceIte, Option.some.injEq] at hset
      subst hset
      refine ⟨RegTree.hasDepth_set _ _ hd, hvd, rfl, rfl, rfl, rfl, rfl, ?_,
        fun _ _ hv => Or.inl hv, fun _ _ hs => Or.inl hs⟩
      intro idx sv h31 hg
      by_cases heq : idx = idx0
      · subst heq; rw [RegTree.get_set_same_aux] at hg
        simp only [Option.some.injEq] at hg; subst hg; exact Or.inr ⟨rfl, rfl⟩
      · have hne : idx0.toNat ≠ idx.toNat := fun h => heq (BitVec.eq_of_toNat_eq h.symm)
        rw [RegTree.get_set_ne (d := 5) _ hd (by omega) (by omega) hne] at hg
        exact Or.inl hg
    · simp only [decide_eq_false hlt, Bool.false_eq_true, ↓reduceIte] at hset; cases hset
  | slot sid0 =>
    unfold FnLiftState.setLoc at hset
    by_cases hlt : sid0 < st0.slots.length
    · simp only [decide_eq_true hlt, ↓reduceIte, Option.some.injEq] at hset
      subst hset
      refine ⟨hd, hvd, rfl, List.length_set, rfl, rfl, rfl,
        fun _ _ _ hg => Or.inl hg, fun _ _ hv => Or.inl hv, ?_⟩
      intro sid sv hs
      by_cases heq : sid = sid0
      · subst heq; rw [List.getElem?_set_self hlt] at hs
        simp only [Option.join_some, Option.some.injEq] at hs; subst hs; exact Or.inr ⟨rfl, rfl⟩
      · rw [List.getElem?_set_ne (Ne.symm heq)] at hs; exact Or.inl hs
    · simp only [decide_eq_false hlt, Bool.false_eq_true, ↓reduceIte] at hset; cases hset
  | vreg vidx0 =>
    cases sv0 with
    | entrySp _ | savedCallee _ | savedD _ | symPage _ _ _ | gotPage _ _ | codeAnchor _ | codeTarget _ _ _ => simp [FnLiftState.setLoc] at hset
    | ssa id0 ty0 =>
      cases ty0 with
      | i32 | i64 | flags => simp [FnLiftState.setLoc] at hset
      | v128 =>
        simp only [FnLiftState.setLoc, Option.some.injEq] at hset
        subst hset
        refine ⟨hd, RegTree.hasDepth_set _ _ hvd, rfl, rfl, rfl, rfl, rfl,
          fun _ _ _ hg => Or.inl hg, ?_, fun _ _ hs => Or.inl hs⟩
        intro idx id hv
        by_cases heq : idx = vidx0
        · subst heq; rw [RegTree.get_set_same_aux] at hv
          simp only [Option.some.injEq] at hv; subst hv; exact Or.inr ⟨rfl, rfl⟩
        · have hne : vidx0.toNat ≠ idx.toNat := fun h => heq (BitVec.eq_of_toNat_eq h.symm)
          rw [RegTree.get_set_ne (d := 5) _ hvd vidx0.isLt idx.isLt hne] at hv
          exact Or.inl hv

private theorem initFnSymLocs_spec :
    ∀ (symLocs : List (Loc × SymVal)) (st0 st1 : FnLiftState),
      initFnSymLocs symLocs st0 = some st1 →
      st0.gpr.HasDepth 5 →
      st0.vreg.HasDepth 5 →
      st1.gpr.HasDepth 5 ∧
      st1.vreg.HasDepth 5 ∧
      st1.spOff = st0.spOff ∧
      st1.slots.length = st0.slots.length ∧
      st1.flags = st0.flags ∧
      st1.nextId = st0.nextId ∧
      st1.revOps = st0.revOps ∧
      (∀ (idx : BitVec 5) (sv : SymVal), idx.toNat < 31 → st1.gpr.get idx.toNat = some sv →
        st0.gpr.get idx.toNat = some sv ∨ (sv.isSymbolic = true ∧ (.gpr idx, sv) ∈ symLocs)) ∧
      (∀ (idx : BitVec 5) (id : Nat), st1.vreg.get idx.toNat = some id →
        st0.vreg.get idx.toNat = some id) ∧
      (∀ (sid : Nat) (sv : SymVal), (st1.slots[sid]?).join = some sv →
        (st0.slots[sid]?).join = some sv ∨ (sv.isSymbolic = true ∧ (.slot sid, sv) ∈ symLocs)) := by
  intro symLocs
  induction symLocs with
  | nil =>
    intro st0 st1 h hd hvd
    simp only [initFnSymLocs, Option.some.injEq] at h; subst h
    exact ⟨hd, hvd, rfl, rfl, rfl, rfl, rfl, fun _ _ _ hg => Or.inl hg, fun _ _ hv => hv, fun _ _ hs => Or.inl hs⟩
  | cons pair rest ih =>
    intro st0 st1 h hd hvd
    rcases pair with ⟨loc, sv0⟩
    unfold initFnSymLocs at h
    by_cases hc : (sv0.isSymbolic && (st0.getLoc loc).isNone) = true
    · simp only [hc, ↓reduceIte] at h
      simp only [Bool.and_eq_true, Option.isNone_iff_eq_none] at hc
      cases hset : st0.setLoc loc (some sv0) with
      | none => simp [hset] at h
      | some stA =>
        simp only [hset] at h
        obtain ⟨hdA, hvdA, hsp_eq, hsl_len, hfl_eq, hn_eq, hr_eq, hgprA, hvregA, hslotA⟩ := fnSetLoc_spec hd hvd hset
        obtain ⟨hd1, hvd1, hsp1, hsl1, hfl1, hn1, hr1, hgpr1, hvreg1, hslot1⟩ := ih stA st1 h hdA hvdA
        refine ⟨hd1, hvd1, hsp1.trans hsp_eq, hsl1.trans hsl_len, hfl1.trans hfl_eq,
          hn1.trans hn_eq, hr1.trans hr_eq, ?_, ?_, ?_⟩
        · intro idx sv h31 hg
          rcases hgpr1 idx sv h31 hg with hgA | ⟨hsym, hmem⟩
          · rcases hgprA idx sv h31 hgA with hg0 | ⟨rfl, rfl⟩
            · exact Or.inl hg0
            · exact Or.inr ⟨hc.1, List.mem_cons_self ..⟩
          · exact Or.inr ⟨hsym, List.mem_cons_of_mem _ hmem⟩
        · intro idx id hv
          have hvA := hvreg1 idx id hv
          rcases hvregA idx id hvA with hv0 | ⟨_, hssa⟩
          · exact hv0
          · rw [hssa] at hc; simp [SymVal.isSymbolic] at hc
        · intro sid sv hs
          rcases hslot1 sid sv hs with hsA | ⟨hsym, hmem⟩
          · rcases hslotA sid sv hsA with hs0 | ⟨rfl, rfl⟩
            · exact Or.inl hs0
            · exact Or.inr ⟨hc.1, List.mem_cons_self ..⟩
          · exact Or.inr ⟨hsym, List.mem_cons_of_mem _ hmem⟩
    · simp only [Bool.eq_false_iff.mpr hc, Bool.false_eq_true, ↓reduceIte] at h; cases h

private theorem initFnSsaLocs_spec :
    ∀ (id0 : Nat) (ssaLocs : List (Loc × Ty)) (st0 st1 : FnLiftState),
      initFnSsaLocs id0 ssaLocs st0 = some st1 →
      st0.gpr.HasDepth 5 →
      st0.vreg.HasDepth 5 →
      st1.gpr.HasDepth 5 ∧
      st1.vreg.HasDepth 5 ∧
      st1.spOff = st0.spOff ∧
      st1.slots.length = st0.slots.length ∧
      st1.flags = st0.flags ∧
      st1.nextId = st0.nextId ∧
      st1.revOps = st0.revOps ∧
      (∀ (idx : BitVec 5) (sv : SymVal), idx.toNat < 31 → st1.gpr.get idx.toNat = some sv →
        st0.gpr.get idx.toNat = some sv ∨
        ∃ k ty, k < ssaLocs.length ∧ ssaLocs[k]? = some (.gpr idx, ty) ∧
          (ty = .i64 ∨ ty = .i32) ∧ sv = .ssa (id0 + k) ty) ∧
      (∀ (idx : BitVec 5) (id : Nat), st1.vreg.get idx.toNat = some id →
        st0.vreg.get idx.toNat = some id ∨
        ∃ k, k < ssaLocs.length ∧ ssaLocs[k]? = some (.vreg idx, .v128) ∧ id = id0 + k) ∧
      (∀ (sid : Nat) (sv : SymVal), (st1.slots[sid]?).join = some sv →
        (st0.slots[sid]?).join = some sv ∨
        ∃ k ty, k < ssaLocs.length ∧ ssaLocs[k]? = some (.slot sid, ty) ∧
          (ty = .i64 ∨ ty = .i32) ∧ sv = .ssa (id0 + k) ty) := by
  intro id0 ssaLocs
  induction ssaLocs generalizing id0 with
  | nil =>
    intro st0 st1 h hd hvd
    simp only [initFnSsaLocs, Option.some.injEq] at h; subst h
    exact ⟨hd, hvd, rfl, rfl, rfl, rfl, rfl,
      fun _ _ _ hg => Or.inl hg, fun _ _ hv => Or.inl hv, fun _ _ hs => Or.inl hs⟩
  | cons pair rest ih =>
    intro st0 st1 h hd hvd
    rcases pair with ⟨loc, ty0⟩
    unfold initFnSsaLocs at h
    have hvalid_and_step :
        (match loc, ty0 with
         | .vreg _, .v128 => True
         | .gpr _, .i64 | .gpr _, .i32 | .slot _, .i64 | .slot _, .i32 => True
         | _, _ => False) ∧
        (match st0.setLoc loc (some (.ssa id0 ty0)) with
         | some stA => initFnSsaLocs (id0 + 1) rest stA
         | none => none) = some st1 := by
      cases loc <;> cases ty0 <;>
        simp only [Bool.false_and, Bool.true_and, Bool.false_eq_true, ↓reduceIte] at h
      all_goals
        first
        | cases h
        | (split at h
           · exact ⟨trivial, h⟩
           · cases h)
    rcases hvalid_and_step with ⟨hvt, hstep⟩
    cases hset : st0.setLoc loc (some (.ssa id0 ty0)) with
    | none => simp [hset] at hstep
    | some stA =>
      simp only [hset] at hstep
      obtain ⟨hdA, hvdA, hsp_eq, hsl_len, hfl_eq, hn_eq, hr_eq, hgprA, hvregA, hslotA⟩ := fnSetLoc_spec hd hvd hset
      obtain ⟨hd1, hvd1, hsp1, hsl1, hfl1, hn1, hr1, hgpr1, hvreg1, hslot1⟩ := ih (id0 + 1) stA st1 hstep hdA hvdA
      refine ⟨hd1, hvd1, hsp1.trans hsp_eq, hsl1.trans hsl_len, hfl1.trans hfl_eq,
        hn1.trans hn_eq, hr1.trans hr_eq, ?_, ?_, ?_⟩
      · intro idx sv h31 hg
        rcases hgpr1 idx sv h31 hg with hgA | ⟨k, ty, hk, hgetk, hty, rfl⟩
        · rcases hgprA idx sv h31 hgA with hg0 | ⟨rfl, rfl⟩
          · exact Or.inl hg0
          · have hty0 : ty0 = .i64 ∨ ty0 = .i32 := by cases ty0 <;> simp at hvt ⊢
            exact Or.inr ⟨0, ty0, Nat.zero_lt_succ _, rfl, hty0, by simp⟩
        · exact Or.inr ⟨k + 1, ty, Nat.succ_lt_succ hk, hgetk, hty, by congr 1; omega⟩
      · intro idx id hv
        rcases hvreg1 idx id hv with hvA | ⟨k, hk, hgetk, rfl⟩
        · rcases hvregA idx id hvA with hv0 | ⟨rfl, hssa⟩
          · exact Or.inl hv0
          · rcases SymVal.ssa.inj hssa with ⟨rfl, rfl⟩
            exact Or.inr ⟨0, Nat.zero_lt_succ _, rfl, by simp⟩
        · exact Or.inr ⟨k + 1, Nat.succ_lt_succ hk, hgetk, by omega⟩
      · intro sid sv hs
        rcases hslot1 sid sv hs with hsA | ⟨k, ty, hk, hgetk, hty, rfl⟩
        · rcases hslotA sid sv hsA with hs0 | ⟨rfl, rfl⟩
          · exact Or.inl hs0
          · have hty0 : ty0 = .i64 ∨ ty0 = .i32 := by cases ty0 <;> simp at hvt ⊢
            exact Or.inr ⟨0, ty0, Nat.zero_lt_succ _, rfl, hty0, by simp⟩
        · exact Or.inr ⟨k + 1, ty, Nat.succ_lt_succ hk, hgetk, hty, by congr 1; omega⟩

theorem initFnBlockState_spec {lay : FrameLayout} {bin : FnBlockInHint}
    {stTgt : FnLiftState} {paramTys : List Ty}
    (hinit : initFnBlockState lay bin = some (stTgt, paramTys)) :
    stTgt.gpr.HasDepth 5 ∧
    stTgt.vreg.HasDepth 5 ∧
    stTgt.spOff = bin.spOff ∧
    -(Int.ofNat lay.frameSize) ≤ bin.spOff ∧
    bin.spOff ≤ 0 ∧
    bin.spOff % 16 = 0 ∧
    stTgt.slots.length = lay.numSlots ∧
    stTgt.revOps = [] ∧
    (if bin.hasFlags then
       stTgt.flags = some bin.ssaLocs.length ∧ stTgt.nextId = bin.ssaLocs.length + 1
     else
       stTgt.flags = none ∧ stTgt.nextId = bin.ssaLocs.length) ∧
    (∀ (idx : BitVec 5) (sv : SymVal), idx.toNat < 31 → stTgt.gpr.get idx.toNat = some sv →
      (sv.isSymbolic = true ∧ (.gpr idx, sv) ∈ bin.symLocs) ∨
      ∃ k ty, k < bin.ssaLocs.length ∧ bin.ssaLocs[k]? = some (.gpr idx, ty) ∧
        (ty = .i64 ∨ ty = .i32) ∧ sv = .ssa k ty) ∧
    (∀ (idx : BitVec 5) (id : Nat), stTgt.vreg.get idx.toNat = some id →
      ∃ k, k < bin.ssaLocs.length ∧ bin.ssaLocs[k]? = some (.vreg idx, .v128) ∧ id = k) ∧
    (∀ (sid : Nat) (sv : SymVal), (stTgt.slots[sid]?).join = some sv →
      (sv.isSymbolic = true ∧ (.slot sid, sv) ∈ bin.symLocs) ∨
      ∃ k ty, k < bin.ssaLocs.length ∧ bin.ssaLocs[k]? = some (.slot sid, ty) ∧
        (ty = .i64 ∨ ty = .i32) ∧ sv = .ssa k ty) := by
  unfold initFnBlockState at hinit
  by_cases hsp : (decide (-(Int.ofNat lay.frameSize) ≤ bin.spOff) && decide (bin.spOff ≤ 0) &&
      (bin.spOff % 16 == 0)) = true
  · simp only [hsp, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at hinit
    simp only [Bool.and_eq_true, decide_eq_true_eq, beq_iff_eq] at hsp
    let emptySt : FnLiftState := {
      spOff := bin.spOff, gpr := RegTree.mk32 none, vreg := RegTree.mk32 none,
      slots := List.replicate lay.numSlots none, flags := none, nextId := 0, revOps := [],
      dSaved := bin.dSaved }
    cases hs1 : initFnSymLocs bin.symLocs emptySt with
    | none => simp [emptySt, hs1] at hinit
    | some st1 =>
      simp only [emptySt, hs1, bind, Option.bind] at hinit
      cases hs2 : initFnSsaLocs 0 bin.ssaLocs st1 with
      | none => simp [hs2] at hinit
      | some st2 =>
        simp only [hs2] at hinit
        obtain ⟨hd1, hvd1, hsp1, hsl1, hfl1, _, hr1, hgpr1, hvreg1, hslot1⟩ :=
          initFnSymLocs_spec bin.symLocs emptySt st1 hs1 (RegTree.hasDepth_mk32 none) (RegTree.hasDepth_mk32 none)
        obtain ⟨hd2, hvd2, hsp2, hsl2, hfl2, _, hr2, hgpr2, hvreg2, hslot2⟩ :=
          initFnSsaLocs_spec 0 bin.ssaLocs st1 st2 hs2 hd1 hvd1
        have hnone_gpr : ∀ (idx : BitVec 5) (sv : SymVal), emptySt.gpr.get idx.toNat = some sv → False := by
          intro idx sv hg; dsimp only [emptySt] at hg; rw [RegTree.get_mk32] at hg; cases hg
        have hnone_vreg : ∀ (idx : BitVec 5) (id : Nat), emptySt.vreg.get idx.toNat = some id → False := by
          intro idx id hg; dsimp only [emptySt] at hg; rw [RegTree.get_mk32] at hg; cases hg
        have hnone_slot : ∀ (sid : Nat) (sv : SymVal), (emptySt.slots[sid]?).join = some sv → False := by
          intro sid sv hs; dsimp only [emptySt] at hs
          by_cases hlt : sid < lay.numSlots
          · rw [List.getElem?_eq_getElem (by simpa using hlt)] at hs; simp at hs
          · rw [List.getElem?_eq_none (by simp; omega)] at hs; cases hs
        have hgpr_fin : ∀ (idx : BitVec 5) (sv : SymVal), idx.toNat < 31 → st2.gpr.get idx.toNat = some sv →
            (sv.isSymbolic = true ∧ (.gpr idx, sv) ∈ bin.symLocs) ∨
            ∃ k ty, k < bin.ssaLocs.length ∧ bin.ssaLocs[k]? = some (.gpr idx, ty) ∧
              (ty = .i64 ∨ ty = .i32) ∧ sv = .ssa k ty := by
          intro idx sv h31 hg
          rcases hgpr2 idx sv h31 hg with hg1 | ⟨k, ty, hk, hgetk, hty, rfl⟩
          · rcases hgpr1 idx sv h31 hg1 with hg0 | hsym
            · exact (hnone_gpr idx sv hg0).elim
            · exact Or.inl hsym
          · exact Or.inr ⟨k, ty, hk, hgetk, hty, by simp⟩
        have hvreg_fin : ∀ (idx : BitVec 5) (id : Nat), st2.vreg.get idx.toNat = some id →
            ∃ k, k < bin.ssaLocs.length ∧ bin.ssaLocs[k]? = some (.vreg idx, .v128) ∧ id = k := by
          intro idx id hv
          rcases hvreg2 idx id hv with hv1 | ⟨k, hk, hgetk, rfl⟩
          · exact (hnone_vreg idx id (hvreg1 idx id hv1)).elim
          · exact ⟨k, hk, hgetk, by simp⟩
        have hslot_fin : ∀ (sid : Nat) (sv : SymVal), (st2.slots[sid]?).join = some sv →
            (sv.isSymbolic = true ∧ (.slot sid, sv) ∈ bin.symLocs) ∨
            ∃ k ty, k < bin.ssaLocs.length ∧ bin.ssaLocs[k]? = some (.slot sid, ty) ∧
              (ty = .i64 ∨ ty = .i32) ∧ sv = .ssa k ty := by
          intro sid sv hs
          rcases hslot2 sid sv hs with hs1' | ⟨k, ty, hk, hgetk, hty, rfl⟩
          · rcases hslot1 sid sv hs1' with hs0 | hsym
            · exact (hnone_slot sid sv hs0).elim
            · exact Or.inl hsym
          · exact Or.inr ⟨k, ty, hk, hgetk, hty, by simp⟩
        by_cases hfl : bin.hasFlags = true
        · simp only [hfl, ↓reduceIte, Option.some.injEq] at hinit
          obtain ⟨rfl, rfl⟩ := Prod.mk.inj hinit
          exact ⟨hd2, hvd2, hsp2.trans hsp1, hsp.1.1, hsp.1.2, hsp.2,
            hsl2.trans (hsl1.trans (List.length_replicate)), hr2.trans hr1,
            by simp [hfl], hgpr_fin, hvreg_fin, hslot_fin⟩
        · have hflf : bin.hasFlags = false := Bool.eq_false_iff.mpr hfl
          simp only [hflf, Bool.false_eq_true, ↓reduceIte, Option.some.injEq] at hinit
          obtain ⟨rfl, rfl⟩ := Prod.mk.inj hinit
          exact ⟨hd2, hvd2, hsp2.trans hsp1, hsp.1.1, hsp.1.2, hsp.2,
            hsl2.trans (hsl1.trans (List.length_replicate)), hr2.trans hr1,
            by simp [hflf, hfl2.trans hfl1, emptySt], hgpr_fin, hvreg_fin, hslot_fin⟩
  · simp only [Bool.eq_false_iff.mpr hsp, Bool.not_false, ↓reduceIte] at hinit; cases hinit

private theorem fnSetLoc_dSaved {st0 st1 : FnLiftState} {loc : Loc} {v : Option SymVal}
    (h : st0.setLoc loc v = some st1) : st1.dSaved = st0.dSaved := by
  cases loc with
  | gpr idx =>
    unfold FnLiftState.setLoc at h
    by_cases hlt : idx.toNat < 31
    · simp only [decide_eq_true hlt, ↓reduceIte, Option.some.injEq] at h; subst h; rfl
    · simp only [decide_eq_false hlt, Bool.false_eq_true, ↓reduceIte] at h; cases h
  | slot sid =>
    unfold FnLiftState.setLoc at h
    by_cases hlt : sid < st0.slots.length
    · simp only [decide_eq_true hlt, ↓reduceIte, Option.some.injEq] at h; subst h; rfl
    · simp only [decide_eq_false hlt, Bool.false_eq_true, ↓reduceIte] at h; cases h
  | vreg idx =>
    cases v with
    | none => simp only [FnLiftState.setLoc, Option.some.injEq] at h; subst h; rfl
    | some sv =>
      cases sv with
      | ssa id ty =>
        cases ty with
        | v128 => simp only [FnLiftState.setLoc, Option.some.injEq] at h; subst h; rfl
        | i32 | i64 | flags => simp [FnLiftState.setLoc] at h
      | entrySp _ | savedCallee _ | savedD _ | symPage _ _ _ | gotPage _ _ | codeAnchor _ | codeTarget _ _ _ =>
        simp [FnLiftState.setLoc] at h

private theorem initFnSymLocs_dSaved :
    ∀ (xs : List (Loc × SymVal)) (st0 st1 : FnLiftState),
      initFnSymLocs xs st0 = some st1 → st1.dSaved = st0.dSaved
  | [], _, _, h => by simp only [initFnSymLocs, Option.some.injEq] at h; subst h; rfl
  | (loc, sv) :: rest, st0, st1, h => by
    unfold initFnSymLocs at h
    by_cases hc : (sv.isSymbolic && (st0.getLoc loc).isNone) = true
    · simp only [hc, ↓reduceIte] at h
      cases hs : st0.setLoc loc (some sv) with
      | none => rw [hs] at h; cases h
      | some stA =>
        rw [hs] at h
        exact (initFnSymLocs_dSaved rest stA st1 h).trans (fnSetLoc_dSaved hs)
    · simp only [Bool.eq_false_iff.mpr hc, Bool.false_eq_true, ↓reduceIte] at h; cases h

private theorem initFnSsaLocs_dSaved :
    ∀ (id : Nat) (xs : List (Loc × Ty)) (st0 st1 : FnLiftState),
      initFnSsaLocs id xs st0 = some st1 → st1.dSaved = st0.dSaved
  | _, [], _, _, h => by simp only [initFnSsaLocs, Option.some.injEq] at h; subst h; rfl
  | id, (loc, ty) :: rest, st0, st1, h => by
    unfold initFnSsaLocs at h
    have hstep : ∃ stA, st0.setLoc loc (some (.ssa id ty)) = some stA ∧
        initFnSsaLocs (id + 1) rest stA = some st1 := by
      cases hn : (st0.getLoc loc).isNone with
      | false =>
        simp only [hn, Bool.and_false, Bool.false_eq_true, ↓reduceIte] at h; cases h
      | true =>
        simp only [hn, Bool.and_true] at h
        have hok : (match st0.setLoc loc (some (.ssa id ty)) with
            | some stA => initFnSsaLocs (id + 1) rest stA
            | none => none) = some st1 := by
          cases loc <;> cases ty <;> first | exact h | (simp at h)
        cases hs : st0.setLoc loc (some (.ssa id ty)) with
        | none => rw [hs] at hok; cases hok
        | some stA => rw [hs] at hok; exact ⟨stA, rfl, hok⟩
    obtain ⟨stA, hs, hrest⟩ := hstep
    exact (initFnSsaLocs_dSaved (id + 1) rest stA st1 hrest).trans (fnSetLoc_dSaved hs)

theorem initFnBlockState_dSaved {lay : FrameLayout} {bin : FnBlockInHint}
    {stTgt : FnLiftState} {paramTys : List Ty}
    (hinit : initFnBlockState lay bin = some (stTgt, paramTys)) :
    stTgt.dSaved = bin.dSaved := by
  unfold initFnBlockState at hinit
  by_cases hsp : (decide (-(Int.ofNat lay.frameSize) ≤ bin.spOff) && decide (bin.spOff ≤ 0) &&
      (bin.spOff % 16 == 0)) = true
  · simp only [hsp, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at hinit
    let emptySt : FnLiftState := {
      spOff := bin.spOff, gpr := RegTree.mk32 none, vreg := RegTree.mk32 none,
      slots := List.replicate lay.numSlots none, flags := none, nextId := 0, revOps := [],
      dSaved := bin.dSaved }
    cases hs1 : initFnSymLocs bin.symLocs emptySt with
    | none => simp [emptySt, hs1] at hinit
    | some st1 =>
      simp only [emptySt, hs1, bind, Option.bind] at hinit
      cases hs2 : initFnSsaLocs 0 bin.ssaLocs st1 with
      | none => simp [hs2] at hinit
      | some st2 =>
        simp only [hs2] at hinit
        have hd1 := initFnSymLocs_dSaved bin.symLocs emptySt st1 hs1
        have hd2 := initFnSsaLocs_dSaved 0 bin.ssaLocs st1 st2 hs2
        by_cases hfl : bin.hasFlags = true
        · simp only [hfl, ↓reduceIte, Option.some.injEq] at hinit
          obtain ⟨rfl, rfl⟩ := Prod.mk.inj hinit; exact hd2.trans hd1
        · simp only [Bool.eq_false_iff.mpr hfl, Bool.false_eq_true, ↓reduceIte, Option.some.injEq] at hinit
          obtain ⟨rfl, rfl⟩ := Prod.mk.inj hinit; exact hd2.trans hd1
  · simp only [Bool.eq_false_iff.mpr hsp, Bool.not_false, ↓reduceIte] at hinit; cases hinit

theorem framePrivateOwnAux_bupd {pl : LinkPlacement} {frameBase atomBase : BitVec 64} {rb0 : MachineRegs}
    {env1 env2 : List Val} {n1 n2 : Nat} {slots1 slots2 : List (Option SymVal)}
    (hslot : ∀ (sid : Nat) (addr : BitVec 64) (w : Nat),
      slotOwn pl rb0 env1 n1 addr w ((slots1[sid]?).join) atomBase ⊢
        |==> slotOwn pl rb0 env2 n2 addr w ((slots2[sid]?).join) atomBase)
    (regs : List FrameRegion) :
    framePrivateOwnAux pl frameBase rb0 env1 n1 slots1 regs atomBase ⊢
      |==> framePrivateOwnAux pl frameBase rb0 env2 n2 slots2 regs atomBase := by
  induction regs with
  | nil => exact bupd_intro _
  | cons r rest ih =>
    cases r with
    | alloca _ _ _ => exact ih
    | pad _ _ => exact Entails.trans (sepConj_mono_right _ ih) (bupd_frame_l _ _)
    | slot sid off w =>
      exact Entails.trans (sepConj_mono (hslot sid _ w) ih) (bupd_sepConj _ _)

end VDec.Lift
