/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Logic.World
public import ProofLib.BV.EvalPure

/-!
# Instruction-Level Hoare Combinators & Pure-Evaluator Bridge (`ProofLib.Logic.Hoare`)

- **Layer / Role**: Untrusted proof infrastructure (`ProofLib:Proof`, zero `Iris` imports).
- **Purpose**: Connects `ProofLib.BV.EvalPure` (`evalPureInstr?_sound`) and the primitive step
  rules of `ProofLib.Logic.Core` into ergonomic `Reaches` and single-exit `ReachesAt` combinators,
  including persistent-code-context continuation rules (`step_pure_in_ctx`, `step_mem_read_in_ctx`,
  `step_mem_write_ptsTo_in_ctx`, `step_mem_write_uninit_in_ctx`, `step_mrs_tpidr_in_ctx`,
  `step_msr_tpidr_in_ctx`) and conditional-branch splitting (`branch_bool`).
-/

public section

namespace Carbon

open Arm64
open Arm64.Process

/-! ## Single-Target Sequencing & Block Judgment (`ReachesAt`) -/

/-- Sequence a single-target `Reaches` step (`fun pc' => ⌜pc' = nextPc⌝ ∗ Q`) with a continuation
    starting at `nextPc`. -/
theorem Reaches.bind_at {onExit : ProcessOutcome → Prop} {pc nextPc : BitVec 64}
    {P Q : SepProp} {post : BitVec 64 → SepProp}
    (h1 : Reaches onExit pc P (fun pc' => ⌜pc' = nextPc⌝ ∗ Q))
    (h2 : Reaches onExit nextPc Q post) :
    Reaches onExit pc P post :=
  Reaches.trans h1 fun _ => Reaches.pure_left fun heq => heq ▸ h2

/-- Case-split a `Reaches` goal on a boolean branch condition `c : Bool`. -/
theorem Reaches.branch_bool (c : Bool) {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {P : SepProp} {post : BitVec 64 → SepProp}
    (ht : c = true → Reaches onExit pc P post)
    (hf : c = false → Reaches onExit pc P post) :
    Reaches onExit pc P post := by
  cases c
  · exact hf rfl
  · exact ht rfl

/-- Single-step `Reaches` rule driven directly by `Carbon.evalPureInstr?` for any pure or
    branching register-only AArch64 instruction (`ADD`, `SUB`, `MOV`, `ADR`, `ADRP`, `CMP`, `B`,
    `B.cond`, `CBZ`, `CBNZ`, `TBZ`, `TBNZ`, `BL`, `BLR`, `BR`, `RET`, SIMD ALU, etc.). -/
theorem Reaches.step_evalPureInstr {onExit : ProcessOutcome → Prop} {pc nextPc : BitVec 64}
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (heval : evalPureInstr? pc inst rb = some (nextPc, rb')) :
    Reaches onExit pc
      (codeAt pc (leBytes32 word) ∗ regsOwn rb)
      (fun pc' => ⌜pc' = nextPc⌝ ∗ regsOwn rb') := by
  refine Reaches.step_pure_instr halign hdec (fun s hrun hpc hrb => ?_)
  have heq := evalPureInstr?_sound (prog := Program.pureMem) hpc (by simpa only [hrb] using heval)
  dsimp only
  rw [heq]
  simp [hrun, CpuState.brkStart, CpuState.brk, CpuState.physMemAvail, CpuState.fs,
    CpuState.trace, CpuState.sigActions, CpuState.sigAltStack, CpuState.sigMask,
    CpuState.sigPending]

/-- Single-exit specialization of `Reaches`: starting at `pc` under `P`, execution safely reaches
    `nextPc` establishing `Q` (or terminates cleanly satisfying `onExit`). -/
@[expose] def ReachesAt (onExit : ProcessOutcome → Prop) (pc nextPc : BitVec 64)
    (P Q : SepProp) : Prop :=
  Reaches onExit pc P (fun pc' => ⌜pc' = nextPc⌝ ∗ Q)

namespace ReachesAt

/-- Zero-step reflexivity for single-exit `ReachesAt`. -/
theorem refl (onExit : ProcessOutcome → Prop) (pc : BitVec 64) (P : SepProp) :
    ReachesAt onExit pc pc P P :=
  Reaches.refl onExit pc P

/-- Sequential composition (transitivity) of two single-exit `ReachesAt` blocks. -/
theorem trans {onExit : ProcessOutcome → Prop} {pc1 pc2 pc3 : BitVec 64}
    {P Q R : SepProp}
    (h1 : ReachesAt onExit pc1 pc2 P Q)
    (h2 : ReachesAt onExit pc2 pc3 Q R) :
    ReachesAt onExit pc1 pc3 P R :=
  Reaches.bind_at h1 h2

/-- Rule of consequence for `ReachesAt`: strengthen precondition and weaken postcondition. -/
theorem conseq {onExit : ProcessOutcome → Prop} {pc nextPc : BitVec 64}
    {P P' Q Q' : SepProp}
    (hpre : P ⊢ P') (hpost : Q' ⊢ Q)
    (h : ReachesAt onExit pc nextPc P' Q') :
    ReachesAt onExit pc nextPc P Q :=
  Reaches.conseq hpre (fun _ => sepConj_mono_right _ hpost) h

/-- Frame rule for `ReachesAt`: preserve an untouched resource `R` on the right. -/
theorem frame {onExit : ProcessOutcome → Prop} {pc nextPc : BitVec 64}
    {P Q : SepProp} (R : SepProp)
    (h : ReachesAt onExit pc nextPc P Q) :
    ReachesAt onExit pc nextPc (P ∗ R) (Q ∗ R) :=
  Reaches.mono_post
    (fun _ => Entails.of_eq (sepConj_assoc _ _ _))
    (Reaches.frame R h)

/-- Left frame rule for `ReachesAt`: preserve an untouched resource `L` on the left. -/
theorem frame_left {onExit : ProcessOutcome → Prop} {pc nextPc : BitVec 64}
    {P Q : SepProp} (L : SepProp)
    (h : ReachesAt onExit pc nextPc P Q) :
    ReachesAt onExit pc nextPc (L ∗ P) (L ∗ Q) := by
  rw [sepConj_comm L P, sepConj_comm L Q]
  exact frame L h

/-- Eliminate a leading pure precondition (`⌜φ⌝`) in a `ReachesAt` judgment. -/
theorem pure_left {onExit : ProcessOutcome → Prop} {pc nextPc : BitVec 64}
    {φ : Prop} {P Q : SepProp}
    (h : φ → ReachesAt onExit pc nextPc P Q) :
    ReachesAt onExit pc nextPc (⌜φ⌝ ∗ P) Q :=
  Reaches.pure_left h

/-- Apply a basic update / view shift (`|==>` / `bupd`) to the precondition of `ReachesAt`. -/
theorem bupd_left {onExit : ProcessOutcome → Prop} {pc nextPc : BitVec 64}
    {P Q R : SepProp}
    (hupd : P ⊢ |==> Q)
    (h : ReachesAt onExit pc nextPc Q R) :
    ReachesAt onExit pc nextPc P R :=
  Reaches.bupd_left hupd h

/-- Eliminate a basic update / view shift (`|==>` / `bupd`) from the postcondition of `ReachesAt`. -/
theorem bupd_right {onExit : ProcessOutcome → Prop} {pc nextPc : BitVec 64}
    {P Q : SepProp}
    (h : ReachesAt onExit pc nextPc P (|==> Q)) :
    ReachesAt onExit pc nextPc P Q :=
  Reaches.bupd_post
    (Reaches.mono_post (fun _ => bupd_frame_l _ _) h)

/-- Chain a single-exit `ReachesAt` prefix into an arbitrary `Reaches` continuation. -/
theorem to_reaches {onExit : ProcessOutcome → Prop} {pc nextPc : BitVec 64}
    {P Q : SepProp} {post : BitVec 64 → SepProp}
    (h1 : ReachesAt onExit pc nextPc P Q)
    (h2 : Reaches onExit nextPc Q post) :
    Reaches onExit pc P post :=
  Reaches.bind_at h1 h2

/-- Introduce exclusive step-fuel (`exclFuel k`) into a `ReachesAt` precondition for termination proofs. -/
theorem intro_exclFuel {onExit : ProcessOutcome → Prop} {pc nextPc : BitVec 64}
    {P Q : SepProp}
    (h : ∀ k : Nat, ReachesAt onExit pc nextPc (exclFuel k ∗ P) Q) :
    ReachesAt onExit pc nextPc P Q :=
  Reaches.intro_exclFuel h

/-- Single-instruction `ReachesAt` rule driven by the pure instruction evaluator `evalPureInstr?`. -/
theorem of_evalPureInstr {onExit : ProcessOutcome → Prop} {pc nextPc : BitVec 64}
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (heval : evalPureInstr? pc inst rb = some (nextPc, rb')) :
    ReachesAt onExit pc nextPc (codeAt pc (leBytes32 word) ∗ regsOwn rb) (regsOwn rb') :=
  Reaches.step_evalPureInstr halign hdec heval

end ReachesAt

/-! ## Persistent-Code-Context Continuation Combinators (`*_in_ctx`) -/

namespace Reaches

/-- Execute a pure/branching instruction from persistent code context `ctx` (`ctx ⊢ codeAt pc ...`)
    with arbitrary frame `R`, continuing from `(nextPc, rb')`. -/
theorem step_pure_in_ctx {onExit : ProcessOutcome → Prop} {pc nextPc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (heval : evalPureInstr? pc inst rb = some (nextPc, rb'))
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ R) post := by
  have hpre :
      (ctx ∗ regsOwn rb ∗ R) =
        ((codeAt pc (leBytes32 word) ∗ regsOwn rb) ∗ (ctx ∗ R)) := by
    conv => lhs; rw [extract_pers_eq hcode]
    simp only [sepConj_assoc]
    rw [sepConj_left_comm ctx (regsOwn rb)]
  rw [hpre]
  refine ReachesAt.to_reaches (ReachesAt.frame (ctx ∗ R) (step_evalPureInstr halign hdec heval)) ?_
  rw [sepConj_left_comm (regsOwn rb') ctx R]
  exact hcont

/-- Execute a memory-reading instruction (`LDR`, `LDP`, `LDRB`, `LDRH`, `LDRSW`, `LDR` literal,
    `LDR Qn`, etc.) from persistent code context `ctx` with frame `R`. -/
theorem step_mem_read_in_ctx {onExit : ProcessOutcome → Prop} {pc nextPc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {addr : BitVec 64} {dq : Dfrac} {bs : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (heval : ∀ s : State,
      s.status = .Running →
      s.pc = pc →
      MachineRegs.ofState s = rb →
      s.mem.canRead addr bs.length = true →
      s.mem.readBytes addr bs.length = bs →
      (∀ (i : Nat) (hi : i < bs.length), s.mem.read8 (addr + BitVec.ofNat 64 i) = bs[i]'hi) →
      let s' := Program.pureMem.evalInst inst s
      s'.status = .Running ∧
      s'.pc = nextPc ∧
      MachineRegs.ofState s' = rb' ∧
      s'.mem = s.mem ∧
      s'.tpidrEl0 = s.tpidrEl0 ∧
      s'.brkStart = s.brkStart ∧
      s'.brk = s.brk ∧
      s'.physMemAvail = s.physMemAvail ∧
      s'.fs = s.fs ∧
      s'.trace = s.trace ∧
      s'.sigActions = s.sigActions ∧
      s'.sigAltStack = s.sigAltStack ∧
      s'.sigMask = s.sigMask ∧
      s'.sigPending = s.sigPending ∧
      s'.exclFails = s.exclFails)
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo addr dq bs ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsTo addr dq bs ∗ R) post := by
  have hpre :
      (ctx ∗ regsOwn rb ∗ ptsTo addr dq bs ∗ R) =
        ((codeAt pc (leBytes32 word) ∗ regsOwn rb ∗ ptsTo addr dq bs) ∗ (ctx ∗ R)) := by
    conv => lhs; rw [extract_pers_eq hcode]
    simp only [sepConj_assoc]
    rw [sepConj_left_comm ctx (regsOwn rb),
        sepConj_left_comm ctx (ptsTo addr dq bs)]
  rw [hpre]
  refine ReachesAt.to_reaches (ReachesAt.frame (ctx ∗ R) (step_mem_read halign hdec heval)) ?_
  have hpost :
      ((regsOwn rb' ∗ ptsTo addr dq bs) ∗ (ctx ∗ R)) =
        (ctx ∗ regsOwn rb' ∗ ptsTo addr dq bs ∗ R) := by ac_rfl
  rw [hpost]
  exact hcont

/-- Execute a memory-reading instruction across `ptsToUninit addr len` from persistent code
    context `ctx` with frame `R` by materializing the underlying byte slice `bs` (`bs.length = len`),
    stepping via `step_mem_read_in_ctx`, and demoting `ptsTo addr .full bs` back to
    `ptsToUninit addr len`. -/
theorem step_mem_read_uninit_in_ctx {onExit : ProcessOutcome → Prop} {pc nextPc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {inst : Instr} {rb : MachineRegs}
    {addr : BitVec 64} (len : Nat) {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (hstep : ∀ bs : List (BitVec 8), bs.length = len →
      ∃ rb' : MachineRegs,
        (∀ s : State,
          s.status = .Running →
          s.pc = pc →
          MachineRegs.ofState s = rb →
          s.mem.canRead addr len = true →
          s.mem.readBytes addr len = bs →
          (∀ (i : Nat) (hi : i < bs.length),
            s.mem.read8 (addr + BitVec.ofNat 64 i) = bs[i]'hi) →
          let s' := Program.pureMem.evalInst inst s
          s'.status = .Running ∧
          s'.pc = nextPc ∧
          MachineRegs.ofState s' = rb' ∧
          s'.mem = s.mem ∧
          s'.tpidrEl0 = s.tpidrEl0 ∧
          s'.brkStart = s.brkStart ∧
          s'.brk = s.brk ∧
          s'.physMemAvail = s.physMemAvail ∧
          s'.fs = s.fs ∧
          s'.trace = s.trace ∧
          s'.sigActions = s.sigActions ∧
          s'.sigAltStack = s.sigAltStack ∧
          s'.sigMask = s.sigMask ∧
          s'.sigPending = s.sigPending ∧
          s'.exclFails = s.exclFails) ∧
        Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsToUninit addr len ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsToUninit addr len ∗ R) post := by
  have hpre_eq :
      (ctx ∗ regsOwn rb ∗ ptsToUninit addr len ∗ R) =
        (ptsToUninit addr len ∗ (ctx ∗ regsOwn rb ∗ R)) := by ac_rfl
  rw [hpre_eq]
  refine materialize_uninit addr len fun bs hbs => ?_
  obtain ⟨rb', heval, hcont⟩ := hstep bs hbs
  have hpre_bs :
      (ptsTo addr .full bs ∗ (ctx ∗ regsOwn rb ∗ R)) =
        (ctx ∗ regsOwn rb ∗ ptsTo addr .full bs ∗ R) := by ac_rfl
  rw [hpre_bs]
  refine step_mem_read_in_ctx (nextPc := nextPc) (rb' := rb') hcode halign hdec
    (fun s hst hpc hrb hcr hrd hr8 => ?_) ?_
  · rw [hbs] at hcr hrd
    exact heval s hst hpc hrb hcr hrd hr8
  · rw [← hbs] at hcont
    refine bupd_left ?_ hcont
    have h1 : (ptsTo addr .full bs ∗ R) ⊢ |==> (ptsToUninit addr bs.length ∗ R) :=
      Entails.trans (sepConj_mono_left R (ptsTo_uninit_of_full addr bs)) (bupd_frame_r _ _)
    have h2 :
        (regsOwn rb' ∗ ptsTo addr .full bs ∗ R) ⊢
          |==> (regsOwn rb' ∗ ptsToUninit addr bs.length ∗ R) :=
      Entails.trans (sepConj_mono_right _ h1) (bupd_frame_l _ _)
    exact Entails.trans (sepConj_mono_right _ h2) (bupd_frame_l _ _)

/-- Execute a memory-writing instruction (`STR`, `STP`, `STRB`, `STRH`, `STR Qn`, etc.) into
    `ptsToUninit addr newBs.length` from persistent code context `ctx` with frame `R`. -/
theorem step_mem_write_uninit_in_ctx {onExit : ProcessOutcome → Prop} {pc nextPc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {addr : BitVec 64} {newBs : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (heval : ∀ s : State,
      s.status = .Running →
      s.pc = pc →
      MachineRegs.ofState s = rb →
      s.mem.canWrite addr newBs.length = true →
      let s' := Program.pureMem.evalInst inst s
      s'.status = .Running ∧
      s'.pc = nextPc ∧
      MachineRegs.ofState s' = rb' ∧
      s'.mem = s.mem.writeBytes addr newBs ∧
      s'.tpidrEl0 = s.tpidrEl0 ∧
      s'.brkStart = s.brkStart ∧
      s'.brk = s.brk ∧
      s'.physMemAvail = s.physMemAvail ∧
      s'.fs = s.fs ∧
      s'.trace = s.trace ∧
      s'.sigActions = s.sigActions ∧
      s'.sigAltStack = s.sigAltStack ∧
      s'.sigMask = s.sigMask ∧
      s'.sigPending = s.sigPending ∧
      s'.exclFails = s.exclFails)
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo addr .full newBs ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsToUninit addr newBs.length ∗ R) post := by
  have hpre :
      (ctx ∗ regsOwn rb ∗ ptsToUninit addr newBs.length ∗ R) =
        ((codeAt pc (leBytes32 word) ∗ regsOwn rb ∗ ptsToUninit addr newBs.length) ∗ (ctx ∗ R)) := by
    conv => lhs; rw [extract_pers_eq hcode]
    simp only [sepConj_assoc]
    rw [sepConj_left_comm ctx (regsOwn rb),
        sepConj_left_comm ctx (ptsToUninit addr newBs.length)]
  rw [hpre]
  refine ReachesAt.to_reaches (ReachesAt.frame (ctx ∗ R) (step_mem_write_uninit halign hdec heval)) ?_
  have hpost :
      ((regsOwn rb' ∗ ptsTo addr .full newBs) ∗ (ctx ∗ R)) =
        (ctx ∗ regsOwn rb' ∗ ptsTo addr .full newBs ∗ R) := by ac_rfl
  rw [hpost]
  exact hcont

/-- Execute a memory-writing instruction into `ptsTo addr .full oldBs` from persistent code
    context `ctx` with frame `R`. -/
theorem step_mem_write_ptsTo_in_ctx {onExit : ProcessOutcome → Prop} {pc nextPc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {addr : BitVec 64} {oldBs newBs : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (hlen : oldBs.length = newBs.length)
    (heval : ∀ s : State,
      s.status = .Running →
      s.pc = pc →
      MachineRegs.ofState s = rb →
      s.mem.canWrite addr newBs.length = true →
      let s' := Program.pureMem.evalInst inst s
      s'.status = .Running ∧
      s'.pc = nextPc ∧
      MachineRegs.ofState s' = rb' ∧
      s'.mem = s.mem.writeBytes addr newBs ∧
      s'.tpidrEl0 = s.tpidrEl0 ∧
      s'.brkStart = s.brkStart ∧
      s'.brk = s.brk ∧
      s'.physMemAvail = s.physMemAvail ∧
      s'.fs = s.fs ∧
      s'.trace = s.trace ∧
      s'.sigActions = s.sigActions ∧
      s'.sigAltStack = s.sigAltStack ∧
      s'.sigMask = s.sigMask ∧
      s'.sigPending = s.sigPending ∧
      s'.exclFails = s.exclFails)
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo addr .full newBs ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsTo addr .full oldBs ∗ R) post := by
  have hstep : Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsToUninit addr newBs.length ∗ R) post :=
    step_mem_write_uninit_in_ctx hcode halign hdec heval hcont
  rw [← hlen] at hstep
  refine bupd_left ?_ hstep
  have h1 : (ptsTo addr .full oldBs ∗ R) ⊢ |==> (ptsToUninit addr oldBs.length ∗ R) :=
    Entails.trans (sepConj_mono_left R (ptsTo_uninit_of_full addr oldBs)) (bupd_frame_r _ _)
  have h2 :
      (regsOwn rb ∗ ptsTo addr .full oldBs ∗ R) ⊢
        |==> (regsOwn rb ∗ ptsToUninit addr oldBs.length ∗ R) :=
    Entails.trans (sepConj_mono_right _ h1) (bupd_frame_l _ _)
  exact Entails.trans (sepConj_mono_right _ h2) (bupd_frame_l _ _)

/-- Execute `MRS Xt, TPIDR_EL0` from persistent code context `ctx` with frame `R`. -/
theorem step_mrs_tpidr_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {rt : Reg} {rb : MachineRegs} {dq : Dfrac} {tp : BitVec 64}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some (.sysReg true 0x5e82#15 rt))
    (hcont : Reaches onExit (pc + 4#64) (ctx ∗ regsOwn (rb.writeReg64 rt tp) ∗ tpidrOwn dq tp ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ tpidrOwn dq tp ∗ R) post := by
  have hpre :
      (ctx ∗ regsOwn rb ∗ tpidrOwn dq tp ∗ R) =
        ((codeAt pc (leBytes32 word) ∗ regsOwn rb ∗ tpidrOwn dq tp) ∗ (ctx ∗ R)) := by
    conv => lhs; rw [extract_pers_eq hcode]
    simp only [sepConj_assoc]
    rw [sepConj_left_comm ctx (regsOwn rb),
        sepConj_left_comm ctx (tpidrOwn dq tp)]
  rw [hpre]
  refine ReachesAt.to_reaches (ReachesAt.frame (ctx ∗ R) (step_mrs_tpidr halign hdec)) ?_
  have hpost :
      ((regsOwn (rb.writeReg64 rt tp) ∗ tpidrOwn dq tp) ∗ (ctx ∗ R)) =
        (ctx ∗ regsOwn (rb.writeReg64 rt tp) ∗ tpidrOwn dq tp ∗ R) := by ac_rfl
  rw [hpost]
  exact hcont

/-- Execute `MSR TPIDR_EL0, Xt` from persistent code context `ctx` with frame `R`. -/
theorem step_msr_tpidr_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {rt : Reg} {rb : MachineRegs} {oldTp : BitVec 64}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some (.sysReg false 0x5e82#15 rt))
    (hcont : Reaches onExit (pc + 4#64) (ctx ∗ regsOwn rb ∗ tpidrOwn .full (rb.readReg64 rt) ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ tpidrOwn .full oldTp ∗ R) post := by
  have hpre :
      (ctx ∗ regsOwn rb ∗ tpidrOwn .full oldTp ∗ R) =
        ((codeAt pc (leBytes32 word) ∗ regsOwn rb ∗ tpidrOwn .full oldTp) ∗ (ctx ∗ R)) := by
    conv => lhs; rw [extract_pers_eq hcode]
    simp only [sepConj_assoc]
    rw [sepConj_left_comm ctx (regsOwn rb),
        sepConj_left_comm ctx (tpidrOwn .full oldTp)]
  rw [hpre]
  refine ReachesAt.to_reaches (ReachesAt.frame (ctx ∗ R) (step_msr_tpidr halign hdec)) ?_
  have hpost :
      ((regsOwn rb ∗ tpidrOwn .full (rb.readReg64 rt)) ∗ (ctx ∗ R)) =
        (ctx ∗ regsOwn rb ∗ tpidrOwn .full (rb.readReg64 rt) ∗ R) := by ac_rfl
  rw [hpost]
  exact hcont

end Reaches

end Carbon
