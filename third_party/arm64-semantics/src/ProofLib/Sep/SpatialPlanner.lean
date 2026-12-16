/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Logic.World
public import ProofLib.Sep.Tree
public import ProofLib.BV.BvSmt
public import ProofLib.BV.Solve
import ProofLib.Pure.Bytes
public meta import Lean
public meta import ProofLib.Logic.World
public meta import ProofLib.Sep.Tree
meta import ProofLib.Pure.Bytes
meta import ProofLib.BV.BvSmt
meta import ProofLib.BV.Solve

/-!
# Rust Spatial-Carving & Multi-Chunk Coalescing Planner (`ProofLib.Sep.SpatialPlanner`)

- **Layer / Role**: Untrusted separation-logic proof automation (`ProofLib:Proof`, zero TCB edits,
  zero `Lean.ofReduceBool`, strictly `[propext, Classical.choice, Quot.sound]`).
- **Purpose**: Invokes `bv-smt --plan-spatial` as an untrusted oracle to plan exact matches,
  constant- or symbolic-offset sub-slice carvings, and multi-chunk contiguous coalescings across
  `ptsTo` and `ptsToUninit` assertions, then reconstructs every step into a kernel-checked Lean
  proof term via `ptsTo_append` / `ptsToUninit_add` and `proveSpatialBvProp?`.
-/

set_option autoImplicit false

public section

namespace Carbon

/-! ## 1. Kernel Coalescing, Tree-Pulling, & Carving Combinators -/

theorem bv64_add_ofNat_sub_toNat (src dst : BitVec 64) :
    src + BitVec.ofNat 64 (dst - src).toNat = dst := by
  have h1 : BitVec.ofNat 64 (dst - src).toNat = dst - src := by
    rw [BitVec.ofNat_toNat]; rfl
  rw [h1]
  bv_omega

theorem ptsTo_coalesce_entails {addr1 addr2 : BitVec 64} {dq : Dfrac}
    {bs1 bs2 : List (BitVec 8)}
    (hadj : addr1 + BitVec.ofNat 64 bs1.length = addr2) :
    (ptsTo addr1 dq bs1 ∗ ptsTo addr2 dq bs2) ⊢ ptsTo addr1 dq (bs1 ++ bs2) := by
  subst hadj
  by_cases h1 : bs1 = []
  · subst h1
    refine Entails.trans (sepConj_mono Entails.rfl (extract_pers (ptsTo_length_le _ _ _))) ?_
    rw [sepConj_comm (ptsTo addr1 dq []), sepConj_assoc]
    refine pure_sepConj_elim_left fun h2 => ?_
    rw [sepConj_comm]
    have h64 : ([] : List (BitVec 8)).length + bs2.length ≤ 2 ^ 64 := by
      simpa using h2
    exact Entails.of_eq (ptsTo_append h64).symm
  · by_cases h2 : bs2 = []
    · subst h2
      refine Entails.trans (sepConj_mono (extract_pers (ptsTo_length_le _ _ _)) Entails.rfl) ?_
      rw [sepConj_assoc]
      refine pure_sepConj_elim_left fun hlen1 => ?_
      have h64 : bs1.length + ([] : List (BitVec 8)).length ≤ 2 ^ 64 := by
        simpa using hlen1
      exact Entails.of_eq (ptsTo_append h64).symm
    · refine Entails.trans
        (sepConj_mono (extract_pers (ptsTo_va_bound h1)) (extract_pers (ptsTo_va_bound h2))) ?_
      rw [sepConj_assoc]
      refine pure_sepConj_elim_left fun hva1 => ?_
      rw [sepConj_left_comm]
      refine pure_sepConj_elim_left fun hva2 => ?_
      have h64 : bs1.length + bs2.length ≤ 2 ^ 64 := by
        have hlim : Arm64.USER_VA_LIMIT = 2 ^ 48 := rfl
        omega
      exact Entails.of_eq (ptsTo_append h64).symm

theorem ptsTo_coalesce_step_eq {P A2 : SepProp} {addr1 addr2 : BitVec 64} {dq1 dq2 : Dfrac}
    {bs1 bs2 : List (BitVec 8)}
    (h1 : P ⊢ ptsTo addr1 dq1 bs1)
    (ha2 : A2 = ptsTo addr2 dq2 bs2)
    (hdq : dq2 = dq1)
    (hadj : addr1 + BitVec.ofNat 64 bs1.length = addr2) :
    (P ∗ A2) ⊢ ptsTo addr1 dq1 (bs1 ++ bs2) := by
  subst ha2; subst hdq
  exact Entails.trans (sepConj_mono_left _ h1) (ptsTo_coalesce_entails hadj)

theorem ptsToUninit_coalesce_entails {addr1 addr2 : BitVec 64} {m n : Nat}
    (hadj : addr1 + BitVec.ofNat 64 m = addr2) :
    (ptsToUninit addr1 m ∗ ptsToUninit addr2 n) ⊢ ptsToUninit addr1 (m + n) := by
  subst hadj
  by_cases hm : m = 0
  · subst hm
    refine Entails.trans (sepConj_mono Entails.rfl (extract_pers (ptsToUninit_length_le _ _))) ?_
    rw [sepConj_comm (ptsToUninit addr1 0), sepConj_assoc]
    refine pure_sepConj_elim_left fun h2 => ?_
    rw [sepConj_comm]
    have h64 : 0 + n ≤ 2 ^ 64 := by omega
    exact Entails.of_eq (ptsToUninit_add h64).symm
  · by_cases hn : n = 0
    · subst hn
      refine Entails.trans (sepConj_mono (extract_pers (ptsToUninit_length_le _ _)) Entails.rfl) ?_
      rw [sepConj_assoc]
      refine pure_sepConj_elim_left fun h1 => ?_
      have h64 : m + 0 ≤ 2 ^ 64 := by omega
      exact Entails.of_eq (ptsToUninit_add h64).symm
    · have hmPos : 0 < m := Nat.pos_of_ne_zero hm
      have hnPos : 0 < n := Nat.pos_of_ne_zero hn
      refine Entails.trans
        (sepConj_mono (extract_pers (ptsToUninit_va_bound hmPos))
          (extract_pers (ptsToUninit_va_bound hnPos))) ?_
      rw [sepConj_assoc]
      refine pure_sepConj_elim_left fun hva1 => ?_
      rw [sepConj_left_comm]
      refine pure_sepConj_elim_left fun hva2 => ?_
      have h64 : m + n ≤ 2 ^ 64 := by
        have hlim : Arm64.USER_VA_LIMIT = 2 ^ 48 := rfl
        omega
      exact Entails.of_eq (ptsToUninit_add h64).symm

theorem ptsToUninit_coalesce_step_eq {P A2 : SepProp} {addr1 addr2 : BitVec 64} {m n : Nat}
    (h1 : P ⊢ ptsToUninit addr1 m)
    (ha2 : A2 = ptsToUninit addr2 n)
    (hadj : addr1 + BitVec.ofNat 64 m = addr2) :
    (P ∗ A2) ⊢ ptsToUninit addr1 (m + n) := by
  subst ha2
  exact Entails.trans (sepConj_mono_left _ h1) (ptsToUninit_coalesce_entails hadj)

theorem sepTree_pull_cons (A B : SepProp) (t0 t1 t2 : SepTree)
    (h1 : t0.eval = (A ∗ t1.eval))
    (h2 : t1.eval = (B ∗ t2.eval)) :
    t0.eval = ((A ∗ B) ∗ t2.eval) := by
  rw [h1, h2, sepConj_assoc]

theorem reaches_coalesce_ptsTo_pair_after_regs {onExit : Arm64.Process.ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} {rb : MachineRegs}
    {A1 A2 : SepProp} {addr1 addr2 : BitVec 64} {dq1 dq2 : Dfrac}
    {bs1 bs2 : List (BitVec 8)} {post : BitVec 64 → SepProp}
    (ha1 : A1 = ptsTo addr1 dq1 bs1)
    (ha2 : A2 = ptsTo addr2 dq2 bs2)
    (hdq : dq2 = dq1)
    (hadj : addr1 + BitVec.ofNat 64 bs1.length = addr2)
    (h : Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsTo addr1 dq1 (bs1 ++ bs2) ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ A1 ∗ A2 ∗ R) post := by
  subst ha1 ha2 hdq
  refine Reaches.mono_pre ?_ h
  refine sepConj_mono_right ctx (sepConj_mono_right (regsOwn rb) ?_)
  rw [← sepConj_assoc (ptsTo addr1 _ bs1)]
  exact sepConj_mono_left R (ptsTo_coalesce_entails hadj)

theorem spatial_ptsTo_whole_eq {baseL addrR : BitVec 64} {dqL dqR : Dfrac}
    {bsL bsR : List (BitVec 8)}
    (haddr : baseL = addrR) (hdq : dqL = dqR) (hbs : bsL = bsR) :
    ptsTo baseL dqL bsL ⊢ ptsTo addrR dqR bsR := by
  subst haddr; subst hdq; subst hbs
  exact Entails.rfl

private theorem spatial_ptsTo_split_at {base : BitVec 64} {dq : Dfrac}
    {bs : List (BitVec 8)} {k : Nat}
    (hk : k ≤ bs.length) (h64 : bs.length ≤ 2 ^ 64) :
    ptsTo base dq bs =
      (ptsTo base dq (bs.take k) ∗ ptsTo (base + BitVec.ofNat 64 k) dq (bs.drop k)) := by
  have h1 : (bs.take k).length = k := List.length_take_of_le hk
  have h2 : (bs.take k).length + (bs.drop k).length ≤ 2 ^ 64 := by
    rw [h1, List.length_drop]; omega
  conv => lhs; rw [← List.take_append_drop k bs]
  rw [ptsTo_append h2, h1]

theorem spatial_ptsTo_carve_prefix {baseL addrR sufAddr : BitVec 64} {dqL dqR : Dfrac}
    {bsL bsR : List (BitVec 8)} {len : Nat}
    (haddr : baseL = addrR) (hdq : dqL = dqR)
    (hsuf : baseL + BitVec.ofNat 64 len = sufAddr)
    (hle : len ≤ bsL.length) (hbs : bsL.take len = bsR) :
    ptsTo baseL dqL bsL ⊢ (ptsTo addrR dqR bsR ∗ ptsTo sufAddr dqL (bsL.drop len)) := by
  subst haddr; subst hdq; subst hsuf; subst hbs
  refine Entails.trans (extract_pers (ptsTo_length_le baseL dqL bsL)) ?_
  exact pure_sepConj_elim_left fun h64 => Entails.of_eq (spatial_ptsTo_split_at hle h64)

theorem spatial_ptsTo_carve_suffix {baseL addrR : BitVec 64} {dqL dqR : Dfrac}
    {bsL bsR : List (BitVec 8)} {off : Nat}
    (haddr : baseL + BitVec.ofNat 64 off = addrR) (hdq : dqL = dqR)
    (hle : off ≤ bsL.length) (hbs : bsL.drop off = bsR) :
    ptsTo baseL dqL bsL ⊢ (ptsTo addrR dqR bsR ∗ ptsTo baseL dqL (bsL.take off)) := by
  subst haddr; subst hdq; subst hbs
  refine Entails.trans (extract_pers (ptsTo_length_le baseL dqL bsL)) ?_
  exact pure_sepConj_elim_left fun h64 =>
    Entails.of_eq ((spatial_ptsTo_split_at hle h64).trans (sepConj_comm _ _))

theorem spatial_ptsTo_carve_mid {baseL addrR sufAddr : BitVec 64} {dqL dqR : Dfrac}
    {bsL bsR : List (BitVec 8)} {off len sufOff : Nat}
    (haddr : baseL + BitVec.ofNat 64 off = addrR) (hdq : dqL = dqR)
    (hsufOff : off + len = sufOff) (hsuf : baseL + BitVec.ofNat 64 sufOff = sufAddr)
    (hle : sufOff ≤ bsL.length) (hbs : (bsL.drop off).take len = bsR) :
    ptsTo baseL dqL bsL ⊢ (ptsTo addrR dqR bsR ∗
      (ptsTo baseL dqL (bsL.take off) ∗ ptsTo sufAddr dqL (bsL.drop sufOff))) := by
  subst haddr; subst hdq; subst hsufOff; subst hsuf; subst hbs
  refine Entails.trans (extract_pers (ptsTo_length_le baseL dqL bsL)) ?_
  refine pure_sepConj_elim_left fun h64 => ?_
  have hoff : off ≤ bsL.length := by omega
  have hdrop64 : (bsL.drop off).length ≤ 2 ^ 64 := by rw [List.length_drop]; omega
  have hlen_rem : len ≤ (bsL.drop off).length := by rw [List.length_drop]; omega
  have hsplit : ptsTo baseL dqL bsL =
      (ptsTo baseL dqL (bsL.take off) ∗
        ptsTo (baseL + BitVec.ofNat 64 off) dqL ((bsL.drop off).take len) ∗
        ptsTo (baseL + BitVec.ofNat 64 (off + len)) dqL (bsL.drop (off + len))) := by
    rw [spatial_ptsTo_split_at hoff h64, spatial_ptsTo_split_at hlen_rem hdrop64,
      List.drop_drop, BitVec.add_assoc, BitVec.ofNat_add]
  exact Entails.of_eq (hsplit.trans (sepConj_left_comm _ _ _))

theorem spatial_ptsToUninit_whole_eq {baseL addrR : BitVec 64} {capL lenR : Nat}
    (haddr : baseL = addrR) (hlen : capL = lenR) :
    ptsToUninit baseL capL ⊢ ptsToUninit addrR lenR := by
  subst haddr; subst hlen
  exact Entails.rfl

theorem spatial_ptsToUninit_carve_prefix {baseL addrR sufAddr : BitVec 64}
    {capL len remCap : Nat}
    (haddr : baseL = addrR) (hsuf : baseL + BitVec.ofNat 64 len = sufAddr)
    (hle : len ≤ capL) (hrem : capL - len = remCap) :
    ptsToUninit baseL capL ⊢ (ptsToUninit addrR len ∗ ptsToUninit sufAddr remCap) := by
  subst haddr; subst hsuf; subst hrem
  refine Entails.trans (extract_pers (ptsToUninit_length_le baseL capL)) ?_
  refine pure_sepConj_elim_left fun h64 => ?_
  have hsum : len + (capL - len) = capL := Nat.add_sub_of_le hle
  have h264 : len + (capL - len) ≤ 2 ^ 64 := by omega
  have heq := ptsToUninit_add (addr := baseL) h264
  rw [hsum] at heq
  exact Entails.of_eq heq

theorem spatial_ptsToUninit_carve_suffix {baseL addrR : BitVec 64} {capL off len : Nat}
    (haddr : baseL + BitVec.ofNat 64 off = addrR) (heq : off + len = capL) :
    ptsToUninit baseL capL ⊢ (ptsToUninit addrR len ∗ ptsToUninit baseL off) := by
  subst haddr; subst heq
  refine Entails.trans (extract_pers (ptsToUninit_length_le baseL (off + len))) ?_
  exact pure_sepConj_elim_left fun h64 =>
    Entails.of_eq ((ptsToUninit_add h64).trans (sepConj_comm _ _))

theorem spatial_ptsToUninit_carve_mid {baseL addrR sufAddr : BitVec 64}
    {capL off len sufOff remCap : Nat}
    (haddr : baseL + BitVec.ofNat 64 off = addrR)
    (hsufOff : off + len = sufOff) (hsuf : baseL + BitVec.ofNat 64 sufOff = sufAddr)
    (hle : sufOff ≤ capL) (hrem : capL - sufOff = remCap) :
    ptsToUninit baseL capL ⊢
      (ptsToUninit addrR len ∗ (ptsToUninit baseL off ∗ ptsToUninit sufAddr remCap)) := by
  subst haddr; subst hsufOff; subst hsuf; subst hrem
  refine Entails.trans (extract_pers (ptsToUninit_length_le baseL capL)) ?_
  refine pure_sepConj_elim_left fun h64 => ?_
  have hsum1 : (off + len) + (capL - (off + len)) = capL := Nat.add_sub_of_le hle
  have h1 : (off + len) + (capL - (off + len)) ≤ 2 ^ 64 := by omega
  have h2 : off + len ≤ 2 ^ 64 := by omega
  have heq1 := ptsToUninit_add (addr := baseL) h1
  rw [hsum1] at heq1
  have heq2 : ptsToUninit baseL capL =
      (ptsToUninit baseL off ∗
        ptsToUninit (baseL + BitVec.ofNat 64 off) len ∗
        ptsToUninit (baseL + BitVec.ofNat 64 (off + len)) (capL - (off + len))) := by
    rw [heq1, ptsToUninit_add h2, sepConj_assoc]
  exact Entails.of_eq (heq2.trans (sepConj_left_comm _ _ _))

theorem spatial_ptsTo_bupd_uninit_0 {P Q : SepProp} {addr : BitVec 64}
    {bs : List (BitVec 8)} {len : Nat}
    (h : P ⊢ ptsTo addr .full bs) (hlen : bs.length = len)
    (heqQ : ptsToUninit addr len = Q) :
    P ⊢ |==> Q := by
  subst hlen; subst heqQ
  exact Entails.trans h (ptsTo_uninit_of_full addr bs)

theorem spatial_ptsTo_bupd_uninit_rem {P Q Rem : SepProp} {addr : BitVec 64}
    {bs : List (BitVec 8)} {len : Nat}
    (h : P ⊢ (ptsTo addr .full bs ∗ Rem)) (hlen : bs.length = len)
    (heqQ : ptsToUninit addr len = Q) :
    P ⊢ |==> (Q ∗ Rem) := by
  subst hlen; subst heqQ
  exact Entails.trans h
    (Entails.trans (sepConj_mono_left Rem (ptsTo_uninit_of_full addr bs)) (bupd_frame_r _ Rem))

theorem spatial_ptsTo_bupd_persist_0 {P Q : SepProp} {addr : BitVec 64} {dq : Dfrac}
    {bs : List (BitVec 8)}
    (h : P ⊢ ptsTo addr dq bs) (heqQ : ptsTo addr .discarded bs = Q) :
    P ⊢ |==> Q := by
  subst heqQ
  exact Entails.trans h (ptsTo_persist addr dq bs)

theorem spatial_ptsTo_bupd_persist_rem {P Q Rem : SepProp} {addr : BitVec 64} {dq : Dfrac}
    {bs : List (BitVec 8)}
    (h : P ⊢ (ptsTo addr dq bs ∗ Rem)) (heqQ : ptsTo addr .discarded bs = Q) :
    P ⊢ |==> (Q ∗ Rem) := by
  subst heqQ
  exact Entails.trans h
    (Entails.trans (sepConj_mono_left Rem (ptsTo_persist addr dq bs)) (bupd_frame_r _ Rem))

theorem spatial_carve_match_0 {P mid Q : SepProp} (h : P ⊢ mid) (heq : mid = Q) : P ⊢ Q := by
  subst heq; exact h

theorem spatial_carve_match_rem {P mid Q Rem : SepProp}
    (h : P ⊢ (mid ∗ Rem)) (heq : mid = Q) : P ⊢ (Q ∗ Rem) := by
  subst heq; exact h

theorem spatial_drop_eq_drop_take {bs bsR : List (BitVec 8)} {off len : Nat}
    (heq : off + len = bs.length) (h : (bs.drop off).take len = bsR) :
    bs.drop off = bsR := by
  have hlen : (bs.drop off).length ≤ len := by rw [List.length_drop]; omega
  rw [← List.take_of_length_le hlen, h]

theorem spatial_readSlice_congr {bs : List (BitVec 8)} {o1 o2 l1 l2 : Nat}
    (ho : o1 = o2) (hl : l1 = l2) :
    (bs.drop o1).take l1 = (bs.drop o2).take l2 := by
  subst ho; subst hl; rfl

end Carbon

end

public meta section

namespace Carbon.SpatialPlanner

open Lean Meta Elab Tactic

/-! ## 2. Options & Wire Types -/

register_option proofLib.sep.useSpatialPlanner : Bool := {
  defValue := true
  descr := "Enable automatic Rust `bv-smt --plan-spatial` fallback for non-syntactic spatial offsets and multi-chunk coalescing."
}

register_option proofLib.sep.spatialTimeoutMs : Nat := {
  defValue := 1000
  descr := "Wall-clock timeout in milliseconds for `bv-smt --plan-spatial`."
}

register_option proofLib.sep.spatialTrace : Bool := {
  defValue := false
  descr := "Log `bv-smt --plan-spatial` requests, returned plans, and proof-reconstruction traces."
}

inductive SpatialChunkKind where
  | ptsTo
  | ptsToUninit
  deriving BEq, Repr, Inhabited

def SpatialChunkKind.toWire : SpatialChunkKind → String
  | .ptsTo => "ptsTo"
  | .ptsToUninit => "ptsToUninit"

structure SpatialChunk where
  slot : Nat
  base : Expr
  len : Expr
  kind : SpatialChunkKind
  fracTag : String
  deriving Inhabited

structure SpatialPlan where
  targetIdx : Nat
  srcSlots : Array Nat
  relOffsetConst : Option Nat
  exactMatch : Bool
  prefixZero : Bool
  suffixZero : Bool
  deriving Repr, Inhabited

/-! ## 3. Shared Expression & `Dfrac` Tag Helpers -/

private def bv8Ty : Expr := mkApp (mkConst ``BitVec) (mkNatLit 8)
private def bv64Ty : Expr := mkApp (mkConst ``BitVec) (mkNatLit 64)
private def listBv8Ty : Expr := mkApp (mkConst ``List [Level.zero]) bv8Ty

def mkByteListLenExpr (bs : Expr) : Expr :=
  mkApp2 (mkConst ``List.length [Level.zero]) bv8Ty bs

def mkBv64OfNatExpr (n : Expr) : Expr :=
  mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 64) n

def mkBv64AddExpr (a b : Expr) : Expr :=
  mkApp6 (mkConst ``HAdd.hAdd [Level.zero, Level.zero, Level.zero])
    bv64Ty bv64Ty bv64Ty
    (mkApp2 (mkConst ``instHAdd [Level.zero]) bv64Ty (mkApp (mkConst ``BitVec.instAdd) (mkNatLit 64)))
    a b

def mkBv64SubExpr (a b : Expr) : Expr :=
  mkApp6 (mkConst ``HSub.hSub [Level.zero, Level.zero, Level.zero])
    bv64Ty bv64Ty bv64Ty
    (mkApp2 (mkConst ``instHSub [Level.zero]) bv64Ty (mkApp (mkConst ``BitVec.instSub) (mkNatLit 64)))
    a b

def mkBv64SubToNatExpr (dst src : Expr) : Expr :=
  mkApp2 (mkConst ``BitVec.toNat) (mkNatLit 64) (mkBv64SubExpr dst src)

def mkNatAddExpr (a b : Expr) : Expr :=
  mkApp6 (mkConst ``HAdd.hAdd [Level.zero, Level.zero, Level.zero])
    (mkConst ``Nat) (mkConst ``Nat) (mkConst ``Nat)
    (mkApp2 (mkConst ``instHAdd [Level.zero]) (mkConst ``Nat) (mkConst ``instAddNat))
    a b

def mkNatSubExpr (a b : Expr) : Expr :=
  mkApp6 (mkConst ``HSub.hSub [Level.zero, Level.zero, Level.zero])
    (mkConst ``Nat) (mkConst ``Nat) (mkConst ``Nat)
    (mkApp2 (mkConst ``instHSub [Level.zero]) (mkConst ``Nat) (mkConst ``instSubNat))
    a b

def mkNatLeExpr (a b : Expr) : Expr :=
  mkApp4 (mkConst ``LE.le [Level.zero]) (mkConst ``Nat) (mkConst ``instLENat) a b

def mkNatEqExpr (a b : Expr) : Expr :=
  mkApp3 (mkConst ``Eq [Level.one]) (mkConst ``Nat) a b

def mkBv64EqExpr (a b : Expr) : Expr :=
  mkApp3 (mkConst ``Eq [Level.one]) bv64Ty a b

def mkByteListAppendExpr (a b : Expr) : MetaM Expr :=
  mkAppM ``HAppend.hAppend #[a, b]

def mkByteListTakeExpr (n bs : Expr) : Expr :=
  mkApp3 (mkConst ``List.take [Level.zero]) bv8Ty n bs

def mkByteListDropExpr (n bs : Expr) : Expr :=
  mkApp3 (mkConst ``List.drop [Level.zero]) bv8Ty n bs

/-- Assign canonical `fracTag` strings (`"full"`, `"discarded"`, or `"frac_<k>"`) across a batch
    of `Dfrac` expressions. -/
def assignFracTag (dq : Expr) (customTags : IO.Ref (Array (Expr × String))) : MetaM String := do
  let c := dq.cleanupAnnotations
  if c.isConstOf ``Dfrac.full then return "full"
  if c.isConstOf ``Dfrac.discarded then return "discarded"
  if !c.hasExprMVar then
    let s ← saveState
    if (← withReducibleAndInstances <| isDefEq c (mkConst ``Dfrac.full)) then
      return "full"
    restoreState s
    if (← withReducibleAndInstances <| isDefEq c (mkConst ``Dfrac.discarded)) then
      return "discarded"
    restoreState s
  let cur ← customTags.get
  for (e, tag) in cur do
    if e == c then
      return tag
    if !e.hasExprMVar && !c.hasExprMVar then
      let s ← saveState
      if (← withReducibleAndInstances <| isDefEq e c) then
        return tag
      restoreState s
  let tag := s!"frac_{cur.size}"
  customTags.set (cur.push (c, tag))
  return tag

/-! ## 4. SMT-LIB2 Spatial Request Encoder -/

private structure SpEncState where
  decls : Array String := #[]
  asserts : Array String := #[]
  vars : Array (Expr × String × String) := #[] -- (expr, sortStr, varName)
  listEqBoolVars : Std.HashSet String := {}
  nextId : Nat := 0

private abbrev SpEncM := StateRefT SpEncState MetaM

private def bvLitSmt (w val : Nat) : String :=
  s!"(_ bv{val % (2 ^ w)} {w})"

private partial def getLitNat? (e : Expr) : Option Nat :=
  let c := e.cleanupAnnotations
  match c with
  | .lit (.natVal n) => some n
  | .const ``Nat.zero _ => some 0
  | _ =>
    if c.isAppOfArity ``OfNat.ofNat 3 then
      match (c.getArg! 1).cleanupAnnotations with
      | .lit (.natVal n) => some n
      | _ => none
    else if c.isAppOfArity ``Nat.succ 1 then
      (getLitNat? (c.getArg! 0)).map (· + 1)
    else
      none

private def getBitVecWidth? (ty : Expr) : MetaM (Option Nat) := do
  let ty ← whnf ty
  if ty.isAppOfArity ``BitVec 1 then
    match getLitNat? (← whnf (ty.getArg! 0)) with
    | some w => return if w > 0 then some w else none
    | none => return none
  return none

private def getUIntInfo? (ty : Expr) : MetaM (Option (Name × Nat)) := do
  let ty ← whnf ty
  if ty.isConstOf ``UInt8 then return some (``UInt8, 8)
  if ty.isConstOf ``UInt16 then return some (``UInt16, 16)
  if ty.isConstOf ``UInt32 then return some (``UInt32, 32)
  if ty.isConstOf ``UInt64 then return some (``UInt64, 64)
  return none

private def unfoldLetFVar (e : Expr) : MetaM Expr := do
  let mut cur := e.cleanupAnnotations
  for _ in [0 : 8] do
    if let .fvar fv := cur then
      if let some ldecl := (← getLCtx).find? fv then
        if let some v := ldecl.value? then
          cur := v.cleanupAnnotations
          continue
    break
  return cur

private def freshSpVar (e : Expr) (sortStr : String) (nonNegInt : Bool := false) : SpEncM String := do
  let key := e.cleanupAnnotations
  let st ← get
  for (e', s', nm) in st.vars do
    if s' == sortStr && e' == key then
      return nm
  let id := st.nextId
  let nm := s!"v_{id}"
  let decl := s!"(declare-const {nm} {sortStr})"
  let asserts := if nonNegInt then st.asserts.push s!"(<= 0 {nm})" else st.asserts
  set {
    st with
    decls := st.decls.push decl
    asserts := asserts
    vars := st.vars.push (key, sortStr, nm)
    nextId := id + 1
  }
  return nm

private def freshBoolVar (e : Expr) : SpEncM String := do
  let key := e.cleanupAnnotations
  let st ← get
  for (e', s', nm) in st.vars do
    if s' == "Bool" && e' == key then
      return nm
  let id := st.nextId
  let nm := s!"b_{id}"
  set {
    st with
    decls := st.decls.push s!"(declare-const {nm} Bool)"
    vars := st.vars.push (key, "Bool", nm)
    nextId := id + 1
  }
  return nm

private def tryUnwrapDite (e : Expr) : Option (Expr × Expr × Expr) :=
  if e.isAppOfArity ``dite 5 then
    let c := e.getArg! 1
    let tb := e.getArg! 3
    let fb := e.getArg! 4
    match tb, fb with
    | .lam _ _ tBody _, .lam _ _ fBody _ =>
      if !tBody.hasLooseBVars && !fBody.hasLooseBVars then
        some (c, tBody, fBody)
      else none
    | _, _ => none
  else none

mutual

private partial def encByteListLen (bs : Expr) : SpEncM String := do
  let c ← unfoldLetFVar bs
  if c.isAppOfArity ``List.nil 1 then return "0"
  if c.isAppOfArity ``List.cons 3 then
    let tl ← encByteListLen (c.getArg! 2)
    if let some n := tl.toNat? then
      return toString (n + 1)
    return s!"(+ 1 {tl})"
  if c.isAppOfArity ``HAppend.hAppend 6 then
    let a ← encByteListLen (c.getArg! 4)
    let b ← encByteListLen (c.getArg! 5)
    match a.toNat?, b.toNat? with
    | some na, some nb => return toString (na + nb)
    | _, _ => return s!"(+ {a} {b})"
  if c.isAppOfArity ``List.append 3 then
    let a ← encByteListLen (c.getArg! 1)
    let b ← encByteListLen (c.getArg! 2)
    match a.toNat?, b.toNat? with
    | some na, some nb => return toString (na + nb)
    | _, _ => return s!"(+ {a} {b})"
  if c.isAppOfArity ``List.replicate 3 then
    return ← encNat (c.getArg! 1)
  if c.isAppOfArity ``Arm64.leBytes16 1 then return "2"
  if c.isAppOfArity ``Arm64.leBytes32 1 then return "4"
  if c.isAppOfArity ``Arm64.leBytes64 1 then return "8"
  if c.isAppOfArity ``Arm64.leBytes128 1 then return "16"
  if c.isAppOfArity ``List.take 3 then
    let k ← encNat (c.getArg! 1)
    let l ← encByteListLen (c.getArg! 2)
    match k.toNat?, l.toNat? with
    | some nk, some nl => return toString (Nat.min nk nl)
    | _, _ => return s!"(ite (<= {k} {l}) {k} {l})"
  if c.isAppOfArity ``List.drop 3 then
    let k ← encNat (c.getArg! 1)
    let l ← encByteListLen (c.getArg! 2)
    match k.toNat?, l.toNat? with
    | some nk, some nl => return toString (nl - nk)
    | _, _ => return s!"(ite (<= {k} {l}) (- {l} {k}) 0)"
  if c.isAppOfArity ``Carbon.Pure.readSlice 3 then
    let l ← encByteListLen (c.getArg! 0)
    let off ← encNat (c.getArg! 1)
    let len ← encNat (c.getArg! 2)
    let rem :=
      match off.toNat?, l.toNat? with
      | some noff, some nl => toString (nl - noff)
      | _, _ => s!"(ite (<= {off} {l}) (- {l} {off}) 0)"
    match len.toNat?, rem.toNat? with
    | some nlen, some nrem => return toString (Nat.min nlen nrem)
    | _, _ => return s!"(ite (<= {len} {rem}) {len} {rem})"
  freshSpVar (mkByteListLenExpr c) "Int" (nonNegInt := true)

private partial def encNat (e : Expr) : SpEncM String := do
  let c ← unfoldLetFVar e
  if let some n := getLitNat? c then
    return toString n
  if c.isAppOfArity ``List.length 2 then
    let elemTy ← whnf (c.getArg! 0)
    if elemTy == bv8Ty then
      return ← encByteListLen (c.getArg! 1)
  if c.isAppOfArity ``BitVec.toNat 2 then
    if let some w := getLitNat? (← whnf (c.getArg! 0)) then
      if w > 0 then
        return s!"(bv2nat {← encBv (c.getArg! 1) w})"
  if c.isAppOfArity ``UInt8.toNat 1 then
    return s!"(bv2nat {← encUInt (c.getArg! 0) ``UInt8 8})"
  if c.isAppOfArity ``UInt16.toNat 1 then
    return s!"(bv2nat {← encUInt (c.getArg! 0) ``UInt16 16})"
  if c.isAppOfArity ``UInt32.toNat 1 then
    return s!"(bv2nat {← encUInt (c.getArg! 0) ``UInt32 32})"
  if c.isAppOfArity ``UInt64.toNat 1 then
    return s!"(bv2nat {← encUInt (c.getArg! 0) ``UInt64 64})"
  if c.isAppOfArity ``Int.toNat 1 then
    let sx ← encInt (c.getArg! 0)
    return s!"(ite (<= 0 {sx}) {sx} 0)"
  if c.isAppOfArity ``HAdd.hAdd 6 then
    let a ← encNat (c.getArg! 4)
    let b ← encNat (c.getArg! 5)
    match a.toNat?, b.toNat? with
    | some na, some nb => return toString (na + nb)
    | _, _ => return s!"(+ {a} {b})"
  if c.isAppOfArity ``Nat.add 2 then
    let a ← encNat (c.getArg! 0)
    let b ← encNat (c.getArg! 1)
    match a.toNat?, b.toNat? with
    | some na, some nb => return toString (na + nb)
    | _, _ => return s!"(+ {a} {b})"
  if c.isAppOfArity ``HSub.hSub 6 then
    let a ← encNat (c.getArg! 4)
    let b ← encNat (c.getArg! 5)
    match a.toNat?, b.toNat? with
    | some na, some nb => return toString (na - nb)
    | _, _ => return s!"(ite (<= {b} {a}) (- {a} {b}) 0)"
  if c.isAppOfArity ``Nat.sub 2 then
    let a ← encNat (c.getArg! 0)
    let b ← encNat (c.getArg! 1)
    match a.toNat?, b.toNat? with
    | some na, some nb => return toString (na - nb)
    | _, _ => return s!"(ite (<= {b} {a}) (- {a} {b}) 0)"
  if c.isAppOfArity ``HMul.hMul 6 then
    let a ← encNat (c.getArg! 4)
    let b ← encNat (c.getArg! 5)
    match a.toNat?, b.toNat? with
    | some na, some nb => return toString (na * nb)
    | _, _ => return s!"(* {a} {b})"
  if c.isAppOfArity ``Nat.mul 2 then
    let a ← encNat (c.getArg! 0)
    let b ← encNat (c.getArg! 1)
    match a.toNat?, b.toNat? with
    | some na, some nb => return toString (na * nb)
    | _, _ => return s!"(* {a} {b})"
  if c.isAppOfArity ``HDiv.hDiv 6 || c.isAppOfArity ``Nat.div 2 then
    let aArg := if c.isAppOfArity ``HDiv.hDiv 6 then c.getArg! 4 else c.getArg! 0
    let bArg := if c.isAppOfArity ``HDiv.hDiv 6 then c.getArg! 5 else c.getArg! 1
    let a ← encNat aArg
    let b ← encNat bArg
    match b.toNat? with
    | some 0 => return "0"
    | some nb => return s!"(div {a} {nb})"
    | none => return s!"(ite (= {b} 0) 0 (div {a} {b}))"
  if c.isAppOfArity ``HMod.hMod 6 || c.isAppOfArity ``Nat.mod 2 then
    let aArg := if c.isAppOfArity ``HMod.hMod 6 then c.getArg! 4 else c.getArg! 0
    let bArg := if c.isAppOfArity ``HMod.hMod 6 then c.getArg! 5 else c.getArg! 1
    let a ← encNat aArg
    let b ← encNat bArg
    match b.toNat? with
    | some 0 => return a
    | some nb => return s!"(mod {a} {nb})"
    | none => return s!"(ite (= {b} 0) {a} (mod {a} {b}))"
  if c.isAppOfArity ``ite 5 then
    if let some sc ← encProp? (c.getArg! 1) then
      return s!"(ite {sc} {← encNat (c.getArg! 3)} {← encNat (c.getArg! 4)})"
  if let some (cond, tb, fb) := tryUnwrapDite c then
    if let some sc ← encProp? cond then
      return s!"(ite {sc} {← encNat tb} {← encNat fb})"
  freshSpVar c "Int" (nonNegInt := true)

private partial def encInt (e : Expr) : SpEncM String := do
  let c ← unfoldLetFVar e
  if c.isAppOfArity ``Int.ofNat 1 then
    return ← encNat (c.getArg! 0)
  if c.isAppOfArity ``Int.negOfNat 1 then
    let n ← encNat (c.getArg! 0)
    return s!"(- {n})"
  if c.isAppOfArity ``Int.negSucc 1 then
    let n ← encNat (c.getArg! 0)
    return s!"(- (+ {n} 1))"
  if c.isAppOfArity ``OfNat.ofNat 3 then
    if let some n := getLitNat? (c.getArg! 1) then
      return toString n
  if c.isAppOfArity ``Neg.neg 3 || c.isAppOfArity ``Int.neg 1 then
    let arg := if c.isAppOfArity ``Neg.neg 3 then c.getArg! 2 else c.getArg! 0
    return s!"(- {← encInt arg})"
  if c.isAppOfArity ``HAdd.hAdd 6 then
    return s!"(+ {← encInt (c.getArg! 4)} {← encInt (c.getArg! 5)})"
  if c.isAppOfArity ``HSub.hSub 6 then
    return s!"(- {← encInt (c.getArg! 4)} {← encInt (c.getArg! 5)})"
  if c.isAppOfArity ``HMul.hMul 6 then
    return s!"(* {← encInt (c.getArg! 4)} {← encInt (c.getArg! 5)})"
  if c.isAppOfArity ``BitVec.toInt 2 then
    if let some w := getLitNat? (← whnf (c.getArg! 0)) then
      if w > 0 then
        let sx ← encBv (c.getArg! 1) w
        return s!"(ite (< (bv2nat {sx}) {2 ^ (w - 1)}) (bv2nat {sx}) (- (bv2nat {sx}) {2 ^ w}))"
  if c.isAppOfArity ``ite 5 then
    if let some sc ← encProp? (c.getArg! 1) then
      return s!"(ite {sc} {← encInt (c.getArg! 3)} {← encInt (c.getArg! 4)})"
  freshSpVar c "Int" (nonNegInt := false)

private partial def encUInt (e : Expr) (uName : Name) (w : Nat) : SpEncM String := do
  let c ← unfoldLetFVar e
  if c.isAppOfArity ``OfNat.ofNat 3 then
    if let some n := getLitNat? (c.getArg! 1) then
      return bvLitSmt w n
  if c.isAppOfArity ``UInt8.ofNat 1 || c.isAppOfArity ``UInt16.ofNat 1 ||
     c.isAppOfArity ``UInt32.ofNat 1 || c.isAppOfArity ``UInt64.ofNat 1 then
    let sn ← encNat (c.getArg! 0)
    if let some n := sn.toNat? then return bvLitSmt w n
    return s!"((_ int2bv {w}) {sn})"
  if c.isAppOfArity ``UInt8.ofBitVec 1 || c.isAppOfArity ``UInt16.ofBitVec 1 ||
     c.isAppOfArity ``UInt32.ofBitVec 1 || c.isAppOfArity ``UInt64.ofBitVec 1 then
    return ← encBv (c.getArg! 0) w
  if c.isAppOfArity ``HAdd.hAdd 6 then
    return s!"(bvadd {← encUInt (c.getArg! 4) uName w} {← encUInt (c.getArg! 5) uName w})"
  if c.isAppOfArity ``HSub.hSub 6 then
    return s!"(bvsub {← encUInt (c.getArg! 4) uName w} {← encUInt (c.getArg! 5) uName w})"
  if c.isAppOfArity ``HMul.hMul 6 then
    return s!"(bvmul {← encUInt (c.getArg! 4) uName w} {← encUInt (c.getArg! 5) uName w})"
  if c.isAppOfArity ``HAnd.hAnd 6 then
    return s!"(bvand {← encUInt (c.getArg! 4) uName w} {← encUInt (c.getArg! 5) uName w})"
  if c.isAppOfArity ``HOr.hOr 6 then
    return s!"(bvor {← encUInt (c.getArg! 4) uName w} {← encUInt (c.getArg! 5) uName w})"
  if c.isAppOfArity ``HXor.hXor 6 then
    return s!"(bvxor {← encUInt (c.getArg! 4) uName w} {← encUInt (c.getArg! 5) uName w})"
  freshSpVar c s!"(_ BitVec {w})"

private partial def encBvShiftRhs (rhs : Expr) (w : Nat) : SpEncM String := do
  let ty ← whnf (← inferType rhs)
  if ty.isConstOf ``Nat then
    let sn ← encNat rhs
    if let some n := sn.toNat? then return bvLitSmt w n
    return s!"((_ int2bv {w}) {sn})"
  if let some rw ← getBitVecWidth? ty then
    let sr ← encBv rhs rw
    if rw == w then return sr
    if rw < w then return s!"((_ zero_extend {w - rw}) {sr})"
    return s!"((_ extract {w - 1} 0) {sr})"
  if let some (uName, rw) ← getUIntInfo? ty then
    let sr ← encUInt rhs uName rw
    if rw == w then return sr
    if rw < w then return s!"((_ zero_extend {w - rw}) {sr})"
    return s!"((_ extract {w - 1} 0) {sr})"
  freshSpVar rhs s!"(_ BitVec {w})"

private partial def encBv (e : Expr) (w : Nat) : SpEncM String := do
  let c ← unfoldLetFVar e
  if c.isAppOfArity ``OfNat.ofNat 3 then
    if let some n := getLitNat? (c.getArg! 1) then
      return bvLitSmt w n
  if c.isAppOfArity ``BitVec.ofNat 2 then
    let sn ← encNat (c.getArg! 1)
    if let some n := sn.toNat? then return bvLitSmt w n
    return s!"((_ int2bv {w}) {sn})"
  if c.isAppOfArity ``BitVec.ofNatLT 3 then
    let sn ← encNat (c.getArg! 1)
    if let some n := sn.toNat? then return bvLitSmt w n
    return s!"((_ int2bv {w}) {sn})"
  if c.isAppOfArity ``BitVec.ofInt 2 then
    let si ← encInt (c.getArg! 1)
    return s!"((_ int2bv {w}) {si})"
  if c.isAppOfArity ``UInt8.toBitVec 1 && w == 8 then
    return ← encUInt (c.getArg! 0) ``UInt8 8
  if c.isAppOfArity ``UInt16.toBitVec 1 && w == 16 then
    return ← encUInt (c.getArg! 0) ``UInt16 16
  if c.isAppOfArity ``UInt32.toBitVec 1 && w == 32 then
    return ← encUInt (c.getArg! 0) ``UInt32 32
  if c.isAppOfArity ``UInt64.toBitVec 1 && w == 64 then
    return ← encUInt (c.getArg! 0) ``UInt64 64
  if c.isAppOfArity ``HAdd.hAdd 6 then
    return s!"(bvadd {← encBv (c.getArg! 4) w} {← encBv (c.getArg! 5) w})"
  if c.isAppOfArity ``BitVec.add 3 then
    return s!"(bvadd {← encBv (c.getArg! 1) w} {← encBv (c.getArg! 2) w})"
  if c.isAppOfArity ``HSub.hSub 6 then
    return s!"(bvsub {← encBv (c.getArg! 4) w} {← encBv (c.getArg! 5) w})"
  if c.isAppOfArity ``BitVec.sub 3 then
    return s!"(bvsub {← encBv (c.getArg! 1) w} {← encBv (c.getArg! 2) w})"
  if c.isAppOfArity ``Neg.neg 3 then
    return s!"(bvneg {← encBv (c.getArg! 2) w})"
  if c.isAppOfArity ``BitVec.neg 2 then
    return s!"(bvneg {← encBv (c.getArg! 1) w})"
  if c.isAppOfArity ``HMul.hMul 6 then
    return s!"(bvmul {← encBv (c.getArg! 4) w} {← encBv (c.getArg! 5) w})"
  if c.isAppOfArity ``BitVec.mul 3 then
    return s!"(bvmul {← encBv (c.getArg! 1) w} {← encBv (c.getArg! 2) w})"
  if c.isAppOfArity ``HAnd.hAnd 6 then
    return s!"(bvand {← encBv (c.getArg! 4) w} {← encBv (c.getArg! 5) w})"
  if c.isAppOfArity ``BitVec.and 3 then
    return s!"(bvand {← encBv (c.getArg! 1) w} {← encBv (c.getArg! 2) w})"
  if c.isAppOfArity ``HOr.hOr 6 then
    return s!"(bvor {← encBv (c.getArg! 4) w} {← encBv (c.getArg! 5) w})"
  if c.isAppOfArity ``BitVec.or 3 then
    return s!"(bvor {← encBv (c.getArg! 1) w} {← encBv (c.getArg! 2) w})"
  if c.isAppOfArity ``HXor.hXor 6 then
    return s!"(bvxor {← encBv (c.getArg! 4) w} {← encBv (c.getArg! 5) w})"
  if c.isAppOfArity ``BitVec.xor 3 then
    return s!"(bvxor {← encBv (c.getArg! 1) w} {← encBv (c.getArg! 2) w})"
  if c.isAppOfArity ``Complement.complement 3 then
    return s!"(bvnot {← encBv (c.getArg! 2) w})"
  if c.isAppOfArity ``BitVec.not 2 then
    return s!"(bvnot {← encBv (c.getArg! 1) w})"
  if c.isAppOfArity ``HShiftLeft.hShiftLeft 6 then
    return s!"(bvshl {← encBv (c.getArg! 4) w} {← encBvShiftRhs (c.getArg! 5) w})"
  if c.isAppOfArity ``BitVec.shiftLeft 3 then
    return s!"(bvshl {← encBv (c.getArg! 1) w} {← encBvShiftRhs (c.getArg! 2) w})"
  if c.isAppOfArity ``HShiftRight.hShiftRight 6 then
    return s!"(bvlshr {← encBv (c.getArg! 4) w} {← encBvShiftRhs (c.getArg! 5) w})"
  if c.isAppOfArity ``BitVec.ushiftRight 3 then
    return s!"(bvlshr {← encBv (c.getArg! 1) w} {← encBvShiftRhs (c.getArg! 2) w})"
  if c.isAppOfArity ``BitVec.sshiftRight 3 || c.isAppOfArity ``BitVec.sshiftRight' 4 then
    let lhs := if c.isAppOfArity ``BitVec.sshiftRight 3 then c.getArg! 1 else c.getArg! 2
    let rhs := if c.isAppOfArity ``BitVec.sshiftRight 3 then c.getArg! 2 else c.getArg! 3
    return s!"(bvashr {← encBv lhs w} {← encBvShiftRhs rhs w})"
  if c.isAppOfArity ``BitVec.zeroExtend 3 || c.isAppOfArity ``BitVec.setWidth 3 ||
     c.isAppOfArity ``BitVec.truncate 3 then
    if let some srcW := getLitNat? (← whnf (c.getArg! 0)) then
      if srcW > 0 then
        let sx ← encBv (c.getArg! 2) srcW
        if w == srcW then return sx
        if w > srcW then return s!"((_ zero_extend {w - srcW}) {sx})"
        return s!"((_ extract {w - 1} 0) {sx})"
  if c.isAppOfArity ``BitVec.signExtend 3 then
    if let some srcW := getLitNat? (← whnf (c.getArg! 0)) then
      if srcW > 0 then
        let sx ← encBv (c.getArg! 2) srcW
        if w == srcW then return sx
        if w > srcW then return s!"((_ sign_extend {w - srcW}) {sx})"
        return s!"((_ extract {w - 1} 0) {sx})"
  if c.isAppOfArity ``BitVec.extractLsb' 4 then
    if let (some srcW, some lo, some len) :=
        (getLitNat? (← whnf (c.getArg! 0)),
         getLitNat? (← whnf (c.getArg! 1)),
         getLitNat? (← whnf (c.getArg! 2))) then
      if srcW > 0 && len == w && lo + len ≤ srcW then
        let sx ← encBv (c.getArg! 3) srcW
        return s!"((_ extract {lo + len - 1} {lo}) {sx})"
  if c.isAppOfArity ``ite 5 then
    if let some sc ← encProp? (c.getArg! 1) then
      return s!"(ite {sc} {← encBv (c.getArg! 3) w} {← encBv (c.getArg! 4) w})"
  if let some (cond, tb, fb) := tryUnwrapDite c then
    if let some sc ← encProp? cond then
      return s!"(ite {sc} {← encBv tb w} {← encBv fb w})"
  freshSpVar c s!"(_ BitVec {w})"

private partial def encEq? (ty a b : Expr) : SpEncM (Option String) := do
  let ty ← whnf ty
  if ty.isConstOf ``Nat then
    return some s!"(= {← encNat a} {← encNat b})"
  if ty.isConstOf ``Int then
    return some s!"(= {← encInt a} {← encInt b})"
  if let some w ← getBitVecWidth? ty then
    return some s!"(= {← encBv a w} {← encBv b w})"
  if let some (uName, w) ← getUIntInfo? ty then
    return some s!"(= {← encUInt a uName w} {← encUInt b uName w})"
  if ty == listBv8Ty || (← isDefEq ty listBv8Ty) then
    -- Polarity-sound encoding: abstract `a = b` as a fresh Bool var `eq_ab` with
    -- one-way top-level implication `eq_ab => len(a) = len(b)`, so negations
    -- (`a ≠ b` / `¬(a = b)`) never assert `len(a) ≠ len(b)`.
    let a' ← unfoldLetFVar a
    let b' ← unfoldLetFVar b
    let eqExpr := mkApp3 (mkConst ``Eq [Level.one]) listBv8Ty a' b'
    let eqVar ← freshBoolVar eqExpr
    if !(← get).listEqBoolVars.contains eqVar then
      let lenA ← encByteListLen a'
      let lenB ← encByteListLen b'
      modify fun (st : SpEncState) => {
        st with
        listEqBoolVars := st.listEqBoolVars.insert eqVar
        asserts := st.asserts.push s!"(=> {eqVar} (= {lenA} {lenB}))"
      }
    return some eqVar
  return none

private partial def encProp? (e : Expr) : SpEncM (Option String) := do
  let c ← unfoldLetFVar e
  if c.isConstOf ``True then return some "true"
  if c.isConstOf ``False then return some "false"
  if c.isAppOfArity ``Not 1 then
    let some s ← encProp? (c.getArg! 0) | return none
    return some s!"(not {s})"
  if c.isAppOfArity ``And 2 then
    -- Strict: dropping either conjunct is unsound under negation / `Iff` / `ite`.
    -- Top-level positive conjunctions are flattened in `planSpatialChunks`.
    let some a ← encProp? (c.getArg! 0) | return none
    let some b ← encProp? (c.getArg! 1) | return none
    return some s!"(and {a} {b})"
  if c.isAppOfArity ``Or 2 then
    let some a ← encProp? (c.getArg! 0) | return none
    let some b ← encProp? (c.getArg! 1) | return none
    return some s!"(or {a} {b})"
  if c.isAppOfArity ``Iff 2 then
    let some a ← encProp? (c.getArg! 0) | return none
    let some b ← encProp? (c.getArg! 1) | return none
    return some s!"(= {a} {b})"
  if c.isAppOfArity ``Eq 3 then
    return ← encEq? (c.getArg! 0) (c.getArg! 1) (c.getArg! 2)
  if c.isAppOfArity ``Ne 3 then
    let some s ← encEq? (c.getArg! 0) (c.getArg! 1) (c.getArg! 2) | return none
    return some s!"(not {s})"
  if c.isAppOfArity ``LE.le 4 then
    let ty ← whnf (c.getArg! 0)
    let a := c.getArg! 2; let b := c.getArg! 3
    if ty.isConstOf ``Nat then return some s!"(<= {← encNat a} {← encNat b})"
    if ty.isConstOf ``Int then return some s!"(<= {← encInt a} {← encInt b})"
    if let some w ← getBitVecWidth? ty then
      return some s!"(bvule {← encBv a w} {← encBv b w})"
    if let some (uName, w) ← getUIntInfo? ty then
      return some s!"(bvule {← encUInt a uName w} {← encUInt b uName w})"
  if c.isAppOfArity ``LT.lt 4 then
    let ty ← whnf (c.getArg! 0)
    let a := c.getArg! 2; let b := c.getArg! 3
    if ty.isConstOf ``Nat then return some s!"(< {← encNat a} {← encNat b})"
    if ty.isConstOf ``Int then return some s!"(< {← encInt a} {← encInt b})"
    if let some w ← getBitVecWidth? ty then
      return some s!"(bvult {← encBv a w} {← encBv b w})"
    if let some (uName, w) ← getUIntInfo? ty then
      return some s!"(bvult {← encUInt a uName w} {← encUInt b uName w})"
  if c.isAppOfArity ``GE.ge 4 then
    let ty ← whnf (c.getArg! 0)
    let a := c.getArg! 2; let b := c.getArg! 3
    if ty.isConstOf ``Nat then return some s!"(<= {← encNat b} {← encNat a})"
    if ty.isConstOf ``Int then return some s!"(<= {← encInt b} {← encInt a})"
    if let some w ← getBitVecWidth? ty then
      return some s!"(bvule {← encBv b w} {← encBv a w})"
    if let some (uName, w) ← getUIntInfo? ty then
      return some s!"(bvule {← encUInt b uName w} {← encUInt a uName w})"
  if c.isAppOfArity ``GT.gt 4 then
    let ty ← whnf (c.getArg! 0)
    let a := c.getArg! 2; let b := c.getArg! 3
    if ty.isConstOf ``Nat then return some s!"(< {← encNat b} {← encNat a})"
    if ty.isConstOf ``Int then return some s!"(< {← encInt b} {← encInt a})"
    if let some w ← getBitVecWidth? ty then
      return some s!"(bvult {← encBv b w} {← encBv a w})"
    if let some (uName, w) ← getUIntInfo? ty then
      return some s!"(bvult {← encUInt b uName w} {← encUInt a uName w})"
  return none

end

/-! ## 5. `bv-smt --plan-spatial` Invoker & JSON Parser -/

private def parseSpatialPlan (j : Json) : Except String SpatialPlan := do
  let targetIdx ← (← j.getObjVal? "target_idx").getNat?
  let slotsJson ← (← j.getObjVal? "src_slots").getArr?
  let mut srcSlots : Array Nat := #[]
  for s in slotsJson do
    srcSlots := srcSlots.push (← s.getNat?)
  let relOff ← match (← j.getObjVal? "rel_offset_const") with
    | .null => Pure.pure none
    | other => Pure.pure (some (← other.getNat?))
  let exactMatch ← (← j.getObjVal? "exact_match").getBool?
  let prefixZero ← (← j.getObjVal? "prefix_zero").getBool?
  let suffixZero ← (← j.getObjVal? "suffix_zero").getBool?
  return { targetIdx, srcSlots, relOffsetConst := relOff, exactMatch, prefixZero, suffixZero }

private def parseSpatialResponse (stdout : String) : Except String (Array SpatialPlan) := do
  let j ← Json.parse stdout
  let arr ← (← j.getObjVal? "plans").getArr?
  arr.mapM parseSpatialPlan

private partial def flattenTopAnd (e : Expr) : MetaM (Array Expr) := do
  let c ← unfoldLetFVar e
  if c.isAppOfArity ``And 2 then
    let a ← flattenTopAnd (c.getArg! 0)
    let b ← flattenTopAnd (c.getArg! 1)
    return a ++ b
  return #[c]

private def hasHeartbeatHeadroom (minHB : Nat) : MetaM Bool := do
  let curr ← IO.getNumHeartbeats
  let ctx0 ← readThe Lean.Core.Context
  let outerMax := ctx0.toCold.maxHeartbeats
  if outerMax == 0 then
    return true
  let outerInit := ctx0.toCold.initHeartbeats
  let used := curr - outerInit
  return used + minHB * 1000 < outerMax

/-- Query `bv-smt --plan-spatial` for matching, carving, and multi-chunk coalescing plans
    connecting `lhs` chunks to `targets`. Returns `#[]` if disabled, empty, low on remaining
    declaration heartbeats, or on solver failure. -/
def planSpatialChunks (lhs : Array SpatialChunk) (targets : Array SpatialChunk) :
    MetaM (Array SpatialPlan) := do
  let opts ← getOptions
  if !proofLib.sep.useSpatialPlanner.get opts || lhs.isEmpty || targets.isEmpty then
    return #[]
  if !(← hasHeartbeatHeadroom 35000) then
    return #[]
  let timeoutMs := proofLib.sep.spatialTimeoutMs.get opts
  let bin? : Option System.FilePath ← try
    let b ← ProofLib.BV.BvSmt.findBvSmt
    Pure.pure (some b)
  catch _ =>
    Pure.pure none
  let some bin := bin? | return #[]

  let runEnc : SpEncM (Array Json × Array Json) := do
    let mut lhsJson : Array Json := #[]
    for c in lhs do
      let baseS ← encBv (← instantiateMVars c.base) 64
      let lenS ← encNat (← instantiateMVars c.len)
      lhsJson := lhsJson.push (Json.mkObj [
        ("slot", Json.num c.slot),
        ("base", Json.str baseS),
        ("len", Json.str lenS),
        ("kind", Json.str c.kind.toWire),
        ("frac", Json.str c.fracTag)
      ])
    let mut tgtJson : Array Json := #[]
    for t in targets do
      let baseS ← encBv (← instantiateMVars t.base) 64
      let lenS ← encNat (← instantiateMVars t.len)
      tgtJson := tgtJson.push (Json.mkObj [
        ("target_idx", Json.num t.slot),
        ("base", Json.str baseS),
        ("len", Json.str lenS),
        ("kind", Json.str t.kind.toWire),
        ("frac", Json.str t.fracTag)
      ])
    -- Encode relevant local arithmetic / BV hypotheses, flattening top-level
    -- positive conjunctions so supported conjuncts are extracted even alongside
    -- opaque predicates.
    for ldecl in (← getLCtx) do
      if ldecl.isAuxDecl || ldecl.isImplementationDetail then continue
      let ty ← instantiateMVars ldecl.type
      if ty.hasExprMVar then continue
      if !(← isProp ty) then continue
      for conj in (← flattenTopAnd ty) do
        if let some s ← encProp? conj then
          if s != "true" then
            modify fun (st : SpEncState) => { st with asserts := st.asserts.push s }
    return (lhsJson, tgtJson)

  let ((lhsJson, tgtJson), st) ← runEnc.run {}
  let mut ctxLines : Array String := #["(set-logic ALL)"]
  for d in st.decls do
    ctxLines := ctxLines.push d
  for a in st.asserts do
    ctxLines := ctxLines.push s!"(assert {a})"
  let smtCtx := "\n".intercalate ctxLines.toList
  let reqJson := Json.mkObj [
    ("smt_context", Json.str smtCtx),
    ("lhs", Json.arr lhsJson),
    ("targets", Json.arr tgtJson),
    ("timeout_ms", Json.num timeoutMs)
  ]
  let reqStr := reqJson.compress
  let trace := proofLib.sep.spatialTrace.get opts
  if trace then
    logInfo m!"[spatial-planner] request ({lhs.size} lhs, {targets.size} targets):\n{reqStr}"

  let stdout? : Option String ← try
    let child ← IO.Process.spawn {
      cmd := bin.toString
      args := #["--plan-spatial", "--timeout-ms", toString timeoutMs]
      stdin := .piped
      stdout := .piped
      stderr := .piped
    }
    let child ← do
      let (stdin, child) ← child.takeStdin
      stdin.putStr reqStr
      stdin.flush
      Pure.pure child
    let stdout ← child.stdout.readToEnd
    let _stderr ← child.stderr.readToEnd
    let exitCode ← child.wait
    if exitCode == 0 then Pure.pure (some stdout) else Pure.pure none
  catch _ =>
    Pure.pure none

  let some stdout := stdout? | return #[]
  match parseSpatialResponse stdout with
  | .ok plans =>
    if trace then
      logInfo m!"[spatial-planner] plans: {repr plans}"
    return plans
  | .error err =>
    if trace then
      logInfo m!"[spatial-planner] JSON parse error: {err}"
    return #[]

/-! ## 6. Fast Kernel-Checked Side-Condition & Byte-List Equality Provers -/

private def runWithHeartbeats? {α : Type} (maxHB : Nat) (k : MetaM (Option α)) : MetaM (Option α) := do
  let s ← saveState
  let msgs ← Core.getMessageLog
  let prevErrCount : Nat := msgs.toList.foldl (fun acc m => if m.severity == .error then acc + 1 else acc) 0
  let curr ← IO.getNumHeartbeats
  let ctx0 ← readThe Lean.Core.Context
  let outerMax := ctx0.toCold.maxHeartbeats
  let outerInit := ctx0.toCold.initHeartbeats
  if outerMax > 0 && curr - outerInit ≥ outerMax then
    return none
  let localLim := maxHB * 1000
  let rem := if outerMax == 0 then localLim else outerMax - (curr - outerInit)
  let cappedLocally := outerMax == 0 || localLim < rem
  let cap := Nat.min rem localLim
  if cap == 0 then
    return none
  MonadRuntimeException.tryCatchRuntimeEx
    (do
      let res? ← withTheReader Lean.Core.Context
        (fun ctx => { ctx with toCold := { ctx.toCold with initHeartbeats := curr, maxHeartbeats := cap } })
        (try k catch _ => return none)
      let curMsgs ← Core.getMessageLog
      let curErrCount : Nat := curMsgs.toList.foldl (fun acc m => if m.severity == .error then acc + 1 else acc) 0
      if curErrCount > prevErrCount then
        restoreState s
        Core.setMessageLog msgs
        return none
      match res? with
      | some v => return some v
      | none =>
        restoreState s
        Core.setMessageLog msgs
        return none)
    (fun ex => do
      restoreState s
      Core.setMessageLog msgs
      if ex.isInterrupt then
        throw ex
      if ex.isMaxHeartbeat && !cappedLocally then
        throw ex
      return none)

private def lightLenSimpLemmas : Array Name := #[
  ``List.length_append, ``List.length_take, ``List.length_drop,
  ``List.length_replicate, ``List.length_cons, ``List.length_nil,
  ``byteLen_leBytes16, ``byteLen_leBytes32, ``byteLen_leBytes64, ``byteLen_leBytes128,
  ``Carbon.Pure.leBytes16_length, ``Carbon.Pure.leBytes32_length,
  ``Carbon.Pure.leBytes64_length, ``Carbon.Pure.leBytes128_length,
  ``Carbon.Pure.readSlice_length,
  ``Nat.add_zero, ``Nat.zero_add, ``Nat.sub_zero,
  ``BitVec.add_zero, ``BitVec.zero_add
]

private def runLightLenSimp (g : MVarId) : MetaM (Option MVarId) := do
  let env ← getEnv
  let mut st : SimpTheorems := {}
  for nm in lightLenSimpLemmas do
    if env.contains nm then
      try st ← st.addConst nm catch _ => Pure.pure ()
  let ctx ← Simp.mkContext { maxSteps := 4000, failIfUnchanged := false }
    (simpTheorems := #[st]) (congrTheorems := ← getSimpCongrTheorems)
  let (res?, _) ← simpGoal g ctx (simplifyTarget := true)
  return res?.map (·.2)

private def tryTacticClose (g : MVarId) (maxHB : Nat) (tac : TacticM Unit) : MetaM Bool := do
  let res? ← runWithHeartbeats? maxHB do
    let rem ← Term.TermElabM.run' (Tactic.run g (Tactic.withoutRecover tac))
    if rem.isEmpty then
      let val ← instantiateMVars (mkMVar g)
      if val.hasSorry || val.hasExprMVar then return none
      return some ()
    else
      return none
  return res?.isSome

private def tryAssumptionClose (g : MVarId) : MetaM Bool := do
  let s ← saveState
  if (← g.assumptionCore) then
    return true
  restoreState s
  return false

/-- Fast kernel-checked prover for spatial address equalities and length/interval bounds:
    1. `rfl` / `assumption` / closed `decide +kernel`
    2. Light byte-length normalization + `omega`
    3. `bv_solve_fast` (purely in-Lean Tiers 0–4)
    4. `ProofLib.BV.BvSmt.bvSmtGoal` (bounded to ≤ 1000 ms, strictly zero-TCB). -/
def proveSpatialBvProp? (prop : Expr) : MetaM (Option Expr) := do
  let prop ← instantiateMVars prop
  if prop.hasExprMVar then
    return none
  let s ← saveState
  let m ← mkFreshExprSyntheticOpaqueMVar prop
  let g0 := m.mvarId!
  -- Tier 0: `rfl` / `assumption` / closed ground `decide +kernel`
  let c0 := prop.cleanupAnnotations
  if c0.isAppOfArity ``Eq 3 then
    let lhs := c0.getArg! 1
    let rhs := c0.getArg! 2
    if lhs == rhs then
      g0.assign (mkApp2 (mkConst ``Eq.refl [Level.one]) (c0.getArg! 0) lhs)
      return some (← instantiateMVars m)
    let sEq ← saveState
    if (← withReducibleAndInstances <| isDefEq lhs rhs) then
      g0.assign (mkApp2 (mkConst ``Eq.refl [Level.one]) (c0.getArg! 0) lhs)
      return some (← instantiateMVars m)
    restoreState sEq
  if (← tryAssumptionClose g0) then
    return some (← instantiateMVars m)
  if !prop.hasFVar then
    if (← tryTacticClose g0 5000 (evalTactic (← `(tactic| decide +kernel)))) then
      return some (← instantiateMVars m)
  -- Light byte-length normalization (non-destructive if it makes no progress)
  let g ← match (← runWithHeartbeats? 4000 do Pure.pure (some (← runLightLenSimp g0))) with
    | some none => return some (← instantiateMVars m)
    | some (some g') => Pure.pure g'
    | none => Pure.pure g0
  -- Tier 1: `omega`
  if (← tryTacticClose g 15000 (evalTactic (← `(tactic| omega)))) then
    return some (← instantiateMVars m)
  -- Tier 2: `bv_solve_fast` (Tiers 0–4, purely in Lean)
  if (← hasHeartbeatHeadroom 25000) then
    if (← tryTacticClose g 20000 (Carbon.BV.bvSolveCore (useSat := false))) then
      return some (← instantiateMVars m)
  -- Tier 3: bounded `bvSmtGoal` (≤ 1000 ms)
  if (← hasHeartbeatHeadroom 35000) then
    let opts ← getOptions
    let capMs := Nat.min (proofLib.sep.spatialTimeoutMs.get opts) 1000
    let smtOk? ← runWithHeartbeats? 60000 do
      ProofLib.BV.BvSmt.bvSmtGoal g (timeoutMsOverride? := some capMs)
      if ← g.isAssigned then return some () else return none
    if smtOk?.isSome then
      return some (← instantiateMVars m)
  restoreState s
  return none

/-- Fast-only side-condition prover for `simp` dischargers (no `bv_solve_fast` or `bv_smt`),
    avoiding exponential heartbeat spend when `simp` speculatively tests inapplicable rules. -/
private def proveSpatialBvPropFast? (prop : Expr) : MetaM (Option Expr) := do
  let prop ← instantiateMVars prop
  if prop.hasExprMVar then
    return none
  let s ← saveState
  let m ← mkFreshExprSyntheticOpaqueMVar prop
  let g0 := m.mvarId!
  let c0 := prop.cleanupAnnotations
  if c0.isAppOfArity ``Eq 3 then
    let lhs := c0.getArg! 1
    let rhs := c0.getArg! 2
    if lhs == rhs then
      g0.assign (mkApp2 (mkConst ``Eq.refl [Level.one]) (c0.getArg! 0) lhs)
      return some (← instantiateMVars m)
    let sEq ← saveState
    if (← withReducibleAndInstances <| isDefEq lhs rhs) then
      g0.assign (mkApp2 (mkConst ``Eq.refl [Level.one]) (c0.getArg! 0) lhs)
      return some (← instantiateMVars m)
    restoreState sEq
  if (← tryAssumptionClose g0) then
    return some (← instantiateMVars m)
  let g ← match (← runWithHeartbeats? 4000 do Pure.pure (some (← runLightLenSimp g0))) with
    | some none => return some (← instantiateMVars m)
    | some (some g') => Pure.pure g'
    | none => Pure.pure g0
  if (← tryTacticClose g 10000 (evalTactic (← `(tactic| omega)))) then
    return some (← instantiateMVars m)
  restoreState s
  return none

/-- Check whether `prop` is an arithmetic / `BitVec` / `Nat` / `Int` / `UInt*` comparison or
    equality formula suitable for the bounded `bvSmtGoal` fallback. -/
private partial def isSpatialArithProp (e : Expr) : MetaM Bool := do
  let c := e.cleanupAnnotations
  if c.isAppOfArity ``Not 1 then
    return ← isSpatialArithProp (c.getArg! 0)
  if c.isAppOfArity ``And 2 || c.isAppOfArity ``Or 2 || c.isAppOfArity ``Iff 2 then
    return (← isSpatialArithProp (c.getArg! 0)) && (← isSpatialArithProp (c.getArg! 1))
  if c.isAppOfArity ``Eq 3 || c.isAppOfArity ``Ne 3 then
    let ty ← whnf (c.getArg! 0)
    if ty.isConstOf ``Nat || ty.isConstOf ``Int then return true
    if (← getBitVecWidth? ty).isSome then return true
    if (← getUIntInfo? ty).isSome then return true
    return false
  if c.isAppOfArity ``LE.le 4 || c.isAppOfArity ``LT.lt 4 ||
     c.isAppOfArity ``GE.ge 4 || c.isAppOfArity ``GT.gt 4 then
    let ty ← whnf (c.getArg! 0)
    if ty.isConstOf ``Nat || ty.isConstOf ``Int then return true
    if (← getBitVecWidth? ty).isSome then return true
    if (← getUIntInfo? ty).isSome then return true
    return false
  return false

/-- Bounded `bvSmtGoal` fallback for `tryCloseSideObligationFallback` on `BitVec`/`Nat`/`Int`
    address and length-bound side obligations when `omega` fails. -/
def tryCloseSpatialArithGoal (g : MVarId) : MetaM Bool := do
  if !proofLib.sep.useSpatialPlanner.get (← getOptions) then
    return false
  if !(← hasHeartbeatHeadroom 35000) then
    return false
  g.withContext do
    let tgt ← instantiateMVars (← g.getType)
    if tgt.hasExprMVar then return false
    if !(← isSpatialArithProp tgt) then return false
    if let some prf ← proveSpatialBvProp? tgt then
      g.assign prf
      return true
    return false

/-- Unwrap `Carbon.Pure.readSlice bs off len` or `(bs.drop off).take len` into `(bs, off, len)`. -/
private def asByteSliceWindow? (e : Expr) : Option (Expr × Expr × Expr) :=
  let c := e.cleanupAnnotations
  if c.isAppOfArity ``Carbon.Pure.readSlice 3 then
    some (c.getArg! 0, c.getArg! 1, c.getArg! 2)
  else if c.isAppOfArity ``List.take 3 then
    let len := c.getArg! 1
    let inner := (c.getArg! 2).cleanupAnnotations
    if inner.isAppOfArity ``List.drop 3 then
      some (inner.getArg! 2, inner.getArg! 1, len)
    else none
  else none

/-- Extract a user-written offset hint from a target byte-slice expression (e.g.
    `Carbon.Pure.readSlice bs off len` or `(bs.drop off).take len` or `bs.drop off`). -/
def extractSliceOffsetHint? (bsR : Expr) : Option Expr :=
  let c := bsR.cleanupAnnotations
  if c.isAppOfArity ``Carbon.Pure.readSlice 3 then
    some (c.getArg! 1)
  else if c.isAppOfArity ``List.take 3 then
    let inner := (c.getArg! 2).cleanupAnnotations
    if inner.isAppOfArity ``List.drop 3 then
      some (inner.getArg! 1)
    else none
  else if c.isAppOfArity ``List.drop 3 then
    some (c.getArg! 1)
  else none

/-- Extract a user-written length hint from a target byte-slice expression (e.g.
    `Carbon.Pure.readSlice bs off len` or `List.take len _`). -/
def extractSliceLenHint? (bsR : Expr) : Option Expr :=
  let c := bsR.cleanupAnnotations
  if c.isAppOfArity ``Carbon.Pure.readSlice 3 then
    some (c.getArg! 2)
  else if c.isAppOfArity ``List.take 3 then
    let l := c.getArg! 1
    if l.cleanupAnnotations.isMVar then none else some l
  else none

/-- Prove `lhsBs = rhsBs : List (BitVec 8)` using fast `isDefEq`, offset/length congruence via
    `proveSpatialBvProp?`, and bounded list-append/take/drop simplification. -/
def proveSpatialByteListEq? (lhsBs rhsBs : Expr) : MetaM (Option Expr) := do
  let lhsBs ← instantiateMVars lhsBs
  let rhsBs ← instantiateMVars rhsBs
  if lhsBs.hasExprMVar || rhsBs.hasExprMVar then
    return none
  let eqTy ← mkEq lhsBs rhsBs
  if lhsBs == rhsBs then
    return some (mkApp2 (mkConst ``Eq.refl [Level.one]) listBv8Ty lhsBs)
  let s0 ← saveState
  if (← withReducibleAndInstances <| isDefEq lhsBs rhsBs) then
    return some (← mkExpectedTypeHint (mkApp2 (mkConst ``Eq.refl [Level.one]) listBv8Ty lhsBs) eqTy)
  restoreState s0
  -- Window congruence: `(bs.drop o1).take l1 = (bs.drop o2).take l2` (including `readSlice`).
  if let (some (b1, o1, l1), some (b2, o2, l2)) :=
      (asByteSliceWindow? lhsBs, asByteSliceWindow? rhsBs) then
    let sW ← saveState
    if (← withReducibleAndInstances <| isDefEq b1 b2) then
      if let some ho ← proveSpatialBvProp? (mkNatEqExpr o1 o2) then
        if let some hl ← proveSpatialBvProp? (mkNatEqExpr l1 l2) then
          let hCore := mkAppN (mkConst ``spatial_readSlice_congr) #[b1, o1, o2, l1, l2, ho, hl]
          if (← isDefEq (← inferType hCore) eqTy) then
            return some (← mkExpectedTypeHint hCore eqTy)
    restoreState sW
  -- Bounded `simp` over append/take/drop/readSlice with fast-only `proveSpatialBvPropFast?` discharger.
  let sSimp ← saveState
  let res? ← runWithHeartbeats? 25000 do
    let m ← mkFreshExprSyntheticOpaqueMVar eqTy
    let env ← getEnv
    let mut st : SimpTheorems := {}
    for nm in #[
      ``List.append_assoc, ``List.nil_append, ``List.append_nil, ``List.cons_append,
      ``List.take_append_of_le_length, ``List.drop_append_of_le_length,
      ``List.take_append, ``List.drop_append,
      ``List.take_of_length_le, ``List.drop_of_length_le,
      ``List.take_zero, ``List.drop_zero,
      ``List.take_length, ``List.drop_length,
      ``List.take_take, ``List.drop_drop,
      ``List.length_append, ``List.length_take, ``List.length_drop,
      ``List.length_replicate, ``List.length_cons, ``List.length_nil,
      ``byteLen_leBytes16, ``byteLen_leBytes32, ``byteLen_leBytes64, ``byteLen_leBytes128,
      ``Carbon.Pure.leBytes16_length, ``Carbon.Pure.leBytes32_length,
      ``Carbon.Pure.leBytes64_length, ``Carbon.Pure.leBytes128_length
    ] do
      if env.contains nm then
        try st ← st.addConst nm catch _ => Pure.pure ()
    try st ← st.addDeclToUnfold ``Carbon.Pure.readSlice catch _ => Pure.pure ()
    let ctx ← Simp.mkContext { maxSteps := 4000, failIfUnchanged := false }
      (simpTheorems := #[st]) (congrTheorems := ← getSimpCongrTheorems)
    let discharger : Simp.Discharge := fun prop => do
      proveSpatialBvPropFast? prop
    let (r?, _) ← simpGoal m.mvarId! ctx (discharge? := some discharger)
    match r? with
    | none => return some (← instantiateMVars m)
    | some (_, g') =>
      let g'Ty := (← instantiateMVars (← g'.getType)).cleanupAnnotations
      if g'Ty.isAppOfArity ``Eq 3 then
        let sRfl ← saveState
        if (← withReducibleAndInstances <| isDefEq (g'Ty.getArg! 1) (g'Ty.getArg! 2)) then
          g'.assign (mkApp2 (mkConst ``Eq.refl [Level.one]) (g'Ty.getArg! 0) (g'Ty.getArg! 1))
          return some (← instantiateMVars m)
        restoreState sRfl
      if (← tryAssumptionClose g') then
        return some (← instantiateMVars m)
      return none
  if res?.isSome then
    return res?
  restoreState sSimp
  return none

/-! ## 7. Kernel-Checked Offset Resolution, Multi-Chunk Coalescing, & Carving Builders -/

/-- Resolve `(relOffExpr, relOffNat?, isZeroOff, hAddr)` from a `SpatialPlan`.
    When `isZeroOff` is `true`, `hAddr : mergedBase = dstBase`.
    Otherwise `hAddr : mergedBase + BitVec.ofNat 64 relOffExpr = dstBase`. -/
def resolvePlanOffset? (mergedBase dstBase : Expr) (plan : SpatialPlan)
    (hintBs? : Option Expr := none) : MetaM (Option (Expr × Option Nat × Bool × Expr)) := do
  -- 1. Zero offset
  if plan.prefixZero || plan.relOffsetConst == some 0 then
    if let some hEq ← proveSpatialBvProp? (mkBv64EqExpr mergedBase dstBase) then
      return some (mkNatLit 0, some 0, true, hEq)
  -- 2. Positive constant offset
  if let some k := plan.relOffsetConst then
    if k > 0 then
      let kE := mkNatLit k
      let lhs := mkBv64AddExpr mergedBase (mkBv64OfNatExpr kE)
      if let some hAddr ← proveSpatialBvProp? (mkBv64EqExpr lhs dstBase) then
        return some (kE, some k, false, hAddr)
  -- 3. Symbolic offset: prefer user-written slice offset hint when provably valid
  if let some hintBs := hintBs? then
    if let some offHint := extractSliceOffsetHint? hintBs then
      let lhs := mkBv64AddExpr mergedBase (mkBv64OfNatExpr offHint)
      if let some hAddr ← proveSpatialBvProp? (mkBv64EqExpr lhs dstBase) then
        return some (offHint, getLitNat? offHint, false, hAddr)
  -- 4. Clean `d.toNat` if `dstBase` is syntactically `mergedBase + d`
  let dc := dstBase.cleanupAnnotations
  if dc.isAppOfArity ``HAdd.hAdd 6 then
    let a := dc.getArg! 4; let b := dc.getArg! 5
    if a == mergedBase then
      let offE := mkApp2 (mkConst ``BitVec.toNat) (mkNatLit 64) b
      let lhs := mkBv64AddExpr mergedBase (mkBv64OfNatExpr offE)
      if let some hAddr ← proveSpatialBvProp? (mkBv64EqExpr lhs dstBase) then
        return some (offE, none, false, hAddr)
    else if b == mergedBase then
      let offE := mkApp2 (mkConst ``BitVec.toNat) (mkNatLit 64) a
      let lhs := mkBv64AddExpr mergedBase (mkBv64OfNatExpr offE)
      if let some hAddr ← proveSpatialBvProp? (mkBv64EqExpr lhs dstBase) then
        return some (offE, none, false, hAddr)
  -- 5. Universal canonical symbolic offset `(dstBase - mergedBase).toNat` (O(1) proof)
  let offE := mkBv64SubToNatExpr dstBase mergedBase
  let hAddr := mkApp2 (mkConst ``bv64_add_ofNat_sub_toNat) mergedBase dstBase
  return some (offE, none, false, hAddr)

/-- Kernel-checked multi-chunk coalescing of `k ≥ 1` adjacent `ptsTo` / `ptsToU*` atoms
    `(origAtom, addr, dq, bs)`. Returns `(P_chain, base0, dq0, mergedBs, hCoal)` where
    `P_chain` is left-associated `((a_0 ∗ a_1) ∗ ...)` and
    `hCoal : P_chain ⊢ ptsTo base0 dq0 mergedBs`. -/
def coalescePtsToChain? (chunks : Array (Expr × Expr × Expr × Expr)) :
    MetaM (Option (Expr × Expr × Expr × Expr × Expr)) := do
  if chunks.isEmpty then return none
  let (orig0, base0, dq0, bs0) := chunks[0]!
  let pts0 := mkApp3 (mkConst ``ptsTo) base0 dq0 bs0
  let s0 ← saveState
  let heq0 ← try
    mkExpectedTypeHint (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``SepProp) pts0)
      (← mkEq orig0 pts0)
  catch _ =>
    restoreState s0
    return none
  let mut curP := orig0
  let mut curBs := bs0
  let mut hCur := mkApp3 (mkConst ``Entails.of_eq) orig0 pts0 heq0
  for i in [1 : chunks.size] do
    let (origI, addrI, dqI, bsI) := chunks[i]!
    let ptsI := mkApp3 (mkConst ``ptsTo) addrI dqI bsI
    let sI ← saveState
    let heqI ← try
      mkExpectedTypeHint (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``SepProp) ptsI)
        (← mkEq origI ptsI)
    catch _ =>
      restoreState sI
      return none
    let hdq? ← (do
      let sDq ← saveState
      if (← withReducibleAndInstances <| isDefEq dqI dq0) then
        return some (← mkExpectedTypeHint
          (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Dfrac) dq0) (← mkEq dqI dq0))
      restoreState sDq
      return none)
    let some hdq := hdq? | return none
    let adjProp := mkBv64EqExpr (mkBv64AddExpr base0 (mkBv64OfNatExpr (mkByteListLenExpr curBs))) addrI
    let some hadj ← proveSpatialBvProp? adjProp | return none
    hCur := mkAppN (mkConst ``ptsTo_coalesce_step_eq)
      #[curP, origI, base0, addrI, dq0, dqI, curBs, bsI, hCur, heqI, hdq, hadj]
    curP := mkApp2 (mkConst ``sepConj) curP origI
    curBs ← mkByteListAppendExpr curBs bsI
  return some (curP, base0, dq0, curBs, hCur)

/-- Kernel-checked multi-chunk coalescing of `k ≥ 1` adjacent `ptsToUninit` atoms
    `(origAtom, addr, len)`. Returns `(P_chain, base0, totalLen, hCoal)` where
    `hCoal : P_chain ⊢ ptsToUninit base0 totalLen`. -/
def coalescePtsToUninitChain? (chunks : Array (Expr × Expr × Expr)) :
    MetaM (Option (Expr × Expr × Expr × Expr)) := do
  if chunks.isEmpty then return none
  let (orig0, base0, len0) := chunks[0]!
  let u0 := mkApp2 (mkConst ``ptsToUninit) base0 len0
  let s0 ← saveState
  let heq0 ← try
    mkExpectedTypeHint (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``SepProp) u0)
      (← mkEq orig0 u0)
  catch _ =>
    restoreState s0
    return none
  let mut curP := orig0
  let mut curLen := len0
  let mut hCur := mkApp3 (mkConst ``Entails.of_eq) orig0 u0 heq0
  for i in [1 : chunks.size] do
    let (origI, addrI, lenI) := chunks[i]!
    let uI := mkApp2 (mkConst ``ptsToUninit) addrI lenI
    let sI ← saveState
    let heqI ← try
      mkExpectedTypeHint (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``SepProp) uI)
        (← mkEq origI uI)
    catch _ =>
      restoreState sI
      return none
    let adjProp := mkBv64EqExpr (mkBv64AddExpr base0 (mkBv64OfNatExpr curLen)) addrI
    let some hadj ← proveSpatialBvProp? adjProp | return none
    hCur := mkAppN (mkConst ``ptsToUninit_coalesce_step_eq)
      #[curP, origI, base0, addrI, curLen, lenI, hCur, heqI, hadj]
    curP := mkApp2 (mkConst ``sepConj) curP origI
    curLen := mkNatAddExpr curLen lenI
  return some (curP, base0, curLen, hCur)

private def foldNatAddProof (a b : Expr) : Expr × Expr :=
  match getLitNat? a, getLitNat? b with
  | some na, some nb =>
    let res := mkNatLit (na + nb)
    (res, mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) res)
  | _, _ =>
    let res := mkNatAddExpr a b
    (res, mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) res)

private def foldNatSubProof (a b : Expr) : Expr × Expr :=
  match getLitNat? a, getLitNat? b with
  | some na, some nb =>
    let res := mkNatLit (na - nb)
    (res, mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) res)
  | _, _ =>
    let res := mkNatSubExpr a b
    (res, mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) res)

/-- Carve a target `q` (`ptsTo dstAddr dstDq dstBs`, or typed `ptsToU*`) out of a coalesced
    source `(P_chain, baseL, dqL, bsL, hCoal : P_chain ⊢ ptsTo baseL dqL bsL)` following `plan`.
    Returns `(qInst, leftovers, hCarve)` where `hCarve` proves `P_chain ⊢ qInst ∗ rem`
    (or `P_chain ⊢ |==> (qInst ∗ rem)` when `isBupd = true`). -/
def carvePtsToWithPlan? (isBupd : Bool)
    (pChain baseL dqL bsL hCoal : Expr)
    (q dstAddr dstDq dstBs : Expr) (candLens : Array Expr) (plan : SpatialPlan)
    (reqLen? : Option Expr := none) :
    MetaM (Option (Expr × Array Expr × Expr)) := do
  let sTop ← saveState
  let dqL ← instantiateMVars dqL
  let dstDq ← instantiateMVars dstDq
  let hdq? ← (do
    let sDq ← saveState
    if !dqL.cleanupAnnotations.isMVar && dstDq.cleanupAnnotations.isMVar then
      if (← isDefEq dqL dstDq) then
        let dqI ← instantiateMVars dstDq
        return some (dqI, ← mkExpectedTypeHint
          (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Dfrac) dqL) (← mkEq dqL dqI), false)
    restoreState sDq
    if (← withReducibleAndInstances <| isDefEq dqL dstDq) then
      return some (dstDq, ← mkExpectedTypeHint
        (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Dfrac) dqL) (← mkEq dqL dstDq), false)
    restoreState sDq
    if isBupd then
      if (← withReducibleAndInstances <| isDefEq dstDq (mkConst ``Dfrac.discarded)) then
        return some (dqL, mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Dfrac) dqL, true)
    restoreState sDq
    return none)
  let some (dqMid, hdq, persistMid) := hdq? | do restoreState sTop; return none
  let dstAddr ← instantiateMVars dstAddr
  let dstBs ← instantiateMVars dstBs
  let bsIsMVar := dstBs.cleanupAnnotations.isMVar
  let effCandLens : Array Expr :=
    if bsIsMVar then candLens
    else match extractSliceLenHint? dstBs with
      | some lh => #[lh] ++ candLens
      | none => candLens
  let some (offE, _offN?, isZeroOff, hAddr) ←
      resolvePlanOffset? baseL dstAddr plan (if bsIsMVar then none else some dstBs) | do
    restoreState sTop
    return none

  let mergedLen := mkByteListLenExpr bsL
  let ptsSrc := mkApp3 (mkConst ``ptsTo) baseL dqL bsL
  let mut carved? : Option (Expr × Array Expr × Expr) := none

  let tryWhole : MetaM (Option (Expr × Array Expr × Expr)) := do
    if !isZeroOff then return none
    let hbs? ←
      if bsIsMVar then
        if (← isDefEq dstBs bsL) then
          Pure.pure (some (mkApp2 (mkConst ``Eq.refl [Level.one]) listBv8Ty bsL))
        else Pure.pure none
      else proveSpatialByteListEq? bsL dstBs
    let some hbs := hbs? | return none
    let bsRI ← instantiateMVars dstBs
    let h0 := mkAppN (mkConst ``spatial_ptsTo_whole_eq)
      #[baseL, dstAddr, dqL, dqMid, bsL, bsRI, hAddr, hdq, hbs]
    return some (bsRI, #[], h0)

  let tryPrefix : MetaM (Option (Expr × Array Expr × Expr)) := do
    if !isZeroOff then return none
    let lens := if bsIsMVar then (match reqLen? with | some rl => #[rl] | none => #[]) else effCandLens
    for lenE in lens do
      if let some hle ← proveSpatialBvProp? (mkNatLeExpr lenE mergedLen) then
        let takeBs := mkByteListTakeExpr lenE bsL
        let hbs? ←
          if bsIsMVar then
            if (← isDefEq dstBs takeBs) then
              Pure.pure (some (mkApp2 (mkConst ``Eq.refl [Level.one]) listBv8Ty takeBs))
            else Pure.pure none
          else proveSpatialByteListEq? takeBs dstBs
        if let some hbs := hbs? then
          let bsRI ← instantiateMVars dstBs
          let sufAddr := mkBv64AddExpr baseL (mkBv64OfNatExpr lenE)
          let hsuf := mkApp2 (mkConst ``Eq.refl [Level.one]) bv64Ty sufAddr
          let r1 := mkApp3 (mkConst ``ptsTo) sufAddr dqL (mkByteListDropExpr lenE bsL)
          let h0 := mkAppN (mkConst ``spatial_ptsTo_carve_prefix)
            #[baseL, dstAddr, sufAddr, dqL, dqMid, bsL, bsRI, lenE, hAddr, hdq, hsuf, hle, hbs]
          return some (bsRI, #[r1], h0)
    return none

  let trySuffix : MetaM (Option (Expr × Array Expr × Expr)) := do
    if isZeroOff then return none
    if let some hle ← proveSpatialBvProp? (mkNatLeExpr offE mergedLen) then
      let dropBs := mkByteListDropExpr offE bsL
      let hbs? ←
        if bsIsMVar then
          if (← isDefEq dstBs dropBs) then
            Pure.pure (some (mkApp2 (mkConst ``Eq.refl [Level.one]) listBv8Ty dropBs))
          else Pure.pure none
        else
          match (← proveSpatialByteListEq? dropBs dstBs) with
          | some h => Pure.pure (some h)
          | none =>
            let mut found? : Option Expr := none
            for lenE in effCandLens do
              if found?.isNone then
                if let some heqEnd ← proveSpatialBvProp? (mkNatEqExpr (mkNatAddExpr offE lenE) mergedLen) then
                  let sliceBs := mkByteListTakeExpr lenE dropBs
                  if let some hSlice ← proveSpatialByteListEq? sliceBs dstBs then
                    found? := some (mkAppN (mkConst ``spatial_drop_eq_drop_take)
                      #[bsL, dstBs, offE, lenE, heqEnd, hSlice])
            Pure.pure found?
      if let some hbs := hbs? then
        let bsRI ← instantiateMVars dstBs
        let r1 := mkApp3 (mkConst ``ptsTo) baseL dqL (mkByteListTakeExpr offE bsL)
        let h0 := mkAppN (mkConst ``spatial_ptsTo_carve_suffix)
          #[baseL, dstAddr, dqL, dqMid, bsL, bsRI, offE, hAddr, hdq, hle, hbs]
        return some (bsRI, #[r1], h0)
    return none

  let tryMid : MetaM (Option (Expr × Array Expr × Expr)) := do
    if isZeroOff then return none
    let lens := if bsIsMVar then (match reqLen? with | some rl => #[rl] | none => #[]) else effCandLens
    for lenE in lens do
      let (sufOff, hsufOff) := foldNatAddProof offE lenE
      if let some hle ← proveSpatialBvProp? (mkNatLeExpr sufOff mergedLen) then
        let sliceBs := mkByteListTakeExpr lenE (mkByteListDropExpr offE bsL)
        let hbs? ←
          if bsIsMVar then
            if (← isDefEq dstBs sliceBs) then
              Pure.pure (some (mkApp2 (mkConst ``Eq.refl [Level.one]) listBv8Ty sliceBs))
            else Pure.pure none
          else proveSpatialByteListEq? sliceBs dstBs
        if let some hbs := hbs? then
          let bsRI ← instantiateMVars dstBs
          let sufAddr := mkBv64AddExpr baseL (mkBv64OfNatExpr sufOff)
          let hsuf := mkApp2 (mkConst ``Eq.refl [Level.one]) bv64Ty sufAddr
          let r1 := mkApp3 (mkConst ``ptsTo) baseL dqL (mkByteListTakeExpr offE bsL)
          let r2 := mkApp3 (mkConst ``ptsTo) sufAddr dqL (mkByteListDropExpr sufOff bsL)
          let h0 := mkAppN (mkConst ``spatial_ptsTo_carve_mid)
            #[baseL, dstAddr, sufAddr, dqL, dqMid, bsL, bsRI, offE, lenE, sufOff,
              hAddr, hdq, hsufOff, hsuf, hle, hbs]
          return some (bsRI, #[r1, r2], h0)
    return none

  if plan.exactMatch then
    carved? ← tryWhole
  if carved?.isNone && isZeroOff then
    carved? ← tryWhole
    if carved?.isNone then carved? ← tryPrefix
  else if carved?.isNone then
    if plan.suffixZero then
      carved? ← trySuffix
    if carved?.isNone then
      carved? ← tryMid
    if carved?.isNone && !plan.suffixZero then
      carved? ← trySuffix

  let some (bsRI, leftovers, hCarveFromPts) := carved? | do
    restoreState sTop
    return none

  let qInst ← instantiateMVars q
  let midRaw := mkApp3 (mkConst ``ptsTo) dstAddr dqMid bsRI
  let outBundle :=
    if leftovers.isEmpty then midRaw
    else if leftovers.size == 1 then mkApp2 (mkConst ``sepConj) midRaw leftovers[0]!
    else mkApp2 (mkConst ``sepConj) midRaw (mkApp2 (mkConst ``sepConj) leftovers[0]! leftovers[1]!)
  let hChainToBundle := mkApp5 (mkConst ``Entails.trans) pChain ptsSrc outBundle hCoal hCarveFromPts

  if persistMid then
    let discRaw := mkApp3 (mkConst ``ptsTo) dstAddr (mkConst ``Dfrac.discarded) bsRI
    let heqQ ← try
      mkExpectedTypeHint (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``SepProp) discRaw)
        (← mkEq discRaw qInst)
    catch _ =>
      restoreState sTop
      return none
    if leftovers.isEmpty then
      let bprf := mkAppN (mkConst ``spatial_ptsTo_bupd_persist_0)
        #[pChain, qInst, dstAddr, dqMid, bsRI, hChainToBundle, heqQ]
      return some (qInst, #[], bprf)
    else
      let remExpr :=
        if leftovers.size == 1 then leftovers[0]!
        else mkApp2 (mkConst ``sepConj) leftovers[0]! leftovers[1]!
      let bprf := mkAppN (mkConst ``spatial_ptsTo_bupd_persist_rem)
        #[pChain, qInst, remExpr, dstAddr, dqMid, bsRI, hChainToBundle, heqQ]
      return some (qInst, leftovers, bprf)
  else
    let heqQ ← try
      mkExpectedTypeHint (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``SepProp) midRaw)
        (← mkEq midRaw qInst)
    catch _ =>
      restoreState sTop
      return none
    let plainPrf :=
      if leftovers.isEmpty then
        mkAppN (mkConst ``spatial_carve_match_0) #[pChain, midRaw, qInst, hChainToBundle, heqQ]
      else
        let remExpr :=
          if leftovers.size == 1 then leftovers[0]!
          else mkApp2 (mkConst ``sepConj) leftovers[0]! leftovers[1]!
        mkAppN (mkConst ``spatial_carve_match_rem)
          #[pChain, midRaw, qInst, remExpr, hChainToBundle, heqQ]
    let finalPrf :=
      if isBupd then
        let rhsOut :=
          if leftovers.isEmpty then qInst
          else if leftovers.size == 1 then mkApp2 (mkConst ``sepConj) qInst leftovers[0]!
          else mkApp2 (mkConst ``sepConj) qInst (mkApp2 (mkConst ``sepConj) leftovers[0]! leftovers[1]!)
        mkApp3 (mkConst ``sepTree_bupd_of_plain) pChain rhsOut plainPrf
      else plainPrf
    return some (qInst, leftovers, finalPrf)

/-- Carve a target `q` (`ptsToUninit dstAddr dstLen`) out of a coalesced `ptsToUninit` source
    `(pChain, baseL, capL, hCoal : pChain ⊢ ptsToUninit baseL capL)` following `plan`. -/
def carvePtsToUninitWithPlan? (isBupd : Bool)
    (pChain baseL capL hCoal : Expr)
    (q dstAddr dstLen : Expr) (plan : SpatialPlan) :
    MetaM (Option (Expr × Array Expr × Expr)) := do
  let sTop ← saveState
  let dstAddr ← instantiateMVars dstAddr
  let dstLen ← instantiateMVars dstLen
  let some (offE, _offN?, isZeroOff, hAddr) ← resolvePlanOffset? baseL dstAddr plan | do
    restoreState sTop
    return none
  let uSrc := mkApp2 (mkConst ``ptsToUninit) baseL capL
  let uDst := mkApp2 (mkConst ``ptsToUninit) dstAddr dstLen
  let mut carved? : Option (Array Expr × Expr) := none

  if isZeroOff then
    if let some hEq ← proveSpatialBvProp? (mkNatEqExpr capL dstLen) then
      let h0 := mkAppN (mkConst ``spatial_ptsToUninit_whole_eq) #[baseL, dstAddr, capL, dstLen, hAddr, hEq]
      carved? := some (#[], h0)
    else if let some hle ← proveSpatialBvProp? (mkNatLeExpr dstLen capL) then
      let (remCap, hrem) := foldNatSubProof capL dstLen
      let sufAddr := mkBv64AddExpr baseL (mkBv64OfNatExpr dstLen)
      let hsuf := mkApp2 (mkConst ``Eq.refl [Level.one]) bv64Ty sufAddr
      let r1 := mkApp2 (mkConst ``ptsToUninit) sufAddr remCap
      let h0 := mkAppN (mkConst ``spatial_ptsToUninit_carve_prefix)
        #[baseL, dstAddr, sufAddr, capL, dstLen, remCap, hAddr, hsuf, hle, hrem]
      carved? := some (#[r1], h0)
  else
    if plan.suffixZero then
      if let some heqEnd ← proveSpatialBvProp? (mkNatEqExpr (mkNatAddExpr offE dstLen) capL) then
        let r1 := mkApp2 (mkConst ``ptsToUninit) baseL offE
        let h0 := mkAppN (mkConst ``spatial_ptsToUninit_carve_suffix)
          #[baseL, dstAddr, capL, offE, dstLen, hAddr, heqEnd]
        carved? := some (#[r1], h0)
    if carved?.isNone then
      let (sufOff, hsufOff) := foldNatAddProof offE dstLen
      if let some hle ← proveSpatialBvProp? (mkNatLeExpr sufOff capL) then
        let (remCap, hrem) := foldNatSubProof capL sufOff
        let sufAddr := mkBv64AddExpr baseL (mkBv64OfNatExpr sufOff)
        let hsuf := mkApp2 (mkConst ``Eq.refl [Level.one]) bv64Ty sufAddr
        let r1 := mkApp2 (mkConst ``ptsToUninit) baseL offE
        let r2 := mkApp2 (mkConst ``ptsToUninit) sufAddr remCap
        let h0 := mkAppN (mkConst ``spatial_ptsToUninit_carve_mid)
          #[baseL, dstAddr, sufAddr, capL, offE, dstLen, sufOff, remCap,
            hAddr, hsufOff, hsuf, hle, hrem]
        carved? := some (#[r1, r2], h0)

  let some (leftovers, hCarve) := carved? | do
    restoreState sTop
    return none
  let qInst ← instantiateMVars q
  let outBundle :=
    if leftovers.isEmpty then uDst
    else if leftovers.size == 1 then mkApp2 (mkConst ``sepConj) uDst leftovers[0]!
    else mkApp2 (mkConst ``sepConj) uDst (mkApp2 (mkConst ``sepConj) leftovers[0]! leftovers[1]!)
  let hChain := mkApp5 (mkConst ``Entails.trans) pChain uSrc outBundle hCoal hCarve
  let heqQ ← try
    mkExpectedTypeHint (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``SepProp) uDst)
      (← mkEq uDst qInst)
  catch _ =>
    restoreState sTop
    return none
  let plainPrf :=
    if leftovers.isEmpty then
      mkAppN (mkConst ``spatial_carve_match_0) #[pChain, uDst, qInst, hChain, heqQ]
    else
      let remExpr :=
        if leftovers.size == 1 then leftovers[0]!
        else mkApp2 (mkConst ``sepConj) leftovers[0]! leftovers[1]!
      mkAppN (mkConst ``spatial_carve_match_rem) #[pChain, uDst, qInst, remExpr, hChain, heqQ]
  let finalPrf :=
    if isBupd then
      let rhsOut :=
        if leftovers.isEmpty then qInst
        else if leftovers.size == 1 then mkApp2 (mkConst ``sepConj) qInst leftovers[0]!
        else mkApp2 (mkConst ``sepConj) qInst (mkApp2 (mkConst ``sepConj) leftovers[0]! leftovers[1]!)
      mkApp3 (mkConst ``sepTree_bupd_of_plain) pChain rhsOut plainPrf
    else plainPrf
  return some (qInst, leftovers, finalPrf)

/-- Carve a target `q` (`ptsToUninit dstAddr dstLen`) out of a coalesced `ptsTo _ .full _` source
    under `|==>` (`isBupd = true`), keeping prefix/suffix leftovers as `ptsTo _ .full _`. -/
def carvePtsToUninitFromFullWithPlan?
    (pChain baseL bsL hCoal : Expr)
    (q dstAddr dstLen : Expr) (plan : SpatialPlan) :
    MetaM (Option (Expr × Array Expr × Expr)) := do
  let sTop ← saveState
  let dstAddr ← instantiateMVars dstAddr
  let dstLen ← instantiateMVars dstLen
  let some (offE, _offN?, isZeroOff, hAddr) ← resolvePlanOffset? baseL dstAddr plan | do
    restoreState sTop
    return none
  let fullDq := mkConst ``Dfrac.full
  let hdq := mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Dfrac) fullDq
  let mergedLen := mkByteListLenExpr bsL
  let ptsSrc := mkApp3 (mkConst ``ptsTo) baseL fullDq bsL
  let mut carved? : Option (Expr × Array Expr × Expr) := none

  if isZeroOff then
    if let some hEq ← proveSpatialBvProp? (mkNatEqExpr mergedLen dstLen) then
      let hbs := mkApp2 (mkConst ``Eq.refl [Level.one]) listBv8Ty bsL
      let h0 := mkAppN (mkConst ``spatial_ptsTo_whole_eq)
        #[baseL, dstAddr, fullDq, fullDq, bsL, bsL, hAddr, hdq, hbs]
      carved? := some (bsL, #[], h0)
      let _ := hEq
    if carved?.isNone then
      if let some hle ← proveSpatialBvProp? (mkNatLeExpr dstLen mergedLen) then
        let takeBs := mkByteListTakeExpr dstLen bsL
        let hbs := mkApp2 (mkConst ``Eq.refl [Level.one]) listBv8Ty takeBs
        let sufAddr := mkBv64AddExpr baseL (mkBv64OfNatExpr dstLen)
        let hsuf := mkApp2 (mkConst ``Eq.refl [Level.one]) bv64Ty sufAddr
        let r1 := mkApp3 (mkConst ``ptsTo) sufAddr fullDq (mkByteListDropExpr dstLen bsL)
        let h0 := mkAppN (mkConst ``spatial_ptsTo_carve_prefix)
          #[baseL, dstAddr, sufAddr, fullDq, fullDq, bsL, takeBs, dstLen, hAddr, hdq, hsuf, hle, hbs]
        carved? := some (takeBs, #[r1], h0)
  else
    if plan.suffixZero then
      if let some hle ← proveSpatialBvProp? (mkNatLeExpr offE mergedLen) then
        let dropBs := mkByteListDropExpr offE bsL
        if (← proveSpatialBvProp? (mkNatEqExpr (mkByteListLenExpr dropBs) dstLen)).isSome then
          let hbs := mkApp2 (mkConst ``Eq.refl [Level.one]) listBv8Ty dropBs
          let r1 := mkApp3 (mkConst ``ptsTo) baseL fullDq (mkByteListTakeExpr offE bsL)
          let h0 := mkAppN (mkConst ``spatial_ptsTo_carve_suffix)
            #[baseL, dstAddr, fullDq, fullDq, bsL, dropBs, offE, hAddr, hdq, hle, hbs]
          carved? := some (dropBs, #[r1], h0)
    if carved?.isNone then
      let (sufOff, hsufOff) := foldNatAddProof offE dstLen
      if let some hle ← proveSpatialBvProp? (mkNatLeExpr sufOff mergedLen) then
        let sliceBs := mkByteListTakeExpr dstLen (mkByteListDropExpr offE bsL)
        let hbs := mkApp2 (mkConst ``Eq.refl [Level.one]) listBv8Ty sliceBs
        let sufAddr := mkBv64AddExpr baseL (mkBv64OfNatExpr sufOff)
        let hsuf := mkApp2 (mkConst ``Eq.refl [Level.one]) bv64Ty sufAddr
        let r1 := mkApp3 (mkConst ``ptsTo) baseL fullDq (mkByteListTakeExpr offE bsL)
        let r2 := mkApp3 (mkConst ``ptsTo) sufAddr fullDq (mkByteListDropExpr sufOff bsL)
        let h0 := mkAppN (mkConst ``spatial_ptsTo_carve_mid)
          #[baseL, dstAddr, sufAddr, fullDq, fullDq, bsL, sliceBs, offE, dstLen, sufOff,
            hAddr, hdq, hsufOff, hsuf, hle, hbs]
        carved? := some (sliceBs, #[r1, r2], h0)

  let some (midBs, leftovers, hCarve) := carved? | do
    restoreState sTop
    return none
  let some hLen ← proveSpatialBvProp? (mkNatEqExpr (mkByteListLenExpr midBs) dstLen) | do
    restoreState sTop
    return none
  let qInst ← instantiateMVars q
  let midPts := mkApp3 (mkConst ``ptsTo) dstAddr fullDq midBs
  let uDst := mkApp2 (mkConst ``ptsToUninit) dstAddr dstLen
  let heqQ ← try
    mkExpectedTypeHint (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``SepProp) uDst)
      (← mkEq uDst qInst)
  catch _ =>
    restoreState sTop
    return none
  let outBundle :=
    if leftovers.isEmpty then midPts
    else if leftovers.size == 1 then mkApp2 (mkConst ``sepConj) midPts leftovers[0]!
    else mkApp2 (mkConst ``sepConj) midPts (mkApp2 (mkConst ``sepConj) leftovers[0]! leftovers[1]!)
  let hChain := mkApp5 (mkConst ``Entails.trans) pChain ptsSrc outBundle hCoal hCarve
  if leftovers.isEmpty then
    let bprf := mkAppN (mkConst ``spatial_ptsTo_bupd_uninit_0)
      #[pChain, qInst, dstAddr, midBs, dstLen, hChain, hLen, heqQ]
    return some (qInst, #[], bprf)
  else
    let remExpr :=
      if leftovers.size == 1 then leftovers[0]!
      else mkApp2 (mkConst ``sepConj) leftovers[0]! leftovers[1]!
    let bprf := mkAppN (mkConst ``spatial_ptsTo_bupd_uninit_rem)
      #[pChain, qInst, remExpr, dstAddr, midBs, dstLen, hChain, hLen, heqQ]
    return some (qInst, leftovers, bprf)

end Carbon.SpatialPlanner

end
