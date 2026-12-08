/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Transfer.Imperative
public import ProofLib.VDec.Extract.MonadicBridge
public import ProofLib.VDec.High.Control
import ProofLib.Sep.Tactics

/-!
# Relational Simulation & Compiler-Optimization Transfer (`VDec.Transfer.Sim`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**: Provides general mutable refinement (`MProgRefines`) and relational region
  simulation (`MProgSim`) over `VDec.Extract.MProg`, compositional congruence laws (`bind`, `ite`,
  `call`), proved-once compiler-optimization transfer rules (lockstep loop simulation
  `sim_loop_lockstep`, arbitrary-trip-count `k`-way unrolling `forRangeM_unroll_k` /
  `sim_loop_unroll_k` / `forRange_unroll_k` / `forRangePure_unroll_k`, loop-invariant load hoisting
  `sim_licm_hoist`, and callee inlining/monomorphization `MProgOk.inline_callee` /
  `sim_inline_callee`), and end-to-end `Carbon.AbiCallOk` transfer theorems
  (`liftFnAtom_transfer_monadic_sound`, `liftFnAtom_transfer_monadic_sim_sound`,
  `liftFnAtom_transfer_mprogPure_sound`, `liftFnAtom_transfer_mprogPure_void_sound`).
-/

public section

set_option autoImplicit false

namespace VDec.Transfer

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR VDec.Lift VDec.Extract VDec.High

/-! ## Structural Inversion & Repacking Rules for `MProgOk` -/

/-- Weakest residual separation-logic frame under which continuation `k` satisfies `MProgOk` from
    read-write regions `rw` to postcondition `Q`. -/
@[expose] def wpFrame (callees : CalleeEnv) (ro : List SepRegion)
    (tailPost : List Val → SepProp) {β : Type}
    (k : MProg β) (rw : List RWRegion) (Q : β → List RWRegion → SepProp)
    (tailReclaim : Option SepProp := none) : SepProp :=
  ∃ₛ (P' : SepProp), ⌜MProgOk callees ro tailPost k rw P' Q tailReclaim⌝ ∗ P'

/-- Unpacking `wpFrame` immediately yields `MProgOk` for the continuation. -/
theorem MProgOk.of_wpFrame {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {β : Type}
    {k : MProg β} {rw : List RWRegion} {Q : β → List RWRegion → SepProp} :
    MProgOk callees ro tailPost k rw (wpFrame callees ro tailPost k rw Q tailReclaim) Q tailReclaim :=
  MProgOk.exists_left fun _ => MProgOk.pure_left fun hok => hok

private theorem wpFrame_ret {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α β : Type}
    {a0 : α} {f : α → MProg β} {rw : List RWRegion} {P : SepProp}
    {Q : β → List RWRegion → SepProp}
    (hokf : MProgOk callees ro tailPost (f a0) rw P Q tailReclaim) :
    MProgOk callees ro tailPost (.ret a0) rw P
      (fun a rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗
        wpFrame callees ro tailPost (f a) rw' Q tailReclaim) tailReclaim := by
  apply MProgOk.ret
  have h1 : P ⊢ wpFrame callees ro tailPost (f a0) rw Q tailReclaim :=
    Entails.trans (pure_sepConj_intro_left hokf Entails.rfl)
      (sepExists_intro (fun P' => ⌜MProgOk callees ro tailPost (f a0) rw P' Q tailReclaim⌝ ∗ P') P)
  exact Entails.trans (sepConj_mono Entails.rfl (sepConj_mono Entails.rfl h1)) (bupd_intro _)

private theorem mprogOk_bind_inv_aux {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {β : Type}
    {m : MProg β} {rw : List RWRegion} {P : SepProp} {Q : β → List RWRegion → SepProp}
    (hok : MProgOk callees ro tailPost m rw P Q tailReclaim) :
    ∀ {α : Type} (p : MProg α) (f : α → MProg β),
      m = p.bind f →
      MProgOk callees ro tailPost p rw P
        (fun a rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗
          wpFrame callees ro tailPost (f a) rw' Q tailReclaim) tailReclaim := by
  induction hok with
  | ret hpost =>
      intro α p f heq
      cases p with
      | ret a0 => rw [MProg.ret_bind] at heq; exact wpFrame_ret (heq ▸ MProgOk.ret hpost)
      | _ => cases heq
  | undef64 hk ih =>
      intro α p f heq
      cases p with
      | ret a0 => rw [MProg.ret_bind] at heq; exact wpFrame_ret (heq ▸ MProgOk.undef64 hk)
      | undef64 k' =>
          simp only [MProg.undef64_bind] at heq; cases heq
          exact MProgOk.undef64 (fun v => ih v (k' v) f rfl)
      | _ => cases heq
  | readMem hread hk ih =>
      intro α p f heq
      cases p with
      | ret a0 => rw [MProg.ret_bind] at heq; exact wpFrame_ret (heq ▸ MProgOk.readMem hread hk)
      | readMem addr' w' k' =>
          simp only [MProg.readMem_bind] at heq; cases heq
          exact MProgOk.readMem hread (ih (k' _) f rfl)
      | _ => cases heq
  | readMemPtsTo hlen hpre hk ih =>
      intro α p f heq
      cases p with
      | ret a0 => rw [MProg.ret_bind] at heq; exact wpFrame_ret (heq ▸ MProgOk.readMemPtsTo hlen hpre hk)
      | readMem addr' w' k' =>
          simp only [MProg.readMem_bind] at heq; cases heq
          exact MProgOk.readMemPtsTo hlen hpre (ih (k' _) f rfl)
      | _ => cases heq
  | readMem16 hread hk ih =>
      intro α p f heq
      cases p with
      | ret a0 => rw [MProg.ret_bind] at heq; exact wpFrame_ret (heq ▸ MProgOk.readMem16 hread hk)
      | readMem16 addr' k' =>
          simp only [MProg.readMem16_bind] at heq; cases heq
          exact MProgOk.readMem16 hread (ih (k' _) f rfl)
      | _ => cases heq
  | readMem16PtsTo hlen hpre hk ih =>
      intro α p f heq
      cases p with
      | ret a0 => rw [MProg.ret_bind] at heq; exact wpFrame_ret (heq ▸ MProgOk.readMem16PtsTo hlen hpre hk)
      | readMem16 addr' k' =>
          simp only [MProg.readMem16_bind] at heq; cases heq
          exact MProgOk.readMem16PtsTo hlen hpre (ih (k' _) f rfl)
      | _ => cases heq
  | readMem32 hread hk ih =>
      intro α p f heq
      cases p with
      | ret a0 => rw [MProg.ret_bind] at heq; exact wpFrame_ret (heq ▸ MProgOk.readMem32 hread hk)
      | readMem32 addr' k' =>
          simp only [MProg.readMem32_bind] at heq; cases heq
          exact MProgOk.readMem32 hread (ih (k' _) f rfl)
      | _ => cases heq
  | readMemN hread hk ih =>
      intro α p f heq
      cases p with
      | ret a0 => rw [MProg.ret_bind] at heq; exact wpFrame_ret (heq ▸ MProgOk.readMemN hread hk)
      | readMemN addr' len' k' =>
          simp only [MProg.readMemN_bind] at heq; cases heq
          exact MProgOk.readMemN hread (ih (k' _) f rfl)
      | _ => cases heq
  | writeMem hwrite hk ih =>
      intro α p f heq
      cases p with
      | ret a0 => rw [MProg.ret_bind] at heq; exact wpFrame_ret (heq ▸ MProgOk.writeMem hwrite hk)
      | writeMem addr' patch' k' =>
          simp only [MProg.writeMem_bind] at heq; cases heq
          exact MProgOk.writeMem hwrite (ih k' f rfl)
      | _ => cases heq
  | readAtomic hal hread hk ih =>
      intro α p f heq
      cases p with
      | ret a0 =>
          rw [MProg.ret_bind] at heq; exact wpFrame_ret (heq ▸ MProgOk.readAtomic hal hread hk)
      | readAtomic addr' w' k' =>
          simp only [MProg.readAtomic_bind] at heq; cases heq
          exact MProgOk.readAtomic hal hread (ih (k' _) f rfl)
      | _ => cases heq
  | writeAtomic hal hlen hwrite hk ih =>
      intro α p f heq
      cases p with
      | ret a0 =>
          rw [MProg.ret_bind] at heq
          exact wpFrame_ret (heq ▸ MProgOk.writeAtomic hal hlen hwrite hk)
      | writeAtomic addr' w' patch' k' =>
          simp only [MProg.writeAtomic_bind] at heq; cases heq
          exact MProgOk.writeAtomic hal hlen hwrite (ih k' f rfl)
      | _ => cases heq
  | atomicRmwOp hal hread hwrite hk ih =>
      intro α p f heq
      cases p with
      | ret a0 =>
          rw [MProg.ret_bind] at heq
          exact wpFrame_ret (heq ▸ MProgOk.atomicRmwOp hal hread hwrite hk)
      | atomicRmwOp op' w' addr' val' k' =>
          simp only [MProg.atomicRmwOp_bind] at heq; cases heq
          exact MProgOk.atomicRmwOp hal hread hwrite (ih (k' _) f rfl)
      | _ => cases heq
  | casOp hal hread hwrite hk ih =>
      intro α p f heq
      cases p with
      | ret a0 =>
          rw [MProg.ret_bind] at heq
          exact wpFrame_ret (heq ▸ MProgOk.casOp hal hread hwrite hk)
      | casOp w' addr' cmp' newVal' k' =>
          simp only [MProg.casOp_bind] at heq; cases heq
          exact MProgOk.casOp hal hread hwrite (ih (k' _) f rfl)
      | _ => cases heq
  | stxrOp hal hlen hread hwrite hfuel hkS hkF ihS ihF =>
      intro α p f heq
      cases p with
      | ret a0 =>
          rw [MProg.ret_bind] at heq
          exact wpFrame_ret (heq ▸ MProgOk.stxrOp hal hlen hread hwrite hfuel hkS hkF)
      | stxrOp w' addr' patch' k' =>
          simp only [MProg.stxrOp_bind] at heq; cases heq
          exact MProgOk.stxrOp hal hlen hread hwrite hfuel (ihS (k' 0#32) f rfl)
            (fun hpos => ihF hpos (k' 1#32) f rfl)
      | _ => cases heq
  | call hcall hpre hpost hk ih =>
      intro α p f heq
      cases p with
      | ret a0 =>
          rw [MProg.ret_bind] at heq; exact wpFrame_ret (heq ▸ MProgOk.call hcall hpre hpost hk)
      | call sym' args' rc' k' =>
          simp only [MProg.call_bind] at heq; cases heq
          exact MProgOk.call hcall hpre hpost (fun rv hlen hi64 => ih rv hlen hi64 (k' rv) f rfl)
      | _ => cases heq
  | callIndirect hcall hpre hpost hk ih =>
      intro α p f heq
      cases p with
      | ret a0 =>
          rw [MProg.ret_bind] at heq
          exact wpFrame_ret (heq ▸ MProgOk.callIndirect hcall hpre hpost hk)
      | callIndirect target' args' rc' k' =>
          simp only [MProg.callIndirect_bind] at heq; cases heq
          exact MProgOk.callIndirect hcall hpre hpost
            (fun rv hlen hi64 => ih rv hlen hi64 (k' rv) f rfl)
      | _ => cases heq
  | tailCall hcall hpre hret =>
      intro α p f heq
      cases p with
      | ret a0 => rw [MProg.ret_bind] at heq; exact wpFrame_ret (heq ▸ MProgOk.tailCall hcall hpre hret)
      | tailCall sym' args' => simp only [MProg.tailCall_bind] at heq; cases heq; exact MProgOk.tailCall hcall hpre hret
      | _ => cases heq
  | tailCallIndirect hcall hpre hret =>
      intro α p f heq
      cases p with
      | ret a0 =>
          rw [MProg.ret_bind] at heq
          exact wpFrame_ret (heq ▸ MProgOk.tailCallIndirect hcall hpre hret)
      | tailCallIndirect target' args' =>
          simp only [MProg.tailCallIndirect_bind] at heq; cases heq
          exact MProgOk.tailCallIndirect hcall hpre hret
      | _ => cases heq
  | callNoRet hcall hpre hfalse =>
      intro α p f heq
      cases p with
      | ret a0 => rw [MProg.ret_bind] at heq; exact wpFrame_ret (heq ▸ MProgOk.callNoRet hcall hpre hfalse)
      | callNoRet sym' args' =>
          simp only [MProg.callNoRet_bind] at heq; cases heq; exact MProgOk.callNoRet hcall hpre hfalse
      | _ => cases heq
  | bupd hupd _ ih => intro α p f heq; exact MProgOk.bupd hupd (ih p f heq)
  | pure_left _ ih => intro α p f heq; exact MProgOk.pure_left (fun hφ => ih hφ p f heq)
  | exists_left _ ih => intro α p f heq; exact MProgOk.exists_left (fun x => ih x p f heq)
  | materialize_uninit addr len _ ih =>
      intro α p f heq; exact MProgOk.materialize_uninit addr len (fun bs hbs => ih bs hbs p f heq)

/-- Exact inversion of `MProgOk` on `p.bind f` via `wpFrame`. -/
theorem MProgOk.bind_inv {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α β : Type}
    {p : MProg α} {f : α → MProg β}
    {rw : List RWRegion} {P : SepProp} {Q : β → List RWRegion → SepProp}
    (hok : MProgOk callees ro tailPost (p.bind f) rw P Q tailReclaim) :
    MProgOk callees ro tailPost p rw P
      (fun a rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗
        wpFrame callees ro tailPost (f a) rw' Q tailReclaim) tailReclaim :=
  mprogOk_bind_inv_aux hok p f rfl

/-- General repacking bind rule for `MProgOk`: allows `p` to return an arbitrary postcondition `Q1`
    which is repacked via `|==>` into `rwRegionsOwn (rwOf a) ∗ regionsOwn ro ∗ pOf a` before
    continuing with `f a`. -/
theorem MProgOk.bind_repack {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α β : Type}
    {p : MProg α} {f : α → MProg β}
    {rw : List RWRegion} {P : SepProp}
    {Q1 : α → List RWRegion → SepProp} {Q2 : β → List RWRegion → SepProp}
    {rwOf : α → List RWRegion} {pOf : α → SepProp}
    (hp : MProgOk callees ro tailPost p rw P Q1 tailReclaim)
    (hrepack : ∀ a rw', Q1 a rw' ⊢ |==> (rwRegionsOwn (rwOf a) ∗ regionsOwn ro ∗ pOf a))
    (hk : ∀ a, MProgOk callees ro tailPost (f a) (rwOf a) (pOf a) Q2 tailReclaim) :
    MProgOk callees ro tailPost (p.bind f) rw P Q2 tailReclaim := by
  induction hp with
  | ret hpost => exact MProgOk.bupd (goal_bupd_trans _ _ _ hpost (hrepack _ _)) (hk _)
  | undef64 _ ih => exact MProgOk.undef64 (fun v => ih v hrepack)
  | readMem hread _ ih => exact MProgOk.readMem hread (ih hrepack)
  | readMemPtsTo hlen hpre _ ih => exact MProgOk.readMemPtsTo hlen hpre (ih hrepack)
  | readMem16 hread _ ih => exact MProgOk.readMem16 hread (ih hrepack)
  | readMem16PtsTo hlen hpre _ ih => exact MProgOk.readMem16PtsTo hlen hpre (ih hrepack)
  | readMem32 hread _ ih => exact MProgOk.readMem32 hread (ih hrepack)
  | readMemN hread _ ih => exact MProgOk.readMemN hread (ih hrepack)
  | writeMem hwrite _ ih => exact MProgOk.writeMem hwrite (ih hrepack)
  | readAtomic hal hread _ ih => exact MProgOk.readAtomic hal hread (ih hrepack)
  | writeAtomic hal hlen hwrite _ ih => exact MProgOk.writeAtomic hal hlen hwrite (ih hrepack)
  | atomicRmwOp hal hread hwrite _ ih => exact MProgOk.atomicRmwOp hal hread hwrite (ih hrepack)
  | casOp hal hread hwrite _ ih => exact MProgOk.casOp hal hread hwrite (ih hrepack)
  | stxrOp hal hlen hread hwrite hfuel _ _ ihS ihF =>
      exact MProgOk.stxrOp hal hlen hread hwrite hfuel (ihS hrepack) (fun hpos => ihF hpos hrepack)
  | call hcall hpre hpost _ ih =>
      exact MProgOk.call hcall hpre hpost (fun rv hlen hi64 => ih rv hlen hi64 hrepack)
  | callIndirect hcall hpre hpost _ ih =>
      exact MProgOk.callIndirect hcall hpre hpost (fun rv hlen hi64 => ih rv hlen hi64 hrepack)
  | tailCall hcall hpre hret => exact MProgOk.tailCall hcall hpre hret
  | tailCallIndirect hcall hpre hret => exact MProgOk.tailCallIndirect hcall hpre hret
  | callNoRet hcall hpre hfalse => exact MProgOk.callNoRet hcall hpre hfalse
  | bupd hupd _ ih => exact MProgOk.bupd hupd (ih hrepack)
  | pure_left _ ih => exact MProgOk.pure_left (fun hφ => ih hφ hrepack)
  | exists_left _ ih => exact MProgOk.exists_left (fun x => ih x hrepack)
  | materialize_uninit addr len _ ih =>
      exact MProgOk.materialize_uninit addr len (fun bs hbs => ih bs hbs hrepack)

private theorem ro_hit_agree_bupd {ro : List SepRegion} {rw : List RWRegion} {P : SepProp}
    {addr : BitVec 64} {w : MemWidth} {bsHit bs : List (BitVec 8)}
    (hrw : readRWRegions rw addr w = .hit bsHit)
    (hro : readMemRegions (sepRegionsToMem ro) addr w = some bs) :
    rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢
      |==> (rwRegionsOwn rw ∗ regionsOwn ro ∗ (⌜bsHit = bs⌝ ∗ P)) := by
  obtain ⟨R1, hlen1, hfocus1, _⟩ := readRWRegions_sound hrw
  obtain ⟨dq, R2, hlen2, hfocus2, _⟩ := readMemRegions_sound hro
  have hagree : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ ⌜bsHit = bs⌝ := by
    have h1 : rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢
        (ptsTo addr .full bsHit ∗ R1) ∗ (ptsTo addr dq bs ∗ R2) ∗ P :=
      sepConj_mono hfocus1 (sepConj_mono hfocus2 Entails.rfl)
    have h2 : (ptsTo addr .full bsHit ∗ R1) ∗ (ptsTo addr dq bs ∗ R2) ∗ P ⊢
        (ptsTo addr .full bsHit ∗ ptsTo addr dq bs) ∗ (R1 ∗ R2 ∗ P) := by sep_perm
    have h3 : (ptsTo addr .full bsHit ∗ ptsTo addr dq bs) ∗ (R1 ∗ R2 ∗ P) ⊢
        ⌜bsHit = bs⌝ ∗ (R1 ∗ R2 ∗ P) :=
      sepConj_mono (ptsTo_agree (by omega)) Entails.rfl
    have h4 : ⌜bsHit = bs⌝ ∗ (R1 ∗ R2 ∗ P) ⊢ ⌜bsHit = bs⌝ :=
      pure_sepConj_elim_left (fun h => pure_intro h)
    exact Entails.trans h1 (Entails.trans h2 (Entails.trans h3 h4))
  have ha := sepAnd_intro hagree (Entails.rfl (P := rwRegionsOwn rw ∗ regionsOwn ro ∗ P))
  rw [pers_and_eq_sepConj] at ha
  have hperm : ⌜bsHit = bs⌝ ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ P) ⊢
      rwRegionsOwn rw ∗ regionsOwn ro ∗ (⌜bsHit = bs⌝ ∗ P) := by sep_perm
  exact Entails.trans ha (Entails.trans hperm (bupd_intro _))

private theorem mprogOk_readMem_ro_step_aux {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α : Type}
    {m : MProg α} {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
    (hok : MProgOk callees ro tailPost m rw P Q tailReclaim) :
    ∀ (addr : BitVec 64) (w : MemWidth) (k : List (BitVec 8) → MProg α) (bs : List (BitVec 8))
      (pOut : MProg α),
      m = .readMem addr w k →
      readMemRegions (sepRegionsToMem ro) addr w = some bs →
      (∀ rw0 P0, readStateMem (sepRegionsToMem ro) rw0 addr w = some bs →
        MProgOk callees ro tailPost (k bs) rw0 P0 Q tailReclaim →
        MProgOk callees ro tailPost pOut rw0 P0 Q tailReclaim) →
      MProgOk callees ro tailPost pOut rw P Q tailReclaim := by
  induction hok with
  | @readMem addr' w' k' rw0 P0 Q0 bs' hread hk _ =>
      intro addr w k bs pOut heq hro hwrap
      cases heq
      have hread' := hread
      unfold readStateMem at hread'
      cases hrw : readRWRegions rw0 addr' w' with
      | miss =>
          rw [hrw] at hread'
          rw [hro] at hread'
          cases hread'
          exact hwrap rw0 P0 hread hk
      | uninit =>
          rw [hrw] at hread'
          cases hread'
      | hit bsHit =>
          rw [hrw] at hread'
          cases hread'
          apply MProgOk.bupd (ro_hit_agree_bupd hrw hro)
          apply MProgOk.pure_left
          intro hEq
          subst hEq
          exact hwrap rw0 P0 hread hk
  | @readMemPtsTo addr' w' k' rw0 P0 R0 Q0 dq' bs' hlen' hpre' hk _ =>
      intro addr w k bs pOut heq hro hwrap
      cases heq
      obtain ⟨dqRo, Rro, hlenRo, hfocusRo, _⟩ := readMemRegions_sound hro
      have hagree : rwRegionsOwn rw0 ∗ regionsOwn ro ∗ P0 ⊢ ⌜bs' = bs⌝ := by
        have h1 : rwRegionsOwn rw0 ∗ regionsOwn ro ∗ P0 ⊢
            rwRegionsOwn rw0 ∗ (ptsTo addr' dqRo bs ∗ Rro) ∗ (ptsTo addr' dq' bs' ∗ R0) :=
          sepConj_mono Entails.rfl (sepConj_mono hfocusRo hpre')
        have h2 : rwRegionsOwn rw0 ∗ (ptsTo addr' dqRo bs ∗ Rro) ∗ (ptsTo addr' dq' bs' ∗ R0) ⊢
            (ptsTo addr' dq' bs' ∗ ptsTo addr' dqRo bs) ∗ (rwRegionsOwn rw0 ∗ Rro ∗ R0) := by sep_perm
        have h3 : (ptsTo addr' dq' bs' ∗ ptsTo addr' dqRo bs) ∗ (rwRegionsOwn rw0 ∗ Rro ∗ R0) ⊢
            ⌜bs' = bs⌝ ∗ (rwRegionsOwn rw0 ∗ Rro ∗ R0) :=
          sepConj_mono (ptsTo_agree (by omega)) Entails.rfl
        exact Entails.trans h1 (Entails.trans h2 (Entails.trans h3 (pure_sepConj_elim_left pure_intro)))
      refine MProgOk.assert_pure hagree fun hEq => ?_
      subst hEq
      cases hrw : readRWRegions rw0 addr' w' with
      | miss =>
          have hst : readStateMem (sepRegionsToMem ro) rw0 addr' w' = some bs' := by
            simp [readStateMem, hrw, hro]
          exact MProgOk.conseq_pre hpre' (hwrap rw0 (ptsTo addr' dq' bs' ∗ R0) hst hk)
      | hit bsHit =>
          apply MProgOk.bupd (ro_hit_agree_bupd hrw hro)
          apply MProgOk.pure_left
          intro hEqHit
          subst hEqHit
          have hst : readStateMem (sepRegionsToMem ro) rw0 addr' w' = some bsHit := by
            simp [readStateMem, hrw]
          exact MProgOk.conseq_pre hpre' (hwrap rw0 (ptsTo addr' dq' bsHit ∗ R0) hst hk)
      | uninit =>
          -- Impossible: `rw0` has an uninit byte in `[addr', addr'+w')` while `ro` has `ptsTo addr' dqRo bs'`.
          refine MProgOk.assert_pure (φ := False) ?_ False.elim
          have hroMem : ∃ r ∈ sepRegionsToMem ro, (addr' - r.1).toNat + w'.bytes ≤ r.2.length := by
            have aux : ∀ (rs : List ReadRegion), readMemRegions rs addr' w' = some bs' →
                ∃ r ∈ rs, (addr' - r.1).toNat + w'.bytes ≤ r.2.length := by
              intro rs hrs
              induction rs with
              | nil => simp [readMemRegions] at hrs
              | cons r rest ih =>
                  simp only [readMemRegions] at hrs
                  split at hrs
                  · next hle => exact ⟨r, List.mem_cons_self .., of_decide_eq_true hle⟩
                  · obtain ⟨r', hm, hb⟩ := ih hrs
                    exact ⟨r', List.mem_cons_of_mem _ hm, hb⟩
            exact aux _ hro
          have hpair : rwRegionsOwn rw0 ∗ regionsOwn ro ∗ P0 ⊢
              rwRegionsOwn rw0 ∗ regionsOwn ro :=
            Entails.trans (by sep_perm) (sepConj_elim_left _ P0)
          exact Entails.trans hpair (Entails.trans (rwRegionsOwn_regionsOwn_extract_disjoint rw0 ro)
            (pure_sepConj_elim_left fun ⟨_, hdisjRO⟩ => pure_intro (by
              obtain ⟨⟨roBase, roBs⟩, hmem, hbnd⟩ := hroMem
              have hmiss := readRWRegions_miss_of_rwRODisjoint hdisjRO hmem hbnd
              rw [hmiss] at hrw; cases hrw)))
  | bupd hupd _ ih =>
      intro addr w k bs pOut heq hro hwrap
      exact MProgOk.bupd hupd (ih addr w k bs pOut heq hro hwrap)
  | pure_left _ ih =>
      intro addr w k bs pOut heq hro hwrap
      exact MProgOk.pure_left (fun hφ => ih hφ addr w k bs pOut heq hro hwrap)
  | exists_left _ ih =>
      intro addr w k bs pOut heq hro hwrap
      exact MProgOk.exists_left (fun x => ih x addr w k bs pOut heq hro hwrap)
  | materialize_uninit addr' len' _ ih =>
      intro addr w k bs pOut heq hro hwrap
      exact MProgOk.materialize_uninit addr' len' (fun bs' hbs' => ih bs' hbs' addr w k bs pOut heq hro hwrap)
  | ret _ => intro _ _ _ _ _ heq _ _; cases heq
  | undef64 _ _ => intro _ _ _ _ _ heq _ _; cases heq
  | readMem16 _ _ _ => intro _ _ _ _ _ heq _ _; cases heq
  | readMem16PtsTo _ _ _ _ => intro _ _ _ _ _ heq _ _; cases heq
  | readMem32 _ _ _ => intro _ _ _ _ _ heq _ _; cases heq
  | readMemN _ _ _ => intro _ _ _ _ _ heq _ _; cases heq
  | writeMem _ _ _ => intro _ _ _ _ _ heq _ _; cases heq
  | readAtomic _ _ _ _ => intro _ _ _ _ _ heq _ _; cases heq
  | writeAtomic _ _ _ _ _ => intro _ _ _ _ _ heq _ _; cases heq
  | atomicRmwOp _ _ _ _ _ => intro _ _ _ _ _ heq _ _; cases heq
  | casOp _ _ _ _ _ => intro _ _ _ _ _ heq _ _; cases heq
  | stxrOp _ _ _ _ _ _ _ _ _ => intro _ _ _ _ _ heq _ _; cases heq
  | call _ _ _ _ _ => intro _ _ _ _ _ heq _ _; cases heq
  | callIndirect _ _ _ _ _ => intro _ _ _ _ _ heq _ _; cases heq
  | tailCall _ _ _ => intro _ _ _ _ _ heq _ _; cases heq
  | tailCallIndirect _ _ _ => intro _ _ _ _ _ heq _ _; cases heq
  | callNoRet _ _ _ => intro _ _ _ _ _ heq _ _; cases heq

/-- Any `MProgOk` derivation on a read from a read-only region `ro` (`readMemRegions ... = some bs`)
    eliminates the read directly to `k bs` (using `ptsTo_agree` if `rw` ever shadowed `addr`). -/
theorem MProgOk.readMem_ro_elim {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α : Type}
    {addr : BitVec 64} {w : MemWidth} {k : List (BitVec 8) → MProg α}
    {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
    {bs : List (BitVec 8)}
    (hro : readMemRegions (sepRegionsToMem ro) addr w = some bs)
    (hok : MProgOk callees ro tailPost (.readMem addr w k) rw P Q tailReclaim) :
    MProgOk callees ro tailPost (k bs) rw P Q tailReclaim :=
  mprogOk_readMem_ro_step_aux hok addr w k bs (k bs) rfl hro (fun _ _ _ h => h)

/-! ## General Mutable Refinement (`MProgRefines`) & Relational Simulation (`MProgSim`) -/

/-- Specification-preserving refinement between two `MProg` computations: every `MProgOk` proof for
    `pSrc` transfers directly to `pBin` for any tail-call postcondition, tail-reclaim resource,
    state, frame, and postcondition. -/
@[expose] def MProgRefines {α : Type} (callees : CalleeEnv) (ro : List SepRegion)
    (pSrc pBin : MProg α) : Prop :=
  ∀ (tailPost : List Val → SepProp) (rw : List RWRegion) (P : SepProp)
    (Q : α → List RWRegion → SepProp) {tailReclaim : Option SepProp},
    MProgOk callees ro tailPost pSrc rw P Q tailReclaim →
    MProgOk callees ro tailPost pBin rw P Q tailReclaim

/-- Relational simulation between two `MProg` computations whose read-write region lists are linked
    by an arbitrary binary relation `R : List RWRegion → List RWRegion → Prop` (allowing dead or
    scratch regions, differing stack-alloca layouts, or hoisted temporaries). -/
@[expose] def MProgSim {α : Type} (callees : CalleeEnv) (ro : List SepRegion)
    (R : List RWRegion → List RWRegion → Prop) (pSrc pBin : MProg α) : Prop :=
  ∀ (tailPost : List Val → SepProp) (rwSrc rwBin : List RWRegion) (P : SepProp)
    (Q : α → List RWRegion → SepProp) {tailReclaim : Option SepProp},
    R rwSrc rwBin →
    MProgOk callees ro tailPost pSrc rwSrc P
      (fun a rwSrc' => rwRegionsOwn rwSrc' ∗ regionsOwn ro ∗ Q a rwSrc') tailReclaim →
    MProgOk callees ro tailPost pBin rwBin P
      (fun a rwBin' => rwRegionsOwn rwBin' ∗ regionsOwn ro ∗
        ∃ₛ rwSrc', ⌜R rwSrc' rwBin'⌝ ∗ Q a rwSrc') tailReclaim

/-- A region relation `R rwSrc rwBin` is frame-preserving when `rwRegionsOwn rwBin` decomposes into
    `rwRegionsOwn rwSrc ∗ F` for a residual scratch frame `F` together with a recombination map
    `recombine : List RWRegion → List RWRegion` preserving `R` and recombining `rwRegionsOwn rwSrc'
    ∗ F` into `rwRegionsOwn (recombine rwSrc')`. -/
structure RegionRelFrame (R : List RWRegion → List RWRegion → Prop) : Prop where
  decompose : ∀ rwSrc rwBin, R rwSrc rwBin →
    ∃ (F : SepProp) (recombine : List RWRegion → List RWRegion),
      (rwRegionsOwn rwBin ⊢ rwRegionsOwn rwSrc ∗ F) ∧
      (∀ rwSrc', R rwSrc' (recombine rwSrc') ∧
        (rwRegionsOwn rwSrc' ∗ F ⊢ rwRegionsOwn (recombine rwSrc')))

/-- Equality on `List RWRegion` is trivially frame-preserving. -/
theorem RegionRelFrame.eq : RegionRelFrame (Eq : List RWRegion → List RWRegion → Prop) := by
  refine ⟨fun rwSrc rwBin hEq => ?_⟩
  subst hEq
  refine ⟨emp, id, ?_, ?_⟩
  · rw [sepConj_emp]; exact Entails.rfl
  · intro rwSrc'
    refine ⟨rfl, ?_⟩
    rw [sepConj_emp]; exact Entails.rfl

/-- Appending any extra scratch prefix satisfying `InvExtra` is frame-preserving. -/
theorem RegionRelFrame.prefixRel (InvExtra : List RWRegion → Prop) :
    RegionRelFrame (fun rwSrc rwBin => ∃ rwExtra, rwBin = rwExtra ++ rwSrc ∧ InvExtra rwExtra) := by
  refine ⟨fun rwSrc rwBin ⟨rwExtra, hEq, hInv⟩ => ?_⟩
  subst hEq
  refine ⟨rwRegionsOwn rwExtra, (rwExtra ++ ·), ?_, ?_⟩
  · rw [rwRegionsOwn_append]; sep_perm
  · intro rwSrc'
    refine ⟨⟨rwExtra, rfl, hInv⟩, ?_⟩
    rw [rwRegionsOwn_append]; sep_perm

private theorem allocaRegionsMatchFrom_le_len {ab : AllocaId → BitVec 64} :
    ∀ (al : List Nat) (idx : Nat) (rw : List RWRegion),
      AllocaRegionsMatchFrom ab al idx rw → al.length ≤ rw.length
  | [], _, _, _ => Nat.zero_le _
  | _ :: rest, idx, [], hm => False.elim hm
  | _ :: rest, idx, _ :: rws, ⟨_, _, hrest⟩ => by
      have := allocaRegionsMatchFrom_le_len rest (idx + 1) rws hrest
      simp only [List.length_cons]; omega

private theorem allocaRegionsMatchFrom_replace_tail {ab : AllocaId → BitVec 64} :
    ∀ (al : List Nat) (idx : Nat) (p t1 t2 : List RWRegion),
      p.length = al.length →
      AllocaRegionsMatchFrom ab al idx (p ++ t1) →
      AllocaRegionsMatchFrom ab al idx (p ++ t2)
  | [], _, _, _, _, _, _ => trivial
  | _ :: _, _, [], _, _, hlen, _ => by simp at hlen
  | _ :: rest, idx, _ :: ps, t1, t2, hlen, ⟨hb, hl, hrest⟩ =>
      ⟨hb, hl, allocaRegionsMatchFrom_replace_tail rest (idx + 1) ps t1 t2
        (by simp at hlen; omega) hrest⟩

/-- Leading escaped stack `alloca` regions (`AllocaRegionsMatch ab allocas rwBin ∧ rwBin.drop ...`)
    form a frame-preserving region relation. -/
theorem RegionRelFrame.allocaPrefix (ab : AllocaId → BitVec 64) (allocas : List Nat) :
    RegionRelFrame (fun rwSrc rwBin =>
      AllocaRegionsMatch ab allocas rwBin ∧ rwBin.drop allocas.length = rwSrc) := by
  refine ⟨fun rwSrc rwBin ⟨hMatch, hDrop⟩ => ?_⟩
  have hle : allocas.length ≤ rwBin.length := allocaRegionsMatchFrom_le_len allocas 0 rwBin hMatch
  have hlenTake : (rwBin.take allocas.length).length = allocas.length := by
    simp [List.length_take, hle]
  have hsplit : rwBin = rwBin.take allocas.length ++ rwSrc := by
    rw [← hDrop, List.take_append_drop]
  refine ⟨rwRegionsOwn (rwBin.take allocas.length), (rwBin.take allocas.length ++ ·), ?_, ?_⟩
  · have h1 : rwRegionsOwn rwBin =
        rwRegionsOwn (rwBin.take allocas.length) ∗ rwRegionsOwn rwSrc := by
      rw [← rwRegionsOwn_append, ← hsplit]
    rw [h1]; sep_perm
  · intro rwSrc'
    refine ⟨⟨allocaRegionsMatchFrom_replace_tail allocas 0 (rwBin.take allocas.length)
        rwSrc rwSrc' hlenTake (by rwa [← hsplit]), by simp [hlenTake]⟩, ?_⟩
    rw [rwRegionsOwn_append]; sep_perm

/-! ### Reflexivity, Transitivity, & Congruence Laws -/

theorem MProgRefines.refl {α : Type} (callees : CalleeEnv) (ro : List SepRegion) (p : MProg α) :
    MProgRefines callees ro p p :=
  fun _ _ _ _ _ h => h

theorem MProgRefines.of_eq {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {pSrc pBin : MProg α} (h : pSrc = pBin) :
    MProgRefines callees ro pSrc pBin := by
  subst h; exact MProgRefines.refl callees ro pSrc

theorem MProgRefines.trans {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {p1 p2 p3 : MProg α}
    (h12 : MProgRefines callees ro p1 p2)
    (h23 : MProgRefines callees ro p2 p3) :
    MProgRefines callees ro p1 p3 :=
  fun tailPost rw P Q _ h => h23 tailPost rw P Q (h12 tailPost rw P Q h)

theorem MProgRefines.bind {α β : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {pSrc pBin : MProg α} {fSrc fBin : α → MProg β}
    (hp : MProgRefines callees ro pSrc pBin)
    (hf : ∀ a, MProgRefines callees ro (fSrc a) (fBin a)) :
    MProgRefines callees ro (pSrc.bind fSrc) (pBin.bind fBin) := by
  intro tailPost rw P Q _ hsrc
  have hpBin := hp tailPost rw P _ (MProgOk.bind_inv hsrc)
  exact MProgOk.bind hpBin (fun a rw' => hf a tailPost rw' _ Q MProgOk.of_wpFrame)

theorem MProgRefines.ite {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {c : Bool} {pSrc1 pSrc2 pBin1 pBin2 : MProg α}
    (ht : c = true → MProgRefines callees ro pSrc1 pBin1)
    (hf : c = false → MProgRefines callees ro pSrc2 pBin2) :
    MProgRefines callees ro (if c then pSrc1 else pSrc2) (if c then pBin1 else pBin2) := by
  cases hc : c
  · simpa only [Bool.false_eq_true, ↓reduceIte] using hf hc
  · simpa only [↓reduceIte] using ht hc

theorem MProgRefines.ite_prop {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {c : Prop} [Decidable c] {pSrc1 pSrc2 pBin1 pBin2 : MProg α}
    (ht : c → MProgRefines callees ro pSrc1 pBin1)
    (hf : ¬ c → MProgRefines callees ro pSrc2 pBin2) :
    MProgRefines callees ro (if c then pSrc1 else pSrc2) (if c then pBin1 else pBin2) := by
  by_cases hc : c
  · simpa only [hc, ↓reduceIte] using ht hc
  · simpa only [hc, ↓reduceIte] using hf hc

/-- Nondeterministic `undef64` continuation congruence for `MProgRefines`. -/
theorem sim_undef64_congr {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {kSrc kBin : BitVec 64 → MProg α}
    (hk : ∀ v, MProgRefines callees ro (kSrc v) (kBin v)) :
    MProgRefines callees ro (.undef64 kSrc) (.undef64 kBin) :=
  MProgRefines.bind (MProgRefines.refl callees ro MProg.undef64M) hk

/-- Call-continuation congruence for `MProgRefines`. -/
theorem sim_call_congr {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {sym : SymId} {args : List Val} {rc : Nat} {kSrc kBin : List Val → MProg α}
    (hk : ∀ rv, MProgRefines callees ro (kSrc rv) (kBin rv)) :
    MProgRefines callees ro (.call sym args rc kSrc) (.call sym args rc kBin) :=
  MProgRefines.bind (MProgRefines.refl callees ro (MProg.doCall sym args rc)) hk

/-- Indirect-call continuation congruence for `MProgRefines`. -/
theorem sim_callIndirect_congr {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {target : BitVec 64} {args : List Val} {rc : Nat} {kSrc kBin : List Val → MProg α}
    (hk : ∀ rv, MProgRefines callees ro (kSrc rv) (kBin rv)) :
    MProgRefines callees ro (.callIndirect target args rc kSrc)
      (.callIndirect target args rc kBin) :=
  MProgRefines.bind (MProgRefines.refl callees ro (MProg.doCallIndirect target args rc)) hk

/-- Lift any `MProgRefines` into `MProgSim` over `Eq`. -/
theorem MProgRefines.to_sim {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {pSrc pBin : MProg α} (href : MProgRefines callees ro pSrc pBin) :
    MProgSim callees ro Eq pSrc pBin := by
  intro tailPost rwSrc rwBin P Q _ hEq hsrc
  subst hEq
  refine MProgOk.conseq Entails.rfl ?_ (fun _ => Entails.rfl) (href tailPost rwSrc P _ hsrc)
  intro a rw'
  have h1 : Q a rw' ⊢ ∃ₛ rw0, ⌜rw0 = rw'⌝ ∗ Q a rw0 :=
    Entails.trans (pure_sepConj_intro_left rfl Entails.rfl)
      (sepExists_intro (fun rw0 => ⌜rw0 = rw'⌝ ∗ Q a rw0) rw')
  exact Entails.trans (sepConj_mono Entails.rfl (sepConj_mono Entails.rfl h1)) (bupd_intro _)

/-- Reflexivity of `MProgSim` on `Eq`. -/
theorem MProgSim.refl {α : Type} (callees : CalleeEnv) (ro : List SepRegion) (p : MProg α) :
    MProgSim callees ro Eq p p :=
  (MProgRefines.refl callees ro p).to_sim

private theorem mprogSim_ret_refl_aux {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {R : List RWRegion → List RWRegion → Prop} (hRF : RegionRelFrame R)
    {m : MProg α} {rwSrc : List RWRegion} {P : SepProp} {Q0 : α → List RWRegion → SepProp}
    (hsrc : MProgOk callees ro tailPost m rwSrc P Q0 tailReclaim) :
    ∀ (a : α) (rwBin : List RWRegion) (Q : α → List RWRegion → SepProp),
      m = .ret a →
      Q0 = (fun x rwSrc' => rwRegionsOwn rwSrc' ∗ regionsOwn ro ∗ Q x rwSrc') →
      R rwSrc rwBin →
      MProgOk callees ro tailPost (.ret a) rwBin P
        (fun x rwBin' => rwRegionsOwn rwBin' ∗ regionsOwn ro ∗
          ∃ₛ rwSrc', ⌜R rwSrc' rwBin'⌝ ∗ Q x rwSrc') tailReclaim := by
  induction hsrc with
  | @ret a0 rw0 P0 _ hpost =>
      intro a rwBin Q heq hQ hR
      cases heq; subst hQ
      obtain ⟨F, recombine, hsplit, hrec⟩ := hRF.decompose rw0 rwBin hR
      obtain ⟨hR1, hjoin⟩ := hrec rw0
      have hupd : rwRegionsOwn rwBin ∗ regionsOwn ro ∗ P0 ⊢
          |==> (rwRegionsOwn (recombine rw0) ∗ regionsOwn ro ∗
            (∃ₛ rwSrc', ⌜R rwSrc' (recombine rw0)⌝ ∗ Q a0 rwSrc')) := by
        have h1 : rwRegionsOwn rwBin ∗ regionsOwn ro ∗ P0 ⊢
            (rwRegionsOwn rw0 ∗ regionsOwn ro ∗ P0) ∗ F :=
          Entails.trans (sepConj_mono hsplit Entails.rfl) (by sep_perm)
        have h2 : (rwRegionsOwn rw0 ∗ regionsOwn ro ∗ P0) ∗ F ⊢
            |==> ((rwRegionsOwn rw0 ∗ regionsOwn ro ∗ Q a0 rw0) ∗ F) :=
          Entails.trans (sepConj_mono hpost Entails.rfl) (bupd_frame_r _ _)
        have h3 : (rwRegionsOwn rw0 ∗ regionsOwn ro ∗ Q a0 rw0) ∗ F ⊢
            rwRegionsOwn (recombine rw0) ∗ regionsOwn ro ∗
              (∃ₛ rwSrc', ⌜R rwSrc' (recombine rw0)⌝ ∗ Q a0 rwSrc') := by
          have hp1 : (rwRegionsOwn rw0 ∗ regionsOwn ro ∗ Q a0 rw0) ∗ F ⊢
              (rwRegionsOwn rw0 ∗ F) ∗ regionsOwn ro ∗ Q a0 rw0 := by sep_perm
          have hj : (rwRegionsOwn rw0 ∗ F) ∗ regionsOwn ro ∗ Q a0 rw0 ⊢
              rwRegionsOwn (recombine rw0) ∗ regionsOwn ro ∗ Q a0 rw0 :=
            sepConj_mono hjoin Entails.rfl
          have hex : Q a0 rw0 ⊢ ∃ₛ rwSrc', ⌜R rwSrc' (recombine rw0)⌝ ∗ Q a0 rwSrc' :=
            Entails.trans (pure_sepConj_intro_left hR1 Entails.rfl)
              (sepExists_intro (fun r0 => ⌜R r0 (recombine rw0)⌝ ∗ Q a0 r0) rw0)
          exact Entails.trans hp1
            (Entails.trans hj (sepConj_mono Entails.rfl (sepConj_mono Entails.rfl hex)))
        exact Entails.trans h1 (Entails.trans h2 (bupd_mono h3))
      exact MProgOk.bupd hupd (MProgOk.ret (bupd_intro _))
  | @bupd _ rw0 rw1 P0 P1 _ hupd _ ih =>
      intro a rwBin Q heq hQ hR
      obtain ⟨F, recombine, hsplit, hrec⟩ := hRF.decompose rw0 rwBin hR
      obtain ⟨hR1, hjoin⟩ := hrec rw1
      have hupd' : rwRegionsOwn rwBin ∗ regionsOwn ro ∗ P0 ⊢
          |==> (rwRegionsOwn (recombine rw1) ∗ regionsOwn ro ∗ P1) := by
        have h1 : rwRegionsOwn rwBin ∗ regionsOwn ro ∗ P0 ⊢
            (rwRegionsOwn rw0 ∗ regionsOwn ro ∗ P0) ∗ F :=
          Entails.trans (sepConj_mono hsplit Entails.rfl) (by sep_perm)
        have h2 : (rwRegionsOwn rw0 ∗ regionsOwn ro ∗ P0) ∗ F ⊢
            |==> ((rwRegionsOwn rw1 ∗ regionsOwn ro ∗ P1) ∗ F) :=
          Entails.trans (sepConj_mono hupd Entails.rfl) (bupd_frame_r _ _)
        have h3 : (rwRegionsOwn rw1 ∗ regionsOwn ro ∗ P1) ∗ F ⊢
            rwRegionsOwn (recombine rw1) ∗ regionsOwn ro ∗ P1 :=
          Entails.trans (by sep_perm) (sepConj_mono hjoin Entails.rfl)
        exact Entails.trans h1 (Entails.trans h2 (bupd_mono h3))
      exact MProgOk.bupd hupd' (ih a (recombine rw1) Q heq hQ hR1)
  | pure_left _ ih => intro a rwBin Q heq hQ hR; exact MProgOk.pure_left (fun hφ => ih hφ a rwBin Q heq hQ hR)
  | exists_left _ ih => intro a rwBin Q heq hQ hR; exact MProgOk.exists_left (fun x => ih x a rwBin Q heq hQ hR)
  | materialize_uninit addr len _ ih =>
      intro a rwBin Q heq hQ hR
      exact MProgOk.materialize_uninit addr len (fun bs hbs => ih bs hbs a rwBin Q heq hQ hR)
  | undef64 _ _ => intro _ _ _ heq _ _; cases heq
  | readMem _ _ _ => intro _ _ _ heq _ _; cases heq
  | readMemPtsTo _ _ _ _ => intro _ _ _ heq _ _; cases heq
  | readMem16 _ _ _ => intro _ _ _ heq _ _; cases heq
  | readMem16PtsTo _ _ _ _ => intro _ _ _ heq _ _; cases heq
  | readMem32 _ _ _ => intro _ _ _ heq _ _; cases heq
  | readMemN _ _ _ => intro _ _ _ heq _ _; cases heq
  | writeMem _ _ _ => intro _ _ _ heq _ _; cases heq
  | readAtomic _ _ _ _ => intro _ _ _ heq _ _; cases heq
  | writeAtomic _ _ _ _ _ => intro _ _ _ heq _ _; cases heq
  | atomicRmwOp _ _ _ _ _ => intro _ _ _ heq _ _; cases heq
  | casOp _ _ _ _ _ => intro _ _ _ heq _ _; cases heq
  | stxrOp _ _ _ _ _ _ _ _ _ => intro _ _ _ heq _ _; cases heq
  | call _ _ _ _ _ => intro _ _ _ heq _ _; cases heq
  | callIndirect _ _ _ _ _ => intro _ _ _ heq _ _; cases heq
  | tailCall _ _ _ => intro _ _ _ heq _ _; cases heq
  | tailCallIndirect _ _ _ => intro _ _ _ heq _ _; cases heq
  | callNoRet _ _ _ => intro _ _ _ heq _ _; cases heq

/-- Return reflexivity of `MProgSim` for any frame-preserving region relation `R`. -/
theorem MProgSim.ret_refl {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {R : List RWRegion → List RWRegion → Prop} (hRF : RegionRelFrame R) (a : α) :
    MProgSim callees ro R (.ret a) (.ret a) :=
  fun _ _ rwBin _ Q _ hR hsrc => mprogSim_ret_refl_aux hRF hsrc a rwBin Q rfl rfl hR

/-- Relational composition of two `MProgSim` simulations. -/
theorem MProgSim.comp {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {R1 R2 : List RWRegion → List RWRegion → Prop} {p1 p2 p3 : MProg α}
    (h12 : MProgSim callees ro R1 p1 p2)
    (h23 : MProgSim callees ro R2 p2 p3) :
    MProgSim callees ro (fun rw1 rw3 => ∃ rw2, R1 rw1 rw2 ∧ R2 rw2 rw3) p1 p3 := by
  intro tailPost rw1 rw3 P Q _ ⟨rw2, hR1, hR2⟩ hp1
  have hp3 := h23 tailPost rw2 rw3 P _ hR2 (h12 tailPost rw1 rw2 P Q hR1 hp1)
  refine MProgOk.conseq Entails.rfl ?_ (fun _ => Entails.rfl) hp3
  intro a rw3'
  have h1 : (∃ₛ rw2', ⌜R2 rw2' rw3'⌝ ∗ ∃ₛ rw1', ⌜R1 rw1' rw2'⌝ ∗ Q a rw1') ⊢
      ∃ₛ rw1', ⌜∃ rw2', R1 rw1' rw2' ∧ R2 rw2' rw3'⌝ ∗ Q a rw1' := by
    apply sepExists_elim; intro rw2'
    apply pure_sepConj_elim_left; intro h2'
    apply sepExists_elim; intro rw1'
    apply pure_sepConj_elim_left; intro h1'
    exact Entails.trans (pure_sepConj_intro_left ⟨rw2', h1', h2'⟩ Entails.rfl)
      (sepExists_intro (fun r1 => ⌜∃ r2, R1 r1 r2 ∧ R2 r2 rw3'⌝ ∗ Q a r1) rw1')
  exact Entails.trans (sepConj_mono Entails.rfl (sepConj_mono Entails.rfl h1)) (bupd_intro _)

/-- Transitivity of `MProgSim` for any reflexive, transitive relation `R`. -/
theorem MProgSim.trans {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {R : List RWRegion → List RWRegion → Prop} {p1 p2 p3 : MProg α}
    (hRrefl : ∀ a, R a a)
    (hRtrans : ∀ a b c, R a b → R b c → R a c)
    (h12 : MProgSim callees ro R p1 p2)
    (h23 : MProgSim callees ro R p2 p3) :
    MProgSim callees ro R p1 p3 := by
  intro tailPost rw1 rw3 P Q _ hR hp1
  have hcomp := MProgSim.comp h12 h23 tailPost rw1 rw3 P Q ⟨rw1, hRrefl rw1, hR⟩ hp1
  refine MProgOk.conseq Entails.rfl ?_ (fun _ => Entails.rfl) hcomp
  intro a rw3'
  have hw : (∃ₛ rw1', ⌜∃ rw2', R rw1' rw2' ∧ R rw2' rw3'⌝ ∗ Q a rw1') ⊢
      ∃ₛ rw1', ⌜R rw1' rw3'⌝ ∗ Q a rw1' := by
    apply sepExists_elim; intro rw1'
    apply pure_sepConj_elim_left; intro ⟨rw2', ha, hb⟩
    exact Entails.trans (pure_sepConj_intro_left (hRtrans rw1' rw2' rw3' ha hb) Entails.rfl)
      (sepExists_intro (fun r1 => ⌜R r1 rw3'⌝ ∗ Q a r1) rw1')
  exact Entails.trans (sepConj_mono Entails.rfl (sepConj_mono Entails.rfl hw)) (bupd_intro _)

/-- Sequential bind congruence for `MProgSim` (holds for any relation `R`). -/
theorem MProgSim.bind {α β : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {R : List RWRegion → List RWRegion → Prop}
    {pSrc pBin : MProg α} {fSrc fBin : α → MProg β}
    (hp : MProgSim callees ro R pSrc pBin)
    (hf : ∀ a, MProgSim callees ro R (fSrc a) (fBin a)) :
    MProgSim callees ro R (pSrc.bind fSrc) (pBin.bind fBin) := by
  intro tailPost rwSrc rwBin P Q _ hR hsrc
  have hpBin := hp tailPost rwSrc rwBin P _ hR (MProgOk.bind_inv hsrc)
  refine MProgOk.bind hpBin ?_
  intro a rwMidBin
  exact MProgOk.exists_left fun rwMidSrc => MProgOk.pure_left fun hRMid =>
    hf a tailPost rwMidSrc rwMidBin _ Q hRMid MProgOk.of_wpFrame

theorem MProgSim.ite {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {R : List RWRegion → List RWRegion → Prop}
    {c : Bool} {pSrc1 pSrc2 pBin1 pBin2 : MProg α}
    (ht : c = true → MProgSim callees ro R pSrc1 pBin1)
    (hf : c = false → MProgSim callees ro R pSrc2 pBin2) :
    MProgSim callees ro R (if c then pSrc1 else pSrc2) (if c then pBin1 else pBin2) := by
  cases hc : c
  · simpa only [Bool.false_eq_true, ↓reduceIte] using hf hc
  · simpa only [↓reduceIte] using ht hc

theorem MProgSim.ite_prop {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {R : List RWRegion → List RWRegion → Prop}
    {c : Prop} [Decidable c] {pSrc1 pSrc2 pBin1 pBin2 : MProg α}
    (ht : c → MProgSim callees ro R pSrc1 pBin1)
    (hf : ¬ c → MProgSim callees ro R pSrc2 pBin2) :
    MProgSim callees ro R (if c then pSrc1 else pSrc2) (if c then pBin1 else pBin2) := by
  by_cases hc : c
  · simpa only [hc, ↓reduceIte] using ht hc
  · simpa only [hc, ↓reduceIte] using hf hc

/-! ## Compiler-Optimization Transfer Rules -/

/-! ### 1. Lockstep Loop Simulation (`sim_loop_lockstep`) -/

/-- Arbitrary-trip-count lockstep simulation for `whilePureCondM` loops. -/
theorem sim_loop_lockstep {σ : Type} (callees : CalleeEnv) (ro : List SepRegion)
    (cond : σ → Bool) (bodySrc bodyBin : σ → MProg σ)
    (hbody : ∀ s, cond s = true → MProgRefines callees ro (bodySrc s) (bodyBin s)) :
    ∀ (fuel : Nat) (s : σ),
      MProgRefines callees ro (whilePureCondM cond bodySrc fuel s)
        (whilePureCondM cond bodyBin fuel s)
  | 0, _ => MProgRefines.refl callees ro .fail
  | fuel + 1, s => by
      simp only [whilePureCondM_succ]
      exact MProgRefines.ite
        (fun hcond => MProgRefines.bind (hbody s hcond)
          (sim_loop_lockstep callees ro cond bodySrc bodyBin hbody fuel))
        (fun _ => MProgRefines.refl callees ro (.ret s))

/-- Arbitrary-trip-count lockstep simulation for effectful-condition `whileM` loops. -/
theorem sim_whileM_lockstep {σ : Type} (callees : CalleeEnv) (ro : List SepRegion)
    (condSrc condBin : σ → MProg Bool) (bodySrc bodyBin : σ → MProg σ)
    (hcond : ∀ s, MProgRefines callees ro (condSrc s) (condBin s))
    (hbody : ∀ s, MProgRefines callees ro (bodySrc s) (bodyBin s)) :
    ∀ (fuel : Nat) (s : σ),
      MProgRefines callees ro (whileM condSrc bodySrc fuel s)
        (whileM condBin bodyBin fuel s)
  | 0, _ => MProgRefines.refl callees ro .fail
  | fuel + 1, s => by
      simp only [whileM_succ]
      refine MProgRefines.bind (hcond s) fun b => ?_
      cases b
      · simpa only [Bool.false_eq_true, ↓reduceIte] using MProgRefines.refl callees ro (.ret s)
      · simpa only [↓reduceIte] using MProgRefines.bind (hbody s)
          (sim_whileM_lockstep callees ro condSrc condBin bodySrc bodyBin hcond hbody fuel)

/-- Arbitrary-trip-count lockstep simulation for `forRangeFromM` under `MProgRefines`. -/
theorem sim_forRangeFromM_lockstep {σ : Type} (callees : CalleeEnv) (ro : List SepRegion)
    (start count : Nat) (bodySrc bodyBin : Nat → σ → MProg σ)
    (hbody : ∀ i s, start ≤ i → i < start + count →
      MProgRefines callees ro (bodySrc i s) (bodyBin i s)) :
    ∀ s : σ,
      MProgRefines callees ro (forRangeFromM start count bodySrc s)
        (forRangeFromM start count bodyBin s) := by
  induction count generalizing start with
  | zero => intro s; exact MProgRefines.refl callees ro (.ret s)
  | succ count ih =>
      intro s
      simp only [forRangeFromM_succ]
      exact MProgRefines.bind (hbody start s (Nat.le_refl _) (by omega))
        (ih (start + 1) (fun i t hlo hhi => hbody i t (by omega) (by omega)))

/-- Arbitrary-trip-count lockstep simulation for `forRangeM` under `MProgRefines`. -/
theorem sim_forRangeM_lockstep {σ : Type} (callees : CalleeEnv) (ro : List SepRegion)
    (n : Nat) (bodySrc bodyBin : Nat → σ → MProg σ)
    (hbody : ∀ i s, i < n → MProgRefines callees ro (bodySrc i s) (bodyBin i s))
    (s : σ) :
    MProgRefines callees ro (forRangeM n bodySrc s) (forRangeM n bodyBin s) :=
  sim_forRangeFromM_lockstep callees ro 0 n bodySrc bodyBin
    (fun i t _ hhi => hbody i t (by omega)) s

/-- Arbitrary-trip-count lockstep simulation for `forRangeFromM` under relational `MProgSim`. -/
theorem sim_forRangeFromM_lockstep_rel {σ : Type} (callees : CalleeEnv) (ro : List SepRegion)
    {R : List RWRegion → List RWRegion → Prop} (hRF : RegionRelFrame R)
    (start count : Nat) (bodySrc bodyBin : Nat → σ → MProg σ)
    (hbody : ∀ i s, start ≤ i → i < start + count →
      MProgSim callees ro R (bodySrc i s) (bodyBin i s)) :
    ∀ s : σ,
      MProgSim callees ro R (forRangeFromM start count bodySrc s)
        (forRangeFromM start count bodyBin s) := by
  induction count generalizing start with
  | zero => intro s; exact MProgSim.ret_refl hRF s
  | succ count ih =>
      intro s
      simp only [forRangeFromM_succ]
      exact MProgSim.bind (hbody start s (Nat.le_refl _) (by omega))
        (ih (start + 1) (fun i t hlo hhi => hbody i t (by omega) (by omega)))

/-- Arbitrary-trip-count lockstep simulation for `forRangeM` under relational `MProgSim`. -/
theorem sim_forRangeM_lockstep_rel {σ : Type} (callees : CalleeEnv) (ro : List SepRegion)
    {R : List RWRegion → List RWRegion → Prop} (hRF : RegionRelFrame R)
    (n : Nat) (bodySrc bodyBin : Nat → σ → MProg σ)
    (hbody : ∀ i s, i < n → MProgSim callees ro R (bodySrc i s) (bodyBin i s))
    (s : σ) :
    MProgSim callees ro R (forRangeM n bodySrc s) (forRangeM n bodyBin s) :=
  sim_forRangeFromM_lockstep_rel callees ro hRF 0 n bodySrc bodyBin
    (fun i t _ hhi => hbody i t (by omega)) s

/-! ### 2. Arbitrary-Trip-Count `k`-Way Loop Unrolling (`forRangeM_unroll_k`, `sim_loop_unroll_k`) -/

/-- Chunking law for `forRangeFromM`: `q * k` steps equal `q` iterations of `k`-step chunks. -/
theorem forRangeFromM_mul {σ : Type} :
    ∀ (q k start : Nat) (body : Nat → σ → MProg σ) (s : σ),
      forRangeFromM start (q * k) body s =
        forRangeM q (fun i st => forRangeFromM (start + i * k) k body st) s
  | 0, k, start, body, s => by simp [forRangeM]
  | q + 1, k, start, body, s => by
      have hmul : (q + 1) * k = k + q * k := by rw [Nat.succ_mul, Nat.add_comm]
      rw [hmul, forRangeFromM_add k (q * k) start body s]
      simp only [forRangeM, forRangeFromM_succ, Nat.zero_mul, Nat.add_zero]
      congr 1; funext s'
      rw [forRangeFromM_mul q k (start + k) body s']
      simp only [forRangeM]
      have hshift := forRangeFromM_shift 0 1 q
        (fun i st => forRangeFromM (start + i * k) k body st) s'
      simp only [Nat.zero_add] at hshift
      rw [hshift]
      congr 1; funext i st
      have hidx : start + k + i * k = start + (i + 1) * k := by rw [Nat.succ_mul]; omega
      rw [hidx]

/-- Exact arbitrary-trip-count `k`-way unrolling equality for `forRangeFromM`:
    `forRangeFromM start n body s` equals `n / k` chunks of `k` steps followed by `n % k`
    remainder epilogue steps. -/
theorem forRangeFromM_unroll_k {σ : Type} (start n k : Nat)
    (body : Nat → σ → MProg σ) (s : σ) :
    forRangeFromM start n body s =
      (forRangeM (n / k) (fun q st => forRangeFromM (start + q * k) k body st) s).bind
        (forRangeFromM (start + (n / k) * k) (n % k) body) := by
  have hdiv : (n / k) * k + n % k = n := by rw [Nat.mul_comm]; exact Nat.div_add_mod n k
  have h1 := forRangeFromM_add ((n / k) * k) (n % k) start body s
  rw [hdiv, forRangeFromM_mul (n / k) k start body s] at h1
  exact h1

/-- Exact arbitrary-trip-count `k`-way unrolling equality for `forRangeM`. -/
theorem forRangeM_unroll_k {σ : Type} (n k : Nat)
    (body : Nat → σ → MProg σ) (s : σ) :
    forRangeM n body s =
      (forRangeM (n / k) (fun q st => forRangeFromM (q * k) k body st) s).bind
        (forRangeFromM ((n / k) * k) (n % k) body) := by
  simpa only [forRangeM, Nat.zero_add] using forRangeFromM_unroll_k 0 n k body s

/-- Exact arbitrary-trip-count `k`-way unrolling equality for `repeatM`. -/
theorem repeatM_unroll_k {σ : Type} (n k : Nat) (step : σ → MProg σ) (s : σ) :
    repeatM n step s =
      (repeatM (n / k) (repeatM k step) s).bind (repeatM (n % k) step) := by
  have h := forRangeM_unroll_k n k (fun _ t => step t) s
  rw [forRangeM, forRangeFromM_const] at h
  have hchunk : (fun q st => forRangeFromM (q * k) k (fun _ t => step t) st) =
      (fun _ st => repeatM k step st) := by
    funext q st; exact forRangeFromM_const step (q * k) k st
  have hepi : forRangeFromM ((n / k) * k) (n % k) (fun _ t => step t) = repeatM (n % k) step := by
    funext st; exact forRangeFromM_const step ((n / k) * k) (n % k) st
  rw [hchunk, hepi, forRangeM, forRangeFromM_const] at h
  exact h

/-- Compiler-optimization transfer for arbitrary-trip-count `k`-way loop unrolling (and SIMD /
    peephole chunk optimization): prove only that each `k`-step chunk `chunkBin q` refines `k`
    scalar steps and `epilogueBin` refines the `n % k` remainder. -/
theorem sim_loop_unroll_k {σ : Type} (callees : CalleeEnv) (ro : List SepRegion)
    (start n k : Nat)
    (bodySrc : Nat → σ → MProg σ)
    (chunkBin : Nat → σ → MProg σ)
    (epilogueBin : σ → MProg σ)
    (hchunk : ∀ q st, q < n / k →
      MProgRefines callees ro (forRangeFromM (start + q * k) k bodySrc st) (chunkBin q st))
    (hepi : ∀ st,
      MProgRefines callees ro
        (forRangeFromM (start + (n / k) * k) (n % k) bodySrc st) (epilogueBin st))
    (s : σ) :
    MProgRefines callees ro
      (forRangeFromM start n bodySrc s)
      ((forRangeM (n / k) chunkBin s).bind epilogueBin) := by
  rw [forRangeFromM_unroll_k start n k bodySrc s]
  exact MProgRefines.bind
    (sim_forRangeM_lockstep callees ro (n / k)
      (fun q st => forRangeFromM (start + q * k) k bodySrc st) chunkBin hchunk s)
    hepi

/-- Relational (`MProgSim`) variant of `sim_loop_unroll_k` for any frame-preserving relation `R`. -/
theorem sim_loop_unroll_k_rel {σ : Type} (callees : CalleeEnv) (ro : List SepRegion)
    {R : List RWRegion → List RWRegion → Prop} (hRF : RegionRelFrame R)
    (start n k : Nat)
    (bodySrc : Nat → σ → MProg σ)
    (chunkBin : Nat → σ → MProg σ)
    (epilogueBin : σ → MProg σ)
    (hchunk : ∀ q st, q < n / k →
      MProgSim callees ro R (forRangeFromM (start + q * k) k bodySrc st) (chunkBin q st))
    (hepi : ∀ st,
      MProgSim callees ro R
        (forRangeFromM (start + (n / k) * k) (n % k) bodySrc st) (epilogueBin st))
    (s : σ) :
    MProgSim callees ro R
      (forRangeFromM start n bodySrc s)
      ((forRangeM (n / k) chunkBin s).bind epilogueBin) := by
  rw [forRangeFromM_unroll_k start n k bodySrc s]
  exact MProgSim.bind
    (sim_forRangeM_lockstep_rel callees ro hRF (n / k)
      (fun q st => forRangeFromM (start + q * k) k bodySrc st) chunkBin hchunk s)
    hepi

/-! #### Pure / Option Versions on `VDec.High.forRange` & `VDec.High.forRangePure` -/

/-- Splitting law for `VDec.High.forRange`. -/
theorem forRange_add {σ : Type _} (m : Nat) :
    ∀ (n : Nat) (body : Nat → σ → Option σ) (s : σ),
      forRange (m + n) body s =
        (forRange m body s).bind (forRange n (fun j t => body (m + j) t))
  | 0, body, s => by
      simp only [Nat.add_zero]
      cases forRange m body s <;> rfl
  | n + 1, body, s => by
      have h1 : m + (n + 1) = (m + n) + 1 := by omega
      rw [h1, forRange_succ, forRange_add m n body s]
      cases forRange m body s with
      | none => rfl
      | some s' => simp only [Option.bind_some, forRange_succ]

/-- Chunking law for `VDec.High.forRange`. -/
theorem forRange_mul {σ : Type _} :
    ∀ (q k : Nat) (body : Nat → σ → Option σ) (s : σ),
      forRange (q * k) body s =
        forRange q (fun i st => forRange k (fun j t => body (i * k + j) t) st) s
  | 0, _, _, _ => by simp [forRange_zero]
  | q + 1, k, body, s => by
      rw [Nat.succ_mul, forRange_add (q * k) k body s, forRange_mul q k body s, forRange_succ]

/-- Exact arbitrary-trip-count `k`-way unrolling equality for `VDec.High.forRange`. -/
theorem forRange_unroll_k {σ : Type _} (n k : Nat)
    (body : Nat → σ → Option σ) (s : σ) :
    forRange n body s =
      (forRange (n / k) (fun q st => forRange k (fun j t => body (q * k + j) t) st) s).bind
        (forRange (n % k) (fun j t => body ((n / k) * k + j) t)) := by
  have hdiv : (n / k) * k + n % k = n := by rw [Nat.mul_comm]; exact Nat.div_add_mod n k
  have h1 := forRange_add ((n / k) * k) (n % k) body s
  rw [hdiv, forRange_mul (n / k) k body s] at h1
  exact h1

/-- Splitting law for `VDec.High.forRangePure`. -/
theorem forRangePure_add {σ : Type _} (m : Nat) :
    ∀ (n : Nat) (body : Nat → σ → σ) (s : σ),
      forRangePure (m + n) body s =
        forRangePure n (fun j t => body (m + j) t) (forRangePure m body s)
  | 0, _, _ => rfl
  | n + 1, body, s => by
      have h1 : m + (n + 1) = (m + n) + 1 := by omega
      rw [h1, forRangePure_succ, forRangePure_succ, forRangePure_add m n body s]

/-- Chunking law for `VDec.High.forRangePure`. -/
theorem forRangePure_mul {σ : Type _} :
    ∀ (q k : Nat) (body : Nat → σ → σ) (s : σ),
      forRangePure (q * k) body s =
        forRangePure q (fun i st => forRangePure k (fun j t => body (i * k + j) t) st) s
  | 0, _, _, _ => by simp [forRangePure_zero]
  | q + 1, k, body, s => by
      rw [Nat.succ_mul, forRangePure_add (q * k) k body s, forRangePure_mul q k body s,
        forRangePure_succ]

/-- Exact arbitrary-trip-count `k`-way unrolling equality for `VDec.High.forRangePure`. -/
theorem forRangePure_unroll_k {σ : Type _} (n k : Nat)
    (body : Nat → σ → σ) (s : σ) :
    forRangePure n body s =
      forRangePure (n % k) (fun j t => body ((n / k) * k + j) t)
        (forRangePure (n / k) (fun q st => forRangePure k (fun j t => body (q * k + j) t) st) s) := by
  have hdiv : (n / k) * k + n % k = n := by rw [Nat.mul_comm]; exact Nat.div_add_mod n k
  have h1 := forRangePure_add ((n / k) * k) (n % k) body s
  rw [hdiv, forRangePure_mul (n / k) k body s] at h1
  exact h1

/-! ### 3. Loop-Invariant Code Motion (`sim_licm_hoist`) -/

/-- Eliminating a redundant read from a read-only region `ro` refines the unhoisted read. -/
theorem sim_readMem_ro_elim {α : Type} (callees : CalleeEnv) (ro : List SepRegion)
    (addr : BitVec 64) (w : MemWidth) (bs : List (BitVec 8))
    (k : List (BitVec 8) → MProg α)
    (hro : readMemRegions (sepRegionsToMem ro) addr w = some bs) :
    MProgRefines callees ro ((MProg.load addr w).bind k) (k bs) := by
  intro tailPost rw P Q _ hsrc
  simp only [MProg.load, MProg.readMem_bind, MProg.ret_bind] at hsrc
  exact MProgOk.readMem_ro_elim hro hsrc

/-- Eliminating repeated read-only loads inside `forRangeFromM` once `bs` is known from `ro`. -/
theorem sim_licm_hoist_forRangeFromM_elim {σ : Type} (callees : CalleeEnv) (ro : List SepRegion)
    (addr : BitVec 64) (w : MemWidth) (bs : List (BitVec 8))
    (start count : Nat) (step : List (BitVec 8) → Nat → σ → MProg σ) (s : σ)
    (hro : readMemRegions (sepRegionsToMem ro) addr w = some bs) :
    MProgRefines callees ro
      (forRangeFromM start count (fun i st => (MProg.load addr w).bind (fun v => step v i st)) s)
      (forRangeFromM start count (step bs) s) :=
  sim_forRangeFromM_lockstep callees ro start count
    (fun i st => (MProg.load addr w).bind (fun v => step v i st))
    (step bs)
    (fun i st _ _ => sim_readMem_ro_elim callees ro addr w bs (fun v => step v i st) hro) s

/-- Unconditional `MProgRefines` LICM hoisting rule for a non-empty `forRangeFromM` loop
    (`0 < count`): hoisting a read-only `MProg.load addr w` before the loop refines re-reading
    `addr` on every iteration, even across arbitrary callee invocations inside the loop body. -/
theorem sim_licm_hoist {σ : Type} (callees : CalleeEnv) (ro : List SepRegion)
    (addr : BitVec 64) (w : MemWidth) (bs : List (BitVec 8))
    (start count : Nat) (hpos : 0 < count)
    (step : List (BitVec 8) → Nat → σ → MProg σ) (s : σ)
    (hro : readMemRegions (sepRegionsToMem ro) addr w = some bs) :
    MProgRefines callees ro
      (forRangeFromM start count (fun i st => (MProg.load addr w).bind (fun v => step v i st)) s)
      ((MProg.load addr w).bind (fun v => forRangeFromM start count (step v) s)) := by
  cases count with
  | zero => omega
  | succ c =>
      intro tailPost rw P Q _ hsrc
      simp only [forRangeFromM_succ, MProg.load, MProg.readMem_bind, MProg.ret_bind] at hsrc ⊢
      refine mprogOk_readMem_ro_step_aux hsrc addr w _ bs _ rfl hro ?_
      intro rw0 P0 hread hcont
      have href := MProgRefines.bind (MProgRefines.refl callees ro (step bs start s))
        (fun s1 => sim_licm_hoist_forRangeFromM_elim callees ro addr w bs (start + 1) c step s1 hro)
      exact MProgOk.readMem hread (href tailPost rw0 P0 Q hcont)

/-- Hoisting a read-only `MProg.load addr w` before an arbitrary `forRangeFromM` loop (including
    `count = 0`) whenever `addr` is readable on entry (`readStateMem ... = some bs`). -/
theorem MProgOk.licm_hoist_forRangeFromM {σ : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {addr : BitVec 64} {w : MemWidth} {bs : List (BitVec 8)}
    {start count : Nat} {step : List (BitVec 8) → Nat → σ → MProg σ} {s : σ}
    {rw : List RWRegion} {P : SepProp} {Q : σ → List RWRegion → SepProp}
    (hro : readMemRegions (sepRegionsToMem ro) addr w = some bs)
    (hread : readStateMem (sepRegionsToMem ro) rw addr w = some bs)
    (hsrc : MProgOk callees ro tailPost
      (forRangeFromM start count (fun i st => (MProg.load addr w).bind (fun v => step v i st)) s)
      rw P Q tailReclaim) :
    MProgOk callees ro tailPost
      ((MProg.load addr w).bind (fun v => forRangeFromM start count (step v) s)) rw P Q tailReclaim := by
  simp only [MProg.load, MProg.readMem_bind, MProg.ret_bind]
  exact MProgOk.readMem hread
    (sim_licm_hoist_forRangeFromM_elim callees ro addr w bs start count step s hro
      tailPost rw P Q hsrc)

/-- Eliminating repeated read-only loads inside a `whilePureCondM` loop. -/
theorem sim_licm_hoist_whilePureCondM_elim {σ : Type} (callees : CalleeEnv) (ro : List SepRegion)
    (addr : BitVec 64) (w : MemWidth) (bs : List (BitVec 8))
    (cond : σ → Bool) (step : List (BitVec 8) → σ → MProg σ)
    (hro : readMemRegions (sepRegionsToMem ro) addr w = some bs)
    (fuel : Nat) (s : σ) :
    MProgRefines callees ro
      (whilePureCondM cond (fun st => (MProg.load addr w).bind (fun v => step v st)) fuel s)
      (whilePureCondM cond (step bs) fuel s) :=
  sim_loop_lockstep callees ro cond
    (fun st => (MProg.load addr w).bind (fun v => step v st)) (step bs)
    (fun st _ => sim_readMem_ro_elim callees ro addr w bs (fun v => step v st) hro) fuel s

/-- Hoisting a read-only `MProg.load addr w` before a `whilePureCondM` loop whenever `addr` is
    readable on entry (`readStateMem ... = some bs`). -/
theorem MProgOk.licm_hoist_whilePureCondM {σ : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {addr : BitVec 64} {w : MemWidth} {bs : List (BitVec 8)}
    {cond : σ → Bool} {step : List (BitVec 8) → σ → MProg σ} {fuel : Nat} {s : σ}
    {rw : List RWRegion} {P : SepProp} {Q : σ → List RWRegion → SepProp}
    (hro : readMemRegions (sepRegionsToMem ro) addr w = some bs)
    (hread : readStateMem (sepRegionsToMem ro) rw addr w = some bs)
    (hsrc : MProgOk callees ro tailPost
      (whilePureCondM cond (fun st => (MProg.load addr w).bind (fun v => step v st)) fuel s)
      rw P Q tailReclaim) :
    MProgOk callees ro tailPost
      ((MProg.load addr w).bind (fun v => whilePureCondM cond (step v) fuel s)) rw P Q tailReclaim := by
  simp only [MProg.load, MProg.readMem_bind, MProg.ret_bind]
  exact MProgOk.readMem hread
    (sim_licm_hoist_whilePureCondM_elim callees ro addr w bs cond step hro fuel s
      tailPost rw P Q hsrc)

/-- Hoisting a load from an unmodified `rw` (or `ro`) region before `forRangeFromM`: if `Inv`
    maintains `readStateMem (sepRegionsToMem ro) rw addr w = some bs` across every step of
    `step bs`, then the hoisted loop satisfies the same Hoare invariant as the unhoisted loop. -/
theorem MProgOk.licm_hoist_rw_forRangeFromM {σ : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp}
    {addr : BitVec 64} {w : MemWidth} {bs : List (BitVec 8)}
    {start count : Nat} {step : List (BitVec 8) → Nat → σ → MProg σ}
    (Inv : Nat → σ → List RWRegion → SepProp)
    {s : σ} {rw : List RWRegion}
    (hread0 : readStateMem (sepRegionsToMem ro) rw addr w = some bs)
    (hstep : ∀ i st rw0, start ≤ i → i < start + count →
      readStateMem (sepRegionsToMem ro) rw0 addr w = some bs →
      MProgOk callees ro tailPost (step bs i st) rw0 (Inv i st rw0)
        (fun st' rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗
          ⌜readStateMem (sepRegionsToMem ro) rw' addr w = some bs⌝ ∗ Inv (i + 1) st' rw')) :
    MProgOk callees ro tailPost
      ((MProg.load addr w).bind (fun v => forRangeFromM start count (step v) s)) rw (Inv start s rw)
      (fun s' rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ Inv (start + count) s' rw') := by
  simp only [MProg.load, MProg.readMem_bind, MProg.ret_bind]
  apply MProgOk.readMem hread0
  have hinv := MProgOk.forRangeFromM_inv start count (step bs)
    (fun i st rw0 => ⌜readStateMem (sepRegionsToMem ro) rw0 addr w = some bs⌝ ∗ Inv i st rw0)
    (fun i st rw0 hlo hhi => MProgOk.pure_left (fun hr => hstep i st rw0 hlo hhi hr))
    (s := s) (rw := rw)
  refine MProgOk.conseq ?_ ?_ (fun _ => Entails.rfl) hinv
  · exact pure_sepConj_intro_left hread0 Entails.rfl
  · intro s' rw'
    have h1 : rwRegionsOwn rw' ∗ regionsOwn ro ∗
        (⌜readStateMem (sepRegionsToMem ro) rw' addr w = some bs⌝ ∗ Inv (start + count) s' rw') ⊢
        ⌜readStateMem (sepRegionsToMem ro) rw' addr w = some bs⌝ ∗
          (rwRegionsOwn rw' ∗ regionsOwn ro ∗ Inv (start + count) s' rw') := by sep_perm
    exact Entails.trans h1 (pure_sepConj_elim_left (fun _ => bupd_intro _))

/-! ### 4. Callee Inlining & Monomorphization Transfer (`MProgOk.inline_callee`, `sim_inline_callee`) -/

private theorem mprogOk_noTail_weaken {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {m : MProg α} {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
    (hok : MProgOk callees ro (fun _ => ⌜False⌝) m rw P Q (some ⌜False⌝)) :
    MProgOk callees ro tailPost m rw P Q tailReclaim := by
  have htr : ∀ (pre R : SepProp),
      tailPreWith pre R (some ⌜False⌝) ⊢ tailPreWith pre R tailReclaim := fun pre R => by
    have hperm : tailPreWith pre R (some ⌜False⌝) ⊢ ⌜False⌝ ∗ (pre ∗ R) := by
      simp only [tailPreWith]; sep_perm
    exact Entails.trans hperm (pure_sepConj_elim_left False.elim)
  induction hok with
  | ret hpost => exact MProgOk.ret hpost
  | undef64 _ ih => exact MProgOk.undef64 ih
  | readMem hread _ ih => exact MProgOk.readMem hread ih
  | readMemPtsTo hlen hpre _ ih => exact MProgOk.readMemPtsTo hlen hpre ih
  | readMem16 hread _ ih => exact MProgOk.readMem16 hread ih
  | readMem16PtsTo hlen hpre _ ih => exact MProgOk.readMem16PtsTo hlen hpre ih
  | readMem32 hread _ ih => exact MProgOk.readMem32 hread ih
  | readMemN hread _ ih => exact MProgOk.readMemN hread ih
  | writeMem hwrite _ ih => exact MProgOk.writeMem hwrite ih
  | readAtomic hal hread _ ih => exact MProgOk.readAtomic hal hread ih
  | writeAtomic hal hlen hwrite _ ih => exact MProgOk.writeAtomic hal hlen hwrite ih
  | atomicRmwOp hal hread hwrite _ ih => exact MProgOk.atomicRmwOp hal hread hwrite ih
  | casOp hal hread hwrite _ ih => exact MProgOk.casOp hal hread hwrite ih
  | stxrOp hal hlen hread hwrite hfuel _ _ ihS ihF =>
      exact MProgOk.stxrOp hal hlen hread hwrite hfuel ihS ihF
  | call hcall hpre hpost _ ih => exact MProgOk.call hcall hpre hpost ih
  | callIndirect hcall hpre hpost _ ih => exact MProgOk.callIndirect hcall hpre hpost ih
  | tailCall hcall hpre hret =>
      exact MProgOk.tailCall hcall (Entails.trans hpre (bupd_mono (htr _ _)))
        (fun rv => Entails.trans (hret rv) (bupd_mono (pure_elim False.elim)))
  | tailCallIndirect hcall hpre hret =>
      exact MProgOk.tailCallIndirect hcall (Entails.trans hpre (bupd_mono (htr _ _)))
        (fun rv => Entails.trans (hret rv) (bupd_mono (pure_elim False.elim)))
  | callNoRet hcall hpre hfalse => exact MProgOk.callNoRet hcall hpre hfalse
  | bupd hupd _ ih => exact MProgOk.bupd hupd ih
  | pure_left _ ih => exact MProgOk.pure_left ih
  | exists_left _ ih => exact MProgOk.exists_left ih
  | materialize_uninit addr len _ ih => exact MProgOk.materialize_uninit addr len ih

/-- Direct `MProgOk` callee-inlining rule: replaces a call to `spec` with an inlined `bodyInlined`
    satisfying `spec` (with no tail calls) and repacks `spec.post args rv ∗ R` into the caller's
    post-call regions `rwOf rv` and residual frame `pOf rv`. -/
theorem MProgOk.inline_callee {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {args : List Val} {rc : Nat} {bodyInlined : MProg (List Val)} {k : List Val → MProg α}
    {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
    {spec : IRCallSpec} {R : SepProp}
    {rwOf : List Val → List RWRegion} {pOf : List Val → SepProp}
    (hbody : MProgOk callees ro (fun _ => ⌜False⌝) bodyInlined rw P
      (fun rv _ => ⌜rv.length = rc ∧ ∀ v ∈ rv, ∃ x : BitVec 64, v = .i64 x⌝ ∗
        spec.post args rv ∗ R) (some ⌜False⌝))
    (hpost : ∀ rv : List Val, rv.length = rc → (∀ v ∈ rv, ∃ x : BitVec 64, v = .i64 x) →
      spec.post args rv ∗ R ⊢ |==> (rwRegionsOwn (rwOf rv) ∗ regionsOwn ro ∗ pOf rv))
    (hk : ∀ rv : List Val, rv.length = rc → (∀ v ∈ rv, ∃ x : BitVec 64, v = .i64 x) →
      MProgOk callees ro tailPost (k rv) (rwOf rv) (pOf rv) Q tailReclaim) :
    MProgOk callees ro tailPost (bodyInlined.bind k) rw P Q tailReclaim := by
  have hbody' : MProgOk callees ro tailPost bodyInlined rw P
      (fun rv _ => ⌜rv.length = rc ∧ ∀ v ∈ rv, ∃ x : BitVec 64, v = .i64 x⌝ ∗
        spec.post args rv ∗ R) tailReclaim :=
    mprogOk_noTail_weaken hbody
  refine MProgOk.bind_repack
    (rwOf := rwOf)
    (pOf := fun rv => ⌜rv.length = rc ∧ ∀ v ∈ rv, ∃ x : BitVec 64, v = .i64 x⌝ ∗ pOf rv)
    hbody' ?_ (fun rv => MProgOk.pure_left fun ⟨hlen, hi64⟩ => hk rv hlen hi64)
  intro rv _
  apply pure_sepConj_elim_left
  intro ⟨hlen, hi64⟩
  have h2 : rwRegionsOwn (rwOf rv) ∗ regionsOwn ro ∗ pOf rv ⊢
      rwRegionsOwn (rwOf rv) ∗ regionsOwn ro ∗
        (⌜rv.length = rc ∧ ∀ v ∈ rv, ∃ x : BitVec 64, v = .i64 x⌝ ∗ pOf rv) :=
    sepConj_mono Entails.rfl
      (sepConj_mono Entails.rfl (pure_sepConj_intro_left ⟨hlen, hi64⟩ Entails.rfl))
  exact Entails.trans (hpost rv hlen hi64) (bupd_mono h2)

private theorem sim_inline_callee_aux {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {m : MProg α} {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
    (hok : MProgOk callees ro tailPost m rw P Q tailReclaim) :
    ∀ (sym : SymId) (args : List Val) (rc : Nat)
      (bodyInlined : MProg (List Val)) (k : List Val → MProg α),
      m = .call sym args rc k →
      (∀ (spec : IRCallSpec) (rw0 : List RWRegion) (P0 R : SepProp),
        callees.hasCall sym spec →
        (rwRegionsOwn rw0 ∗ regionsOwn ro ∗ P0 ⊢ |==> (spec.pre args ∗ R)) →
        MProgOk callees ro (fun _ => ⌜False⌝) bodyInlined rw0 P0
          (fun rv _ => ⌜rv.length = rc ∧ ∀ v ∈ rv, ∃ x : BitVec 64, v = .i64 x⌝ ∗
            spec.post args rv ∗ R) (some ⌜False⌝)) →
      MProgOk callees ro tailPost (bodyInlined.bind k) rw P Q tailReclaim := by
  induction hok with
  | call hcall hpre hpost hk _ =>
      intro sym args rc bodyInlined k heq hbody
      cases heq
      exact MProgOk.inline_callee (hbody _ _ _ _ hcall hpre) hpost hk
  | bupd hupd _ ih =>
      intro sym args rc bodyInlined k heq hbody
      exact MProgOk.bupd hupd (ih sym args rc bodyInlined k heq hbody)
  | pure_left _ ih =>
      intro sym args rc bodyInlined k heq hbody
      exact MProgOk.pure_left (fun hφ => ih hφ sym args rc bodyInlined k heq hbody)
  | exists_left _ ih =>
      intro sym args rc bodyInlined k heq hbody
      exact MProgOk.exists_left (fun x => ih x sym args rc bodyInlined k heq hbody)
  | materialize_uninit addr len _ ih =>
      intro sym args rc bodyInlined k heq hbody
      exact MProgOk.materialize_uninit addr len (fun bs hbs => ih bs hbs sym args rc bodyInlined k heq hbody)
  | ret _ => intro _ _ _ _ _ heq _; cases heq
  | undef64 _ _ => intro _ _ _ _ _ heq _; cases heq
  | readMem _ _ _ => intro _ _ _ _ _ heq _; cases heq
  | readMemPtsTo _ _ _ _ => intro _ _ _ _ _ heq _; cases heq
  | readMem16 _ _ _ => intro _ _ _ _ _ heq _; cases heq
  | readMem16PtsTo _ _ _ _ => intro _ _ _ _ _ heq _; cases heq
  | readMem32 _ _ _ => intro _ _ _ _ _ heq _; cases heq
  | readMemN _ _ _ => intro _ _ _ _ _ heq _; cases heq
  | writeMem _ _ _ => intro _ _ _ _ _ heq _; cases heq
  | readAtomic _ _ _ _ => intro _ _ _ _ _ heq _; cases heq
  | writeAtomic _ _ _ _ _ => intro _ _ _ _ _ heq _; cases heq
  | atomicRmwOp _ _ _ _ _ => intro _ _ _ _ _ heq _; cases heq
  | casOp _ _ _ _ _ => intro _ _ _ _ _ heq _; cases heq
  | stxrOp _ _ _ _ _ _ _ _ _ => intro _ _ _ _ _ heq _; cases heq
  | callIndirect _ _ _ _ _ => intro _ _ _ _ _ heq _; cases heq
  | tailCall _ _ _ => intro _ _ _ _ _ heq _; cases heq
  | tailCallIndirect _ _ _ => intro _ _ _ _ _ heq _; cases heq
  | callNoRet _ _ _ => intro _ _ _ _ _ heq _; cases heq

/-- Callee inlining / monomorphization refinement rule: if `bodyInlined` implements every `spec`
    registered for `sym` in `callees`, then `bodyInlined.bind k` refines `.call sym args rc k`. -/
theorem sim_inline_callee {α : Type} (callees : CalleeEnv) (ro : List SepRegion)
    (sym : SymId) (args : List Val) (rc : Nat)
    (bodyInlined : MProg (List Val)) (k : List Val → MProg α)
    (hbody : ∀ (spec : IRCallSpec) (rw : List RWRegion) (P R : SepProp),
      callees.hasCall sym spec →
      (rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> (spec.pre args ∗ R)) →
      MProgOk callees ro (fun _ => ⌜False⌝) bodyInlined rw P
        (fun rv _ => ⌜rv.length = rc ∧ ∀ v ∈ rv, ∃ x : BitVec 64, v = .i64 x⌝ ∗
          spec.post args rv ∗ R) (some ⌜False⌝)) :
    MProgRefines callees ro (.call sym args rc k) (bodyInlined.bind k) :=
  fun _ _ _ _ _ hsrc => sim_inline_callee_aux hsrc sym args rc bodyInlined k rfl hbody

/-! ## End-to-End `Carbon.AbiCallOk` Transfer Theorems -/

/-- End-to-end `CodeAtom` → `Carbon.AbiCallOk` transfer via `MProgRefines`: verify a clean
    high-level `srcProg` ONCE via `MProgOk`, prove `MProgRefines` from `srcProg` to
    `evalMonadicFuel fn ...`, and immediately obtain `Carbon.AbiCallOk` for the compiled binary. -/
theorem liftFnAtom_transfer_monadic_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (callees : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (fuelOf : MachineRegs → Nat)
    (srcProg : MachineRegs → (AllocaId → BitVec 64) → MProg (List Val))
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
        (srcProg rb ab)
        (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb)
        (frameIn rb)
        (fun rv _ => abiCallPost abiSpec (readCallArgVals rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0)
        (allocaTailReclaim ab fn.allocas))
    (href : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      MProgRefines callees (roOf rb)
        (srcProg rb ab)
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgVals rb argCount)))
    (harg : argCount ≤ 8 := by decide)
    (hret : retCount ≤ 2 := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec :=
  liftFnAtom_monadic_sound atom m hints fn callees abiSpec argCount retCount
    roOf rwIn frameIn fuelOf
    hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees hpre
    (fun rb ab => href rb ab _ _ _ _ (hsrc rb ab))
    harg hret hcallAddr

/-- End-to-end `CodeAtom` → `Carbon.AbiCallOk` transfer via relational `MProgSim`: allows the
    clean high-level `srcProg` to run on `rwIn rb` with ZERO stack-alloca regions while the
    compiled binary `fn` runs on `allocasToRWRegions ab fn.allocas 0 ++ rwIn rb`, automatically
    reclaiming `fn.allocas` on exit via `AllocaRegionsMatch_reclaim`. -/
theorem liftFnAtom_transfer_monadic_sim_sound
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
        (srcProg rb)
        (evalMonadicFuel fn callees.symAddr ab (fuelOf rb) fn.entry
          (readCallArgVals rb argCount)))
    (harg : argCount ≤ 8 := by decide)
    (hret : retCount ≤ 2 := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack callees.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec := by
  refine liftFnAtom_monadic_sound atom m hints fn callees abiSpec argCount retCount
    roOf rwIn frameIn fuelOf
    hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees hpre ?_ harg hret hcallAddr
  intro rb ab
  have hR0 : AllocaRegionsMatch ab fn.allocas (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb) ∧
      (allocasToRWRegions ab fn.allocas 0 ++ rwIn rb).drop fn.allocas.length = rwIn rb :=
    ⟨AllocaRegionsMatch_allocasToRWRegions ab fn.allocas (rwIn rb), by
      simp [allocasToRWRegions_length]⟩
  have hbin := hsim rb ab _ _ _ _ _ hR0 (hsrc rb ab)
  refine MProgOk.conseq Entails.rfl ?_ (fun _ => Entails.rfl) hbin
  intro rv rwBin'
  have h1 : rwRegionsOwn rwBin' ∗ regionsOwn (roOf rb) ∗
      (∃ₛ rwSrc', ⌜AllocaRegionsMatch ab fn.allocas rwBin' ∧
        rwBin'.drop fn.allocas.length = rwSrc'⌝ ∗ postFrame rb rv rwSrc') ⊢
      ∃ₛ rwSrc', ⌜AllocaRegionsMatch ab fn.allocas rwBin' ∧
        rwBin'.drop fn.allocas.length = rwSrc'⌝ ∗
        (rwRegionsOwn rwBin' ∗ regionsOwn (roOf rb) ∗ postFrame rb rv rwSrc') := by
    rw [sepExists_sepConj_right, sepExists_sepConj_right]
    apply sepExists_elim; intro rwSrc'
    have hp : rwRegionsOwn rwBin' ∗ regionsOwn (roOf rb) ∗
        (⌜AllocaRegionsMatch ab fn.allocas rwBin' ∧ rwBin'.drop fn.allocas.length = rwSrc'⌝ ∗
          postFrame rb rv rwSrc') ⊢
        ⌜AllocaRegionsMatch ab fn.allocas rwBin' ∧ rwBin'.drop fn.allocas.length = rwSrc'⌝ ∗
          (rwRegionsOwn rwBin' ∗ regionsOwn (roOf rb) ∗ postFrame rb rv rwSrc') := by sep_perm
    exact Entails.trans hp
      (sepExists_intro
        (fun rs => ⌜AllocaRegionsMatch ab fn.allocas rwBin' ∧
          rwBin'.drop fn.allocas.length = rs⌝ ∗
          (rwRegionsOwn rwBin' ∗ regionsOwn (roOf rb) ∗ postFrame rb rv rs))
        rwSrc')
  refine Entails.trans h1 (sepExists_elim fun rwSrc' => pure_sepConj_elim_left fun ⟨hm, hd⟩ => ?_)
  have hrec := AllocaRegionsMatch_reclaim hm
  rw [hd] at hrec
  have h2 : rwRegionsOwn rwBin' ∗ regionsOwn (roOf rb) ∗ postFrame rb rv rwSrc' ⊢
      |==> ((allocasUninit ab fn.allocas 0 ∗ rwRegionsOwn rwSrc') ∗
        regionsOwn (roOf rb) ∗ postFrame rb rv rwSrc') :=
    Entails.trans (sepConj_mono hrec Entails.rfl) (bupd_frame_r _ _)
  have h3 : (allocasUninit ab fn.allocas 0 ∗ rwRegionsOwn rwSrc') ∗
      regionsOwn (roOf rb) ∗ postFrame rb rv rwSrc' ⊢
      |==> (abiCallPost abiSpec (readCallArgVals rb argCount) retCount rv ∗
        allocasUninit ab fn.allocas 0) := by
    have hp : (allocasUninit ab fn.allocas 0 ∗ rwRegionsOwn rwSrc') ∗
        regionsOwn (roOf rb) ∗ postFrame rb rv rwSrc' ⊢
        (rwRegionsOwn rwSrc' ∗ regionsOwn (roOf rb) ∗ postFrame rb rv rwSrc') ∗
          allocasUninit ab fn.allocas 0 := by sep_perm
    exact Entails.trans hp
      (Entails.trans (sepConj_mono (hpost rb rv rwSrc') Entails.rfl) (bupd_frame_r _ _))
  exact goal_bupd_trans _ _ _ h2 h3

/-- Pure call-free refinement for `evalMProgPure` supporting an extra leading stack-alloca prefix
    `rwPrefix` on the binary side. -/
@[expose] def MProgPureRefines {α : Type} (ro : List ReadRegion) (rwPrefix : List RWRegion)
    (pSrc pBin : MProg α) : Prop :=
  ∀ (rwIn : List RWRegion) (a : α) (rwOut : List RWRegion),
    evalMProgPure ro pSrc rwIn = some (a, rwOut) →
    ∃ rwAllOut : List RWRegion,
      evalMProgPure ro pBin (rwPrefix ++ rwIn) = some (a, rwAllOut) ∧
      rwAllOut.drop rwPrefix.length = rwOut

/-- End-to-end `CodeAtom` → `Carbon.AbiCallOk` transfer for call-free (`retCount = 1`,
    `stateAbiSpec`) functions with arbitrary escaped stack `fn.allocas` via `MProgPureRefines`. -/
theorem liftFnAtom_transfer_mprogPure_sound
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
        (srcProg rb)
        (evalMonadicFuel fn (symAddrOfSigs pl m.symSigs) ab (fuelOf rb) fn.entry
          (readCallArgVals rb argCount)))
    (harg : argCount ≤ 8 := by decide) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn retFn rwOut) := by
  refine liftFnAtom_mprogPure_sound atom m hints fn argCount preP roOf rwIn retFn rwOut fuelOf
    hctx hdec hall64 hentryBin hlocs hrets honly ?_ harg
  intro rb ab hpre
  obtain ⟨rwAllOut, heval, hdrop⟩ := href rb ab hpre (rwIn rb) [.i64 (retFn rb)] (rwOut rb) (hsrc rb hpre)
  rw [allocasToRWRegions_length] at hdrop
  exact ⟨rwAllOut, heval, hdrop⟩

/-- End-to-end `CodeAtom` → `Carbon.AbiCallOk` transfer for call-free void (`retCount = 0`,
    `stateVoidAbiSpec`) functions with arbitrary escaped stack `fn.allocas` via `MProgPureRefines`. -/
theorem liftFnAtom_transfer_mprogPure_void_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (rwIn : MachineRegs → List RWRegion)
    (rwOut : MachineRegs → List RWRegion)
    (fuelOf : MachineRegs → Nat)
    (srcProg : MachineRegs → MProg (List Val))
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
        (srcProg rb)
        (evalMonadicFuel fn (symAddrOfSigs pl m.symSigs) ab (fuelOf rb) fn.entry
          (readCallArgVals rb argCount)))
    (harg : argCount ≤ 8 := by decide) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf rwIn rwOut) := by
  refine liftFnAtom_mprogPure_void_sound atom m hints fn argCount preP roOf rwIn rwOut fuelOf
    hctx hdec hall64 hentryBin hlocs hrets honly ?_ harg
  intro rb ab hpre
  obtain ⟨rwAllOut, heval, hdrop⟩ := href rb ab hpre (rwIn rb) [] (rwOut rb) (hsrc rb hpre)
  rw [allocasToRWRegions_length] at hdrop
  exact ⟨rwAllOut, heval, hdrop⟩

end VDec.Transfer
