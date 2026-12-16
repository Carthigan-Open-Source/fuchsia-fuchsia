/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.SymExec.Stepper
public meta import Lean
public meta import ProofLib.SymExec.Stepper

/-!
# `@[fn_spec]` Derivation for Symbol Exports & 1-Instruction Trampoline Aliases (`ProofLib.ABI.DeriveFnSpecs`)

- **Layer / Role**: Untrusted ABI & `@[fn_spec]` proof automation (`ProofLib.ABI`, zero `Iris` imports).
- **Purpose**: Provides kernel bridge lemmas and the `#derive_fn_specs` command automating two
  ubiquitous ELF symbol-contract boilerplate patterns:
  1. **Symbol lift (`#derive_fn_specs sym "my_fn" from my_fn_atom_ok [as my_fn_sym_ok]`)**:
     Lifts any verified per-atom contract `AbiCallOk onExit (pl.atomAddr myAtom.id) ctx spec` to a
     registered `@[fn_spec "my_fn"]` theorem at `pl.symAddr "my_fn"` under
     `hsym : pl.symAddr "my_fn" = pl.atomAddr myAtom.id` (plus a caller-context-polymorphic
     `@[fn_spec "my_fn"]` companion so zero-argument `sym_call` resolves the contract automatically).
  2. **1-instruction `.jump26` trampoline alias (`#derive_fn_specs alias "my_alias" atom myAliasAtom [to my_impl_sym_ok] [as my_alias] [using hx16]`)**:
     When `myAliasAtom` is a 4-byte unconditional `B targetSym` (`R_AARCH64_JUMP26`) wrapper atom,
     automatically derives `<base>_atom_ok` and `@[fn_spec "my_alias"] <base>_sym_ok` (for
     `pl.veneerAt myAliasAtom.id 0 = none`), and—whenever `spec.FrameX16` holds—also derives
     `<base>_veneer_atom_ok` and `@[fn_spec "my_alias"] <base>_veneer_sym_ok` supporting optional
     range-extension veneers `(pl.veneerAt myAliasAtom.id 0).elim emp (fun v => VeneerLoaded v (pl.symAddr targetSym))`.
  3. **Batch `ObjUnit` derivation (`#derive_fn_specs unit myObjUnit`)**:
     Automatically derives `@[fn_spec]` contracts for all 1-instruction `.jump26` alias exports in
     `myObjUnit` whose target symbol already has a registered `@[fn_spec]`.
-/

public section

set_option autoImplicit false

namespace Carbon

open Arm64
open Arm64.Process

/-! ## 1. Persistent `Option.elim` Instance & `AbiSpec` Context-Framing Combinators -/

instance instSepPersistentOptionElim {α : Type} (o : Option α) (d : SepProp) (f : α → SepProp)
    [SepPersistent d] [∀ x, SepPersistent (f x)] :
    SepPersistent (o.elim d f) := by
  cases o <;> dsimp only [Option.elim] <;> infer_instance

/-- Attach a callee context requirement `calleeCtx` to `spec.pre` so caller-polymorphic `@[fn_spec]`
    entries unify `callerCtx` first and then match `calleeCtx` atoms from the caller's persistent
    context during `sym_call`. -/
@[expose] def AbiSpec.withPersCtx (calleeCtx : SepProp) (spec : AbiSpec) : AbiSpec where
  stackNeed := spec.stackNeed
  pre       := fun rb => calleeCtx ∗ spec.pre rb
  post      := spec.post

theorem AbiSpec.withPersCtx_frameX16 {calleeCtx : SepProp} {spec : AbiSpec}
    (hx16 : spec.FrameX16) :
    (AbiSpec.withPersCtx calleeCtx spec).FrameX16 :=
  ⟨fun rb v => by simp [AbiSpec.withPersCtx, hx16.1 rb v],
   fun rb rb' v => by simp [AbiSpec.withPersCtx, hx16.2 rb rb' v]⟩

theorem AbiSpec.withPersCtx_frameX30 {calleeCtx : SepProp} {spec : AbiSpec}
    (hx30 : spec.FrameX30) :
    (AbiSpec.withPersCtx calleeCtx spec).FrameX30 :=
  ⟨fun rb v => by simp [AbiSpec.withPersCtx, hx30.1 rb v],
   fun rb rb' v => by simp [AbiSpec.withPersCtx, hx30.2 rb rb' v]⟩

/-- Attach an optional range-extension veneer requirement (`none` → `emp`, `some v` →
    `VeneerLoaded v targetAddr`) together with `calleeCtx` onto `spec.pre`.
    Uses primitive `Option.casesOn` so `sym_call`'s `iota := true` simplifier reduces `none` and
    `some v` directly without auxiliary `match_1` equation lemmas. -/
@[expose] def AbiSpec.withOptVeneerCtx (venOpt : Option (BitVec 64))
    (targetAddr : BitVec 64) (calleeCtx : SepProp) (spec : AbiSpec) : AbiSpec where
  stackNeed := spec.stackNeed
  pre       := fun rb =>
    Option.casesOn venOpt emp (fun v => ObjLink.VeneerLoaded v targetAddr) ∗
    calleeCtx ∗ spec.pre rb
  post      := spec.post

theorem AbiSpec.withOptVeneerCtx_frameX16 {venOpt : Option (BitVec 64)}
    {targetAddr : BitVec 64} {calleeCtx : SepProp} {spec : AbiSpec}
    (hx16 : spec.FrameX16) :
    (AbiSpec.withOptVeneerCtx venOpt targetAddr calleeCtx spec).FrameX16 :=
  ⟨fun rb v => by simp [AbiSpec.withOptVeneerCtx, hx16.1 rb v],
   fun rb rb' v => by simp [AbiSpec.withOptVeneerCtx, hx16.2 rb rb' v]⟩

theorem AbiSpec.withOptVeneerCtx_frameX30 {venOpt : Option (BitVec 64)}
    {targetAddr : BitVec 64} {calleeCtx : SepProp} {spec : AbiSpec}
    (hx30 : spec.FrameX30) :
    (AbiSpec.withOptVeneerCtx venOpt targetAddr calleeCtx spec).FrameX30 :=
  ⟨fun rb v => by simp [AbiSpec.withOptVeneerCtx, hx30.1 rb v],
   fun rb rb' v => by simp [AbiSpec.withOptVeneerCtx, hx30.2 rb rb' v]⟩

/-! ## 2. Kernel Bridge Lemmas for Symbol & `.jump26` Trampoline Lifting -/

/-- Rewrite the context expression of `AbiCallOk` along a propositional equality. -/
theorem AbiCallOk.congr_ctx {onExit : ProcessOutcome → Prop} {entry : BitVec 64}
    {ctx₁ ctx₂ : SepProp} {spec : AbiSpec} {flavor : AbiFlavor}
    (heq : ctx₁ = ctx₂)
    (hok : AbiCallOk onExit entry ctx₁ spec flavor) :
    AbiCallOk onExit entry ctx₂ spec flavor :=
  heq ▸ hok

/-- Lift an `AbiCallOk` contract at `entry` to `pl.symAddr sym` given `hsym : pl.symAddr sym = entry`. -/
theorem AbiCallOk.of_sym_eq {onExit : ProcessOutcome → Prop}
    {pl : ObjLink.LinkPlacement} {sym : String} {entry : BitVec 64}
    {ctx : SepProp} {spec : AbiSpec} {flavor : AbiFlavor}
    (hsym : pl.symAddr sym = entry)
    (hok : AbiCallOk onExit entry ctx spec flavor) :
    AbiCallOk onExit (pl.symAddr sym) ctx spec flavor :=
  hsym ▸ hok

/-- Re-package `AbiCallOk onExit entry calleeCtx spec flavor` with an arbitrary `callerCtx : SepProp` by
    moving `calleeCtx` into `AbiSpec.withPersCtx calleeCtx spec`. -/
theorem AbiCallOk.to_any_caller_ctx {onExit : ProcessOutcome → Prop} {entry : BitVec 64}
    {calleeCtx callerCtx : SepProp} {spec : AbiSpec} {flavor : AbiFlavor}
    (hok : AbiCallOk onExit entry calleeCtx spec flavor) :
    AbiCallOk onExit entry callerCtx (AbiSpec.withPersCtx calleeCtx spec) flavor := by
  refine AbiCallOk.def_iff.mpr fun rb cap hsp hle => ?_
  have hpre :
      (callerCtx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ (calleeCtx ∗ spec.pre rb)) ⊢
        (calleeCtx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) := by
    refine Entails.trans (sepConj_elim_right callerCtx _) ?_
    have heq :
        (regsOwn rb ∗ StackBelow rb.sp cap ∗ (calleeCtx ∗ spec.pre rb)) =
          (calleeCtx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) := by
      ac_rfl
    exact Entails.of_eq heq
  exact Reaches.mono_pre hpre (AbiCallOk.def_iff.mp hok rb cap hsp hle)

/-- Inverse of `AbiCallOk.to_any_caller_ctx`: absorb `calleeCtx` from `AbiSpec.withPersCtx` back
    into `outerCtx ∗ calleeCtx`. -/
theorem AbiCallOk.absorb_pers_ctx {onExit : ProcessOutcome → Prop} {entry : BitVec 64}
    {outerCtx calleeCtx : SepProp} {spec : AbiSpec} {flavor : AbiFlavor}
    (hok : AbiCallOk onExit entry outerCtx (AbiSpec.withPersCtx calleeCtx spec) flavor) :
    AbiCallOk onExit entry (outerCtx ∗ calleeCtx) spec flavor := by
  refine AbiCallOk.def_iff.mpr fun rb cap hsp hle => ?_
  have hpre :
      ((outerCtx ∗ calleeCtx) ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) =
        (outerCtx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ (calleeCtx ∗ spec.pre rb)) := by
    ac_rfl
  rw [hpre]
  exact AbiCallOk.def_iff.mp hok rb cap hsp hle

/-- Keep `atomCtx` as the `AbiCallOk` context (so `sym_call` unifies `pl` against the caller's
    `CodeAtomLoaded` atom) while moving `restCtx` into `AbiSpec.withPersCtx restCtx spec`. -/
theorem AbiCallOk.keep_atom_pers_ctx {onExit : ProcessOutcome → Prop}
    {entry : BitVec 64} {atomCtx restCtx : SepProp} {spec : AbiSpec} {flavor : AbiFlavor}
    (hok : AbiCallOk onExit entry (atomCtx ∗ restCtx) spec flavor) :
    AbiCallOk onExit entry atomCtx (AbiSpec.withPersCtx restCtx spec) flavor := by
  refine AbiCallOk.def_iff.mpr fun rb cap hsp hle => ?_
  dsimp only [AbiSpec.withPersCtx] at hle ⊢
  have hpre :
      (atomCtx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ (restCtx ∗ spec.pre rb)) =
        ((atomCtx ∗ restCtx) ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) := by
    ac_rfl
  rw [hpre]
  exact AbiCallOk.def_iff.mp hok rb cap hsp hle

/-- Keep `atomCtx` as the `AbiCallOk` context (so `sym_call` unifies `pl` against the caller's
    `CodeAtomLoaded` atom) while moving the optional range-extension veneer and `calleeCtx` into
    `AbiSpec.withOptVeneerCtx`. -/
theorem AbiCallOk.keep_atom_opt_veneer_ctx {onExit : ProcessOutcome → Prop}
    {entry : BitVec 64} {venOpt : Option (BitVec 64)} {targetAddr : BitVec 64}
    {atomCtx calleeCtx : SepProp} {spec : AbiSpec} {flavor : AbiFlavor}
    (hok : AbiCallOk onExit entry
      (atomCtx ∗ venOpt.elim emp (fun v => ObjLink.VeneerLoaded v targetAddr) ∗ calleeCtx) spec flavor) :
    AbiCallOk onExit entry atomCtx
      (AbiSpec.withOptVeneerCtx venOpt targetAddr calleeCtx spec) flavor := by
  cases venOpt with
  | none =>
    dsimp only [Option.elim] at hok
    refine AbiCallOk.def_iff.mpr fun rb cap hsp hle => ?_
    dsimp only [AbiSpec.withOptVeneerCtx] at hle ⊢
    have hpre :
        (atomCtx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗
          (emp ∗ calleeCtx ∗ spec.pre rb)) =
        ((atomCtx ∗ emp ∗ calleeCtx) ∗
          regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) := by
      ac_rfl
    rw [hpre]
    exact AbiCallOk.def_iff.mp hok rb cap hsp hle
  | some v =>
    dsimp only [Option.elim] at hok
    refine AbiCallOk.def_iff.mpr fun rb cap hsp hle => ?_
    dsimp only [AbiSpec.withOptVeneerCtx] at hle ⊢
    have hpre :
        (atomCtx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗
          (ObjLink.VeneerLoaded v targetAddr ∗ calleeCtx ∗ spec.pre rb)) =
        ((atomCtx ∗ ObjLink.VeneerLoaded v targetAddr ∗ calleeCtx) ∗
          regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) := by
      ac_rfl
    rw [hpre]
    exact AbiCallOk.def_iff.mp hok rb cap hsp hle

/-- Re-package a veneer-aware trampoline contract into `AbiSpec.withOptVeneerCtx` for arbitrary
    `callerCtx : SepProp`. -/
theorem AbiCallOk.to_any_caller_opt_veneer_ctx {onExit : ProcessOutcome → Prop}
    {entry : BitVec 64} {venOpt : Option (BitVec 64)} {targetAddr : BitVec 64}
    {atomCtx calleeCtx callerCtx : SepProp} {spec : AbiSpec} {flavor : AbiFlavor}
    (hok : AbiCallOk onExit entry
      (atomCtx ∗ venOpt.elim emp (fun v => ObjLink.VeneerLoaded v targetAddr) ∗ calleeCtx) spec flavor) :
    AbiCallOk onExit entry callerCtx
      (AbiSpec.withOptVeneerCtx venOpt targetAddr (atomCtx ∗ calleeCtx) spec) flavor := by
  cases venOpt with
  | none =>
    dsimp only [Option.elim] at hok
    refine AbiCallOk.def_iff.mpr fun rb cap hsp hle => ?_
    dsimp only [AbiSpec.withOptVeneerCtx] at hle ⊢
    have hpre :
        (callerCtx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗
          (emp ∗ (atomCtx ∗ calleeCtx) ∗ spec.pre rb)) ⊢
          ((atomCtx ∗ emp ∗ calleeCtx) ∗
            regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) := by
      refine Entails.trans (sepConj_elim_right callerCtx _) ?_
      have heq :
          (regsOwn rb ∗ StackBelow rb.sp cap ∗
            (emp ∗ (atomCtx ∗ calleeCtx) ∗ spec.pre rb)) =
          ((atomCtx ∗ emp ∗ calleeCtx) ∗
            regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) := by
        ac_rfl
      exact Entails.of_eq heq
    exact Reaches.mono_pre hpre (AbiCallOk.def_iff.mp hok rb cap hsp hle)
  | some v =>
    dsimp only [Option.elim] at hok
    refine AbiCallOk.def_iff.mpr fun rb cap hsp hle => ?_
    dsimp only [AbiSpec.withOptVeneerCtx] at hle ⊢
    have hpre :
        (callerCtx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗
          (ObjLink.VeneerLoaded v targetAddr ∗ (atomCtx ∗ calleeCtx) ∗ spec.pre rb)) ⊢
          ((atomCtx ∗ ObjLink.VeneerLoaded v targetAddr ∗ calleeCtx) ∗
            regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) := by
      refine Entails.trans (sepConj_elim_right callerCtx _) ?_
      have heq :
          (regsOwn rb ∗ StackBelow rb.sp cap ∗
            (ObjLink.VeneerLoaded v targetAddr ∗ (atomCtx ∗ calleeCtx) ∗ spec.pre rb)) =
          ((atomCtx ∗ ObjLink.VeneerLoaded v targetAddr ∗ calleeCtx) ∗
            regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) := by
        ac_rfl
      exact Entails.of_eq heq
    exact Reaches.mono_pre hpre (AbiCallOk.def_iff.mp hok rb cap hsp hle)

/-- `emp`-specialized variant of `AbiCallOk.to_any_caller_opt_veneer_ctx` when the callee's own
    context is `emp` (so `venSymBody` has context `atomCtx ∗ venOpt.elim ...`). -/
theorem AbiCallOk.to_any_caller_opt_veneer_ctx_emp {onExit : ProcessOutcome → Prop}
    {entry : BitVec 64} {venOpt : Option (BitVec 64)} {targetAddr : BitVec 64}
    {atomCtx callerCtx : SepProp} {spec : AbiSpec} {flavor : AbiFlavor}
    (hok : AbiCallOk onExit entry
      (atomCtx ∗ venOpt.elim emp (fun v => ObjLink.VeneerLoaded v targetAddr)) spec flavor) :
    AbiCallOk onExit entry callerCtx
      (AbiSpec.withOptVeneerCtx venOpt targetAddr atomCtx spec) flavor := by
  cases venOpt with
  | none =>
    dsimp only [Option.elim] at hok
    refine AbiCallOk.def_iff.mpr fun rb cap hsp hle => ?_
    dsimp only [AbiSpec.withOptVeneerCtx] at hle ⊢
    have hpre :
        (callerCtx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗
          (emp ∗ atomCtx ∗ spec.pre rb)) ⊢
          ((atomCtx ∗ emp) ∗
            regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) := by
      refine Entails.trans (sepConj_elim_right callerCtx _) ?_
      have heq :
          (regsOwn rb ∗ StackBelow rb.sp cap ∗
            (emp ∗ atomCtx ∗ spec.pre rb)) =
          ((atomCtx ∗ emp) ∗
            regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) := by
        ac_rfl
      exact Entails.of_eq heq
    exact Reaches.mono_pre hpre (AbiCallOk.def_iff.mp hok rb cap hsp hle)
  | some v =>
    dsimp only [Option.elim] at hok
    refine AbiCallOk.def_iff.mpr fun rb cap hsp hle => ?_
    dsimp only [AbiSpec.withOptVeneerCtx] at hle ⊢
    have hpre :
        (callerCtx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗
          (ObjLink.VeneerLoaded v targetAddr ∗ atomCtx ∗ spec.pre rb)) ⊢
          ((atomCtx ∗ ObjLink.VeneerLoaded v targetAddr) ∗
            regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) := by
      refine Entails.trans (sepConj_elim_right callerCtx _) ?_
      have heq :
          (regsOwn rb ∗ StackBelow rb.sp cap ∗
            (ObjLink.VeneerLoaded v targetAddr ∗ atomCtx ∗ spec.pre rb)) =
          ((atomCtx ∗ ObjLink.VeneerLoaded v targetAddr) ∗
            regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) := by
        ac_rfl
      exact Entails.of_eq heq
    exact Reaches.mono_pre hpre (AbiCallOk.def_iff.mp hok rb cap hsp hle)

/-- Lift a callee symbol contract across a 1-instruction `.jump26` unconditional `B targetSym`
    trampoline `atom` when `pl.veneerAt atom.id 0 = none`. -/
theorem aliasAtom_jump26_ok {onExit : ProcessOutcome → Prop}
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {targetSym : String}
    {calleeCtx : SepProp} {spec : AbiSpec} {flavor : AbiFlavor}
    (hrel : ObjLink.relocSiteAt atom.relocs 0 =
      some { offset := 0, kind := .jump26, target := .sym targetSym false, addend := 0 } := by decide)
    (hw0 : (Arm64.word32OfBytesLE atom.bytes 0) &&& 0xfc000000#32 = 0x14000000#32 := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hven : pl.veneerAt atom.id 0 = none)
    (hok : AbiCallOk onExit (pl.symAddr targetSym) calleeCtx spec flavor) :
    AbiCallOk onExit (pl.atomAddr atom.id)
      (ObjLink.CodeAtomLoaded atom pl ∗ calleeCtx) spec flavor := by
  apply AbiCallOk.absorb_pers_ctx
  refine AbiCallOk.def_iff.mpr fun rb cap hsp hcap => ?_
  have hpc : pl.atomAddr atom.id + BitVec.ofNat 64 0 = pl.atomAddr atom.id :=
    BitVec.add_zero _
  rw [← hpc]
  have hcall_tgt :
      pl.callTarget atom.id 0 (.sym targetSym false) = pl.symAddr targetSym := by
    simp [ObjLink.LinkPlacement.callTarget, hven, ObjLink.LinkPlacement.targetBase]
  have hok_outer :
      AbiCallOk onExit (pl.callTarget atom.id 0 (.sym targetSym false))
        (ObjLink.CodeAtomLoaded atom pl) (AbiSpec.withPersCtx calleeCtx spec) flavor := by
    rw [hcall_tgt]
    exact AbiCallOk.to_any_caller_ctx hok
  exact ObjLink.step_atom_tail_jump26
    (ctx := ObjLink.CodeAtomLoaded atom pl)
    (r := { offset := 0, kind := .jump26, target := .sym targetSym false, addend := 0 })
    Entails.rfl hrel rfl rfl rfl hw0 halign_atom hsp hcap hok_outer

/-- Extract 4-byte alignment `v.toNat % 4 = 0` of a `.jump26` range-extension veneer `v` directly
    from `CodeAtomLoaded atom pl` (via `BranchInRange (pl.atomAddr atom.id) v`). -/
private theorem codeAtomLoaded_jump26_veneer_align4
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement}
    {targetSym : String} {v : BitVec 64}
    (hrel : ObjLink.relocSiteAt atom.relocs 0 =
      some { offset := 0, kind := .jump26, target := .sym targetSym false, addend := 0 })
    (halign_atom : Nat.max atom.align 4 % 4 = 0)
    (hven : pl.veneerAt atom.id 0 = some v) :
    ObjLink.CodeAtomLoaded atom pl ⊢ ⌜v.toNat % 4 = 0⌝ := by
  have hstand : ObjLink.isStandaloneRelocOffset atom 0 = true :=
    ObjLink.isStandaloneRelocOffset_of_kind hrel
      (fun h => nomatch h) (fun h => nomatch h) (fun h => nomatch h) (fun h => nomatch h)
      (fun h => nomatch h) (fun h => nomatch h)
  refine Entails.trans (ObjLink.codeAtomLoaded_word_singleReloc hrel hstand halign_atom) ?_
  apply sepExists_elim
  intro wElf
  apply pure_sepConj_elim_left
  intro ⟨hprop, halign_pc⟩
  have hsr := (ObjLink.singleRelocRealizesWord_iff _ _ _ _ _ _ _).mpr hprop
  simp only [ObjLink.singleRelocRealizesWord, ObjLink.LinkPlacement.isUndefWeakTarget,
    ObjLink.LinkPlacement.resolveTarget_zero, hven, Option.getD_some,
    Bool.false_eq_true, ↓reduceIte, Bool.and_eq_true, ObjLink.branchInRangeBV_iff] at hsr
  have hd : (v - (pl.atomAddr atom.id + BitVec.ofNat 64 0)).toNat % 4 = 0 := hsr.1.1
  have hv_lt : v.toNat < 2 ^ 64 := v.isLt
  have hp_lt : (pl.atomAddr atom.id + BitVec.ofNat 64 0).toNat < 2 ^ 64 :=
    (pl.atomAddr atom.id + BitVec.ofNat 64 0).isLt
  rw [BitVec.toNat_sub] at hd
  change ((2 ^ 64 - (pl.atomAddr atom.id + BitVec.ofNat 64 0).toNat + v.toNat) % 2 ^ 64) % 4 = 0 at hd
  exact pure_intro (by omega)

/-- Lift a `FrameX16` callee symbol contract across a 1-instruction `.jump26` unconditional
    `B targetSym` trampoline `atom` with general optional veneer support
    `(pl.veneerAt atom.id 0).elim emp (fun v => VeneerLoaded v (pl.symAddr targetSym))`. -/
theorem aliasAtom_jump26_veneer_ok {onExit : ProcessOutcome → Prop}
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement} {targetSym : String}
    {calleeCtx : SepProp} {spec : AbiSpec} {flavor : AbiFlavor}
    (hx16 : spec.FrameX16)
    (hrel : ObjLink.relocSiteAt atom.relocs 0 =
      some { offset := 0, kind := .jump26, target := .sym targetSym false, addend := 0 } := by decide)
    (hw0 : (Arm64.word32OfBytesLE atom.bytes 0) &&& 0xfc000000#32 = 0x14000000#32 := by decide)
    (halign_atom : Nat.max atom.align 4 % 4 = 0 := by decide)
    (hok : AbiCallOk onExit (pl.symAddr targetSym) calleeCtx spec flavor) :
    AbiCallOk onExit (pl.atomAddr atom.id)
      (ObjLink.CodeAtomLoaded atom pl ∗
        (pl.veneerAt atom.id 0).elim emp (fun v => ObjLink.VeneerLoaded v (pl.symAddr targetSym)) ∗
        calleeCtx)
      spec flavor := by
  cases hven : pl.veneerAt atom.id 0 with
  | none =>
    dsimp only [Option.elim]
    have hnone := aliasAtom_jump26_ok hrel hw0 halign_atom hven hok
    have hctx_eq :
        (ObjLink.CodeAtomLoaded atom pl ∗ calleeCtx) =
          (ObjLink.CodeAtomLoaded atom pl ∗ emp ∗ calleeCtx) := by
      simp
    exact AbiCallOk.congr_ctx hctx_eq hnone
  | some v =>
    dsimp only [Option.elim]
    let outerCtx := ObjLink.CodeAtomLoaded atom pl ∗ ObjLink.VeneerLoaded v (pl.symAddr targetSym)
    have hctx_assoc :
        (outerCtx ∗ calleeCtx) =
          (ObjLink.CodeAtomLoaded atom pl ∗
            ObjLink.VeneerLoaded v (pl.symAddr targetSym) ∗ calleeCtx) := by
      dsimp only [outerCtx]
      ac_rfl
    apply AbiCallOk.congr_ctx hctx_assoc
    apply AbiCallOk.absorb_pers_ctx
    refine AbiCallOk.def_iff.mpr fun rb cap hsp hcap => ?_
    have hpure_v :
        (outerCtx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ (calleeCtx ∗ spec.pre rb)) ⊢
          ⌜v.toNat % 4 = 0⌝ :=
      Entails.trans (sepConj_elim_left outerCtx _)
        (Entails.trans (sepConj_elim_left _ _)
          (codeAtomLoaded_jump26_veneer_align4 hrel halign_atom hven))
    refine Reaches.with_pure_from_pre hpure_v fun hv_align4 => ?_
    have hok_callee :
        AbiCallOk onExit (pl.symAddr targetSym) outerCtx (AbiSpec.withPersCtx calleeCtx spec) flavor :=
      AbiCallOk.to_any_caller_ctx hok
    have hven_in_outer : outerCtx ⊢ ObjLink.VeneerLoaded v (pl.symAddr targetSym) :=
      sepConj_elim_right _ _
    have hok_ven :
        AbiCallOk onExit v outerCtx (AbiSpec.withPersCtx calleeCtx spec) flavor :=
      ObjLink.veneerLoaded_abiCallOk hven_in_outer
        (AbiSpec.withPersCtx_frameX16 hx16) hok_callee hv_align4
    have hcall_tgt : pl.callTarget atom.id 0 (.sym targetSym false) = v := by
      simp [ObjLink.LinkPlacement.callTarget, hven]
    rw [← hcall_tgt] at hok_ven
    have hpc : pl.atomAddr atom.id + BitVec.ofNat 64 0 = pl.atomAddr atom.id :=
      BitVec.add_zero _
    rw [← hpc]
    exact ObjLink.step_atom_tail_jump26
      (ctx := outerCtx)
      (r := { offset := 0, kind := .jump26, target := .sym targetSym false, addend := 0 })
      (sepConj_elim_left _ _) hrel rfl rfl rfl hw0 halign_atom hsp hcap hok_ven

end Carbon

end

@[expose] public meta section

namespace Carbon

open Lean Elab Command Meta

/-! ## 3. Kernel Declaration & `@[fn_spec]` Registration Helper -/

/-- Kernel-check and register a derived theorem `declShortName` (in the current namespace,
    honoring `public section` / `private` visibility, and optionally registering `declName`
    in `fnSpecExt` under `fnSpecSym?`). -/
def elabDerivedTheorem (declShortName : Name) (levelParams : List Name)
    (thmType thmVal : Expr) (fnSpecSym? : Option String) (isPrivate : Bool) : CommandElabM Unit := do
  runTermElabM fun _ => do
    check thmType
    check thmVal
    unless (← isDefEq (← inferType thmVal) thmType) do
      throwError "`#derive_fn_specs`: internal type mismatch for `{declShortName}`"
  let scope ← getScope
  let exportDecl := scope.isPublic && !isPrivate
  let curNs ← getCurrNamespace
  let env ← getEnv
  let baseFullName := curNs ++ declShortName
  let declName := if exportDecl then baseFullName else Lean.mkPrivateName env baseFullName
  liftCoreM do
    Lean.withExporting (isExporting := exportDecl) do
      addDecl (.thmDecl {
        name := declName
        levelParams := levelParams
        type := thmType
        value := thmVal
      })
    enableRealizationsForConst declName
  if let some sym := fnSpecSym? then
    modifyEnv fun env => fnSpecExt.addEntry env { sym, declName }

/-! ## 4. Meta Helpers for `AbiCallOk` Telescopes & 1-Instruction `.jump26` Inspection -/

/-- Sanitize an ELF symbol name into a clean Lean identifier stem (stripping leading underscores
    when non-empty and replacing non-alphanumeric characters with `_`). -/
def sanitizeSymIdent (sym : String) : String := Id.run do
  let mut chars : Array Char := #[]
  for c in sym.toList do
    if c.isAlphanum || c == '_' then
      chars := chars.push c
    else
      chars := chars.push '_'
  let raw := String.ofList chars.toList
  let trimmed := (raw.dropWhile (· == '_')).toString
  let stem := if trimmed.isEmpty then (if raw.isEmpty then "fn" else raw) else trimmed
  if stem.front.isDigit then s!"fn_{stem}" else stem

/-- Open outer `∀` binders of `ty` without unfolding `AbiCallOk`, passing
    `(xs, appPrf, onExit, entry, ctx, spec, flavor)` to `k` in `TermElabM`. -/
partial def withAbiCallOkTelescope {α : Type} (headPrf : Expr) (ty : Expr)
    (k : Array Expr → Expr → Expr → Expr → Expr → Expr → Expr → TermElabM α)
    (xs : Array Expr := #[]) : TermElabM α := do
  let tyC := (← instantiateMVars ty).cleanupAnnotations
  if tyC.isAppOfArity ``AbiCallOk 5 then
    return (← k xs headPrf (tyC.getArg! 0) (tyC.getArg! 1) (tyC.getArg! 2) (tyC.getArg! 3) (tyC.getArg! 4))
  match tyC with
  | .forallE nm dom body bi =>
    withLocalDecl nm bi dom fun x =>
      withAbiCallOkTelescope (mkApp headPrf x) (body.instantiate1 x) k (xs.push x)
  | _ =>
    let tyW ← withReducible (whnf tyC)
    if tyW != tyC then
      withAbiCallOkTelescope headPrf tyW k xs
    else
      throwError "`#derive_fn_specs`: expected theorem concluding `AbiCallOk ...`, got:\n  {tyC}"

/-- Mark any free variables in `cands` as implicit `{...}` in the local context during `act`. -/
def withImplicitIfFVar {m : Type → Type} [MonadControlT MetaM m] [Monad m] [MonadLiftT MetaM m]
    {α : Type} (cands : Array Expr) (act : m α) : m α := do
  let mut lctx ← (getLCtx : MetaM LocalContext)
  for e in cands do
    let ec := e.cleanupAnnotations
    if ec.isFVar then
      if (lctx.find? ec.fvarId!).isSome then
        lctx := lctx.setBinderInfo ec.fvarId! .implicit
  let insts ← (getLocalInstances : MetaM LocalInstances)
  withLCtx lctx insts act

/-- Mark any free variables in `cands` as explicit `(...)` in the local context during `act`. -/
def withExplicitIfFVar {m : Type → Type} [MonadControlT MetaM m] [Monad m] [MonadLiftT MetaM m]
    {α : Type} (cands : Array Expr) (act : m α) : m α := do
  let mut lctx ← (getLCtx : MetaM LocalContext)
  for e in cands do
    let ec := e.cleanupAnnotations
    if ec.isFVar then
      if (lctx.find? ec.fvarId!).isSome then
        lctx := lctx.setBinderInfo ec.fvarId! .default
  let insts ← (getLocalInstances : MetaM LocalInstances)
  withLCtx lctx insts act

/-- Choose the clean insertion index for a new `Prop` hypothesis whose type only mentions FVars
    already bound before that index, placing it right before the trailing `Prop` hypotheses. -/
def choosePropInsertIdx (xs : Array Expr) (propTy : Expr) : MetaM Nat := do
  let mut minIdx := 0
  for i in [0 : xs.size] do
    let fv := xs[i]!.fvarId!
    if propTy.containsFVar fv then
      minIdx := i + 1
  for i in [minIdx : xs.size] do
    let xTy ← inferType xs[i]!
    if (← isProp xTy) then
      return i
  return xs.size

/-- Locate the `pl : ObjLink.LinkPlacement` expression from `entryExpr` or `xs`. -/
def findLinkPlacementExpr (xs : Array Expr) (entryExpr : Expr) : MetaM Expr := do
  let ec := entryExpr.cleanupAnnotations
  if ec.isAppOfArity ``ObjLink.LinkPlacement.atomAddr 2 ||
     ec.isAppOfArity ``ObjLink.LinkPlacement.symAddr 2 then
    return ec.getArg! 0
  let ew := (← whnfR entryExpr).cleanupAnnotations
  if ew.isAppOfArity ``ObjLink.LinkPlacement.atomAddr 2 ||
     ew.isAppOfArity ``ObjLink.LinkPlacement.symAddr 2 then
    return ew.getArg! 0
  for x in xs do
    let xTy := (← inferType x).cleanupAnnotations
    if xTy.isConstOf ``ObjLink.LinkPlacement then
      return x
  throwError "`#derive_fn_specs`: could not locate `pl : ObjLink.LinkPlacement` in `{entryExpr}`"

/-- Inspect a `CodeAtom` expression to check whether it is a 1-instruction unconditional `B targetSym`
    (`.jump26` at offset `0`, `addend = 0`, non-weak symbol target), returning
    `(targetSym, hrelPrf, hw0Prf, halignPrf)`. -/
def inspectJump26AliasAtom? (atomExpr : Expr) :
    MetaM (Except MessageData (String × Expr × Expr × Expr)) := do
  let relocsW ← withTransparency .all (whnf (mkApp (Lean.mkConst ``ObjLink.CodeAtom.relocs) atomExpr))
  unless relocsW.isAppOfArity ``List.cons 3 do
    return .error m!"atom `{atomExpr}` has empty or unreduced `relocs` (expected single `.jump26` at offset 0)"
  let rExpr := relocsW.getArg! 1
  let restW ← withTransparency .all (whnf (relocsW.getArg! 2))
  unless restW.isAppOfArity ``List.nil 1 do
    return .error m!"atom `{atomExpr}` has more than 1 relocation (expected single `.jump26` trampoline)"
  let offW ← withTransparency .all (whnf (mkApp (Lean.mkConst ``ObjLink.RelocSite.offset) rExpr))
  unless offW.rawNatLit? == some 0 || offW.isConstOf ``Nat.zero do
    return .error m!"atom `{atomExpr}` relocation is at offset `{offW}`, expected `0`"
  let kindW ← withTransparency .all (whnf (mkApp (Lean.mkConst ``ObjLink.RelocSite.kind) rExpr))
  unless kindW.isConstOf ``Arm64.Obj.RelocKind.jump26 do
    return .error m!"atom `{atomExpr}` relocation kind is `{kindW}`, expected `.jump26`"
  let tgtW ← withTransparency .all (whnf (mkApp (Lean.mkConst ``ObjLink.RelocSite.target) rExpr))
  unless tgtW.isAppOfArity ``ObjLink.TargetRef.sym 2 do
    return .error m!"atom `{atomExpr}` `.jump26` target `{tgtW}` is not a `TargetRef.sym`"
  let some targetSym ← SymExecImpl.evalClosedString? (tgtW.getArg! 0)
    | return .error m!"atom `{atomExpr}` target symbol `{tgtW.getArg! 0}` is not a closed string literal"
  let weakW ← withTransparency .all (whnf (tgtW.getArg! 1))
  unless weakW.isConstOf ``Bool.false do
    return .error m!"atom `{atomExpr}` target `{targetSym}` is a weak symbol (`isWeak = true`)"
  let bv8Ty := mkApp (Lean.mkConst ``BitVec) (mkNatLit 8)
  let bytesExpr := mkApp (Lean.mkConst ``ObjLink.CodeAtom.bytes) atomExpr
  let lenProp ← mkEq (mkApp2 (Lean.mkConst ``List.length [Level.zero]) bv8Ty bytesExpr) (mkNatLit 4)
  let lenOk : Bool ← (try let _ ← mkDecideProof lenProp; Pure.pure true catch _ => Pure.pure false)
  if !lenOk then
    return .error m!"atom `{atomExpr}` does not have `bytes.length = 4` (expected 1-instruction trampoline)"
  let expectedRel := mkApp4 (Lean.mkConst ``ObjLink.RelocSite.mk)
    (mkNatLit 0)
    (Lean.mkConst ``Arm64.Obj.RelocKind.jump26)
    (mkApp2 (Lean.mkConst ``ObjLink.TargetRef.sym) (mkStrLit targetSym) (Lean.mkConst ``Bool.false))
    (mkIntLit 0)
  let relProp ← mkEq
    (mkApp2 (Lean.mkConst ``ObjLink.relocSiteAt) (mkApp (Lean.mkConst ``ObjLink.CodeAtom.relocs) atomExpr) (mkNatLit 0))
    (mkApp2 (Lean.mkConst ``Option.some [Level.zero]) (Lean.mkConst ``ObjLink.RelocSite) expectedRel)
  let hrelPrf ← (try mkDecideProof relProp catch _ =>
    throwError "`#derive_fn_specs`: failed `relocSiteAt` check on `{atomExpr}` (verify `addend = 0`)")
  let w0Expr := mkApp2 (Lean.mkConst ``Arm64.word32OfBytesLE) bytesExpr (mkNatLit 0)
  let maskExpr ← mkAppM ``HAnd.hAnd
    #[w0Expr, mkApp2 (Lean.mkConst ``BitVec.ofNat) (mkNatLit 32) (mkNatLit 0xfc000000)]
  let bOpcExpr := mkApp2 (Lean.mkConst ``BitVec.ofNat) (mkNatLit 32) (mkNatLit 0x14000000)
  let w0Prop ← mkEq maskExpr bOpcExpr
  let hw0Prf ← (try mkDecideProof w0Prop catch _ =>
    throwError "`#derive_fn_specs`: instruction in `{atomExpr}` is not an unconditional `B` (`0x14000000`)")
  let alignMod ← mkAppM ``HMod.hMod
    #[mkApp2 (Lean.mkConst ``Nat.max) (mkApp (Lean.mkConst ``ObjLink.CodeAtom.align) atomExpr) (mkNatLit 4),
      mkNatLit 4]
  let alignProp ← mkEq alignMod (mkNatLit 0)
  let halignPrf ← (try mkDecideProof alignProp catch _ =>
    throwError "`#derive_fn_specs`: `Nat.max {atomExpr}.align 4 % 4 = 0` failed")
  return .ok (targetSym, hrelPrf, hw0Prf, halignPrf)

/-- Unfold exposed `AbiSpec` definitions inside `specExpr` to explicit `AbiSpec.mk` constructors
    when definitionally equal, so `sym_call`'s single-pass `proj := true` simplifier reduces even
    0-ary `@[expose] def mySpec : AbiSpec` constants inside `AbiSpec.withPersCtx` and
    `AbiSpec.withOptVeneerCtx`. -/
partial def normalizeCallSpecExpr (specExpr : Expr) (fuel : Nat := 8) : MetaM Expr := do
  if fuel == 0 then return specExpr
  let w ← whnf specExpr
  if w.isAppOfArity ``AbiSpec.mk 3 then
    if (← isDefEq specExpr w) then
      let needE := w.getArg! 0
      let preE ← Meta.transform (w.getArg! 1) (pre := fun sub => do
        if sub.isAppOfArity ``AbiSpec.pre 2 then
          let inner ← normalizeCallSpecExpr (sub.getArg! 0) (fuel - 1)
          if inner != sub.getArg! 0 then
            let p' ← whnfR (mkApp2 (Lean.mkConst ``AbiSpec.pre) inner (sub.getArg! 1))
            if (← isDefEq sub p') then return .done p'
        return .continue)
      let postE ← Meta.transform (w.getArg! 2) (pre := fun sub => do
        if sub.isAppOfArity ``AbiSpec.post 3 then
          let inner ← normalizeCallSpecExpr (sub.getArg! 0) (fuel - 1)
          if inner != sub.getArg! 0 then
            let p' ← whnfR (mkApp3 (Lean.mkConst ``AbiSpec.post) inner (sub.getArg! 1) (sub.getArg! 2))
            if (← isDefEq sub p') then return .done p'
        return .continue)
      let cand := mkApp3 (Lean.mkConst ``AbiSpec.mk) needE preE postE
      if (← isDefEq specExpr cand) then
        return cand
      return w
  return specExpr

/-- Emit a warning when `#derive_fn_specs` exports a public contract whose head `AbiSpec`
    definition lacks `@[expose]` (which would leave `.pre`/`.post`/`.stackNeed` opaque in
    downstream `module` imports). -/
def warnIfAbiSpecNotExposed (specExpr : Expr) (exportDecl : Bool) : TermElabM Unit := do
  if !exportDecl then return
  if let some specName := specExpr.cleanupAnnotations.getAppFn.constName? then
    if specName == ``AbiSpec.mk then return
    let isDefPriv ← Lean.withExporting (isExporting := false) do
      match (← getEnv).find? specName with
      | some cinfo => Pure.pure (cinfo.isDefinition && cinfo.hasValue)
      | none => Pure.pure false
    if isDefPriv then
      let isDefPub ← Lean.withExporting (isExporting := true) do
        match (← getEnv).find? specName with
        | some cinfo => Pure.pure (cinfo.isDefinition && cinfo.hasValue)
        | none => Pure.pure false
      if !isDefPub then
        logWarning m!"`#derive_fn_specs`: target `AbiSpec` `{specName}` lacks `@[expose]`; mark it `@[expose]` so downstream modules can reduce `.pre`/`.post`/`.stackNeed` in `sym_call`"

/-! ## 5. Pattern A (`sym`), Pattern B (`alias`), and Pattern C (`unit`) Implementations -/

/-- Pattern A: Lift `fromThmName` (`AbiCallOk onExit (pl.atomAddr id) ctx spec`) to
    `@[fn_spec sym] outShortName` at `pl.symAddr sym`. -/
def deriveSymFromAtomOk (sym : String) (fromThmName : Name) (outShortName? : Option Name)
    (isPrivate : Bool) : CommandElabM Unit := do
  let outShortName : Name := match outShortName? with
    | some nm => nm
    | none =>
      let last := match fromThmName with
        | .str _ s => s
        | _ => sanitizeSymIdent sym
      if last.endsWith "_atom_ok" then
        Name.mkSimple ((last.dropEnd 8).toString ++ "_sym_ok")
      else
        Name.mkSimple (last ++ "_sym_ok")
  let exportDecl := (← getScope).isPublic && !isPrivate
  let info ← getConstInfo fromThmName
  let lvls := info.levelParams
  let uParams := lvls.map mkLevelParam
  let fromConst := Lean.mkConst fromThmName uParams
  let (symTy, symVal, callCompanion?) ← runTermElabM fun _ => do
    withAbiCallOkTelescope fromConst info.type fun xs appPrf onExitExpr entryExpr ctxExpr specExpr flavorExpr => do
      warnIfAbiSpecNotExposed specExpr exportDecl
      let plExpr ← findLinkPlacementExpr xs entryExpr
      let symAddrExpr := mkApp2 (Lean.mkConst ``ObjLink.LinkPlacement.symAddr) plExpr (mkStrLit sym)
      let hsymTy ← mkEq symAddrExpr entryExpr
      let hsymName := Name.mkSimple s!"hsym_{sanitizeSymIdent sym}"
      let insertIdx ← choosePropInsertIdx xs hsymTy
      withImplicitIfFVar #[onExitExpr, plExpr] do
        withLocalDeclD hsymName hsymTy fun hsymFVar => do
          let allVars := xs.extract 0 insertIdx ++ #[hsymFVar] ++ xs.extract insertIdx xs.size
          let symConcl := mkApp5 (Lean.mkConst ``AbiCallOk) onExitExpr symAddrExpr ctxExpr specExpr flavorExpr
          let symBody := mkApp9 (Lean.mkConst ``AbiCallOk.of_sym_eq)
            onExitExpr plExpr (mkStrLit sym) entryExpr ctxExpr specExpr flavorExpr hsymFVar appPrf
          let symTy ← mkForallFVars allVars symConcl
          let symVal ← mkLambdaFVars allVars symBody
          let ctxIsBareBinder := ctxExpr.cleanupAnnotations.isFVar && xs.contains ctxExpr.cleanupAnnotations
          let callComp? : Option (Expr × Expr) ←
            if ctxIsBareBinder then
              Pure.pure none
            else
              withLocalDecl `callerCtx .implicit (Lean.mkConst ``SepProp) fun callerCtxFVar => do
                let callVars := #[callerCtxFVar] ++ allVars
                let specForCall ← Lean.withExporting (isExporting := exportDecl) do
                  normalizeCallSpecExpr specExpr
                let callSpec := mkApp2 (Lean.mkConst ``AbiSpec.withPersCtx) ctxExpr specForCall
                let callConcl := mkApp5 (Lean.mkConst ``AbiCallOk) onExitExpr symAddrExpr callerCtxFVar callSpec flavorExpr
                let callBody := mkApp7 (Lean.mkConst ``AbiCallOk.to_any_caller_ctx)
                  onExitExpr symAddrExpr ctxExpr callerCtxFVar specExpr flavorExpr symBody
                let cTy ← mkForallFVars callVars callConcl
                let cVal ← mkLambdaFVars callVars callBody
                Pure.pure (some (cTy, cVal))
          return (symTy, symVal, callComp?)
  elabDerivedTheorem outShortName lvls symTy symVal (some sym) isPrivate
  if let some (callTy, callVal) := callCompanion? then
    let callShortName := Name.mkSimple s!"{outShortName.toString}_call_ok"
    elabDerivedTheorem callShortName lvls callTy callVal (some sym) isPrivate

/-- Pattern B: Derive `<base>_atom_ok`, `@[fn_spec aliasSym] <base>_sym_ok`, and (when `spec.FrameX16`
    holds) `<base>_veneer_atom_ok` + `@[fn_spec aliasSym] <base>_veneer_sym_ok` for a 1-instruction
    `.jump26` trampoline `CodeAtom`. -/
def deriveAliasSpecs (aliasSym : String) (atomConstName : Name)
    (calleeThmName? : Option Name) (baseShortName? : Option Name)
    (hx16Stx? : Option Syntax) (isPrivate : Bool) : CommandElabM Unit := do
  let atomConst := Lean.mkConst atomConstName
  let (targetSym, hrelPrf, hw0Prf, halignPrf) ← runTermElabM fun _ => do
    let atomTy := (← inferType atomConst).cleanupAnnotations
    unless atomTy.isConstOf ``ObjLink.CodeAtom do
      throwError "`#derive_fn_specs alias`: `{atomConstName}` has type `{atomTy}`, expected `CodeAtom`"
    match (← inspectJump26AliasAtom? atomConst) with
    | .ok res => return res
    | .error msg => throwError "`#derive_fn_specs alias`: {msg}"
  let env ← getEnv
  let calleeThmName : Name ← match calleeThmName? with
    | some nm => Pure.pure nm
    | none =>
      let allDecls := lookupFnSpecs env targetSym
      if allDecls.isEmpty then
        throwError "`#derive_fn_specs alias`: no `@[fn_spec \"{targetSym}\"]` contract registered for target of `{atomConstName}`; pass `to <callee_sym_ok>` explicitly or register `@[fn_spec \"{targetSym}\"]` first"
      let userDecls := allDecls.filter fun nm => !(nm.toString.endsWith "_call_ok")
      let chosen := if userDecls.isEmpty then allDecls.back! else userDecls.back!
      Pure.pure chosen
  let baseStr := match baseShortName? with
    | some nm => nm.toString
    | none => sanitizeSymIdent aliasSym
  let atomOkName := Name.mkSimple s!"{baseStr}_atom_ok"
  let symOkName := Name.mkSimple s!"{baseStr}_sym_ok"
  let venAtomOkName := Name.mkSimple s!"{baseStr}_veneer_atom_ok"
  let venSymOkName := Name.mkSimple s!"{baseStr}_veneer_sym_ok"

  let calleeInfo ← getConstInfo calleeThmName
  let lvls := calleeInfo.levelParams
  let uParams := lvls.map mkLevelParam
  let calleeConst := Lean.mkConst calleeThmName uParams

  let (atomOkPair, symOkPair, symCallPair, venPairs?) ← runTermElabM fun _ => do
    withAbiCallOkTelescope calleeConst calleeInfo.type
      fun xs appPrf onExitExpr calleeEntryExpr calleeCtxExpr specExpr flavorExpr => do
        let plExpr ← findLinkPlacementExpr xs calleeEntryExpr
        let targetSymAddr := mkApp2 (Lean.mkConst ``ObjLink.LinkPlacement.symAddr) plExpr (mkStrLit targetSym)
        let hokTarget : Expr ←
          if calleeEntryExpr == targetSymAddr then
            Pure.pure appPrf
          else if (← isDefEq calleeEntryExpr targetSymAddr) then
            mkExpectedTypeHint appPrf
              (mkApp5 (Lean.mkConst ``AbiCallOk) onExitExpr targetSymAddr calleeCtxExpr specExpr flavorExpr)
          else
            throwError "`#derive_fn_specs alias`: callee theorem `{calleeThmName}` has entry `{calleeEntryExpr}`, expected `{targetSymAddr}`"
        let atomIdExpr := mkApp (Lean.mkConst ``ObjLink.CodeAtom.id) atomConst
        let aliasAtomAddr := mkApp2 (Lean.mkConst ``ObjLink.LinkPlacement.atomAddr) plExpr atomIdExpr
        let aliasSymAddr := mkApp2 (Lean.mkConst ``ObjLink.LinkPlacement.symAddr) plExpr (mkStrLit aliasSym)
        let atomLoaded := mkApp2 (Lean.mkConst ``ObjLink.CodeAtomLoaded) atomConst plExpr
        let calleeIsEmp := calleeCtxExpr.cleanupAnnotations.isConstOf ``emp
        let aliasCtx :=
          if calleeIsEmp then atomLoaded
          else mkApp2 (Lean.mkConst ``sepConj) atomLoaded calleeCtxExpr

        -- `hven : pl.veneerAt atom.id 0 = none`
        let venOptExpr := mkApp3 (Lean.mkConst ``ObjLink.LinkPlacement.veneerAt) plExpr atomIdExpr (mkNatLit 0)
        let noneBv64 := mkApp (Lean.mkConst ``Option.none [Level.zero])
          (mkApp (Lean.mkConst ``BitVec) (mkNatLit 64))
        let hvenTy ← mkEq venOptExpr noneBv64
        let hvenName := Name.mkSimple s!"hven_{sanitizeSymIdent aliasSym}"
        let hsymTy ← mkEq aliasSymAddr aliasAtomAddr
        let hsymName := Name.mkSimple s!"hsym_{sanitizeSymIdent aliasSym}"
        let insIdx ← choosePropInsertIdx xs (← mkArrow hsymTy hvenTy)

        -- 1. `<base>_atom_ok` (explicit `onExit` and `pl` matching per-atom convention)
        let mkAtomOkBody (hvenFV : Expr) : MetaM Expr := do
          let raw := mkAppN (Lean.mkConst ``aliasAtom_jump26_ok)
            #[onExitExpr, atomConst, plExpr, mkStrLit targetSym, calleeCtxExpr, specExpr, flavorExpr,
              hrelPrf, hw0Prf, halignPrf, hvenFV, hokTarget]
          if calleeIsEmp then
            let hEmp := mkApp (Lean.mkConst ``sepConj_emp) atomLoaded
            return mkApp8 (Lean.mkConst ``AbiCallOk.congr_ctx)
              onExitExpr aliasAtomAddr (mkApp2 (Lean.mkConst ``sepConj) atomLoaded calleeCtxExpr)
              atomLoaded specExpr flavorExpr hEmp raw
          else
            return raw

        let atomOkPair : Expr × Expr ← withExplicitIfFVar #[onExitExpr, plExpr] do
          withLocalDeclD hvenName hvenTy fun hvenFV => do
            let vars := xs.extract 0 insIdx ++ #[hvenFV] ++ xs.extract insIdx xs.size
            let concl := mkApp5 (Lean.mkConst ``AbiCallOk) onExitExpr aliasAtomAddr aliasCtx specExpr flavorExpr
            let body ← mkAtomOkBody hvenFV
            let fTy ← mkForallFVars vars concl
            let fVal ← mkLambdaFVars vars body
            Pure.pure (fTy, fVal)

        -- 2. `<base>_sym_ok` & `<base>_sym_ok_call_ok` (implicit `{onExit}` `{pl}`)
        let (symOkPair, symCallPair) : (Expr × Expr) × (Expr × Expr) ←
          withImplicitIfFVar #[onExitExpr, plExpr] do
            withLocalDeclD hsymName hsymTy fun hsymFV =>
              withLocalDeclD hvenName hvenTy fun hvenFV => do
                let vars := xs.extract 0 insIdx ++ #[hsymFV, hvenFV] ++ xs.extract insIdx xs.size
                let atomBody ← mkAtomOkBody hvenFV
                let symBody := mkApp9 (Lean.mkConst ``AbiCallOk.of_sym_eq)
                  onExitExpr plExpr (mkStrLit aliasSym) aliasAtomAddr aliasCtx specExpr flavorExpr hsymFV atomBody
                let symConcl := mkApp5 (Lean.mkConst ``AbiCallOk) onExitExpr aliasSymAddr aliasCtx specExpr flavorExpr
                let sTy ← mkForallFVars vars symConcl
                let sVal ← mkLambdaFVars vars symBody
                let symPair := (sTy, sVal)
                let callPair : Expr × Expr ←
                  withLocalDecl `callerCtx .implicit (Lean.mkConst ``SepProp) fun callerCtxFV => do
                    let callVars := #[callerCtxFV] ++ vars
                    let specForCall ← normalizeCallSpecExpr specExpr
                    let callSpec := mkApp2 (Lean.mkConst ``AbiSpec.withPersCtx) aliasCtx specForCall
                    let callConcl := mkApp5 (Lean.mkConst ``AbiCallOk) onExitExpr aliasSymAddr callerCtxFV callSpec flavorExpr
                    let callBody := mkApp7 (Lean.mkConst ``AbiCallOk.to_any_caller_ctx)
                      onExitExpr aliasSymAddr aliasCtx callerCtxFV specExpr flavorExpr symBody
                    let cTy ← mkForallFVars callVars callConcl
                    let cVal ← mkLambdaFVars callVars callBody
                    Pure.pure (cTy, cVal)
                Pure.pure (symPair, callPair)

        -- 3. Try `spec.FrameX16` for veneer-aware `<base>_veneer_atom_ok` & `<base>_veneer_sym_ok`
        let hx16? : Option Expr ← match hx16Stx? with
          | some stx =>
            let hxTy := mkApp (Lean.mkConst ``AbiSpec.FrameX16) specExpr
            let e ← Term.elabTermEnsuringType stx (some hxTy)
            Term.synthesizeSyntheticMVarsNoPostponing
            Pure.pure (some (← instantiateMVars e))
          | none =>
            SymExecImpl.tryProveFrameReg? specExpr true

        let venPairs? : Option ((Expr × Expr) × (Expr × Expr) × (Expr × Expr)) ← match hx16? with
          | none => Pure.pure none
          | some hx16Prf => do
            let venLam ← withLocalDeclD `v (mkApp (Lean.mkConst ``BitVec) (mkNatLit 64)) fun vFV =>
              mkLambdaFVars #[vFV] (mkApp2 (Lean.mkConst ``ObjLink.VeneerLoaded) vFV targetSymAddr)
            let venElim := mkAppN (Lean.mkConst ``Option.elim [Level.zero, Level.one])
              #[mkApp (Lean.mkConst ``BitVec) (mkNatLit 64), Lean.mkConst ``SepProp,
                venOptExpr, Lean.mkConst ``emp, venLam]
            let rawVenCtx := mkApp2 (Lean.mkConst ``sepConj) atomLoaded
              (mkApp2 (Lean.mkConst ``sepConj) venElim calleeCtxExpr)
            let cleanVenCtx :=
              if calleeIsEmp then mkApp2 (Lean.mkConst ``sepConj) atomLoaded venElim
              else rawVenCtx
            let rawVenBody := mkAppN (Lean.mkConst ``aliasAtom_jump26_veneer_ok)
              #[onExitExpr, atomConst, plExpr, mkStrLit targetSym, calleeCtxExpr, specExpr, flavorExpr,
                hx16Prf, hrelPrf, hw0Prf, halignPrf, hokTarget]
            let cleanVenAtomBody : Expr ←
              if calleeIsEmp then
                let hSubEmp := mkApp (Lean.mkConst ``sepConj_emp) venElim
                let hOuterEq ← withLocalDeclD `_z (Lean.mkConst ``SepProp) fun zFV => do
                  mkCongrArg (← mkLambdaFVars #[zFV] (mkApp2 (Lean.mkConst ``sepConj) atomLoaded zFV)) hSubEmp
                Pure.pure (mkApp8 (Lean.mkConst ``AbiCallOk.congr_ctx)
                  onExitExpr aliasAtomAddr rawVenCtx cleanVenCtx specExpr flavorExpr hOuterEq rawVenBody)
              else
                Pure.pure rawVenBody

            let venAtomPair : Expr × Expr ← withExplicitIfFVar #[onExitExpr, plExpr] do
              let concl := mkApp5 (Lean.mkConst ``AbiCallOk) onExitExpr aliasAtomAddr cleanVenCtx specExpr flavorExpr
              let fTy ← mkForallFVars xs concl
              let fVal ← mkLambdaFVars xs cleanVenAtomBody
              Pure.pure (fTy, fVal)

            let insSymIdx ← choosePropInsertIdx xs hsymTy
            let (venSymPair, venCallPair) : (Expr × Expr) × (Expr × Expr) ←
              withImplicitIfFVar #[onExitExpr, plExpr] do
                withLocalDeclD hsymName hsymTy fun hsymFV => do
                  let vars := xs.extract 0 insSymIdx ++ #[hsymFV] ++ xs.extract insSymIdx xs.size
                  let venSymBody := mkApp9 (Lean.mkConst ``AbiCallOk.of_sym_eq)
                    onExitExpr plExpr (mkStrLit aliasSym) aliasAtomAddr cleanVenCtx specExpr flavorExpr
                    hsymFV cleanVenAtomBody
                  let venSymConcl := mkApp5 (Lean.mkConst ``AbiCallOk) onExitExpr aliasSymAddr cleanVenCtx specExpr flavorExpr
                  let vsTy ← mkForallFVars vars venSymConcl
                  let vsVal ← mkLambdaFVars vars venSymBody
                  let vSymP := (vsTy, vsVal)
                  let rawVenSymBody := mkApp9 (Lean.mkConst ``AbiCallOk.of_sym_eq)
                    onExitExpr plExpr (mkStrLit aliasSym) aliasAtomAddr rawVenCtx specExpr flavorExpr
                    hsymFV rawVenBody
                  let vCallP : Expr × Expr ←
                    withLocalDecl `callerCtx .implicit (Lean.mkConst ``SepProp) fun callerCtxFV => do
                      let callVars := #[callerCtxFV] ++ vars
                      let bundledCtx :=
                        if calleeIsEmp then atomLoaded
                        else mkApp2 (Lean.mkConst ``sepConj) atomLoaded calleeCtxExpr
                      let specForCall ← normalizeCallSpecExpr specExpr
                      let callSpec := mkApp4 (Lean.mkConst ``AbiSpec.withOptVeneerCtx)
                        venOptExpr targetSymAddr bundledCtx specForCall
                      let callConcl := mkApp5 (Lean.mkConst ``AbiCallOk) onExitExpr aliasSymAddr callerCtxFV callSpec flavorExpr
                      let callBody :=
                        if calleeIsEmp then
                          mkAppN (Lean.mkConst ``AbiCallOk.to_any_caller_opt_veneer_ctx_emp)
                            #[onExitExpr, aliasSymAddr, venOptExpr, targetSymAddr,
                              atomLoaded, callerCtxFV, specExpr, flavorExpr, venSymBody]
                        else
                          mkAppN (Lean.mkConst ``AbiCallOk.to_any_caller_opt_veneer_ctx)
                            #[onExitExpr, aliasSymAddr, venOptExpr, targetSymAddr,
                              atomLoaded, calleeCtxExpr, callerCtxFV, specExpr, flavorExpr, rawVenSymBody]
                      let vcTy ← mkForallFVars callVars callConcl
                      let vcVal ← mkLambdaFVars callVars callBody
                      Pure.pure (vcTy, vcVal)
                  Pure.pure (vSymP, vCallP)
            Pure.pure (some (venAtomPair, venSymPair, venCallPair))

        return (atomOkPair, symOkPair, symCallPair, venPairs?)

  elabDerivedTheorem atomOkName lvls atomOkPair.1 atomOkPair.2 none isPrivate
  match venPairs? with
  | some (venAtomPair, venSymPair, venCallPair) =>
    elabDerivedTheorem venAtomOkName lvls venAtomPair.1 venAtomPair.2 none isPrivate
    elabDerivedTheorem venSymOkName lvls venSymPair.1 venSymPair.2 (some aliasSym) isPrivate
    elabDerivedTheorem symOkName lvls symOkPair.1 symOkPair.2 (some aliasSym) isPrivate
    let venCallName := Name.mkSimple s!"{venSymOkName.toString}_call_ok"
    elabDerivedTheorem venCallName lvls venCallPair.1 venCallPair.2 (some aliasSym) isPrivate
  | none =>
    elabDerivedTheorem symOkName lvls symOkPair.1 symOkPair.2 (some aliasSym) isPrivate
    let symCallName := Name.mkSimple s!"{symOkName.toString}_call_ok"
    elabDerivedTheorem symCallName lvls symCallPair.1 symCallPair.2 (some aliasSym) isPrivate

/-- Extract `(exportSym, codeAtomExpr)` pairs for zero-offset exports of `unitExpr : ObjUnit`. -/
partial def extractUnitZeroExports (unitExpr : Expr) :
    MetaM (Array (String × Expr)) := do
  let mut exportsCur := mkApp (Lean.mkConst ``ObjLink.ObjUnit.exports) unitExpr
  let mut out : Array (String × Expr) := #[]
  let mut fuel := 4096
  while fuel > 0 do
    fuel := fuel - 1
    let w ← withTransparency .all (whnf exportsCur)
    if w.isAppOfArity ``List.nil 1 then
      break
    else if w.isAppOfArity ``List.cons 3 then
      let expDef := w.getArg! 1
      exportsCur := w.getArg! 2
      let offW ← withTransparency .all (whnf (mkApp (Lean.mkConst ``ObjLink.ExportDef.offset) expDef))
      if offW.rawNatLit? == some 0 || offW.isConstOf ``Nat.zero then
        if let some symName ← SymExecImpl.evalClosedString?
            (mkApp (Lean.mkConst ``ObjLink.ExportDef.name) expDef) then
          let atomId := mkApp (Lean.mkConst ``ObjLink.ExportDef.atom) expDef
          let foundW ← withTransparency .all
            (whnf (mkApp2 (Lean.mkConst ``ObjLink.ObjUnit.findCode?) unitExpr atomId))
          if foundW.isAppOfArity ``Option.some 2 then
            out := out.push (symName, foundW.getArg! 1)
    else
      throwError "`#derive_fn_specs unit`: could not reduce `{unitExpr}.exports`"
  return out

/-- Try resolving a reduced `CodeAtom` expression back to a named `CodeAtom` constant in `env`,
    or define a helper constant if `atomExpr` was inline inside `ObjUnit.code`. -/
def resolveOrDefineUnitAtom (sym : String) (atomExpr : Expr) (isPrivate : Bool) :
    CommandElabM Name := do
  if let .const nm _ := atomExpr.cleanupAnnotations then
    return nm
  let scope ← getScope
  let exportDecl := scope.isPublic && !isPrivate
  let curNs ← getCurrNamespace
  let env ← getEnv
  let helperShort := Name.mkSimple s!"{sanitizeSymIdent sym}_trampolineAtom"
  let baseFullName := curNs ++ helperShort
  let declName := if exportDecl then baseFullName else Lean.mkPrivateName env baseFullName
  if env.contains declName then
    return declName
  let codeAtomTy := Lean.mkConst ``ObjLink.CodeAtom
  liftCoreM do
    Lean.withExporting (isExporting := exportDecl) do
      addDecl (.defnDecl (Lean.mkDefinitionValEx declName [] codeAtomTy atomExpr
        (.regular 0) .safe [declName])) (forceExpose := exportDecl)
    enableRealizationsForConst declName
  return declName

/-- Pattern C: Scan `unitConstName : ObjUnit` and derive `@[fn_spec]` contracts for all exported
    1-instruction `.jump26` wrapper symbols whose target already has a `@[fn_spec]`, or whose
    `<sym>_atom_ok` theorem is already in scope. -/
def deriveUnitSpecs (unitConstName : Name) (isPrivate : Bool) : CommandElabM Unit := do
  let unitConst := Lean.mkConst unitConstName
  let exports ← runTermElabM fun _ => do
    let uTy := (← inferType unitConst).cleanupAnnotations
    unless uTy.isConstOf ``ObjLink.ObjUnit do
      throwError "`#derive_fn_specs unit`: `{unitConstName}` has type `{uTy}`, expected `ObjUnit`"
    extractUnitZeroExports unitConst
  for (sym, atomExpr) in exports do
    let env ← getEnv
    if (lookupFnSpecs env sym).isEmpty then
      let isJump26 ← runTermElabM fun _ => do
        match (← inspectJump26AliasAtom? atomExpr) with
        | .ok (targetSym, _, _, _) =>
          return !(lookupFnSpecs (← getEnv) targetSym).isEmpty
        | .error _ =>
          return false
      if isJump26 then
        let atomName ← resolveOrDefineUnitAtom sym atomExpr isPrivate
        deriveAliasSpecs sym atomName none none none isPrivate
      else
        let curNs ← getCurrNamespace
        let candPub := curNs ++ Name.mkSimple s!"{sanitizeSymIdent sym}_atom_ok"
        let candPriv := Lean.mkPrivateName env candPub
        let candAtomOk? :=
          if env.contains candPub then some candPub
          else if env.contains candPriv then some candPriv
          else none
        if let some candAtomOk := candAtomOk? then
          deriveSymFromAtomOk sym candAtomOk none isPrivate

/-! ## 6. `#derive_fn_specs` Command Syntax & Elaborator -/

/-- `[private] #derive_fn_specs sym "fn_sym" from <fn_atom_ok> [as <fn_sym_ok>]` derives and
    registers `@[fn_spec "fn_sym"] theorem <fn_sym_ok>` proving `AbiCallOk onExit (pl.symAddr "fn_sym")
    ctx spec` from `<fn_atom_ok> : ... → AbiCallOk onExit (pl.atomAddr atom.id) ctx spec` (inserting
    `(hsym : pl.symAddr "fn_sym" = pl.atomAddr atom.id)` automatically).

    - **Critical `@[expose]` rule under `public section`:** When omitting `private`, the `AbiSpec`
      definition `def mySpec : AbiSpec` **must** carry `@[expose]` (`@[expose] def mySpec : AbiSpec`)
      so downstream modules can unfold `.pre`, `.post`, and `.stackNeed` in `sym_call`.
    - **Attribute pitfalls:** Put `@[expose]` **only** on non-`private` `def`s (never on `abbrev`,
      `structure`, `inductive`, or `private def`, and never blanket `@[expose] public section` on
      proof files); avoid inline `match` inside `@[expose] def` (use `Option.casesOn` / `Bool.casesOn`). -/
syntax (name := deriveFnSpecsSymCmd)
  ("private" ppSpace)? "#derive_fn_specs" ppSpace &"sym" ppSpace str ppSpace &"from" ppSpace ident
    (ppSpace &"as" ppSpace ident)? : command

/-- `[private] #derive_fn_specs alias "alias_sym" atom <aliasAtom> [to <callee_sym_ok>] [as <base>] [using <hx16>]`
    verifies a **1-instruction** unconditional `.jump26` (`B callee`) trampoline `CodeAtom`
    `<aliasAtom>`, generating both `<base>_atom_ok` (with veneer support via `AbiSpec.withOptVeneerCtx`)
    and `@[fn_spec "alias_sym"] <base>_sym_ok`.

    - **Pitfalls:** Fails on multi-instruction atoms (prove those via `AbiCallOk` +
      `#derive_fn_specs sym`); requires `@[expose]` on the callee's `AbiSpec` `def` under
      `public section`, and `FrameX16` (discharged automatically when `spec.pre` ignores `x16`, or
      supplied via `using <hx16>`). -/
syntax (name := deriveFnSpecsAliasCmd)
  ("private" ppSpace)? "#derive_fn_specs" ppSpace &"alias" ppSpace str ppSpace &"atom" ppSpace ident
    (ppSpace &"to" ppSpace ident)?
    (ppSpace &"as" ppSpace ident)?
    (ppSpace &"using" ppSpace term)? : command

/-- `[private] #derive_fn_specs unit <myObjUnit>` batch-derives `@[fn_spec]` symbol contracts across
    all strong 0-offset exported symbols of `<myObjUnit> : ObjUnit` (emitting `*_sym_ok` for
    already-proved `<sym>_atom_ok` theorems and both `*_atom_ok` + `*_sym_ok` for 1-instruction
    `.jump26` alias trampolines). Requires `@[expose]` on exported `AbiSpec` `def`s under `public section`. -/
syntax (name := deriveFnSpecsUnitCmd)
  ("private" ppSpace)? "#derive_fn_specs" ppSpace &"unit" ppSpace ident : command

/-- Resolve an unambiguous global constant identifier for `#derive_fn_specs` commands. -/
def resolveDeriveIdentConst (idStx : Ident) : CommandElabM Name :=
  liftCoreM (realizeGlobalConstNoOverloadWithInfo idStx)

/-- Command elaborator for `#derive_fn_specs sym`. -/
@[command_elab deriveFnSpecsSymCmd]
def elabDeriveFnSpecsSymCmd : CommandElab := fun stx => do
  match stx with
  | `(command| $[private%$privTk?]? #derive_fn_specs sym $symLit:str from $fromId:ident $[as $asId?:ident]?) =>
    let isPriv := privTk?.isSome
    let fromName ← resolveDeriveIdentConst fromId
    let outShort? := asId?.map (·.getId)
    deriveSymFromAtomOk symLit.getString fromName outShort? isPriv
  | _ => throwUnsupportedSyntax

/-- Command elaborator for `#derive_fn_specs alias`. -/
@[command_elab deriveFnSpecsAliasCmd]
def elabDeriveFnSpecsAliasCmd : CommandElab := fun stx => do
  match stx with
  | `(command| $[private%$privTk?]? #derive_fn_specs alias $symLit:str atom $atomId:ident $[to $toId?:ident]? $[as $asId?:ident]? $[using $hx16?:term]?) =>
    let isPriv := privTk?.isSome
    let atomName ← resolveDeriveIdentConst atomId
    let calleeName? : Option Name ← match toId? with
      | some tid => some <$> resolveDeriveIdentConst tid
      | none => Pure.pure none
    let baseShort? := asId?.map (·.getId)
    deriveAliasSpecs symLit.getString atomName calleeName? baseShort? hx16? isPriv
  | _ => throwUnsupportedSyntax

/-- Command elaborator for `#derive_fn_specs unit`. -/
@[command_elab deriveFnSpecsUnitCmd]
def elabDeriveFnSpecsUnitCmd : CommandElab := fun stx => do
  match stx with
  | `(command| $[private%$privTk?]? #derive_fn_specs unit $unitId:ident) =>
    let isPriv := privTk?.isSome
    let unitName ← resolveDeriveIdentConst unitId
    deriveUnitSpecs unitName isPriv
  | _ => throwUnsupportedSyntax

/-- Internal test-isolation block executing `cmds` in `CommandElabM` under `withoutModifyingEnv`
    so self-tests can exercise both `public section` (`exportDecl = true`) and `private`
    (`exportDecl = false`) code paths without polluting downstream `.olean` `fnSpecExt` state. -/
syntax (name := deriveFnSpecsSelfTestCmd)
  "#derive_fn_specs_self_test" command* "#end_derive_fn_specs_self_test" : command

@[command_elab deriveFnSpecsSelfTestCmd]
def elabDeriveFnSpecsSelfTestCmd : CommandElab := fun stx => do
  match stx with
  | `(command| #derive_fn_specs_self_test $cmds:command* #end_derive_fn_specs_self_test) =>
    Lean.withoutModifyingEnv do
      for c in cmds do
        elabCommand c
  | _ => throwUnsupportedSyntax

end Carbon

end

/-! ## 7. Self-Contained Unit Tests (Isolated via `withoutModifyingEnv`) -/

#derive_fn_specs_self_test

public section

namespace Carbon.DeriveFnSpecsTests

open Carbon
open Carbon.ObjLink
open Arm64.Process

@[expose] def testWordsToBytes (ws : List (BitVec 32)) : List (BitVec 8) :=
  ws.flatMap Arm64.leBytes32

@[expose] def testImplId : AtomId := { unit := "widget_derive.o", idx := 0 }

/-- `add x0, x0, #7; ret` -/
@[expose] def testImplAtom : CodeAtom :=
  { id := testImplId
    align := 4
    bytes := testWordsToBytes [0x91001c00#32, 0xd65f03c0#32]
    relocs := [] }

@[expose] def testAdd7Spec : AbiSpec where
  stackNeed := 0
  pre       := fun _ => emp
  post      := fun rb rb' => ⌜rb'.x0 = rb.x0 + 7#64⌝

theorem test_impl_atom_ok (onExit : ProcessOutcome → Prop) (pl : LinkPlacement) :
    AbiCallOk onExit (pl.atomAddr testImplAtom.id)
      (CodeAtomLoaded testImplAtom pl) testAdd7Spec := by
  apply AbiCallOk.of_exact_stack
  intro rb hsp
  dsimp only [testAdd7Spec]
  sym_steps
  sym_ret

-- Pattern A (public): lift `test_impl_atom_ok` to `@[fn_spec "__test_derive_impl"]`
#derive_fn_specs sym "__test_derive_impl" from test_impl_atom_ok as test_impl_sym_ok

@[expose] def testAliasId : AtomId := { unit := "widget_derive.o", idx := 1 }

/-- 1-instruction `.jump26` trampoline `b __test_derive_impl`. -/
@[expose] def testAliasAtom : CodeAtom :=
  { id := testAliasId
    align := 4
    bytes := testWordsToBytes [0x14000000#32]
    relocs := [
      { offset := 0, kind := .jump26, target := .sym "__test_derive_impl" false, addend := 0 }
    ] }

-- Pattern B (public, auto-discovering `@[fn_spec "__test_derive_impl"]` from `testAliasAtom.relocs`):
-- generates `test_alias_atom_ok`, `test_alias_veneer_atom_ok`, `test_alias_veneer_sym_ok`, and `test_alias_sym_ok`!
#derive_fn_specs alias "__test_derive_alias" atom testAliasAtom as test_alias

-- Pattern B (explicit `to test_impl_sym_ok` + `private` modifier):
private #derive_fn_specs alias "__test_derive_alias_explicit" atom testAliasAtom to test_impl_sym_ok as test_alias_explicit

-- Verify the exact human-facing types of the generated `atom_ok`, `sym_ok`, and `veneer_atom_ok` theorems:
private theorem check_generated_alias_types
    (onExit : ProcessOutcome → Prop) (pl : LinkPlacement)
    (hsym_impl : pl.symAddr "__test_derive_impl" = pl.atomAddr testImplAtom.id)
    (hsym_alias : pl.symAddr "__test_derive_alias" = pl.atomAddr testAliasAtom.id)
    (hven : pl.veneerAt testAliasAtom.id 0 = none) :
    AbiCallOk onExit (pl.atomAddr testAliasAtom.id)
      (CodeAtomLoaded testAliasAtom pl ∗ CodeAtomLoaded testImplAtom pl) testAdd7Spec ∧
    AbiCallOk onExit (pl.symAddr "__test_derive_alias")
      (CodeAtomLoaded testAliasAtom pl ∗ CodeAtomLoaded testImplAtom pl) testAdd7Spec ∧
    AbiCallOk onExit (pl.atomAddr testAliasAtom.id)
      (CodeAtomLoaded testAliasAtom pl ∗
        (pl.veneerAt testAliasAtom.id 0).elim emp
          (fun v => VeneerLoaded v (pl.symAddr "__test_derive_impl")) ∗
        CodeAtomLoaded testImplAtom pl) testAdd7Spec :=
  ⟨test_alias_atom_ok onExit pl hven hsym_impl,
   test_alias_sym_ok hsym_alias hven hsym_impl,
   test_alias_veneer_atom_ok onExit pl hsym_impl⟩

-- End-to-end `sym_call` test: caller invokes `bl __test_derive_alias` and bare `sym_call`
-- (with zero arguments!) resolves `@[fn_spec "__test_derive_alias"]` automatically!
@[expose] def testCallerId : AtomId := { unit := "widget_derive.o", idx := 2 }

@[expose] def testCallerAtom : CodeAtom :=
  { id := testCallerId
    align := 4
    bytes := testWordsToBytes [
      0xd10043ff#32, -- 0x00: sub sp, sp, #16
      0xf90003fe#32, -- 0x04: str x30, [sp]
      0x94000000#32, -- 0x08: bl  __test_derive_alias
      0xf94003fe#32, -- 0x0c: ldr x30, [sp]
      0x910043ff#32, -- 0x10: add sp, sp, #16
      0xd65f03c0#32  -- 0x14: ret
    ]
    relocs := [
      { offset := 0x08, kind := .call26, target := .sym "__test_derive_alias" false, addend := 0 }
    ] }

private theorem test_caller_via_derived_alias_none
    (onExit : ProcessOutcome → Prop) (pl : LinkPlacement)
    (hsym_impl : pl.symAddr "__test_derive_impl" = pl.atomAddr testImplAtom.id)
    (hsym_alias : pl.symAddr "__test_derive_alias" = pl.atomAddr testAliasAtom.id)
    (hven_caller : pl.veneerAt testCallerAtom.id 0x08 = none)
    (hven_alias : pl.veneerAt testAliasAtom.id 0 = none) :
    AbiCallOk onExit (pl.atomAddr testCallerAtom.id)
      (CodeAtomLoaded testCallerAtom pl ∗
        CodeAtomLoaded testAliasAtom pl ∗
        CodeAtomLoaded testImplAtom pl)
      { stackNeed := 16
        pre := fun _ => emp
        post := fun rb rb' => ⌜rb'.x0 = rb.x0 + 7#64⌝ } := by
  apply AbiCallOk.of_exact_stack
  intro rb hsp
  dsimp only
  sym_stack_alloc 16
  sym_steps
  sym_call
  sym_steps
  sym_stack_free
  sym_ret

-- Also verify bare `sym_call` when `pl.veneerAt testAliasAtom.id 0 = some v` (range-extension veneer)!
private theorem test_caller_via_derived_alias_veneer
    (onExit : ProcessOutcome → Prop) (pl : LinkPlacement) (v : BitVec 64)
    (hsym_impl : pl.symAddr "__test_derive_impl" = pl.atomAddr testImplAtom.id)
    (hsym_alias : pl.symAddr "__test_derive_alias" = pl.atomAddr testAliasAtom.id)
    (hven_caller : pl.veneerAt testCallerAtom.id 0x08 = none)
    (hven_alias : pl.veneerAt testAliasAtom.id 0 = some v) :
    AbiCallOk onExit (pl.atomAddr testCallerAtom.id)
      (CodeAtomLoaded testCallerAtom pl ∗
        CodeAtomLoaded testAliasAtom pl ∗
        VeneerLoaded v (pl.symAddr "__test_derive_impl") ∗
        CodeAtomLoaded testImplAtom pl)
      { stackNeed := 16
        pre := fun _ => emp
        post := fun rb rb' => ⌜rb'.x0 = rb.x0 + 7#64⌝ } := by
  apply AbiCallOk.of_exact_stack
  intro rb hsp
  dsimp only
  sym_stack_alloc 16
  sym_steps
  sym_call
  sym_steps
  sym_stack_free
  sym_ret

-- Pattern C (`#derive_fn_specs unit`, public): batch derivation over an `ObjUnit`!
@[expose] def testUnitTrampolineId : AtomId := { unit := "widget_derive.o", idx := 3 }

@[expose] def testObjUnit : ObjUnit :=
  { name := "widget_derive.o"
    code := [
      testImplAtom,
      { id := testUnitTrampolineId
        align := 4
        bytes := testWordsToBytes [0x14000000#32]
        relocs := [
          { offset := 0, kind := .jump26, target := .sym "__test_derive_impl" false, addend := 0 }
        ] }
    ]
    data := []
    exports := [
      { name := "__test_derive_unit_alias", atom := testUnitTrampolineId, offset := 0 }
    ] }

#derive_fn_specs unit testObjUnit

-- Completeness check across all test `CodeAtom`s (`__test_derive_impl`, `__test_derive_alias`):
#check_fn_specs [testAliasAtom, testCallerAtom, test_derive_unit_alias_trampolineAtom]

end Carbon.DeriveFnSpecsTests

end

#end_derive_fn_specs_self_test

-- Verify `withoutModifyingEnv` rolled back all self-test `@[fn_spec]` entries cleanly.
/-- info: @[fn_spec] `__test_derive_alias`: (none registered) -/
#guard_msgs in
#fn_specs "__test_derive_alias"
