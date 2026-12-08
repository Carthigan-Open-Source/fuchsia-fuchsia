/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Logic.World
public meta import Lean
public meta import ProofLib.Logic.World

/-!
# Balanced Spatial Reflection Trees & Fast Ground Disjointness (`ProofLib.Sep.Tree`)

- **Layer / Role**: Untrusted separation-logic proof automation (`ProofLib:Proof`).
- **Purpose**: Provides a balanced binary reflection tree (`SepTree`) with `O(log n)` leaf
  extraction, persistent duplication, in-place carved-leftover insertion, and `O(log m)`
  divide-and-conquer action composition, together with `O(1)` ground-constant fast-rejection and
  hash-bucketed spatial atom indexing (`AtomIndex`) for `50–120+`-atom frames.
-/

public section

namespace Carbon

/-! ## 1. Balanced Binary Spatial Tree (`SepTree`) & Kernel Combinators -/

/-- Binary tree of `SepProp` atoms used for `O(log n)`-depth spatial reflection. -/
inductive SepTree : Type where
  | empty : SepTree
  | leaf (P : SepProp) : SepTree
  | node (l r : SepTree) : SepTree
  deriving Inhabited

/-- Interpret a `SepTree` as a `SepProp` assertion. -/
@[expose] def SepTree.eval : SepTree → SepProp
  | .empty => emp
  | .leaf P => P
  | .node l r => l.eval ∗ r.eval

theorem sepTree_bal_empty (tailL : List SepProp) :
    sepBig tailL = (SepTree.empty.eval ∗ sepBig tailL) :=
  (emp_sepConj (sepBig tailL)).symm

theorem sepTree_bal_leaf (P : SepProp) (tailL : List SepProp) :
    sepBig (P :: tailL) = ((SepTree.leaf P).eval ∗ sepBig tailL) := rfl

theorem sepTree_bal_join (inL midL tailL : List SepProp) (l r : SepTree)
    (hl : sepBig inL = (l.eval ∗ sepBig midL))
    (hr : sepBig midL = (r.eval ∗ sepBig tailL)) :
    sepBig inL = ((SepTree.node l r).eval ∗ sepBig tailL) := by
  dsimp only [SepTree.eval]
  rw [hl, hr, sepConj_assoc]

theorem sepTree_bal_list (ps : List SepProp) (t : SepTree)
    (hBal : sepBig ps = (t.eval ∗ sepBig [])) :
    sepBig ps = t.eval := by
  rw [hBal, sepBig_nil, sepConj_emp]

theorem sepTree_bal_top (e : SepProp) (ps : List SepProp) (t : SepTree)
    (hFlat : e = sepBig ps)
    (hBal : sepBig ps = (t.eval ∗ sepBig [])) :
    e = t.eval :=
  hFlat.trans (sepTree_bal_list ps t hBal)

/-! ### Zero-`List` Direct Right-Spine `SepTree` Balancing Combinators -/

theorem sepRight_emp_l (Q out : SepProp) (hq : Q = out) :
    (emp ∗ Q) = out :=
  (emp_sepConj Q).trans hq

theorem sepRight_emp_r (P out : SepProp) (hp : P = out) :
    (P ∗ emp) = out :=
  (sepConj_emp P).trans hp

theorem sepRight_assoc (A B C out : SepProp) (h : (A ∗ (B ∗ C)) = out) :
    ((A ∗ B) ∗ C) = out :=
  (sepConj_assoc A B C).trans h

theorem sepRight_cons (A Q R : SepProp) (hq : Q = R) :
    (A ∗ Q) = (A ∗ R) :=
  congrArg (sepConj A) hq

theorem sepTree_bal_acc_empty (acc : SepProp) :
    acc = (SepTree.empty.eval ∗ acc) :=
  (emp_sepConj acc).symm

theorem sepTree_bal_acc_leaf (P acc : SepProp) :
    (P ∗ acc) = ((SepTree.leaf P).eval ∗ acc) := rfl

theorem sepTree_bal_acc_last (P : SepProp) :
    P = ((SepTree.leaf P).eval ∗ emp) :=
  (sepConj_emp P).symm

theorem sepTree_bal_acc_join (inP midP tailP : SepProp) (l r : SepTree)
    (hl : inP = (l.eval ∗ midP))
    (hr : midP = (r.eval ∗ tailP)) :
    inP = ((SepTree.node l r).eval ∗ tailP) := by
  dsimp only [SepTree.eval]
  rw [hl, hr, sepConj_assoc]

theorem sepTree_bal_acc_top (inP : SepProp) (t : SepTree)
    (h : inP = (t.eval ∗ emp)) :
    inP = t.eval :=
  h.trans (sepConj_emp t.eval)

/-! ### Unflattening `SepTree` to Right-Associated `SepProp` -/

theorem sepTree_all_empty_empty : SepTree.empty.eval = emp := rfl

theorem sepTree_all_empty_node (l r : SepTree) (hl : l.eval = emp) (hr : r.eval = emp) :
    (SepTree.node l r).eval = emp := by
  dsimp only [SepTree.eval]
  rw [hl, hr, emp_sepConj]

theorem sepTree_empty_cat (acc : SepProp) :
    (SepTree.empty.eval ∗ acc) = acc :=
  emp_sepConj acc

theorem sepTree_leaf_cat (P acc : SepProp) :
    ((SepTree.leaf P).eval ∗ acc) = (P ∗ acc) := rfl

theorem sepTree_leaf_last (P : SepProp) :
    ((SepTree.leaf P).eval ∗ emp) = P :=
  sepConj_emp P

theorem sepTree_node_cat (l r : SepTree) (acc mid out : SepProp)
    (hr : (r.eval ∗ acc) = mid)
    (hl : (l.eval ∗ mid) = out) :
    ((SepTree.node l r).eval ∗ acc) = out := by
  dsimp only [SepTree.eval]
  rw [sepConj_assoc, hr, hl]

theorem sepTree_unflatten_top (t : SepTree) (out : SepProp)
    (h : (t.eval ∗ emp) = out) :
    t.eval = out :=
  (sepConj_emp t.eval).symm.trans h

/-! ### `O(log n)` Leaf Extraction, Persistent Duplication, & In-Place Leftover Insertion -/

theorem sepTree_pull_leaf (P : SepProp) :
    (SepTree.leaf P).eval = (P ∗ SepTree.empty.eval) :=
  (sepConj_emp P).symm

theorem sepTree_pull_left (P : SepProp) (l l' r : SepTree)
    (h : l.eval = (P ∗ l'.eval)) :
    (SepTree.node l r).eval = (P ∗ (SepTree.node l' r).eval) := by
  dsimp only [SepTree.eval]
  rw [h, sepConj_assoc]

theorem sepTree_pull_right (P : SepProp) (l r r' : SepTree)
    (h : r.eval = (P ∗ r'.eval)) :
    (SepTree.node l r).eval = (P ∗ (SepTree.node l r').eval) := by
  dsimp only [SepTree.eval]
  rw [h, sepConj_left_comm]

theorem sepTree_dup_of_pull (t t' : SepTree) (C : SepProp) [SepPersistent C]
    (h : t.eval = (C ∗ t'.eval)) :
    t.eval = (C ∗ t.eval) := by
  calc t.eval
    _ = (C ∗ t'.eval) := h
    _ = (C ∗ C ∗ t'.eval) := pers_dup_left C t'.eval
    _ = (C ∗ t.eval) := by rw [← h]

theorem sepTree_ins_empty (R : SepProp) :
    (R ∗ SepTree.empty.eval) = (SepTree.leaf R).eval :=
  sepConj_emp R

theorem sepTree_ins_pair (R1 R2 : SepProp) :
    ((R1 ∗ R2) ∗ SepTree.empty.eval) = (SepTree.node (.leaf R1) (.leaf R2)).eval :=
  sepConj_emp (R1 ∗ R2)

theorem sepTree_ins_left (Rem : SepProp) (l l' r : SepTree)
    (h : (Rem ∗ l.eval) = l'.eval) :
    (Rem ∗ (SepTree.node l r).eval) = (SepTree.node l' r).eval := by
  dsimp only [SepTree.eval]
  rw [← sepConj_assoc, h]

theorem sepTree_ins_right (Rem : SepProp) (l r r' : SepTree)
    (h : (Rem ∗ r.eval) = r'.eval) :
    (Rem ∗ (SepTree.node l r).eval) = (SepTree.node l r').eval := by
  dsimp only [SepTree.eval]
  rw [sepConj_left_comm, h]

/-! ### Phase 1 Pure Extraction Over `SepTree` -/

theorem sepTree_extract_false (t t' : SepTree) (FullRHS : SepProp)
    (hpull : t.eval = (⌜False⌝ ∗ t'.eval)) :
    t.eval ⊢ FullRHS := by
  rw [hpull, pure_false_sepConj]
  exact false_elim FullRHS

theorem sepTree_drop_true (t t' : SepTree) (FullRHS : SepProp)
    (hpull : t.eval = (⌜True⌝ ∗ t'.eval))
    (h : t'.eval ⊢ FullRHS) :
    t.eval ⊢ FullRHS := by
  rw [hpull]
  exact pure_sepConj_elim_left fun _ => h

theorem sepTree_extract_pure (t t' : SepTree) (φ : Prop) (FullRHS : SepProp)
    (hpull : t.eval = (⌜φ⌝ ∗ t'.eval))
    (h : φ → (t'.eval ⊢ FullRHS)) :
    t.eval ⊢ FullRHS := by
  rw [hpull]
  exact pure_sepConj_elim_left h

/-! ### `O(log m)` Divide-and-Conquer Equality, Entailment, & `bupd` Composition -/

theorem sepTree_step_eq (P Q : SepProp) (inT outT : SepTree)
    (hpull : inT.eval = (P ∗ outT.eval))
    (heq : P = Q) :
    inT.eval = ((SepTree.leaf Q).eval ∗ outT.eval) := by
  dsimp only [SepTree.eval]
  rw [hpull, heq]

theorem sepTree_comp_eq (t0 t1 t2 qL qR : SepTree)
    (hL : t0.eval = (qL.eval ∗ t1.eval))
    (hR : t1.eval = (qR.eval ∗ t2.eval)) :
    t0.eval = ((SepTree.node qL qR).eval ∗ t2.eval) := by
  dsimp only [SepTree.eval]
  rw [hL, hR, sepConj_assoc]

theorem sepTree_close_perm_eq (t0 tOut qT : SepTree)
    (hPerm : t0.eval = (qT.eval ∗ tOut.eval))
    (hEmpty : tOut.eval = emp) :
    t0.eval = qT.eval := by
  rw [hPerm, hEmpty, sepConj_emp]

theorem sepTree_finish_perm_eq (lhs rhs : SepProp) (tL tR : SepTree)
    (hL : lhs = tL.eval) (hR : rhs = tR.eval) (hEq : tL.eval = tR.eval) :
    lhs = rhs :=
  hL.trans (hEq.trans hR.symm)

theorem sepTree_pull_multi_empty (lhs target frameExpr : SepProp) (tL : SepTree)
    (hL : lhs = tL.eval)
    (hT : target = emp)
    (hF : tL.eval = frameExpr) :
    lhs = (target ∗ frameExpr) := by
  rw [hL, hT, hF, emp_sepConj]

theorem sepTree_pull_multi_finish (lhs target frameExpr : SepProp) (tL tT tRem : SepTree)
    (hL : lhs = tL.eval)
    (hT : target = tT.eval)
    (hF : tRem.eval = frameExpr)
    (h : tL.eval = (tT.eval ∗ tRem.eval)) :
    lhs = (target ∗ frameExpr) := by
  rw [hL, h, ← hT, ← hF]

theorem sepTree_bupd_of_plain (P Out : SepProp) (h : P ⊢ Out) : P ⊢ |==> Out :=
  Entails.trans h (bupd_intro Out)

theorem sepTree_step_drop_true_plain (t : SepTree) (Q : SepProp) (heqQ : ⌜True⌝ = Q) :
    t.eval ⊢ ((SepTree.leaf Q).eval ∗ t.eval) := by
  dsimp only [SepTree.eval]
  rw [← heqQ]
  exact pure_sepConj_intro_left trivial Entails.rfl

theorem sepTree_step_pure_plain (t : SepTree) (Q : SepProp) (ψ : Prop)
    (heqQ : ⌜ψ⌝ = Q) (hψ : ψ) :
    t.eval ⊢ ((SepTree.leaf Q).eval ∗ t.eval) := by
  dsimp only [SepTree.eval]
  rw [← heqQ]
  exact pure_sepConj_intro_left hψ Entails.rfl

theorem sepTree_step_match_plain (P Q : SepProp) (inT outT : SepTree)
    (hpull : inT.eval = (P ∗ outT.eval))
    (heq : P = Q) :
    inT.eval ⊢ ((SepTree.leaf Q).eval ∗ outT.eval) :=
  Entails.of_eq (sepTree_step_eq P Q inT outT hpull heq)

theorem sepTree_step_stack_plain (spL spR : BitVec 64) (cap need : Nat)
    (P Q : SepProp) (inT outT : SepTree)
    (hpull : inT.eval = (P ∗ outT.eval))
    (heqP : P = StackBelow spL cap)
    (heqQ : StackBelow spR need = Q)
    (hsp : spL = spR)
    (hle : need ≤ cap) :
    inT.eval ⊢ ((SepTree.leaf Q).eval ∗ outT.eval) := by
  dsimp only [SepTree.eval]
  rw [hpull, heqP, hsp, ← heqQ]
  exact sepConj_mono_left outT.eval (stackBelow_shrink hle)

theorem sepTree_step_carve_0_plain (P Q : SepProp) (inT outT : SepTree)
    (hpull : inT.eval = (P ∗ outT.eval))
    (hcarve : P ⊢ Q) :
    inT.eval ⊢ ((SepTree.leaf Q).eval ∗ outT.eval) := by
  dsimp only [SepTree.eval]
  rw [hpull]
  exact sepConj_mono_left outT.eval hcarve

theorem sepTree_step_carve_1_plain (P Q R1 : SepProp) (inT linT outT : SepTree)
    (hpull : inT.eval = (P ∗ linT.eval))
    (hins : (R1 ∗ linT.eval) = outT.eval)
    (hcarve : P ⊢ (Q ∗ R1)) :
    inT.eval ⊢ ((SepTree.leaf Q).eval ∗ outT.eval) := by
  dsimp only [SepTree.eval]
  rw [hpull, ← hins, ← sepConj_assoc]
  exact sepConj_mono_left linT.eval hcarve

theorem sepTree_step_carve_2_plain (P Q R1 R2 : SepProp) (inT linT outT : SepTree)
    (hpull : inT.eval = (P ∗ linT.eval))
    (hins : ((R1 ∗ R2) ∗ linT.eval) = outT.eval)
    (hcarve : P ⊢ (Q ∗ (R1 ∗ R2))) :
    inT.eval ⊢ ((SepTree.leaf Q).eval ∗ outT.eval) := by
  dsimp only [SepTree.eval]
  rw [hpull, ← hins, ← sepConj_assoc]
  exact sepConj_mono_left linT.eval hcarve

theorem sepTree_comp_plain (t0 t1 t2 qL qR : SepTree)
    (hL : t0.eval ⊢ (qL.eval ∗ t1.eval))
    (hR : t1.eval ⊢ (qR.eval ∗ t2.eval)) :
    t0.eval ⊢ ((SepTree.node qL qR).eval ∗ t2.eval) := by
  dsimp only [SepTree.eval]
  refine Entails.trans hL ?_
  rw [sepConj_assoc]
  exact sepConj_mono_right qL.eval hR

theorem sepTree_step_persist_bupd (addrL addrR : BitVec 64) (dq : Dfrac)
    (bsL bsR : List (BitVec 8)) (P Q : SepProp) (inT outT : SepTree)
    (hpull : inT.eval = (P ∗ outT.eval))
    (heqP : P = ptsTo addrL dq bsL)
    (heqQ : ptsTo addrR .discarded bsR = Q)
    (haddr : addrL = addrR)
    (hbs : bsL = bsR) :
    inT.eval ⊢ |==> ((SepTree.leaf Q).eval ∗ outT.eval) := by
  dsimp only [SepTree.eval]
  rw [hpull, heqP, haddr, hbs, ← heqQ]
  exact Entails.trans (sepConj_mono_left outT.eval (ptsTo_persist addrR dq bsR))
    (bupd_frame_r _ outT.eval)

theorem sepTree_step_uninit_bupd (addrL addrR : BitVec 64)
    (bs : List (BitVec 8)) (len : Nat) (P Q : SepProp) (inT outT : SepTree)
    (hpull : inT.eval = (P ∗ outT.eval))
    (heqP : P = ptsTo addrL .full bs)
    (heqQ : ptsToUninit addrR len = Q)
    (haddr : addrL = addrR)
    (hlen : bs.length = len) :
    inT.eval ⊢ |==> ((SepTree.leaf Q).eval ∗ outT.eval) := by
  dsimp only [SepTree.eval]
  rw [hpull, heqP, haddr, ← heqQ, ← hlen]
  exact Entails.trans (sepConj_mono_left outT.eval (ptsTo_uninit_of_full addrR bs))
    (bupd_frame_r _ outT.eval)

theorem sepTree_step_carve_0_bupd (P Q : SepProp) (inT outT : SepTree)
    (hpull : inT.eval = (P ∗ outT.eval))
    (hcarve : P ⊢ |==> Q) :
    inT.eval ⊢ |==> ((SepTree.leaf Q).eval ∗ outT.eval) := by
  dsimp only [SepTree.eval]
  rw [hpull]
  exact Entails.trans (sepConj_mono_left outT.eval hcarve) (bupd_frame_r Q outT.eval)

theorem sepTree_step_carve_1_bupd (P Q R1 : SepProp) (inT linT outT : SepTree)
    (hpull : inT.eval = (P ∗ linT.eval))
    (hins : (R1 ∗ linT.eval) = outT.eval)
    (hcarve : P ⊢ |==> (Q ∗ R1)) :
    inT.eval ⊢ |==> ((SepTree.leaf Q).eval ∗ outT.eval) := by
  dsimp only [SepTree.eval]
  rw [hpull, ← hins]
  refine Entails.trans (sepConj_mono_left linT.eval hcarve) ?_
  refine Entails.trans (bupd_frame_r (Q ∗ R1) linT.eval) ?_
  exact bupd_mono (Entails.of_eq (sepConj_assoc Q R1 linT.eval))

theorem sepTree_step_carve_2_bupd (P Q R1 R2 : SepProp) (inT linT outT : SepTree)
    (hpull : inT.eval = (P ∗ linT.eval))
    (hins : ((R1 ∗ R2) ∗ linT.eval) = outT.eval)
    (hcarve : P ⊢ |==> (Q ∗ (R1 ∗ R2))) :
    inT.eval ⊢ |==> ((SepTree.leaf Q).eval ∗ outT.eval) := by
  dsimp only [SepTree.eval]
  rw [hpull, ← hins]
  refine Entails.trans (sepConj_mono_left linT.eval hcarve) ?_
  refine Entails.trans (bupd_frame_r (Q ∗ (R1 ∗ R2)) linT.eval) ?_
  exact bupd_mono (Entails.of_eq (sepConj_assoc Q (R1 ∗ R2) linT.eval))

theorem sepTree_comp_bupd (t0 t1 t2 qL qR : SepTree)
    (hL : t0.eval ⊢ |==> (qL.eval ∗ t1.eval))
    (hR : t1.eval ⊢ |==> (qR.eval ∗ t2.eval)) :
    t0.eval ⊢ |==> ((SepTree.node qL qR).eval ∗ t2.eval) := by
  dsimp only [SepTree.eval]
  refine Entails.trans hL (bupd_bind ?_)
  refine Entails.trans (sepConj_mono_right qL.eval hR) ?_
  refine Entails.trans (bupd_frame_l qL.eval (qR.eval ∗ t2.eval)) ?_
  exact bupd_mono (Entails.of_eq (sepConj_assoc qL.eval qR.eval t2.eval).symm)

theorem sepTree_finish_00_plain (t0 : SepTree) (rhs : SepProp)
    (hR : rhs = emp) :
    t0.eval ⊢ rhs := by
  rw [hR]
  exact affine_elim t0.eval

theorem sepTree_finish_k0_plain (t0 qAct tRem : SepTree) (rhs : SepProp)
    (hR : rhs = qAct.eval)
    (hAct : t0.eval ⊢ (qAct.eval ∗ tRem.eval)) :
    t0.eval ⊢ rhs := by
  rw [hR]
  exact Entails.trans hAct (sepConj_elim_left qAct.eval tRem.eval)

theorem sepTree_finish_k0_bupd (t0 qAct tRem : SepTree) (rhs : SepProp)
    (hR : rhs = qAct.eval)
    (hAct : t0.eval ⊢ |==> (qAct.eval ∗ tRem.eval)) :
    t0.eval ⊢ |==> rhs := by
  rw [hR]
  exact Entails.trans hAct (bupd_mono (sepConj_elim_left qAct.eval tRem.eval))

theorem sepTree_finish_0u_plain (t0 qUnm : SepTree) (lhsRem rhsRem rhs : SepProp)
    (hR : rhs = qUnm.eval)
    (hUnL : t0.eval = lhsRem)
    (hUnR : qUnm.eval = rhsRem)
    (hRes : lhsRem ⊢ rhsRem) :
    t0.eval ⊢ rhs := by
  rw [hR, hUnL, hUnR]
  exact hRes

theorem sepTree_finish_0u_bupd (t0 qUnm : SepTree) (lhsRem rhsRem rhs : SepProp)
    (hR : rhs = qUnm.eval)
    (hUnL : t0.eval = lhsRem)
    (hUnR : qUnm.eval = rhsRem)
    (hRes : lhsRem ⊢ |==> rhsRem) :
    t0.eval ⊢ |==> rhs := by
  rw [hR, hUnL, hUnR]
  exact hRes

theorem sepTree_finish_ku_plain (t0 qAct tRem qUnm : SepTree) (lhsRem rhsRem rhs : SepProp)
    (hR : rhs = (SepTree.node qAct qUnm).eval)
    (hAct : t0.eval ⊢ (qAct.eval ∗ tRem.eval))
    (hUnL : tRem.eval = lhsRem)
    (hUnR : qUnm.eval = rhsRem)
    (hRes : lhsRem ⊢ rhsRem) :
    t0.eval ⊢ rhs := by
  dsimp only [SepTree.eval] at hR
  rw [hR]
  refine Entails.trans hAct (sepConj_mono_right qAct.eval ?_)
  rw [hUnL, hUnR]
  exact hRes

theorem sepTree_finish_ku_bupd (t0 qAct tRem qUnm : SepTree) (lhsRem rhsRem rhs : SepProp)
    (hR : rhs = (SepTree.node qAct qUnm).eval)
    (hAct : t0.eval ⊢ |==> (qAct.eval ∗ tRem.eval))
    (hUnL : tRem.eval = lhsRem)
    (hUnR : qUnm.eval = rhsRem)
    (hRes : lhsRem ⊢ |==> rhsRem) :
    t0.eval ⊢ |==> rhs := by
  dsimp only [SepTree.eval] at hR
  rw [hR]
  refine Entails.trans hAct (bupd_bind ?_)
  refine Entails.trans (sepConj_mono_right qAct.eval ?_) (bupd_frame_l qAct.eval qUnm.eval)
  rw [hUnL, hUnR]
  exact hRes

/-! ### Static Byte-List Length & `Nat.ble` Fast Proof Combinators -/

theorem byteLen_nil : ([] : List (BitVec 8)).length = 0 := rfl

theorem byteLen_cons (b : BitVec 8) (bs : List (BitVec 8)) (n : Nat) (s : Nat)
    (h : bs.length = n) (hs : n + 1 = s) :
    (b :: bs).length = s := by
  rw [List.length_cons, h, hs]

theorem byteLen_replicate (n : Nat) (b : BitVec 8) :
    (List.replicate n b).length = n :=
  List.length_replicate

theorem byteLen_append (a b : List (BitVec 8)) (m n s : Nat)
    (ha : a.length = m) (hb : b.length = n) (hs : m + n = s) :
    (a ++ b).length = s := by
  rw [List.length_append, ha, hb, hs]

theorem byteLen_take (k : Nat) (bs : List (BitVec 8)) (m r : Nat)
    (hb : bs.length = m) (hr : Nat.min k m = r) :
    (bs.take k).length = r := by
  rw [List.length_take, hb]
  exact hr

theorem byteLen_drop (k : Nat) (bs : List (BitVec 8)) (m r : Nat)
    (hb : bs.length = m) (hr : m - k = r) :
    (bs.drop k).length = r := by
  rw [List.length_drop, hb, hr]

theorem byteLen_leBytes16 (v : BitVec 16) : (Arm64.leBytes16 v).length = 2 := rfl
theorem byteLen_leBytes32 (v : BitVec 32) : (Arm64.leBytes32 v).length = 4 := rfl
theorem byteLen_leBytes64 (v : BitVec 64) : (Arm64.leBytes64 v).length = 8 := rfl
theorem byteLen_leBytes128 (v : BitVec 128) : (Arm64.leBytes128 v).length = 16 := rfl

theorem nat_le_of_ble_eq_true (a b : Nat) (h : Nat.ble a b = true) : a ≤ b :=
  Nat.le_of_ble_eq_true h

theorem nat_le_of_rhs_eq (a b c : Nat) (hEq : b = c) (hle : a ≤ c) : a ≤ b :=
  hEq ▸ hle

theorem nat_eq_of_lhs_eq (a b c : Nat) (hEq : a = b) (hbc : b = c) : a = c :=
  hEq.trans hbc

theorem byteReplicate_take_eq (n m mR : Nat) (x y : BitVec 8)
    (hm : m = mR) (hx : x = y) (hble : Nat.ble mR n = true) :
    List.take m (List.replicate n x) = List.replicate mR y := by
  subst hm; subst hx
  have hle : m ≤ n := Nat.le_of_ble_eq_true hble
  rw [List.take_replicate, Nat.min_eq_left hle]

theorem byteReplicate_drop_eq (n k mR : Nat) (x y : BitVec 8)
    (hm : n - k = mR) (hx : x = y) :
    List.drop k (List.replicate n x) = List.replicate mR y := by
  subst hm; subst hx
  exact List.drop_replicate

theorem byteReplicate_drop_take_eq (n k m mR : Nat) (x y : BitVec 8)
    (hm : m = mR) (hx : x = y) (hble : Nat.ble (k + mR) n = true) :
    List.take m (List.drop k (List.replicate n x)) = List.replicate mR y := by
  subst hm; subst hx
  have hle : k + m ≤ n := Nat.le_of_ble_eq_true hble
  have hmLe : m ≤ n - k := by omega
  rw [List.drop_replicate, List.take_replicate, Nat.min_eq_left hmLe]

end Carbon

end

/-! ## 2. `MetaM` Balanced Tree Operations, Ground Fast-Reject, & `AtomIndex` -/

public meta section

namespace Carbon.SepTacImpl

open Lean Meta

/-! ### `MetaSepTree` Representation & `O(log n)` Path Operations -/

/-- Meta-level mirror of `Carbon.SepTree` caching the reflected tree `Expr` and MVar presence. -/
inductive MetaSepTree where
  | empty : MetaSepTree
  | leaf (atom : Expr) (treeExpr : Expr) (hasMVar : Bool) : MetaSepTree
  | node (l r : MetaSepTree) (treeExpr : Expr) (hasMVar : Bool) : MetaSepTree
  deriving Inhabited

def sepTreeEmptyExpr : Expr := mkConst ``SepTree.empty

def mkSepTreeLeaf (p : Expr) : MetaSepTree :=
  .leaf p (mkApp (mkConst ``SepTree.leaf) p) p.hasExprMVar

def mkSepTreeNode (l r : MetaSepTree) : MetaSepTree :=
  let hasM :=
    (match l with | .empty => false | .leaf _ _ m => m | .node _ _ _ m => m) ||
    (match r with | .empty => false | .leaf _ _ m => m | .node _ _ _ m => m)
  let exprL := match l with | .empty => sepTreeEmptyExpr | .leaf _ e _ => e | .node _ _ e _ => e
  let exprR := match r with | .empty => sepTreeEmptyExpr | .leaf _ e _ => e | .node _ _ e _ => e
  .node l r (mkApp2 (mkConst ``SepTree.node) exprL exprR) hasM

@[inline] def MetaSepTree.expr : MetaSepTree → Expr
  | .empty => sepTreeEmptyExpr
  | .leaf _ e _ => e
  | .node _ _ e _ => e

@[inline] def MetaSepTree.evalExpr (t : MetaSepTree) : Expr :=
  mkApp (mkConst ``SepTree.eval) t.expr

@[inline] def MetaSepTree.hasMVar : MetaSepTree → Bool
  | .empty => false
  | .leaf _ _ m => m
  | .node _ _ _ m => m

@[inline] def instIfMVar (e : Expr) : MetaM Expr :=
  if e.hasExprMVar then instantiateMVars e else Pure.pure e

/-- Instantiate MVars inside `MetaSepTree` in `O(1)` when `!t.hasMVar`, or `O(log n)` per MVar leaf. -/
partial def instantiateMetaSepTree (t : MetaSepTree) : MetaM MetaSepTree := do
  if !t.hasMVar then
    return t
  match t with
  | .empty => return .empty
  | .leaf p _ _ =>
    let p' ← instIfMVar p
    return mkSepTreeLeaf p'
  | .node l r _ _ =>
    let l' ← instantiateMetaSepTree l
    let r' ← instantiateMetaSepTree r
    return mkSepTreeNode l' r'

private def mkSepListNil : Expr :=
  mkApp (mkConst ``List.nil [Level.zero]) (mkConst ``SepProp)

private def mkSepListCons (hd tl : Expr) : Expr :=
  mkApp3 (mkConst ``List.cons [Level.zero]) (mkConst ``SepProp) hd tl

private partial def buildBalancedRangeAux
    (atoms : Array Expr) (lo hi : Nat) (curPath : Array Bool)
    (tailList : Expr) (pathsRef : Array (Array Bool)) :
    MetaSepTree × Expr × Expr × Array (Array Bool) :=
  let len := hi - lo
  if len == 0 then
    (.empty, tailList, mkApp (mkConst ``sepTree_bal_empty) tailList, pathsRef)
  else if len == 1 then
    let p := atoms[lo]!
    let t := mkSepTreeLeaf p
    let inList := mkSepListCons p tailList
    let prf := mkApp2 (mkConst ``sepTree_bal_leaf) p tailList
    let pathsOut := pathsRef.set! lo curPath
    (t, inList, prf, pathsOut)
  else
    let mid := lo + len / 2
    let (rTree, midList, hr, paths1) :=
      buildBalancedRangeAux atoms mid hi (curPath.push true) tailList pathsRef
    let (lTree, inList, hl, paths2) :=
      buildBalancedRangeAux atoms lo mid (curPath.push false) midList paths1
    let node := mkSepTreeNode lTree rTree
    let prf := mkApp7 (mkConst ``sepTree_bal_join)
      inList midList tailList lTree.expr rTree.expr hl hr
    (node, inList, prf, paths2)

/-- Build a balanced `MetaSepTree` for `atoms[0..n)` together with per-slot paths, shared
    `listExpr`, and proof `sepBig listExpr = tree.eval` in `O(n)` nodes and `O(log n)` depth. -/
def buildBalancedSepTree (atoms : Array Expr) :
    MetaSepTree × Array (Array Bool) × Expr × Expr :=
  let initPaths := Array.replicate atoms.size #[]
  let nilL := mkSepListNil
  let (t, inList, hBal, paths) := buildBalancedRangeAux atoms 0 atoms.size #[] nilL initPaths
  (t, paths, inList, mkApp3 (mkConst ``sepTree_bal_list) inList t.expr hBal)

/-- Normalize `e : SepProp` to a right-associated chain `A_0 ∗ (A_1 ∗ ... ∗ A_{n-1})`,
    returning `(atoms, suffixes, rightExpr, hEq? : Option (e = rightExpr))` with zero `List`
    allocations and `hEq? = none` whenever `e` is already right-associated without `emp`. -/
private partial def normToRightSepAux (e : Expr) :
    Array Expr × Array Expr × Expr × Option Expr :=
  let ec := e.cleanupAnnotations
  let empC := mkConst ``emp
  let sepTy := mkConst ``SepProp
  if ec.isConstOf ``emp then
    (#[], #[empC], empC, none)
  else if ec.isAppOfArity ``sepConj 2 then
    let lhs := ec.getArg! 0
    let rhs := ec.getArg! 1
    if lhs.cleanupAnnotations.isConstOf ``emp then
      let (atoms, sufs, rOut, hR?) := normToRightSepAux rhs
      let hR := hR?.getD (mkApp2 (mkConst ``Eq.refl [Level.one]) sepTy rOut)
      (atoms, sufs, rOut, some (mkApp3 (mkConst ``sepRight_emp_l) rhs rOut hR))
    else if rhs.cleanupAnnotations.isConstOf ``emp then
      let (atoms, sufs, lOut, hL?) := normToRightSepAux lhs
      let hL := hL?.getD (mkApp2 (mkConst ``Eq.refl [Level.one]) sepTy lOut)
      (atoms, sufs, lOut, some (mkApp3 (mkConst ``sepRight_emp_r) lhs lOut hL))
    else if lhs.cleanupAnnotations.isAppOfArity ``sepConj 2 then
      let a := lhs.cleanupAnnotations.getArg! 0
      let b := lhs.cleanupAnnotations.getArg! 1
      let reAssoc := mkApp2 (mkConst ``sepConj) a (mkApp2 (mkConst ``sepConj) b rhs)
      let (atoms, sufs, out, hAssoc?) := normToRightSepAux reAssoc
      let hAssoc := hAssoc?.getD (mkApp2 (mkConst ``Eq.refl [Level.one]) sepTy out)
      (atoms, sufs, out, some (mkApp5 (mkConst ``sepRight_assoc) a b rhs out hAssoc))
    else
      let (rAtoms, rSufs, rOut, hR?) := normToRightSepAux rhs
      if rAtoms.isEmpty then
        let hR := hR?.getD (mkApp2 (mkConst ``Eq.refl [Level.one]) sepTy empC)
        let lhsEmp := mkApp2 (mkConst ``sepConj) lhs empC
        let hCons := mkApp4 (mkConst ``sepRight_cons) lhs rhs empC hR
        let hLast := mkApp3 (mkConst ``sepRight_emp_r) lhs lhs
          (mkApp2 (mkConst ``Eq.refl [Level.one]) sepTy lhs)
        let hTot := mkApp6 (mkConst ``Eq.trans [Level.one]) sepTy e lhsEmp lhs hCons hLast
        (#[lhs], #[lhs, empC], lhs, some hTot)
      else match hR? with
        | none =>
          (#[lhs] ++ rAtoms, #[e] ++ rSufs, e, none)
        | some hR =>
          let newOut := mkApp2 (mkConst ``sepConj) lhs rOut
          let hCons := mkApp4 (mkConst ``sepRight_cons) lhs rhs rOut hR
          (#[lhs] ++ rAtoms, #[newOut] ++ rSufs, newOut, some hCons)
  else
    (#[e], #[e, empC], e, none)

private partial def buildBalancedAccRangeAux
    (atoms : Array Expr) (sufs : Array Expr) (lo hi : Nat)
    (curPath : Array Bool) (pathsRef : Array (Array Bool)) :
    MetaSepTree × Expr × Array (Array Bool) :=
  let len := hi - lo
  let n := atoms.size
  if len == 0 then
    let acc := sufs[lo]!
    (.empty, mkApp (mkConst ``sepTree_bal_acc_empty) acc, pathsRef)
  else if len == 1 then
    let p := atoms[lo]!
    let t := mkSepTreeLeaf p
    let pathsOut := pathsRef.set! lo curPath
    if lo + 1 == n then
      (t, mkApp (mkConst ``sepTree_bal_acc_last) p, pathsOut)
    else
      let acc := sufs[lo + 1]!
      (t, mkApp2 (mkConst ``sepTree_bal_acc_leaf) p acc, pathsOut)
  else
    let mid := lo + len / 2
    let (rTree, hr, paths1) :=
      buildBalancedAccRangeAux atoms sufs mid hi (curPath.push true) pathsRef
    let (lTree, hl, paths2) :=
      buildBalancedAccRangeAux atoms sufs lo mid (curPath.push false) paths1
    let node := mkSepTreeNode lTree rTree
    let prf := mkApp7 (mkConst ``sepTree_bal_acc_join)
      sufs[lo]! sufs[mid]! sufs[hi]! lTree.expr rTree.expr hl hr
    (node, prf, paths2)

/-- Build a balanced `MetaSepTree` directly from `e : SepProp` without `List SepProp` or `sepBig`,
    returning `(tree, atoms, paths, hEq : e = tree.eval)` and reusing `e`'s right-associated
    subterms directly. -/
def buildDirectSepTree (e : Expr) :
    MetaSepTree × Array Expr × Array (Array Bool) × Expr :=
  let (atoms, sufs, rightExpr, hRight?) := normToRightSepAux e
  let sepTy := mkConst ``SepProp
  if atoms.isEmpty then
    let hEmp := hRight?.getD (mkApp2 (mkConst ``Eq.refl [Level.one]) sepTy (mkConst ``emp))
    (.empty, #[], #[], hEmp)
  else
    let initPaths := Array.replicate atoms.size #[]
    let (t, hBalAcc, paths) := buildBalancedAccRangeAux atoms sufs 0 atoms.size #[] initPaths
    let hBalTop := mkApp3 (mkConst ``sepTree_bal_acc_top) rightExpr t.expr hBalAcc
    let hFull := match hRight? with
      | none => hBalTop
      | some hR => mkApp6 (mkConst ``Eq.trans [Level.one]) sepTy e rightExpr t.evalExpr hR hBalTop
    (t, atoms, paths, hFull)

private partial def pullMetaSepTreeAux (t : MetaSepTree) (path : Array Bool) (depth : Nat) :
    Expr × MetaSepTree × Expr :=
  if depth >= path.size then
    match t with
    | .leaf p _ _ =>
      (p, .empty, mkApp (mkConst ``sepTree_pull_leaf) p)
    | _ =>
      let empConst := mkConst ``emp
      (empConst, .empty, mkApp (mkConst ``sepTree_pull_leaf) empConst)
  else
    match t with
    | .node l r _ _ =>
      if !path[depth]! then
        let (p, l', hl) := pullMetaSepTreeAux l path (depth + 1)
        let nextT := mkSepTreeNode l' r
        let prf := mkApp5 (mkConst ``sepTree_pull_left) p l.expr l'.expr r.expr hl
        (p, nextT, prf)
      else
        let (p, r', hr) := pullMetaSepTreeAux r path (depth + 1)
        let nextT := mkSepTreeNode l r'
        let prf := mkApp5 (mkConst ``sepTree_pull_right) p l.expr r.expr r'.expr hr
        (p, nextT, prf)
    | _ =>
      let empConst := mkConst ``emp
      (empConst, .empty, mkApp (mkConst ``sepTree_pull_leaf) empConst)

/-- Pull the leaf at `path` out of `t` (replacing it with `.empty`) in `O(log n)` steps,
    returning `(atom, holeTree, hpull : t.eval = atom ∗ holeTree.eval)`. -/
def pullMetaSepTreeAt (t : MetaSepTree) (path : Array Bool) :
    Expr × MetaSepTree × Expr :=
  pullMetaSepTreeAux t path 0

private partial def putMetaSepTreeAux
    (t : MetaSepTree) (path : Array Bool) (depth : Nat)
    (remProp : Expr) (remTree : MetaSepTree) (hBase : Expr) :
    MetaSepTree × Expr :=
  if depth >= path.size then
    (remTree, hBase)
  else
    match t with
    | .node l r _ _ =>
      if !path[depth]! then
        let (l', hl) := putMetaSepTreeAux l path (depth + 1) remProp remTree hBase
        let nextT := mkSepTreeNode l' r
        let prf := mkApp5 (mkConst ``sepTree_ins_left) remProp l.expr l'.expr r.expr hl
        (nextT, prf)
      else
        let (r', hr) := putMetaSepTreeAux r path (depth + 1) remProp remTree hBase
        let nextT := mkSepTreeNode l r'
        let prf := mkApp5 (mkConst ``sepTree_ins_right) remProp l.expr r.expr r'.expr hr
        (nextT, prf)
    | _ => (remTree, hBase)

/-- Place 1 carved leftover `r1` at the `.empty` slot `path` of `holeTree`, returning
    `(nextTree, hins : (r1 ∗ holeTree.eval) = nextTree.eval)`. -/
def putSingleLeftoverAt (holeTree : MetaSepTree) (path : Array Bool) (r1 : Expr) :
    MetaSepTree × Expr :=
  let remTree := mkSepTreeLeaf r1
  let hBase := mkApp (mkConst ``sepTree_ins_empty) r1
  putMetaSepTreeAux holeTree path 0 r1 remTree hBase

/-- Place 2 carved leftovers `(r1, r2)` at the `.empty` slot `path` of `holeTree`, returning
    `(nextTree, hins : ((r1 ∗ r2) ∗ holeTree.eval) = nextTree.eval)`. -/
def putPairLeftoverAt (holeTree : MetaSepTree) (path : Array Bool) (r1 r2 : Expr) :
    MetaSepTree × Expr :=
  let remTree := mkSepTreeNode (mkSepTreeLeaf r1) (mkSepTreeLeaf r2)
  let remProp := mkApp2 (mkConst ``sepConj) r1 r2
  let hBase := mkApp2 (mkConst ``sepTree_ins_pair) r1 r2
  putMetaSepTreeAux holeTree path 0 remProp remTree hBase

/-- Prove `t.eval = emp` when every leaf in `t` has been consumed (`.empty`). -/
partial def proveAllEmptySepTree (t : MetaSepTree) : Expr :=
  match t with
  | .empty => mkConst ``sepTree_all_empty_empty
  | .node l r _ _ =>
    mkApp4 (mkConst ``sepTree_all_empty_node)
      l.expr r.expr (proveAllEmptySepTree l) (proveAllEmptySepTree r)
  | .leaf p _ _ =>
    mkApp (mkConst ``Eq.refl [Level.one]) p

private partial def hasAnyLiveLeaf : MetaSepTree → Bool
  | .empty => false
  | .leaf _ _ _ => true
  | .node l r _ _ => hasAnyLiveLeaf l || hasAnyLiveLeaf r

private partial def unflattenCatAux (t : MetaSepTree) (acc : Expr) (accIsEmp : Bool) :
    Expr × Bool × Expr :=
  match t with
  | .empty =>
    (acc, accIsEmp, mkApp (mkConst ``sepTree_empty_cat) acc)
  | .leaf p _ _ =>
    if accIsEmp then
      (p, false, mkApp (mkConst ``sepTree_leaf_last) p)
    else
      (mkApp2 (mkConst ``sepConj) p acc, false, mkApp2 (mkConst ``sepTree_leaf_cat) p acc)
  | .node l r _ _ =>
    let (mid, midIsEmp, hr) := unflattenCatAux r acc accIsEmp
    let (out, outIsEmp, hl) := unflattenCatAux l mid midIsEmp
    let prf := mkApp7 (mkConst ``sepTree_node_cat) l.expr r.expr acc mid out hr hl
    (out, outIsEmp, prf)

/-- Unflatten a (possibly sparse) `MetaSepTree` into a clean right-associated `SepProp`
    conjunction `R` (`emp` when empty) with proof `t.eval = R` in `O(n)` nodes and `O(log n)` depth. -/
def unflattenMetaSepTree (t : MetaSepTree) : Expr × Expr :=
  if !hasAnyLiveLeaf t then
    (mkConst ``emp, proveAllEmptySepTree t)
  else
    let empC := mkConst ``emp
    let (out, _, hCat) := unflattenCatAux t empC true
    (out, mkApp3 (mkConst ``sepTree_unflatten_top) t.expr out hCat)

/-- Build a pure balanced `MetaSepTree` over `subAtoms[lo..hi)` without `List` proof overhead. -/
partial def buildPureMetaSepTree (subAtoms : Array Expr) (lo hi : Nat) : MetaSepTree :=
  let len := hi - lo
  if len == 0 then .empty
  else if len == 1 then mkSepTreeLeaf subAtoms[lo]!
  else
    let mid := lo + len / 2
    let l := buildPureMetaSepTree subAtoms lo mid
    let r := buildPureMetaSepTree subAtoms mid hi
    mkSepTreeNode l r

/-! ### `O(1)` Ground Value Evaluators, Byte-List Length Bounds, & Fast Disjointness -/

def asRawOrOfNatLit? (e : Expr) : Option Nat :=
  let c := e.cleanupAnnotations
  match c.nat? with
  | some n => some n
  | none => c.rawNatLit?

partial def evalGroundNat? (e : Expr) (fuel : Nat := 6) : Option Nat :=
  let c := e.cleanupAnnotations
  if let some n := asRawOrOfNatLit? c then
    some n
  else if fuel == 0 || c.hasFVar || c.hasExprMVar || c.hasLooseBVars then
    none
  else if c.isAppOfArity ``OfNat.ofNat 3 then
    asRawOrOfNatLit? (c.getArg! 1)
  else if c.isAppOfArity ``Nat.succ 1 then
    (evalGroundNat? (c.getArg! 0) (fuel - 1)).map (· + 1)
  else if c.isAppOfArity ``HAdd.hAdd 6 && (c.getArg! 0).cleanupAnnotations.isConstOf ``Nat then
    match evalGroundNat? (c.getArg! 4) (fuel - 1), evalGroundNat? (c.getArg! 5) (fuel - 1) with
    | some a, some b => some (a + b)
    | _, _ => none
  else if c.isAppOfArity ``Add.add 4 && (c.getArg! 0).cleanupAnnotations.isConstOf ``Nat then
    match evalGroundNat? (c.getArg! 2) (fuel - 1), evalGroundNat? (c.getArg! 3) (fuel - 1) with
    | some a, some b => some (a + b)
    | _, _ => none
  else if c.isAppOfArity ``Nat.add 2 then
    match evalGroundNat? (c.getArg! 0) (fuel - 1), evalGroundNat? (c.getArg! 1) (fuel - 1) with
    | some a, some b => some (a + b)
    | _, _ => none
  else if c.isAppOfArity ``HSub.hSub 6 && (c.getArg! 0).cleanupAnnotations.isConstOf ``Nat then
    match evalGroundNat? (c.getArg! 4) (fuel - 1), evalGroundNat? (c.getArg! 5) (fuel - 1) with
    | some a, some b => some (a - b)
    | _, _ => none
  else if c.isAppOfArity ``Sub.sub 4 && (c.getArg! 0).cleanupAnnotations.isConstOf ``Nat then
    match evalGroundNat? (c.getArg! 2) (fuel - 1), evalGroundNat? (c.getArg! 3) (fuel - 1) with
    | some a, some b => some (a - b)
    | _, _ => none
  else if c.isAppOfArity ``Nat.sub 2 then
    match evalGroundNat? (c.getArg! 0) (fuel - 1), evalGroundNat? (c.getArg! 1) (fuel - 1) with
    | some a, some b => some (a - b)
    | _, _ => none
  else if c.isAppOfArity ``HMul.hMul 6 && (c.getArg! 0).cleanupAnnotations.isConstOf ``Nat then
    match evalGroundNat? (c.getArg! 4) (fuel - 1), evalGroundNat? (c.getArg! 5) (fuel - 1) with
    | some a, some b => some (a * b)
    | _, _ => none
  else if c.isAppOfArity ``Mul.mul 4 && (c.getArg! 0).cleanupAnnotations.isConstOf ``Nat then
    match evalGroundNat? (c.getArg! 2) (fuel - 1), evalGroundNat? (c.getArg! 3) (fuel - 1) with
    | some a, some b => some (a * b)
    | _, _ => none
  else if c.isAppOfArity ``Nat.mul 2 then
    match evalGroundNat? (c.getArg! 0) (fuel - 1), evalGroundNat? (c.getArg! 1) (fuel - 1) with
    | some a, some b => some (a * b)
    | _, _ => none
  else if c.isAppOfArity ``HPow.hPow 6 &&
          (c.getArg! 0).cleanupAnnotations.isConstOf ``Nat &&
          (c.getArg! 1).cleanupAnnotations.isConstOf ``Nat then
    match evalGroundNat? (c.getArg! 4) (fuel - 1), evalGroundNat? (c.getArg! 5) (fuel - 1) with
    | some a, some b => if b ≤ 128 then some (a ^ b) else none
    | _, _ => none
  else
    none

private def asBitVecWidthType? (ty : Expr) : Option Nat :=
  let c := ty.cleanupAnnotations
  if c.isAppOfArity ``BitVec 1 then
    match evalGroundNat? (c.getArg! 0) 4 with
    | some w => if w ≤ 256 then some w else none
    | none => none
  else
    none

partial def evalGroundBitVec? (e : Expr) (fuel : Nat := 6) : Option (Nat × Nat) :=
  if fuel == 0 then none else
  let c := e.cleanupAnnotations
  if c.hasFVar || c.hasExprMVar || c.hasLooseBVars then
    none
  else if c.isAppOfArity ``BitVec.ofNat 2 then
    match evalGroundNat? (c.getArg! 0) 4, evalGroundNat? (c.getArg! 1) (fuel - 1) with
    | some w, some n => if w ≤ 256 then some (w, n % (2 ^ w)) else none
    | _, _ => none
  else if c.isAppOfArity ``OfNat.ofNat 3 then
    match asBitVecWidthType? (c.getArg! 0), asRawOrOfNatLit? (c.getArg! 1) with
    | some w, some n => some (w, n % (2 ^ w))
    | _, _ => none
  else if c.isAppOfArity ``HAdd.hAdd 6 then
    match asBitVecWidthType? (c.getArg! 0),
          evalGroundBitVec? (c.getArg! 4) (fuel - 1),
          evalGroundBitVec? (c.getArg! 5) (fuel - 1) with
    | some w, some (w1, v1), some (w2, v2) =>
      if w == w1 && w == w2 then some (w, (v1 + v2) % (2 ^ w)) else none
    | _, _, _ => none
  else if c.isAppOfArity ``Add.add 4 then
    match asBitVecWidthType? (c.getArg! 0),
          evalGroundBitVec? (c.getArg! 2) (fuel - 1),
          evalGroundBitVec? (c.getArg! 3) (fuel - 1) with
    | some w, some (w1, v1), some (w2, v2) =>
      if w == w1 && w == w2 then some (w, (v1 + v2) % (2 ^ w)) else none
    | _, _, _ => none
  else if c.isAppOfArity ``BitVec.add 3 then
    match evalGroundNat? (c.getArg! 0) 4,
          evalGroundBitVec? (c.getArg! 1) (fuel - 1),
          evalGroundBitVec? (c.getArg! 2) (fuel - 1) with
    | some w, some (w1, v1), some (w2, v2) =>
      if w ≤ 256 && w == w1 && w == w2 then some (w, (v1 + v2) % (2 ^ w)) else none
    | _, _, _ => none
  else if c.isAppOfArity ``HSub.hSub 6 then
    match asBitVecWidthType? (c.getArg! 0),
          evalGroundBitVec? (c.getArg! 4) (fuel - 1),
          evalGroundBitVec? (c.getArg! 5) (fuel - 1) with
    | some w, some (w1, v1), some (w2, v2) =>
      if w == w1 && w == w2 then some (w, (2 ^ w + v1 - v2) % (2 ^ w)) else none
    | _, _, _ => none
  else if c.isAppOfArity ``Sub.sub 4 then
    match asBitVecWidthType? (c.getArg! 0),
          evalGroundBitVec? (c.getArg! 2) (fuel - 1),
          evalGroundBitVec? (c.getArg! 3) (fuel - 1) with
    | some w, some (w1, v1), some (w2, v2) =>
      if w == w1 && w == w2 then some (w, (2 ^ w + v1 - v2) % (2 ^ w)) else none
    | _, _, _ => none
  else if c.isAppOfArity ``BitVec.sub 3 then
    match evalGroundNat? (c.getArg! 0) 4,
          evalGroundBitVec? (c.getArg! 1) (fuel - 1),
          evalGroundBitVec? (c.getArg! 2) (fuel - 1) with
    | some w, some (w1, v1), some (w2, v2) =>
      if w ≤ 256 && w == w1 && w == w2 then some (w, (2 ^ w + v1 - v2) % (2 ^ w)) else none
    | _, _, _ => none
  else if c.isAppOfArity ``Neg.neg 3 then
    match asBitVecWidthType? (c.getArg! 0), evalGroundBitVec? (c.getArg! 2) (fuel - 1) with
    | some w, some (w1, v1) =>
      if w == w1 then some (w, (2 ^ w - v1) % (2 ^ w)) else none
    | _, _ => none
  else
    none

private partial def retSortIsProp (e : Expr) : Bool :=
  match e.cleanupAnnotations with
  | .forallE _ _ b _ => retSortIsProp b
  | .sort .zero => true
  | _ => false

/-- Return `true` in `O(1)` when `a` and `b` are provably NOT definitionally equal because they
    evaluate to distinct ground `BitVec`/`Nat`/literal values or non-`Prop` constructor heads. -/
partial def fastDisjointGround (env : Environment) (a b : Expr) (fuel : Nat := 4) : Bool :=
  let ca := a.cleanupAnnotations
  let cb := b.cleanupAnnotations
  if ca == cb || ca.hasExprMVar || cb.hasExprMVar then
    false
  else
    match ca, cb with
    | .lit l1, .lit l2 => l1 != l2
    | _, _ =>
      if let (some (wa, va), some (wb, vb)) := (evalGroundBitVec? ca, evalGroundBitVec? cb) then
        wa == wb && va != vb
      else if let (some na, some nb) := (evalGroundNat? ca, evalGroundNat? cb) then
        na != nb
      else if fuel == 0 then
        false
      else
        let fnA := ca.getAppFn.cleanupAnnotations
        let fnB := cb.getAppFn.cleanupAnnotations
        match fnA, fnB with
        | .const nmA _, .const nmB _ =>
          match env.find? nmA, env.find? nmB with
          | some (.ctorInfo ciA), some (.ctorInfo ciB) =>
            if ciA.induct != ciB.induct then
              false
            else
              match env.find? ciA.induct with
              | some (.inductInfo ii) =>
                if retSortIsProp ii.type then
                  false
                else if nmA != nmB then
                  true
                else if ciA.induct == ``Subtype || ciA.induct == ``Carbon.Qp then
                  false
                else
                  let argsA := ca.getAppArgs
                  let argsB := cb.getAppArgs
                  if argsA.size != argsB.size then
                    false
                  else Id.run do
                    for idx in [ciA.numParams : argsA.size] do
                      if fastDisjointGround env argsA[idx]! argsB[idx]! (fuel - 1) then
                        return true
                    return false
              | _ => false
          | _, _ => false
        | _, _ => false

private def asBv64AddFast? (e : Expr) : Option (Expr × Expr) :=
  let c := e.cleanupAnnotations
  if c.isAppOfArity ``HAdd.hAdd 6 && asBitVecWidthType? (c.getArg! 0) == some 64 then
    some (c.getArg! 4, c.getArg! 5)
  else if c.isAppOfArity ``Add.add 4 && asBitVecWidthType? (c.getArg! 0) == some 64 then
    some (c.getArg! 2, c.getArg! 3)
  else if c.isAppOfArity ``BitVec.add 3 && evalGroundNat? (c.getArg! 0) 2 == some 64 then
    some (c.getArg! 1, c.getArg! 2)
  else
    none

private def asBv64SubFast? (e : Expr) : Option (Expr × Expr) :=
  let c := e.cleanupAnnotations
  if c.isAppOfArity ``HSub.hSub 6 && asBitVecWidthType? (c.getArg! 0) == some 64 then
    some (c.getArg! 4, c.getArg! 5)
  else if c.isAppOfArity ``Sub.sub 4 && asBitVecWidthType? (c.getArg! 0) == some 64 then
    some (c.getArg! 2, c.getArg! 3)
  else if c.isAppOfArity ``BitVec.sub 3 && evalGroundNat? (c.getArg! 0) 2 == some 64 then
    some (c.getArg! 1, c.getArg! 2)
  else
    none

/-- Pure `O(1)` syntactic decomposition of `e : BitVec 64` as `(root, constOff, hadConstStep)`. -/
partial def splitBv64BaseOff (e : Expr) (fuel : Nat := 8) : Expr × BitVec 64 × Bool :=
  let c := e.cleanupAnnotations
  if fuel == 0 then
    (c, 0#64, false)
  else if let some (lhs, rhs) := asBv64AddFast? c then
    if let some (64, vk) := evalGroundBitVec? rhs then
      let (root, k0, _) := splitBv64BaseOff lhs (fuel - 1)
      (root, k0 + BitVec.ofNat 64 vk, true)
    else if let some (64, vk) := evalGroundBitVec? lhs then
      let (root, k0, _) := splitBv64BaseOff rhs (fuel - 1)
      (root, BitVec.ofNat 64 vk + k0, true)
    else
      (c, 0#64, false)
  else if let some (lhs, rhs) := asBv64SubFast? c then
    if let some (64, vk) := evalGroundBitVec? rhs then
      let (root, k0, _) := splitBv64BaseOff lhs (fuel - 1)
      (root, k0 - BitVec.ofNat 64 vk, true)
    else
      (c, 0#64, false)
  else
    (c, 0#64, false)

/-- Estimate static byte-list length without unfolding `List.replicate` or scalar byte encoders. -/
partial def estByteListLen? (e : Expr) (fuel : Nat := 24) : Option Nat :=
  if fuel == 0 then none else
  let c := e.cleanupAnnotations
  if c.isAppOfArity ``List.nil 1 then
    some 0
  else if c.isAppOfArity ``List.cons 3 then
    (estByteListLen? (c.getArg! 2) (fuel - 1)).map (· + 1)
  else if c.isAppOfArity ``List.replicate 3 then
    evalGroundNat? (c.getArg! 1)
  else if c.isAppOfArity ``HAppend.hAppend 6 then
    match estByteListLen? (c.getArg! 4) (fuel - 1), estByteListLen? (c.getArg! 5) (fuel - 1) with
    | some a, some b => some (a + b)
    | _, _ => none
  else if c.isAppOfArity ``List.append 3 then
    match estByteListLen? (c.getArg! 1) (fuel - 1), estByteListLen? (c.getArg! 2) (fuel - 1) with
    | some a, some b => some (a + b)
    | _, _ => none
  else if c.isAppOfArity ``List.take 3 then
    match evalGroundNat? (c.getArg! 1), estByteListLen? (c.getArg! 2) (fuel - 1) with
    | some k, some m => some (Nat.min k m)
    | _, _ => none
  else if c.isAppOfArity ``List.drop 3 then
    match evalGroundNat? (c.getArg! 1), estByteListLen? (c.getArg! 2) (fuel - 1) with
    | some k, some m => some (m - k)
    | _, _ => none
  else if c.isAppOfArity ``Arm64.leBytes16 1 then some 2
  else if c.isAppOfArity ``Arm64.leBytes32 1 then some 4
  else if c.isAppOfArity ``Arm64.leBytes64 1 then some 8
  else if c.isAppOfArity ``Arm64.leBytes128 1 then some 16
  else none

private def isBv8Type (ty : Expr) : Bool :=
  asBitVecWidthType? ty == some 8

private def isListBv8Type (ty : Expr) : Bool :=
  let c := ty.cleanupAnnotations
  c.isAppOfArity ``List 1 && isBv8Type (c.getArg! 0)

/-- Construct a closed kernel proof of `bs.length = n` in `O(1)` without unfolding `List.replicate`. -/
partial def proveStaticByteListLen? (e : Expr) (fuel : Nat := 24) : Option (Nat × Expr) :=
  if fuel == 0 || e.hasExprMVar || e.hasLooseBVars then none else
  let c := e.cleanupAnnotations
  if c.isAppOfArity ``List.nil 1 && isBv8Type (c.getArg! 0) then
    some (0, mkConst ``byteLen_nil)
  else if c.isAppOfArity ``List.cons 3 && isBv8Type (c.getArg! 0) then
    match proveStaticByteListLen? (c.getArg! 2) (fuel - 1) with
    | some (n, hn) =>
      let s := n + 1
      let sLit := mkNatLit s
      let hs := mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) sLit
      some (s, mkApp6 (mkConst ``byteLen_cons) (c.getArg! 1) (c.getArg! 2) (mkNatLit n) sLit hn hs)
    | none => none
  else if c.isAppOfArity ``List.replicate 3 && isBv8Type (c.getArg! 0) then
    let nExpr := c.getArg! 1
    match evalGroundNat? nExpr with
    | some n =>
      if nExpr == mkNatLit n then
        some (n, mkApp2 (mkConst ``byteLen_replicate) nExpr (c.getArg! 2))
      else
        let nLit := mkNatLit n
        let hEq := mkApp2 (mkConst ``byteLen_replicate) nExpr (c.getArg! 2)
        let hLit := mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) nLit
        let bsLen := mkApp2 (mkConst ``List.length [Level.zero]) (mkApp (mkConst ``BitVec) (mkNatLit 8)) e
        some (n, mkApp5 (mkConst ``nat_eq_of_lhs_eq) bsLen nExpr nLit hEq hLit)
    | none => none
  else if c.isAppOfArity ``HAppend.hAppend 6 then
    if isListBv8Type (c.getArg! 0) && isListBv8Type (c.getArg! 1) && isListBv8Type (c.getArg! 2) then
      match proveStaticByteListLen? (c.getArg! 4) (fuel - 1),
            proveStaticByteListLen? (c.getArg! 5) (fuel - 1) with
      | some (m, hm), some (n, hn) =>
        let s := m + n
        let sLit := mkNatLit s
        let hs := mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) sLit
        some (s, mkApp8 (mkConst ``byteLen_append)
          (c.getArg! 4) (c.getArg! 5) (mkNatLit m) (mkNatLit n) sLit hm hn hs)
      | _, _ => none
    else none
  else if c.isAppOfArity ``List.take 3 && isBv8Type (c.getArg! 0) then
    let kExpr := c.getArg! 1
    match evalGroundNat? kExpr, proveStaticByteListLen? (c.getArg! 2) (fuel - 1) with
    | some k, some (m, hm) =>
      let r := Nat.min k m
      let rLit := mkNatLit r
      let hr := mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) rLit
      some (r, mkApp6 (mkConst ``byteLen_take) kExpr (c.getArg! 2) (mkNatLit m) rLit hm hr)
    | _, _ => none
  else if c.isAppOfArity ``List.drop 3 && isBv8Type (c.getArg! 0) then
    let kExpr := c.getArg! 1
    match evalGroundNat? kExpr, proveStaticByteListLen? (c.getArg! 2) (fuel - 1) with
    | some k, some (m, hm) =>
      let r := m - k
      let rLit := mkNatLit r
      let hr := mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) rLit
      some (r, mkApp6 (mkConst ``byteLen_drop) kExpr (c.getArg! 2) (mkNatLit m) rLit hm hr)
    | _, _ => none
  else if c.isAppOfArity ``Arm64.leBytes16 1 then
    some (2, mkApp (mkConst ``byteLen_leBytes16) (c.getArg! 0))
  else if c.isAppOfArity ``Arm64.leBytes32 1 then
    some (4, mkApp (mkConst ``byteLen_leBytes32) (c.getArg! 0))
  else if c.isAppOfArity ``Arm64.leBytes64 1 then
    some (8, mkApp (mkConst ``byteLen_leBytes64) (c.getArg! 0))
  else if c.isAppOfArity ``Arm64.leBytes128 1 then
    some (16, mkApp (mkConst ``byteLen_leBytes128) (c.getArg! 0))
  else
    none

/-- Prove `lhsNatExpr ≤ bsExpr.length` in `O(1)` when `lhsNatExpr` is ground and `bsExpr` has
    static length `m` with `lhs ≤ m`. -/
def proveStaticNatLeByteLen? (lhsNatExpr bsExpr : Expr) : Option Expr :=
  match evalGroundNat? lhsNatExpr, proveStaticByteListLen? bsExpr with
  | some k, some (m, hm) =>
    if k ≤ m then
      let mLit := mkNatLit m
      let hBleEq := mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Bool) (mkConst ``Bool.true)
      let hle := mkApp3 (mkConst ``nat_le_of_ble_eq_true) lhsNatExpr mLit hBleEq
      let bsLen := mkApp2 (mkConst ``List.length [Level.zero])
        (mkApp (mkConst ``BitVec) (mkNatLit 8)) bsExpr
      some (mkApp5 (mkConst ``nat_le_of_rhs_eq) lhsNatExpr bsLen mLit hm hle)
    else
      none
  | _, _ => none

/-- Extract the leading byte `Expr` of a non-empty `List (BitVec 8)` without unfolding `replicate`. -/
partial def firstByteExpr? (e : Expr) (fuel : Nat := 8) : Option Expr :=
  if fuel == 0 then none else
  let c := e.cleanupAnnotations
  if c.isAppOfArity ``List.cons 3 then
    some (c.getArg! 1)
  else if c.isAppOfArity ``List.replicate 3 then
    match evalGroundNat? (c.getArg! 1) with
    | some n => if n > 0 then some (c.getArg! 2) else none
    | none => none
  else if c.isAppOfArity ``HAppend.hAppend 6 then
    let lhs := c.getArg! 4
    match estByteListLen? lhs 8 with
    | some 0 => firstByteExpr? (c.getArg! 5) (fuel - 1)
    | some _ => firstByteExpr? lhs (fuel - 1)
    | none => firstByteExpr? lhs (fuel - 1)
  else if c.isAppOfArity ``List.append 3 then
    let lhs := c.getArg! 1
    match estByteListLen? lhs 8 with
    | some 0 => firstByteExpr? (c.getArg! 2) (fuel - 1)
    | some _ => firstByteExpr? lhs (fuel - 1)
    | none => firstByteExpr? lhs (fuel - 1)
  else if c.isAppOfArity ``List.take 3 then
    match evalGroundNat? (c.getArg! 1) with
    | some n => if n > 0 then firstByteExpr? (c.getArg! 2) (fuel - 1) else none
    | none => none
  else
    none

/-- Extract the trailing byte `Expr` of a non-empty `List (BitVec 8)` without unfolding `replicate`. -/
partial def lastByteExpr? (e : Expr) (fuel : Nat := 8) : Option Expr :=
  if fuel == 0 then none else
  let c := e.cleanupAnnotations
  if c.isAppOfArity ``List.replicate 3 then
    match evalGroundNat? (c.getArg! 1) with
    | some n => if n > 0 then some (c.getArg! 2) else none
    | none => none
  else if c.isAppOfArity ``HAppend.hAppend 6 then
    let rhs := c.getArg! 5
    match estByteListLen? rhs 8 with
    | some 0 => lastByteExpr? (c.getArg! 4) (fuel - 1)
    | some _ => lastByteExpr? rhs (fuel - 1)
    | none => none
  else if c.isAppOfArity ``List.append 3 then
    let rhs := c.getArg! 2
    match estByteListLen? rhs 8 with
    | some 0 => lastByteExpr? (c.getArg! 1) (fuel - 1)
    | some _ => lastByteExpr? rhs (fuel - 1)
    | none => none
  else if c.isAppOfArity ``List.cons 3 then
    if (c.getArg! 2).cleanupAnnotations.isAppOfArity ``List.nil 1 then
      some (c.getArg! 1)
    else
      lastByteExpr? (c.getArg! 2) (fuel - 1)
  else
    none

/-- Fast `O(1)` rejection of unequal `List` expressions by static length or boundary elements. -/
def fastDisjointByteLists (env : Environment) (a b : Expr) : Bool :=
  if a.hasExprMVar || b.hasExprMVar then
    false
  else if let (some la, some lb) := (estByteListLen? a, estByteListLen? b) then
    if la != lb then
      true
    else if la > 0 then
      let hdDisj :=
        match firstByteExpr? a, firstByteExpr? b with
        | some ba, some bb => fastDisjointGround env ba bb 2
        | _, _ => false
      if hdDisj then true
      else
        match lastByteExpr? a, lastByteExpr? b with
        | some ba, some bb => fastDisjointGround env ba bb 2
        | _, _ => false
    else
      false
  else
    false

/-! ### Two-Tier Hash-Bucketed `AtomIndex` for Near-`O(N)` Spatial Matching -/

/-- Rigid sub-bucket key within a known spatial head family. -/
inductive AddrFastKey where
  | groundConst (v : Nat)
  | rigidFVar (fid : FVarId) (off : Nat)
  | rigidStructProj (fid : FVarId) (structNm : Name) (fldIdx : Nat) (off : Nat)
  | rigidPlAtom (fid : FVarId) (unit : String) (idx : Nat) (off : Nat)
  | rigidPlSym (fid : FVarId) (sym : String) (off : Nat)
  | objAtomId (unit : String) (idx : Nat)
  | ambiguous
  deriving BEq, Hashable, Repr, Inhabited

def isRigidCDeclFVar? (lctx : LocalContext) (e : Expr) : Option FVarId :=
  match e.cleanupAnnotations.fvarId? with
  | some fid =>
    match lctx.find? fid with
    | some decl => if !decl.hasValue (allowNondep := true) then some fid else none
    | none => none
  | none => none

private def asStructFieldProj? (env : Environment) (e : Expr) : Option (Name × Nat × Expr) :=
  let c := e.cleanupAnnotations
  match c with
  | .proj structNm idx sub => some (structNm, idx, sub)
  | _ =>
    if let .const fnNm _ := c.getAppFn.cleanupAnnotations then
      if let some pInfo := env.getProjectionFnInfo? fnNm then
        if !pInfo.fromClass then
          let args := c.getAppArgs
          if args.size == pInfo.numParams + 1 then
            if let some (.ctorInfo ci) := env.find? pInfo.ctorName then
              some (ci.induct, pInfo.i, args[pInfo.numParams]!)
            else
              none
          else
            none
        else
          none
      else
        none
    else
      none

/-- Decode `AtomId.mk "<unit>" <idx>` with minimal `whnf` (never unfolding `CodeAtom.bytes`). -/
def decodeAtomIdMinimal? (idExpr : Expr) : MetaM (Option (String × Nat)) := do
  if idExpr.hasExprMVar || idExpr.hasLooseBVars then
    return none
  let c := idExpr.cleanupAnnotations
  let ew ←
    if c.isAppOfArity `Carbon.ObjLink.AtomId.mk 2 then
      Pure.pure c
    else
      -- Guard against open projections that cannot reduce to a concrete `AtomId.mk`
      if c.hasFVar then
        return none
      else
        Pure.pure (← whnf c).cleanupAnnotations
  if !ew.isAppOfArity `Carbon.ObjLink.AtomId.mk 2 then
    return none
  let uArg := (ew.getArg! 0).cleanupAnnotations
  let iArg := (ew.getArg! 1).cleanupAnnotations
  let uStr? ←
    match uArg with
    | .lit (.strVal s) => Pure.pure (some s)
    | _ =>
      if uArg.hasFVar then Pure.pure none
      else
        match (← whnf uArg).cleanupAnnotations with
        | .lit (.strVal s) => Pure.pure (some s)
        | _ => Pure.pure none
  let some u := uStr? | return none
  let iNat? ←
    if let some n := evalGroundNat? iArg then
      Pure.pure (some n)
    else if iArg.hasFVar then
      Pure.pure none
    else
      Pure.pure ((← whnf iArg).cleanupAnnotations.rawNatLit?)
  let some idx := iNat? | return none
  return some (u, idx)

private def decodeAtomIdFull? (idExpr : Expr) : MetaM (Option (String × Nat)) := do
  if idExpr.hasExprMVar || idExpr.hasLooseBVars || idExpr.hasFVar then
    return none
  let c := idExpr.cleanupAnnotations
  let ew ← if c.isAppOfArity `Carbon.ObjLink.AtomId.mk 2 then Pure.pure c else whnf c
  let ew := ew.cleanupAnnotations
  if !ew.isAppOfArity `Carbon.ObjLink.AtomId.mk 2 then
    return none
  let uE := (← whnf (ew.getArg! 0)).cleanupAnnotations
  let .lit (.strVal u) := uE | return none
  let iArg := ew.getArg! 1
  let iNat? ←
    if let some n := evalGroundNat? iArg then Pure.pure (some n)
    else Pure.pure (← whnf iArg).cleanupAnnotations.rawNatLit?
  let some idx := iNat? | return none
  return some (u, idx)

private def isIndexPrimBv64Head (nm : Name) : Bool :=
  let r := nm.getRoot
  r == `BitVec || r == `HAdd || r == `Add || r == `HSub || r == `Sub ||
  r == `Neg || r == `OfNat || r == `HMul || r == `Mul || r == `HShiftLeft ||
  r == `HShiftRight || r == `HAnd || r == `HOr || r == `HXor ||
  nm == `Carbon.ObjLink.LinkPlacement.atomAddr ||
  nm == `Carbon.ObjLink.LinkPlacement.symAddr

partial def isDataTypeExpr (env : Environment) (ty : Expr) (fuel : Nat := 4) : Bool :=
  if fuel == 0 then false else
  match ty.cleanupAnnotations with
  | .forallE _ _ b _ => isDataTypeExpr env b (fuel - 1)
  | .sort _ => true
  | c =>
    match c.getAppFn.cleanupAnnotations with
    | .const nm lvls =>
      match env.find? nm with
      | some ci =>
        let retSort := ci.type.instantiateLevelParams ci.levelParams lvls
        let rec checkSort : Expr → Bool
          | .forallE _ _ b _ => checkSort b
          | .sort u => u.isNeverZero
          | _ => false
        if checkSort retSort then true
        else
          match ci with
          | .defnInfo di =>
            let body := (di.value.instantiateLevelParams di.levelParams lvls).beta c.getAppArgs
            isDataTypeExpr env body (fuel - 1)
          | _ => false
      | none => false
    | _ => false

/-- Extract the bound value of a local `let` declaration (`ldecl`, including `nondep := true`
    bindings produced by `letToHave`), excluding `Prop` proof hypotheses (`have h : P := ...`). -/
def nonPropLetValueM? (decl : LocalDecl) : MetaM (Option Expr) := do
  match decl.value? (allowNondep := true) with
  | some val =>
    if decl.isImplementationDetail then
      return none
    let ty ← instantiateMVars decl.type
    let env ← getEnv
    if isDataTypeExpr env ty || !(← Meta.isProp ty) then
      return some (← instantiateMVars val)
    return none
  | none => return none

private def isSafeIndexLetVal (val : Expr) : Bool :=
  val.approxDepth.toNat < 48 &&
  (val.find? fun s =>
    s.isConstOf ``GetElem.getElem || s.isConstOf ``GetElem?.getElem?).isNone

def classifyBv64AddrKey (env : Environment) (lctx : LocalContext) (addr : Expr) :
    MetaM AddrFastKey := do
  let ac := addr.cleanupAnnotations
  if ac.hasExprMVar || ac.hasLooseBVars then
    return .ambiguous
  if let some (64, v) := evalGroundBitVec? ac then
    return .groundConst v
  let mut curRoot := ac
  let mut accOff : BitVec 64 := 0#64
  for _ in [0 : 6] do
    let (r, o, _) := splitBv64BaseOff curRoot
    curRoot := r
    accOff := accOff + o
    if let some fid := curRoot.fvarId? then
      if let some decl := lctx.find? fid then
        if let some val ← nonPropLetValueM? decl then
          if isSafeIndexLetVal val then
            curRoot := val.cleanupAnnotations
            continue
    if let some (structNm, fldIdx, sub) := asStructFieldProj? env curRoot then
      if structNm != `Carbon.ObjLink.LinkPlacement then
        if let some fid := sub.cleanupAnnotations.fvarId? then
          if let some decl := lctx.find? fid then
            if let some val ← nonPropLetValueM? decl then
              let vc := val.cleanupAnnotations
              if let .const cNm _ := vc.getAppFn.cleanupAnnotations then
                if let some (.ctorInfo ci) := env.find? cNm then
                  if ci.induct == structNm && vc.getAppNumArgs == ci.numParams + ci.numFields then
                    curRoot := (vc.getAppArgs[ci.numParams + fldIdx]!).cleanupAnnotations
                    continue
    if let .const nm _ := curRoot.getAppFn.cleanupAnnotations then
      if !isIndexPrimBv64Head nm && !env.isConstructor nm && !env.isProjectionFn nm then
        if let some u ← unfoldDefinition? curRoot then
          curRoot := u.cleanupAnnotations
          continue
    break
  let root := curRoot
  let off := accOff.toNat
  if let some (64, v) := evalGroundBitVec? root then
    return .groundConst (BitVec.ofNat 64 v + accOff).toNat
  if let some fid := isRigidCDeclFVar? lctx root then
    return .rigidFVar fid off
  if let some (structNm, fldIdx, sub) := asStructFieldProj? env root then
    if structNm != `Carbon.ObjLink.LinkPlacement then
      if let some fid := isRigidCDeclFVar? lctx sub then
        return .rigidStructProj fid structNm fldIdx off
  if root.isAppOfArity `Carbon.ObjLink.LinkPlacement.atomAddr 2 then
    if let some fid := isRigidCDeclFVar? lctx (root.getArg! 0) then
      if let some (u, idx) ← decodeAtomIdFull? (root.getArg! 1) then
        return .rigidPlAtom fid u idx off
  if root.isAppOfArity `Carbon.ObjLink.LinkPlacement.symAddr 2 then
    if let some fid := isRigidCDeclFVar? lctx (root.getArg! 0) then
      let symArg := (root.getArg! 1).cleanupAnnotations
      if let .lit (.strVal sym) := symArg then
        return .rigidPlSym fid sym off
  return .ambiguous

/-- Reduce a structure projection over a constructor or `let`-bound constructor application. -/
private def reduceStructCtorProj?
    (env : Environment) (lctx : LocalContext)
    (structNm : Name) (fldIdx : Nat) (maj : Expr) (remArgs : Array Expr) :
    MetaM (Option Expr) := do
  let mut m := maj.cleanupAnnotations
  if let some fid := m.fvarId? then
    if let some decl := lctx.find? fid then
      if let some val ← nonPropLetValueM? decl then
        if isSafeIndexLetVal val then
          m := val.cleanupAnnotations
  if let .const mNm _ := m.getAppFn.cleanupAnnotations then
    if (← isReducible mNm) && !env.isConstructor mNm then
      if let some u ← unfoldDefinition? m then
        m := u.headBeta.cleanupAnnotations
  if let .const cNm _ := m.getAppFn.cleanupAnnotations then
    if let some (.ctorInfo ci) := env.find? cNm then
      if ci.induct == structNm && m.getAppNumArgs == ci.numParams + ci.numFields &&
         fldIdx < ci.numFields then
        let fldVal := m.getAppArgs[ci.numParams + fldIdx]!
        return some ((mkAppN fldVal remArgs).headBeta.cleanupAnnotations)
  return none

/-- Unfold reducible top-level `SepProp` `abbrev` heads, projection-of-constructor applications,
    and local `let` atom aliases (up to 6 steps) for complete family bucketing. -/
def normReducibleSepHead (env : Environment) (lctx : LocalContext) (e : Expr) : MetaM Expr := do
  let mut cur := e.cleanupAnnotations
  for _ in [0 : 6] do
    if cur.isHeadBetaTarget then
      cur := cur.headBeta.cleanupAnnotations
      continue
    let fn := cur.getAppFn.cleanupAnnotations
    if let .const nm _ := fn then
      if let some pInfo := env.getProjectionFnInfo? nm then
        let args := cur.getAppArgs
        if !pInfo.fromClass && args.size > pInfo.numParams then
          if let some (.ctorInfo ci) := env.find? pInfo.ctorName then
            let maj := args[pInfo.numParams]!
            let rem := args.extract (pInfo.numParams + 1) args.size
            if let some red ← reduceStructCtorProj? env lctx ci.induct pInfo.i maj rem then
              cur := red
              continue
      if (← isReducible nm) && !env.isConstructor nm then
        if let some u ← unfoldDefinition? cur then
          cur := u.headBeta.cleanupAnnotations
          continue
    if let .proj structNm fldIdx sub := fn then
      if let some red ← reduceStructCtorProj? env lctx structNm fldIdx sub cur.getAppArgs then
        cur := red
        continue
    if let .fvar fid := fn then
      if let some decl := lctx.find? fid then
        if let some val ← nonPropLetValueM? decl then
          if isSafeIndexLetVal val then
            cur := (mkAppN val cur.getAppArgs).headBeta.cleanupAnnotations
            continue
    break
  return cur

/-- Classify an atom into `(headFamily?, subKey)` for `AtomIndex`. -/
def classifyAtomForIndex
    (env : Environment) (lctx : LocalContext)
    (expandFn : Expr → Expr)
    (knownFamFn : Name → Option Name)
    (isAddrPredFn : Name → Bool)
    (isObjPredFn : Name → Bool)
    (atom : Expr) : MetaM (Option Name × AddrFastKey) := do
  let norm ← normReducibleSepHead env lctx atom
  let fn := norm.getAppFn.cleanupAnnotations
  let fam? : Option Name :=
    match fn with
    | .const rawNm _ =>
      match env.getProjectionFnInfo? rawNm with
      | some pInfo =>
        if !pInfo.fromClass && norm.getAppNumArgs > pInfo.numParams then
          match env.find? pInfo.ctorName with
          | some (.ctorInfo ci) =>
            some (Name.num (Name.mkStr2 "_projFam" ci.induct.toString) pInfo.i)
          | _ => some ((knownFamFn rawNm).getD rawNm)
        else
          some ((knownFamFn rawNm).getD rawNm)
      | none => some ((knownFamFn rawNm).getD rawNm)
    | .proj structNm fldIdx _ =>
      some (Name.num (Name.mkStr2 "_projFam" structNm.toString) fldIdx)
    | .fvar fid =>
      match lctx.find? fid with
      | some decl => if !decl.hasValue (allowNondep := true) then some fid.name else none
      | none => none
    | _ => none
  let some fam := fam? | return (none, .ambiguous)
  let pe := expandFn norm
  if let some expNm := pe.getAppFn.cleanupAnnotations.constName? then
    if isAddrPredFn expNm && pe.getAppNumArgs > 0 then
      let aKey ← classifyBv64AddrKey env lctx (pe.getArg! 0)
      return (some fam, aKey)
    if isObjPredFn expNm && pe.getAppNumArgs >= 2 && expNm != `Carbon.ObjLink.BssDataAtomInit then
      let atomArg := pe.getArg! 0
      let idProjNm :=
        if expNm == `Carbon.ObjLink.CodeAtomLoaded || expNm == `Carbon.ObjLink.CodeAtomRangeLoaded then
          `Carbon.ObjLink.CodeAtom.id
        else
          `Carbon.ObjLink.ObjDataAtom.id
      if env.contains idProjNm && !atomArg.hasFVar && !atomArg.hasExprMVar then
        if let some (u, idx) ← decodeAtomIdFull? (mkApp (mkConst idProjNm) atomArg) then
          return (some fam, .objAtomId u idx)
  return (some fam, .ambiguous)

structure SlotEntry where
  atom : Expr
  path : Array Bool
  alive : Bool
  fam? : Option Name
  addrKey : AddrFastKey
  deriving Inhabited

structure AtomIndex where
  slots : Array SlotEntry := #[]
  byFamKey : Std.HashMap (Name × AddrFastKey) (Array Nat) := {}
  byFamAmbig : Std.HashMap Name (Array Nat) := {}
  byFamAll : Std.HashMap Name (Array Nat) := {}
  wildcards : Array Nat := #[]
  hasAnyMVar : Bool := false
  deriving Inhabited

def AtomIndex.pushSlot
    (idx : AtomIndex) (atom : Expr) (path : Array Bool)
    (fam? : Option Name) (addrKey : AddrFastKey) : AtomIndex :=
  let slotId := idx.slots.size
  let entry : SlotEntry := {
    atom := atom
    path := path
    alive := true
    fam? := fam?
    addrKey := addrKey
  }
  let slots' := idx.slots.push entry
  let hasM' := idx.hasAnyMVar || atom.hasExprMVar
  match fam? with
  | none =>
    { idx with slots := slots', wildcards := idx.wildcards.push slotId, hasAnyMVar := hasM' }
  | some fam =>
    let allArr := (idx.byFamAll.getD fam #[]).push slotId
    let byAll' := idx.byFamAll.insert fam allArr
    match addrKey with
    | .ambiguous =>
      let ambArr := (idx.byFamAmbig.getD fam #[]).push slotId
      { idx with
        slots := slots'
        byFamAll := byAll'
        byFamAmbig := idx.byFamAmbig.insert fam ambArr
        hasAnyMVar := hasM' }
    | key =>
      let kArr := (idx.byFamKey.getD (fam, key) #[]).push slotId
      { idx with
        slots := slots'
        byFamAll := byAll'
        byFamKey := idx.byFamKey.insert (fam, key) kArr
        hasAnyMVar := hasM' }

def buildAtomIndex
    (atoms : Array Expr) (paths : Array (Array Bool))
    (expandFn : Expr → Expr)
    (knownFamFn : Name → Option Name)
    (isAddrPredFn : Name → Bool)
    (isObjPredFn : Name → Bool) : MetaM AtomIndex := do
  let env ← getEnv
  let lctx ← getLCtx
  let mut idx : AtomIndex := {}
  for i in [0 : atoms.size] do
    let a := atoms[i]!
    let (fam?, key) ← classifyAtomForIndex env lctx expandFn knownFamFn isAddrPredFn isObjPredFn a
    idx := idx.pushSlot a paths[i]! fam? key
  return idx

@[inline] def AtomIndex.consumeSlot (idx : AtomIndex) (slotId : Nat) : AtomIndex :=
  let e := idx.slots[slotId]!
  { idx with slots := idx.slots.set! slotId { e with alive := false } }

/-- Re-instantiate MVars and re-index any previously ambiguous MVar-bearing slots (`O(1)` if `!hasAnyMVar`). -/
def AtomIndex.instantiateIfMVar
    (idx : AtomIndex)
    (expandFn : Expr → Expr)
    (knownFamFn : Name → Option Name)
    (isAddrPredFn : Name → Bool)
    (isObjPredFn : Name → Bool) : MetaM AtomIndex := do
  if !idx.hasAnyMVar then
    return idx
  let env ← getEnv
  let lctx ← getLCtx
  let mut cur := { idx with hasAnyMVar := false }
  for sId in [0 : cur.slots.size] do
    let s := cur.slots[sId]!
    if s.alive then
      if s.atom.hasExprMVar then
        let a' ← instantiateMVars s.atom
        let stillM := a'.hasExprMVar
        let (fam'?, key') ←
          if a' != s.atom then
            classifyAtomForIndex env lctx expandFn knownFamFn isAddrPredFn isObjPredFn a'
          else
            Pure.pure (s.fam?, s.addrKey)
        cur := { cur with
          slots := cur.slots.set! sId { s with atom := a', fam? := fam'?, addrKey := key' }
          hasAnyMVar := cur.hasAnyMVar || stillM }
        -- Note: `sId` was originally inserted under `wildcards` or `byFamAmbig`, which are always
        -- included in candidate queries, so soundness is preserved without mutating old buckets;
        -- if it specialized to a concrete family/key, also register in the specialized bucket.
        if (fam'?, key') != (s.fam?, s.addrKey) then
          if let some fam := fam'? then
            if !(cur.byFamAll.getD fam #[]).contains sId then
              cur := { cur with byFamAll := cur.byFamAll.insert fam ((cur.byFamAll.getD fam #[]).push sId) }
            match key' with
            | .ambiguous =>
              if !(cur.byFamAmbig.getD fam #[]).contains sId then
                cur := { cur with byFamAmbig := cur.byFamAmbig.insert fam ((cur.byFamAmbig.getD fam #[]).push sId) }
            | k =>
              if !(cur.byFamKey.getD (fam, k) #[]).contains sId then
                cur := { cur with byFamKey := cur.byFamKey.insert (fam, k) ((cur.byFamKey.getD (fam, k) #[]).push sId) }
  return cur

/-- Return all live `slotId`s that could match query `q`, in strictly increasing `slotId` order. -/
def AtomIndex.candidatesFor
    (idx : AtomIndex) (q : Expr) (allowMVar : Bool)
    (expandFn : Expr → Expr)
    (knownFamFn : Name → Option Name)
    (isAddrPredFn : Name → Bool)
    (isObjPredFn : Name → Bool) : MetaM (Array Nat) := do
  let env ← getEnv
  let lctx ← getLCtx
  let (qFam?, qKey) ← classifyAtomForIndex env lctx expandFn knownFamFn isAddrPredFn isObjPredFn q
  match qFam? with
  | none =>
    let mut out : Array Nat := #[]
    for sId in [0 : idx.slots.size] do
      if idx.slots[sId]!.alive then
        out := out.push sId
    return out
  | some fam =>
    if allowMVar && (q.hasExprMVar || idx.hasAnyMVar) then
      -- Still strictly respect head family (`fam` + `wildcards`), preserving exact tie-break order.
      let famSlots := idx.byFamAll.getD fam #[]
      if idx.wildcards.isEmpty then
        return famSlots.filter fun sId => idx.slots[sId]!.alive
      else
        let mut raw : Array Nat := #[]
        for sId in famSlots do
          if idx.slots[sId]!.alive then raw := raw.push sId
        for sId in idx.wildcards do
          if idx.slots[sId]!.alive then raw := raw.push sId
        let sorted := raw.qsort (· < ·)
        let mut dedup : Array Nat := #[]
        for sId in sorted do
          if dedup.isEmpty || dedup.back! != sId then
            dedup := dedup.push sId
        return dedup
    else
      match qKey with
      | .ambiguous =>
        let famSlots := idx.byFamAll.getD fam #[]
        if idx.wildcards.isEmpty then
          return famSlots.filter fun sId => idx.slots[sId]!.alive
        else
          let mut raw : Array Nat := #[]
          for sId in famSlots do
            if idx.slots[sId]!.alive then raw := raw.push sId
          for sId in idx.wildcards do
            if idx.slots[sId]!.alive then raw := raw.push sId
          let sorted := raw.qsort (· < ·)
          let mut dedup : Array Nat := #[]
          for sId in sorted do
            if dedup.isEmpty || dedup.back! != sId then
              dedup := dedup.push sId
          return dedup
      | key =>
        let exactArr := idx.byFamKey.getD (fam, key) #[]
        let ambigArr := idx.byFamAmbig.getD fam #[]
        if ambigArr.isEmpty && idx.wildcards.isEmpty then
          return exactArr.filter fun sId => idx.slots[sId]!.alive
        else
          let mut raw : Array Nat := #[]
          for sId in exactArr do
            if idx.slots[sId]!.alive then raw := raw.push sId
          for sId in ambigArr do
            if idx.slots[sId]!.alive then raw := raw.push sId
          for sId in idx.wildcards do
            if idx.slots[sId]!.alive then raw := raw.push sId
          if raw.size ≤ 1 then
            return raw
          let sorted := raw.qsort (· < ·)
          let mut dedup : Array Nat := #[]
          for sId in sorted do
            if dedup.isEmpty || dedup.back! != sId then
              dedup := dedup.push sId
          return dedup

/-- Live slot indices in a specific head family `fam` (plus `wildcards`), ordered by `slotId`. -/
def AtomIndex.liveInFamily (idx : AtomIndex) (fam : Name) : Array Nat := Id.run do
  let famSlots := idx.byFamAll.getD fam #[]
  if idx.wildcards.isEmpty then
    return famSlots.filter fun sId => idx.slots[sId]!.alive
  let mut raw : Array Nat := #[]
  for sId in famSlots do
    if idx.slots[sId]!.alive then raw := raw.push sId
  for sId in idx.wildcards do
    if idx.slots[sId]!.alive then raw := raw.push sId
  if raw.size ≤ 1 then
    return raw
  let sorted := raw.qsort (· < ·)
  let mut dedup : Array Nat := #[]
  for sId in sorted do
    if dedup.isEmpty || dedup.back! != sId then
      dedup := dedup.push sId
  return dedup

end Carbon.SepTacImpl

end
