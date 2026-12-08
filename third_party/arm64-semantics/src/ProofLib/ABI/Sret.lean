/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Logic.ABI
public import ProofLib.Logic.Hoare

/-!
# AAPCS64 Indirect-Result (`x8` `sret`) Contract Combinators (`ProofLib.ABI.Sret`)

- **Layer / Role**: Untrusted AAPCS64 specification & proof infrastructure (`ProofLib.ABI`, zero `Iris` imports).
- **Purpose**: Provides first-class `@[expose]` `AbiSpec` and `AbiCallOk` combinators for AAPCS64
  subroutines returning structs larger than 16 bytes via the caller-allocated indirect-result
  address in `x8` (`rb.x8`):
  - `AbiSpec.sretUninit` and `AbiSpec.sretBytes` for subroutines initializing a caller-allocated
    `ptsToUninit rb.x8 outSize` buffer alongside register arguments `x0..x7`,
  - `AbiSpec.withSretUninit` and `AbiSpec.withSretPtsTo` for augmenting an existing `AbiSpec`
    with an `x8` indirect-result buffer,
  - `AbiCallOkSret` shorthand,
  - automatic `FrameX16` and `FrameX30` preservation lemmas (`sretUninit_frameX16`/`30`,
    `sretBytes_frameX16`/`30`, `withSretUninit_frameX16`/`30`, `withSretPtsTo_frameX16`/`30`), and
  - exact-stack callee entry reduction (`AbiCallOk.of_sret_exact_stack`,
    `AbiCallOk.of_sretBytes_exact_stack`).
-/

public section

set_option autoImplicit false

namespace Carbon

open Arm64
open Arm64.Process

namespace AbiSpec

/-! ## `AbiSpec` Indirect-Result (`x8` `sret`) Combinators -/

/-- AAPCS64 `sret` contract for a subroutine receiving an uninitialized caller-allocated output
    buffer `ptsToUninit rb.x8 outSize` in `x8` alongside register/spatial arguments `argPre rb`,
    establishing `sretPost rb.x8 rb rb'` on return while preserving invariant `frame`.
    Note that `x8` is caller-saved in AAPCS64, so `rb'.x8` need not equal `rb.x8`. -/
@[expose] def sretUninit (stackNeed outSize : Nat)
    (argPre : MachineRegs → SepProp)
    (sretPost : BitVec 64 → MachineRegs → MachineRegs → SepProp)
    (frame : SepProp := emp) : AbiSpec where
  stackNeed := stackNeed
  pre       := fun rb => ptsToUninit rb.x8 outSize ∗ argPre rb ∗ frame
  post      := fun rb rb' => sretPost rb.x8 rb rb' ∗ frame

/-- AAPCS64 `sret` byte-slice contract initializing `ptsToUninit rb.x8 outSize` into
    `ptsTo rb.x8 .full (outBytes rb rb')` plus `extraPost rb rb'` and invariant `frame`. -/
@[expose] def sretBytes (stackNeed outSize : Nat)
    (argPre : MachineRegs → SepProp)
    (outBytes : MachineRegs → MachineRegs → List (BitVec 8))
    (extraPost : MachineRegs → MachineRegs → SepProp := fun _ _ => emp)
    (frame : SepProp := emp) : AbiSpec where
  stackNeed := stackNeed
  pre       := fun rb => ptsToUninit rb.x8 outSize ∗ argPre rb ∗ frame
  post      := fun rb rb' => ptsTo rb.x8 .full (outBytes rb rb') ∗ extraPost rb rb' ∗ frame

/-- Augment an existing `AbiSpec` `base` with an uninitialized `x8` indirect-result buffer
    `ptsToUninit rb.x8 outSize`, producing `sretPost rb.x8 rb rb' ∗ base.post rb rb'`. -/
@[expose] def withSretUninit (base : AbiSpec) (outSize : Nat)
    (sretPost : BitVec 64 → MachineRegs → MachineRegs → SepProp) : AbiSpec where
  stackNeed := base.stackNeed
  pre       := fun rb => ptsToUninit rb.x8 outSize ∗ base.pre rb
  post      := fun rb rb' => sretPost rb.x8 rb rb' ∗ base.post rb rb'

/-- Augment an existing `AbiSpec` `base` with an initialized `x8` indirect-result buffer
    `ptsTo rb.x8 .full (oldBytes rb)`, producing `sretPost rb.x8 rb rb' ∗ base.post rb rb'`. -/
@[expose] def withSretPtsTo (base : AbiSpec)
    (oldBytes : MachineRegs → List (BitVec 8))
    (sretPost : BitVec 64 → MachineRegs → MachineRegs → SepProp) : AbiSpec where
  stackNeed := base.stackNeed
  pre       := fun rb => ptsTo rb.x8 .full (oldBytes rb) ∗ base.pre rb
  post      := fun rb rb' => sretPost rb.x8 rb rb' ∗ base.post rb rb'

/-! ## `FrameX16` & `FrameX30` Preservation Lemmas -/

theorem sretUninit_frameX16 {stackNeed outSize : Nat}
    {argPre : MachineRegs → SepProp}
    {sretPost : BitVec 64 → MachineRegs → MachineRegs → SepProp}
    {frame : SepProp}
    (hpre : ∀ rb v, argPre { rb with x16 := v } = argPre rb := by intro _ _; rfl)
    (hpost : ∀ rb rb' v, sretPost rb.x8 { rb with x16 := v } rb' = sretPost rb.x8 rb rb' :=
      by intro _ _ _; rfl) :
    (sretUninit stackNeed outSize argPre sretPost frame).FrameX16 := by
  refine ⟨fun rb v => ?_, fun rb rb' v => ?_⟩
  · dsimp only [sretUninit]
    rw [hpre rb v]
  · dsimp only [sretUninit]
    rw [hpost rb rb' v]

theorem sretUninit_frameX30 {stackNeed outSize : Nat}
    {argPre : MachineRegs → SepProp}
    {sretPost : BitVec 64 → MachineRegs → MachineRegs → SepProp}
    {frame : SepProp}
    (hpre : ∀ rb v, argPre { rb with x30 := v } = argPre rb := by intro _ _; rfl)
    (hpost : ∀ rb rb' v, sretPost rb.x8 { rb with x30 := v } rb' = sretPost rb.x8 rb rb' :=
      by intro _ _ _; rfl) :
    (sretUninit stackNeed outSize argPre sretPost frame).FrameX30 := by
  refine ⟨fun rb v => ?_, fun rb rb' v => ?_⟩
  · dsimp only [sretUninit]
    rw [hpre rb v]
  · dsimp only [sretUninit]
    rw [hpost rb rb' v]

theorem sretBytes_frameX16 {stackNeed outSize : Nat}
    {argPre : MachineRegs → SepProp}
    {outBytes : MachineRegs → MachineRegs → List (BitVec 8)}
    {extraPost : MachineRegs → MachineRegs → SepProp}
    {frame : SepProp}
    (hpre : ∀ rb v, argPre { rb with x16 := v } = argPre rb := by intro _ _; rfl)
    (hout : ∀ rb rb' v, outBytes { rb with x16 := v } rb' = outBytes rb rb' :=
      by intro _ _ _; rfl)
    (hextra : ∀ rb rb' v, extraPost { rb with x16 := v } rb' = extraPost rb rb' :=
      by intro _ _ _; rfl) :
    (sretBytes stackNeed outSize argPre outBytes extraPost frame).FrameX16 := by
  refine ⟨fun rb v => ?_, fun rb rb' v => ?_⟩
  · dsimp only [sretBytes]
    rw [hpre rb v]
  · dsimp only [sretBytes]
    rw [hout rb rb' v, hextra rb rb' v]

theorem sretBytes_frameX30 {stackNeed outSize : Nat}
    {argPre : MachineRegs → SepProp}
    {outBytes : MachineRegs → MachineRegs → List (BitVec 8)}
    {extraPost : MachineRegs → MachineRegs → SepProp}
    {frame : SepProp}
    (hpre : ∀ rb v, argPre { rb with x30 := v } = argPre rb := by intro _ _; rfl)
    (hout : ∀ rb rb' v, outBytes { rb with x30 := v } rb' = outBytes rb rb' :=
      by intro _ _ _; rfl)
    (hextra : ∀ rb rb' v, extraPost { rb with x30 := v } rb' = extraPost rb rb' :=
      by intro _ _ _; rfl) :
    (sretBytes stackNeed outSize argPre outBytes extraPost frame).FrameX30 := by
  refine ⟨fun rb v => ?_, fun rb rb' v => ?_⟩
  · dsimp only [sretBytes]
    rw [hpre rb v]
  · dsimp only [sretBytes]
    rw [hout rb rb' v, hextra rb rb' v]

theorem withSretUninit_frameX16 {base : AbiSpec} {outSize : Nat}
    {sretPost : BitVec 64 → MachineRegs → MachineRegs → SepProp}
    (hbase : base.FrameX16)
    (hpost : ∀ rb rb' v, sretPost rb.x8 { rb with x16 := v } rb' = sretPost rb.x8 rb rb' :=
      by intro _ _ _; rfl) :
    (base.withSretUninit outSize sretPost).FrameX16 := by
  refine ⟨fun rb v => ?_, fun rb rb' v => ?_⟩
  · dsimp only [withSretUninit]
    rw [hbase.1 rb v]
  · dsimp only [withSretUninit]
    rw [hpost rb rb' v, hbase.2 rb rb' v]

theorem withSretUninit_frameX30 {base : AbiSpec} {outSize : Nat}
    {sretPost : BitVec 64 → MachineRegs → MachineRegs → SepProp}
    (hbase : base.FrameX30)
    (hpost : ∀ rb rb' v, sretPost rb.x8 { rb with x30 := v } rb' = sretPost rb.x8 rb rb' :=
      by intro _ _ _; rfl) :
    (base.withSretUninit outSize sretPost).FrameX30 := by
  refine ⟨fun rb v => ?_, fun rb rb' v => ?_⟩
  · dsimp only [withSretUninit]
    rw [hbase.1 rb v]
  · dsimp only [withSretUninit]
    rw [hpost rb rb' v, hbase.2 rb rb' v]

theorem withSretPtsTo_frameX16 {base : AbiSpec}
    {oldBytes : MachineRegs → List (BitVec 8)}
    {sretPost : BitVec 64 → MachineRegs → MachineRegs → SepProp}
    (hbase : base.FrameX16)
    (hold : ∀ rb v, oldBytes { rb with x16 := v } = oldBytes rb := by intro _ _; rfl)
    (hpost : ∀ rb rb' v, sretPost rb.x8 { rb with x16 := v } rb' = sretPost rb.x8 rb rb' :=
      by intro _ _ _; rfl) :
    (base.withSretPtsTo oldBytes sretPost).FrameX16 := by
  refine ⟨fun rb v => ?_, fun rb rb' v => ?_⟩
  · dsimp only [withSretPtsTo]
    rw [hold rb v, hbase.1 rb v]
  · dsimp only [withSretPtsTo]
    rw [hpost rb rb' v, hbase.2 rb rb' v]

theorem withSretPtsTo_frameX30 {base : AbiSpec}
    {oldBytes : MachineRegs → List (BitVec 8)}
    {sretPost : BitVec 64 → MachineRegs → MachineRegs → SepProp}
    (hbase : base.FrameX30)
    (hold : ∀ rb v, oldBytes { rb with x30 := v } = oldBytes rb := by intro _ _; rfl)
    (hpost : ∀ rb rb' v, sretPost rb.x8 { rb with x30 := v } rb' = sretPost rb.x8 rb rb' :=
      by intro _ _ _; rfl) :
    (base.withSretPtsTo oldBytes sretPost).FrameX30 := by
  refine ⟨fun rb v => ?_, fun rb rb' v => ?_⟩
  · dsimp only [withSretPtsTo]
    rw [hold rb v, hbase.1 rb v]
  · dsimp only [withSretPtsTo]
    rw [hpost rb rb' v, hbase.2 rb rb' v]

end AbiSpec

export AbiSpec (
  sretUninit_frameX16
  sretUninit_frameX30
  sretBytes_frameX16
  sretBytes_frameX30
  withSretUninit_frameX16
  withSretUninit_frameX30
  withSretPtsTo_frameX16
  withSretPtsTo_frameX30
)

/-! ## `AbiCallOkSret` Judgment Shorthand & Exact-Stack Callee Entry Rules -/

/-- AAPCS64 indirect-result (`x8` `sret`) procedure-call contract shorthand. -/
abbrev AbiCallOkSret (onExit : Arm64.Process.ProcessOutcome → Prop)
    (entry : BitVec 64) (ctx : SepProp) (stackNeed outSize : Nat)
    (argPre : MachineRegs → SepProp)
    (sretPost : BitVec 64 → MachineRegs → MachineRegs → SepProp)
    (flavor : AbiFlavor := .sysv) : Prop :=
  AbiCallOk onExit entry ctx (AbiSpec.sretUninit stackNeed outSize argPre sretPost) flavor

namespace AbiCallOk

/-- Callee entry rule for `AbiSpec.sretUninit` (and `AbiCallOkSret`): introduces `rb` and
    `hsp : rb.sp.toNat % 16 = 0` and exposes
    `ctx ∗ regsOwn rb ∗ StackBelow rb.sp stackNeed ∗ ptsToUninit rb.x8 outSize ∗ argPre rb`
    directly without trailing `emp`. -/
theorem of_sret_exact_stack {onExit : ProcessOutcome → Prop} {entry : BitVec 64}
    {ctx : SepProp} {stackNeed outSize : Nat}
    {argPre : MachineRegs → SepProp}
    {sretPost : BitVec 64 → MachineRegs → MachineRegs → SepProp}
    {flavor : AbiFlavor}
    (hexact : ∀ rb : MachineRegs,
      rb.sp.toNat % 16 = 0 →
      Reaches onExit entry
        (ctx ∗ regsOwn rb ∗ StackBelow rb.sp stackNeed ∗ ptsToUninit rb.x8 outSize ∗ argPre rb)
        (fun pc' => ⌜pc' = rb.x30⌝ ∗
          ∃ₛ rb', ⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗
            regsOwn rb' ∗ StackBelow rb.sp stackNeed ∗ sretPost rb.x8 rb rb')) :
    AbiCallOk onExit entry ctx (AbiSpec.sretUninit stackNeed outSize argPre sretPost) flavor := by
  apply of_exact_stack
  intro rb hsp
  dsimp only [AbiSpec.sretUninit]
  simp only [sepConj_emp]
  exact hexact rb hsp

/-- Framed variant of `of_sret_exact_stack` for non-`emp` invariant `frame`. -/
theorem of_sret_framed_exact_stack {onExit : ProcessOutcome → Prop} {entry : BitVec 64}
    {ctx : SepProp} {stackNeed outSize : Nat}
    {argPre : MachineRegs → SepProp}
    {sretPost : BitVec 64 → MachineRegs → MachineRegs → SepProp}
    {frame : SepProp} {flavor : AbiFlavor}
    (hexact : ∀ rb : MachineRegs,
      rb.sp.toNat % 16 = 0 →
      Reaches onExit entry
        (ctx ∗ regsOwn rb ∗ StackBelow rb.sp stackNeed ∗
          ptsToUninit rb.x8 outSize ∗ argPre rb ∗ frame)
        (fun pc' => ⌜pc' = rb.x30⌝ ∗
          ∃ₛ rb', ⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗
            regsOwn rb' ∗ StackBelow rb.sp stackNeed ∗ sretPost rb.x8 rb rb' ∗ frame)) :
    AbiCallOk onExit entry ctx (AbiSpec.sretUninit stackNeed outSize argPre sretPost frame) flavor := by
  apply of_exact_stack
  intro rb hsp
  dsimp only [AbiSpec.sretUninit]
  exact hexact rb hsp

/-- Callee entry rule for `AbiSpec.sretBytes` with default `frame = emp`. -/
theorem of_sretBytes_exact_stack {onExit : ProcessOutcome → Prop} {entry : BitVec 64}
    {ctx : SepProp} {stackNeed outSize : Nat}
    {argPre : MachineRegs → SepProp}
    {outBytes : MachineRegs → MachineRegs → List (BitVec 8)}
    {extraPost : MachineRegs → MachineRegs → SepProp}
    {flavor : AbiFlavor}
    (hexact : ∀ rb : MachineRegs,
      rb.sp.toNat % 16 = 0 →
      Reaches onExit entry
        (ctx ∗ regsOwn rb ∗ StackBelow rb.sp stackNeed ∗ ptsToUninit rb.x8 outSize ∗ argPre rb)
        (fun pc' => ⌜pc' = rb.x30⌝ ∗
          ∃ₛ rb', ⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗
            regsOwn rb' ∗ StackBelow rb.sp stackNeed ∗
              ptsTo rb.x8 .full (outBytes rb rb') ∗ extraPost rb rb')) :
    AbiCallOk onExit entry ctx
      (AbiSpec.sretBytes stackNeed outSize argPre outBytes extraPost) flavor := by
  apply of_exact_stack
  intro rb hsp
  dsimp only [AbiSpec.sretBytes]
  simp only [sepConj_emp]
  exact hexact rb hsp

/-- Callee entry rule for `AbiSpec.withSretUninit`. -/
theorem of_withSretUninit_exact_stack {onExit : ProcessOutcome → Prop} {entry : BitVec 64}
    {ctx : SepProp} {base : AbiSpec} {outSize : Nat}
    {sretPost : BitVec 64 → MachineRegs → MachineRegs → SepProp}
    {flavor : AbiFlavor}
    (hexact : ∀ rb : MachineRegs,
      rb.sp.toNat % 16 = 0 →
      Reaches onExit entry
        (ctx ∗ regsOwn rb ∗ StackBelow rb.sp base.stackNeed ∗
          ptsToUninit rb.x8 outSize ∗ base.pre rb)
        (fun pc' => ⌜pc' = rb.x30⌝ ∗
          ∃ₛ rb', ⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗
            regsOwn rb' ∗ StackBelow rb.sp base.stackNeed ∗
              sretPost rb.x8 rb rb' ∗ base.post rb rb')) :
    AbiCallOk onExit entry ctx (base.withSretUninit outSize sretPost) flavor := by
  apply of_exact_stack
  intro rb hsp
  dsimp only [AbiSpec.withSretUninit]
  exact hexact rb hsp

/-- Callee entry rule for `AbiSpec.withSretPtsTo`. -/
theorem of_withSretPtsTo_exact_stack {onExit : ProcessOutcome → Prop} {entry : BitVec 64}
    {ctx : SepProp} {base : AbiSpec}
    {oldBytes : MachineRegs → List (BitVec 8)}
    {sretPost : BitVec 64 → MachineRegs → MachineRegs → SepProp}
    {flavor : AbiFlavor}
    (hexact : ∀ rb : MachineRegs,
      rb.sp.toNat % 16 = 0 →
      Reaches onExit entry
        (ctx ∗ regsOwn rb ∗ StackBelow rb.sp base.stackNeed ∗
          ptsTo rb.x8 .full (oldBytes rb) ∗ base.pre rb)
        (fun pc' => ⌜pc' = rb.x30⌝ ∗
          ∃ₛ rb', ⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗
            regsOwn rb' ∗ StackBelow rb.sp base.stackNeed ∗
              sretPost rb.x8 rb rb' ∗ base.post rb rb')) :
    AbiCallOk onExit entry ctx (base.withSretPtsTo oldBytes sretPost) flavor := by
  apply of_exact_stack
  intro rb hsp
  dsimp only [AbiSpec.withSretPtsTo]
  exact hexact rb hsp

end AbiCallOk

/-! ## Self-Contained Unit Tests (`private`) -/

private def testWidgetBytesSpec : AbiSpec :=
  AbiSpec.sretBytes 0 24
    (fun rb => ⌜rb.x0 = 42#64⌝)
    (fun rb _ => leBytes64 rb.x0 ++ leBytes64 rb.x1 ++ leBytes64 rb.x2)

private theorem testWidgetBytesSpec_frameX16 : testWidgetBytesSpec.FrameX16 :=
  sretBytes_frameX16

private theorem testWidgetBytesSpec_frameX30 : testWidgetBytesSpec.FrameX30 :=
  sretBytes_frameX30

private theorem test_sret_exact_stack_entry (onExit : ProcessOutcome → Prop)
    (entry : BitVec 64) (halign : entry.toNat % 4 = 0) :
    AbiCallOkSret onExit entry (codeWordAt entry 0xd65f03c0#32) 0 24
      (fun _ => emp)
      (fun outPtr _ _ => ptsToUninit outPtr 24) := by
  apply AbiCallOk.of_sret_exact_stack
  intro rb _hsp
  have hdec : Arm64.decode 0xd65f03c0#32 = some (.ret (.gpr 30#5)) := rfl
  have heval : evalPureInstr? entry (.ret (.gpr 30#5)) rb = some (rb.x30, rb) := rfl
  refine Reaches.step_pure_in_ctx Entails.rfl halign hdec heval ?_
  refine Reaches.mono_post ?_ (Reaches.refl onExit rb.x30 _)
  intro pc'
  refine sepConj_mono_right _ ?_
  have hdrop :
      (codeWordAt entry 0xd65f03c0#32 ∗ regsOwn rb ∗ StackBelow rb.sp 0 ∗
        ptsToUninit rb.x8 24 ∗ emp) ⊢
      (regsOwn rb ∗ StackBelow rb.sp 0 ∗ ptsToUninit rb.x8 24) := by
    simp only [sepConj_emp]
    exact sepConj_elim_right _ _
  refine Entails.trans hdrop ?_
  exact Entails.trans
    (pure_sepConj_intro_left (CalleeSavedPreserved.refl rb) Entails.rfl)
    (sepExists_intro
      (fun rb' => ⌜CalleeSavedPreserved rb rb'⌝ ∗
        regsOwn rb' ∗ StackBelow rb.sp 0 ∗ ptsToUninit rb.x8 24)
      rb)

end Carbon

end
