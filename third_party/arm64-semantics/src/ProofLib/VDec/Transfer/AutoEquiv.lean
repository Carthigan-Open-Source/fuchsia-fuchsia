/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Transfer.Sim
public import ProofLib.VDec.Extract.Bridge
public import ProofLib.VDec.High.Fuse
import ProofLib.Sep.Tactics

/-!
# Automated Cross-Opt & Source-to-Binary Equivalence Prover (`VDec.Transfer.AutoEquiv`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**: Provides automated equivalence tactics (`vdec_tv_pure`, `vdec_tv_pure_with`,
  `vdec_tv_mprog`), monadic normalization and atomic/memory congruence combinators, structured
  loop / fuel-monotonicity / `k`-way unrolling / read-only LICM / callee-inlining auto-combinators,
  and one-line `CodeAtom → Carbon.AbiCallOk` transfer theorems for pure, state-passing, and
  general monadic functions.
-/

public section

set_option autoImplicit false

namespace VDec.Transfer

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR VDec.Lift VDec.Extract VDec.High

/-! ## 1. Core Monadic Congruence, Failure, & Normalization Combinators -/

/-- Lift an exact program equality into `MProgSim` over `Eq`. -/
theorem MProgSim.of_eq {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {pSrc pBin : MProg α} (h : pSrc = pBin) :
    MProgSim callees ro Eq pSrc pBin :=
  h ▸ MProgSim.refl callees ro pSrc

/-- Rewrite the source program of an `MProgRefines` goal along an equality. -/
theorem MProgRefines.of_eq_left {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {pSrc₁ pSrc₂ pBin : MProg α} (h : pSrc₁ = pSrc₂)
    (href : MProgRefines callees ro pSrc₂ pBin) :
    MProgRefines callees ro pSrc₁ pBin :=
  h ▸ href

/-- Rewrite the target program of an `MProgRefines` goal along an equality. -/
theorem MProgRefines.of_eq_right {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {pSrc pBin₁ pBin₂ : MProg α} (h : pBin₁ = pBin₂)
    (href : MProgRefines callees ro pSrc pBin₁) :
    MProgRefines callees ro pSrc pBin₂ :=
  h ▸ href

/-- Rewrite the source program of an `MProgSim` goal along an equality. -/
theorem MProgSim.of_eq_left {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {R : List RWRegion → List RWRegion → Prop} {pSrc₁ pSrc₂ pBin : MProg α} (h : pSrc₁ = pSrc₂)
    (hsim : MProgSim callees ro R pSrc₂ pBin) :
    MProgSim callees ro R pSrc₁ pBin :=
  h ▸ hsim

/-- Rewrite the target program of an `MProgSim` goal along an equality. -/
theorem MProgSim.of_eq_right {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {R : List RWRegion → List RWRegion → Prop} {pSrc pBin₁ pBin₂ : MProg α} (h : pBin₁ = pBin₂)
    (hsim : MProgSim callees ro R pSrc pBin₁) :
    MProgSim callees ro R pSrc pBin₂ :=
  h ▸ hsim

/-- Pure return congruence for `MProgRefines`. -/
theorem MProgRefines.of_pure_ret {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {a b : α} (h : a = b) :
    MProgRefines callees ro (.ret a) (.ret b) :=
  h ▸ MProgRefines.refl callees ro (.ret a)

/-- Pure return congruence for `MProgSim` over any frame-preserving region relation `R`. -/
theorem MProgSim.of_pure_ret {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {R : List RWRegion → List RWRegion → Prop} (hRF : RegionRelFrame R)
    {a b : α} (h : a = b) :
    MProgSim callees ro R (.ret a) (.ret b) :=
  h ▸ MProgSim.ret_refl hRF a

private theorem mprogOk_fail_any_aux {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {m : MProg α}
    {rw : List RWRegion} {P : SepProp}
    {Q : α → List RWRegion → SepProp}
    (hok : MProgOk callees ro tailPost m rw P Q tailReclaim) :
    ∀ (pBin : MProg α), m = .fail → MProgOk callees ro tailPost pBin rw P Q tailReclaim := by
  induction hok with
  | bupd hupd _ ih => intro pBin heq; exact MProgOk.bupd hupd (ih pBin heq)
  | pure_left _ ih => intro pBin heq; exact MProgOk.pure_left (fun h => ih h pBin heq)
  | exists_left _ ih => intro pBin heq; exact MProgOk.exists_left (fun x => ih x pBin heq)
  | materialize_uninit addr len _ ih =>
      intro pBin heq; exact MProgOk.materialize_uninit addr len (fun bs hbs => ih bs hbs pBin heq)
  | _ => intro _ heq; cases heq

/-- Any program refines `.fail` under `MProgRefines`. -/
theorem MProgRefines.fail_left {α : Type} (callees : CalleeEnv) (ro : List SepRegion)
    (pBin : MProg α) :
    MProgRefines callees ro .fail pBin :=
  fun _ _ _ _ _ hok => mprogOk_fail_any_aux hok pBin rfl

private theorem mprogOk_fail_sim_aux {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {R : List RWRegion → List RWRegion → Prop}
    (hRF : RegionRelFrame R)
    {m : MProg α} {rwSrc : List RWRegion} {P : SepProp}
    {Q0 : α → List RWRegion → SepProp}
    (hok : MProgOk callees ro tailPost m rwSrc P Q0 tailReclaim) :
    ∀ (rwBin : List RWRegion) (Q' : α → List RWRegion → SepProp) (pBin : MProg α),
      m = .fail → R rwSrc rwBin → MProgOk callees ro tailPost pBin rwBin P Q' tailReclaim := by
  induction hok with
  | @bupd _ rwA rwB PA PB _ hupd _ ih =>
      intro rwBin Q' pBin heq hR
      rcases hRF.decompose rwA rwBin hR with ⟨F, recombine, hdec, hrec⟩
      have hupdBin :
          rwRegionsOwn rwBin ∗ regionsOwn ro ∗ PA ⊢
            |==> (rwRegionsOwn (recombine rwB) ∗ regionsOwn ro ∗ PB) := by
        have h1 : rwRegionsOwn rwBin ∗ regionsOwn ro ∗ PA ⊢
            (rwRegionsOwn rwA ∗ regionsOwn ro ∗ PA) ∗ F := by
          refine Entails.trans (sepConj_mono hdec Entails.rfl) ?_
          exact Entails.of_eq (by sep_perm)
        have h2 : (rwRegionsOwn rwA ∗ regionsOwn ro ∗ PA) ∗ F ⊢
            |==> ((rwRegionsOwn rwB ∗ regionsOwn ro ∗ PB) ∗ F) :=
          Entails.trans (sepConj_mono hupd Entails.rfl) (bupd_frame_r _ _)
        have h3 : (rwRegionsOwn rwB ∗ regionsOwn ro ∗ PB) ∗ F ⊢
            rwRegionsOwn (recombine rwB) ∗ regionsOwn ro ∗ PB := by
          have hperm : ((rwRegionsOwn rwB ∗ regionsOwn ro ∗ PB) ∗ F) =
              ((rwRegionsOwn rwB ∗ F) ∗ (regionsOwn ro ∗ PB)) := by sep_perm
          rw [hperm]
          exact sepConj_mono (hrec rwB).2 Entails.rfl
        exact Entails.trans h1 (Entails.trans h2 (bupd_mono h3))
      exact MProgOk.bupd hupdBin (ih (recombine rwB) Q' pBin heq (hrec rwB).1)
  | pure_left _ ih =>
      intro rwBin Q' pBin heq hR
      exact MProgOk.pure_left (fun h => ih h rwBin Q' pBin heq hR)
  | exists_left _ ih =>
      intro rwBin Q' pBin heq hR
      exact MProgOk.exists_left (fun x => ih x rwBin Q' pBin heq hR)
  | materialize_uninit addr len _ ih =>
      intro rwBin Q' pBin heq hR
      exact MProgOk.materialize_uninit addr len (fun bs hbs => ih bs hbs rwBin Q' pBin heq hR)
  | _ => intro _ _ _ heq _; cases heq

/-- Any program simulates `.fail` under `MProgSim` for any frame-preserving relation `R`. -/
theorem MProgSim.fail_left {α : Type} (callees : CalleeEnv) (ro : List SepRegion)
    {R : List RWRegion → List RWRegion → Prop} (hRF : RegionRelFrame R) (pBin : MProg α) :
    MProgSim callees ro R .fail pBin :=
  fun _ _ rwBin _ _ _ hR hsrc => mprogOk_fail_sim_aux hRF hsrc rwBin _ pBin rfl hR

/-- Normalize `(.ret a).bind f` on the left of `MProgRefines`. -/
theorem MProgRefines.ret_bind_left {α β : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {a : α} {f : α → MProg β} {pBin : MProg β}
    (h : MProgRefines callees ro (f a) pBin) :
    MProgRefines callees ro ((MProg.ret a).bind f) pBin := by
  simpa only [MProg.ret_bind] using h

/-- Normalize `(.ret a).bind f` on the right of `MProgRefines`. -/
theorem MProgRefines.ret_bind_right {α β : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {pSrc : MProg β} {a : α} {f : α → MProg β}
    (h : MProgRefines callees ro pSrc (f a)) :
    MProgRefines callees ro pSrc ((MProg.ret a).bind f) := by
  simpa only [MProg.ret_bind] using h

/-- Normalize `pSrc.bind .ret` on the left of `MProgRefines`. -/
theorem MProgRefines.bind_ret_left {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {pSrc pBin : MProg α} (h : MProgRefines callees ro pSrc pBin) :
    MProgRefines callees ro (pSrc.bind .ret) pBin := by
  simpa only [MProg.bind_ret] using h

/-- Normalize `pBin.bind .ret` on the right of `MProgRefines`. -/
theorem MProgRefines.bind_ret_right {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {pSrc pBin : MProg α} (h : MProgRefines callees ro pSrc pBin) :
    MProgRefines callees ro pSrc (pBin.bind .ret) := by
  simpa only [MProg.bind_ret] using h

/-- Reassociate `(p.bind f).bind g` on the left of `MProgRefines`. -/
theorem MProgRefines.bind_assoc_left {α β γ : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {p : MProg α} {f : α → MProg β} {g : β → MProg γ} {pBin : MProg γ}
    (h : MProgRefines callees ro (p.bind fun a => (f a).bind g) pBin) :
    MProgRefines callees ro ((p.bind f).bind g) pBin := by
  simpa only [MProg.bind_assoc] using h

/-- Reassociate `(p.bind f).bind g` on the right of `MProgRefines`. -/
theorem MProgRefines.bind_assoc_right {α β γ : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {pSrc : MProg γ} {p : MProg α} {f : α → MProg β} {g : β → MProg γ}
    (h : MProgRefines callees ro pSrc (p.bind fun a => (f a).bind g)) :
    MProgRefines callees ro pSrc ((p.bind f).bind g) := by
  simpa only [MProg.bind_assoc] using h

/-- Boolean-condition congruence rule for `MProgRefines` allowing equivalent branch guards. -/
theorem MProgRefines.ite_congr {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {c₁ c₂ : Bool} {pSrc1 pSrc2 pBin1 pBin2 : MProg α}
    (hc : c₁ = c₂)
    (ht : c₁ = true → MProgRefines callees ro pSrc1 pBin1)
    (hf : c₁ = false → MProgRefines callees ro pSrc2 pBin2) :
    MProgRefines callees ro (if c₁ then pSrc1 else pSrc2) (if c₂ then pBin1 else pBin2) := by
  subst hc
  exact MProgRefines.ite ht hf

/-- Prop-condition congruence rule for `MProgRefines` allowing equivalent branch guards. -/
theorem MProgRefines.ite_prop_congr {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {c₁ c₂ : Prop} [Decidable c₁] [Decidable c₂] {pSrc1 pSrc2 pBin1 pBin2 : MProg α}
    (hc : c₁ ↔ c₂)
    (ht : c₁ → MProgRefines callees ro pSrc1 pBin1)
    (hf : ¬ c₁ → MProgRefines callees ro pSrc2 pBin2) :
    MProgRefines callees ro (if c₁ then pSrc1 else pSrc2) (if c₂ then pBin1 else pBin2) := by
  by_cases h1 : c₁
  · have h2 : c₂ := hc.mp h1
    simp only [h1, h2, ↓reduceIte]
    exact ht h1
  · have h2 : ¬ c₂ := fun h => h1 (hc.mpr h)
    simp only [h1, h2, ↓reduceIte]
    exact hf h1

/-- Boolean-condition congruence rule for `MProgSim` allowing equivalent branch guards. -/
theorem MProgSim.ite_congr {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {R : List RWRegion → List RWRegion → Prop}
    {c₁ c₂ : Bool} {pSrc1 pSrc2 pBin1 pBin2 : MProg α}
    (hc : c₁ = c₂)
    (ht : c₁ = true → MProgSim callees ro R pSrc1 pBin1)
    (hf : c₁ = false → MProgSim callees ro R pSrc2 pBin2) :
    MProgSim callees ro R (if c₁ then pSrc1 else pSrc2) (if c₂ then pBin1 else pBin2) := by
  subst hc
  exact MProgSim.ite ht hf

/-- Prop-condition congruence rule for `MProgSim` allowing equivalent branch guards. -/
theorem MProgSim.ite_prop_congr {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {R : List RWRegion → List RWRegion → Prop}
    {c₁ c₂ : Prop} [Decidable c₁] [Decidable c₂] {pSrc1 pSrc2 pBin1 pBin2 : MProg α}
    (hc : c₁ ↔ c₂)
    (ht : c₁ → MProgSim callees ro R pSrc1 pBin1)
    (hf : ¬ c₁ → MProgSim callees ro R pSrc2 pBin2) :
    MProgSim callees ro R (if c₁ then pSrc1 else pSrc2) (if c₂ then pBin1 else pBin2) := by
  by_cases h1 : c₁
  · have h2 : c₂ := hc.mp h1
    simp only [h1, h2, ↓reduceIte]
    exact ht h1
  · have h2 : ¬ c₂ := fun h => h1 (hc.mpr h)
    simp only [h1, h2, ↓reduceIte]
    exact hf h1

/-! ### Memory, Call, & Atomic Congruence Lemmas for `MProgRefines` -/

/-- `readMem` congruence for `MProgRefines`. -/
theorem sim_readMem_congr {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {addr₁ addr₂ : BitVec 64} {w : MemWidth} {kSrc kBin : List (BitVec 8) → MProg α}
    (haddr : addr₁ = addr₂)
    (hk : ∀ bs, MProgRefines callees ro (kSrc bs) (kBin bs)) :
    MProgRefines callees ro (.readMem addr₁ w kSrc) (.readMem addr₂ w kBin) := by
  subst haddr
  simpa only [MProg.load, MProg.readMem_bind, MProg.ret_bind] using
    MProgRefines.bind (MProgRefines.refl callees ro (MProg.load addr₁ w)) hk

/-- 16-byte `readMem16` congruence for `MProgRefines`. -/
theorem sim_readMem16_congr {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {addr₁ addr₂ : BitVec 64} {kSrc kBin : List (BitVec 8) → MProg α}
    (haddr : addr₁ = addr₂)
    (hk : ∀ bs, MProgRefines callees ro (kSrc bs) (kBin bs)) :
    MProgRefines callees ro (.readMem16 addr₁ kSrc) (.readMem16 addr₂ kBin) := by
  subst haddr
  simpa only [MProg.load16, MProg.readMem16_bind, MProg.ret_bind] using
    MProgRefines.bind (MProgRefines.refl callees ro (MProg.load16 addr₁)) hk

/-- 32-byte `readMem32` congruence for `MProgRefines`. -/
theorem sim_readMem32_congr {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {addr₁ addr₂ : BitVec 64} {kSrc kBin : List (BitVec 8) → MProg α}
    (haddr : addr₁ = addr₂)
    (hk : ∀ bs, MProgRefines callees ro (kSrc bs) (kBin bs)) :
    MProgRefines callees ro (.readMem32 addr₁ kSrc) (.readMem32 addr₂ kBin) := by
  subst haddr
  simpa only [MProg.load32, MProg.readMem32_bind, MProg.ret_bind] using
    MProgRefines.bind (MProgRefines.refl callees ro (MProg.load32 addr₁)) hk

/-- `writeMem` congruence for `MProgRefines`. -/
theorem sim_writeMem_congr {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {addr₁ addr₂ : BitVec 64} {patch₁ patch₂ : List (BitVec 8)} {kSrc kBin : MProg α}
    (haddr : addr₁ = addr₂) (hpatch : patch₁ = patch₂)
    (hk : MProgRefines callees ro kSrc kBin) :
    MProgRefines callees ro (.writeMem addr₁ patch₁ kSrc) (.writeMem addr₂ patch₂ kBin) := by
  subst haddr; subst hpatch
  simpa only [MProg.store, MProg.writeMem_bind, MProg.ret_bind] using
    MProgRefines.bind (MProgRefines.refl callees ro (MProg.store addr₁ patch₁)) (fun _ => hk)

/-- `readAtomic` congruence for `MProgRefines`. -/
theorem sim_readAtomic_congr {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {addr₁ addr₂ : BitVec 64} {w : MemWidth} {kSrc kBin : List (BitVec 8) → MProg α}
    (haddr : addr₁ = addr₂)
    (hk : ∀ bs, MProgRefines callees ro (kSrc bs) (kBin bs)) :
    MProgRefines callees ro (.readAtomic addr₁ w kSrc) (.readAtomic addr₂ w kBin) := by
  subst haddr
  simpa only [MProg.loadAtomic, MProg.readAtomic_bind, MProg.ret_bind] using
    MProgRefines.bind (MProgRefines.refl callees ro (MProg.loadAtomic addr₁ w)) hk

/-- `writeAtomic` congruence for `MProgRefines`. -/
theorem sim_writeAtomic_congr {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {addr₁ addr₂ : BitVec 64} {w : MemWidth} {patch₁ patch₂ : List (BitVec 8)}
    {kSrc kBin : MProg α}
    (haddr : addr₁ = addr₂) (hpatch : patch₁ = patch₂)
    (hk : MProgRefines callees ro kSrc kBin) :
    MProgRefines callees ro (.writeAtomic addr₁ w patch₁ kSrc)
      (.writeAtomic addr₂ w patch₂ kBin) := by
  subst haddr; subst hpatch
  simpa only [MProg.storeAtomic, MProg.writeAtomic_bind, MProg.ret_bind] using
    MProgRefines.bind (MProgRefines.refl callees ro (MProg.storeAtomic addr₁ w patch₁))
      (fun _ => hk)

/-- `atomicRmwOp` congruence for `MProgRefines`. -/
theorem sim_atomicRmwOp_congr {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {op : AtomicRmwOp} {w : MemWidth} {addr₁ addr₂ val₁ val₂ : BitVec 64}
    {kSrc kBin : List (BitVec 8) → MProg α}
    (haddr : addr₁ = addr₂) (hval : val₁ = val₂)
    (hk : ∀ bs, MProgRefines callees ro (kSrc bs) (kBin bs)) :
    MProgRefines callees ro (.atomicRmwOp op w addr₁ val₁ kSrc)
      (.atomicRmwOp op w addr₂ val₂ kBin) := by
  subst haddr; subst hval
  simpa only [MProg.atomicRmw, MProg.atomicRmwOp_bind, MProg.ret_bind] using
    MProgRefines.bind (MProgRefines.refl callees ro (MProg.atomicRmw op w addr₁ val₁)) hk

/-- `casOp` congruence for `MProgRefines`. -/
theorem sim_casOp_congr {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {w : MemWidth} {addr₁ addr₂ cmp₁ cmp₂ newVal₁ newVal₂ : BitVec 64}
    {kSrc kBin : List (BitVec 8) → MProg α}
    (haddr : addr₁ = addr₂) (hcmp : cmp₁ = cmp₂) (hnew : newVal₁ = newVal₂)
    (hk : ∀ bs, MProgRefines callees ro (kSrc bs) (kBin bs)) :
    MProgRefines callees ro (.casOp w addr₁ cmp₁ newVal₁ kSrc)
      (.casOp w addr₂ cmp₂ newVal₂ kBin) := by
  subst haddr; subst hcmp; subst hnew
  simpa only [MProg.cas, MProg.casOp_bind, MProg.ret_bind] using
    MProgRefines.bind (MProgRefines.refl callees ro (MProg.cas w addr₁ cmp₁ newVal₁)) hk

/-- `stxrOp` congruence for `MProgRefines`. -/
theorem sim_stxrOp_congr {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {w : MemWidth} {addr₁ addr₂ : BitVec 64} {patch₁ patch₂ : List (BitVec 8)}
    {kSrc kBin : BitVec 32 → MProg α}
    (haddr : addr₁ = addr₂) (hpatch : patch₁ = patch₂)
    (hk : ∀ st, MProgRefines callees ro (kSrc st) (kBin st)) :
    MProgRefines callees ro (.stxrOp w addr₁ patch₁ kSrc)
      (.stxrOp w addr₂ patch₂ kBin) := by
  subst haddr; subst hpatch
  simpa only [MProg.stxr, MProg.stxrOp_bind, MProg.ret_bind] using
    MProgRefines.bind (MProgRefines.refl callees ro (MProg.stxr w addr₁ patch₁)) hk

/-- Direct-call congruence allowing provably equal argument lists. -/
theorem sim_call_args_congr {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {sym : SymId} {args₁ args₂ : List Val} {rc : Nat} {kSrc kBin : List Val → MProg α}
    (hargs : args₁ = args₂)
    (hk : ∀ rv, MProgRefines callees ro (kSrc rv) (kBin rv)) :
    MProgRefines callees ro (.call sym args₁ rc kSrc) (.call sym args₂ rc kBin) := by
  subst hargs
  exact sim_call_congr hk

/-- Indirect-call congruence allowing provably equal target addresses and argument lists. -/
theorem sim_callIndirect_args_congr {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {target₁ target₂ : BitVec 64} {args₁ args₂ : List Val} {rc : Nat}
    {kSrc kBin : List Val → MProg α}
    (htgt : target₁ = target₂) (hargs : args₁ = args₂)
    (hk : ∀ rv, MProgRefines callees ro (kSrc rv) (kBin rv)) :
    MProgRefines callees ro (.callIndirect target₁ args₁ rc kSrc)
      (.callIndirect target₂ args₂ rc kBin) := by
  subst htgt; subst hargs
  exact sim_callIndirect_congr hk

/-- Direct tail-call congruence allowing provably equal argument lists. -/
theorem sim_tailCall_congr {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {sym : SymId} {args₁ args₂ : List Val} (hargs : args₁ = args₂) :
    MProgRefines callees ro (.tailCall sym args₁ : MProg α) (.tailCall sym args₂) := by
  subst hargs
  exact MProgRefines.refl callees ro _

/-- Indirect tail-call congruence allowing provably equal target addresses and argument lists. -/
theorem sim_tailCallIndirect_congr {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {target₁ target₂ : BitVec 64} {args₁ args₂ : List Val}
    (htgt : target₁ = target₂) (hargs : args₁ = args₂) :
    MProgRefines callees ro (.tailCallIndirect target₁ args₁ : MProg α)
      (.tailCallIndirect target₂ args₂) := by
  subst htgt; subst hargs
  exact MProgRefines.refl callees ro _

/-- Non-returning call congruence allowing provably equal argument lists. -/
theorem sim_callNoRet_congr {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {sym : SymId} {args₁ args₂ : List Val} (hargs : args₁ = args₂) :
    MProgRefines callees ro (.callNoRet sym args₁ : MProg α) (.callNoRet sym args₂) := by
  subst hargs
  exact MProgRefines.refl callees ro _

/-! ### `MProgPureRefines` Combinators -/

/-- Reflexivity of `MProgPureRefines` with an empty alloca prefix. -/
theorem MProgPureRefines.refl {α : Type} (ro : List ReadRegion) (p : MProg α) :
    MProgPureRefines ro [] p p :=
  fun _ _ rwOut h => ⟨rwOut, h, rfl⟩

/-- Lift an exact program equality into `MProgPureRefines` with an empty alloca prefix. -/
theorem MProgPureRefines.of_eq {α : Type} {ro : List ReadRegion}
    {pSrc pBin : MProg α} (h : pSrc = pBin) :
    MProgPureRefines ro [] pSrc pBin :=
  h ▸ MProgPureRefines.refl ro pSrc

/-- Rewrite the source program of an `MProgPureRefines` goal along an equality. -/
theorem MProgPureRefines.of_eq_left {α : Type} {ro : List ReadRegion} {rwPrefix : List RWRegion}
    {pSrc₁ pSrc₂ pBin : MProg α} (h : pSrc₁ = pSrc₂)
    (href : MProgPureRefines ro rwPrefix pSrc₂ pBin) :
    MProgPureRefines ro rwPrefix pSrc₁ pBin :=
  h ▸ href

/-- Rewrite the target program of an `MProgPureRefines` goal along an equality. -/
theorem MProgPureRefines.of_eq_right {α : Type} {ro : List ReadRegion} {rwPrefix : List RWRegion}
    {pSrc pBin₁ pBin₂ : MProg α} (h : pBin₁ = pBin₂)
    (href : MProgPureRefines ro rwPrefix pSrc pBin₁) :
    MProgPureRefines ro rwPrefix pSrc pBin₂ :=
  h ▸ href

/-- Lift pointwise `evalMProgPure` equality into `MProgPureRefines` with an empty prefix. -/
theorem MProgPureRefines.of_eval_eq {α : Type} {ro : List ReadRegion}
    {pSrc pBin : MProg α}
    (heq : ∀ rwIn, evalMProgPure ro pSrc rwIn = evalMProgPure ro pBin rwIn) :
    MProgPureRefines ro [] pSrc pBin :=
  fun rwIn _ rwOut h => ⟨rwOut, by simp only [List.nil_append]; rw [← heq rwIn]; exact h, rfl⟩

/-- Sequential `bind` congruence for `MProgPureRefines` with an empty alloca prefix. -/
theorem MProgPureRefines.of_bind_eq {α β : Type} {ro : List ReadRegion}
    {pSrc pBin : MProg α} {fSrc fBin : α → MProg β}
    (hp : MProgPureRefines ro [] pSrc pBin)
    (hf : ∀ a, MProgPureRefines ro [] (fSrc a) (fBin a)) :
    MProgPureRefines ro [] (pSrc.bind fSrc) (pBin.bind fBin) := by
  intro rwIn b rwOut h
  rw [evalMProgPure_bind] at h
  cases h1 : evalMProgPure ro pSrc rwIn with
  | none => simp [h1] at h
  | some st =>
      rcases st with ⟨a, rwMid⟩
      simp only [h1, Option.bind_some] at h
      rcases hp rwIn a rwMid h1 with ⟨rwMid', hpBin, hdrop1⟩
      simp only [List.length_nil, List.drop_zero] at hdrop1
      subst hdrop1
      rcases hf a rwMid' b rwOut h with ⟨rwOut', hfBin, hdrop2⟩
      simp only [List.length_nil, List.drop_zero] at hdrop2
      subst hdrop2
      refine ⟨rwOut', ?_, rfl⟩
      rw [evalMProgPure_bind]
      simp only [List.nil_append] at hpBin hfBin ⊢
      rw [hpBin]
      exact hfBin

/-- Transitivity of `MProgPureRefines` when the first step has an empty alloca prefix. -/
theorem MProgPureRefines.trans {α : Type} {ro : List ReadRegion} {rwPrefix : List RWRegion}
    {p1 p2 p3 : MProg α}
    (h12 : MProgPureRefines ro [] p1 p2)
    (h23 : MProgPureRefines ro rwPrefix p2 p3) :
    MProgPureRefines ro rwPrefix p1 p3 := by
  intro rwIn a rwOut h1
  rcases h12 rwIn a rwOut h1 with ⟨rwMid, h2, hdrop⟩
  simp only [List.length_nil, List.drop_zero] at hdrop
  subst hdrop
  exact h23 rwIn a rwMid h2

/-! ## 2. Automated Equivalence Tactics (`vdec_tv_pure`, `vdec_tv_pure_with`, `vdec_tv_mprog`) -/

/-- Close a leaf pure equivalence goal (after unwrapping `Option.some`, `List.cons`, `Prod.mk`,
    `Val.*`, `LoopStep.*`, and splitting conjunctions / `Iff`) using fast kernel tiers first and
    full `vdec_bv_solve` (with `exfalso` contradiction pruning and single-arg `congrArg`) as
    fallback. -/
macro "vdec_tv_pure_leaf" : tactic =>
  `(tactic| (
    try simp only [Option.some.injEq, List.cons.injEq, Prod.mk.injEq,
      VDec.IR.Val.i64.injEq, VDec.IR.Val.i32.injEq, VDec.IR.Val.v128.injEq,
      VDec.High.LoopStep.cont.injEq, VDec.High.LoopStep.done.injEq,
      and_true, true_and]
    all_goals (try repeat' constructor)
    all_goals (first
      | rfl
      | assumption
      | contradiction
      | omega
      | vdec_bv_solve_fast
      | (exfalso; vdec_bv_solve_fast)
      | (apply congrArg
         try simp only [Option.some.injEq, List.cons.injEq, Prod.mk.injEq,
           VDec.IR.Val.i64.injEq, VDec.IR.Val.i32.injEq, VDec.IR.Val.v128.injEq,
           VDec.High.LoopStep.cont.injEq, VDec.High.LoopStep.done.injEq,
           and_true, true_and]
         all_goals (try repeat' constructor)
         all_goals (first | rfl | vdec_bv_solve_fast | vdec_bv_solve))
      | (exfalso; vdec_bv_solve)
      | vdec_bv_solve)))

/-- Fast early closer / contradictory-branch pruner run after each `if`/`match` split inside
    `vdec_tv_pure` (never invokes Tier-5 `bv_kernel`). -/
macro "vdec_tv_pure_try_fast" : tactic =>
  `(tactic| (
    focus (
      try vdec_fuse at *
      try simp only [ite_true, ite_false, Bool.true_eq_false, Bool.false_eq_true,
        Option.some.injEq, List.cons.injEq, Prod.mk.injEq,
        VDec.IR.Val.i64.injEq, VDec.IR.Val.i32.injEq, VDec.IR.Val.v128.injEq,
        VDec.High.LoopStep.cont.injEq, VDec.High.LoopStep.done.injEq,
        and_true, true_and] at *
      first
        | rfl
        | assumption
        | contradiction
        | omega
        | (exfalso; vdec_bv_solve_fast)
        | (all_goals (try repeat' constructor)
           all_goals (first
             | rfl
             | assumption
             | contradiction
             | omega
             | vdec_bv_solve_fast
             | (apply congrArg
                try simp only [Option.some.injEq, List.cons.injEq, Prod.mk.injEq,
                  VDec.IR.Val.i64.injEq, VDec.IR.Val.i32.injEq, VDec.IR.Val.v128.injEq,
                  VDec.High.LoopStep.cont.injEq, VDec.High.LoopStep.done.injEq,
                  and_true, true_and]
                all_goals (try repeat' constructor)
                all_goals (first | rfl | vdec_bv_solve_fast)))))))

/-- Single bounded split-and-prune step for `vdec_tv_pure`. -/
macro "vdec_tv_pure_step" : tactic =>
  `(tactic| (
    first
      | vdec_tv_pure_try_fast
      | (split <;> try vdec_tv_pure_try_fast)))

/-- Automated pure bitvector + branch equivalence prover (strictly kernel-checked).
    Introduces binders, fuses ARM64 flags (`vdec_fuse`), unwraps `Option`/`List Val`/`Prod`/
    `LoopStep` containers, performs up to 8 levels of bounded `if`/`match` splitting with early
    contradictory branch pruning, and closes remaining leaves via `rfl` / `omega` /
    `vdec_bv_solve_fast` / `vdec_bv_solve`. -/
macro "vdec_tv_pure" : tactic =>
  `(tactic| (
    try intros
    try vdec_fuse at *
    try simp only [Option.some.injEq, List.cons.injEq, Prod.mk.injEq,
      VDec.IR.Val.i64.injEq, VDec.IR.Val.i32.injEq, VDec.IR.Val.v128.injEq,
      VDec.High.LoopStep.cont.injEq, VDec.High.LoopStep.done.injEq,
      and_true, true_and]
    all_goals (try repeat' constructor)
    all_goals (
      try (vdec_tv_pure_step <;>
        try (vdec_tv_pure_step <;>
          try (vdec_tv_pure_step <;>
            try (vdec_tv_pure_step <;>
              try (vdec_tv_pure_step <;>
                try (vdec_tv_pure_step <;>
                  try (vdec_tv_pure_step <;>
                    try vdec_tv_pure_step)))))))
      all_goals vdec_tv_pure_leaf)))

/-- Unfold the given definitions (`dsimp only [...]`) and discharge the resulting pure equivalence
    goal via `vdec_tv_pure`. -/
macro "vdec_tv_pure_with" "[" ids:Lean.Parser.Tactic.simpLemma,* "]" : tactic =>
  `(tactic| (
    try intros
    try dsimp only [$ids,*]
    vdec_tv_pure))

/-- Normalize monad laws and flags on `MProgRefines` / `MProgSim` goals without unfolding smart
    constructors prematurely. -/
macro "vdec_tv_mprog_norm" : tactic =>
  `(tactic| (
    try intros
    try vdec_fuse at *
    try simp only [MProg.ret_bind, MProg.fail_bind, MProg.bind_ret, MProg.bind_assoc,
      MProg.map, ite_true, ite_false]))

/-- Single structural progress step for `vdec_tv_mprog`. -/
macro "vdec_tv_mprog_step" : tactic =>
  `(tactic| (
    vdec_tv_mprog_norm
    first
      | assumption
      | contradiction
      | exact MProgRefines.refl _ _ _
      | exact MProgRefines.fail_left _ _ _
      | exact MProgSim.refl _ _ _
      | (apply MProgRefines.of_pure_ret; vdec_tv_pure)
      | (apply MProgSim.ret_refl; assumption)
      | (refine MProgSim.of_pure_ret ?_ ?_; focus assumption; focus vdec_tv_pure)
      | (refine sim_undef64_congr (fun _ => ?_))
      | (refine sim_readMem_congr ?_ (fun _ => ?_); focus vdec_tv_pure)
      | (refine sim_readMem16_congr ?_ (fun _ => ?_); focus vdec_tv_pure)
      | (refine sim_readMem32_congr ?_ (fun _ => ?_); focus vdec_tv_pure)
      | (refine sim_writeMem_congr ?_ ?_ ?_; focus vdec_tv_pure; focus vdec_tv_pure)
      | (refine sim_readAtomic_congr ?_ (fun _ => ?_); focus vdec_tv_pure)
      | (refine sim_writeAtomic_congr ?_ ?_ ?_; focus vdec_tv_pure; focus vdec_tv_pure)
      | (refine sim_atomicRmwOp_congr ?_ ?_ (fun _ => ?_); focus vdec_tv_pure; focus vdec_tv_pure)
      | (refine sim_casOp_congr ?_ ?_ ?_ (fun _ => ?_);
           focus vdec_tv_pure; focus vdec_tv_pure; focus vdec_tv_pure)
      | (refine sim_stxrOp_congr ?_ ?_ (fun _ => ?_); focus vdec_tv_pure; focus vdec_tv_pure)
      | (refine sim_call_congr (fun _ => ?_))
      | (refine sim_call_args_congr ?_ (fun _ => ?_); focus vdec_tv_pure)
      | (refine sim_callIndirect_congr (fun _ => ?_))
      | (refine sim_callIndirect_args_congr ?_ ?_ (fun _ => ?_);
           focus vdec_tv_pure; focus vdec_tv_pure)
      | (refine sim_tailCall_congr ?_; focus vdec_tv_pure)
      | (refine sim_tailCallIndirect_congr ?_ ?_; focus vdec_tv_pure; focus vdec_tv_pure)
      | (refine sim_callNoRet_congr ?_; focus vdec_tv_pure)
      | (refine MProgRefines.ite ?_ ?_)
      | (refine MProgRefines.ite_prop ?_ ?_)
      | (refine MProgRefines.ite_congr ?_ ?_ ?_; focus vdec_tv_pure_try_fast)
      | (refine MProgRefines.ite_prop_congr ?_ ?_ ?_; focus vdec_tv_pure_try_fast)
      | (simp only [MProg.load, MProg.load16, MProg.load32, MProg.store,
           MProg.loadAtomic, MProg.storeAtomic, MProg.atomicRmw, MProg.cas, MProg.stxr,
           MProg.doCall, MProg.doCallIndirect, MProg.undef64M,
           MProg.undef64_bind, MProg.readMem_bind, MProg.readMem16_bind, MProg.readMem32_bind,
           MProg.writeMem_bind, MProg.readAtomic_bind, MProg.writeAtomic_bind,
           MProg.atomicRmwOp_bind, MProg.casOp_bind, MProg.stxrOp_bind,
           MProg.call_bind, MProg.callIndirect_bind, MProg.tailCall_bind,
           MProg.tailCallIndirect_bind, MProg.callNoRet_bind, MProg.ret_bind])
      | (refine MProgRefines.bind ?_ (fun _ => ?_))
      | (refine MProgSim.ite ?_ ?_)
      | (refine MProgSim.ite_prop ?_ ?_)
      | (refine MProgSim.ite_congr ?_ ?_ ?_; focus vdec_tv_pure_try_fast)
      | (refine MProgSim.ite_prop_congr ?_ ?_ ?_; focus vdec_tv_pure_try_fast)
      | (refine MProgSim.bind ?_ (fun _ => ?_))
      | (exfalso; vdec_tv_pure_try_fast)
      | split
      | (apply MProgRefines.of_eq; vdec_tv_pure)
      | (apply MProgSim.of_eq; vdec_tv_pure)))

/-- Structural `MProgRefines` / `MProgSim` automation tactic: normalizes monad laws and flags,
    applies reflexivity, `of_eq`, `bind`, `ite` / `ite_congr`, memory/call/atomic congruence
    lemmas, and discharges pure side obligations via `vdec_tv_pure`. -/
macro "vdec_tv_mprog" : tactic =>
  `(tactic| (
    repeat (any_goals vdec_tv_mprog_step)))

/-! ## 3. Structured Loop, Fuel-Monotonicity, Unrolling, LICM, & Inlining Auto-Combinators -/

/-! ### Lockstep `whileStepM` Simulation & Fuel Monotonicity -/

/-- Arbitrary-trip-count lockstep simulation for `whileStepM` loops under `MProgRefines`. -/
theorem sim_whileStepM_lockstep {σ ρ : Type} (callees : CalleeEnv) (ro : List SepRegion)
    (stepSrc stepBin : σ → MProg (VDec.High.LoopStep σ ρ))
    (hstep : ∀ s, MProgRefines callees ro (stepSrc s) (stepBin s)) :
    ∀ (fuel : Nat) (s : σ),
      MProgRefines callees ro (whileStepM stepSrc fuel s) (whileStepM stepBin fuel s)
  | 0, _ => MProgRefines.refl callees ro .fail
  | fuel + 1, s => by
      simp only [whileStepM_succ]
      refine MProgRefines.bind (hstep s) ?_
      intro res
      cases res with
      | cont s' => exact sim_whileStepM_lockstep callees ro stepSrc stepBin hstep fuel s'
      | done r => exact MProgRefines.refl callees ro (.ret r)

/-- Fuel monotonicity for `whileStepM` under `MProgRefines`: increasing fuel strictly refines
    a smaller-fuel loop (crucial when comparing different compiler fuel formulas). -/
theorem MProgRefines.whileStepM_fuel_mono {σ ρ : Type} (callees : CalleeEnv) (ro : List SepRegion)
    (step : σ → MProg (VDec.High.LoopStep σ ρ)) :
    ∀ {f1 f2 : Nat} (_hle : f1 ≤ f2) (s : σ),
      MProgRefines callees ro (whileStepM step f1 s) (whileStepM step f2 s)
  | 0, f2, _, s => MProgRefines.fail_left callees ro (whileStepM step f2 s)
  | _ + 1, 0, hle, _ => by omega
  | f1 + 1, f2 + 1, hle, s => by
      simp only [whileStepM_succ]
      refine MProgRefines.bind (MProgRefines.refl callees ro (step s)) ?_
      intro res
      cases res with
      | cont s' =>
          exact MProgRefines.whileStepM_fuel_mono callees ro step (Nat.le_of_succ_le_succ hle) s'
      | done r => exact MProgRefines.refl callees ro (.ret r)

/-- Combined lockstep simulation + fuel monotonicity (`f1 ≤ f2`) for `whileStepM` under
    `MProgRefines`. -/
theorem sim_whileStepM_lockstep_fuel {σ ρ : Type} (callees : CalleeEnv) (ro : List SepRegion)
    (stepSrc stepBin : σ → MProg (VDec.High.LoopStep σ ρ))
    (hstep : ∀ s, MProgRefines callees ro (stepSrc s) (stepBin s))
    {f1 f2 : Nat} (hle : f1 ≤ f2) (s : σ) :
    MProgRefines callees ro (whileStepM stepSrc f1 s) (whileStepM stepBin f2 s) :=
  MProgRefines.trans
    (sim_whileStepM_lockstep callees ro stepSrc stepBin hstep f1 s)
    (MProgRefines.whileStepM_fuel_mono callees ro stepBin hle s)

/-- State-relational lockstep simulation + fuel monotonicity for `whileStepM` under `MProgRefines`
    when source and binary use different loop state representations linked by `SRel : σ₁ → σ₂ → Prop`
    (e.g., induction-variable strength reduction). -/
theorem sim_whileStepM_lockstep_state {σ₁ σ₂ ρ : Type} (callees : CalleeEnv) (ro : List SepRegion)
    (SRel : σ₁ → σ₂ → Prop)
    (stepSrc : σ₁ → MProg (VDec.High.LoopStep σ₁ ρ))
    (stepBin : σ₂ → MProg (VDec.High.LoopStep σ₂ ρ))
    (hstep : ∀ s₁ s₂ (kSrc : σ₁ → MProg ρ) (kBin : σ₂ → MProg ρ),
      SRel s₁ s₂ →
      (∀ s₁' s₂', SRel s₁' s₂' → MProgRefines callees ro (kSrc s₁') (kBin s₂')) →
      MProgRefines callees ro
        ((stepSrc s₁).bind fun | .cont s₁' => kSrc s₁' | .done r => .ret r)
        ((stepBin s₂).bind fun | .cont s₂' => kBin s₂' | .done r => .ret r)) :
    ∀ {f1 f2 : Nat} (_hle : f1 ≤ f2) {s₁ : σ₁} {s₂ : σ₂},
      SRel s₁ s₂ →
      MProgRefines callees ro (whileStepM stepSrc f1 s₁) (whileStepM stepBin f2 s₂)
  | 0, f2, _, _, s₂, _ => MProgRefines.fail_left callees ro (whileStepM stepBin f2 s₂)
  | _ + 1, 0, hle, _, _, _ => by omega
  | f1 + 1, f2 + 1, hle, s₁, s₂, hrel => by
      simp only [whileStepM_succ]
      exact hstep s₁ s₂ (whileStepM stepSrc f1) (whileStepM stepBin f2) hrel
        (fun s₁' s₂' hrel' =>
          sim_whileStepM_lockstep_state callees ro SRel stepSrc stepBin hstep
            (Nat.le_of_succ_le_succ hle) hrel')

/-- Arbitrary-trip-count relational lockstep simulation for `whileStepM` under `MProgSim` over
    any frame-preserving region relation `R`. -/
theorem sim_whileStepM_lockstep_rel {σ ρ : Type} (callees : CalleeEnv) (ro : List SepRegion)
    {R : List RWRegion → List RWRegion → Prop} (hRF : RegionRelFrame R)
    (stepSrc stepBin : σ → MProg (VDec.High.LoopStep σ ρ))
    (hstep : ∀ s, MProgSim callees ro R (stepSrc s) (stepBin s)) :
    ∀ (fuel : Nat) (s : σ),
      MProgSim callees ro R (whileStepM stepSrc fuel s) (whileStepM stepBin fuel s)
  | 0, _ => MProgSim.fail_left callees ro hRF .fail
  | fuel + 1, s => by
      simp only [whileStepM_succ]
      refine MProgSim.bind (hstep s) ?_
      intro res
      cases res with
      | cont s' => exact sim_whileStepM_lockstep_rel callees ro hRF stepSrc stepBin hstep fuel s'
      | done r => exact MProgSim.ret_refl hRF r

/-- Combined relational lockstep simulation + fuel monotonicity (`f1 ≤ f2`) for `whileStepM`
    under `MProgSim` over any frame-preserving region relation `R`. -/
theorem sim_whileStepM_lockstep_rel_fuel {σ ρ : Type} (callees : CalleeEnv) (ro : List SepRegion)
    {R : List RWRegion → List RWRegion → Prop} (hRF : RegionRelFrame R)
    (stepSrc stepBin : σ → MProg (VDec.High.LoopStep σ ρ))
    (hstep : ∀ s, MProgSim callees ro R (stepSrc s) (stepBin s)) :
    ∀ {f1 f2 : Nat} (_hle : f1 ≤ f2) (s : σ),
      MProgSim callees ro R (whileStepM stepSrc f1 s) (whileStepM stepBin f2 s)
  | 0, f2, _, s => MProgSim.fail_left callees ro hRF (whileStepM stepBin f2 s)
  | _ + 1, 0, hle, _ => by omega
  | f1 + 1, f2 + 1, hle, s => by
      simp only [whileStepM_succ]
      refine MProgSim.bind (hstep s) ?_
      intro res
      cases res with
      | cont s' =>
          exact sim_whileStepM_lockstep_rel_fuel callees ro hRF stepSrc stepBin hstep
            (Nat.le_of_succ_le_succ hle) s'
      | done r => exact MProgSim.ret_refl hRF r

/-- Relational `MProgSim` lockstep simulation for `whileStepM` with an explicit state map
    `f : σ₁ → σ₂` and fuel monotonicity `f1 ≤ f2`. -/
theorem sim_whileStepM_lockstep_map_rel {σ₁ σ₂ ρ : Type} (callees : CalleeEnv) (ro : List SepRegion)
    {R : List RWRegion → List RWRegion → Prop} (hRF : RegionRelFrame R)
    (f : σ₁ → σ₂)
    (stepSrc : σ₁ → MProg (VDec.High.LoopStep σ₁ ρ))
    (stepBin : σ₂ → MProg (VDec.High.LoopStep σ₂ ρ))
    (hstep : ∀ s₁ (kSrc : σ₁ → MProg ρ) (kBin : σ₂ → MProg ρ),
      (∀ s₁', MProgSim callees ro R (kSrc s₁') (kBin (f s₁'))) →
      MProgSim callees ro R
        ((stepSrc s₁).bind fun | .cont s₁' => kSrc s₁' | .done r => .ret r)
        ((stepBin (f s₁)).bind fun | .cont s₂' => kBin s₂' | .done r => .ret r)) :
    ∀ {f1 f2 : Nat} (_hle : f1 ≤ f2) (s₁ : σ₁),
      MProgSim callees ro R (whileStepM stepSrc f1 s₁) (whileStepM stepBin f2 (f s₁))
  | 0, f2, _, s₁ => MProgSim.fail_left callees ro hRF (whileStepM stepBin f2 (f s₁))
  | _ + 1, 0, hle, _ => by omega
  | f1 + 1, f2 + 1, hle, s₁ => by
      simp only [whileStepM_succ]
      exact hstep s₁ (whileStepM stepSrc f1) (whileStepM stepBin f2)
        (fun s₁' =>
          sim_whileStepM_lockstep_map_rel callees ro hRF f stepSrc stepBin hstep
            (Nat.le_of_succ_le_succ hle) s₁')

/-! ### Ergonomic Arbitrary-Trip-Count `k`-Way Loop Unrolling -/

/-- Ergonomic wrapper around `sim_loop_unroll_k` for `forRangeM n stepSrc s` vs an unrolled
    `n / k` chunk loop followed by an `n % k` remainder epilogue (for arbitrary trip count `n`
    and `0 < k`), requiring only chunk refinement `hchunk` and per-step epilogue refinement `hrem`. -/
theorem sim_forRangeM_unroll_k_auto {σ : Type} (callees : CalleeEnv) (ro : List SepRegion)
    (n k : Nat) (_hk : 0 < k)
    (stepSrc : Nat → σ → MProg σ)
    (stepChunk : Nat → σ → MProg σ)
    (stepRem : Nat → σ → MProg σ)
    (hchunk : ∀ q st, q < n / k →
      MProgRefines callees ro (forRangeFromM (q * k) k stepSrc st) (stepChunk q st))
    (hrem : ∀ i st, (n / k) * k ≤ i → i < n →
      MProgRefines callees ro (stepSrc i st) (stepRem i st))
    (s : σ) :
    MProgRefines callees ro
      (forRangeM n stepSrc s)
      ((forRangeM (n / k) stepChunk s).bind
        (forRangeFromM ((n / k) * k) (n % k) stepRem)) := by
  refine sim_loop_unroll_k callees ro 0 n k stepSrc stepChunk
    (forRangeFromM ((n / k) * k) (n % k) stepRem) ?_ ?_ s
  · intro q st hq
    simpa only [Nat.zero_add] using hchunk q st hq
  · intro st
    simp only [Nat.zero_add]
    refine sim_forRangeFromM_lockstep callees ro ((n / k) * k) (n % k) stepSrc stepRem ?_ st
    intro i st' hlo hhi
    exact hrem i st' hlo (by have := Nat.div_add_mod' n k; omega)

/-- Relational (`MProgSim`) variant of `sim_forRangeM_unroll_k_auto` over any frame-preserving
    region relation `R`. -/
theorem sim_forRangeM_unroll_k_auto_rel {σ : Type} (callees : CalleeEnv) (ro : List SepRegion)
    {R : List RWRegion → List RWRegion → Prop} (hRF : RegionRelFrame R)
    (n k : Nat) (_hk : 0 < k)
    (stepSrc : Nat → σ → MProg σ)
    (stepChunk : Nat → σ → MProg σ)
    (stepRem : Nat → σ → MProg σ)
    (hchunk : ∀ q st, q < n / k →
      MProgSim callees ro R (forRangeFromM (q * k) k stepSrc st) (stepChunk q st))
    (hrem : ∀ i st, (n / k) * k ≤ i → i < n →
      MProgSim callees ro R (stepSrc i st) (stepRem i st))
    (s : σ) :
    MProgSim callees ro R
      (forRangeM n stepSrc s)
      ((forRangeM (n / k) stepChunk s).bind
        (forRangeFromM ((n / k) * k) (n % k) stepRem)) := by
  refine sim_loop_unroll_k_rel callees ro hRF 0 n k stepSrc stepChunk
    (forRangeFromM ((n / k) * k) (n % k) stepRem) ?_ ?_ s
  · intro q st hq
    simpa only [Nat.zero_add] using hchunk q st hq
  · intro st
    simp only [Nat.zero_add]
    refine sim_forRangeFromM_lockstep_rel callees ro hRF ((n / k) * k) (n % k) stepSrc stepRem ?_ st
    intro i st' hlo hhi
    exact hrem i st' hlo (by have := Nat.div_add_mod' n k; omega)

/-! ### Unconditional Read-Only LICM Hoisting (Works Even on 0-Iteration Loops) -/

private theorem memWidth_bytes_pos (w : MemWidth) : 0 < w.bytes := by
  cases w <;> decide

private theorem rwRegionsOwn_ro_overlap_false {ro : List SepRegion}
    {addr : BitVec 64} {w : MemWidth} {bs : List (BitVec 8)}
    (hro : readMemRegions (sepRegionsToMem ro) addr w = some bs) :
    ∀ (rw : List RWRegion),
      readRWRegions rw addr w ≠ .miss →
      rwRegionsOwn rw ∗ regionsOwn ro ⊢ ⌜False⌝
  | [], hne => False.elim (hne rfl)
  | (base, obs) :: rest, hne => by
      rcases readMemRegions_sound hro with ⟨dq, Rro, hlen, hfwd, _⟩
      have hwpos : 0 < w.bytes := memWidth_bytes_pos w
      by_cases hfit : (addr - base).toNat + w.bytes ≤ obs.length
      · have hobsPos : 0 < obs.length := by omega
        have hstep : rwRegionsOwn ((base, obs) :: rest) ∗ regionsOwn ro ⊢
            (rwBytesOwn base obs ∗ ptsTo addr dq bs) ∗ (rwRegionsOwn rest ∗ Rro) := by
          simp only [rwRegionsOwn]
          refine Entails.trans (sepConj_mono Entails.rfl hfwd) ?_
          exact Entails.of_eq (by sep_perm)
        have hva : rwBytesOwn base obs ∗ ptsTo addr dq bs ⊢
            ⌜base.toNat + obs.length ≤ USER_VA_LIMIT⌝ ∗
              (rwBytesOwn base obs ∗ ptsTo addr dq bs) := by
          refine Entails.trans (sepConj_mono (assert_pure_left (rwBytesOwn_va_bound hobsPos))
            Entails.rfl) ?_
          exact Entails.of_eq (by sep_perm)
        refine Entails.trans hstep ?_
        refine Entails.trans (sepConj_mono hva Entails.rfl) ?_
        have hperm1 :
            ((⌜base.toNat + obs.length ≤ USER_VA_LIMIT⌝ ∗
                (rwBytesOwn base obs ∗ ptsTo addr dq bs)) ∗
              (rwRegionsOwn rest ∗ Rro)) =
            (⌜base.toNat + obs.length ≤ USER_VA_LIMIT⌝ ∗
              ((rwBytesOwn base obs ∗ ptsTo addr dq bs) ∗ (rwRegionsOwn rest ∗ Rro))) := by
          sep_perm
        rw [hperm1]
        refine pure_sepConj_elim_left (fun hvaBnd => ?_)
        refine Entails.trans (sepConj_mono (rwBytesOwn_disjoint_ptsTo base obs addr dq bs)
          Entails.rfl) ?_
        refine pure_sepConj_elim_left (fun hdisj => ?_)
        have hfalse : False := by
          have hvaNum : USER_VA_LIMIT = 2 ^ 48 := rfl
          have hsub : (addr - base).toNat =
              (2 ^ 64 - base.toNat + addr.toNat) % 2 ^ 64 := BitVec.toNat_sub addr base
          have haddrLt : addr.toNat < 2 ^ 64 := addr.isLt
          have hbaseLt : base.toNat < 2 ^ 64 := base.isLt
          have hle : base.toNat ≤ addr.toNat := by
            by_cases h : base.toNat ≤ addr.toNat
            · exact h
            · have hlt' : addr.toNat < base.toNat := Nat.lt_of_not_ge h
              have hmod : (2 ^ 64 - base.toNat + addr.toNat) % 2 ^ 64 =
                  2 ^ 64 - base.toNat + addr.toNat := Nat.mod_eq_of_lt (by omega)
              rw [hmod] at hsub
              omega
          have hoff : (addr - base).toNat = addr.toNat - base.toNat := by
            have h1 : 2 ^ 64 - base.toNat + addr.toNat =
                (addr.toNat - base.toNat) + 2 ^ 64 := by omega
            rw [h1, Nat.add_mod_right, Nat.mod_eq_of_lt (by omega)] at hsub
            exact hsub
          omega
        exact False.elim hfalse
      · have hrest : readRWRegions rest addr w ≠ .miss := by
          intro hmiss
          apply hne
          simp only [readRWRegions, hfit, decide_false, Bool.false_eq_true, ↓reduceIte, hmiss]
        have ih := rwRegionsOwn_ro_overlap_false hro rest hrest
        simp only [rwRegionsOwn]
        have hperm2 : ((rwBytesOwn base obs ∗ rwRegionsOwn rest) ∗ regionsOwn ro) =
            ((rwRegionsOwn rest ∗ regionsOwn ro) ∗ rwBytesOwn base obs) := by sep_perm
        rw [hperm2]
        refine Entails.trans (sepConj_mono ih Entails.rfl) ?_
        exact pure_sepConj_elim_left False.elim

/-- Unconditionally introduce a read from a read-only region `ro`: if `addr` is present in `ro`
    with value `bs`, any continuation `k bs` is refined by `(MProg.load addr w).bind k` even when
    `rw` is arbitrary (any `rw` overlapping `addr` contradicts `rwRegionsOwn rw ∗ regionsOwn ro`). -/
theorem sim_readMem_ro_intro {α : Type} (callees : CalleeEnv) (ro : List SepRegion)
    (addr : BitVec 64) (w : MemWidth) (bs : List (BitVec 8))
    (k : List (BitVec 8) → MProg α)
    (hro : readMemRegions (sepRegionsToMem ro) addr w = some bs) :
    MProgRefines callees ro (k bs) ((MProg.load addr w).bind k) := by
  intro tailPost rw P Q _ hsrc
  simp only [MProg.load, MProg.readMem_bind, MProg.ret_bind]
  cases hrw : readRWRegions rw addr w with
  | miss =>
      have hread : readStateMem (sepRegionsToMem ro) rw addr w = some bs := by
        simp only [readStateMem, hrw, hro]
      exact MProgOk.readMem hread hsrc
  | hit _ =>
      have hfalse : rwRegionsOwn rw ∗ regionsOwn ro ⊢ ⌜False⌝ :=
        rwRegionsOwn_ro_overlap_false hro rw (by rw [hrw]; intro h; cases h)
      have hupd : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢
          |==> (rwRegionsOwn rw ∗ regionsOwn ro ∗ (⌜False⌝ ∗ P)) := by
        have h1 : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ ⌜False⌝ := by
          have hassoc : (rwRegionsOwn rw ∗ regionsOwn ro ∗ P) =
              ((rwRegionsOwn rw ∗ regionsOwn ro) ∗ P) := by sep_perm
          rw [hassoc]
          exact Entails.trans (sepConj_mono hfalse Entails.rfl) (pure_sepConj_elim_left False.elim)
        exact Entails.trans h1 (false_elim _)
      exact MProgOk.bupd hupd (MProgOk.pure_left False.elim)
  | uninit =>
      have hfalse : rwRegionsOwn rw ∗ regionsOwn ro ⊢ ⌜False⌝ :=
        rwRegionsOwn_ro_overlap_false hro rw (by rw [hrw]; intro h; cases h)
      have hupd : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢
          |==> (rwRegionsOwn rw ∗ regionsOwn ro ∗ (⌜False⌝ ∗ P)) := by
        have h1 : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ ⌜False⌝ := by
          have hassoc : (rwRegionsOwn rw ∗ regionsOwn ro ∗ P) =
              ((rwRegionsOwn rw ∗ regionsOwn ro) ∗ P) := by sep_perm
          rw [hassoc]
          exact Entails.trans (sepConj_mono hfalse Entails.rfl) (pure_sepConj_elim_left False.elim)
        exact Entails.trans h1 (false_elim _)
      exact MProgOk.bupd hupd (MProgOk.pure_left False.elim)

/-- Eliminating repeated read-only loads inside `whileStepM` once `bs` is known from `ro`. -/
theorem sim_licm_hoist_whileStepM_elim {σ ρ : Type} (callees : CalleeEnv) (ro : List SepRegion)
    (addr : BitVec 64) (w : MemWidth) (bs : List (BitVec 8))
    (step : List (BitVec 8) → σ → MProg (VDec.High.LoopStep σ ρ))
    (hro : readMemRegions (sepRegionsToMem ro) addr w = some bs)
    (fuel : Nat) (s : σ) :
    MProgRefines callees ro
      (whileStepM (fun st => (MProg.load addr w).bind (fun v => step v st)) fuel s)
      (whileStepM (step bs) fuel s) :=
  sim_whileStepM_lockstep callees ro _ _
    (fun st => sim_readMem_ro_elim callees ro addr w bs (fun v => step v st) hro) fuel s

/-- Direct one-call read-only LICM hoisting for `whileStepM`: hoists `MProg.load addr w` before
    the loop (working for arbitrary `fuel`, including `0`) given `readMemRegions ... = some bs`
    and single-step refinement `stepSrc s ⊑ stepBin bs s`. -/
theorem sim_licm_hoist_whileStepM_ro {σ ρ : Type} (callees : CalleeEnv) (ro : List SepRegion)
    (addr : BitVec 64) (w : MemWidth) (bs : List (BitVec 8))
    (stepSrc : σ → MProg (VDec.High.LoopStep σ ρ))
    (stepBin : List (BitVec 8) → σ → MProg (VDec.High.LoopStep σ ρ))
    (hro : readMemRegions (sepRegionsToMem ro) addr w = some bs)
    (hstep : ∀ s, MProgRefines callees ro (stepSrc s) (stepBin bs s))
    (fuel : Nat) (s : σ) :
    MProgRefines callees ro
      (whileStepM stepSrc fuel s)
      ((MProg.load addr w).bind fun bs' => whileStepM (stepBin bs') fuel s) :=
  MProgRefines.trans
    (sim_whileStepM_lockstep callees ro stepSrc (stepBin bs) hstep fuel s)
    (sim_readMem_ro_intro callees ro addr w bs (fun bs' => whileStepM (stepBin bs') fuel s) hro)

/-- Direct one-call read-only LICM hoisting for `forRangeM n`: hoists `MProg.load addr w` before
    the loop (working even when `n = 0` because `ro` already contains `addr`) given
    `readMemRegions ... = some bs` and per-iteration refinement `stepSrc i s ⊑ stepBin bs i s`. -/
theorem sim_licm_hoist_forRangeM_ro {σ : Type} (callees : CalleeEnv) (ro : List SepRegion)
    (addr : BitVec 64) (w : MemWidth) (bs : List (BitVec 8))
    (n : Nat)
    (stepSrc : Nat → σ → MProg σ)
    (stepBin : List (BitVec 8) → Nat → σ → MProg σ)
    (hro : readMemRegions (sepRegionsToMem ro) addr w = some bs)
    (hstep : ∀ i s, i < n → MProgRefines callees ro (stepSrc i s) (stepBin bs i s))
    (s : σ) :
    MProgRefines callees ro
      (forRangeM n stepSrc s)
      ((MProg.load addr w).bind fun bs' => forRangeM n (stepBin bs') s) :=
  MProgRefines.trans
    (sim_forRangeM_lockstep callees ro n stepSrc (stepBin bs) hstep s)
    (sim_readMem_ro_intro callees ro addr w bs (fun bs' => forRangeM n (stepBin bs') s) hro)

/-! ### Callee Inlining Auto-Combinators -/

/-- Standalone callee-inlining wrapper around `sim_inline_callee` for `MProg.doCall sym args rc`. -/
theorem sim_inline_callee_auto (callees : CalleeEnv) (ro : List SepRegion)
    (sym : SymId) (args : List Val) (rc : Nat)
    (bodyInlined : MProg (List Val))
    (hbody : ∀ (spec : IRCallSpec) (rw : List RWRegion) (P R : SepProp),
      callees.hasCall sym spec →
      (rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> (spec.pre args ∗ R)) →
      MProgOk callees ro (fun _ => ⌜False⌝) bodyInlined rw P
        (fun rv _ => ⌜rv.length = rc ∧ ∀ v ∈ rv, ∃ x : BitVec 64, v = .i64 x⌝ ∗
          spec.post args rv ∗ R) (some ⌜False⌝)) :
    MProgRefines callees ro (MProg.doCall sym args rc) bodyInlined := by
  simpa only [MProg.doCall, MProg.bind_ret] using
    sim_inline_callee callees ro sym args rc bodyInlined .ret hbody

/-- Continuation-aware callee-inlining wrapper around `sim_inline_callee` for
    `(MProg.doCall sym args rc).bind kSrc` (definitionally equal to `.call sym args rc kSrc`)
    refined by `bodyInlined.bind kBin`. -/
theorem sim_inline_callee_bind {α : Type} (callees : CalleeEnv) (ro : List SepRegion)
    (sym : SymId) (args : List Val) (rc : Nat)
    (bodyInlined : MProg (List Val)) (kSrc kBin : List Val → MProg α)
    (hbody : ∀ (spec : IRCallSpec) (rw : List RWRegion) (P R : SepProp),
      callees.hasCall sym spec →
      (rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> (spec.pre args ∗ R)) →
      MProgOk callees ro (fun _ => ⌜False⌝) bodyInlined rw P
        (fun rv _ => ⌜rv.length = rc ∧ ∀ v ∈ rv, ∃ x : BitVec 64, v = .i64 x⌝ ∗
          spec.post args rv ∗ R) (some ⌜False⌝))
    (hk : ∀ rv, MProgRefines callees ro (kSrc rv) (kBin rv)) :
    MProgRefines callees ro ((MProg.doCall sym args rc).bind kSrc) (bodyInlined.bind kBin) :=
  MProgRefines.bind (sim_inline_callee_auto callees ro sym args rc bodyInlined hbody) hk

/-! ## 4. Top-Level One-Line `CodeAtom → Carbon.AbiCallOk` Transfer Theorems -/

/-- One-line `CodeAtom → Carbon.AbiCallOk` transfer for a pure register-only specification `srcFn`
    given the binary's emitted `evalPureFuel` equation (`hbinPure`) and a pure equivalence proof
    `hEquiv : ∀ rb, preP rb → srcFn rb = binPure rb`. -/
theorem liftFnAtom_autoEquiv_pure_reg
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (srcFn binPure : MachineRegs → BitVec 64)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 1)
    (honly : OnlyArgsRets argCount 1
      (pureRegAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP srcFn))
    (hbinPure : ∀ rb : MachineRegs, preP rb →
      evalPureFuel fn (symAddrOfSigs pl m.symSigs) []
        (fuelOf rb) fn.entry (readCallArgVals rb argCount) = some [.i64 (binPure rb)])
    (hEquiv : ∀ rb : MachineRegs, preP rb → srcFn rb = binPure rb)
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (pureRegAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP srcFn) :=
  liftFnAtom_pure_reg_sound atom m hints fn argCount preP srcFn fuelOf
    hctx hdec hall64 hentryBin hlocs hrets honly
    (fun rb hpre => by rw [hEquiv rb hpre]; exact hbinPure rb hpre)
    harg hnoAllocas

/-- One-line `CodeAtom → Carbon.AbiCallOk` transfer for a pure read-only specification `srcFn`
    given the binary's emitted `evalPureFuel` equation (`hbinPure`) and a pure equivalence proof
    `hEquiv : ∀ rb, preP rb → srcFn rb = binPure rb`. -/
theorem liftFnAtom_autoEquiv_pure
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (regsOf : MachineRegs → List SepRegion)
    (srcFn binPure : MachineRegs → BitVec 64)
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 1)
    (honly : OnlyArgsRets argCount 1
      (pureAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP regsOf srcFn))
    (hbinPure : ∀ rb : MachineRegs, preP rb →
      evalPureFuel fn (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (regsOf rb))
        (fuelOf rb) fn.entry (readCallArgVals rb argCount) = some [.i64 (binPure rb)])
    (hEquiv : ∀ rb : MachineRegs, preP rb → srcFn rb = binPure rb)
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (pureAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP regsOf srcFn) :=
  liftFnAtom_pure_sound atom m hints fn argCount preP regsOf srcFn fuelOf
    hctx hdec hall64 hentryBin hlocs hrets honly
    (fun rb hpre => by rw [hEquiv rb hpre]; exact hbinPure rb hpre)
    harg hnoAllocas

/-- `Option`-returning variant of `liftFnAtom_autoEquiv_pure` for read-only functions whose emitted
    `evalPureFuel` equation returns `(binPure rb).map (fun r => [.i64 r])`. -/
theorem liftFnAtom_autoEquiv_pure_opt
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (regsOf : MachineRegs → List SepRegion)
    (srcFn : MachineRegs → BitVec 64)
    (binPure : MachineRegs → Option (BitVec 64))
    (fuelOf : MachineRegs → Nat)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 1)
    (honly : OnlyArgsRets argCount 1
      (pureAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP regsOf srcFn))
    (hbinPure : ∀ rb : MachineRegs, preP rb →
      evalPureFuel fn (symAddrOfSigs pl m.symSigs) (sepRegionsToMem (regsOf rb))
        (fuelOf rb) fn.entry (readCallArgVals rb argCount) =
        (binPure rb).map (fun r => [.i64 r]))
    (hEquiv : ∀ rb : MachineRegs, preP rb → binPure rb = some (srcFn rb))
    (harg : argCount ≤ 8 := by decide)
    (hnoAllocas : fn.allocas = [] := by rfl) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (pureAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack) preP regsOf srcFn) :=
  liftFnAtom_pure_sound atom m hints fn argCount preP regsOf srcFn fuelOf
    hctx hdec hall64 hentryBin hlocs hrets honly
    (fun rb hpre => by rw [hbinPure rb hpre, hEquiv rb hpre]; rfl)
    harg hnoAllocas

/-- One-line `CodeAtom → Carbon.AbiCallOk` transfer for call-free stateful functions (`retCount = 1`,
    `stateAbiSpec`) with arbitrary escaped stack `fn.allocas`, accepting an optional `hBinHigh`
    rewrite so an emitted `*MonadicHigh_eq` theorem plugs straight in. -/
theorem liftFnAtom_autoEquiv_state
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (retFn : MachineRegs → BitVec 64)
    (rwOut : MachineRegs → List RWRegion)
    (fuelOf : MachineRegs → Nat)
    (srcProg : MachineRegs → MProg (List Val))
    (binHigh : MachineRegs → (AllocaId → BitVec 64) → MProg (List Val))
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 1)
    (honly : OnlyArgsRets argCount 1
      (stateAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn retFn rwOut))
    (hsrc : ∀ rb : MachineRegs, preP rb →
      evalMProgPure (sepRegionsToMem (roOf rb)) (srcProg rb) (rwIn rb) =
        some ([.i64 (retFn rb)], rwOut rb))
    (href : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64), preP rb →
      MProgPureRefines (sepRegionsToMem (roOf rb))
        (allocasToRWRegions ab fn.allocas 0)
        (srcProg rb) (binHigh rb ab))
    (hBinHigh : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64), preP rb →
      binHigh rb ab =
        evalMonadicFuel fn (symAddrOfSigs pl m.symSigs) ab (fuelOf rb) fn.entry
          (readCallArgVals rb argCount) := by intro _ _ _; rfl)
    (harg : argCount ≤ 8 := by decide) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn retFn rwOut) :=
  liftFnAtom_transfer_mprogPure_sound atom m hints fn argCount preP roOf rwIn retFn rwOut fuelOf
    srcProg hctx hdec hall64 hentryBin hlocs hrets honly hsrc
    (fun rb ab hpre => MProgPureRefines.of_eq_right (hBinHigh rb ab hpre) (href rb ab hpre))
    harg

/-- One-line `CodeAtom → Carbon.AbiCallOk` transfer for call-free void stateful functions
    (`retCount = 0`, `stateVoidAbiSpec`) with arbitrary escaped stack `fn.allocas`, accepting an
    optional `hBinHigh` rewrite so an emitted `*MonadicHigh_eq` theorem plugs straight in. -/
theorem liftFnAtom_autoEquiv_state_void
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (rwOut : MachineRegs → List RWRegion)
    (fuelOf : MachineRegs → Nat)
    (srcProg : MachineRegs → MProg (List Val))
    (binHigh : MachineRegs → (AllocaId → BitVec 64) → MProg (List Val))
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 0)
    (honly : OnlyArgsRets argCount 0
      (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn rwOut))
    (hsrc : ∀ rb : MachineRegs, preP rb →
      evalMProgPure (sepRegionsToMem (roOf rb)) (srcProg rb) (rwIn rb) =
        some ([], rwOut rb))
    (href : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64), preP rb →
      MProgPureRefines (sepRegionsToMem (roOf rb))
        (allocasToRWRegions ab fn.allocas 0)
        (srcProg rb) (binHigh rb ab))
    (hBinHigh : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64), preP rb →
      binHigh rb ab =
        evalMonadicFuel fn (symAddrOfSigs pl m.symSigs) ab (fuelOf rb) fn.entry
          (readCallArgVals rb argCount) := by intro _ _ _; rfl)
    (harg : argCount ≤ 8 := by decide) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn rwOut) :=
  liftFnAtom_transfer_mprogPure_void_sound atom m hints fn argCount preP roOf rwIn rwOut fuelOf
    srcProg hctx hdec hall64 hentryBin hlocs hrets honly hsrc
    (fun rb ab hpre => MProgPureRefines.of_eq_right (hBinHigh rb ab hpre) (href rb ab hpre))
    harg

/-- One-line `CodeAtom → Carbon.AbiCallOk` transfer for 0-alloca general monadic functions
    via `MProgRefines`, accepting an optional `hBinHigh` rewrite so an emitted `*MonadicHigh_eq`
    theorem plugs straight in without `allocasUninit` or `allocasToRWRegions` boilerplate. -/
theorem liftFnAtom_autoEquiv_monadic
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (srcProg : MachineRegs → MProg (List Val))
    (binHigh : MachineRegs → (AllocaId → BitVec 64) → MProg (List Val))
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hsrc : ∀ rb : MachineRegs,
      MProgOk callees (roOf rb)
        (fun rv => abiCallPost abiSpec (readCallArgVals rb argCount) retCount rv)
        (srcProg rb) (rwIn rb) (frameIn rb)
        (fun rv _ => abiCallPost abiSpec (readCallArgVals rb argCount) retCount rv))
    (href : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      MProgRefines callees (roOf rb) (srcProg rb) (binHigh rb ab))
    (hBinHigh : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      binHigh rb ab =
        evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgVals rb argCount) := by intro _ _; rfl)
    (hnoAllocas : fn.allocas = [] := by rfl)
    (harg : argCount ≤ 8 := by decide)
    (hret : retCount ≤ 2 := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec :=
  liftFnAtom_transfer_monadic_sound atom m hints fn callees abiSpec argCount retCount
    roOf rwIn frameIn fuelOf (fun rb _ => srcProg rb)
    hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees hpre
    (fun rb ab => by
      simpa only [hnoAllocas, allocaTailPost, allocaTailReclaim, allocasUninit, allocasToRWRegions,
        List.nil_append, sepConj_emp] using hsrc rb)
    (fun rb ab => MProgRefines.of_eq_right (hBinHigh rb ab) (href rb ab))
    harg hret hcallAddr

/-- One-line `CodeAtom → Carbon.AbiCallOk` transfer for general monadic functions with arbitrary
    escaped stack `fn.allocas` via relational `MProgSim`, accepting an optional `hBinHigh` rewrite
    so an emitted `*MonadicHigh_eq` theorem plugs straight in. -/
theorem liftFnAtom_autoEquiv_monadic_sim
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (postFrame : MachineRegs → List Val → List RWRegion → SepProp)
    (fuelOf : MachineRegs → Nat)
    (srcProg : MachineRegs → MProg (List Val))
    (binHigh : MachineRegs → (AllocaId → BitVec 64) → MProg (List Val))
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs callees m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwIn rb) ∗ regionsOwn (roOf rb) ∗ frameIn rb))
    (hsrc : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      MProgOk callees (roOf rb)
        (allocaTailPost ab fn.allocas
          (abiCallPost abiSpec (readCallArgVals rb argCount) retCount))
        (srcProg rb) (rwIn rb) (frameIn rb)
        (fun rv rwSrc' => rwRegionsOwn rwSrc' ∗ regionsOwn (roOf rb) ∗ postFrame rb rv rwSrc')
        (allocaTailReclaim ab fn.allocas))
    (hpost : ∀ (rb : MachineRegs) (rv : List Val) (rwSrc' : List RWRegion),
      rwRegionsOwn rwSrc' ∗ regionsOwn (roOf rb) ∗ postFrame rb rv rwSrc' ⊢
        |==> abiCallPost abiSpec (readCallArgVals rb argCount) retCount rv)
    (hsim : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      MProgSim callees (roOf rb)
        (fun rwSrc rwBin =>
          AllocaRegionsMatch ab fn.allocas rwBin ∧ rwBin.drop fn.allocas.length = rwSrc)
        (srcProg rb) (binHigh rb ab))
    (hBinHigh : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      binHigh rb ab =
        evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgVals rb argCount) := by intro _ _; rfl)
    (harg : argCount ≤ 8 := by decide)
    (hret : retCount ≤ 2 := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec :=
  liftFnAtom_transfer_monadic_sim_sound atom m hints fn callees abiSpec argCount retCount
    roOf rwIn frameIn postFrame fuelOf srcProg
    hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees hpre hsrc hpost
    (fun rb ab => MProgSim.of_eq_right (hBinHigh rb ab) (hsim rb ab))
    harg hret hcallAddr

end VDec.Transfer
