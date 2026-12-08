/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Transfer.Sim
public import ProofLib.VDec.Transfer.AutoEquiv
public import ProofLib.VDec.Extract.MonadicRefines
public import ProofLib.VDec.High.Norm
import ProofLib.Sep.Tactics

/-!
# Cross-Optimization Relational Proof-Sharing Framework (`VDec.Transfer.CrossOpt`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**: Enables sharing a single functional-correctness proof across differently optimized
  AArch64 binaries (e.g., `-O2` vs `-Os`) where compilation changes:
  1. Callee environments and `SymId` numbering (e.g., `-Os` adds `memset`, `copy_from_slice`,
     `from_elem`, or outlined helpers shifting `SymId`s).
  2. Read-only region tables (`roSrc` vs `roBin`).
  3. Loop-state tuple layouts, arities, or exit inductive types (`sim_whileStepM_rel`,
     `sim_whileStepM_rel_fuel`).
  4. Stack-alloca splitting/merging/padding (`AllocaSplitMergeRel`, `AllocaMergeSplitRel`,
     `AllocaSplitMergePadRel`, `AllocaPrefixRel`).
  5. Outlining vs inlining (`MProgSimEnv.call_right_spec` for inline call-free stores/loops vs
     outlined callee calls like `memset`, and `MProgSimEnv.call_left_spec` for outlined source
     calls vs inlined target bodies).
  Provides end-to-end `Carbon.AbiCallOk` lifting (`liftFnAtom_crossOpt_monadic_sound`,
  `liftFnAtom_crossOpt_monadic_sret_sound`, plus `_alloca` variants) and the `vdec_tv_mprog_env`
  automation tactic.
-/

public section

set_option autoImplicit false

namespace VDec.Transfer

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR VDec.Lift VDec.Extract VDec.High

private instance : Trans Entails Entails Entails := ⟨Entails.trans⟩

/-! ## 1. Framed-`bupd` Weakest-Precondition Judgment (`MProgOkF`) -/

/-- Framed-`bupd` core weakest-precondition judgment for `MProg`: identical to `MProgOkCore`
    except that `ret` and standalone `bupd_frame` act exclusively on the residual frame `P` (while
    `call`, `callIndirect`, `tailCall`, `tailCallIndirect`, and `callNoRet` still perform full heap
    updates over `rwRegionsOwn rw ∗ regionsOwn ro ∗ P`).
    This cleanly decouples pure/RW inline sequences from arbitrary magic-wand frames so multi-step
    inline memory loops (e.g. `-O2` byte-store zeroing) deterministically invert against outlined
    callee specs (e.g. `-Os` `memset`), while `MProgOkF.to_mprogOk` bridges directly into
    `VDec.Extract.MProgOk` with zero TCB cost. -/
inductive MProgOkFCore (callees : CalleeEnv) (ro : List SepRegion)
    (tailPost : List Val → SepProp) (tailReclaim : Option SepProp) :
    {α : Type} → MProg α → List RWRegion → SepProp → (α → List RWRegion → SepProp) → Prop where
  | ret {α : Type} {a : α} {rw : List RWRegion} {P : SepProp}
      {Q : α → List RWRegion → SepProp} :
      (P ⊢ |==> Q a rw) →
      MProgOkFCore callees ro tailPost tailReclaim (.ret a) rw P Q
  | undef64 {α : Type} {k : BitVec 64 → MProg α}
      {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp} :
      (∀ v : BitVec 64, MProgOkFCore callees ro tailPost tailReclaim (k v) rw P Q) →
      MProgOkFCore callees ro tailPost tailReclaim (.undef64 k) rw P Q
  | readMem {α : Type} {addr : BitVec 64} {w : MemWidth} {k : List (BitVec 8) → MProg α}
      {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
      {bs : List (BitVec 8)} :
      readStateMem (sepRegionsToMem ro) rw addr w = some bs →
      MProgOkFCore callees ro tailPost tailReclaim (k bs) rw P Q →
      MProgOkFCore callees ro tailPost tailReclaim (.readMem addr w k) rw P Q
  | readMem16 {α : Type} {addr : BitVec 64} {k : List (BitVec 8) → MProg α}
      {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
      {bs : List (BitVec 8)} :
      readStateMem16 (sepRegionsToMem ro) rw addr = some bs →
      MProgOkFCore callees ro tailPost tailReclaim (k bs) rw P Q →
      MProgOkFCore callees ro tailPost tailReclaim (.readMem16 addr k) rw P Q
  | readMem32 {α : Type} {addr : BitVec 64} {k : List (BitVec 8) → MProg α}
      {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
      {bs : List (BitVec 8)} :
      readStateMem32 (sepRegionsToMem ro) rw addr = some bs →
      MProgOkFCore callees ro tailPost tailReclaim (k bs) rw P Q →
      MProgOkFCore callees ro tailPost tailReclaim (.readMem32 addr k) rw P Q
  | readMemN {α : Type} {addr : BitVec 64} {len : Nat} {k : List (BitVec 8) → MProg α}
      {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
      {bs : List (BitVec 8)} :
      readStateMemN (sepRegionsToMem ro) rw addr len = some bs →
      MProgOkFCore callees ro tailPost tailReclaim (k bs) rw P Q →
      MProgOkFCore callees ro tailPost tailReclaim (.readMemN addr len k) rw P Q
  | writeMem {α : Type} {addr : BitVec 64} {patch : List (BitVec 8)} {k : MProg α}
      {rw rw' : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp} :
      writeRWRegions rw addr patch = some rw' →
      MProgOkFCore callees ro tailPost tailReclaim k rw' P Q →
      MProgOkFCore callees ro tailPost tailReclaim (.writeMem addr patch k) rw P Q
  | readAtomic {α : Type} {addr : BitVec 64} {w : MemWidth} {k : List (BitVec 8) → MProg α}
      {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
      {bs : List (BitVec 8)} :
      w.isAligned addr = true →
      readStateMem (sepRegionsToMem ro) rw addr w = some bs →
      MProgOkFCore callees ro tailPost tailReclaim (k bs) rw P Q →
      MProgOkFCore callees ro tailPost tailReclaim (.readAtomic addr w k) rw P Q
  | writeAtomic {α : Type} {addr : BitVec 64} {w : MemWidth} {patch : List (BitVec 8)}
      {k : MProg α} {rw rw' : List RWRegion} {P : SepProp}
      {Q : α → List RWRegion → SepProp} :
      w.isAligned addr = true →
      patch.length = w.bytes →
      writeRWRegions rw addr patch = some rw' →
      MProgOkFCore callees ro tailPost tailReclaim k rw' P Q →
      MProgOkFCore callees ro tailPost tailReclaim (.writeAtomic addr w patch k) rw P Q
  | atomicRmwOp {α : Type} {op : AtomicRmwOp} {w : MemWidth} {addr val : BitVec 64}
      {k : List (BitVec 8) → MProg α} {rw rw' : List RWRegion} {P : SepProp}
      {Q : α → List RWRegion → SepProp} {oldBs : List (BitVec 8)} :
      w.isAligned addr = true →
      readRWRegions rw addr w = .hit oldBs →
      writeRWRegions rw addr (encodeAtomicRmwBytes op w oldBs (.i64 val)) = some rw' →
      MProgOkFCore callees ro tailPost tailReclaim (k oldBs) rw' P Q →
      MProgOkFCore callees ro tailPost tailReclaim (.atomicRmwOp op w addr val k) rw P Q
  | casOp {α : Type} {w : MemWidth} {addr cmp newVal : BitVec 64}
      {k : List (BitVec 8) → MProg α} {rw rw' : List RWRegion} {P : SepProp}
      {Q : α → List RWRegion → SepProp} {oldBs : List (BitVec 8)} :
      w.isAligned addr = true →
      readRWRegions rw addr w = .hit oldBs →
      writeRWRegions rw addr (encodeCasBytes w oldBs (.i64 cmp) (.i64 newVal)) = some rw' →
      MProgOkFCore callees ro tailPost tailReclaim (k oldBs) rw' P Q →
      MProgOkFCore callees ro tailPost tailReclaim (.casOp w addr cmp newVal k) rw P Q
  | stxrOp {α : Type} {w : MemWidth} {addr : BitVec 64} {patch : List (BitVec 8)}
      {k : BitVec 32 → MProg α} {rw rw' : List RWRegion} {P R : SepProp}
      {Q : α → List RWRegion → SepProp} {fuel : Nat} {oldBs : List (BitVec 8)} :
      w.isAligned addr = true →
      patch.length = w.bytes →
      readRWRegions rw addr w = .hit oldBs →
      writeRWRegions rw addr patch = some rw' →
      (P ⊢ exclFuel fuel ∗ R) →
      MProgOkFCore callees ro tailPost tailReclaim (k 0#32) rw' (exclFuel fuel ∗ R) Q →
      (0 < fuel → MProgOkFCore callees ro tailPost tailReclaim (k 1#32) rw (exclFuel (fuel - 1) ∗ R) Q) →
      MProgOkFCore callees ro tailPost tailReclaim (.stxrOp w addr patch k) rw P Q
  | call {α : Type} {sym : SymId} {args : List Val} {rc : Nat} {k : List Val → MProg α}
      {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
      {spec : IRCallSpec} {R : SepProp}
      {rwOf : List Val → List RWRegion} {pOf : List Val → SepProp} :
      callees.hasCall sym spec →
      (rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> (spec.pre args ∗ R)) →
      (∀ rv : List Val, rv.length = rc → (∀ v ∈ rv, ∃ x : BitVec 64, v = .i64 x) →
        spec.post args rv ∗ R ⊢ |==> (rwRegionsOwn (rwOf rv) ∗ regionsOwn ro ∗ pOf rv)) →
      (∀ rv : List Val, rv.length = rc → (∀ v ∈ rv, ∃ x : BitVec 64, v = .i64 x) →
        MProgOkFCore callees ro tailPost tailReclaim (k rv) (rwOf rv) (pOf rv) Q) →
      MProgOkFCore callees ro tailPost tailReclaim (.call sym args rc k) rw P Q
  | callIndirect {α : Type} {target : BitVec 64} {args : List Val} {rc : Nat}
      {k : List Val → MProg α} {rw : List RWRegion} {P : SepProp}
      {Q : α → List RWRegion → SepProp} {spec : IRCallSpec} {R : SepProp}
      {rwOf : List Val → List RWRegion} {pOf : List Val → SepProp} :
      callees.hasCallAddr target spec →
      (rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> (spec.pre args ∗ R)) →
      (∀ rv : List Val, rv.length = rc → (∀ v ∈ rv, ∃ x : BitVec 64, v = .i64 x) →
        spec.post args rv ∗ R ⊢ |==> (rwRegionsOwn (rwOf rv) ∗ regionsOwn ro ∗ pOf rv)) →
      (∀ rv : List Val, rv.length = rc → (∀ v ∈ rv, ∃ x : BitVec 64, v = .i64 x) →
        MProgOkFCore callees ro tailPost tailReclaim (k rv) (rwOf rv) (pOf rv) Q) →
      MProgOkFCore callees ro tailPost tailReclaim (.callIndirect target args rc k) rw P Q
  | tailCall {α : Type} {sym : SymId} {args : List Val} {rw : List RWRegion}
      {P : SepProp} {Q : α → List RWRegion → SepProp}
      {spec : IRCallSpec} {R : SepProp} :
      callees.hasCall sym spec →
      (rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> tailPreWith (spec.pre args) R tailReclaim) →
      (∀ rv : List Val, spec.post args rv ∗ R ⊢ tailPost rv) →
      MProgOkFCore callees ro tailPost tailReclaim (.tailCall sym args) rw P Q
  | tailCallIndirect {α : Type} {target : BitVec 64} {args : List Val} {rw : List RWRegion}
      {P : SepProp} {Q : α → List RWRegion → SepProp}
      {spec : IRCallSpec} {R : SepProp} :
      callees.hasCallAddr target spec →
      (rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> tailPreWith (spec.pre args) R tailReclaim) →
      (∀ rv : List Val, spec.post args rv ∗ R ⊢ tailPost rv) →
      MProgOkFCore callees ro tailPost tailReclaim (.tailCallIndirect target args) rw P Q
  | callNoRet {α : Type} {sym : SymId} {args : List Val} {rw : List RWRegion}
      {P : SepProp} {Q : α → List RWRegion → SepProp}
      {spec : IRCallSpec} {R : SepProp} :
      callees.hasCall sym spec →
      (rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> (spec.pre args ∗ R)) →
      (∀ rv : List Val, spec.post args rv ⊢ ⌜False⌝) →
      MProgOkFCore callees ro tailPost tailReclaim (.callNoRet sym args) rw P Q
  | bupd_frame {α : Type} {p : MProg α} {rw : List RWRegion} {P P' : SepProp}
      {Q : α → List RWRegion → SepProp} :
      (P ⊢ |==> P') →
      MProgOkFCore callees ro tailPost tailReclaim p rw P' Q →
      MProgOkFCore callees ro tailPost tailReclaim p rw P Q
  | pure_left {α : Type} {p : MProg α} {rw : List RWRegion} {φ : Prop} {P : SepProp}
      {Q : α → List RWRegion → SepProp} :
      (φ → MProgOkFCore callees ro tailPost tailReclaim p rw P Q) →
      MProgOkFCore callees ro tailPost tailReclaim p rw (⌜φ⌝ ∗ P) Q
  | exists_left {α β : Type} {p : MProg α} {rw : List RWRegion} {Φ : β → SepProp}
      {Q : α → List RWRegion → SepProp} :
      (∀ x : β, MProgOkFCore callees ro tailPost tailReclaim p rw (Φ x) Q) →
      MProgOkFCore callees ro tailPost tailReclaim p rw (∃ₛ x, Φ x) Q
  | materialize_uninit {α : Type} {p : MProg α} {rw : List RWRegion} {R : SepProp}
      {Q : α → List RWRegion → SepProp} (addr : BitVec 64) (len : Nat) :
      (∀ bs : List (BitVec 8), bs.length = len →
        MProgOkFCore callees ro tailPost tailReclaim p rw (ptsTo addr .full bs ∗ R) Q) →
      MProgOkFCore callees ro tailPost tailReclaim p rw (ptsToUninit addr len ∗ R) Q

/-- Framed-`bupd` weakest-precondition judgment for `MProg`. On return `(a, rw')`, the full heap
    state is `rwRegionsOwn rw' ∗ regionsOwn ro ∗ Q a rw'`. -/
abbrev MProgOkF (callees : CalleeEnv) (ro : List SepRegion)
    (tailPost : List Val → SepProp := fun _ => ⌜False⌝)
    {α : Type} (p : MProg α) (rw : List RWRegion) (P : SepProp)
    (Q : α → List RWRegion → SepProp)
    (tailReclaim : Option SepProp := none) : Prop :=
  MProgOkFCore callees ro tailPost tailReclaim p rw P Q

private theorem bupd_frame_l2 (A B P P' : SepProp) (h : P ⊢ |==> P') :
    A ∗ B ∗ P ⊢ |==> (A ∗ B ∗ P') := by
  have h1 : A ∗ B ∗ P ⊢ (A ∗ B) ∗ |==> P' :=
    Entails.trans (by sep_perm) (sepConj_mono Entails.rfl h)
  exact Entails.trans h1 (Entails.trans (bupd_frame_l _ _) (bupd_mono (by sep_perm)))

/-- Soundness bridge from `MProgOkF` to `VDec.Extract.MProgOk` (zero TCB). -/
theorem MProgOkF.to_mprogOk {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {rw : List RWRegion} {P : SepProp}
    {Q : α → List RWRegion → SepProp}
    (h : MProgOkF callees ro tailPost p rw P Q tailReclaim) :
    MProgOk callees ro tailPost p rw P
      (fun a rw' => rwRegionsOwn rw' ∗ regionsOwn ro ∗ Q a rw') tailReclaim := by
  induction h with
  | ret hpost => exact MProgOk.ret (bupd_frame_l2 _ _ _ _ hpost)
  | undef64 _ ih => exact MProgOk.undef64 ih
  | readMem hr _ ih => exact MProgOk.readMem hr ih
  | readMem16 hr _ ih => exact MProgOk.readMem16 hr ih
  | readMem32 hr _ ih => exact MProgOk.readMem32 hr ih
  | readMemN hr _ ih => exact MProgOk.readMemN hr ih
  | writeMem hw _ ih => exact MProgOk.writeMem hw ih
  | readAtomic hal hr _ ih => exact MProgOk.readAtomic hal hr ih
  | writeAtomic hal hl hw _ ih => exact MProgOk.writeAtomic hal hl hw ih
  | atomicRmwOp hal hr hw _ ih => exact MProgOk.atomicRmwOp hal hr hw ih
  | casOp hal hr hw _ ih => exact MProgOk.casOp hal hr hw ih
  | stxrOp hal hl hr hw hfuel _ _ ihS ihF => exact MProgOk.stxrOp hal hl hr hw hfuel ihS ihF
  | call hc hpre hpost _ ih => exact MProgOk.call hc hpre hpost ih
  | callIndirect hc hpre hpost _ ih => exact MProgOk.callIndirect hc hpre hpost ih
  | tailCall hc hpre hret => exact MProgOk.tailCall hc hpre (fun rv => Entails.trans (hret rv) (bupd_intro _))
  | tailCallIndirect hc hpre hret => exact MProgOk.tailCallIndirect hc hpre (fun rv => Entails.trans (hret rv) (bupd_intro _))
  | callNoRet hc hpre hfalse => exact MProgOk.callNoRet hc hpre hfalse
  | bupd_frame hupd _ ih => exact MProgOk.bupd (bupd_frame_l2 _ _ _ _ hupd) ih
  | pure_left _ ih => exact MProgOk.pure_left ih
  | exists_left _ ih => exact MProgOk.exists_left ih
  | materialize_uninit addr len _ ih => exact MProgOk.materialize_uninit addr len ih

/-- Structural consequence rule for `MProgOkF`. -/
theorem MProgOkF.conseq {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost tailPost' : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {rw : List RWRegion} {P P' : SepProp}
    {Q Q' : α → List RWRegion → SepProp}
    (hpre : P' ⊢ P)
    (hpost : ∀ a rw', Q a rw' ⊢ |==> Q' a rw')
    (htail : ∀ rv, tailPost rv ⊢ tailPost' rv)
    (h : MProgOkF callees ro tailPost p rw P Q tailReclaim) :
    MProgOkF callees ro tailPost' p rw P' Q' tailReclaim := by
  refine .bupd_frame (Entails.trans hpre (bupd_intro _)) ?_
  clear hpre
  induction h with
  | ret hq => exact .ret (goal_bupd_trans _ _ _ hq (hpost _ _))
  | undef64 _ ih => exact .undef64 (fun v => ih v hpost)
  | readMem hr _ ih => exact .readMem hr (ih hpost)
  | readMem16 hr _ ih => exact .readMem16 hr (ih hpost)
  | readMem32 hr _ ih => exact .readMem32 hr (ih hpost)
  | readMemN hr _ ih => exact .readMemN hr (ih hpost)
  | writeMem hw _ ih => exact .writeMem hw (ih hpost)
  | readAtomic hal hr _ ih => exact .readAtomic hal hr (ih hpost)
  | writeAtomic hal hl hw _ ih => exact .writeAtomic hal hl hw (ih hpost)
  | atomicRmwOp hal hr hw _ ih => exact .atomicRmwOp hal hr hw (ih hpost)
  | casOp hal hr hw _ ih => exact .casOp hal hr hw (ih hpost)
  | stxrOp hal hl hr hw hfuel _ _ ihS ihF =>
      exact .stxrOp hal hl hr hw hfuel (ihS hpost) (fun hpos => ihF hpos hpost)
  | call hc hp hq _ ih => exact .call hc hp hq (fun rv hl ha => ih rv hl ha hpost)
  | callIndirect hc hp hq _ ih => exact .callIndirect hc hp hq (fun rv hl ha => ih rv hl ha hpost)
  | tailCall hc hp hret => exact .tailCall hc hp (fun rv => Entails.trans (hret rv) (htail rv))
  | tailCallIndirect hc hp hret =>
      exact .tailCallIndirect hc hp (fun rv => Entails.trans (hret rv) (htail rv))
  | callNoRet hc hp hf => exact .callNoRet hc hp hf
  | bupd_frame hu _ ih => exact .bupd_frame hu (ih hpost)
  | pure_left _ ih => exact .pure_left (fun hφ => ih hφ hpost)
  | exists_left _ ih => exact .exists_left (fun x => ih x hpost)
  | materialize_uninit addr len _ ih =>
      exact .materialize_uninit addr len (fun bs hbs => ih bs hbs hpost)

/-- Sequential composition (`bind`) rule for `MProgOkF`. -/
theorem MProgOkF.bind {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α β : Type} {p : MProg α} {f : α → MProg β}
    {rw : List RWRegion} {P : SepProp}
    {Q1 : α → List RWRegion → SepProp} {Q2 : β → List RWRegion → SepProp}
    (hp : MProgOkF callees ro tailPost p rw P Q1 tailReclaim)
    (hk : ∀ a rw', MProgOkF callees ro tailPost (f a) rw' (Q1 a rw') Q2 tailReclaim) :
    MProgOkF callees ro tailPost (p.bind f) rw P Q2 tailReclaim := by
  induction hp with
  | ret hpost => exact .bupd_frame hpost (hk _ _)
  | undef64 _ ih => exact .undef64 (fun v => ih v hk)
  | readMem hr _ ih => exact .readMem hr (ih hk)
  | readMem16 hr _ ih => exact .readMem16 hr (ih hk)
  | readMem32 hr _ ih => exact .readMem32 hr (ih hk)
  | readMemN hr _ ih => exact .readMemN hr (ih hk)
  | writeMem hw _ ih => exact .writeMem hw (ih hk)
  | readAtomic hal hr _ ih => exact .readAtomic hal hr (ih hk)
  | writeAtomic hal hl hw _ ih => exact .writeAtomic hal hl hw (ih hk)
  | atomicRmwOp hal hr hw _ ih => exact .atomicRmwOp hal hr hw (ih hk)
  | casOp hal hr hw _ ih => exact .casOp hal hr hw (ih hk)
  | stxrOp hal hl hr hw hfuel _ _ ihS ihF =>
      exact .stxrOp hal hl hr hw hfuel (ihS hk) (fun hpos => ihF hpos hk)
  | call hc hpre hpost _ ih => exact .call hc hpre hpost (fun rv hl ha => ih rv hl ha hk)
  | callIndirect hc hpre hpost _ ih => exact .callIndirect hc hpre hpost (fun rv hl ha => ih rv hl ha hk)
  | tailCall hc hpre hret => exact .tailCall hc hpre hret
  | tailCallIndirect hc hpre hret => exact .tailCallIndirect hc hpre hret
  | callNoRet hc hpre hfalse => exact .callNoRet hc hpre hfalse
  | bupd_frame hupd _ ih => exact .bupd_frame hupd (ih hk)
  | pure_left _ ih => exact .pure_left (fun hφ => ih hφ hk)
  | exists_left _ ih => exact .exists_left (fun x => ih x hk)
  | materialize_uninit addr len _ ih =>
      exact .materialize_uninit addr len (fun bs hbs => ih bs hbs hk)

/-- Weakest residual frame under which continuation `k` satisfies `MProgOkF`. -/
@[expose] def wpFrameF (callees : CalleeEnv) (ro : List SepRegion)
    (tailPost : List Val → SepProp) {β : Type}
    (k : MProg β) (rw : List RWRegion) (Q : β → List RWRegion → SepProp)
    (tailReclaim : Option SepProp := none) : SepProp :=
  ∃ₛ (P' : SepProp), ⌜MProgOkF callees ro tailPost k rw P' Q tailReclaim⌝ ∗ P'

theorem MProgOkF.of_wpFrameF {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {β : Type}
    {k : MProg β} {rw : List RWRegion} {Q : β → List RWRegion → SepProp} :
    MProgOkF callees ro tailPost k rw (wpFrameF callees ro tailPost k rw Q tailReclaim) Q tailReclaim :=
  .exists_left fun _ => .pure_left fun hok => hok

private theorem wpFrameF_ret {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α β : Type}
    {a0 : α} {f : α → MProg β} {rw : List RWRegion} {P : SepProp}
    {Q : β → List RWRegion → SepProp}
    (hokf : MProgOkF callees ro tailPost (f a0) rw P Q tailReclaim) :
    MProgOkF callees ro tailPost (.ret a0) rw P
      (fun a rw' => wpFrameF callees ro tailPost (f a) rw' Q tailReclaim) tailReclaim := by
  refine .ret (Entails.trans ?_ (bupd_intro _))
  exact Entails.trans (pure_sepConj_intro_left hokf Entails.rfl)
    (sepExists_intro (fun P' => ⌜MProgOkF callees ro tailPost (f a0) rw P' Q tailReclaim⌝ ∗ P') P)

private theorem mprogOkF_bind_inv_aux {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {β : Type}
    {m : MProg β} {rw : List RWRegion} {P : SepProp} {Q : β → List RWRegion → SepProp}
    (hok : MProgOkF callees ro tailPost m rw P Q tailReclaim) :
    ∀ {α : Type} (p : MProg α) (f : α → MProg β),
      m = p.bind f →
      MProgOkF callees ro tailPost p rw P
        (fun a rw' => wpFrameF callees ro tailPost (f a) rw' Q tailReclaim) tailReclaim := by
  induction hok with
  | ret hpost =>
      intro α p f heq
      cases p with
      | ret a0 => rw [MProg.ret_bind] at heq; exact wpFrameF_ret (heq ▸ .ret hpost)
      | _ => cases heq
  | undef64 hk ih =>
      intro α p f heq
      cases p with
      | ret a0 => rw [MProg.ret_bind] at heq; exact wpFrameF_ret (heq ▸ .undef64 hk)
      | undef64 k' =>
          simp only [MProg.undef64_bind] at heq; cases heq
          exact .undef64 (fun v => ih v (k' v) f rfl)
      | _ => cases heq
  | readMem hread hk ih =>
      intro α p f heq
      cases p with
      | ret a0 => rw [MProg.ret_bind] at heq; exact wpFrameF_ret (heq ▸ .readMem hread hk)
      | readMem addr' w' k' =>
          simp only [MProg.readMem_bind] at heq; cases heq
          exact .readMem hread (ih (k' _) f rfl)
      | _ => cases heq
  | readMem16 hread hk ih =>
      intro α p f heq
      cases p with
      | ret a0 => rw [MProg.ret_bind] at heq; exact wpFrameF_ret (heq ▸ .readMem16 hread hk)
      | readMem16 addr' k' =>
          simp only [MProg.readMem16_bind] at heq; cases heq
          exact .readMem16 hread (ih (k' _) f rfl)
      | _ => cases heq
  | readMem32 hread hk ih =>
      intro α p f heq
      cases p with
      | ret a0 => rw [MProg.ret_bind] at heq; exact wpFrameF_ret (heq ▸ .readMem32 hread hk)
      | readMem32 addr' k' =>
          simp only [MProg.readMem32_bind] at heq; cases heq
          exact .readMem32 hread (ih (k' _) f rfl)
      | _ => cases heq
  | readMemN hread hk ih =>
      intro α p f heq
      cases p with
      | ret a0 => rw [MProg.ret_bind] at heq; exact wpFrameF_ret (heq ▸ .readMemN hread hk)
      | readMemN addr' len' k' =>
          simp only [MProg.readMemN_bind] at heq; cases heq
          exact .readMemN hread (ih (k' _) f rfl)
      | _ => cases heq
  | writeMem hwrite hk ih =>
      intro α p f heq
      cases p with
      | ret a0 => rw [MProg.ret_bind] at heq; exact wpFrameF_ret (heq ▸ .writeMem hwrite hk)
      | writeMem addr' patch' k' =>
          simp only [MProg.writeMem_bind] at heq; cases heq
          exact .writeMem hwrite (ih k' f rfl)
      | _ => cases heq
  | readAtomic hal hread hk ih =>
      intro α p f heq
      cases p with
      | ret a0 => rw [MProg.ret_bind] at heq; exact wpFrameF_ret (heq ▸ .readAtomic hal hread hk)
      | readAtomic addr' w' k' =>
          simp only [MProg.readAtomic_bind] at heq; cases heq
          exact .readAtomic hal hread (ih (k' _) f rfl)
      | _ => cases heq
  | writeAtomic hal hlen hwrite hk ih =>
      intro α p f heq
      cases p with
      | ret a0 =>
          rw [MProg.ret_bind] at heq
          exact wpFrameF_ret (heq ▸ .writeAtomic hal hlen hwrite hk)
      | writeAtomic addr' w' patch' k' =>
          simp only [MProg.writeAtomic_bind] at heq; cases heq
          exact .writeAtomic hal hlen hwrite (ih k' f rfl)
      | _ => cases heq
  | atomicRmwOp hal hread hwrite hk ih =>
      intro α p f heq
      cases p with
      | ret a0 =>
          rw [MProg.ret_bind] at heq
          exact wpFrameF_ret (heq ▸ .atomicRmwOp hal hread hwrite hk)
      | atomicRmwOp op' w' addr' val' k' =>
          simp only [MProg.atomicRmwOp_bind] at heq; cases heq
          exact .atomicRmwOp hal hread hwrite (ih (k' _) f rfl)
      | _ => cases heq
  | casOp hal hread hwrite hk ih =>
      intro α p f heq
      cases p with
      | ret a0 =>
          rw [MProg.ret_bind] at heq
          exact wpFrameF_ret (heq ▸ .casOp hal hread hwrite hk)
      | casOp w' addr' cmp' newVal' k' =>
          simp only [MProg.casOp_bind] at heq; cases heq
          exact .casOp hal hread hwrite (ih (k' _) f rfl)
      | _ => cases heq
  | stxrOp hal hlen hread hwrite hfuel hkS hkF ihS ihF =>
      intro α p f heq
      cases p with
      | ret a0 =>
          rw [MProg.ret_bind] at heq
          exact wpFrameF_ret (heq ▸ .stxrOp hal hlen hread hwrite hfuel hkS hkF)
      | stxrOp w' addr' patch' k' =>
          simp only [MProg.stxrOp_bind] at heq; cases heq
          exact .stxrOp hal hlen hread hwrite hfuel (ihS (k' 0#32) f rfl)
            (fun hpos => ihF hpos (k' 1#32) f rfl)
      | _ => cases heq
  | call hcall hpre hpost hk ih =>
      intro α p f heq
      cases p with
      | ret a0 => rw [MProg.ret_bind] at heq; exact wpFrameF_ret (heq ▸ .call hcall hpre hpost hk)
      | call sym' args' rc' k' =>
          simp only [MProg.call_bind] at heq; cases heq
          exact .call hcall hpre hpost (fun rv hlen hi64 => ih rv hlen hi64 (k' rv) f rfl)
      | _ => cases heq
  | callIndirect hcall hpre hpost hk ih =>
      intro α p f heq
      cases p with
      | ret a0 =>
          rw [MProg.ret_bind] at heq
          exact wpFrameF_ret (heq ▸ .callIndirect hcall hpre hpost hk)
      | callIndirect target' args' rc' k' =>
          simp only [MProg.callIndirect_bind] at heq; cases heq
          exact .callIndirect hcall hpre hpost
            (fun rv hlen hi64 => ih rv hlen hi64 (k' rv) f rfl)
      | _ => cases heq
  | tailCall hcall hpre hret =>
      intro α p f heq
      cases p with
      | ret a0 => rw [MProg.ret_bind] at heq; exact wpFrameF_ret (heq ▸ .tailCall hcall hpre hret)
      | tailCall sym' args' =>
          simp only [MProg.tailCall_bind] at heq; cases heq
          exact .tailCall hcall hpre hret
      | _ => cases heq
  | tailCallIndirect hcall hpre hret =>
      intro α p f heq
      cases p with
      | ret a0 =>
          rw [MProg.ret_bind] at heq
          exact wpFrameF_ret (heq ▸ .tailCallIndirect hcall hpre hret)
      | tailCallIndirect target' args' =>
          simp only [MProg.tailCallIndirect_bind] at heq; cases heq
          exact .tailCallIndirect hcall hpre hret
      | _ => cases heq
  | callNoRet hcall hpre hfalse =>
      intro α p f heq
      cases p with
      | ret a0 => rw [MProg.ret_bind] at heq; exact wpFrameF_ret (heq ▸ .callNoRet hcall hpre hfalse)
      | callNoRet sym' args' =>
          simp only [MProg.callNoRet_bind] at heq; cases heq
          exact .callNoRet hcall hpre hfalse
      | _ => cases heq
  | bupd_frame hupd _ ih => intro α p f heq; exact .bupd_frame hupd (ih p f heq)
  | pure_left _ ih => intro α p f heq; exact .pure_left (fun hφ => ih hφ p f heq)
  | exists_left _ ih => intro α p f heq; exact .exists_left (fun x => ih x p f heq)
  | materialize_uninit addr len _ ih =>
      intro α p f heq; exact .materialize_uninit addr len (fun bs hbs => ih bs hbs p f heq)

/-- Exact inversion of `MProgOkF` on `p.bind f` via `wpFrameF`. -/
theorem MProgOkF.bind_inv {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α β : Type}
    {p : MProg α} {f : α → MProg β}
    {rw : List RWRegion} {P : SepProp} {Q : β → List RWRegion → SepProp}
    (hok : MProgOkF callees ro tailPost (p.bind f) rw P Q tailReclaim) :
    MProgOkF callees ro tailPost p rw P
      (fun a rw' => wpFrameF callees ro tailPost (f a) rw' Q tailReclaim) tailReclaim :=
  mprogOkF_bind_inv_aux hok p f rfl

/-- Lift any pure/RW `evalMProgPure` evaluation directly into `MProgOkF`. -/
theorem MProgOkF.of_evalMProgPure {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {α : Type} {p : MProg α} {rw rw' : List RWRegion} {a : α} {P : SepProp}
    {Q : α → List RWRegion → SepProp}
    (heval : evalMProgPure (sepRegionsToMem ro) p rw = some (a, rw'))
    (hpost : P ⊢ |==> Q a rw') :
    MProgOkF callees ro tailPost p rw P Q tailReclaim := by
  induction p generalizing rw with
  | ret a0 =>
      simp only [evalMProgPure, Option.some.injEq, Prod.mk.injEq] at heval
      rcases heval with ⟨rfl, rfl⟩
      exact .ret hpost
  | fail => simp [evalMProgPure] at heval
  | undef64 _ => simp [evalMProgPure] at heval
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
      split at heval
      · rename_i hal
        cases hr : readStateMem (sepRegionsToMem ro) rw addr w with
        | none => simp [hr] at heval
        | some bs =>
            simp only [hr] at heval
            exact .readAtomic hal hr (ih bs heval)
      · simp at heval
  | writeAtomic addr w patch k ih =>
      simp only [evalMProgPure] at heval
      split at heval
      · rename_i hcond
        have ⟨hal, hlen⟩ : w.isAligned addr = true ∧ patch.length = w.bytes := by
          simpa [Bool.and_eq_true, beq_iff_eq] using hcond
        cases hw : writeRWRegions rw addr patch with
        | none => simp [hw] at heval
        | some rw1 =>
            simp only [hw] at heval
            exact .writeAtomic hal hlen hw (ih heval)
      · simp at heval
  | atomicRmwOp op w addr val k ih =>
      simp only [evalMProgPure] at heval
      split at heval
      · rename_i hal
        cases hr : readRWRegions rw addr w with
        | miss | uninit => simp [hr] at heval
        | hit oldBs =>
            simp only [hr] at heval
            cases hw : writeRWRegions rw addr (encodeAtomicRmwBytes op w oldBs (.i64 val)) with
            | none => simp [hw] at heval
            | some rw1 =>
                simp only [hw] at heval
                exact .atomicRmwOp hal hr hw (ih oldBs heval)
      · simp at heval
  | casOp w addr cmp newVal k ih =>
      simp only [evalMProgPure] at heval
      split at heval
      · rename_i hal
        cases hr : readRWRegions rw addr w with
        | miss | uninit => simp [hr] at heval
        | hit oldBs =>
            simp only [hr] at heval
            cases hw : writeRWRegions rw addr (encodeCasBytes w oldBs (.i64 cmp) (.i64 newVal)) with
            | none => simp [hw] at heval
            | some rw1 =>
                simp only [hw] at heval
                exact .casOp hal hr hw (ih oldBs heval)
      · simp at heval
  | stxrOp _ _ _ _ => simp [evalMProgPure] at heval
  | call _ _ _ _ => simp [evalMProgPure] at heval
  | callIndirect _ _ _ _ => simp [evalMProgPure] at heval
  | tailCall _ _ => simp [evalMProgPure] at heval
  | tailCallIndirect _ _ => simp [evalMProgPure] at heval
  | callNoRet _ _ => simp [evalMProgPure] at heval

/-- Soundness of `MProgTypedRefines` into `MProgOkF`. -/
private theorem mprogOkF_fail_elim {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α β : Type} {q : MProg β}
    {rw : List RWRegion} {P : SepProp} {Q1 : α → List RWRegion → SepProp}
    {Q2 : β → List RWRegion → SepProp}
    (hok : MProgOkF callees ro tailPost (.fail : MProg α) rw P Q1 tailReclaim) :
    MProgOkF callees ro tailPost q rw P Q2 tailReclaim := by
  generalize hp : (.fail : MProg α) = p at hok
  induction hok with
  | bupd_frame h _ ih => exact .bupd_frame h (ih hp)
  | pure_left _ ih => exact .pure_left fun hφ => ih hφ hp
  | exists_left _ ih => exact .exists_left fun x => ih x hp
  | materialize_uninit addr len _ ih => exact .materialize_uninit addr len fun bs hbs => ih bs hbs hp
  | _ => cases hp

theorem MProgOkF.of_typedRefines {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α : Type} {p q : MProg α}
    {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
    (href : MProgTypedRefines p q)
    (hok : MProgOkF callees ro tailPost p rw P Q tailReclaim) :
    MProgOkF callees ro tailPost q rw P Q tailReclaim := by
  induction href generalizing rw P Q with
  | refl _ => exact hok
  | fail_left _ => exact mprogOkF_fail_elim hok
  | trans _ _ ih1 ih2 => exact ih2 (ih1 hok)
  | undef64 _ ih =>
      generalize hp : MProg.undef64 _ = p0 at hok
      induction hok with
      | undef64 hk _ => cases hp; exact .undef64 fun v => ih v (hk v)
      | bupd_frame h _ ihb => exact .bupd_frame h (ihb hp)
      | pure_left _ ihp => exact .pure_left fun hφ => ihp hφ hp
      | exists_left _ ihe => exact .exists_left fun x => ihe x hp
      | materialize_uninit addr len _ ihm =>
          exact .materialize_uninit addr len fun bs hbs => ihm bs hbs hp
      | _ => cases hp
  | readMem _ ih =>
      generalize hp : MProg.readMem _ _ _ = p0 at hok
      induction hok with
      | readMem hr hk _ => cases hp; exact .readMem hr (ih _ hk)
      | bupd_frame h _ ihb => exact .bupd_frame h (ihb hp)
      | pure_left _ ihp => exact .pure_left fun hφ => ihp hφ hp
      | exists_left _ ihe => exact .exists_left fun x => ihe x hp
      | materialize_uninit addr len _ ihm =>
          exact .materialize_uninit addr len fun bs hbs => ihm bs hbs hp
      | _ => cases hp
  | readMem16 _ ih =>
      generalize hp : MProg.readMem16 _ _ = p0 at hok
      induction hok with
      | readMem16 hr hk _ => cases hp; exact .readMem16 hr (ih _ hk)
      | bupd_frame h _ ihb => exact .bupd_frame h (ihb hp)
      | pure_left _ ihp => exact .pure_left fun hφ => ihp hφ hp
      | exists_left _ ihe => exact .exists_left fun x => ihe x hp
      | materialize_uninit addr len _ ihm =>
          exact .materialize_uninit addr len fun bs hbs => ihm bs hbs hp
      | _ => cases hp
  | readMem32 _ ih =>
      generalize hp : MProg.readMem32 _ _ = p0 at hok
      induction hok with
      | readMem32 hr hk _ => cases hp; exact .readMem32 hr (ih _ hk)
      | bupd_frame h _ ihb => exact .bupd_frame h (ihb hp)
      | pure_left _ ihp => exact .pure_left fun hφ => ihp hφ hp
      | exists_left _ ihe => exact .exists_left fun x => ihe x hp
      | materialize_uninit addr len _ ihm =>
          exact .materialize_uninit addr len fun bs hbs => ihm bs hbs hp
      | _ => cases hp
  | readMemN _ ih =>
      generalize hp : MProg.readMemN _ _ _ = p0 at hok
      induction hok with
      | readMemN hr hk _ => cases hp; exact .readMemN hr (ih _ hk)
      | bupd_frame h _ ihb => exact .bupd_frame h (ihb hp)
      | pure_left _ ihp => exact .pure_left fun hφ => ihp hφ hp
      | exists_left _ ihe => exact .exists_left fun x => ihe x hp
      | materialize_uninit addr len _ ihm =>
          exact .materialize_uninit addr len fun bs hbs => ihm bs hbs hp
      | _ => cases hp
  | writeMem _ ih =>
      generalize hp : MProg.writeMem _ _ _ = p0 at hok
      induction hok with
      | writeMem hw hk _ => cases hp; exact .writeMem hw (ih hk)
      | bupd_frame h _ ihb => exact .bupd_frame h (ihb hp)
      | pure_left _ ihp => exact .pure_left fun hφ => ihp hφ hp
      | exists_left _ ihe => exact .exists_left fun x => ihe x hp
      | materialize_uninit addr len _ ihm =>
          exact .materialize_uninit addr len fun bs hbs => ihm bs hbs hp
      | _ => cases hp
  | readAtomic _ ih =>
      generalize hp : MProg.readAtomic _ _ _ = p0 at hok
      induction hok with
      | readAtomic ha hr hk _ => cases hp; exact .readAtomic ha hr (ih _ hk)
      | bupd_frame h _ ihb => exact .bupd_frame h (ihb hp)
      | pure_left _ ihp => exact .pure_left fun hφ => ihp hφ hp
      | exists_left _ ihe => exact .exists_left fun x => ihe x hp
      | materialize_uninit addr len _ ihm =>
          exact .materialize_uninit addr len fun bs hbs => ihm bs hbs hp
      | _ => cases hp
  | writeAtomic _ ih =>
      generalize hp : MProg.writeAtomic _ _ _ _ = p0 at hok
      induction hok with
      | writeAtomic ha hl hw hk _ => cases hp; exact .writeAtomic ha hl hw (ih hk)
      | bupd_frame h _ ihb => exact .bupd_frame h (ihb hp)
      | pure_left _ ihp => exact .pure_left fun hφ => ihp hφ hp
      | exists_left _ ihe => exact .exists_left fun x => ihe x hp
      | materialize_uninit addr len _ ihm =>
          exact .materialize_uninit addr len fun bs hbs => ihm bs hbs hp
      | _ => cases hp
  | atomicRmwOp _ ih =>
      generalize hp : MProg.atomicRmwOp _ _ _ _ _ = p0 at hok
      induction hok with
      | atomicRmwOp ha hr hw hk _ => cases hp; exact .atomicRmwOp ha hr hw (ih _ hk)
      | bupd_frame h _ ihb => exact .bupd_frame h (ihb hp)
      | pure_left _ ihp => exact .pure_left fun hφ => ihp hφ hp
      | exists_left _ ihe => exact .exists_left fun x => ihe x hp
      | materialize_uninit addr len _ ihm =>
          exact .materialize_uninit addr len fun bs hbs => ihm bs hbs hp
      | _ => cases hp
  | casOp _ ih =>
      generalize hp : MProg.casOp _ _ _ _ _ = p0 at hok
      induction hok with
      | casOp ha hr hw hk _ => cases hp; exact .casOp ha hr hw (ih _ hk)
      | bupd_frame h _ ihb => exact .bupd_frame h (ihb hp)
      | pure_left _ ihp => exact .pure_left fun hφ => ihp hφ hp
      | exists_left _ ihe => exact .exists_left fun x => ihe x hp
      | materialize_uninit addr len _ ihm =>
          exact .materialize_uninit addr len fun bs hbs => ihm bs hbs hp
      | _ => cases hp
  | stxrOp _ ih =>
      generalize hp : MProg.stxrOp _ _ _ _ = p0 at hok
      induction hok with
      | stxrOp ha hl hr hw hfuel h0 h1 _ _ =>
          cases hp
          exact .stxrOp ha hl hr hw hfuel (ih 0#32 h0) (fun hpos => ih 1#32 (h1 hpos))
      | bupd_frame h _ ihb => exact .bupd_frame h (ihb hp)
      | pure_left _ ihp => exact .pure_left fun hφ => ihp hφ hp
      | exists_left _ ihe => exact .exists_left fun x => ihe x hp
      | materialize_uninit addr len _ ihm =>
          exact .materialize_uninit addr len fun bs hbs => ihm bs hbs hp
      | _ => cases hp
  | call _ ih =>
      generalize hp : MProg.call _ _ _ _ = p0 at hok
      induction hok with
      | call hc hpre hpost hk _ =>
          cases hp
          exact .call hc hpre hpost (fun rv hlen hall => ih rv ⟨hlen, hall⟩ (hk rv hlen hall))
      | bupd_frame h _ ihb => exact .bupd_frame h (ihb hp)
      | pure_left _ ihp => exact .pure_left fun hφ => ihp hφ hp
      | exists_left _ ihe => exact .exists_left fun x => ihe x hp
      | materialize_uninit addr len _ ihm =>
          exact .materialize_uninit addr len fun bs hbs => ihm bs hbs hp
      | _ => cases hp
  | callIndirect _ ih =>
      generalize hp : MProg.callIndirect _ _ _ _ = p0 at hok
      induction hok with
      | callIndirect hc hpre hpost hk _ =>
          cases hp
          exact .callIndirect hc hpre hpost
            (fun rv hlen hall => ih rv ⟨hlen, hall⟩ (hk rv hlen hall))
      | bupd_frame h _ ihb => exact .bupd_frame h (ihb hp)
      | pure_left _ ihp => exact .pure_left fun hφ => ihp hφ hp
      | exists_left _ ihe => exact .exists_left fun x => ihe x hp
      | materialize_uninit addr len _ ihm =>
          exact .materialize_uninit addr len fun bs hbs => ihm bs hbs hp
      | _ => cases hp

/-- Deterministic inversion of a call-free `evalMProgPure` prefix `pInline` inside `MProgOkF`:
    commutes any frame-only `bupd_frame` / `pure_left` / `exists_left` steps past `pInline` and
    hands the resulting continuation `k a` at `rwSrc'` to `hcont`. -/
private theorem mprogOkF_evalMProgPure_inv_aux
    {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {tpSrc tpBin : List Val → SepProp} {trSrc trBin : Option SepProp}
    {β γ : Type} {m : MProg β} {rwSrc : List RWRegion} {P : SepProp}
    {QSrc : β → List RWRegion → SepProp}
    (hok : MProgOkF cSrc roSrc tpSrc m rwSrc P QSrc trSrc) :
    ∀ {α : Type} (pInline : MProg α) (k : α → MProg β) (a : α) (rwSrc' : List RWRegion)
      (pBin : MProg γ) (rwBin : List RWRegion) (QBin : γ → List RWRegion → SepProp),
      m = pInline.bind k →
      evalMProgPure (sepRegionsToMem roSrc) pInline rwSrc = some (a, rwSrc') →
      (∀ P0 : SepProp,
        MProgOkF cSrc roSrc tpSrc (k a) rwSrc' P0 QSrc trSrc →
        MProgOkF cBin roBin tpBin pBin rwBin P0 QBin trBin) →
      MProgOkF cBin roBin tpBin pBin rwBin P QBin trBin := by
  induction hok with
  | bupd_frame hupd _ ih =>
      intro α pInline k a rwSrc' pBin rwBin QBin heq heval hcont
      exact .bupd_frame hupd (ih pInline k a rwSrc' pBin rwBin QBin heq heval hcont)
  | pure_left _ ih =>
      intro α pInline k a rwSrc' pBin rwBin QBin heq heval hcont
      exact .pure_left (fun hφ => ih hφ pInline k a rwSrc' pBin rwBin QBin heq heval hcont)
  | exists_left _ ih =>
      intro α pInline k a rwSrc' pBin rwBin QBin heq heval hcont
      exact .exists_left (fun x => ih x pInline k a rwSrc' pBin rwBin QBin heq heval hcont)
  | materialize_uninit addr len _ ih =>
      intro α pInline k a rwSrc' pBin rwBin QBin heq heval hcont
      exact .materialize_uninit addr len
        (fun bs hbs => ih bs hbs pInline k a rwSrc' pBin rwBin QBin heq heval hcont)
  | ret hpost =>
      intro α pInline k a rwSrc' pBin rwBin QBin heq heval hcont
      cases pInline with
      | ret a0 =>
          simp only [evalMProgPure, Option.some.injEq, Prod.mk.injEq] at heval
          rcases heval with ⟨rfl, rfl⟩
          rw [MProg.ret_bind] at heq
          exact hcont _ (heq ▸ .ret hpost)
      | fail => simp [evalMProgPure] at heval
      | _ => cases heq
  | readMem hr hk ih =>
      intro α pInline k a rwSrc' pBin rwBin QBin heq heval hcont
      cases pInline with
      | ret a0 =>
          simp only [evalMProgPure, Option.some.injEq, Prod.mk.injEq] at heval
          rcases heval with ⟨rfl, rfl⟩
          rw [MProg.ret_bind] at heq
          exact hcont _ (heq ▸ .readMem hr hk)
      | readMem addr' w' k1 =>
          simp only [MProg.readMem_bind] at heq; cases heq
          simp only [evalMProgPure, hr] at heval
          exact ih (k1 _) k a rwSrc' pBin rwBin QBin rfl heval hcont
      | fail => simp [evalMProgPure] at heval
      | _ => cases heq
  | readMem16 hr hk ih =>
      intro α pInline k a rwSrc' pBin rwBin QBin heq heval hcont
      cases pInline with
      | ret a0 =>
          simp only [evalMProgPure, Option.some.injEq, Prod.mk.injEq] at heval
          rcases heval with ⟨rfl, rfl⟩
          rw [MProg.ret_bind] at heq
          exact hcont _ (heq ▸ .readMem16 hr hk)
      | readMem16 addr' k1 =>
          simp only [MProg.readMem16_bind] at heq; cases heq
          simp only [evalMProgPure, hr] at heval
          exact ih (k1 _) k a rwSrc' pBin rwBin QBin rfl heval hcont
      | fail => simp [evalMProgPure] at heval
      | _ => cases heq
  | readMem32 hr hk ih =>
      intro α pInline k a rwSrc' pBin rwBin QBin heq heval hcont
      cases pInline with
      | ret a0 =>
          simp only [evalMProgPure, Option.some.injEq, Prod.mk.injEq] at heval
          rcases heval with ⟨rfl, rfl⟩
          rw [MProg.ret_bind] at heq
          exact hcont _ (heq ▸ .readMem32 hr hk)
      | readMem32 addr' k1 =>
          simp only [MProg.readMem32_bind] at heq; cases heq
          simp only [evalMProgPure, hr] at heval
          exact ih (k1 _) k a rwSrc' pBin rwBin QBin rfl heval hcont
      | fail => simp [evalMProgPure] at heval
      | _ => cases heq
  | readMemN hr hk ih =>
      intro α pInline k a rwSrc' pBin rwBin QBin heq heval hcont
      cases pInline with
      | ret a0 =>
          simp only [evalMProgPure, Option.some.injEq, Prod.mk.injEq] at heval
          rcases heval with ⟨rfl, rfl⟩
          rw [MProg.ret_bind] at heq
          exact hcont _ (heq ▸ .readMemN hr hk)
      | readMemN addr' len' k1 =>
          simp only [MProg.readMemN_bind] at heq; cases heq
          simp only [evalMProgPure, hr] at heval
          exact ih (k1 _) k a rwSrc' pBin rwBin QBin rfl heval hcont
      | fail => simp [evalMProgPure] at heval
      | _ => cases heq
  | writeMem hw hk ih =>
      intro α pInline k a rwSrc' pBin rwBin QBin heq heval hcont
      cases pInline with
      | ret a0 =>
          simp only [evalMProgPure, Option.some.injEq, Prod.mk.injEq] at heval
          rcases heval with ⟨rfl, rfl⟩
          rw [MProg.ret_bind] at heq
          exact hcont _ (heq ▸ .writeMem hw hk)
      | writeMem addr' patch' k1 =>
          simp only [MProg.writeMem_bind] at heq; cases heq
          simp only [evalMProgPure, hw] at heval
          exact ih k1 k a rwSrc' pBin rwBin QBin rfl heval hcont
      | fail => simp [evalMProgPure] at heval
      | _ => cases heq
  | readAtomic hal hr hk ih =>
      intro α pInline k a rwSrc' pBin rwBin QBin heq heval hcont
      cases pInline with
      | ret a0 =>
          simp only [evalMProgPure, Option.some.injEq, Prod.mk.injEq] at heval
          rcases heval with ⟨rfl, rfl⟩
          rw [MProg.ret_bind] at heq
          exact hcont _ (heq ▸ .readAtomic hal hr hk)
      | readAtomic addr' w' k1 =>
          simp only [MProg.readAtomic_bind] at heq; cases heq
          simp only [evalMProgPure, hal, ↓reduceIte, hr] at heval
          exact ih (k1 _) k a rwSrc' pBin rwBin QBin rfl heval hcont
      | fail => simp [evalMProgPure] at heval
      | _ => cases heq
  | writeAtomic hal hl hw hk ih =>
      intro α pInline k a rwSrc' pBin rwBin QBin heq heval hcont
      cases pInline with
      | ret a0 =>
          simp only [evalMProgPure, Option.some.injEq, Prod.mk.injEq] at heval
          rcases heval with ⟨rfl, rfl⟩
          rw [MProg.ret_bind] at heq
          exact hcont _ (heq ▸ .writeAtomic hal hl hw hk)
      | writeAtomic addr' w' patch' k1 =>
          simp only [MProg.writeAtomic_bind] at heq; cases heq
          simp only [evalMProgPure, hal, hl, beq_self_eq_true, Bool.and_self, ↓reduceIte, hw] at heval
          exact ih k1 k a rwSrc' pBin rwBin QBin rfl heval hcont
      | fail => simp [evalMProgPure] at heval
      | _ => cases heq
  | atomicRmwOp hal hr hw hk ih =>
      intro α pInline k a rwSrc' pBin rwBin QBin heq heval hcont
      cases pInline with
      | ret a0 =>
          simp only [evalMProgPure, Option.some.injEq, Prod.mk.injEq] at heval
          rcases heval with ⟨rfl, rfl⟩
          rw [MProg.ret_bind] at heq
          exact hcont _ (heq ▸ .atomicRmwOp hal hr hw hk)
      | atomicRmwOp op' w' addr' val' k1 =>
          simp only [MProg.atomicRmwOp_bind] at heq; cases heq
          simp only [evalMProgPure, hal, ↓reduceIte, hr, hw] at heval
          exact ih (k1 _) k a rwSrc' pBin rwBin QBin rfl heval hcont
      | fail => simp [evalMProgPure] at heval
      | _ => cases heq
  | casOp hal hr hw hk ih =>
      intro α pInline k a rwSrc' pBin rwBin QBin heq heval hcont
      cases pInline with
      | ret a0 =>
          simp only [evalMProgPure, Option.some.injEq, Prod.mk.injEq] at heval
          rcases heval with ⟨rfl, rfl⟩
          rw [MProg.ret_bind] at heq
          exact hcont _ (heq ▸ .casOp hal hr hw hk)
      | casOp w' addr' cmp' newVal' k1 =>
          simp only [MProg.casOp_bind] at heq; cases heq
          simp only [evalMProgPure, hal, ↓reduceIte, hr, hw] at heval
          exact ih (k1 _) k a rwSrc' pBin rwBin QBin rfl heval hcont
      | fail => simp [evalMProgPure] at heval
      | _ => cases heq
  | undef64 hk _ =>
      intro α pInline k a rwSrc' pBin rwBin QBin heq heval hcont
      cases pInline with
      | ret a0 =>
          simp only [evalMProgPure, Option.some.injEq, Prod.mk.injEq] at heval
          rcases heval with ⟨rfl, rfl⟩
          rw [MProg.ret_bind] at heq
          exact hcont _ (heq ▸ .undef64 hk)
      | fail => simp [evalMProgPure] at heval
      | undef64 _ => simp [evalMProgPure] at heval
      | _ => cases heq
  | stxrOp hal hl hr hw hfuel hkS hkF _ _ =>
      intro α pInline k a rwSrc' pBin rwBin QBin heq heval hcont
      cases pInline with
      | ret a0 =>
          simp only [evalMProgPure, Option.some.injEq, Prod.mk.injEq] at heval
          rcases heval with ⟨rfl, rfl⟩
          rw [MProg.ret_bind] at heq
          exact hcont _ (heq ▸ .stxrOp hal hl hr hw hfuel hkS hkF)
      | fail | stxrOp _ _ _ _ => simp [evalMProgPure] at heval
      | _ => cases heq
  | call hc hp hq hk _ =>
      intro α pInline k a rwSrc' pBin rwBin QBin heq heval hcont
      cases pInline with
      | ret a0 =>
          simp only [evalMProgPure, Option.some.injEq, Prod.mk.injEq] at heval
          rcases heval with ⟨rfl, rfl⟩
          rw [MProg.ret_bind] at heq
          exact hcont _ (heq ▸ .call hc hp hq hk)
      | fail | call _ _ _ _ => simp [evalMProgPure] at heval
      | _ => cases heq
  | callIndirect hc hp hq hk _ =>
      intro α pInline k a rwSrc' pBin rwBin QBin heq heval hcont
      cases pInline with
      | ret a0 =>
          simp only [evalMProgPure, Option.some.injEq, Prod.mk.injEq] at heval
          rcases heval with ⟨rfl, rfl⟩
          rw [MProg.ret_bind] at heq
          exact hcont _ (heq ▸ .callIndirect hc hp hq hk)
      | fail | callIndirect _ _ _ _ => simp [evalMProgPure] at heval
      | _ => cases heq
  | tailCall hc hp hret =>
      intro α pInline k a rwSrc' pBin rwBin QBin heq heval hcont
      cases pInline with
      | ret a0 =>
          simp only [evalMProgPure, Option.some.injEq, Prod.mk.injEq] at heval
          rcases heval with ⟨rfl, rfl⟩
          rw [MProg.ret_bind] at heq
          exact hcont _ (heq ▸ .tailCall hc hp hret)
      | fail | tailCall _ _ => simp [evalMProgPure] at heval
      | _ => cases heq
  | tailCallIndirect hc hp hret =>
      intro α pInline k a rwSrc' pBin rwBin QBin heq heval hcont
      cases pInline with
      | ret a0 =>
          simp only [evalMProgPure, Option.some.injEq, Prod.mk.injEq] at heval
          rcases heval with ⟨rfl, rfl⟩
          rw [MProg.ret_bind] at heq
          exact hcont _ (heq ▸ .tailCallIndirect hc hp hret)
      | fail | tailCallIndirect _ _ => simp [evalMProgPure] at heval
      | _ => cases heq
  | callNoRet hc hp hf =>
      intro α pInline k a rwSrc' pBin rwBin QBin heq heval hcont
      cases pInline with
      | ret a0 =>
          simp only [evalMProgPure, Option.some.injEq, Prod.mk.injEq] at heval
          rcases heval with ⟨rfl, rfl⟩
          rw [MProg.ret_bind] at heq
          exact hcont _ (heq ▸ .callNoRet hc hp hf)
      | fail | callNoRet _ _ => simp [evalMProgPure] at heval
      | _ => cases heq

/-- Weakening a no-tail-call `MProgOkF` derivation to any `(tailPost, tailReclaim)`. -/
theorem MProgOkF.noTail_weaken {α : Type} {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp}
    {m : MProg α} {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
    (hok : MProgOkF callees ro (fun _ => ⌜False⌝) m rw P Q (some ⌜False⌝)) :
    MProgOkF callees ro tailPost m rw P Q tailReclaim := by
  have htr : ∀ (pre R : SepProp),
      tailPreWith pre R (some ⌜False⌝) ⊢ tailPreWith pre R tailReclaim := fun pre R => by
    have hperm : tailPreWith pre R (some ⌜False⌝) ⊢ ⌜False⌝ ∗ (pre ∗ R) := by
      simp only [tailPreWith]; sep_perm
    exact Entails.trans hperm (pure_sepConj_elim_left False.elim)
  induction hok with
  | ret hpost => exact .ret hpost
  | undef64 _ ih => exact .undef64 ih
  | readMem hr _ ih => exact .readMem hr ih
  | readMem16 hr _ ih => exact .readMem16 hr ih
  | readMem32 hr _ ih => exact .readMem32 hr ih
  | readMemN hr _ ih => exact .readMemN hr ih
  | writeMem hw _ ih => exact .writeMem hw ih
  | readAtomic hal hr _ ih => exact .readAtomic hal hr ih
  | writeAtomic hal hl hw _ ih => exact .writeAtomic hal hl hw ih
  | atomicRmwOp hal hr hw _ ih => exact .atomicRmwOp hal hr hw ih
  | casOp hal hr hw _ ih => exact .casOp hal hr hw ih
  | stxrOp hal hl hr hw hfuel _ _ ihS ihF => exact .stxrOp hal hl hr hw hfuel ihS ihF
  | call hc hp hq _ ih => exact .call hc hp hq ih
  | callIndirect hc hp hq _ ih => exact .callIndirect hc hp hq ih
  | tailCall hc hp hret =>
      exact .tailCall hc (Entails.trans hp (bupd_mono (htr _ _)))
        (fun rv => Entails.trans (hret rv) (pure_elim False.elim))
  | tailCallIndirect hc hp hret =>
      exact .tailCallIndirect hc (Entails.trans hp (bupd_mono (htr _ _)))
        (fun rv => Entails.trans (hret rv) (pure_elim False.elim))
  | callNoRet hc hp hf => exact .callNoRet hc hp hf
  | bupd_frame hu _ ih => exact .bupd_frame hu ih
  | pure_left _ ih => exact .pure_left ih
  | exists_left _ ih => exact .exists_left ih
  | materialize_uninit addr len _ ih => exact .materialize_uninit addr len ih

/-- General Hoare rule for `whileStepM` in `MProgOkF`. -/
theorem MProgOkF.whileStepM_ok {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {σ ρ : Type}
    (step : σ → MProg (VDec.High.LoopStep σ ρ))
    (Inv : σ → List RWRegion → SepProp)
    (meas : σ → List RWRegion → Nat)
    (Post : ρ → List RWRegion → SepProp)
    (hstep : ∀ s rw,
      MProgOkF callees ro tailPost (step s) rw (Inv s rw)
        (fun res rw' =>
          match res with
          | .cont s' => ⌜meas s' rw' < meas s rw⌝ ∗ Inv s' rw'
          | .done r => Post r rw') tailReclaim) :
    ∀ {fuel : Nat} {s : σ} {rw : List RWRegion},
      meas s rw < fuel →
      MProgOkF callees ro tailPost (whileStepM step fuel s) rw (Inv s rw) Post tailReclaim
  | 0, _, _, hfuel => by omega
  | fuel + 1, s, rw, hfuel => by
      simp only [whileStepM_succ]
      refine MProgOkF.bind (hstep s rw) ?_
      intro res rw'
      cases res with
      | cont s' =>
          refine .pure_left fun hlt => ?_
          exact MProgOkF.whileStepM_ok step Inv meas Post hstep (by omega)
      | done r => exact .ret (bupd_intro _)

/-! ## 2. `TailRel`, `EnvRelFrame`, & `MProgSimEnv` -/

/-- Compatibility between source and target tail-call postconditions and stack-alloca tail-reclaim
    resources. Reflexive, transitive, and trivially satisfied whenever the source derivation has
    no tail calls (`TailRel.noTail`). -/
@[expose] def TailRel (tailPostSrc tailPostBin : List Val → SepProp)
    (tailReclaimSrc tailReclaimBin : Option SepProp) : Prop :=
  (∀ rv, tailPostSrc rv ⊢ tailPostBin rv) ∧
  (∀ pre R, tailPreWith pre R tailReclaimSrc ⊢ |==> tailPreWith pre R tailReclaimBin)

theorem TailRel.refl (tp : List Val → SepProp) (tr : Option SepProp) :
    TailRel tp tp tr tr :=
  ⟨fun _ => Entails.rfl, fun _ _ => bupd_intro _⟩

theorem TailRel.trans {tp1 tp2 tp3 : List Val → SepProp} {tr1 tr2 tr3 : Option SepProp}
    (h12 : TailRel tp1 tp2 tr1 tr2) (h23 : TailRel tp2 tp3 tr2 tr3) :
    TailRel tp1 tp3 tr1 tr3 :=
  ⟨fun rv => Entails.trans (h12.1 rv) (h23.1 rv),
   fun pre R => goal_bupd_trans _ _ _ (h12.2 pre R) (h23.2 pre R)⟩

theorem TailRel.noTail (tpBin : List Val → SepProp) (trBin : Option SepProp) :
    TailRel (fun _ => ⌜False⌝) tpBin (some ⌜False⌝) trBin := by
  refine ⟨fun _ => pure_elim False.elim, fun pre R => ?_⟩
  have hperm : tailPreWith pre R (some ⌜False⌝) ⊢ ⌜False⌝ ∗ (pre ∗ R) := by
    simp only [tailPreWith]; sep_perm
  exact Entails.trans hperm (pure_sepConj_elim_left False.elim)

/-- Frame-preserving heap decomposition relating `(roSrc, rwSrc)` to `(roBin, rwBin)` under
    `R_rw`. Only needed by call-crossing rules (`call_map`, `call_left_spec`, `tailCall_map`,
    `callNoRet_map`); all pure/memory/loop rules work for arbitrary `R_rw` without `EnvRelFrame`. -/
structure EnvRelFrame (roSrc roBin : List SepRegion)
    (R_rw : List RWRegion → List RWRegion → Prop) : Prop where
  decompose : ∀ rwSrc rwBin, R_rw rwSrc rwBin →
    ∃ (F : SepProp) (recombine : List RWRegion → List RWRegion),
      recombine rwSrc = rwBin ∧
      (rwRegionsOwn rwBin ∗ regionsOwn roBin ⊢
        (rwRegionsOwn rwSrc ∗ regionsOwn roSrc) ∗ F) ∧
      (∀ rwSrc', R_rw rwSrc' (recombine rwSrc') ∧
        ((rwRegionsOwn rwSrc' ∗ regionsOwn roSrc) ∗ F ⊢
          rwRegionsOwn (recombine rwSrc') ∗ regionsOwn roBin))

/-- Equality on `List RWRegion` with identical `ro` is frame-preserving. -/
theorem EnvRelFrame.eq (ro : List SepRegion) :
    EnvRelFrame ro ro (Eq : List RWRegion → List RWRegion → Prop) := by
  refine ⟨fun rwSrc rwBin hEq => ?_⟩
  subst hEq
  refine ⟨emp, id, rfl, ?_, ?_⟩
  · rw [sepConj_emp]; exact Entails.rfl
  · intro rwSrc'
    refine ⟨rfl, ?_⟩
    rw [sepConj_emp]; exact Entails.rfl

/-- Appending extra read-only regions `roExtra` on the target side preserves `EnvRelFrame`. -/
theorem EnvRelFrame.roAppend {roSrc roBin : List SepRegion}
    {R_rw : List RWRegion → List RWRegion → Prop}
    (hEF : EnvRelFrame roSrc roBin R_rw) (roExtra : List SepRegion) :
    EnvRelFrame roSrc (roExtra ++ roBin) R_rw := by
  have hro : regionsOwn (roExtra ++ roBin) = (regionsOwn roExtra ∗ regionsOwn roBin) := by
    induction roExtra with
    | nil => simp [regionsOwn]
    | cons r rs ih => simp only [List.cons_append, regionsOwn, ih, sepConj_assoc]
  refine ⟨fun rwSrc rwBin hR => ?_⟩
  obtain ⟨F, recombine, hrec0, hsplit, hrec⟩ := hEF.decompose rwSrc rwBin hR
  refine ⟨F ∗ regionsOwn roExtra, recombine, hrec0, ?_, ?_⟩
  · rw [hro]
    calc rwRegionsOwn rwBin ∗ (regionsOwn roExtra ∗ regionsOwn roBin)
      _ ⊢ (rwRegionsOwn rwBin ∗ regionsOwn roBin) ∗ regionsOwn roExtra := by sep_perm
      _ ⊢ ((rwRegionsOwn rwSrc ∗ regionsOwn roSrc) ∗ F) ∗ regionsOwn roExtra :=
          sepConj_mono hsplit Entails.rfl
      _ ⊢ (rwRegionsOwn rwSrc ∗ regionsOwn roSrc) ∗ (F ∗ regionsOwn roExtra) := by sep_perm
  · intro rwSrc'
    obtain ⟨hR', hjoin⟩ := hrec rwSrc'
    refine ⟨hR', ?_⟩
    rw [hro]
    calc (rwRegionsOwn rwSrc' ∗ regionsOwn roSrc) ∗ (F ∗ regionsOwn roExtra)
      _ ⊢ ((rwRegionsOwn rwSrc' ∗ regionsOwn roSrc) ∗ F) ∗ regionsOwn roExtra := by sep_perm
      _ ⊢ (rwRegionsOwn (recombine rwSrc') ∗ regionsOwn roBin) ∗ regionsOwn roExtra :=
          sepConj_mono hjoin Entails.rfl
      _ ⊢ rwRegionsOwn (recombine rwSrc') ∗ (regionsOwn roExtra ∗ regionsOwn roBin) := by sep_perm

/-- Zero-TCB cross-optimization relational simulation between two `MProg` computations with
    distinct callee environments (`calleesSrc`, `calleesBin`), distinct read-only region tables
    (`roSrc`, `roBin`), an arbitrary read-write region relation `R_rw`, and an arbitrary return
    value relation `R_val : α → β → Prop`. -/
@[expose] def MProgSimEnv {α β : Type}
    (calleesSrc calleesBin : CalleeEnv)
    (roSrc roBin : List SepRegion)
    (R_rw : List RWRegion → List RWRegion → Prop)
    (R_val : α → β → Prop)
    (pSrc : MProg α) (pBin : MProg β) : Prop :=
  ∀ (tailPostSrc tailPostBin : List Val → SepProp)
    (tailReclaimSrc tailReclaimBin : Option SepProp)
    (rwSrc rwBin : List RWRegion) (P : SepProp)
    (Q : α → List RWRegion → SepProp),
    R_rw rwSrc rwBin →
    TailRel tailPostSrc tailPostBin tailReclaimSrc tailReclaimBin →
    MProgOkF calleesSrc roSrc tailPostSrc pSrc rwSrc P Q tailReclaimSrc →
    MProgOkF calleesBin roBin tailPostBin pBin rwBin P
      (fun b rwBin' => ∃ₛ a, ∃ₛ rwSrc', ⌜R_val a b ∧ R_rw rwSrc' rwBin'⌝ ∗ Q a rwSrc')
      tailReclaimBin

/-! ## 3. Compositional Combinators for `MProgSimEnv` -/

/-- Reflexivity of `MProgSimEnv` on identical environments and `Eq` relations. -/
theorem MProgSimEnv.refl {α : Type} (callees : CalleeEnv) (ro : List SepRegion) (p : MProg α) :
    MProgSimEnv callees callees ro ro Eq Eq p p := by
  intro tpSrc tpBin trSrc trBin rwSrc rwBin P Q hR hTail hsrc
  subst hR
  induction hsrc with
  | ret hpost =>
      rename_i a0 rw0 P0 Q0
      refine .ret (Entails.trans hpost (bupd_mono ?_))
      have hEq : a0 = a0 ∧ rw0 = rw0 := ⟨rfl, rfl⟩
      refine Entails.trans (pure_sepConj_intro_left hEq Entails.rfl) ?_
      refine Entails.trans
        (sepExists_intro (fun r0 => ⌜a0 = a0 ∧ r0 = rw0⌝ ∗ Q0 a0 r0) rw0) ?_
      exact sepExists_intro (fun a' => ∃ₛ r0, ⌜a' = a0 ∧ r0 = rw0⌝ ∗ Q0 a' r0) a0
  | undef64 _ ih => exact .undef64 ih
  | readMem hr _ ih => exact .readMem hr ih
  | readMem16 hr _ ih => exact .readMem16 hr ih
  | readMem32 hr _ ih => exact .readMem32 hr ih
  | readMemN hr _ ih => exact .readMemN hr ih
  | writeMem hw _ ih => exact .writeMem hw ih
  | readAtomic hal hr _ ih => exact .readAtomic hal hr ih
  | writeAtomic hal hl hw _ ih => exact .writeAtomic hal hl hw ih
  | atomicRmwOp hal hr hw _ ih => exact .atomicRmwOp hal hr hw ih
  | casOp hal hr hw _ ih => exact .casOp hal hr hw ih
  | stxrOp hal hl hr hw hfuel _ _ ihS ihF => exact .stxrOp hal hl hr hw hfuel ihS ihF
  | call hc hp hq _ ih => exact .call hc hp hq ih
  | callIndirect hc hp hq _ ih => exact .callIndirect hc hp hq ih
  | tailCall hc hp hret =>
      exact .tailCall hc (goal_bupd_trans _ _ _ hp (hTail.2 _ _))
        (fun rv => Entails.trans (hret rv) (hTail.1 rv))
  | tailCallIndirect hc hp hret =>
      exact .tailCallIndirect hc (goal_bupd_trans _ _ _ hp (hTail.2 _ _))
        (fun rv => Entails.trans (hret rv) (hTail.1 rv))
  | callNoRet hc hp hf => exact .callNoRet hc hp hf
  | bupd_frame hu _ ih => exact .bupd_frame hu ih
  | pure_left _ ih => exact .pure_left ih
  | exists_left _ ih => exact .exists_left ih
  | materialize_uninit addr len _ ih => exact .materialize_uninit addr len ih

/-- Unconditional relational composition of two `MProgSimEnv` simulations across arbitrary
    environments, region relations, and return-value relations. -/
theorem MProgSimEnv.comp {α β γ : Type}
    {c1 c2 c3 : CalleeEnv} {ro1 ro2 ro3 : List SepRegion}
    {R_rw1 R_rw2 : List RWRegion → List RWRegion → Prop}
    {R_val1 : α → β → Prop} {R_val2 : β → γ → Prop}
    {p1 : MProg α} {p2 : MProg β} {p3 : MProg γ}
    (h12 : MProgSimEnv c1 c2 ro1 ro2 R_rw1 R_val1 p1 p2)
    (h23 : MProgSimEnv c2 c3 ro2 ro3 R_rw2 R_val2 p2 p3) :
    MProgSimEnv c1 c3 ro1 ro3
      (fun r1 r3 => ∃ r2, R_rw1 r1 r2 ∧ R_rw2 r2 r3)
      (fun a c => ∃ b, R_val1 a b ∧ R_val2 b c)
      p1 p3 := by
  intro tp1 tp3 tr1 tr3 rw1 rw3 P Q ⟨rw2, hR1, hR2⟩ hTail hp1
  have hp2 := h12 tp1 tp1 tr1 tr1 rw1 rw2 P Q hR1 (TailRel.refl _ _) hp1
  have hp3 := h23 tp1 tp3 tr1 tr3 rw2 rw3 P _ hR2 hTail hp2
  refine MProgOkF.conseq Entails.rfl ?_ (fun _ => Entails.rfl) hp3
  intro c rw3'
  refine Entails.trans ?_ (bupd_intro _)
  refine sepExists_elim fun b => sepExists_elim fun rw2' =>
    pure_sepConj_elim_left fun ⟨hv2, hr2⟩ =>
      sepExists_elim fun a => sepExists_elim fun rw1' =>
        pure_sepConj_elim_left fun ⟨hv1, hr1⟩ => ?_
  have hex : (∃ b0, R_val1 a b0 ∧ R_val2 b0 c) ∧ (∃ r2, R_rw1 rw1' r2 ∧ R_rw2 r2 rw3') :=
    ⟨⟨b, hv1, hv2⟩, ⟨rw2', hr1, hr2⟩⟩
  refine Entails.trans (pure_sepConj_intro_left hex Entails.rfl) ?_
  refine Entails.trans
    (sepExists_intro
      (fun r1 => ⌜(∃ b0, R_val1 a b0 ∧ R_val2 b0 c) ∧ (∃ r2, R_rw1 r1 r2 ∧ R_rw2 r2 rw3')⌝ ∗ Q a r1)
      rw1') ?_
  exact sepExists_intro
    (fun a0 => ∃ₛ r1,
      ⌜(∃ b0, R_val1 a0 b0 ∧ R_val2 b0 c) ∧ (∃ r2, R_rw1 r1 r2 ∧ R_rw2 r2 rw3')⌝ ∗ Q a0 r1) a

/-- General transitivity of `MProgSimEnv` with relation introduction/elimination witnesses. -/
theorem MProgSimEnv.trans {α β γ : Type}
    {c1 c2 c3 : CalleeEnv} {ro1 ro2 ro3 : List SepRegion}
    {R_rw1 R_rw2 R_rw : List RWRegion → List RWRegion → Prop}
    {R_val1 : α → β → Prop} {R_val2 : β → γ → Prop} {R_val : α → γ → Prop}
    {p1 : MProg α} {p2 : MProg β} {p3 : MProg γ}
    (hR_rw_intro : ∀ r1 r3, R_rw r1 r3 → ∃ r2, R_rw1 r1 r2 ∧ R_rw2 r2 r3)
    (hR_rw_elim : ∀ r1 r2 r3, R_rw1 r1 r2 → R_rw2 r2 r3 → R_rw r1 r3)
    (hR_val : ∀ a b c, R_val1 a b → R_val2 b c → R_val a c)
    (h12 : MProgSimEnv c1 c2 ro1 ro2 R_rw1 R_val1 p1 p2)
    (h23 : MProgSimEnv c2 c3 ro2 ro3 R_rw2 R_val2 p2 p3) :
    MProgSimEnv c1 c3 ro1 ro3 R_rw R_val p1 p3 := by
  intro tp1 tp3 tr1 tr3 rw1 rw3 P Q hR hTail hp1
  have hcomp := MProgSimEnv.comp h12 h23 tp1 tp3 tr1 tr3 rw1 rw3 P Q (hR_rw_intro rw1 rw3 hR) hTail hp1
  refine MProgOkF.conseq Entails.rfl ?_ (fun _ => Entails.rfl) hcomp
  intro c rw3'
  refine Entails.trans ?_ (bupd_intro _)
  refine sepExists_elim fun a => sepExists_elim fun rw1' =>
    pure_sepConj_elim_left fun ⟨⟨b, hv1, hv2⟩, ⟨rw2', hr1, hr2⟩⟩ => ?_
  refine Entails.trans
    (pure_sepConj_intro_left (And.intro (hR_val a b c hv1 hv2) (hR_rw_elim rw1' rw2' rw3' hr1 hr2)) Entails.rfl) ?_
  refine Entails.trans (sepExists_intro (fun r1 => ⌜R_val a c ∧ R_rw r1 rw3'⌝ ∗ Q a r1) rw1') ?_
  exact sepExists_intro (fun a0 => ∃ₛ r1, ⌜R_val a0 c ∧ R_rw r1 rw3'⌝ ∗ Q a0 r1) a

/-- Weaken the return-value relation `R_val` of an `MProgSimEnv` simulation. -/
theorem MProgSimEnv.weaken_val {α β : Type}
    {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {R_rw : List RWRegion → List RWRegion → Prop}
    {R_val1 R_val2 : α → β → Prop}
    {pSrc : MProg α} {pBin : MProg β}
    (hw : ∀ a b, R_val1 a b → R_val2 a b)
    (hsim : MProgSimEnv cSrc cBin roSrc roBin R_rw R_val1 pSrc pBin) :
    MProgSimEnv cSrc cBin roSrc roBin R_rw R_val2 pSrc pBin := by
  intro tpSrc tpBin trSrc trBin rwSrc rwBin P Q hR hTail hsrc
  refine MProgOkF.conseq Entails.rfl ?_ (fun _ => Entails.rfl)
    (hsim tpSrc tpBin trSrc trBin rwSrc rwBin P Q hR hTail hsrc)
  intro b rwBin'
  refine Entails.trans ?_ (bupd_intro _)
  refine sepExists_elim fun a => sepExists_elim fun rwSrc' =>
    pure_sepConj_elim_left fun ⟨hv, hr⟩ => ?_
  refine Entails.trans (pure_sepConj_intro_left (And.intro (hw a b hv) hr) Entails.rfl) ?_
  refine Entails.trans (sepExists_intro (fun r0 => ⌜R_val2 a b ∧ R_rw r0 rwBin'⌝ ∗ Q a r0) rwSrc') ?_
  exact sepExists_intro (fun a0 => ∃ₛ r0, ⌜R_val2 a0 b ∧ R_rw r0 rwBin'⌝ ∗ Q a0 r0) a

/-- Rewrite the source program along an equality. -/
theorem MProgSimEnv.of_eq_left {α β : Type}
    {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {R_rw : List RWRegion → List RWRegion → Prop} {R_val : α → β → Prop}
    {pSrc₁ pSrc₂ : MProg α} {pBin : MProg β}
    (h : pSrc₁ = pSrc₂)
    (hsim : MProgSimEnv cSrc cBin roSrc roBin R_rw R_val pSrc₂ pBin) :
    MProgSimEnv cSrc cBin roSrc roBin R_rw R_val pSrc₁ pBin :=
  h ▸ hsim

/-- Rewrite the target program along an equality. -/
theorem MProgSimEnv.of_eq_right {α β : Type}
    {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {R_rw : List RWRegion → List RWRegion → Prop} {R_val : α → β → Prop}
    {pSrc : MProg α} {pBin₁ pBin₂ : MProg β}
    (h : pBin₁ = pBin₂)
    (hsim : MProgSimEnv cSrc cBin roSrc roBin R_rw R_val pSrc pBin₁) :
    MProgSimEnv cSrc cBin roSrc roBin R_rw R_val pSrc pBin₂ :=
  h ▸ hsim

/-- Pre-compose `MProgTypedRefines` on the source side (drops dead ill-typed fallback arms). -/
theorem MProgSimEnv.of_typedRefines_left {α β : Type}
    {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {R_rw : List RWRegion → List RWRegion → Prop} {R_val : α → β → Prop}
    {pSrc₁ pSrc₂ : MProg α} {pBin : MProg β}
    (href : MProgTypedRefines pSrc₁ pSrc₂)
    (hsim : MProgSimEnv cSrc cBin roSrc roBin R_rw R_val pSrc₂ pBin) :
    MProgSimEnv cSrc cBin roSrc roBin R_rw R_val pSrc₁ pBin :=
  fun tpSrc tpBin trSrc trBin rwSrc rwBin P Q hR hTail hsrc =>
    hsim tpSrc tpBin trSrc trBin rwSrc rwBin P Q hR hTail (MProgOkF.of_typedRefines href hsrc)

/-- Post-compose `MProgTypedRefines` on the target side (bridges `whileStepM` to emitted
    `MonadicHighFuelBlk`). -/
theorem MProgSimEnv.of_typedRefines_right {α β : Type}
    {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {R_rw : List RWRegion → List RWRegion → Prop} {R_val : α → β → Prop}
    {pSrc : MProg α} {pBin₁ pBin₂ : MProg β}
    (href : MProgTypedRefines pBin₁ pBin₂)
    (hsim : MProgSimEnv cSrc cBin roSrc roBin R_rw R_val pSrc pBin₁) :
    MProgSimEnv cSrc cBin roSrc roBin R_rw R_val pSrc pBin₂ :=
  fun tpSrc tpBin trSrc trBin rwSrc rwBin P Q hR hTail hsrc =>
    MProgOkF.of_typedRefines href (hsim tpSrc tpBin trSrc trBin rwSrc rwBin P Q hR hTail hsrc)

/-- Any target program simulates `.fail` on the source side (for arbitrary `R_rw`, `R_val`). -/
theorem MProgSimEnv.fail_left {α β : Type}
    (cSrc cBin : CalleeEnv) (roSrc roBin : List SepRegion)
    (R_rw : List RWRegion → List RWRegion → Prop) (R_val : α → β → Prop)
    (pBin : MProg β) :
    MProgSimEnv cSrc cBin roSrc roBin R_rw R_val .fail pBin := by
  intro tpSrc tpBin trSrc trBin rwSrc rwBin P Q hR _ hsrc
  generalize hp : (MProg.fail : MProg α) = p0 at hsrc
  induction hsrc with
  | bupd_frame hu _ ih => exact .bupd_frame hu (ih hR hp)
  | pure_left _ ih => exact .pure_left fun hφ => ih hφ hR hp
  | exists_left _ ih => exact .exists_left fun x => ih x hR hp
  | materialize_uninit addr len _ ih =>
      exact .materialize_uninit addr len fun bs hbs => ih bs hbs hR hp
  | _ => cases hp

/-- Return rule for `MProgSimEnv`: works for ANY `R_rw` (no `EnvRelFrame` required!). -/
theorem MProgSimEnv.ret {α β : Type}
    {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {R_rw : List RWRegion → List RWRegion → Prop} {R_val : α → β → Prop}
    {a : α} {b : β} (hval : R_val a b) :
    MProgSimEnv cSrc cBin roSrc roBin R_rw R_val (.ret a) (.ret b) := by
  intro tpSrc tpBin trSrc trBin rwSrc rwBin P Q hR _ hsrc
  generalize hp : (MProg.ret a : MProg α) = p0 at hsrc
  induction hsrc with
  | ret hpost =>
      cases hp
      rename_i rw0 P0 Q0
      refine .ret (Entails.trans hpost (bupd_mono ?_))
      have hboth : R_val a b ∧ R_rw rw0 rwBin := ⟨hval, hR⟩
      refine Entails.trans (pure_sepConj_intro_left hboth Entails.rfl) ?_
      refine Entails.trans (sepExists_intro (fun r0 => ⌜R_val a b ∧ R_rw r0 rwBin⌝ ∗ Q0 a r0) rw0) ?_
      exact sepExists_intro (fun a0 => ∃ₛ r0, ⌜R_val a0 b ∧ R_rw r0 rwBin⌝ ∗ Q0 a0 r0) a
  | bupd_frame hu _ ih => exact .bupd_frame hu (ih hR hp)
  | pure_left _ ih => exact .pure_left fun hφ => ih hφ hR hp
  | exists_left _ ih => exact .exists_left fun x => ih x hR hp
  | materialize_uninit addr len _ ih =>
      exact .materialize_uninit addr len fun bs hbs => ih bs hbs hR hp
  | _ => cases hp

/-- Relational sequential `bind` congruence for `MProgSimEnv` (unconditional for any `R_rw`, `R_val`). -/
theorem MProgSimEnv.bind {α β α' β' : Type}
    {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {R_rw : List RWRegion → List RWRegion → Prop}
    {R_val : α → β → Prop} {R_val' : α' → β' → Prop}
    {pSrc : MProg α} {pBin : MProg β}
    {fSrc : α → MProg α'} {fBin : β → MProg β'}
    (hp : MProgSimEnv cSrc cBin roSrc roBin R_rw R_val pSrc pBin)
    (hf : ∀ a b, R_val a b → MProgSimEnv cSrc cBin roSrc roBin R_rw R_val' (fSrc a) (fBin b)) :
    MProgSimEnv cSrc cBin roSrc roBin R_rw R_val' (pSrc.bind fSrc) (pBin.bind fBin) := by
  intro tpSrc tpBin trSrc trBin rwSrc rwBin P Q hR hTail hsrc
  have hpBin := hp tpSrc tpBin trSrc trBin rwSrc rwBin P _ hR hTail (MProgOkF.bind_inv hsrc)
  refine MProgOkF.bind hpBin ?_
  intro b rwMidBin
  exact .exists_left fun a => .exists_left fun rwMidSrc => .pure_left fun ⟨hval, hRMid⟩ =>
    hf a b hval tpSrc tpBin trSrc trBin rwMidSrc rwMidBin _ Q hRMid hTail MProgOkF.of_wpFrameF

/-- Same-type sequential `bind` congruence for `MProgSimEnv` (with `R_val = Eq`). -/
theorem MProgSimEnv.bind_eq {α α' β' : Type}
    {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {R_rw : List RWRegion → List RWRegion → Prop} {R_val' : α' → β' → Prop}
    {pSrc pBin : MProg α} {fSrc : α → MProg α'} {fBin : α → MProg β'}
    (hp : MProgSimEnv cSrc cBin roSrc roBin R_rw Eq pSrc pBin)
    (hf : ∀ a, MProgSimEnv cSrc cBin roSrc roBin R_rw R_val' (fSrc a) (fBin a)) :
    MProgSimEnv cSrc cBin roSrc roBin R_rw R_val' (pSrc.bind fSrc) (pBin.bind fBin) :=
  MProgSimEnv.bind hp (fun a _ h => h ▸ hf a)

/-- Boolean conditional congruence for `MProgSimEnv`. -/
theorem MProgSimEnv.ite {α β : Type}
    {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {R_rw : List RWRegion → List RWRegion → Prop} {R_val : α → β → Prop}
    {c : Bool} {pSrc1 pSrc2 : MProg α} {pBin1 pBin2 : MProg β}
    (ht : c = true → MProgSimEnv cSrc cBin roSrc roBin R_rw R_val pSrc1 pBin1)
    (hf : c = false → MProgSimEnv cSrc cBin roSrc roBin R_rw R_val pSrc2 pBin2) :
    MProgSimEnv cSrc cBin roSrc roBin R_rw R_val
      (if c then pSrc1 else pSrc2) (if c then pBin1 else pBin2) := by
  cases hc : c
  · simpa only [Bool.false_eq_true, ↓reduceIte] using hf hc
  · simpa only [↓reduceIte] using ht hc

/-- Boolean conditional congruence allowing equivalent branch guards `c₁ = c₂`. -/
theorem MProgSimEnv.ite_congr {α β : Type}
    {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {R_rw : List RWRegion → List RWRegion → Prop} {R_val : α → β → Prop}
    {c₁ c₂ : Bool} {pSrc1 pSrc2 : MProg α} {pBin1 pBin2 : MProg β}
    (hc : c₁ = c₂)
    (ht : c₁ = true → MProgSimEnv cSrc cBin roSrc roBin R_rw R_val pSrc1 pBin1)
    (hf : c₁ = false → MProgSimEnv cSrc cBin roSrc roBin R_rw R_val pSrc2 pBin2) :
    MProgSimEnv cSrc cBin roSrc roBin R_rw R_val
      (if c₁ then pSrc1 else pSrc2) (if c₂ then pBin1 else pBin2) := by
  subst hc; exact MProgSimEnv.ite ht hf

/-- Prop conditional congruence for `MProgSimEnv`. -/
theorem MProgSimEnv.ite_prop {α β : Type}
    {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {R_rw : List RWRegion → List RWRegion → Prop} {R_val : α → β → Prop}
    {c : Prop} [Decidable c] {pSrc1 pSrc2 : MProg α} {pBin1 pBin2 : MProg β}
    (ht : c → MProgSimEnv cSrc cBin roSrc roBin R_rw R_val pSrc1 pBin1)
    (hf : ¬ c → MProgSimEnv cSrc cBin roSrc roBin R_rw R_val pSrc2 pBin2) :
    MProgSimEnv cSrc cBin roSrc roBin R_rw R_val
      (if c then pSrc1 else pSrc2) (if c then pBin1 else pBin2) := by
  by_cases hc : c
  · simpa only [hc, ↓reduceIte] using ht hc
  · simpa only [hc, ↓reduceIte] using hf hc

/-- Prop conditional congruence allowing equivalent branch guards `c₁ ↔ c₂`. -/
theorem MProgSimEnv.ite_prop_congr {α β : Type}
    {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {R_rw : List RWRegion → List RWRegion → Prop} {R_val : α → β → Prop}
    {c₁ c₂ : Prop} [Decidable c₁] [Decidable c₂] {pSrc1 pSrc2 : MProg α} {pBin1 pBin2 : MProg β}
    (hc : c₁ ↔ c₂)
    (ht : c₁ → MProgSimEnv cSrc cBin roSrc roBin R_rw R_val pSrc1 pBin1)
    (hf : ¬ c₁ → MProgSimEnv cSrc cBin roSrc roBin R_rw R_val pSrc2 pBin2) :
    MProgSimEnv cSrc cBin roSrc roBin R_rw R_val
      (if c₁ then pSrc1 else pSrc2) (if c₂ then pBin1 else pBin2) := by
  by_cases h1 : c₁
  · have h2 : c₂ := hc.mp h1
    simpa only [h1, h2, ↓reduceIte] using ht h1
  · have h2 : ¬ c₂ := fun h => h1 (hc.mpr h)
    simpa only [h1, h2, ↓reduceIte] using hf h1

/-- Nondeterministic `undef64` congruence for `MProgSimEnv` (no `EnvRelFrame` required). -/
theorem MProgSimEnv.undef64 {α β : Type}
    {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {R_rw : List RWRegion → List RWRegion → Prop} {R_val : α → β → Prop}
    {kSrc : BitVec 64 → MProg α} {kBin : BitVec 64 → MProg β}
    (hk : ∀ v, MProgSimEnv cSrc cBin roSrc roBin R_rw R_val (kSrc v) (kBin v)) :
    MProgSimEnv cSrc cBin roSrc roBin R_rw R_val (.undef64 kSrc) (.undef64 kBin) := by
  intro tpSrc tpBin trSrc trBin rwSrc rwBin P Q hR hTail hsrc
  generalize hp : (MProg.undef64 kSrc : MProg α) = p0 at hsrc
  induction hsrc with
  | undef64 hks _ =>
      cases hp
      exact .undef64 fun v => hk v tpSrc tpBin trSrc trBin _ rwBin _ _ hR hTail (hks v)
  | bupd_frame hu _ ih => exact .bupd_frame hu (ih hR hp)
  | pure_left _ ih => exact .pure_left fun hφ => ih hφ hR hp
  | exists_left _ ih => exact .exists_left fun x => ih x hR hp
  | materialize_uninit addr len _ ih =>
      exact .materialize_uninit addr len fun bs hbs => ih bs hbs hR hp
  | _ => cases hp

/-- General read congruence (`readMem_rw`) allowing remapped addresses across `R_rw` and `roSrc`/`roBin`. -/
theorem MProgSimEnv.readMem_rw {α β : Type}
    {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {R_rw : List RWRegion → List RWRegion → Prop} {R_val : α → β → Prop}
    {addrSrc addrBin : BitVec 64} {w : MemWidth}
    {kSrc : List (BitVec 8) → MProg α} {kBin : List (BitVec 8) → MProg β}
    (hread : ∀ rwSrc rwBin bs, R_rw rwSrc rwBin →
      readStateMem (sepRegionsToMem roSrc) rwSrc addrSrc w = some bs →
      readStateMem (sepRegionsToMem roBin) rwBin addrBin w = some bs)
    (hk : ∀ bs, MProgSimEnv cSrc cBin roSrc roBin R_rw R_val (kSrc bs) (kBin bs)) :
    MProgSimEnv cSrc cBin roSrc roBin R_rw R_val
      (.readMem addrSrc w kSrc) (.readMem addrBin w kBin) := by
  intro tpSrc tpBin trSrc trBin rwSrc rwBin P Q hR hTail hsrc
  generalize hp : (MProg.readMem addrSrc w kSrc : MProg α) = p0 at hsrc
  induction hsrc with
  | readMem hr hkSrc _ =>
      cases hp
      exact .readMem (hread _ rwBin _ hR hr)
        (hk _ tpSrc tpBin trSrc trBin _ rwBin _ _ hR hTail hkSrc)
  | bupd_frame hu _ ih => exact .bupd_frame hu (ih hR hp)
  | pure_left _ ih => exact .pure_left fun hφ => ih hφ hR hp
  | exists_left _ ih => exact .exists_left fun x => ih x hR hp
  | materialize_uninit addr len _ ih =>
      exact .materialize_uninit addr len fun bs hbs => ih bs hbs hR hp
  | _ => cases hp

/-- Read-only specialization (`readMem_ro`) when `addrSrc` reads known bytes `bs` from `roSrc`
    (unshadowed by `rwSrc`) and `addrBin` reads the same `bs` from `(roBin, rwBin)`. -/
theorem MProgSimEnv.readMem_ro {α β : Type}
    {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {R_rw : List RWRegion → List RWRegion → Prop} {R_val : α → β → Prop}
    {addrSrc addrBin : BitVec 64} {w : MemWidth} {bs : List (BitVec 8)}
    {kSrc : List (BitVec 8) → MProg α} {kBin : List (BitVec 8) → MProg β}
    (hsrcRead : ∀ rwSrc rwBin, R_rw rwSrc rwBin →
      readStateMem (sepRegionsToMem roSrc) rwSrc addrSrc w = some bs)
    (hbinRead : ∀ rwSrc rwBin, R_rw rwSrc rwBin →
      readStateMem (sepRegionsToMem roBin) rwBin addrBin w = some bs)
    (hk : MProgSimEnv cSrc cBin roSrc roBin R_rw R_val (kSrc bs) (kBin bs)) :
    MProgSimEnv cSrc cBin roSrc roBin R_rw R_val
      (.readMem addrSrc w kSrc) (.readMem addrBin w kBin) := by
  intro tpSrc tpBin trSrc trBin rwSrc rwBin P Q hR hTail hsrc
  generalize hp : (MProg.readMem addrSrc w kSrc : MProg α) = p0 at hsrc
  induction hsrc with
  | readMem hr hkSrc _ =>
      cases hp
      have hEq : _ = bs := Option.some.inj (hr.symm.trans (hsrcRead _ rwBin hR))
      subst hEq
      exact .readMem (hbinRead _ rwBin hR)
        (hk tpSrc tpBin trSrc trBin _ rwBin _ _ hR hTail hkSrc)
  | bupd_frame hu _ ih => exact .bupd_frame hu (ih hR hp)
  | pure_left _ ih => exact .pure_left fun hφ => ih hφ hR hp
  | exists_left _ ih => exact .exists_left fun x => ih x hR hp
  | materialize_uninit addr len _ ih =>
      exact .materialize_uninit addr len fun bs hbs => ih bs hbs hR hp
  | _ => cases hp

/-- 16-byte contiguous read congruence for `MProgSimEnv`. -/
theorem MProgSimEnv.readMem16_rw {α β : Type}
    {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {R_rw : List RWRegion → List RWRegion → Prop} {R_val : α → β → Prop}
    {addrSrc addrBin : BitVec 64}
    {kSrc : List (BitVec 8) → MProg α} {kBin : List (BitVec 8) → MProg β}
    (hread : ∀ rwSrc rwBin bs, R_rw rwSrc rwBin →
      readStateMem16 (sepRegionsToMem roSrc) rwSrc addrSrc = some bs →
      readStateMem16 (sepRegionsToMem roBin) rwBin addrBin = some bs)
    (hk : ∀ bs, MProgSimEnv cSrc cBin roSrc roBin R_rw R_val (kSrc bs) (kBin bs)) :
    MProgSimEnv cSrc cBin roSrc roBin R_rw R_val
      (.readMem16 addrSrc kSrc) (.readMem16 addrBin kBin) := by
  intro tpSrc tpBin trSrc trBin rwSrc rwBin P Q hR hTail hsrc
  generalize hp : (MProg.readMem16 addrSrc kSrc : MProg α) = p0 at hsrc
  induction hsrc with
  | readMem16 hr hkSrc _ =>
      cases hp
      exact .readMem16 (hread _ rwBin _ hR hr)
        (hk _ tpSrc tpBin trSrc trBin _ rwBin _ _ hR hTail hkSrc)
  | bupd_frame hu _ ih => exact .bupd_frame hu (ih hR hp)
  | pure_left _ ih => exact .pure_left fun hφ => ih hφ hR hp
  | exists_left _ ih => exact .exists_left fun x => ih x hR hp
  | materialize_uninit addr len _ ih =>
      exact .materialize_uninit addr len fun bs hbs => ih bs hbs hR hp
  | _ => cases hp

/-- 32-byte contiguous read congruence for `MProgSimEnv`. -/
theorem MProgSimEnv.readMem32_rw {α β : Type}
    {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {R_rw : List RWRegion → List RWRegion → Prop} {R_val : α → β → Prop}
    {addrSrc addrBin : BitVec 64}
    {kSrc : List (BitVec 8) → MProg α} {kBin : List (BitVec 8) → MProg β}
    (hread : ∀ rwSrc rwBin bs, R_rw rwSrc rwBin →
      readStateMem32 (sepRegionsToMem roSrc) rwSrc addrSrc = some bs →
      readStateMem32 (sepRegionsToMem roBin) rwBin addrBin = some bs)
    (hk : ∀ bs, MProgSimEnv cSrc cBin roSrc roBin R_rw R_val (kSrc bs) (kBin bs)) :
    MProgSimEnv cSrc cBin roSrc roBin R_rw R_val
      (.readMem32 addrSrc kSrc) (.readMem32 addrBin kBin) := by
  intro tpSrc tpBin trSrc trBin rwSrc rwBin P Q hR hTail hsrc
  generalize hp : (MProg.readMem32 addrSrc kSrc : MProg α) = p0 at hsrc
  induction hsrc with
  | readMem32 hr hkSrc _ =>
      cases hp
      exact .readMem32 (hread _ rwBin _ hR hr)
        (hk _ tpSrc tpBin trSrc trBin _ rwBin _ _ hR hTail hkSrc)
  | bupd_frame hu _ ih => exact .bupd_frame hu (ih hR hp)
  | pure_left _ ih => exact .pure_left fun hφ => ih hφ hR hp
  | exists_left _ ih => exact .exists_left fun x => ih x hR hp
  | materialize_uninit addr len _ ih =>
      exact .materialize_uninit addr len fun bs hbs => ih bs hbs hR hp
  | _ => cases hp

/-- Arbitrary-width contiguous read congruence for `MProgSimEnv`. -/
theorem MProgSimEnv.readMemN_rw {α β : Type}
    {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {R_rw : List RWRegion → List RWRegion → Prop} {R_val : α → β → Prop}
    {addrSrc addrBin : BitVec 64} {len : Nat}
    {kSrc : List (BitVec 8) → MProg α} {kBin : List (BitVec 8) → MProg β}
    (hread : ∀ rwSrc rwBin bs, R_rw rwSrc rwBin →
      readStateMemN (sepRegionsToMem roSrc) rwSrc addrSrc len = some bs →
      readStateMemN (sepRegionsToMem roBin) rwBin addrBin len = some bs)
    (hk : ∀ bs, MProgSimEnv cSrc cBin roSrc roBin R_rw R_val (kSrc bs) (kBin bs)) :
    MProgSimEnv cSrc cBin roSrc roBin R_rw R_val
      (.readMemN addrSrc len kSrc) (.readMemN addrBin len kBin) := by
  intro tpSrc tpBin trSrc trBin rwSrc rwBin P Q hR hTail hsrc
  generalize hp : (MProg.readMemN addrSrc len kSrc : MProg α) = p0 at hsrc
  induction hsrc with
  | readMemN hr hkSrc _ =>
      cases hp
      exact .readMemN (hread _ rwBin _ hR hr)
        (hk _ tpSrc tpBin trSrc trBin _ rwBin _ _ hR hTail hkSrc)
  | bupd_frame hu _ ih => exact .bupd_frame hu (ih hR hp)
  | pure_left _ ih => exact .pure_left fun hφ => ih hφ hR hp
  | exists_left _ ih => exact .exists_left fun x => ih x hR hp
  | materialize_uninit addr len _ ih =>
      exact .materialize_uninit addr len fun bs hbs => ih bs hbs hR hp
  | _ => cases hp

/-- Write congruence (`writeMem`) allowing remapped addresses and region updates preserving `R_rw`. -/
theorem MProgSimEnv.writeMem {α β : Type}
    {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {R_rw : List RWRegion → List RWRegion → Prop} {R_val : α → β → Prop}
    {addrSrc addrBin : BitVec 64} {patchSrc patchBin : List (BitVec 8)}
    {kSrc : MProg α} {kBin : MProg β}
    (hwrite : ∀ rwSrc rwBin rwSrc', R_rw rwSrc rwBin →
      writeRWRegions rwSrc addrSrc patchSrc = some rwSrc' →
      ∃ rwBin', writeRWRegions rwBin addrBin patchBin = some rwBin' ∧ R_rw rwSrc' rwBin')
    (hk : MProgSimEnv cSrc cBin roSrc roBin R_rw R_val kSrc kBin) :
    MProgSimEnv cSrc cBin roSrc roBin R_rw R_val
      (.writeMem addrSrc patchSrc kSrc) (.writeMem addrBin patchBin kBin) := by
  intro tpSrc tpBin trSrc trBin rwSrc rwBin P Q hR hTail hsrc
  generalize hp : (MProg.writeMem addrSrc patchSrc kSrc : MProg α) = p0 at hsrc
  induction hsrc with
  | writeMem hw hkSrc _ =>
      cases hp
      obtain ⟨rwBin', hwBin, hR'⟩ := hwrite _ rwBin _ hR hw
      exact .writeMem hwBin (hk tpSrc tpBin trSrc trBin _ rwBin' _ _ hR' hTail hkSrc)
  | bupd_frame hu _ ih => exact .bupd_frame hu (ih hR hp)
  | pure_left _ ih => exact .pure_left fun hφ => ih hφ hR hp
  | exists_left _ ih => exact .exists_left fun x => ih x hR hp
  | materialize_uninit addr len _ ih =>
      exact .materialize_uninit addr len fun bs hbs => ih bs hbs hR hp
  | _ => cases hp

/-! ### Callee Mapping (`call_map`, `doCall*_map`, `tailCall_map`, `callNoRet_map`) -/

private theorem call_map_step {α β : Type}
    {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {tpSrc tpBin : List Val → SepProp} {trSrc trBin : Option SepProp}
    {R_rw : List RWRegion → List RWRegion → Prop} {R_val : α → β → Prop}
    {symSrc symBin : SymId} {argsSrc argsBin : List Val} {rc : Nat}
    {kSrc : List Val → MProg α} {kBin : List Val → MProg β}
    {rw0 rwBin : List RWRegion} {P0 : SepProp} {Q0 : α → List RWRegion → SepProp}
    {spec : IRCallSpec} {R : SepProp}
    {rwOf : List Val → List RWRegion} {pOf : List Val → SepProp}
    (hEF : EnvRelFrame roSrc roBin R_rw)
    (hR : R_rw rw0 rwBin)
    (hTail : TailRel tpSrc tpBin trSrc trBin)
    (hcallee : ∀ spec, cSrc.hasCall symSrc spec →
      ∃ specBin, cBin.hasCall symBin specBin ∧
        (spec.pre argsSrc ⊢ |==> specBin.pre argsBin) ∧
        (∀ rv, WellTypedRetVals rc rv → specBin.post argsBin rv ⊢ |==> spec.post argsSrc rv))
    (hk : ∀ rv, WellTypedRetVals rc rv →
      MProgSimEnv cSrc cBin roSrc roBin R_rw R_val (kSrc rv) (kBin rv))
    (hcall : cSrc.hasCall symSrc spec)
    (hpre : rwRegionsOwn rw0 ∗ regionsOwn roSrc ∗ P0 ⊢ |==> (spec.pre argsSrc ∗ R))
    (hpost : ∀ rv : List Val, rv.length = rc → (∀ v ∈ rv, ∃ x : BitVec 64, v = .i64 x) →
      spec.post argsSrc rv ∗ R ⊢ |==> (rwRegionsOwn (rwOf rv) ∗ regionsOwn roSrc ∗ pOf rv))
    (hkSrc : ∀ rv : List Val, rv.length = rc → (∀ v ∈ rv, ∃ x : BitVec 64, v = .i64 x) →
      MProgOkF cSrc roSrc tpSrc (kSrc rv) (rwOf rv) (pOf rv) Q0 trSrc) :
    MProgOkF cBin roBin tpBin (.call symBin argsBin rc kBin) rwBin P0
      (fun b rwBin' => ∃ₛ a, ∃ₛ rwSrc', ⌜R_val a b ∧ R_rw rwSrc' rwBin'⌝ ∗ Q0 a rwSrc') trBin := by
  obtain ⟨F, recombine, _, hsplit, hrec⟩ := hEF.decompose rw0 rwBin hR
  obtain ⟨specBin, hcallBin, hpreMap, hpostMap⟩ := hcallee spec hcall
  refine .call hcallBin (R := R ∗ F) (rwOf := fun rv => recombine (rwOf rv)) (pOf := pOf)
    ?_ ?_ ?_
  · have h1 : rwRegionsOwn rwBin ∗ regionsOwn roBin ∗ P0 ⊢
        (rwRegionsOwn rw0 ∗ regionsOwn roSrc ∗ P0) ∗ F :=
      calc rwRegionsOwn rwBin ∗ regionsOwn roBin ∗ P0
        _ ⊢ (rwRegionsOwn rwBin ∗ regionsOwn roBin) ∗ P0 := by sep_perm
        _ ⊢ ((rwRegionsOwn rw0 ∗ regionsOwn roSrc) ∗ F) ∗ P0 := sepConj_mono hsplit Entails.rfl
        _ ⊢ (rwRegionsOwn rw0 ∗ regionsOwn roSrc ∗ P0) ∗ F := by sep_perm
    have h2 : (rwRegionsOwn rw0 ∗ regionsOwn roSrc ∗ P0) ∗ F ⊢
        |==> ((spec.pre argsSrc ∗ R) ∗ F) :=
      Entails.trans (sepConj_mono hpre Entails.rfl) (bupd_frame_r _ _)
    have h3 : (spec.pre argsSrc ∗ R) ∗ F ⊢ |==> (specBin.pre argsBin ∗ (R ∗ F)) :=
      calc (spec.pre argsSrc ∗ R) ∗ F
        _ ⊢ spec.pre argsSrc ∗ (R ∗ F) := by sep_perm
        _ ⊢ (|==> specBin.pre argsBin) ∗ (R ∗ F) := sepConj_mono hpreMap Entails.rfl
        _ ⊢ |==> (specBin.pre argsBin ∗ (R ∗ F)) := bupd_frame_r _ _
    exact goal_bupd_trans _ _ _ (Entails.trans h1 h2) h3
  · intro rv hlen hall
    have h1 : specBin.post argsBin rv ∗ (R ∗ F) ⊢ |==> ((spec.post argsSrc rv ∗ R) ∗ F) :=
      Entails.trans (sepConj_mono (hpostMap rv ⟨hlen, hall⟩) Entails.rfl)
        (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm)))
    have h2 : (spec.post argsSrc rv ∗ R) ∗ F ⊢
        |==> ((rwRegionsOwn (rwOf rv) ∗ regionsOwn roSrc ∗ pOf rv) ∗ F) :=
      Entails.trans (sepConj_mono (hpost rv hlen hall) Entails.rfl) (bupd_frame_r _ _)
    have h3 : (rwRegionsOwn (rwOf rv) ∗ regionsOwn roSrc ∗ pOf rv) ∗ F ⊢
        rwRegionsOwn (recombine (rwOf rv)) ∗ regionsOwn roBin ∗ pOf rv :=
      calc (rwRegionsOwn (rwOf rv) ∗ regionsOwn roSrc ∗ pOf rv) ∗ F
        _ ⊢ ((rwRegionsOwn (rwOf rv) ∗ regionsOwn roSrc) ∗ F) ∗ pOf rv := by sep_perm
        _ ⊢ (rwRegionsOwn (recombine (rwOf rv)) ∗ regionsOwn roBin) ∗ pOf rv :=
            sepConj_mono (hrec (rwOf rv)).2 Entails.rfl
        _ ⊢ rwRegionsOwn (recombine (rwOf rv)) ∗ regionsOwn roBin ∗ pOf rv := by sep_perm
    exact goal_bupd_trans _ _ _ h1 (Entails.trans h2 (bupd_mono h3))
  · intro rv hlen hall
    exact hk rv ⟨hlen, hall⟩ tpSrc tpBin trSrc trBin (rwOf rv) (recombine (rwOf rv))
      (pOf rv) Q0 (hrec (rwOf rv)).1 hTail (hkSrc rv hlen hall)

/-- Direct-call congruence across different `CalleeEnv`s, `SymId`s, argument lists, and
    `EnvRelFrame`-compatible region relations (automatically framing `F` across the call and
    dropping unreachable ill-typed `rv` arms via `WellTypedRetVals`). -/
theorem MProgSimEnv.call_map {α β : Type}
    {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {R_rw : List RWRegion → List RWRegion → Prop} {R_val : α → β → Prop}
    (hEF : EnvRelFrame roSrc roBin R_rw)
    {symSrc symBin : SymId} {argsSrc argsBin : List Val} {rc : Nat}
    {kSrc : List Val → MProg α} {kBin : List Val → MProg β}
    (hcallee : ∀ spec, cSrc.hasCall symSrc spec →
      ∃ specBin, cBin.hasCall symBin specBin ∧
        (spec.pre argsSrc ⊢ |==> specBin.pre argsBin) ∧
        (∀ rv, WellTypedRetVals rc rv → specBin.post argsBin rv ⊢ |==> spec.post argsSrc rv))
    (hk : ∀ rv, WellTypedRetVals rc rv →
      MProgSimEnv cSrc cBin roSrc roBin R_rw R_val (kSrc rv) (kBin rv)) :
    MProgSimEnv cSrc cBin roSrc roBin R_rw R_val
      (.call symSrc argsSrc rc kSrc) (.call symBin argsBin rc kBin) := by
  intro tpSrc tpBin trSrc trBin rwSrc rwBin P Q hR hTail hsrc
  generalize hp : (MProg.call symSrc argsSrc rc kSrc : MProg α) = p0 at hsrc
  induction hsrc with
  | call hcall hpre hpost hkSrc _ =>
      cases hp
      exact call_map_step hEF hR hTail hcallee hk hcall hpre hpost hkSrc
  | bupd_frame hu _ ih => exact .bupd_frame hu (ih hR hp)
  | pure_left _ ih => exact .pure_left fun hφ => ih hφ hR hp
  | exists_left _ ih => exact .exists_left fun x => ih x hR hp
  | materialize_uninit addr len _ ih =>
      exact .materialize_uninit addr len fun bs hbs => ih bs hbs hR hp
  | _ => cases hp

/-- Direct-call congruence when `symSrc` and `symBin` share the exact same `IRCallSpec` and arguments. -/
theorem MProgSimEnv.call_map_same_spec {α β : Type}
    {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {R_rw : List RWRegion → List RWRegion → Prop} {R_val : α → β → Prop}
    (hEF : EnvRelFrame roSrc roBin R_rw)
    {symSrc symBin : SymId} {args : List Val} {rc : Nat}
    {kSrc : List Val → MProg α} {kBin : List Val → MProg β}
    (hcallee : ∀ spec, cSrc.hasCall symSrc spec → cBin.hasCall symBin spec)
    (hk : ∀ rv, WellTypedRetVals rc rv →
      MProgSimEnv cSrc cBin roSrc roBin R_rw R_val (kSrc rv) (kBin rv)) :
    MProgSimEnv cSrc cBin roSrc roBin R_rw R_val
      (.call symSrc args rc kSrc) (.call symBin args rc kBin) :=
  MProgSimEnv.call_map hEF
    (fun spec hs => ⟨spec, hcallee spec hs, bupd_intro _, fun _ _ => bupd_intro _⟩) hk

/-- Typed 0-return `doCall0` `SymId`-remapping congruence. -/
theorem MProgSimEnv.doCall0_map {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {R_rw : List RWRegion → List RWRegion → Prop}
    (hEF : EnvRelFrame roSrc roBin R_rw)
    {symSrc symBin : SymId} {args : List Val}
    (hcallee : ∀ spec, cSrc.hasCall symSrc spec → cBin.hasCall symBin spec) :
    MProgSimEnv cSrc cBin roSrc roBin R_rw Eq (doCall0 symSrc args) (doCall0 symBin args) :=
  MProgSimEnv.call_map_same_spec hEF hcallee (fun _ _ => MProgSimEnv.ret rfl)

/-- Typed 1-return `doCall1` `SymId`-remapping congruence. -/
theorem MProgSimEnv.doCall1_map {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {R_rw : List RWRegion → List RWRegion → Prop}
    (hEF : EnvRelFrame roSrc roBin R_rw)
    {symSrc symBin : SymId} {args : List Val}
    (hcallee : ∀ spec, cSrc.hasCall symSrc spec → cBin.hasCall symBin spec) :
    MProgSimEnv cSrc cBin roSrc roBin R_rw Eq (doCall1 symSrc args) (doCall1 symBin args) := by
  refine MProgSimEnv.call_map_same_spec hEF hcallee fun rv ⟨hlen, hall⟩ => ?_
  rcases rv with _ | ⟨v0, _ | _⟩ <;> simp at hlen
  rcases hall v0 (by simp) with ⟨r0, rfl⟩
  exact MProgSimEnv.ret rfl

/-- Typed 2-return `doCall2` `SymId`-remapping congruence. -/
theorem MProgSimEnv.doCall2_map {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {R_rw : List RWRegion → List RWRegion → Prop}
    (hEF : EnvRelFrame roSrc roBin R_rw)
    {symSrc symBin : SymId} {args : List Val}
    (hcallee : ∀ spec, cSrc.hasCall symSrc spec → cBin.hasCall symBin spec) :
    MProgSimEnv cSrc cBin roSrc roBin R_rw Eq (doCall2 symSrc args) (doCall2 symBin args) := by
  refine MProgSimEnv.call_map_same_spec hEF hcallee fun rv ⟨hlen, hall⟩ => ?_
  rcases rv with _ | ⟨v0, _ | ⟨v1, _ | _⟩⟩ <;> simp at hlen
  rcases hall v0 (by simp) with ⟨r0, rfl⟩
  rcases hall v1 (by simp) with ⟨r1, rfl⟩
  exact MProgSimEnv.ret rfl

private theorem tailCall_map_step {α β : Type}
    {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {tpSrc tpBin : List Val → SepProp} {trSrc trBin : Option SepProp}
    {R_rw : List RWRegion → List RWRegion → Prop} {R_val : α → β → Prop}
    {symSrc symBin : SymId} {argsSrc argsBin : List Val}
    {rw0 rwBin : List RWRegion} {P0 : SepProp} {Q0 : α → List RWRegion → SepProp}
    {spec : IRCallSpec} {R : SepProp}
    (hEF : EnvRelFrame roSrc roBin R_rw)
    (hR : R_rw rw0 rwBin)
    (hTail : TailRel tpSrc tpBin trSrc trBin)
    (hcallee : ∀ spec, cSrc.hasCall symSrc spec →
      ∃ specBin, cBin.hasCall symBin specBin ∧
        (spec.pre argsSrc ⊢ |==> specBin.pre argsBin) ∧
        (∀ rv, specBin.post argsBin rv ⊢ spec.post argsSrc rv))
    (hcall : cSrc.hasCall symSrc spec)
    (hpre : rwRegionsOwn rw0 ∗ regionsOwn roSrc ∗ P0 ⊢ |==> tailPreWith (spec.pre argsSrc) R trSrc)
    (hret : ∀ rv : List Val, spec.post argsSrc rv ∗ R ⊢ tpSrc rv) :
    MProgOkF cBin roBin tpBin (.tailCall symBin argsBin) rwBin P0
      (fun b rwBin' => ∃ₛ a, ∃ₛ rwSrc', ⌜R_val a b ∧ R_rw rwSrc' rwBin'⌝ ∗ Q0 a rwSrc') trBin := by
  obtain ⟨F, _, _, hsplit, _⟩ := hEF.decompose rw0 rwBin hR
  obtain ⟨specBin, hcallBin, hpreMap, hpostMap⟩ := hcallee spec hcall
  refine .tailCall hcallBin (R := R) ?_ ?_
  · have h1 : rwRegionsOwn rwBin ∗ regionsOwn roBin ∗ P0 ⊢
        rwRegionsOwn rw0 ∗ regionsOwn roSrc ∗ P0 :=
      calc rwRegionsOwn rwBin ∗ regionsOwn roBin ∗ P0
        _ ⊢ (rwRegionsOwn rwBin ∗ regionsOwn roBin) ∗ P0 := by sep_perm
        _ ⊢ ((rwRegionsOwn rw0 ∗ regionsOwn roSrc) ∗ F) ∗ P0 := sepConj_mono hsplit Entails.rfl
        _ ⊢ (rwRegionsOwn rw0 ∗ regionsOwn roSrc ∗ P0) ∗ F := by sep_perm
        _ ⊢ rwRegionsOwn rw0 ∗ regionsOwn roSrc ∗ P0 := sepConj_elim_left _ _
    have h2 : tailPreWith (spec.pre argsSrc) R trSrc ⊢
        |==> tailPreWith (specBin.pre argsBin) R trSrc := by
      cases trSrc with
      | none =>
          simp only [tailPreWith]
          exact Entails.trans (sepConj_mono hpreMap Entails.rfl) (bupd_frame_r _ _)
      | some rec =>
          simp only [tailPreWith]
          exact Entails.trans (sepConj_mono hpreMap Entails.rfl) (bupd_frame_r _ _)
    exact goal_bupd_trans _ _ _ (Entails.trans h1 hpre)
      (goal_bupd_trans _ _ _ h2 (hTail.2 _ _))
  · intro rv
    exact Entails.trans (sepConj_mono (hpostMap rv) Entails.rfl)
      (Entails.trans (hret rv) (hTail.1 rv))

/-- Tail-call congruence across different `CalleeEnv`s, `SymId`s, and `EnvRelFrame`-compatible regions. -/
theorem MProgSimEnv.tailCall_map {α β : Type}
    {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {R_rw : List RWRegion → List RWRegion → Prop} {R_val : α → β → Prop}
    (hEF : EnvRelFrame roSrc roBin R_rw)
    {symSrc symBin : SymId} {argsSrc argsBin : List Val}
    (hcallee : ∀ spec, cSrc.hasCall symSrc spec →
      ∃ specBin, cBin.hasCall symBin specBin ∧
        (spec.pre argsSrc ⊢ |==> specBin.pre argsBin) ∧
        (∀ rv, specBin.post argsBin rv ⊢ spec.post argsSrc rv)) :
    MProgSimEnv cSrc cBin roSrc roBin R_rw R_val
      (.tailCall symSrc argsSrc) (.tailCall symBin argsBin) := by
  intro tpSrc tpBin trSrc trBin rwSrc rwBin P Q hR hTail hsrc
  generalize hp : (MProg.tailCall symSrc argsSrc : MProg α) = p0 at hsrc
  induction hsrc with
  | tailCall hcall hpre hret =>
      cases hp
      exact tailCall_map_step hEF hR hTail hcallee hcall hpre hret
  | bupd_frame hu _ ih => exact .bupd_frame hu (ih hR hp)
  | pure_left _ ih => exact .pure_left fun hφ => ih hφ hR hp
  | exists_left _ ih => exact .exists_left fun x => ih x hR hp
  | materialize_uninit addr len _ ih =>
      exact .materialize_uninit addr len fun bs hbs => ih bs hbs hR hp
  | _ => cases hp

private theorem callNoRet_map_step {α β : Type}
    {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {tpBin : List Val → SepProp} {trBin : Option SepProp}
    {R_rw : List RWRegion → List RWRegion → Prop} {R_val : α → β → Prop}
    {symSrc symBin : SymId} {argsSrc argsBin : List Val}
    {rw0 rwBin : List RWRegion} {P0 : SepProp} {Q0 : α → List RWRegion → SepProp}
    {spec : IRCallSpec} {R : SepProp}
    (hEF : EnvRelFrame roSrc roBin R_rw)
    (hR : R_rw rw0 rwBin)
    (hcallee : ∀ spec, cSrc.hasCall symSrc spec →
      ∃ specBin, cBin.hasCall symBin specBin ∧
        (spec.pre argsSrc ⊢ |==> specBin.pre argsBin) ∧
        (∀ rv, specBin.post argsBin rv ⊢ ⌜False⌝))
    (hcall : cSrc.hasCall symSrc spec)
    (hpre : rwRegionsOwn rw0 ∗ regionsOwn roSrc ∗ P0 ⊢ |==> (spec.pre argsSrc ∗ R)) :
    MProgOkF cBin roBin tpBin (.callNoRet symBin argsBin) rwBin P0
      (fun b rwBin' => ∃ₛ a, ∃ₛ rwSrc', ⌜R_val a b ∧ R_rw rwSrc' rwBin'⌝ ∗ Q0 a rwSrc') trBin := by
  obtain ⟨F, _, _, hsplit, _⟩ := hEF.decompose rw0 rwBin hR
  obtain ⟨specBin, hcallBin, hpreMap, hfalseBin⟩ := hcallee spec hcall
  refine .callNoRet hcallBin (R := R) ?_ hfalseBin
  have h1 : rwRegionsOwn rwBin ∗ regionsOwn roBin ∗ P0 ⊢
      rwRegionsOwn rw0 ∗ regionsOwn roSrc ∗ P0 :=
    calc rwRegionsOwn rwBin ∗ regionsOwn roBin ∗ P0
      _ ⊢ (rwRegionsOwn rwBin ∗ regionsOwn roBin) ∗ P0 := by sep_perm
      _ ⊢ ((rwRegionsOwn rw0 ∗ regionsOwn roSrc) ∗ F) ∗ P0 := sepConj_mono hsplit Entails.rfl
      _ ⊢ (rwRegionsOwn rw0 ∗ regionsOwn roSrc ∗ P0) ∗ F := by sep_perm
      _ ⊢ rwRegionsOwn rw0 ∗ regionsOwn roSrc ∗ P0 := sepConj_elim_left _ _
  have h2 : spec.pre argsSrc ∗ R ⊢ |==> (specBin.pre argsBin ∗ R) :=
    Entails.trans (sepConj_mono hpreMap Entails.rfl) (bupd_frame_r _ _)
  exact goal_bupd_trans _ _ _ (Entails.trans h1 hpre) h2

/-- Noreturn-call congruence (e.g. panic/abort stubs with shifted `SymId`s). -/
theorem MProgSimEnv.callNoRet_map {α β : Type}
    {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {R_rw : List RWRegion → List RWRegion → Prop} {R_val : α → β → Prop}
    (hEF : EnvRelFrame roSrc roBin R_rw)
    {symSrc symBin : SymId} {argsSrc argsBin : List Val}
    (hcallee : ∀ spec, cSrc.hasCall symSrc spec →
      ∃ specBin, cBin.hasCall symBin specBin ∧
        (spec.pre argsSrc ⊢ |==> specBin.pre argsBin) ∧
        (∀ rv, specBin.post argsBin rv ⊢ ⌜False⌝)) :
    MProgSimEnv cSrc cBin roSrc roBin R_rw R_val
      (.callNoRet symSrc argsSrc) (.callNoRet symBin argsBin) := by
  intro tpSrc tpBin trSrc trBin rwSrc rwBin P Q hR _ hsrc
  generalize hp : (MProg.callNoRet symSrc argsSrc : MProg α) = p0 at hsrc
  induction hsrc with
  | callNoRet hcall hpre _ =>
      cases hp
      exact callNoRet_map_step hEF hR hcallee hcall hpre
  | bupd_frame hu _ ih => exact .bupd_frame hu (ih hR hp)
  | pure_left _ ih => exact .pure_left fun hφ => ih hφ hR hp
  | exists_left _ ih => exact .exists_left fun x => ih x hR hp
  | materialize_uninit addr len _ ih =>
      exact .materialize_uninit addr len fun bs hbs => ih bs hbs hR hp
  | _ => cases hp

/-! ### Outlining (`call_right_spec`) & Inlining (`call_left_spec`) -/

/-- Outlining simulation (`call_right_spec`): simulates a multi-step call-free inline `MProg`
    prefix `pInline` on the source side (e.g., `-O2` inline byte-store loop zeroing a buffer)
    by a single callee invocation `.call symBin argsBin rc kBin` on the target side (e.g.,
    `-Os` `memset(ptr, 0, n)` or `copy_from_slice_impl`), given `specBin` in `calleesBin`.
    Requires ZERO `EnvRelFrame`! -/
theorem MProgSimEnv.call_right_spec {α β γ : Type}
    {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {R_rw : List RWRegion → List RWRegion → Prop} {R_val : β → γ → Prop}
    {pInline : MProg α} {kSrc : α → MProg β}
    {symBin : SymId} {argsBin : List Val} {rc : Nat} {kBin : List Val → MProg γ}
    {specBin : IRCallSpec} {PostVal : α → List Val → Prop}
    (hcallBin : cBin.hasCall symBin specBin)
    (hstep : ∀ rwSrc rwBin, R_rw rwSrc rwBin →
      ∃ (a : α) (rwSrc' : List RWRegion) (R_keep : SepProp) (rwBinOf : List Val → List RWRegion),
        evalMProgPure (sepRegionsToMem roSrc) pInline rwSrc = some (a, rwSrc') ∧
        (rwRegionsOwn rwBin ∗ regionsOwn roBin ⊢ |==> (specBin.pre argsBin ∗ R_keep)) ∧
        (∀ rv, WellTypedRetVals rc rv →
          (specBin.post argsBin rv ∗ R_keep ⊢
            |==> (rwRegionsOwn (rwBinOf rv) ∗ regionsOwn roBin ∗ ⌜PostVal a rv⌝)) ∧
          (PostVal a rv → R_rw rwSrc' (rwBinOf rv))))
    (hk : ∀ a rv, WellTypedRetVals rc rv → PostVal a rv →
      MProgSimEnv cSrc cBin roSrc roBin R_rw R_val (kSrc a) (kBin rv)) :
    MProgSimEnv cSrc cBin roSrc roBin R_rw R_val
      (pInline.bind kSrc) (.call symBin argsBin rc kBin) := by
  intro tpSrc tpBin trSrc trBin rwSrc rwBin P Q hR hTail hsrc
  obtain ⟨a, rwSrc', R_keep, rwBinOf, heval, hpreBin, hpostBin⟩ := hstep rwSrc rwBin hR
  refine mprogOkF_evalMProgPure_inv_aux hsrc pInline kSrc a rwSrc'
    (.call symBin argsBin rc kBin) rwBin _ rfl heval ?_
  intro P0 hkSrc
  refine .call hcallBin (R := R_keep ∗ P0) (rwOf := rwBinOf)
    (pOf := fun rv => ⌜PostVal a rv⌝ ∗ P0) ?_ ?_ ?_
  · exact Entails.trans (by sep_perm)
      (Entails.trans (sepConj_mono hpreBin Entails.rfl)
        (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm))))
  · intro rv hlen hall
    have hp := (hpostBin rv ⟨hlen, hall⟩).1
    exact Entails.trans (by sep_perm)
      (Entails.trans (sepConj_mono hp Entails.rfl)
        (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm))))
  · intro rv hlen hall
    refine .pure_left fun hpv => ?_
    have hR' := (hpostBin rv ⟨hlen, hall⟩).2 hpv
    exact hk a rv ⟨hlen, hall⟩ hpv tpSrc tpBin trSrc trBin rwSrc' (rwBinOf rv) P0 Q hR' hTail hkSrc

/-- Convenience specialization of `call_right_spec` for a 1-return target call (`doCall1`),
    e.g. `memset(ptr, 0, n)` returning `ptr`. -/
theorem MProgSimEnv.call_right_doCall1_spec {α β γ : Type}
    {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {R_rw : List RWRegion → List RWRegion → Prop} {R_val : β → γ → Prop}
    {pInline : MProg α} {kSrc : α → MProg β}
    {symBin : SymId} {argsBin : List Val} {kBin : BitVec 64 → MProg γ}
    {specBin : IRCallSpec} {PostVal : α → BitVec 64 → Prop}
    (hcallBin : cBin.hasCall symBin specBin)
    (hstep : ∀ rwSrc rwBin, R_rw rwSrc rwBin →
      ∃ (a : α) (rwSrc' : List RWRegion) (R_keep : SepProp) (rwBinOf : BitVec 64 → List RWRegion),
        evalMProgPure (sepRegionsToMem roSrc) pInline rwSrc = some (a, rwSrc') ∧
        (rwRegionsOwn rwBin ∗ regionsOwn roBin ⊢ |==> (specBin.pre argsBin ∗ R_keep)) ∧
        (∀ r0 : BitVec 64,
          (specBin.post argsBin [.i64 r0] ∗ R_keep ⊢
            |==> (rwRegionsOwn (rwBinOf r0) ∗ regionsOwn roBin ∗ ⌜PostVal a r0⌝)) ∧
          (PostVal a r0 → R_rw rwSrc' (rwBinOf r0))))
    (hk : ∀ a r0, PostVal a r0 →
      MProgSimEnv cSrc cBin roSrc roBin R_rw R_val (kSrc a) (kBin r0)) :
    MProgSimEnv cSrc cBin roSrc roBin R_rw R_val
      (pInline.bind kSrc) ((doCall1 symBin argsBin).bind kBin) := by
  simp only [doCall1, MProg.call_bind]
  refine MProgSimEnv.call_right_spec
    (PostVal := fun a rv => match rv with | [.i64 r0] => PostVal a r0 | _ => False)
    hcallBin ?_ ?_
  · intro rwSrc rwBin hR
    obtain ⟨a, rwSrc', R_keep, rwBinOf, heval, hpre, hpost⟩ := hstep rwSrc rwBin hR
    refine ⟨a, rwSrc', R_keep, (fun rv => match rv with | [.i64 r0] => rwBinOf r0 | _ => rwBin),
      heval, hpre, ?_⟩
    intro rv ⟨hlen, hall⟩
    rcases rv with _ | ⟨v0, _ | _⟩ <;> simp at hlen
    rcases hall v0 (by simp) with ⟨r0, rfl⟩
    exact hpost r0
  · intro a rv ⟨hlen, hall⟩ hpv
    rcases rv with _ | ⟨v0, _ | _⟩ <;> simp at hlen
    rcases hall v0 (by simp) with ⟨r0, rfl⟩
    simp only [MProg.ret_bind]
    exact hk a r0 hpv

/-- Convenience specialization of `call_right_spec` for a 0-return target call (`doCall0`). -/
theorem MProgSimEnv.call_right_doCall0_spec {α β γ : Type}
    {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {R_rw : List RWRegion → List RWRegion → Prop} {R_val : β → γ → Prop}
    {pInline : MProg α} {kSrc : α → MProg β}
    {symBin : SymId} {argsBin : List Val} {kBin : Unit → MProg γ}
    {specBin : IRCallSpec}
    (hcallBin : cBin.hasCall symBin specBin)
    (hstep : ∀ rwSrc rwBin, R_rw rwSrc rwBin →
      ∃ (a : α) (rwSrc' rwBin' : List RWRegion) (R_keep : SepProp),
        evalMProgPure (sepRegionsToMem roSrc) pInline rwSrc = some (a, rwSrc') ∧
        (rwRegionsOwn rwBin ∗ regionsOwn roBin ⊢ |==> (specBin.pre argsBin ∗ R_keep)) ∧
        (specBin.post argsBin [] ∗ R_keep ⊢ |==> (rwRegionsOwn rwBin' ∗ regionsOwn roBin)) ∧
        R_rw rwSrc' rwBin')
    (hk : ∀ a, MProgSimEnv cSrc cBin roSrc roBin R_rw R_val (kSrc a) (kBin ())) :
    MProgSimEnv cSrc cBin roSrc roBin R_rw R_val
      (pInline.bind kSrc) ((doCall0 symBin argsBin).bind kBin) := by
  simp only [doCall0, MProg.call_bind, MProg.ret_bind]
  refine MProgSimEnv.call_right_spec (PostVal := fun _ _ => True) hcallBin ?_ (fun a _ _ _ => hk a)
  intro rwSrc rwBin hR
  obtain ⟨a, rwSrc', rwBin', R_keep, heval, hpre, hpost, hR'⟩ := hstep rwSrc rwBin hR
  refine ⟨a, rwSrc', R_keep, (fun _ => rwBin'), heval, hpre, ?_⟩
  intro rv ⟨hlen, _⟩
  cases rv with
  | nil =>
      refine ⟨Entails.trans hpost (bupd_mono ?_), fun _ => hR'⟩
      have hp : rwRegionsOwn rwBin' ∗ regionsOwn roBin ⊢
          rwRegionsOwn rwBin' ∗ regionsOwn roBin ∗ (⌜True⌝ : SepProp) := by
        rw [pure_true, sepConj_emp]; exact Entails.rfl
      exact hp
  | cons _ _ => simp at hlen

/-- Inlining simulation (`call_left_spec`): simulates an explicit source call `.call symSrc argsSrc
    rc kSrc` by an arbitrary inlined target body `bodyBin.bind kBin` (generalizing
    `sim_inline_callee` to distinct environments, region layouts, and return types). -/
theorem MProgSimEnv.call_left_spec {α β γ : Type}
    {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {R_rw : List RWRegion → List RWRegion → Prop}
    {R_val : α → β → Prop} {R_ret : List Val → γ → Prop}
    (hEF : EnvRelFrame roSrc roBin R_rw)
    {symSrc : SymId} {argsSrc : List Val} {rc : Nat}
    {kSrc : List Val → MProg α}
    {bodyBin : MProg γ} {kBin : γ → MProg β}
    (hbody : ∀ (spec : IRCallSpec) (rwSrc rwBin : List RWRegion) (P R F : SepProp)
      (recombine : List RWRegion → List RWRegion)
      (rwOf : List Val → List RWRegion) (pOf : List Val → SepProp),
      R_rw rwSrc rwBin →
      cSrc.hasCall symSrc spec →
      (rwRegionsOwn rwBin ∗ regionsOwn roBin ⊢ (rwRegionsOwn rwSrc ∗ regionsOwn roSrc) ∗ F) →
      (∀ rwSrc', R_rw rwSrc' (recombine rwSrc') ∧
        ((rwRegionsOwn rwSrc' ∗ regionsOwn roSrc) ∗ F ⊢
          rwRegionsOwn (recombine rwSrc') ∗ regionsOwn roBin)) →
      (rwRegionsOwn rwSrc ∗ regionsOwn roSrc ∗ P ⊢ |==> (spec.pre argsSrc ∗ R)) →
      (∀ rv, WellTypedRetVals rc rv →
        spec.post argsSrc rv ∗ R ⊢ |==> (rwRegionsOwn (rwOf rv) ∗ regionsOwn roSrc ∗ pOf rv)) →
      MProgOkF cBin roBin (fun _ => ⌜False⌝) bodyBin rwBin P
        (fun g rwBin' =>
          ∃ₛ rv, ⌜WellTypedRetVals rc rv ∧ R_ret rv g ∧ rwBin' = recombine (rwOf rv)⌝ ∗ pOf rv)
        (some ⌜False⌝))
    (hk : ∀ rv g, WellTypedRetVals rc rv → R_ret rv g →
      MProgSimEnv cSrc cBin roSrc roBin R_rw R_val (kSrc rv) (kBin g)) :
    MProgSimEnv cSrc cBin roSrc roBin R_rw R_val
      (.call symSrc argsSrc rc kSrc) (bodyBin.bind kBin) := by
  intro tpSrc tpBin trSrc trBin rwSrc rwBin P Q hR hTail hsrc
  generalize hp : (MProg.call symSrc argsSrc rc kSrc : MProg α) = p0 at hsrc
  induction hsrc with
  | call hcall hpre hpost hkSrc _ =>
      cases hp
      obtain ⟨F, recombine, _, hsplit, hrec⟩ := hEF.decompose _ rwBin hR
      have hbd := MProgOkF.noTail_weaken (tailPost := tpBin) (tailReclaim := trBin)
        (hbody _ _ rwBin _ _ F recombine _ _ hR hcall hsplit hrec hpre
          (fun rv ⟨hl, ha⟩ => hpost rv hl ha))
      refine MProgOkF.bind hbd ?_
      intro g rwBin'
      refine .exists_left fun rv => .pure_left fun ⟨hwt, hret, hrwEq⟩ => ?_
      subst hrwEq
      exact hk rv g hwt hret tpSrc tpBin trSrc trBin _ (recombine _) _ _
        (hrec _).1 hTail (hkSrc rv hwt.1 hwt.2)
  | bupd_frame hu _ ih => exact .bupd_frame hu (ih hR hp)
  | pure_left _ ih => exact .pure_left fun hφ => ih hφ hR hp
  | exists_left _ ih => exact .exists_left fun x => ih x hR hp
  | materialize_uninit addr len _ ih =>
      exact .materialize_uninit addr len fun bs hbs => ih bs hbs hR hp
  | _ => cases hp

/-! ## 4. Relational Loop Simulation (`sim_whileStepM_rel`, `sim_whileStepM_rel_fuel`) -/

/-- Arbitrary-trip-count relational simulation for `whileStepM` with fuel monotonicity (`f1 ≤ f2`),
    supporting distinct callee environments, distinct `ro` tables, arbitrary `R_rw`, arbitrary
    loop-state relation `R_st : σ₁ → σ₂ → Prop` (permuted tuples, canonical struct vs tuple,
    different arities), and arbitrary exit relation `R_exit : ρ₁ → ρ₂ → Prop`. -/
theorem sim_whileStepM_rel_fuel {σ₁ σ₂ ρ₁ ρ₂ : Type}
    {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {R_rw : List RWRegion → List RWRegion → Prop}
    (R_st : σ₁ → σ₂ → Prop)
    (R_exit : ρ₁ → ρ₂ → Prop)
    (stepSrc : σ₁ → MProg (VDec.High.LoopStep σ₁ ρ₁))
    (stepBin : σ₂ → MProg (VDec.High.LoopStep σ₂ ρ₂))
    (hstep : ∀ s₁ s₂, R_st s₁ s₂ →
      MProgSimEnv cSrc cBin roSrc roBin R_rw
        (fun r₁ r₂ =>
          match r₁, r₂ with
          | .cont s₁', .cont s₂' => R_st s₁' s₂'
          | .done e₁, .done e₂ => R_exit e₁ e₂
          | _, _ => False)
        (stepSrc s₁) (stepBin s₂)) :
    ∀ {f1 f2 : Nat} (_hle : f1 ≤ f2) {s₁ : σ₁} {s₂ : σ₂},
      R_st s₁ s₂ →
      MProgSimEnv cSrc cBin roSrc roBin R_rw R_exit
        (whileStepM stepSrc f1 s₁) (whileStepM stepBin f2 s₂)
  | 0, f2, _, _, s₂, _ => MProgSimEnv.fail_left _ _ _ _ _ _ (whileStepM stepBin f2 s₂)
  | _ + 1, 0, hle, _, _, _ => by omega
  | f1 + 1, f2 + 1, hle, s₁, s₂, hrel => by
      simp only [whileStepM_succ]
      refine MProgSimEnv.bind (hstep s₁ s₂ hrel) ?_
      intro r₁ r₂ hr
      cases r₁ <;> cases r₂
      · exact sim_whileStepM_rel_fuel R_st R_exit stepSrc stepBin hstep
          (Nat.le_of_succ_le_succ hle) hr
      · exact False.elim hr
      · exact False.elim hr
      · exact MProgSimEnv.ret hr

/-- Equal-fuel specialization of `sim_whileStepM_rel_fuel`. -/
theorem sim_whileStepM_rel {σ₁ σ₂ ρ₁ ρ₂ : Type}
    {cSrc cBin : CalleeEnv} {roSrc roBin : List SepRegion}
    {R_rw : List RWRegion → List RWRegion → Prop}
    (R_st : σ₁ → σ₂ → Prop)
    (R_exit : ρ₁ → ρ₂ → Prop)
    (stepSrc : σ₁ → MProg (VDec.High.LoopStep σ₁ ρ₁))
    (stepBin : σ₂ → MProg (VDec.High.LoopStep σ₂ ρ₂))
    (hstep : ∀ s₁ s₂, R_st s₁ s₂ →
      MProgSimEnv cSrc cBin roSrc roBin R_rw
        (fun r₁ r₂ =>
          match r₁, r₂ with
          | .cont s₁', .cont s₂' => R_st s₁' s₂'
          | .done e₁, .done e₂ => R_exit e₁ e₂
          | _, _ => False)
        (stepSrc s₁) (stepBin s₂))
    {fuel : Nat} {s₁ : σ₁} {s₂ : σ₂} (hrel : R_st s₁ s₂) :
    MProgSimEnv cSrc cBin roSrc roBin R_rw R_exit
      (whileStepM stepSrc fuel s₁) (whileStepM stepBin fuel s₂) :=
  sim_whileStepM_rel_fuel R_st R_exit stepSrc stepBin hstep (Nat.le_refl fuel) hrel

/-! ## 5. Alloca-Layout Region Relations (`AllocaSplitMerge`, `AllocaMergeSplit`, `AllocaPrefixRel`) -/

private theorem allocaRegionsMatchFrom_le_len' {ab : AllocaId → BitVec 64} :
    ∀ (al : List Nat) (idx : Nat) (rw : List RWRegion),
      AllocaRegionsMatchFrom ab al idx rw → al.length ≤ rw.length
  | [], _, _, _ => Nat.zero_le _
  | _ :: _, _, [], hm => False.elim hm
  | _ :: rest, idx, _ :: rws, ⟨_, _, hrest⟩ => by
      have := allocaRegionsMatchFrom_le_len' rest (idx + 1) rws hrest
      simp only [List.length_cons]; omega

private theorem allocaRegionsMatchFrom_replace_tail' {ab : AllocaId → BitVec 64} :
    ∀ (al : List Nat) (idx : Nat) (p t1 t2 : List RWRegion),
      p.length = al.length →
      AllocaRegionsMatchFrom ab al idx (p ++ t1) →
      AllocaRegionsMatchFrom ab al idx (p ++ t2)
  | [], _, _, _, _, _, _ => trivial
  | _ :: _, _, [], _, _, hlen, _ => by simp at hlen
  | _ :: rest, idx, _ :: ps, t1, t2, hlen, ⟨hb, hl, hrest⟩ =>
      ⟨hb, hl, allocaRegionsMatchFrom_replace_tail' rest (idx + 1) ps t1 t2
        (by simp at hlen; omega) hrest⟩

/-- Leading escaped stack `allocas` on the target side (`rwBin = allocaPrefix ++ rwSrc`). -/
@[expose] def AllocaPrefixRel (ab : AllocaId → BitVec 64) (allocas : List Nat)
    (rwSrc rwBin : List RWRegion) : Prop :=
  AllocaRegionsMatch ab allocas rwBin ∧ rwBin.drop allocas.length = rwSrc

theorem AllocaPrefixRel.envRelFrame (ro : List SepRegion)
    (ab : AllocaId → BitVec 64) (allocas : List Nat) :
    EnvRelFrame ro ro (AllocaPrefixRel ab allocas) := by
  refine ⟨fun rwSrc rwBin ⟨hMatch, hDrop⟩ => ?_⟩
  have hle : allocas.length ≤ rwBin.length := allocaRegionsMatchFrom_le_len' allocas 0 rwBin hMatch
  have hlenTake : (rwBin.take allocas.length).length = allocas.length := by
    simp [List.length_take, hle]
  have hsplit : rwBin = rwBin.take allocas.length ++ rwSrc := by
    rw [← hDrop, List.take_append_drop]
  refine ⟨rwRegionsOwn (rwBin.take allocas.length), (rwBin.take allocas.length ++ ·), hsplit.symm, ?_, ?_⟩
  · have h1 : rwRegionsOwn rwBin =
        rwRegionsOwn (rwBin.take allocas.length) ∗ rwRegionsOwn rwSrc := by
      rw [← rwRegionsOwn_append, ← hsplit]
    rw [h1]; sep_perm
  · intro rwSrc'
    refine ⟨⟨allocaRegionsMatchFrom_replace_tail' allocas 0 (rwBin.take allocas.length)
        rwSrc rwSrc' hlenTake (by rwa [← hsplit]), by simp [hlenTake]⟩, ?_⟩
    rw [rwRegionsOwn_append]; sep_perm

/-- Merge two adjacent head regions `(b0, obs0) :: (b0 + n0, obs1) :: rest` of sizes `n0`, `n1`
    into a single merged region `(b0, obs0 ++ obs1) :: rest` (identity on other shapes). -/
@[expose] def mergeHeadPair (b0 : BitVec 64) (n0 n1 : Nat) : List RWRegion → List RWRegion
  | (a0, obs0) :: (a1, obs1) :: rest =>
      if a0 = b0 ∧ a1 = b0 + BitVec.ofNat 64 n0 ∧ obs0.length = n0 ∧ obs1.length = n1 then
        (b0, obs0 ++ obs1) :: rest
      else
        (a0, obs0) :: (a1, obs1) :: rest
  | rw => rw

/-- Split a single head region `(b0, obs) :: rest` of size `n0 + n1` into two adjacent regions
    `(b0, obs.take n0) :: (b0 + n0, obs.drop n0) :: rest` (identity on other shapes). -/
@[expose] def splitHeadPair (b0 : BitVec 64) (n0 n1 : Nat) : List RWRegion → List RWRegion
  | (a0, obs) :: rest =>
      if a0 = b0 ∧ obs.length = n0 + n1 then
        (b0, obs.take n0) :: (b0 + BitVec.ofNat 64 n0, obs.drop n0) :: rest
      else
        (a0, obs) :: rest
  | rw => rw

/-- Alloca split-to-merge region relation: relates split `[n0, n1]` stack slots at
    `(b0, b0 + n0)` on the source side to a merged `[n0 + n1]` slot at `b0` on the target side. -/
@[expose] def AllocaSplitMergeRel (b0 : BitVec 64) (n0 n1 : Nat)
    (rwSrc rwBin : List RWRegion) : Prop :=
  rwBin = mergeHeadPair b0 n0 n1 rwSrc

/-- Alloca merge-to-split region relation: relates a merged `[n0 + n1]` slot at `b0` on the
    source side to split `[n0, n1]` slots at `(b0, b0 + n0)` on the target side. -/
@[expose] def AllocaMergeSplitRel (b0 : BitVec 64) (n0 n1 : Nat)
    (rwSrc rwBin : List RWRegion) : Prop :=
  rwBin = splitHeadPair b0 n0 n1 rwSrc

/-- Padded alloca split-to-merge region relation: relates split `[n0, n1]` slots at
    `(b0, b0 + (n0 + pad.length))` to a merged `[n0 + pad.length + n1]` slot containing `pad`
    between them. -/
@[expose] def mergeHeadPairPad (b0 : BitVec 64) (n0 n1 : Nat) (pad : List (Option (BitVec 8))) :
    List RWRegion → List RWRegion
  | (a0, obs0) :: (a1, obs1) :: rest =>
      if a0 = b0 ∧ a1 = b0 + BitVec.ofNat 64 (n0 + pad.length) ∧
          obs0.length = n0 ∧ obs1.length = n1 then
        (b0, obs0 ++ pad ++ obs1) :: rest
      else
        (b0 + BitVec.ofNat 64 n0, pad) :: (a0, obs0) :: (a1, obs1) :: rest
  | rw => (b0 + BitVec.ofNat 64 n0, pad) :: rw

@[expose] def AllocaSplitMergePadRel (b0 : BitVec 64) (n0 n1 : Nat)
    (pad : List (Option (BitVec 8))) (rwSrc rwBin : List RWRegion) : Prop :=
  rwBin = mergeHeadPairPad b0 n0 n1 pad rwSrc

theorem rwRegionsOwn_mergeHeadPair {b0 : BitVec 64} {n0 n1 : Nat} (hle : n0 + n1 ≤ 2 ^ 64)
    (rw : List RWRegion) :
    rwRegionsOwn (mergeHeadPair b0 n0 n1 rw) = rwRegionsOwn rw := by
  cases rw with
  | nil => rfl
  | cons r0 rest0 =>
      cases rest0 with
      | nil => rfl
      | cons r1 rest =>
          rcases r0 with ⟨a0, obs0⟩
          rcases r1 with ⟨a1, obs1⟩
          simp only [mergeHeadPair]
          split
          · rename_i h
            rcases h with ⟨rfl, rfl, hl0, hl1⟩
            simp only [rwRegionsOwn]
            rw [rwBytesOwn_append (by omega : obs0.length + obs1.length ≤ 2 ^ 64), hl0, sepConj_assoc]
          · rfl

theorem rwRegionsOwn_splitHeadPair {b0 : BitVec 64} {n0 n1 : Nat} (hle : n0 + n1 ≤ 2 ^ 64)
    (rw : List RWRegion) :
    rwRegionsOwn (splitHeadPair b0 n0 n1 rw) = rwRegionsOwn rw := by
  cases rw with
  | nil => rfl
  | cons r0 rest =>
      rcases r0 with ⟨a0, obs⟩
      simp only [splitHeadPair]
      split
      · rename_i h
        rcases h with ⟨rfl, hlen⟩
        have hlt : (obs.take n0).length = n0 := by simp [List.length_take]; omega
        have hld : (obs.drop n0).length = n1 := by simp [List.length_drop]; omega
        have happ : rwBytesOwn a0 (obs.take n0) ∗ rwBytesOwn (a0 + BitVec.ofNat 64 n0) (obs.drop n0) =
            rwBytesOwn a0 obs := by
          have h1 := rwBytesOwn_append (base := a0) (obs1 := obs.take n0) (obs2 := obs.drop n0)
            (by omega)
          rw [hlt, List.take_append_drop] at h1
          exact h1.symm
        simp only [rwRegionsOwn]
        rw [← sepConj_assoc, happ]
      · rfl

theorem AllocaSplitMergeRel.envRelFrame (ro : List SepRegion)
    {b0 : BitVec 64} {n0 n1 : Nat} (hle : n0 + n1 ≤ 2 ^ 64) :
    EnvRelFrame ro ro (AllocaSplitMergeRel b0 n0 n1) := by
  refine ⟨fun rwSrc rwBin hR => ?_⟩
  subst hR
  refine ⟨emp, mergeHeadPair b0 n0 n1, rfl, ?_, ?_⟩
  · rw [rwRegionsOwn_mergeHeadPair hle, sepConj_emp]; exact Entails.rfl
  · intro rwSrc'
    refine ⟨rfl, ?_⟩
    rw [rwRegionsOwn_mergeHeadPair hle, sepConj_emp]; exact Entails.rfl

theorem AllocaMergeSplitRel.envRelFrame (ro : List SepRegion)
    {b0 : BitVec 64} {n0 n1 : Nat} (hle : n0 + n1 ≤ 2 ^ 64) :
    EnvRelFrame ro ro (AllocaMergeSplitRel b0 n0 n1) := by
  refine ⟨fun rwSrc rwBin hR => ?_⟩
  subst hR
  refine ⟨emp, splitHeadPair b0 n0 n1, rfl, ?_, ?_⟩
  · rw [rwRegionsOwn_splitHeadPair hle, sepConj_emp]; exact Entails.rfl
  · intro rwSrc'
    refine ⟨rfl, ?_⟩
    rw [rwRegionsOwn_splitHeadPair hle, sepConj_emp]; exact Entails.rfl

private theorem bv64_add_ofNat_add (b0 : BitVec 64) (a b : Nat) :
    (b0 + BitVec.ofNat 64 a) + BitVec.ofNat 64 b = b0 + BitVec.ofNat 64 (a + b) := by
  rw [BitVec.add_assoc]
  congr 1
  apply BitVec.eq_of_toNat_eq
  simp [BitVec.toNat_add, BitVec.toNat_ofNat]

theorem AllocaSplitMergePadRel.envRelFrame (ro : List SepRegion)
    {b0 : BitVec 64} {n0 n1 : Nat} {pad : List (Option (BitVec 8))}
    (hle : n0 + pad.length + n1 ≤ 2 ^ 64) :
    EnvRelFrame ro ro (AllocaSplitMergePadRel b0 n0 n1 pad) := by
  have hown : ∀ rw : List RWRegion,
      rwRegionsOwn (mergeHeadPairPad b0 n0 n1 pad rw) =
        (rwRegionsOwn rw ∗ rwBytesOwn (b0 + BitVec.ofNat 64 n0) pad) := by
    intro rw
    cases rw with
    | nil => simp [mergeHeadPairPad, rwRegionsOwn]
    | cons r0 rest0 =>
        cases rest0 with
        | nil => simp [mergeHeadPairPad, rwRegionsOwn]; sep_perm
        | cons r1 rest =>
            rcases r0 with ⟨a0, obs0⟩
            rcases r1 with ⟨a1, obs1⟩
            simp only [mergeHeadPairPad]
            split
            · rename_i h
              rcases h with ⟨rfl, rfl, hl0, hl1⟩
              simp only [rwRegionsOwn]
              have hlen1 : (obs0 ++ pad).length + obs1.length ≤ 2 ^ 64 := by simp; omega
              have hlen2 : obs0.length + pad.length ≤ 2 ^ 64 := by omega
              rw [rwBytesOwn_append hlen1, rwBytesOwn_append hlen2, List.length_append, hl0]
              sep_perm
            · simp only [rwRegionsOwn]; sep_perm
  refine ⟨fun rwSrc rwBin hR => ?_⟩
  subst hR
  refine ⟨rwBytesOwn (b0 + BitVec.ofNat 64 n0) pad, mergeHeadPairPad b0 n0 n1 pad, rfl, ?_, ?_⟩
  · rw [hown]; sep_perm
  · intro rwSrc'
    refine ⟨rfl, ?_⟩
    rw [hown]; sep_perm

/-! ### Offset-Preserving Read & Write Lemmas for `AllocaSplitMergeRel` -/

private theorem readOptSlice_append_left {obs0 obs1 : List (Option (BitVec 8))} {off len : Nat}
    (hle : off + len ≤ obs0.length) :
    readOptSlice (obs0 ++ obs1) off len = readOptSlice obs0 off len := by
  simp only [readOptSlice, List.drop_append]
  have h1 : obs0.length - off ≥ len := by omega
  rw [List.take_append_of_le_length (by simp [List.length_drop]; omega)]

private theorem readOptSlice_append_right {obs0 obs1 : List (Option (BitVec 8))} {off1 len : Nat} :
    readOptSlice (obs0 ++ obs1) (obs0.length + off1) len = readOptSlice obs1 off1 len := by
  simp only [readOptSlice, List.drop_append]
  have hd0 : obs0.drop (obs0.length + off1) = [] :=
    List.drop_eq_nil_of_le (Nat.le_add_right obs0.length off1)
  rw [hd0, List.nil_append, Nat.add_sub_cancel_left]

private theorem writeOptSlice_append_left {obs0 obs1 patch : List (Option (BitVec 8))} {off : Nat}
    (hle : off + patch.length ≤ obs0.length) :
    writeOptSlice (obs0 ++ obs1) off patch = writeOptSlice obs0 off patch ++ obs1 := by
  simp only [writeOptSlice]
  rw [List.take_append_of_le_length (by omega),
    List.drop_append_of_le_length (by omega)]
  simp only [List.append_assoc]

private theorem writeOptSlice_append_right {obs0 obs1 patch : List (Option (BitVec 8))} {off1 : Nat} :
    writeOptSlice (obs0 ++ obs1) (obs0.length + off1) patch =
      obs0 ++ writeOptSlice obs1 off1 patch := by
  simp only [writeOptSlice]
  have h1 : (obs0 ++ obs1).take (obs0.length + off1) = obs0 ++ obs1.take off1 := by
    rw [List.take_append, Nat.add_sub_cancel_left, List.take_of_length_le (Nat.le_add_right _ _)]
  have h2 : (obs0 ++ obs1).drop (obs0.length + off1 + patch.length) =
      obs1.drop (off1 + patch.length) := by
    rw [List.drop_append]
    have hd0 : obs0.drop (obs0.length + off1 + patch.length) = [] :=
      List.drop_eq_nil_of_le (by omega)
    have hsub : obs0.length + off1 + patch.length - obs0.length = off1 + patch.length := by omega
    rw [hd0, List.nil_append, hsub]
  rw [h1, h2]
  simp only [List.append_assoc]

private theorem writeOptSlice_length {obs patch : List (Option (BitVec 8))} {off : Nat}
    (hle : off + patch.length ≤ obs.length) :
    (writeOptSlice obs off patch).length = obs.length := by
  simp only [writeOptSlice, List.length_append, List.length_take, List.length_drop]
  omega

/-- Slot-0 read preservation for `AllocaSplitMergeRel`: reads inside `[b0, b0 + n0)` yield
    identical results in the split and merged layouts. -/
theorem AllocaSplitMergeRel.readRWRegions_slot0 {b0 addr : BitVec 64} {n0 : Nat}
    {obs0 obs1 : List (Option (BitVec 8))} {rest : List RWRegion} {w : MemWidth}
    (hl0 : obs0.length = n0)
    (hin : (addr - b0).toNat + w.bytes ≤ n0) :
    readRWRegions ((b0, obs0 ++ obs1) :: rest) addr w =
      readRWRegions ((b0, obs0) :: (b0 + BitVec.ofNat 64 n0, obs1) :: rest) addr w := by
  have hin0 : (addr - b0).toNat + w.bytes ≤ obs0.length := by omega
  have hin01 : (addr - b0).toNat + w.bytes ≤ (obs0 ++ obs1).length := by
    rw [List.length_append]; omega
  simp only [readRWRegions, hin0, hin01, decide_true, ↓reduceIte, readOptSlice_append_left hin0]

/-- Slot-1 read preservation for `AllocaSplitMergeRel`: reads inside `[b0 + n0, b0 + n0 + n1)`
    yield identical results in the split and merged layouts. -/
theorem AllocaSplitMergeRel.readRWRegions_slot1 {b0 addr : BitVec 64} {n0 n1 : Nat}
    {obs0 obs1 : List (Option (BitVec 8))} {rest : List RWRegion} {w : MemWidth}
    (hl0 : obs0.length = n0) (hl1 : obs1.length = n1)
    (hin1 : (addr - (b0 + BitVec.ofNat 64 n0)).toNat + w.bytes ≤ n1)
    (hnoff : (addr - b0).toNat = n0 + (addr - (b0 + BitVec.ofNat 64 n0)).toNat) :
    readRWRegions ((b0, obs0 ++ obs1) :: rest) addr w =
      readRWRegions ((b0, obs0) :: (b0 + BitVec.ofNat 64 n0, obs1) :: rest) addr w := by
  have hwpos : 0 < w.bytes := by cases w <;> decide
  have hnot0 : ¬ ((addr - b0).toNat + w.bytes ≤ obs0.length) := by omega
  have hin1' : (addr - (b0 + BitVec.ofNat 64 n0)).toNat + w.bytes ≤ obs1.length := by omega
  have hin01 : (addr - b0).toNat + w.bytes ≤ (obs0 ++ obs1).length := by
    rw [List.length_append]; omega
  simp only [readRWRegions]
  rw [decide_eq_true hin01, decide_eq_false hnot0, decide_eq_true hin1']
  simp only [Bool.false_eq_true, ↓reduceIte, hnoff, ← hl0, readOptSlice_append_right]

/-- Slot-0 write preservation for `AllocaSplitMergeRel`: writing inside `[b0, b0 + n0)` updates
    slot 0 in both layouts and preserves `AllocaSplitMergeRel`. -/
theorem AllocaSplitMergeRel.writeRWRegions_slot0 {b0 addr : BitVec 64} {n0 n1 : Nat}
    {obs0 obs1 : List (Option (BitVec 8))} {rest : List RWRegion} {patch : List (BitVec 8)}
    (hl0 : obs0.length = n0) (hl1 : obs1.length = n1)
    (hin : (addr - b0).toNat + patch.length ≤ n0) :
    ∃ obs0',
      obs0'.length = n0 ∧
      writeRWRegions ((b0, obs0) :: (b0 + BitVec.ofNat 64 n0, obs1) :: rest) addr patch =
        some ((b0, obs0') :: (b0 + BitVec.ofNat 64 n0, obs1) :: rest) ∧
      writeRWRegions ((b0, obs0 ++ obs1) :: rest) addr patch =
        some ((b0, obs0' ++ obs1) :: rest) ∧
      AllocaSplitMergeRel b0 n0 n1
        ((b0, obs0') :: (b0 + BitVec.ofNat 64 n0, obs1) :: rest)
        ((b0, obs0' ++ obs1) :: rest) := by
  have hin0 : (addr - b0).toNat + patch.length ≤ obs0.length := by omega
  have hin01 : (addr - b0).toNat + patch.length ≤ (obs0 ++ obs1).length := by
    rw [List.length_append]; omega
  have hlen' : (writeOptSlice obs0 (addr - b0).toNat (patch.map some)).length = n0 := by
    rw [writeOptSlice_length (by rw [List.length_map]; exact hin0), hl0]
  refine ⟨writeOptSlice obs0 (addr - b0).toNat (patch.map some), hlen', ?_, ?_, ?_⟩
  · simp only [writeRWRegions]
    rw [decide_eq_true hin0]
    rfl
  · simp only [writeRWRegions]
    rw [decide_eq_true hin01, writeOptSlice_append_left (by rw [List.length_map]; exact hin0)]
    rfl
  · simp only [AllocaSplitMergeRel, mergeHeadPair, hlen', hl1, and_self, ↓reduceIte]

/-- Slot-1 write preservation for `AllocaSplitMergeRel`: writing inside `[b0 + n0, b0 + n0 + n1)`
    updates slot 1 in both layouts and preserves `AllocaSplitMergeRel`. -/
theorem AllocaSplitMergeRel.writeRWRegions_slot1 {b0 addr : BitVec 64} {n0 n1 : Nat}
    {obs0 obs1 : List (Option (BitVec 8))} {rest : List RWRegion} {patch : List (BitVec 8)}
    (hl0 : obs0.length = n0) (hl1 : obs1.length = n1) (hne : 0 < patch.length)
    (hin1 : (addr - (b0 + BitVec.ofNat 64 n0)).toNat + patch.length ≤ n1)
    (hnoff : (addr - b0).toNat = n0 + (addr - (b0 + BitVec.ofNat 64 n0)).toNat) :
    ∃ obs1',
      obs1'.length = n1 ∧
      writeRWRegions ((b0, obs0) :: (b0 + BitVec.ofNat 64 n0, obs1) :: rest) addr patch =
        some ((b0, obs0) :: (b0 + BitVec.ofNat 64 n0, obs1') :: rest) ∧
      writeRWRegions ((b0, obs0 ++ obs1) :: rest) addr patch =
        some ((b0, obs0 ++ obs1') :: rest) ∧
      AllocaSplitMergeRel b0 n0 n1
        ((b0, obs0) :: (b0 + BitVec.ofNat 64 n0, obs1') :: rest)
        ((b0, obs0 ++ obs1') :: rest) := by
  have hnot0 : ¬ ((addr - b0).toNat + patch.length ≤ obs0.length) := by omega
  have hin1' : (addr - (b0 + BitVec.ofNat 64 n0)).toNat + patch.length ≤ obs1.length := by omega
  have hin01 : (addr - b0).toNat + patch.length ≤ (obs0 ++ obs1).length := by
    rw [List.length_append]; omega
  have hlen' : (writeOptSlice obs1 (addr - (b0 + BitVec.ofNat 64 n0)).toNat (patch.map some)).length = n1 := by
    rw [writeOptSlice_length (by rw [List.length_map]; exact hin1'), hl1]
  refine ⟨writeOptSlice obs1 (addr - (b0 + BitVec.ofNat 64 n0)).toNat (patch.map some), hlen', ?_, ?_, ?_⟩
  · simp only [writeRWRegions]
    rw [decide_eq_false hnot0, decide_eq_true hin1']
    rfl
  · simp only [writeRWRegions]
    rw [decide_eq_true hin01]
    simp only [↓reduceIte, hnoff, ← hl0, writeOptSlice_append_right]
  · simp only [AllocaSplitMergeRel, mergeHeadPair, hl0, hlen', and_self, ↓reduceIte]

/-- Helper for `AllocaSplitMergeRel.readRWRegions_slot1` / `writeRWRegions_slot1`: computes
    `(b0 + BitVec.ofNat 64 (n0 + off) - b0).toNat = n0 + off` when `n0 + off < 2 ^ 64`. -/
theorem bv64_sub_add_ofNat_toNat (b0 : BitVec 64) {n : Nat} (hn : n < 2 ^ 64) :
    ((b0 + BitVec.ofNat 64 n) - b0).toNat = n := by
  have hsub : (b0 + BitVec.ofNat 64 n) - b0 = BitVec.ofNat 64 n := by
    rw [BitVec.add_comm, BitVec.add_sub_cancel]
  rw [hsub, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hn]

/-! ## 6. End-to-End `Carbon.AbiCallOk` Cross-Opt Lifting Theorems -/

/-- Helper collapsing the postcondition existential of `MProgSimEnv` into `MProgOk`'s target
    postcondition via `hpost`. -/
private theorem crossOpt_mprogOk_post {cBin : CalleeEnv} {roBin : List SepRegion}
    {tpBin : List Val → SepProp} {trBin : Option SepProp}
    {pBin : MProg (List Val)} {rwBin : List RWRegion} {P : SepProp}
    {R_rw : List RWRegion → List RWRegion → Prop}
    {postFrame : List Val → List RWRegion → SepProp}
    {finalPost : List Val → SepProp}
    (hbin : MProgOkF cBin roBin tpBin pBin rwBin P
      (fun rv rwBin' => ∃ₛ rvSrc, ∃ₛ rwSrc', ⌜rvSrc = rv ∧ R_rw rwSrc' rwBin'⌝ ∗ postFrame rvSrc rwSrc')
      trBin)
    (hpost : ∀ rv rwSrc' rwBin', R_rw rwSrc' rwBin' →
      rwRegionsOwn rwBin' ∗ regionsOwn roBin ∗ postFrame rv rwSrc' ⊢ |==> finalPost rv) :
    MProgOk cBin roBin tpBin pBin rwBin P (fun rv _ => finalPost rv) trBin := by
  refine MProgOk.conseq Entails.rfl ?_ (fun _ => Entails.rfl) hbin.to_mprogOk
  intro rv rwBin'
  have hpull :
      rwRegionsOwn rwBin' ∗ regionsOwn roBin ∗
        (∃ₛ rvSrc, ∃ₛ rwSrc', ⌜rvSrc = rv ∧ R_rw rwSrc' rwBin'⌝ ∗ postFrame rvSrc rwSrc') ⊢
      ∃ₛ rvSrc, ∃ₛ rwSrc', ⌜rvSrc = rv ∧ R_rw rwSrc' rwBin'⌝ ∗
        (rwRegionsOwn rwBin' ∗ regionsOwn roBin ∗ postFrame rvSrc rwSrc') := by
    rw [sepExists_sepConj_right, sepExists_sepConj_right]
    refine sepExists_elim fun rvSrc => ?_
    rw [sepExists_sepConj_right, sepExists_sepConj_right]
    refine sepExists_elim fun rwSrc' => ?_
    have hp : rwRegionsOwn rwBin' ∗ regionsOwn roBin ∗
        (⌜rvSrc = rv ∧ R_rw rwSrc' rwBin'⌝ ∗ postFrame rvSrc rwSrc') ⊢
        ⌜rvSrc = rv ∧ R_rw rwSrc' rwBin'⌝ ∗
          (rwRegionsOwn rwBin' ∗ regionsOwn roBin ∗ postFrame rvSrc rwSrc') := by sep_perm
    refine Entails.trans hp ?_
    refine Entails.trans
      (sepExists_intro
        (fun rs => ⌜rvSrc = rv ∧ R_rw rs rwBin'⌝ ∗
          (rwRegionsOwn rwBin' ∗ regionsOwn roBin ∗ postFrame rvSrc rs)) rwSrc') ?_
    exact sepExists_intro
      (fun rvs => ∃ₛ rs, ⌜rvs = rv ∧ R_rw rs rwBin'⌝ ∗
        (rwRegionsOwn rwBin' ∗ regionsOwn roBin ∗ postFrame rvs rs)) rvSrc
  refine Entails.trans hpull (sepExists_elim fun rvSrc => sepExists_elim fun rwSrc' =>
    pure_sepConj_elim_left fun ⟨hrv, hR'⟩ => ?_)
  subst hrv
  exact hpost rvSrc rwSrc' rwBin' hR'

/-- Standard-ABI (`x0..x(n-1)`) end-to-end `CodeAtom → Carbon.AbiCallOk` cross-optimization
    lifting theorem: verify a clean high-level `srcProg` ONCE in `MProgOkF`, prove `MProgSimEnv`
    to the target binary's `binHigh` (handling differing `CalleeEnv`s, `ro` tables, stack
    `allocas`, and loop layouts), and obtain `Carbon.AbiCallOk` for the target binary. -/
theorem liftFnAtom_crossOpt_monadic_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (calleesSrc calleesBin : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (roSrc roBin : MachineRegs → List SepRegion)
    (rwSrcIn : MachineRegs → (AllocaId → BitVec 64) → List RWRegion)
    (rwBinIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (postFrame : MachineRegs → List Val → List RWRegion → SepProp)
    (fuelBin : MachineRegs → Nat)
    (R_rw : MachineRegs → (AllocaId → BitVec 64) → List RWRegion → List RWRegion → Prop)
    (srcProg : MachineRegs → (AllocaId → BitVec 64) → MProg (List Val))
    (binHigh : MachineRegs → (AllocaId → BitVec 64) → MProg (List Val))
    (tailPostSrc : MachineRegs → (AllocaId → BitVec 64) → List Val → SepProp := fun _ _ _ => ⌜False⌝)
    (tailReclaimSrc : MachineRegs → (AllocaId → BitVec 64) → Option SepProp := fun _ _ => some ⌜False⌝)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs calleesBin m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwBinIn rb) ∗ regionsOwn (roBin rb) ∗ frameIn rb))
    (hR0 : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      R_rw rb ab (rwSrcIn rb ab) (allocasToRWRegions ab fn.allocas 0 ++ rwBinIn rb))
    (hTail : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      TailRel (tailPostSrc rb ab)
        (allocaTailPost ab fn.allocas (abiCallPost abiSpec (readCallArgVals rb argCount) retCount))
        (tailReclaimSrc rb ab)
        (allocaTailReclaim ab fn.allocas) := by intro _ _; exact TailRel.noTail _ _)
    (hsrc : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      MProgOkF calleesSrc (roSrc rb) (tailPostSrc rb ab) (srcProg rb ab) (rwSrcIn rb ab)
        (frameIn rb) (postFrame rb) (tailReclaimSrc rb ab))
    (hsim : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      MProgSimEnv calleesSrc calleesBin (roSrc rb) (roBin rb) (R_rw rb ab) Eq
        (srcProg rb ab) (binHigh rb ab))
    (hpost : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64) (rv : List Val)
      (rwSrc' rwBin' : List RWRegion),
      R_rw rb ab rwSrc' rwBin' →
      rwRegionsOwn rwBin' ∗ regionsOwn (roBin rb) ∗ postFrame rb rv rwSrc' ⊢
        |==> (abiCallPost abiSpec (readCallArgVals rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0))
    (hBinHigh : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      binHigh rb ab =
        evalMonadicFuel fn calleesBin.symAddr ab (fuelBin rb) fn.entry
          (readCallArgVals rb argCount) := by intro _ _; rfl)
    (harg : argCount ≤ 8 := by decide)
    (hret : retCount ≤ 2 := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack calleesBin.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec := by
  refine liftFnAtom_monadic_sound atom m hints fn calleesBin abiSpec argCount retCount
    roBin rwBinIn frameIn fuelBin
    hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees hpre ?_ harg hret hcallAddr
  intro rb ab
  rw [← hBinHigh rb ab]
  have hbin := hsim rb ab _ _ _ _ _ _ _ _ (hR0 rb ab) (hTail rb ab) (hsrc rb ab)
  exact crossOpt_mprogOk_post hbin (fun rv rwSrc' rwBin' hR' => hpost rb ab rv rwSrc' rwBin' hR')

/-- Stack-alloca-invariant variant of `liftFnAtom_crossOpt_monadic_sound`, supplying
    `AllocaBaseOk fn.allocas ab` and `CallerRWDisjointAlloca (rwBinIn rb) fn.allocas ab`. -/
theorem liftFnAtom_crossOpt_monadic_sound_alloca
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (calleesSrc calleesBin : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (roSrc roBin : MachineRegs → List SepRegion)
    (rwSrcIn : MachineRegs → (AllocaId → BitVec 64) → List RWRegion)
    (rwBinIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (postFrame : MachineRegs → List Val → List RWRegion → SepProp)
    (fuelBin : MachineRegs → Nat)
    (R_rw : MachineRegs → (AllocaId → BitVec 64) → List RWRegion → List RWRegion → Prop)
    (srcProg : MachineRegs → (AllocaId → BitVec 64) → MProg (List Val))
    (binHigh : MachineRegs → (AllocaId → BitVec 64) → MProg (List Val))
    (tailPostSrc : MachineRegs → (AllocaId → BitVec 64) → List Val → SepProp := fun _ _ _ => ⌜False⌝)
    (tailReclaimSrc : MachineRegs → (AllocaId → BitVec 64) → Option SepProp := fun _ _ => some ⌜False⌝)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs calleesBin m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwBinIn rb) ∗ regionsOwn (roBin rb) ∗ frameIn rb))
    (hR0 : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseOk fn.allocas ab →
      CallerRWDisjointAlloca (rwBinIn rb) fn.allocas ab →
      R_rw rb ab (rwSrcIn rb ab) (allocasToRWRegions ab fn.allocas 0 ++ rwBinIn rb))
    (hTail : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      TailRel (tailPostSrc rb ab)
        (allocaTailPost ab fn.allocas (abiCallPost abiSpec (readCallArgVals rb argCount) retCount))
        (tailReclaimSrc rb ab)
        (allocaTailReclaim ab fn.allocas) := by intro _ _; exact TailRel.noTail _ _)
    (hsrc : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseOk fn.allocas ab →
      CallerRWDisjointAlloca (rwBinIn rb) fn.allocas ab →
      MProgOkF calleesSrc (roSrc rb) (tailPostSrc rb ab) (srcProg rb ab) (rwSrcIn rb ab)
        (frameIn rb) (postFrame rb) (tailReclaimSrc rb ab))
    (hsim : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseOk fn.allocas ab →
      CallerRWDisjointAlloca (rwBinIn rb) fn.allocas ab →
      MProgSimEnv calleesSrc calleesBin (roSrc rb) (roBin rb) (R_rw rb ab) Eq
        (srcProg rb ab) (binHigh rb ab))
    (hpost : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64) (rv : List Val)
      (rwSrc' rwBin' : List RWRegion),
      AllocaBaseOk fn.allocas ab →
      CallerRWDisjointAlloca (rwBinIn rb) fn.allocas ab →
      R_rw rb ab rwSrc' rwBin' →
      rwRegionsOwn rwBin' ∗ regionsOwn (roBin rb) ∗ postFrame rb rv rwSrc' ⊢
        |==> (abiCallPost abiSpec (readCallArgVals rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0))
    (hBinHigh : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      binHigh rb ab =
        evalMonadicFuel fn calleesBin.symAddr ab (fuelBin rb) fn.entry
          (readCallArgVals rb argCount) := by intro _ _; rfl)
    (harg : argCount ≤ 8 := by decide)
    (hret : retCount ≤ 2 := by decide)
    (halign : hints.layout.allAllocasAligned8 = true := by decide)
    (hnonnull : hints.layout.allAllocasNonNull = true := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack calleesBin.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec := by
  refine liftFnAtom_monadic_sound_alloca atom m hints fn calleesBin abiSpec argCount retCount
    roBin rwBinIn frameIn fuelBin
    hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees hpre ?_
    harg hret halign hnonnull hcallAddr
  intro rb ab hab hdisj
  rw [← hBinHigh rb ab]
  have hbin := hsim rb ab hab hdisj _ _ _ _ _ _ _ _
    (hR0 rb ab hab hdisj) (hTail rb ab) (hsrc rb ab hab hdisj)
  exact crossOpt_mprogOk_post hbin
    (fun rv rwSrc' rwBin' hR' => hpost rb ab rv rwSrc' rwBin' hab hdisj hR')

/-- Alignment-agnostic stack-alloca-invariant variant of `liftFnAtom_crossOpt_monadic_sound`:
    supplies `AllocaBaseBoundsOk fn.allocas ab` and `CallerRWDisjointAlloca (rwBinIn rb) fn.allocas ab`
    without requiring `hints.layout.allAllocasAligned8 = true` (supporting 4-byte- or 1-byte-aligned
    C/Rust stack locals). -/
theorem liftFnAtom_crossOpt_monadic_sound_alloca_bounds
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (calleesSrc calleesBin : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (roSrc roBin : MachineRegs → List SepRegion)
    (rwSrcIn : MachineRegs → (AllocaId → BitVec 64) → List RWRegion)
    (rwBinIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (postFrame : MachineRegs → List Val → List RWRegion → SepProp)
    (fuelBin : MachineRegs → Nat)
    (R_rw : MachineRegs → (AllocaId → BitVec 64) → List RWRegion → List RWRegion → Prop)
    (srcProg : MachineRegs → (AllocaId → BitVec 64) → MProg (List Val))
    (binHigh : MachineRegs → (AllocaId → BitVec 64) → MProg (List Val))
    (tailPostSrc : MachineRegs → (AllocaId → BitVec 64) → List Val → SepProp := fun _ _ _ => ⌜False⌝)
    (tailReclaimSrc : MachineRegs → (AllocaId → BitVec 64) → Option SepProp := fun _ _ => some ⌜False⌝)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRets argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs calleesBin m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwBinIn rb) ∗ regionsOwn (roBin rb) ∗ frameIn rb))
    (hR0 : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseBoundsOk fn.allocas ab →
      CallerRWDisjointAlloca (rwBinIn rb) fn.allocas ab →
      R_rw rb ab (rwSrcIn rb ab) (allocasToRWRegions ab fn.allocas 0 ++ rwBinIn rb))
    (hTail : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      TailRel (tailPostSrc rb ab)
        (allocaTailPost ab fn.allocas (abiCallPost abiSpec (readCallArgVals rb argCount) retCount))
        (tailReclaimSrc rb ab)
        (allocaTailReclaim ab fn.allocas) := by intro _ _; exact TailRel.noTail _ _)
    (hsrc : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseBoundsOk fn.allocas ab →
      CallerRWDisjointAlloca (rwBinIn rb) fn.allocas ab →
      MProgOkF calleesSrc (roSrc rb) (tailPostSrc rb ab) (srcProg rb ab) (rwSrcIn rb ab)
        (frameIn rb) (postFrame rb) (tailReclaimSrc rb ab))
    (hsim : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseBoundsOk fn.allocas ab →
      CallerRWDisjointAlloca (rwBinIn rb) fn.allocas ab →
      MProgSimEnv calleesSrc calleesBin (roSrc rb) (roBin rb) (R_rw rb ab) Eq
        (srcProg rb ab) (binHigh rb ab))
    (hpost : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64) (rv : List Val)
      (rwSrc' rwBin' : List RWRegion),
      AllocaBaseBoundsOk fn.allocas ab →
      CallerRWDisjointAlloca (rwBinIn rb) fn.allocas ab →
      R_rw rb ab rwSrc' rwBin' →
      rwRegionsOwn rwBin' ∗ regionsOwn (roBin rb) ∗ postFrame rb rv rwSrc' ⊢
        |==> (abiCallPost abiSpec (readCallArgVals rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0))
    (hBinHigh : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      binHigh rb ab =
        evalMonadicFuel fn calleesBin.symAddr ab (fuelBin rb) fn.entry
          (readCallArgVals rb argCount) := by intro _ _; rfl)
    (harg : argCount ≤ 8 := by decide)
    (hret : retCount ≤ 2 := by decide)
    (hnonnull : hints.layout.allAllocasNonNull = true := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack calleesBin.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec := by
  refine liftFnAtom_monadic_sound_alloca_bounds atom m hints fn calleesBin abiSpec argCount retCount
    roBin rwBinIn frameIn fuelBin
    hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees hpre ?_
    harg hret hnonnull hcallAddr
  intro rb ab hab hdisj
  rw [← hBinHigh rb ab]
  have hbin := hsim rb ab hab hdisj _ _ _ _ _ _ _ _
    (hR0 rb ab hab hdisj) (hTail rb ab) (hsrc rb ab hab hdisj)
  exact crossOpt_mprogOk_post hbin
    (fun rv rwSrc' rwBin' hR' => hpost rb ab rv rwSrc' rwBin' hab hdisj hR')

/-- Indirect-result (`x8` `sret`) end-to-end `CodeAtom → Carbon.AbiCallOk` cross-optimization
    lifting theorem (for Rust functions returning structs/enums via `x8`). -/
theorem liftFnAtom_crossOpt_monadic_sret_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (calleesSrc calleesBin : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (roSrc roBin : MachineRegs → List SepRegion)
    (rwSrcIn : MachineRegs → (AllocaId → BitVec 64) → List RWRegion)
    (rwBinIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (postFrame : MachineRegs → List Val → List RWRegion → SepProp)
    (fuelBin : MachineRegs → Nat)
    (R_rw : MachineRegs → (AllocaId → BitVec 64) → List RWRegion → List RWRegion → Prop)
    (srcProg : MachineRegs → (AllocaId → BitVec 64) → MProg (List Val))
    (binHigh : MachineRegs → (AllocaId → BitVec 64) → MProg (List Val))
    (tailPostSrc : MachineRegs → (AllocaId → BitVec 64) → List Val → SepProp := fun _ _ _ => ⌜False⌝)
    (tailReclaimSrc : MachineRegs → (AllocaId → BitVec 64) → Option SepProp := fun _ _ => some ⌜False⌝)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount)
    (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRetsSret argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs calleesBin m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwBinIn rb) ∗ regionsOwn (roBin rb) ∗ frameIn rb))
    (hR0 : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      R_rw rb ab (rwSrcIn rb ab) (allocasToRWRegions ab fn.allocas 0 ++ rwBinIn rb))
    (hTail : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      TailRel (tailPostSrc rb ab)
        (allocaTailPost ab fn.allocas (abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount))
        (tailReclaimSrc rb ab)
        (allocaTailReclaim ab fn.allocas) := by intro _ _; exact TailRel.noTail _ _)
    (hsrc : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      MProgOkF calleesSrc (roSrc rb) (tailPostSrc rb ab) (srcProg rb ab) (rwSrcIn rb ab)
        (frameIn rb) (postFrame rb) (tailReclaimSrc rb ab))
    (hsim : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      MProgSimEnv calleesSrc calleesBin (roSrc rb) (roBin rb) (R_rw rb ab) Eq
        (srcProg rb ab) (binHigh rb ab))
    (hpost : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64) (rv : List Val)
      (rwSrc' rwBin' : List RWRegion),
      R_rw rb ab rwSrc' rwBin' →
      rwRegionsOwn rwBin' ∗ regionsOwn (roBin rb) ∗ postFrame rb rv rwSrc' ⊢
        |==> (abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0))
    (hBinHigh : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      binHigh rb ab =
        evalMonadicFuel fn calleesBin.symAddr ab (fuelBin rb) fn.entry
          (readCallArgValsSret rb argCount) := by intro _ _; rfl)
    (harg : argCount ≤ 8 := by decide)
    (hret : retCount ≤ 2 := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack calleesBin.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec := by
  refine liftFnAtom_monadic_sret_sound atom m hints fn calleesBin abiSpec argCount retCount
    roBin rwBinIn frameIn fuelBin
    hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees hpre ?_ harg hret hcallAddr
  intro rb ab
  rw [← hBinHigh rb ab]
  have hbin := hsim rb ab _ _ _ _ _ _ _ _ (hR0 rb ab) (hTail rb ab) (hsrc rb ab)
  exact crossOpt_mprogOk_post hbin (fun rv rwSrc' rwBin' hR' => hpost rb ab rv rwSrc' rwBin' hR')

/-- Stack-alloca-invariant variant of `liftFnAtom_crossOpt_monadic_sret_sound`. -/
theorem liftFnAtom_crossOpt_monadic_sret_sound_alloca
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (calleesSrc calleesBin : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (roSrc roBin : MachineRegs → List SepRegion)
    (rwSrcIn : MachineRegs → (AllocaId → BitVec 64) → List RWRegion)
    (rwBinIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (postFrame : MachineRegs → List Val → List RWRegion → SepProp)
    (fuelBin : MachineRegs → Nat)
    (R_rw : MachineRegs → (AllocaId → BitVec 64) → List RWRegion → List RWRegion → Prop)
    (srcProg : MachineRegs → (AllocaId → BitVec 64) → MProg (List Val))
    (binHigh : MachineRegs → (AllocaId → BitVec 64) → MProg (List Val))
    (tailPostSrc : MachineRegs → (AllocaId → BitVec 64) → List Val → SepProp := fun _ _ _ => ⌜False⌝)
    (tailReclaimSrc : MachineRegs → (AllocaId → BitVec 64) → Option SepProp := fun _ _ => some ⌜False⌝)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount)
    (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRetsSret argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs calleesBin m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwBinIn rb) ∗ regionsOwn (roBin rb) ∗ frameIn rb))
    (hR0 : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseOk fn.allocas ab →
      CallerRWDisjointAlloca (rwBinIn rb) fn.allocas ab →
      R_rw rb ab (rwSrcIn rb ab) (allocasToRWRegions ab fn.allocas 0 ++ rwBinIn rb))
    (hTail : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      TailRel (tailPostSrc rb ab)
        (allocaTailPost ab fn.allocas (abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount))
        (tailReclaimSrc rb ab)
        (allocaTailReclaim ab fn.allocas) := by intro _ _; exact TailRel.noTail _ _)
    (hsrc : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseOk fn.allocas ab →
      CallerRWDisjointAlloca (rwBinIn rb) fn.allocas ab →
      MProgOkF calleesSrc (roSrc rb) (tailPostSrc rb ab) (srcProg rb ab) (rwSrcIn rb ab)
        (frameIn rb) (postFrame rb) (tailReclaimSrc rb ab))
    (hsim : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseOk fn.allocas ab →
      CallerRWDisjointAlloca (rwBinIn rb) fn.allocas ab →
      MProgSimEnv calleesSrc calleesBin (roSrc rb) (roBin rb) (R_rw rb ab) Eq
        (srcProg rb ab) (binHigh rb ab))
    (hpost : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64) (rv : List Val)
      (rwSrc' rwBin' : List RWRegion),
      AllocaBaseOk fn.allocas ab →
      CallerRWDisjointAlloca (rwBinIn rb) fn.allocas ab →
      R_rw rb ab rwSrc' rwBin' →
      rwRegionsOwn rwBin' ∗ regionsOwn (roBin rb) ∗ postFrame rb rv rwSrc' ⊢
        |==> (abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0))
    (hBinHigh : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      binHigh rb ab =
        evalMonadicFuel fn calleesBin.symAddr ab (fuelBin rb) fn.entry
          (readCallArgValsSret rb argCount) := by intro _ _; rfl)
    (harg : argCount ≤ 8 := by decide)
    (hret : retCount ≤ 2 := by decide)
    (halign : hints.layout.allAllocasAligned8 = true := by decide)
    (hnonnull : hints.layout.allAllocasNonNull = true := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack calleesBin.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec := by
  refine liftFnAtom_monadic_sret_sound_alloca atom m hints fn calleesBin abiSpec argCount retCount
    roBin rwBinIn frameIn fuelBin
    hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees hpre ?_
    harg hret halign hnonnull hcallAddr
  intro rb ab hab hdisj
  rw [← hBinHigh rb ab]
  have hbin := hsim rb ab hab hdisj _ _ _ _ _ _ _ _
    (hR0 rb ab hab hdisj) (hTail rb ab) (hsrc rb ab hab hdisj)
  exact crossOpt_mprogOk_post hbin
    (fun rv rwSrc' rwBin' hR' => hpost rb ab rv rwSrc' rwBin' hab hdisj hR')

/-- Alignment-agnostic indirect-result (`x8` `sret`) stack-alloca-invariant variant of
    `liftFnAtom_crossOpt_monadic_sret_sound`: supplies `AllocaBaseBoundsOk fn.allocas ab`
    without requiring `hints.layout.allAllocasAligned8 = true`. -/
theorem liftFnAtom_crossOpt_monadic_sret_sound_alloca_bounds
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (calleesSrc calleesBin : CalleeEnv) (abiSpec : AbiSpec)
    (argCount retCount : Nat) {entryBin : FnBlockInHint}
    (roSrc roBin : MachineRegs → List SepRegion)
    (rwSrcIn : MachineRegs → (AllocaId → BitVec 64) → List RWRegion)
    (rwBinIn : MachineRegs → List RWRegion)
    (frameIn : MachineRegs → SepProp)
    (postFrame : MachineRegs → List Val → List RWRegion → SepProp)
    (fuelBin : MachineRegs → Nat)
    (R_rw : MachineRegs → (AllocaId → BitVec 64) → List RWRegion → List RWRegion → Prop)
    (srcProg : MachineRegs → (AllocaId → BitVec 64) → MProg (List Val))
    (binHigh : MachineRegs → (AllocaId → BitVec 64) → MProg (List Val))
    (tailPostSrc : MachineRegs → (AllocaId → BitVec 64) → List Val → SepProp := fun _ _ _ => ⌜False⌝)
    (tailReclaimSrc : MachineRegs → (AllocaId → BitVec 64) → Option SepProp := fun _ _ => some ⌜False⌝)
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocsSret argCount)
    (hrets : hints.retRegs = abiRetRegs retCount)
    (hstack : abiSpec.stackNeed = hints.layout.frameSize + hints.layout.maxCalleeStack := by first | (dsimp only; omega) | decide | rfl)
    (honly : OnlyArgsRetsSret argCount retCount abiSpec)
    (hcallees : CalleeAbiEnv onExit atom pl ctx hints.layout.maxCalleeStack m.symSigs calleesBin m.sretSyms)
    (hpre : ∀ rb : MachineRegs,
      abiSpec.pre rb ⊢ |==> (rwRegionsOwn (rwBinIn rb) ∗ regionsOwn (roBin rb) ∗ frameIn rb))
    (hR0 : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseBoundsOk fn.allocas ab →
      CallerRWDisjointAlloca (rwBinIn rb) fn.allocas ab →
      R_rw rb ab (rwSrcIn rb ab) (allocasToRWRegions ab fn.allocas 0 ++ rwBinIn rb))
    (hTail : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      TailRel (tailPostSrc rb ab)
        (allocaTailPost ab fn.allocas (abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount))
        (tailReclaimSrc rb ab)
        (allocaTailReclaim ab fn.allocas) := by intro _ _; exact TailRel.noTail _ _)
    (hsrc : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseBoundsOk fn.allocas ab →
      CallerRWDisjointAlloca (rwBinIn rb) fn.allocas ab →
      MProgOkF calleesSrc (roSrc rb) (tailPostSrc rb ab) (srcProg rb ab) (rwSrcIn rb ab)
        (frameIn rb) (postFrame rb) (tailReclaimSrc rb ab))
    (hsim : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      AllocaBaseBoundsOk fn.allocas ab →
      CallerRWDisjointAlloca (rwBinIn rb) fn.allocas ab →
      MProgSimEnv calleesSrc calleesBin (roSrc rb) (roBin rb) (R_rw rb ab) Eq
        (srcProg rb ab) (binHigh rb ab))
    (hpost : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64) (rv : List Val)
      (rwSrc' rwBin' : List RWRegion),
      AllocaBaseBoundsOk fn.allocas ab →
      CallerRWDisjointAlloca (rwBinIn rb) fn.allocas ab →
      R_rw rb ab rwSrc' rwBin' →
      rwRegionsOwn rwBin' ∗ regionsOwn (roBin rb) ∗ postFrame rb rv rwSrc' ⊢
        |==> (abiCallPostSret abiSpec (readCallArgValsSret rb argCount) retCount rv ∗
          allocasUninit ab fn.allocas 0))
    (hBinHigh : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64),
      binHigh rb ab =
        evalMonadicFuel fn calleesBin.symAddr ab (fuelBin rb) fn.entry
          (readCallArgValsSret rb argCount) := by intro _ _; rfl)
    (harg : argCount ≤ 8 := by decide)
    (hret : retCount ≤ 2 := by decide)
    (hnonnull : hints.layout.allAllocasNonNull = true := by decide)
    (hcallAddr : CalleeAddrOk onExit ctx hints.layout.maxCalleeStack calleesBin.hasCallAddr :=
      by intro _ _ _ _ h; exact False.elim h) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec := by
  refine liftFnAtom_monadic_sret_sound_alloca_bounds atom m hints fn calleesBin abiSpec argCount retCount
    roBin rwBinIn frameIn fuelBin
    hctx hdec hall64 hentryBin hlocs hrets hstack honly hcallees hpre ?_
    harg hret hnonnull hcallAddr
  intro rb ab hab hdisj
  rw [← hBinHigh rb ab]
  have hbin := hsim rb ab hab hdisj _ _ _ _ _ _ _ _
    (hR0 rb ab hab hdisj) (hTail rb ab) (hsrc rb ab hab hdisj)
  exact crossOpt_mprogOk_post hbin
    (fun rv rwSrc' rwBin' hR' => hpost rb ab rv rwSrc' rwBin' hab hdisj hR')

/-! ## 7. Automated `vdec_tv_mprog_env` Tactic -/

/-- Normalize monad laws, ARM64 flags (`vdec_fuse`), and signed/unsigned bitfield/cast towers
    (`vdec_norm`) on `MProgSimEnv` goals. -/
macro "vdec_tv_mprog_env_norm" : tactic =>
  `(tactic| (
    try intros
    try vdec_fuse at *
    try vdec_norm at *
    try simp only [MProg.ret_bind, MProg.fail_bind, MProg.bind_ret, MProg.bind_assoc,
      MProg.map, ite_true, ite_false]))

/-- Single structural progress step for `vdec_tv_mprog_env`. -/
macro "vdec_tv_mprog_env_step" : tactic =>
  `(tactic| (
    vdec_tv_mprog_env_norm
    first
      | assumption
      | contradiction
      | exact MProgSimEnv.refl _ _ _
      | exact MProgSimEnv.fail_left _ _ _ _ _ _ _
      | (apply MProgSimEnv.ret; vdec_tv_pure)
      | (refine MProgSimEnv.undef64 (fun _ => ?_))
      | (exact MProgSimEnv.doCall0_map (by assumption) (by assumption))
      | (exact MProgSimEnv.doCall1_map (by assumption) (by assumption))
      | (exact MProgSimEnv.doCall2_map (by assumption) (by assumption))
      | (refine MProgSimEnv.call_map_same_spec (by assumption) (by assumption) (fun _ _ => ?_))
      | (refine MProgSimEnv.ite ?_ ?_)
      | (refine MProgSimEnv.ite_prop ?_ ?_)
      | (refine MProgSimEnv.ite_congr (by vdec_tv_pure_try_fast) ?_ ?_)
      | (refine MProgSimEnv.ite_prop_congr (by vdec_tv_pure_try_fast) ?_ ?_)
      | (refine MProgSimEnv.readMem_rw (fun _ _ _ hR hr => by subst hR; exact hr) (fun _ => ?_))
      | (refine MProgSimEnv.readMem16_rw (fun _ _ _ hR hr => by subst hR; exact hr) (fun _ => ?_))
      | (refine MProgSimEnv.readMem32_rw (fun _ _ _ hR hr => by subst hR; exact hr) (fun _ => ?_))
      | (refine MProgSimEnv.readMemN_rw (fun _ _ _ hR hr => by subst hR; exact hr) (fun _ => ?_))
      | (refine MProgSimEnv.writeMem
           (fun _ _ rwSrc' hR hw => by subst hR; exact ⟨rwSrc', hw, rfl⟩) ?_)
      | (refine MProgSimEnv.bind_eq ?_ (fun _ => ?_))
      | (simp only [MProg.load, MProg.load16, MProg.load32, MProg.loadN, MProg.store,
           MProg.undef64M, MProg.doCall,
           MProg.undef64_bind, MProg.readMem_bind, MProg.readMem16_bind, MProg.readMem32_bind,
           MProg.readMemN_bind,
           MProg.writeMem_bind, MProg.call_bind, MProg.tailCall_bind, MProg.ret_bind])
      | (exfalso; vdec_tv_pure_try_fast)
      | split))

/-- Automated cross-optimization `MProgSimEnv` prover: steps straight-line and branching
    `MProgSimEnv` goals (`ret`, `bind`, `ite`, `readMem`, `writeMem`, `doCall0`/`1`/`2` with
    `SymId` remapping, `vdec_fuse`, and `vdec_norm`), discharging pure side obligations via
    `vdec_tv_pure`. -/
macro "vdec_tv_mprog_env" : tactic =>
  `(tactic| (
    repeat (any_goals vdec_tv_mprog_env_step)))

end VDec.Transfer
