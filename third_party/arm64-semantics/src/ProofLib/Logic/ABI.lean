/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Logic.Hoare
public import ProofLib.BV.Decode

/-!
# AAPCS64 Procedure-Call Contract, Call Rules, & Linker Stubs (`ProofLib.Logic.ABI`)

- **Layer / Role**: Untrusted proof infrastructure (`ProofLib:Proof`, zero `Iris` imports).
- **Purpose**: Defines the AAPCS64 subroutine specification record `AbiSpec`, `X16`/`X30`
  scratch-register framing predicates (`AbiSpec.FrameX16`, `AbiSpec.FrameX30`), and the procedure
  contract judgment `AbiCallOk`, together with:
  - exact-stack callee reduction (`AbiCallOk.of_exact_stack`),
  - resource framing & consequence (`AbiCallOk.frame`, `AbiCallOk.conseq`, `AbiCallOk.mono_ctx`),
  - caller `BL`, relocated `branchWord` `BL`, `BLR`, and tail-call `B` composition rules,
  - closure under 4-byte `B` trampolines (`AbiCallOk.of_trampoline`, `AbiCallOk.of_branchWord_trampoline`)
    and 12-byte `ADRP x16; ADD x16, x16, :lo12:; BR x16` linker veneers (`AbiCallOk.of_x16_veneer`).
-/

public section

namespace Carbon

open Arm64
open Arm64.Obj
open Arm64.Process

/-! ## Alignment & Register-Preservation Helpers -/

/-- Adding `4 * k` modulo `2 ^ 64` preserves 4-byte instruction alignment. -/
theorem align4_add_mul4 {pc : BitVec 64} (h : pc.toNat % 4 = 0) (k : Nat) :
    (pc + BitVec.ofNat 64 (4 * k)).toNat % 4 = 0 := by
  rw [BitVec.toNat_add, BitVec.toNat_ofNat]
  have h1 : (pc.toNat + (4 * k) % 2 ^ 64) % 2 ^ 64 % 4 =
      (pc.toNat + (4 * k) % 2 ^ 64) % 4 := by
    have hdiv : 4 ∣ 2 ^ 64 := ⟨2 ^ 62, by decide⟩
    exact Nat.mod_mod_of_dvd _ hdiv
  have h2 : (4 * k) % 2 ^ 64 % 4 = (4 * k) % 4 := by
    have hdiv : 4 ∣ 2 ^ 64 := ⟨2 ^ 62, by decide⟩
    exact Nat.mod_mod_of_dvd _ hdiv
  rw [h1]
  omega

/-- Adding 4 bytes preserves 4-byte AArch64 instruction alignment (`% 4 = 0`). -/
theorem align4_add4 {pc : BitVec 64} (h : pc.toNat % 4 = 0) :
    (pc + 4#64).toNat % 4 = 0 :=
  align4_add_mul4 h 1

/-- Adding 8 bytes preserves 4-byte AArch64 instruction alignment (`% 4 = 0`). -/
theorem align4_add8 {pc : BitVec 64} (h : pc.toNat % 4 = 0) :
    (pc + 8#64).toNat % 4 = 0 :=
  align4_add_mul4 h 2

/-- `CalleeSavedPreserved` is invariant under overwriting scratch register `x16` (`IP0`) in the entry bank. -/
@[simp]
theorem calleeSavedPreserved_with_x16_left (rb post : MachineRegs) (v : BitVec 64) :
    CalleeSavedPreserved { rb with x16 := v } post ↔ CalleeSavedPreserved rb post := by
  constructor <;> intro h <;> cases h <;> constructor <;> assumption

/-- `CalleeSavedPreserved` is invariant under overwriting link register `x30` (`LR`) in the entry bank. -/
@[simp]
theorem calleeSavedPreserved_with_x30_left (rb post : MachineRegs) (v : BitVec 64) :
    CalleeSavedPreserved { rb with x30 := v } post ↔ CalleeSavedPreserved rb post := by
  constructor <;> intro h <;> cases h <;> constructor <;> assumption

/-- `CalleeSavedPreservedFor flavor` is invariant under overwriting scratch register `x16` (`IP0`). -/
@[simp]
theorem calleeSavedPreservedFor_with_x16_left (flavor : AbiFlavor) (rb post : MachineRegs) (v : BitVec 64) :
    CalleeSavedPreservedFor flavor { rb with x16 := v } post ↔ CalleeSavedPreservedFor flavor rb post := by
  cases flavor with
  | sysv => exact calleeSavedPreserved_with_x16_left rb post v
  | fixedX18 =>
    constructor
    · rintro ⟨hcs, hx18⟩
      exact ⟨(calleeSavedPreserved_with_x16_left rb post v).mp hcs, hx18⟩
    · rintro ⟨hcs, hx18⟩
      exact ⟨(calleeSavedPreserved_with_x16_left rb post v).mpr hcs, hx18⟩

/-- `CalleeSavedPreservedFor flavor` is invariant under overwriting link register `x30` (`LR`). -/
@[simp]
theorem calleeSavedPreservedFor_with_x30_left (flavor : AbiFlavor) (rb post : MachineRegs) (v : BitVec 64) :
    CalleeSavedPreservedFor flavor { rb with x30 := v } post ↔ CalleeSavedPreservedFor flavor rb post := by
  cases flavor with
  | sysv => exact calleeSavedPreserved_with_x30_left rb post v
  | fixedX18 =>
    constructor
    · rintro ⟨hcs, hx18⟩
      exact ⟨(calleeSavedPreserved_with_x30_left rb post v).mp hcs, hx18⟩
    · rintro ⟨hcs, hx18⟩
      exact ⟨(calleeSavedPreserved_with_x30_left rb post v).mpr hcs, hx18⟩

/-- Loop-body register preservation invariant: all 20 AAPCS64 callee-saved registers
    (`CalleeSavedPreserved`: `x19`–`x29`, `sp`, `d8`–`d15`) **plus** the link register `x30`.
    Use in place of bare `CalleeSavedPreserved` across mid-function loops and `Reaches.cut_at`
    helpers that return via `RET` without re-loading `x30` from the stack. -/
structure AbiLoopPreserved (pre post : MachineRegs) : Prop
    extends CalleeSavedPreserved pre post where
  x30_eq : post.x30 = pre.x30 := by rfl

namespace AbiLoopPreserved

/-- Reflexivity of `AbiLoopPreserved` (all callee-saved registers plus link register `x30` preserved). -/
@[refl]
theorem refl (rb : MachineRegs) : AbiLoopPreserved rb rb := {}

/-- Transitivity of `AbiLoopPreserved` across consecutive loop iterations or control-flow cuts. -/
theorem trans {r1 r2 r3 : MachineRegs}
    (h1 : AbiLoopPreserved r1 r2) (h2 : AbiLoopPreserved r2 r3) :
    AbiLoopPreserved r1 r3 :=
  { toCalleeSavedPreserved := h1.toCalleeSavedPreserved.trans h2.toCalleeSavedPreserved
    x30_eq := h2.x30_eq.trans h1.x30_eq }

/-- Construct `AbiLoopPreserved` from `CalleeSavedPreserved` and an explicit link register `x30` equality. -/
theorem of_cs_x30 {pre post : MachineRegs}
    (hcs : CalleeSavedPreserved pre post) (hx30 : post.x30 = pre.x30) :
    AbiLoopPreserved pre post :=
  { toCalleeSavedPreserved := hcs, x30_eq := hx30 }

/-- Forget link register `x30` preservation from `AbiLoopPreserved` to obtain `CalleeSavedPreserved`. -/
theorem toCalleeSaved {pre post : MachineRegs} (h : AbiLoopPreserved pre post) :
    CalleeSavedPreserved pre post :=
  h.toCalleeSavedPreserved

end AbiLoopPreserved

/-- `AbiLoopPreserved` is invariant under overwriting scratch register `x16` (`IP0`) in the entry bank. -/
@[simp]
theorem abiLoopPreserved_with_x16_left (pre post : MachineRegs) (v : BitVec 64) :
    AbiLoopPreserved { pre with x16 := v } post ↔ AbiLoopPreserved pre post := by
  constructor
  · intro h
    exact AbiLoopPreserved.of_cs_x30
      ((calleeSavedPreserved_with_x16_left pre post v).mp h.toCalleeSavedPreserved)
      h.x30_eq
  · intro h
    exact AbiLoopPreserved.of_cs_x30
      ((calleeSavedPreserved_with_x16_left pre post v).mpr h.toCalleeSavedPreserved)
      h.x30_eq

/-- Flavor-parameterized loop-body register preservation (`AbiLoopPreserved` plus `post.x18 = pre.x18`
    under `.fixedX18`; definitionally equal to `AbiLoopPreserved pre post` under `.sysv`). -/
abbrev AbiLoopPreservedFor (flavor : AbiFlavor) (pre post : MachineRegs) : Prop :=
  match flavor with
  | .sysv => AbiLoopPreserved pre post
  | .fixedX18 => AbiLoopPreserved pre post ∧ post.x18 = pre.x18

namespace AbiLoopPreservedFor

@[refl]
theorem refl (flavor : AbiFlavor) (rb : MachineRegs) : AbiLoopPreservedFor flavor rb rb := by
  cases flavor with
  | sysv => exact AbiLoopPreserved.refl rb
  | fixedX18 => exact ⟨AbiLoopPreserved.refl rb, rfl⟩

theorem trans {flavor : AbiFlavor} {r1 r2 r3 : MachineRegs}
    (h1 : AbiLoopPreservedFor flavor r1 r2) (h2 : AbiLoopPreservedFor flavor r2 r3) :
    AbiLoopPreservedFor flavor r1 r3 := by
  cases flavor with
  | sysv => exact AbiLoopPreserved.trans h1 h2
  | fixedX18 => exact ⟨AbiLoopPreserved.trans h1.1 h2.1, h2.2.trans h1.2⟩

theorem of_cs_x30 {flavor : AbiFlavor} {pre post : MachineRegs}
    (hcs : CalleeSavedPreservedFor flavor pre post) (hx30 : post.x30 = pre.x30) :
    AbiLoopPreservedFor flavor pre post := by
  cases flavor with
  | sysv => exact AbiLoopPreserved.of_cs_x30 hcs hx30
  | fixedX18 => exact ⟨AbiLoopPreserved.of_cs_x30 hcs.1 hx30, hcs.2⟩

theorem toCalleeSaved {flavor : AbiFlavor} {pre post : MachineRegs}
    (h : AbiLoopPreservedFor flavor pre post) :
    CalleeSavedPreservedFor flavor pre post := by
  cases flavor with
  | sysv => exact AbiLoopPreserved.toCalleeSaved h
  | fixedX18 => exact ⟨AbiLoopPreserved.toCalleeSaved h.1, h.2⟩

theorem toSysv {flavor : AbiFlavor} {pre post : MachineRegs}
    (h : AbiLoopPreservedFor flavor pre post) :
    AbiLoopPreserved pre post := by
  cases flavor with
  | sysv => exact h
  | fixedX18 => exact h.1

theorem x18_eq {pre post : MachineRegs} (h : AbiLoopPreservedFor .fixedX18 pre post) :
    post.x18 = pre.x18 :=
  h.2

end AbiLoopPreservedFor

@[simp]
theorem abiLoopPreservedFor_with_x16_left (flavor : AbiFlavor) (pre post : MachineRegs) (v : BitVec 64) :
    AbiLoopPreservedFor flavor { pre with x16 := v } post ↔ AbiLoopPreservedFor flavor pre post := by
  cases flavor with
  | sysv => exact abiLoopPreserved_with_x16_left pre post v
  | fixedX18 =>
    constructor
    · rintro ⟨h, hx18⟩
      exact ⟨(abiLoopPreserved_with_x16_left pre post v).mp h, hx18⟩
    · rintro ⟨h, hx18⟩
      exact ⟨(abiLoopPreserved_with_x16_left pre post v).mpr h, hx18⟩

/-! ## AAPCS64 Specification Record (`AbiSpec`) & Contract Judgment (`AbiCallOk`) -/

/-- AAPCS64 subroutine specification parameterized by entry and exit register banks:
    - `stackNeed`: upper bound on downward stack bytes `[sp - stackNeed, sp)` touched by the callee,
    - `pre rb`: caller-transferred separation-logic precondition at entry `rb`,
    - `post rb rb'`: callee-returned separation-logic postcondition relating entry `rb` to exit `rb'`. -/
structure AbiSpec where
  stackNeed : Nat := 0
  pre       : MachineRegs → SepProp
  post      : MachineRegs → MachineRegs → SepProp

namespace AbiSpec

/-- `spec` is independent of the intra-procedure-call scratch register `X16` (`IP0`), allowing calls
    to pass transparently through 12-byte `ADRP x16; ADD x16; BR x16` linker veneers. -/
@[expose] def FrameX16 (spec : AbiSpec) : Prop :=
  (∀ rb v, spec.pre { rb with x16 := v } = spec.pre rb) ∧
  (∀ rb rb' v, spec.post { rb with x16 := v } rb' = spec.post rb rb')

/-- `spec` does not inspect the entry link register `rb.x30` except as the return PC target,
    so `BL` call sites can substitute the pre-`BL` register bank `rb` directly into `pre`/`post`. -/
@[expose] def FrameX30 (spec : AbiSpec) : Prop :=
  (∀ rb v, spec.pre { rb with x30 := v } = spec.pre rb) ∧
  (∀ rb rb' v, spec.post { rb with x30 := v } rb' = spec.post rb rb')

/-- `spec` does not inspect the platform register `X18` in its entry register bank `rb`. -/
@[expose] def FrameX18 (spec : AbiSpec) : Prop :=
  (∀ rb v, spec.pre { rb with x18 := v } = spec.pre rb) ∧
  (∀ rb rb' v, spec.post { rb with x18 := v } rb' = spec.post rb rb')

/-- Frame an invariant separation-logic resource `R` onto both `pre` and `post` of `spec`. -/
@[expose] def frame (spec : AbiSpec) (R : SepProp) : AbiSpec where
  stackNeed := spec.stackNeed
  pre       := fun rb => spec.pre rb ∗ R
  post      := fun rb rb' => spec.post rb rb' ∗ R

/-- Framing an invariant resource `R` onto an `AbiSpec` preserves `FrameX16` scratch-register independence. -/
theorem FrameX16.frame {spec : AbiSpec} (h : spec.FrameX16) (R : SepProp) :
    (spec.frame R).FrameX16 :=
  ⟨fun rb v => by simp [AbiSpec.frame, h.1 rb v],
   fun rb rb' v => by simp [AbiSpec.frame, h.2 rb rb' v]⟩

/-- Framing an invariant resource `R` onto an `AbiSpec` preserves `FrameX30` link-register independence. -/
theorem FrameX30.frame {spec : AbiSpec} (h : spec.FrameX30) (R : SepProp) :
    (spec.frame R).FrameX30 :=
  ⟨fun rb v => by simp [AbiSpec.frame, h.1 rb v],
   fun rb rb' v => by simp [AbiSpec.frame, h.2 rb rb' v]⟩

/-- Framing an invariant resource `R` onto an `AbiSpec` preserves `FrameX18` platform-register independence. -/
theorem FrameX18.frame {spec : AbiSpec} (h : spec.FrameX18) (R : SepProp) :
    (spec.frame R).FrameX18 :=
  ⟨fun rb v => by simp [AbiSpec.frame, h.1 rb v],
   fun rb rb' v => by simp [AbiSpec.frame, h.2 rb rb' v]⟩

end AbiSpec

/-- AAPCS64 procedure-call contract at `entry` under code/global context `ctx` and ABI `flavor`
    (defaults to `.sysv`): for any 16-byte aligned `rb.sp` and caller stack capacity
    `cap ≥ spec.stackNeed`, execution from `entry` safely returns to `rb.x30` preserving
    `CalleeSavedPreservedFor flavor rb rb'` (including `rb'.sp = rb.sp`, plus `rb'.x18 = rb.x18`
    under `.fixedX18`) and the full caller stack `StackBelow rb.sp cap`. -/
@[expose] def AbiCallOk (onExit : ProcessOutcome → Prop) (entry : BitVec 64)
    (ctx : SepProp) (spec : AbiSpec) (flavor : AbiFlavor := .sysv) : Prop :=
  AbiFlavor.casesOn (motive := fun _ => Prop) flavor
    (∀ (rb : MachineRegs) (cap : Nat),
      rb.sp.toNat % 16 = 0 →
      spec.stackNeed ≤ cap →
      Reaches onExit entry
        (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb)
        (fun pc' => ⌜pc' = rb.x30⌝ ∗
          ∃ₛ rb', ⌜CalleeSavedPreserved rb rb'⌝ ∗
            regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb'))
    (∀ (rb : MachineRegs) (cap : Nat),
      rb.sp.toNat % 16 = 0 →
      spec.stackNeed ≤ cap →
      Reaches onExit entry
        (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb)
        (fun pc' => ⌜pc' = rb.x30⌝ ∗
          ∃ₛ rb', ⌜CalleeSavedPreserved rb rb' ∧ rb'.x18 = rb.x18⌝ ∗
            regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb'))

namespace AbiCallOk

/-- Unified characterization of `AbiCallOk` across all `AbiFlavor` values using
    `CalleeSavedPreservedFor flavor`. Under concrete `.sysv`, `AbiCallOk` itself reduces directly
    to `CalleeSavedPreserved` without exposing `CalleeSavedPreservedFor`. -/
theorem def_iff {onExit : ProcessOutcome → Prop} {entry : BitVec 64}
    {ctx : SepProp} {spec : AbiSpec} {flavor : AbiFlavor} :
    AbiCallOk onExit entry ctx spec flavor ↔
      ∀ (rb : MachineRegs) (cap : Nat),
        rb.sp.toNat % 16 = 0 →
        spec.stackNeed ≤ cap →
        Reaches onExit entry
          (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb)
          (fun pc' => ⌜pc' = rb.x30⌝ ∗
            ∃ₛ rb', ⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗
              regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb') := by
  cases flavor <;> exact Iff.rfl

/-! ### Exact-Stack Callee Reduction & Structural Rules -/

/-- Callee proof rule: verifying the subroutine body at exact stack capacity `spec.stackNeed`
    automatically establishes `AbiCallOk` for ALL `cap ≥ spec.stackNeed` by framing the lower
    unused stack slice `[sp - cap, sp - spec.stackNeed)`. -/
theorem of_exact_stack {onExit : ProcessOutcome → Prop} {entry : BitVec 64}
    {ctx : SepProp} {spec : AbiSpec} {flavor : AbiFlavor}
    (hexact : ∀ rb : MachineRegs,
      rb.sp.toNat % 16 = 0 →
      Reaches onExit entry
        (ctx ∗ regsOwn rb ∗ StackBelow rb.sp spec.stackNeed ∗ spec.pre rb)
        (fun pc' => ⌜pc' = rb.x30⌝ ∗
          ∃ₛ rb', ⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗
            regsOwn rb' ∗ StackBelow rb.sp spec.stackNeed ∗ spec.post rb rb')) :
    AbiCallOk onExit entry ctx spec flavor := by
  refine def_iff.mpr fun rb cap hsp hle => ?_
  let lower := ⌜cap ≤ rb.sp.toNat⌝ ∗ ptsToUninit (rb.sp - BitVec.ofNat 64 cap) (cap - spec.stackNeed)
  have hpre :
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) =
        ((ctx ∗ regsOwn rb ∗ StackBelow rb.sp spec.stackNeed ∗ spec.pre rb) ∗ lower) := by
    rw [stackBelow_split_bottom hle]
    dsimp only [lower]
    ac_rfl
  rw [hpre]
  refine Reaches.mono_post ?_ (Reaches.frame lower (hexact rb hsp))
  intro pc'
  rw [sepConj_assoc, sepExists_sepConj_left]
  refine sepConj_mono_right _ (sepExists_mono fun rb' => ?_)
  have hpost :
      ((⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗ regsOwn rb' ∗ StackBelow rb.sp spec.stackNeed ∗ spec.post rb rb') ∗ lower) =
        (⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb') := by
    rw [stackBelow_split_bottom hle]
    dsimp only [lower]
    ac_rfl
  exact Entails.of_eq hpost

/-- Forget platform-specific register preservation (`X18`) to view any `AbiCallOk` contract
    under the standard `.sysv` ABI flavor. -/
theorem toSysv {onExit : ProcessOutcome → Prop} {entry : BitVec 64}
    {ctx : SepProp} {spec : AbiSpec} {flavor : AbiFlavor}
    (hok : AbiCallOk onExit entry ctx spec flavor) :
    AbiCallOk onExit entry ctx spec .sysv := by
  intro rb cap hsp hle
  refine Reaches.mono_post ?_ (def_iff.mp hok rb cap hsp hle)
  intro pc'
  refine sepConj_mono_right _ (sepExists_mono fun rb' => ?_)
  exact pure_sepConj_elim_left fun hcs =>
    pure_sepConj_intro_left (CalleeSavedPreservedFor.toSysv hcs) Entails.rfl

/-- Strengthen the code/global context (`ctx' ⊢ ctx`). -/
theorem mono_ctx {onExit : ProcessOutcome → Prop} {entry : BitVec 64}
    {ctx ctx' : SepProp} {spec : AbiSpec} {flavor : AbiFlavor}
    (hctx : ctx' ⊢ ctx)
    (hok : AbiCallOk onExit entry ctx spec flavor) :
    AbiCallOk onExit entry ctx' spec flavor :=
  def_iff.mpr fun rb cap hsp hle =>
    Reaches.mono_pre (sepConj_mono_left _ hctx) (def_iff.mp hok rb cap hsp hle)

/-- Weaken `spec` (`need ≤ need'`, `pre' ⊢ pre`, `post ⊢ post'`). -/
theorem conseq {onExit : ProcessOutcome → Prop} {entry : BitVec 64}
    {ctx : SepProp} {spec spec' : AbiSpec} {flavor : AbiFlavor}
    (hneed : spec.stackNeed ≤ spec'.stackNeed)
    (hpre : ∀ rb, spec'.pre rb ⊢ spec.pre rb)
    (hpost : ∀ rb rb', spec.post rb rb' ⊢ spec'.post rb rb')
    (hok : AbiCallOk onExit entry ctx spec flavor) :
    AbiCallOk onExit entry ctx spec' flavor :=
  def_iff.mpr fun rb cap hsp hle =>
    Reaches.conseq
      (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (hpre rb))))
      (fun _ => sepConj_mono_right _ (sepExists_mono fun rb' =>
        sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (hpost rb rb')))))
      (def_iff.mp hok rb cap hsp (Nat.le_trans hneed hle))

/-- Weaken an `AbiCallOk` procedure contract by increasing its required `stackNeed` bound. -/
theorem mono_stackNeed {onExit : ProcessOutcome → Prop} {entry : BitVec 64}
    {ctx : SepProp} {spec : AbiSpec} {flavor : AbiFlavor} {need' : Nat}
    (hneed : spec.stackNeed ≤ need')
    (hok : AbiCallOk onExit entry ctx spec flavor) :
    AbiCallOk onExit entry ctx { spec with stackNeed := need' } flavor :=
  conseq hneed (fun _ => Entails.rfl) (fun _ _ => Entails.rfl) hok

/-- Eliminate a basic update (`|==>`) from the postcondition of an `AbiCallOk` contract. -/
theorem elim_post_bupd {onExit : ProcessOutcome → Prop} {entry : BitVec 64}
    {ctx : SepProp} {spec : AbiSpec} {flavor : AbiFlavor}
    (hok : AbiCallOk onExit entry ctx
      { spec with post := fun rb rb' => |==> spec.post rb rb' } flavor) :
    AbiCallOk onExit entry ctx spec flavor := by
  refine def_iff.mpr fun rb cap hsp hle => ?_
  refine Reaches.bupd_post (Reaches.mono_post (fun pc' => ?_) (def_iff.mp hok rb cap hsp hle))
  refine Entails.trans (sepConj_mono_right ⌜pc' = rb.x30⌝ (sepExists_elim fun rb' => ?_))
    (bupd_frame_l ⌜pc' = rb.x30⌝ _)
  refine Entails.trans
    (sepConj_mono_right ⌜CalleeSavedPreservedFor flavor rb rb'⌝
      (sepConj_mono_right (regsOwn rb')
        (bupd_frame_l (StackBelow rb.sp cap) (spec.post rb rb')))) ?_
  refine Entails.trans
    (sepConj_mono_right ⌜CalleeSavedPreservedFor flavor rb rb'⌝
      (bupd_frame_l (regsOwn rb') _)) ?_
  refine Entails.trans (bupd_frame_l ⌜CalleeSavedPreservedFor flavor rb rb'⌝ _) ?_
  exact bupd_mono (sepExists_intro
    (fun rb'' => ⌜CalleeSavedPreservedFor flavor rb rb''⌝ ∗ regsOwn rb'' ∗
      StackBelow rb.sp cap ∗ spec.post rb rb'') rb')

/-- Frame an invariant separation-logic resource `R` onto `spec`. -/
theorem frame {onExit : ProcessOutcome → Prop} {entry : BitVec 64}
    {ctx : SepProp} {spec : AbiSpec} {flavor : AbiFlavor} (R : SepProp)
    (hok : AbiCallOk onExit entry ctx spec flavor) :
    AbiCallOk onExit entry ctx (spec.frame R) flavor := by
  refine def_iff.mpr fun rb cap hsp hle => ?_
  unfold AbiSpec.frame at hle ⊢
  dsimp only at hle ⊢
  have hpre :
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ (spec.pre rb ∗ R)) =
        ((ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) ∗ R) := by ac_rfl
  rw [hpre]
  refine Reaches.mono_post ?_ (Reaches.frame R (def_iff.mp hok rb cap hsp hle))
  intro pc'
  rw [sepConj_assoc, sepExists_sepConj_left]
  refine sepConj_mono_right _ (sepExists_mono fun rb' => ?_)
  have hpost :
      ((⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb') ∗ R) =
        (⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗ (spec.post rb rb' ∗ R)) := by
    ac_rfl
  exact Entails.of_eq hpost

/-! ### Caller `BL`, Relocated `branchWord` `BL`, `BLR`, & Tail-Call `B` Rules -/

/-- Caller `BL entry` rule (`Arm64.decode word = some (.bl (entry - pc))`) from persistent `ctx`
    with arbitrary caller frame `R`, continuing at `pc + 4#64`. -/
theorem step_bl {onExit : ProcessOutcome → Prop} {pc entry : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {rb : MachineRegs} {cap : Nat}
    {spec : AbiSpec} {flavor : AbiFlavor} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some (.bl (entry - pc)))
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit entry ctx spec flavor)
    (hcont : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post { rb with x30 := pc + 4#64 } rb' ∗ R)
        post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre { rb with x30 := pc + 4#64 } ∗ R)
      post := by
  refine Reaches.step_pure_in_ctx hcode halign hdec (evalPureInstr?_branch_bl pc entry rb) ?_
  let rb1 : MachineRegs := { rb with x30 := pc + 4#64 }
  have hsp1 : rb1.sp = rb.sp := rfl
  have hpre :
      (ctx ∗ regsOwn rb1 ∗ StackBelow rb.sp cap ∗ spec.pre rb1 ∗ R) =
        ((ctx ∗ regsOwn rb1 ∗ StackBelow rb1.sp cap ∗ spec.pre rb1) ∗ (ctx ∗ R)) := by
    rw [hsp1]
    conv => lhs; rw [pers_dup ctx]
    ac_rfl
  rw [hpre]
  refine ReachesAt.to_reaches (ReachesAt.frame (ctx ∗ R) (def_iff.mp hok rb1 cap hsp hcap)) ?_
  rw [sepExists_sepConj_left]
  refine Reaches.exists_left fun rb' => ?_
  rw [← sepConj_assoc]
  have hpure_front :
      ((⌜CalleeSavedPreservedFor flavor rb1 rb'⌝ ∗ regsOwn rb' ∗ StackBelow rb1.sp cap ∗ spec.post rb1 rb') ∗ ctx ∗ R) =
        (⌜CalleeSavedPreservedFor flavor rb1 rb'⌝ ∗
          (ctx ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb1 rb' ∗ R)) := by
    change ((⌜CalleeSavedPreservedFor flavor rb1 rb'⌝ ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb1 rb') ∗ ctx ∗ R) = _
    ac_rfl
  rw [sepConj_assoc, hpure_front]
  refine Reaches.pure_left fun hcs => ?_
  exact hcont rb' ((calleeSavedPreservedFor_with_x30_left flavor rb rb' (pc + 4#64)).mp hcs)

/-- Caller `BL entry` rule specialized to `spec.FrameX30` (so `pre` and `post` refer directly to
    the pre-`BL` register bank `rb`). -/
theorem step_bl_frameX30 {onExit : ProcessOutcome → Prop} {pc entry : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {rb : MachineRegs} {cap : Nat}
    {spec : AbiSpec} {flavor : AbiFlavor} {post : BitVec 64 → SepProp}
    (hx30 : spec.FrameX30)
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some (.bl (entry - pc)))
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit entry ctx spec flavor)
    (hcont : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb' ∗ R)
        post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb ∗ R)
      post := by
  rw [← hx30.1 rb (pc + 4#64)]
  refine step_bl hcode halign hdec hsp hcap hok fun rb' hcs => ?_
  rw [hx30.2 rb rb' (pc + 4#64)]
  exact hcont rb' hcs

/-- Caller relocated `BL entry` rule (`branchWord w pc entry` with `R_AARCH64_CALL26`). -/
theorem step_branchWord_bl {onExit : ProcessOutcome → Prop} {pc entry : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {w : BitVec 32} {rb : MachineRegs} {cap : Nat}
    {spec : AbiSpec} {flavor : AbiFlavor} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 (branchWord w pc entry)))
    (halign : pc.toNat % 4 = 0)
    (hw : w &&& 0xfc000000#32 = 0x94000000#32)
    (hrange : BranchInRange pc entry)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit entry ctx spec flavor)
    (hcont : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post { rb with x30 := pc + 4#64 } rb' ∗ R)
        post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre { rb with x30 := pc + 4#64 } ∗ R)
      post :=
  step_bl hcode halign (decode_branchWord_bl hw hrange) hsp hcap hok hcont

/-- Indirect call `BLR Xn` rule (`Arm64.decode word = some (.blr rn)`, `rb.readReg64 rn = entry`). -/
theorem step_blr {onExit : ProcessOutcome → Prop} {pc entry : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {rn : Reg} {rb : MachineRegs} {cap : Nat}
    {spec : AbiSpec} {flavor : AbiFlavor} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some (.blr rn))
    (htarget : rb.readReg64 rn = entry)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit entry ctx spec flavor)
    (hcont : ∀ rb', CalleeSavedPreservedFor flavor rb rb' →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post { rb with x30 := pc + 4#64 } rb' ∗ R)
        post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre { rb with x30 := pc + 4#64 } ∗ R)
      post := by
  have heval : evalPureInstr? pc (.blr rn) rb = some (entry, { rb with x30 := pc + 4#64 }) := by
    change some (rb.readReg64 rn, { rb with x30 := pc + 4#64 }) = _
    rw [htarget]
  refine Reaches.step_pure_in_ctx hcode halign hdec heval ?_
  let rb1 : MachineRegs := { rb with x30 := pc + 4#64 }
  have hsp1 : rb1.sp = rb.sp := rfl
  have hpre :
      (ctx ∗ regsOwn rb1 ∗ StackBelow rb.sp cap ∗ spec.pre rb1 ∗ R) =
        ((ctx ∗ regsOwn rb1 ∗ StackBelow rb1.sp cap ∗ spec.pre rb1) ∗ (ctx ∗ R)) := by
    rw [hsp1]
    conv => lhs; rw [pers_dup ctx]
    ac_rfl
  rw [hpre]
  refine ReachesAt.to_reaches (ReachesAt.frame (ctx ∗ R) (def_iff.mp hok rb1 cap hsp hcap)) ?_
  rw [sepExists_sepConj_left]
  refine Reaches.exists_left fun rb' => ?_
  have hpure_front :
      ((⌜CalleeSavedPreservedFor flavor rb1 rb'⌝ ∗ regsOwn rb' ∗ StackBelow rb1.sp cap ∗ spec.post rb1 rb') ∗ (ctx ∗ R)) =
        (⌜CalleeSavedPreservedFor flavor rb1 rb'⌝ ∗
          (ctx ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb1 rb' ∗ R)) := by
    change ((⌜CalleeSavedPreservedFor flavor rb1 rb'⌝ ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb1 rb') ∗ (ctx ∗ R)) = _
    ac_rfl
  rw [hpure_front]
  refine Reaches.pure_left fun hcs => ?_
  exact hcont rb' ((calleeSavedPreservedFor_with_x30_left flavor rb rb' (pc + 4#64)).mp hcs)

/-- Tail-call `B entry` rule (`Arm64.decode word = some (.b (entry - pc))`) when `rb` already
    carries the caller's return address `rb.x30`. -/
theorem tail_call_b {onExit : ProcessOutcome → Prop} {pc entry : BitVec 64}
    {ctx : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some (.b (entry - pc)))
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit entry ctx spec flavor) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb)
      (fun pc' => ⌜pc' = rb.x30⌝ ∗
        ∃ₛ rb', ⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗
          regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb') := by
  refine Reaches.step_pure_in_ctx hcode halign hdec (evalPureInstr?_branch_b pc entry rb) ?_
  exact def_iff.mp hok rb cap hsp hcap

/-- Indirect tail-call `BR Xn` rule (`Arm64.decode word = some (.br rn)`, `rb.readReg64 rn = entry`)
    when `rb` already carries the caller's return address `rb.x30`. -/
theorem tail_call_br {onExit : ProcessOutcome → Prop} {pc entry : BitVec 64}
    {ctx : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {rn : Reg} {rb : MachineRegs} {cap : Nat} {spec : AbiSpec} {flavor : AbiFlavor}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some (.br rn))
    (htarget : rb.readReg64 rn = entry)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcap : spec.stackNeed ≤ cap)
    (hok : AbiCallOk onExit entry ctx spec flavor) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb)
      (fun pc' => ⌜pc' = rb.x30⌝ ∗
        ∃ₛ rb', ⌜CalleeSavedPreservedFor flavor rb rb'⌝ ∗
          regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb') := by
  have heval : evalPureInstr? pc (.br rn) rb = some (entry, rb) := by
    change some (rb.readReg64 rn, rb) = _
    rw [htarget]
  refine Reaches.step_pure_in_ctx hcode halign hdec heval ?_
  exact def_iff.mp hok rb cap hsp hcap

/-! ### Linker Trampoline (`B target`) & `X16` Long-Branch Veneer Closure -/

/-- Closure of `AbiCallOk` under a 4-byte unconditional `B target` trampoline at `tramp`. -/
theorem of_trampoline {onExit : ProcessOutcome → Prop} {tramp target : BitVec 64}
    {ctx : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {spec : AbiSpec} {flavor : AbiFlavor}
    (hcode : ctx ⊢ codeAt tramp (leBytes32 word))
    (halign : tramp.toNat % 4 = 0)
    (hdec : Arm64.decode word = some (.b (target - tramp)))
    (hok : AbiCallOk onExit target ctx spec flavor) :
    AbiCallOk onExit tramp ctx spec flavor :=
  def_iff.mpr fun _ _ hsp hcap => tail_call_b hcode halign hdec hsp hcap hok

/-- Closure of `AbiCallOk` under a relocated `branchWord` `B target` trampoline (`R_AARCH64_JUMP26`). -/
theorem of_branchWord_trampoline {onExit : ProcessOutcome → Prop} {tramp target : BitVec 64}
    {ctx : SepProp} [SepPersistent ctx]
    {w : BitVec 32} {spec : AbiSpec} {flavor : AbiFlavor}
    (hcode : ctx ⊢ codeAt tramp (leBytes32 (branchWord w tramp target)))
    (halign : tramp.toNat % 4 = 0)
    (hw : w &&& 0xfc000000#32 = 0x14000000#32)
    (hrange : BranchInRange tramp target)
    (hok : AbiCallOk onExit target ctx spec flavor) :
    AbiCallOk onExit tramp ctx spec flavor :=
  of_trampoline hcode halign (decode_branchWord_b hw hrange) hok

/-- Canonical 32-bit encoding of `BR X16` (`0xd61f0200`). -/
@[expose] def brX16Word : BitVec 32 := 0xd61f0200#32

/-- Decoding `brX16Word` yields the indirect branch instruction `BR X16`. -/
theorem decode_brX16Word : Arm64.decode brX16Word = some (.br (.gpr 16#5)) := rfl

/-- Closure of `AbiCallOk` under a 12-byte AArch64 linker long-branch veneer at `veneer`
    (`ADRP x16, target; ADD x16, x16, :lo12:target; BR x16`) for any `spec.FrameX16` contract
    (raw decoded instruction form). -/
theorem of_x16_veneer_raw {onExit : ProcessOutcome → Prop} {veneer target : BitVec 64}
    {ctx : SepProp} [SepPersistent ctx]
    {wAdrp wAdd wBr : BitVec 32} {spec : AbiSpec} {flavor : AbiFlavor}
    (hx16 : spec.FrameX16)
    (halign : veneer.toNat % 4 = 0)
    (hcode0 : ctx ⊢ codeAt veneer (leBytes32 wAdrp))
    (hcode1 : ctx ⊢ codeAt (veneer + 4#64) (leBytes32 wAdd))
    (hcode2 : ctx ⊢ codeAt (veneer + 8#64) (leBytes32 wBr))
    (hdec0 : Arm64.decode wAdrp = some (.adr true (.gpr 16#5) (pageOf target - pageOf veneer)))
    (hdec1 : Arm64.decode wAdd =
      some (.addSubImm .W64 .ADD (.gpr 16#5) (.gpr 16#5) (target.extractLsb' 0 12) false))
    (hdec2 : Arm64.decode wBr = some (.br (.gpr 16#5)))
    (hok : AbiCallOk onExit target ctx spec flavor) :
    AbiCallOk onExit veneer ctx spec flavor := by
  refine def_iff.mpr fun rb cap hsp hcap => ?_
  have hev0 :
      evalPureInstr? veneer (.adr true (.gpr 16#5) (pageOf target - pageOf veneer)) rb =
        some (veneer + 4#64, { rb with x16 := pageOf target }) :=
    evalPureInstr?_adrp veneer target (.gpr 16#5) rb
  refine Reaches.step_pure_in_ctx hcode0 halign hdec0 hev0 ?_
  have hev1 :
      evalPureInstr? (veneer + 4#64)
        (.addSubImm .W64 .ADD (.gpr 16#5) (.gpr 16#5) (target.extractLsb' 0 12) false)
        { rb with x16 := pageOf target } =
        some ((veneer + 4#64) + 4#64, { rb with x16 := target }) := by
    have h := evalPureInstr?_addLo12 (veneer + 4#64) target (.gpr 16#5) (.gpr 16#5)
      { rb with x16 := pageOf target }
    have hpage : pageOf target + (target &&& 0xfff#64) = target := pageOf_add_lo12Of target
    have hrw :
        ({ rb with x16 := pageOf target } : MachineRegs).writeReg64 (.gpr 16#5)
          (({ rb with x16 := pageOf target } : MachineRegs).readReg64 (.gpr 16#5) + (target &&& 0xfff#64)) =
        { rb with x16 := pageOf target + (target &&& 0xfff#64) } := rfl
    rw [hrw, hpage] at h
    exact h
  have hadd8 : (veneer + 4#64) + 4#64 = veneer + 8#64 := by
    rw [BitVec.add_assoc]; rfl
  rw [← hadd8] at hcode2
  refine Reaches.step_pure_in_ctx hcode1 (align4_add4 halign) hdec1 hev1 ?_
  have hev2 :
      evalPureInstr? ((veneer + 4#64) + 4#64) (.br (.gpr 16#5)) { rb with x16 := target } =
        some (target, { rb with x16 := target }) := rfl
  have halign8 : ((veneer + 4#64) + 4#64).toNat % 4 = 0 := by
    rw [hadd8]; exact align4_add8 halign
  refine Reaches.step_pure_in_ctx hcode2 halign8 hdec2 hev2 ?_
  let rbT : MachineRegs := { rb with x16 := target }
  rw [← hx16.1 rb target]
  refine Reaches.mono_post ?_ (def_iff.mp hok rbT cap hsp hcap)
  intro pc'
  refine sepConj_mono_right _ (sepExists_mono fun rb' => ?_)
  rw [hx16.2 rb rb' target]
  have hcs_eq : CalleeSavedPreservedFor flavor rbT rb' = CalleeSavedPreservedFor flavor rb rb' :=
    propext (calleeSavedPreservedFor_with_x16_left flavor rb rb' target)
  rw [hcs_eq]
  exact Entails.rfl

/-- Closure of `AbiCallOk` under a relocated 12-byte `ADRP x16; ADD x16, x16, :lo12:; BR x16`
    linker veneer (`adrpWord w0 veneer target`, `lo12Word 0 w1 target`, `0xd61f0200#32`). -/
theorem of_x16_veneer {onExit : ProcessOutcome → Prop} {veneer target : BitVec 64}
    {ctx : SepProp} [SepPersistent ctx]
    {w0 w1 : BitVec 32} {spec : AbiSpec} {flavor : AbiFlavor}
    (hx16 : spec.FrameX16)
    (halign : veneer.toNat % 4 = 0)
    (hcode0 : ctx ⊢ codeAt veneer (leBytes32 (adrpWord w0 veneer target)))
    (hcode1 : ctx ⊢ codeAt (veneer + 4#64) (leBytes32 (lo12Word 0 w1 target)))
    (hcode2 : ctx ⊢ codeAt (veneer + 8#64) (leBytes32 brX16Word))
    (hw0_hdr : w0 &&& 0x9f000000#32 = 0x90000000#32)
    (hw0_rd : w0.extractLsb' 0 5 = 16#5)
    (hrange : AdrpInRange veneer target)
    (hw1_hdr : w1 &&& 0xffc00000#32 = 0x91000000#32)
    (hw1_rd : w1.extractLsb' 0 5 = 16#5)
    (hw1_rn : w1.extractLsb' 5 5 = 16#5)
    (hok : AbiCallOk onExit target ctx spec flavor) :
    AbiCallOk onExit veneer ctx spec flavor := by
  have hdec0 :
      Arm64.decode (adrpWord w0 veneer target) =
        some (.adr true (.gpr 16#5) (pageOf target - pageOf veneer)) := by
    rw [decode_adrpWord hw0_hdr hrange, hw0_rd]; rfl
  have hdec1 :
      Arm64.decode (lo12Word 0 w1 target) =
        some (.addSubImm .W64 .ADD (.gpr 16#5) (.gpr 16#5) (target.extractLsb' 0 12) false) := by
    rw [decode_addLo12Word hw1_hdr, hw1_rd, hw1_rn]; rfl
  exact of_x16_veneer_raw hx16 halign hcode0 hcode1 hcode2 hdec0 hdec1 decode_brX16Word hok

end AbiCallOk

end Carbon
