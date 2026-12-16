/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Core.ModelSyscallsPpoll
import ProofLib.Core.Model

/-!
# Raw Atomic & Exclusive Instruction Step Soundness (`ProofLib.Core.ModelAtomics`)

- **Layer / Role**: Internal model helper (`ProofLib:Model`, `private` to `ProofLib/Logic/Core.lean`).
- **Purpose**: Proves `RawStepAt4` transition contracts for:
  1. Deterministic atomic read-modify-write instructions (`CAS*`, `SWP*`, `LD<op>*`, `ST<op>*`)
     via `step_mem_rmw_ptsTo_raw`, and
  2. Load/store-exclusive `STXR*` / `STLXR*` via `step_stxr_uninit_raw` and `step_stxr_ptsTo_raw`,
     splitting on `s.exclWillFail` with persistent failure fuel `fragExclFuel k`.
-/

set_option autoImplicit false

@[expose] public section

namespace Carbon

open Arm64

private theorem cmra_swap12 {α : Type _} [Iris.CMRA α] (a b c : α) :
    a • (b • c) = b • (a • c) := by
  rw [Iris.CMRA.assoc, Iris.CMRA.comm (x := a) (y := b), ← Iris.CMRA.assoc]

private theorem cmra_pull2_of3_frame {α : Type _} [Iris.CMRA α] (a b c d : α) :
    (a • (b • c)) • d = b • (a • (c • d)) := by
  rw [cmra_swap12 a b c, ← Iris.CMRA.assoc, ← Iris.CMRA.assoc]

private theorem cmra_push1_to2_frame {α : Type _} [Iris.CMRA α] (a b c d : α) :
    b • (a • (c • d)) = a • ((b • c) • d) := by
  rw [cmra_swap12 b a (c • d), Iris.CMRA.assoc (x := b) (y := c) (z := d)]

private theorem cmra_pair13_frame {α : Type _} [Iris.CMRA α] (a b c d : α) :
    (a • (b • c)) • d = (a • c) • (b • d) := by
  rw [Iris.CMRA.comm (x := b) (y := c), Iris.CMRA.assoc (x := a) (y := c) (z := b),
      ← Iris.CMRA.assoc (x := a • c) (y := b) (z := d)]

private theorem state_writeReg32_status (s : State) (r : Reg) (v : BitVec 64) :
    (s.writeReg .W32 r v).status = s.status := by cases r <;> rfl

private theorem state_writeReg32_pc (s : State) (r : Reg) (v : BitVec 64) :
    (s.writeReg .W32 r v).pc = s.pc := by cases r <;> rfl

private theorem state_writeReg32_mem (s : State) (r : Reg) (v : BitVec 64) :
    (s.writeReg .W32 r v).mem = s.mem := by cases r <;> rfl

private theorem state_writeReg32_tpidr (s : State) (r : Reg) (v : BitVec 64) :
    (s.writeReg .W32 r v).tpidrEl0 = s.tpidrEl0 := by cases r <;> rfl

private theorem state_writeReg32_brkStart (s : State) (r : Reg) (v : BitVec 64) :
    (s.writeReg .W32 r v).brkStart = s.brkStart := by cases r <;> rfl

private theorem state_writeReg32_brk (s : State) (r : Reg) (v : BitVec 64) :
    (s.writeReg .W32 r v).brk = s.brk := by cases r <;> rfl

private theorem state_writeReg32_phys (s : State) (r : Reg) (v : BitVec 64) :
    (s.writeReg .W32 r v).physMemAvail = s.physMemAvail := by cases r <;> rfl

private theorem state_writeReg32_fs (s : State) (r : Reg) (v : BitVec 64) :
    (s.writeReg .W32 r v).fs = s.fs := by cases r <;> rfl

private theorem state_writeReg32_trace (s : State) (r : Reg) (v : BitVec 64) :
    (s.writeReg .W32 r v).trace = s.trace := by cases r <;> rfl

private theorem state_writeReg32_sa (s : State) (r : Reg) (v : BitVec 64) :
    (s.writeReg .W32 r v).sigActions = s.sigActions := by cases r <;> rfl

private theorem state_writeReg32_sas (s : State) (r : Reg) (v : BitVec 64) :
    (s.writeReg .W32 r v).sigAltStack = s.sigAltStack := by cases r <;> rfl

private theorem state_writeReg32_sm (s : State) (r : Reg) (v : BitVec 64) :
    (s.writeReg .W32 r v).sigMask = s.sigMask := by cases r <;> rfl

private theorem state_writeReg32_sp (s : State) (r : Reg) (v : BitVec 64) :
    (s.writeReg .W32 r v).sigPending = s.sigPending := by cases r <;> rfl

private theorem state_writeReg32_excl (s : State) (r : Reg) (v : BitVec 64) :
    (s.writeReg .W32 r v).exclFails = s.exclFails := by cases r <;> rfl

private theorem machineRelProp_update_regs_excl_le {s s' : State} {rb rb' : MachineRegs}
    {bf : MachineFrag}
    (hrb' : MachineRegs.ofState s' = rb')
    (hmem : s'.mem = s.mem)
    (htpidr : s'.tpidrEl0 = s.tpidrEl0)
    (hbrk : s'.brkStart = s.brkStart ∧ s'.brk = s.brk)
    (hphys : s'.physMemAvail = s.physMemAvail)
    (hfs : s'.fs = s.fs)
    (htrace : s'.trace = s.trace)
    (hsa : s'.sigActions = s.sigActions)
    (hsas : s'.sigAltStack = s.sigAltStack)
    (hexcl : s'.exclFails.length ≤ s.exclFails.length)
    (hrel : MachineRelProp s (fragRegs rb • bf))
    (horacle : s'.oracle = s.oracle)
    (horacleIdx : s.oracleIdx ≤ s'.oracleIdx)
    (hsm : s'.sigMask = s.sigMask)
    (hsp : s'.sigPending = s.sigPending) :
    MachineRelProp s' (fragRegs rb' • bf) := by
  rcases hrel with ⟨hr_regs, hr_tpidr, hr_data, hr_code, hr_anon, hr_brk, hr_phys,
                    hr_fds, hr_fdc, hr_stdin, hr_stdout, hr_stderr, hr_fs,
                    hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi, hr_sm, hr_sp⟩
  obtain ⟨hbf_regs, _⟩ := exclOptRel_op_some_frame_none hr_regs
  refine ⟨?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
  · show ExclOptRel (fun r => MachineRegs.ofState s' = r) (some (Iris.Excl.excl ⟨rb'⟩) • bf.regs)
    rw [hbf_regs]
    exact hrb'
  · rw [htpidr]; exact hr_tpidr
  · rw [hmem]; exact hr_data
  · rw [hmem]; exact hr_code
  · rw [hmem]; exact hr_anon
  · rcases hbrk with ⟨hbs, hb⟩; rw [hbs, hb]; exact hr_brk
  · rw [hphys]; exact hr_phys
  · rw [hfs]; exact hr_fds
  · rw [hfs]; exact hr_fdc
  · rw [hfs]; exact hr_stdin
  · rw [htrace]; exact hr_stdout
  · rw [htrace]; exact hr_stderr
  · rw [hfs]; exact hr_fs
  · rw [hmem]; exact hr_vas
  · rw [hsa]; exact hr_sa
  · rw [hsas]; exact hr_sas
  · intro k0 hk0
    exact Nat.le_trans hexcl (hr_excl k0 hk0)
  · rw [horacle]; exact hr_or
  · exact exclOptRel_mono (fun _ h => Nat.le_trans h horacleIdx) hr_oi
  · rw [hsm]; exact hr_sm
  · rw [hsp]; exact hr_sp

private theorem machineRelProp_update_regs_excl_dec {s s' : State} {rb rb' : MachineRegs}
    {k : Nat} {bf : MachineFrag}
    (hrb' : MachineRegs.ofState s' = rb')
    (hmem : s'.mem = s.mem)
    (htpidr : s'.tpidrEl0 = s.tpidrEl0)
    (hbrk : s'.brkStart = s.brkStart ∧ s'.brk = s.brk)
    (hphys : s'.physMemAvail = s.physMemAvail)
    (hfs : s'.fs = s.fs)
    (htrace : s'.trace = s.trace)
    (hsa : s'.sigActions = s.sigActions)
    (hsas : s'.sigAltStack = s.sigAltStack)
    (hpos : 0 < s.exclFails.length)
    (hexcl : s'.exclFails.length = s.exclFails.length - 1)
    (hrel : MachineRelProp s ((fragRegs rb • fragExclFuel k) • bf))
    (horacle : s'.oracle = s.oracle)
    (horacleIdx : s.oracleIdx ≤ s'.oracleIdx)
    (hsm : s'.sigMask = s.sigMask)
    (hsp : s'.sigPending = s.sigPending) :
    MachineRelProp s' ((fragRegs rb' • fragExclFuel (k - 1)) • bf) := by
  rcases hrel with ⟨hr_regs, hr_tpidr, hr_data, hr_code, hr_anon, hr_brk, hr_phys,
                    hr_fds, hr_fdc, hr_stdin, hr_stdout, hr_stderr, hr_fs,
                    hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi, hr_sm, hr_sp⟩
  have hregs_lhs :
      ((fragRegs rb • fragExclFuel k) • bf).regs = some (Iris.Excl.excl ⟨rb⟩) • bf.regs := rfl
  rw [hregs_lhs] at hr_regs
  obtain ⟨hbf_regs, _⟩ := exclOptRel_op_some_frame_none hr_regs
  refine ⟨?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
  · show ExclOptRel (fun r => MachineRegs.ofState s' = r) (some (Iris.Excl.excl ⟨rb'⟩) • bf.regs)
    rw [hbf_regs]
    exact hrb'
  · rw [htpidr]; exact hr_tpidr
  · rw [hmem]; exact hr_data
  · rw [hmem]; exact hr_code
  · rw [hmem]; exact hr_anon
  · rcases hbrk with ⟨hbs, hb⟩; rw [hbs, hb]; exact hr_brk
  · rw [hphys]; exact hr_phys
  · rw [hfs]; exact hr_fds
  · rw [hfs]; exact hr_fdc
  · rw [hfs]; exact hr_stdin
  · rw [htrace]; exact hr_stdout
  · rw [htrace]; exact hr_stderr
  · rw [hfs]; exact hr_fs
  · rw [hmem]; exact hr_vas
  · rw [hsa]; exact hr_sa
  · rw [hsas]; exact hr_sas
  · intro k0 hk0
    change ExclBound.opOpt (some (k - 1)) bf.exclBound.bound = some k0 at hk0
    cases hbfx : bf.exclBound.bound with
    | none =>
      rw [hbfx] at hk0
      injection hk0 with hk0_eq; subst hk0_eq
      have hle_k : s.exclFails.length ≤ k := by
        apply hr_excl k
        show ExclBound.opOpt (some k) bf.exclBound.bound = some k
        rw [hbfx]; rfl
      omega
    | some k2 =>
      rw [hbfx] at hk0
      injection hk0 with hk0_eq; subst hk0_eq
      have hle_min : s.exclFails.length ≤ Nat.min k k2 := by
        apply hr_excl (Nat.min k k2)
        show ExclBound.opOpt (some k) bf.exclBound.bound = some (Nat.min k k2)
        rw [hbfx]; rfl
      have hle_k : s.exclFails.length ≤ k := Nat.le_trans hle_min (Nat.min_le_left k k2)
      have hle_k2 : s.exclFails.length ≤ k2 := Nat.le_trans hle_min (Nat.min_le_right k k2)
      exact Nat.le_min.mpr ⟨by omega, by omega⟩
  · rw [horacle]; exact hr_or
  · exact exclOptRel_mono (fun _ h => Nat.le_trans h horacleIdx) hr_oi
  · rw [hsm]; exact hr_sm
  · rw [hsp]; exact hr_sp

/-- Generic raw step contract for any deterministic atomic read-modify-write instruction (`CAS*`,
    `SWP*`, `LD<op>*`, `ST<op>*`) at `pc -> pc + 4#64` over `fragPtsTo ea (.own 1) oldBs`. -/
theorem step_mem_rmw_ptsTo_raw {pc ea : BitVec 64}
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {oldBs newBs : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (hlen : oldBs.length = newBs.length)
    (heval : ∀ s : State, s.status = .Running → s.pc = pc → MachineRegs.ofState s = rb →
      s.mem.canRead ea oldBs.length = true →
      s.mem.canWrite ea oldBs.length = true →
      (∀ (i : Nat) (hi : i < oldBs.length), s.mem.read8 (ea + BitVec.ofNat 64 i) = oldBs[i]'hi) →
      let s' := Program.pureMem.evalInst inst s
      s'.status = .Running ∧
      s'.pc = pc + 4#64 ∧
      MachineRegs.ofState s' = rb' ∧
      ((s'.mem = s.mem ∧ newBs = oldBs) ∨ s'.mem = s.mem.writeBytes ea newBs) ∧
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
      s'.exclFails = s.exclFails) :
    RawStepAt4 word pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragPtsTo ea (.own 1) oldBs))
      iprop(ownFrag (fragRegs rb') ∗ ownFrag (fragPtsTo ea (.own 1) newBs)) := by
  refine rawStepAt4_of_frag halign hdec
    (b := fragRegs rb • fragPtsTo ea (.own 1) oldBs)
    (by rw [ownFrag_op])
    (fun s hrun hpc hrel_b => ?_)
  have hrb : MachineRegs.ofState s = rb := regs_of_fragRegs hrel_b
  have hrel_pts : MachineRelProp s (fragPtsTo ea (.own 1) oldBs • fragRegs rb) := by
    rw [Iris.CMRA.comm]; exact hrel_b
  obtain ⟨hlen64, hcr, _, hr8⟩ := canRead_and_readBytes_of_fragPtsTo hrel_pts
  obtain ⟨_, hcw, _⟩ := ptsTo_full_cells_of_rel hlen64 hrel_pts
  obtain ⟨hst', hpc', hrb', hmem_or, htpidr', hbrks', hbrk', hphys', hfs', htrace', hsa', hsas', hsm', hsp', hexcl'⟩ :=
    heval s hrun hpc hrb hcr hcw hr8
  refine ⟨hst', hpc', fragRegs rb' • fragPtsTo ea (.own 1) newBs, ?_, by rw [ownFrag_op]⟩
  intro bf hrel
  rcases hmem_or with ⟨hmem_eq, hnew_eq⟩ | hmem_wr
  · subst hnew_eq
    rw [← Iris.CMRA.assoc] at hrel ⊢
    exact machineRelProp_update_regs hrb' hmem_eq htpidr' ⟨hbrks', hbrk'⟩ hphys' hfs' htrace' hsa' hsas' hexcl' hrel
      (evalInst_pureMem_oracle inst s).1 (evalInst_pureMem_oracle inst s).2 hsm' hsp'
  · have hrel_comm : MachineRelProp s (fragPtsTo ea (.own 1) oldBs • (fragRegs rb • bf)) := by
      rw [cmra_swap12 (fragPtsTo ea (.own 1) oldBs) (fragRegs rb) bf, Iris.CMRA.assoc]
      exact hrel
    obtain ⟨_, _, hrel_u⟩ := ptsTo_full_cells_of_rel hlen64 hrel_comm
    rw [hlen] at hrel_u
    have hstep1 := machineRelProp_setMem_writeBytes_uninit hrel_u
    have hstep1' : MachineRelProp (s.setMem (s.mem.writeBytes ea newBs))
        (fragRegs rb • (fragPtsTo ea (.own 1) newBs • bf)) := by
      rw [cmra_swap12 (fragRegs rb)]; exact hstep1
    have hstep2 := machineRelProp_update_regs (s := s.setMem (s.mem.writeBytes ea newBs))
      (s' := Program.pureMem.evalInst inst s) (rb := rb) (rb' := rb')
      hrb' hmem_wr htpidr' ⟨hbrks', hbrk'⟩ hphys' hfs' htrace' hsa' hsas' hexcl' hstep1'
      (evalInst_pureMem_oracle inst s).1 (evalInst_pureMem_oracle inst s).2 hsm' hsp'
    rw [← Iris.CMRA.assoc]
    exact hstep2

/-- Raw `STXR*` / `STLXR*` step on uninitialized writable memory `fragPtsToUninit ea sz.bytes`
    with persistent failure fuel `fragExclFuel k`:
    either succeeds (`Ws = 0`, writing `newBs` and preserving `fragExclFuel k`) or fails
    (`Ws = 1`, `0 < k`, leaving memory unchanged and decrementing fuel to `fragExclFuel (k - 1)`). -/
theorem step_stxr_uninit_raw {pc ea : BitVec 64} {word : BitVec 32}
    {sz : MemWidth} {rel : Bool} {rs rn rt : Reg}
    {rb : MachineRegs} {newBs : List (BitVec 8)} {k : Nat}
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some (.stxr sz rel rs rn rt))
    (hea : rb.readReg64 rn = ea)
    (hsp : (match rn with | .sp => rb.spAligned | _ => true) = true)
    (hal : sz.isAligned ea = true)
    (hlen_new : newBs.length = sz.bytes)
    (hwrite : ∀ m : Memory, m.writeSized sz ea (rb.readReg64 rt) = m.writeBytes ea newBs) :
    RawStepAt4 word pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragPtsToUninit ea sz.bytes) ∗ ownFrag (fragExclFuel k))
      iprop((ownFrag (fragRegs (rb.writeReg .W32 rs 0#64)) ∗
             ownFrag (fragPtsTo ea (.own 1) newBs) ∗
             ownFrag (fragExclFuel k)) ∨
            (⌜0 < k⌝ ∗
             ownFrag (fragRegs (rb.writeReg .W32 rs 1#64)) ∗
             ownFrag (fragPtsToUninit ea sz.bytes) ∗
             ownFrag (fragExclFuel (k - 1)))) := by
  refine rawStepAt4_of_frag halign hdec
    (b := fragRegs rb • (fragPtsToUninit ea sz.bytes • fragExclFuel k))
    (by rw [ownFrag_op, ownFrag_op])
    (fun s hrun hpc hrel_b => ?_)
  have hrb : MachineRegs.ofState s = rb := regs_of_fragRegs hrel_b
  have hrn : s.readReg64 rn = ea := by rw [← MachineRegs.readReg64_ofState, hrb, hea]
  have hrt : s.readReg64 rt = rb.readReg64 rt := by rw [← MachineRegs.readReg64_ofState, hrb]
  have hsp_s : checkRegSPAligned s rn = true := by
    cases rn <;> simp only [checkRegSPAligned] at hsp ⊢
    all_goals try rfl
    change (MachineRegs.ofState s).spAligned = true
    rw [hrb]; exact hsp
  have hrel_u0 : MachineRelProp s (fragPtsToUninit ea sz.bytes • (fragRegs rb • fragExclFuel k)) := by
    rw [← cmra_swap12]; exact hrel_b
  obtain ⟨_, hcw⟩ := canWrite_of_fragPtsToUninit hrel_u0
  cases hfail : s.exclWillFail
  · -- Success (`s.exclWillFail = false`, `Ws := 0`)
    have heval_eq :
        Program.pureMem.evalInst (.stxr sz rel rs rn rt) s =
          (((s.stepExclOracle).setMem (s.mem.writeBytes ea newBs)).writeReg .W32 rs 0#64).advancePC := by
      dsimp only [CpuProgram.evalInst, execInstWithSvc]
      simp only [hsp_s, hrn, hal, hcw, hrt, hfail, Bool.not_true, Bool.false_eq_true, ↓reduceIte, hwrite]
    let s' := Program.pureMem.evalInst (.stxr sz rel rs rn rt) s
    have hrun' : s'.status = .Running := by
      dsimp only [s']; rw [heval_eq]
      show (((s.stepExclOracle).setMem (s.mem.writeBytes ea newBs)).writeReg .W32 rs 0#64).status = .Running
      rw [state_writeReg32_status]; exact hrun
    have hpc' : s'.pc = pc + 4#64 := by
      dsimp only [s']; rw [heval_eq]
      show (((s.stepExclOracle).setMem (s.mem.writeBytes ea newBs)).writeReg .W32 rs 0#64).pc + 4#64 = pc + 4#64
      rw [state_writeReg32_pc]; exact congrArg (· + 4#64) hpc
    have hrb' : MachineRegs.ofState s' = rb.writeReg .W32 rs 0#64 := by
      dsimp only [s']
      rw [heval_eq, MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg,
          MachineRegs.ofState_setMem, MachineRegs.ofState_stepExclOracle, hrb]
    refine ⟨hrun', hpc',
      fragRegs (rb.writeReg .W32 rs 0#64) • (fragPtsTo ea (.own 1) newBs • fragExclFuel k),
      ?_, ?_⟩
    · intro bf hrel
      have hrel_comm : MachineRelProp s
          (fragPtsToUninit ea newBs.length • (fragRegs rb • (fragExclFuel k • bf))) := by
        rw [hlen_new, ← cmra_pull2_of3_frame]; exact hrel
      have hstep1 := machineRelProp_setMem_writeBytes_uninit hrel_comm
      have hstep1' : MachineRelProp (s.setMem (s.mem.writeBytes ea newBs))
          (fragRegs rb • ((fragPtsTo ea (.own 1) newBs • fragExclFuel k) • bf)) := by
        rw [← cmra_push1_to2_frame]; exact hstep1
      have hmem' : s'.mem = (s.setMem (s.mem.writeBytes ea newBs)).mem := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_mem _ rs 0#64
      have htpidr' : s'.tpidrEl0 = s.tpidrEl0 := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_tpidr _ rs 0#64
      have hbrks' : s'.brkStart = s.brkStart := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_brkStart _ rs 0#64
      have hbrk' : s'.brk = s.brk := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_brk _ rs 0#64
      have hphys' : s'.physMemAvail = s.physMemAvail := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_phys _ rs 0#64
      have hfs' : s'.fs = s.fs := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_fs _ rs 0#64
      have htrace' : s'.trace = s.trace := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_trace _ rs 0#64
      have hsa' : s'.sigActions = s.sigActions := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_sa _ rs 0#64
      have hsas' : s'.sigAltStack = s.sigAltStack := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_sas _ rs 0#64
      have hexcl' : s'.exclFails.length ≤ s.exclFails.length := by
        have heq_f : s'.exclFails = s.exclFails.tail := by
          dsimp only [s']; rw [heval_eq]; exact state_writeReg32_excl _ rs 0#64
        rw [heq_f, List.length_tail]; omega
      have hstep2 := machineRelProp_update_regs_excl_le
        (s := s.setMem (s.mem.writeBytes ea newBs)) (s' := s')
        hrb' hmem' htpidr' ⟨hbrks', hbrk'⟩ hphys' hfs' htrace' hsa' hsas' hexcl' hstep1'
        (evalInst_pureMem_oracle (.stxr sz rel rs rn rt) s).1
        (evalInst_pureMem_oracle (.stxr sz rel rs rn rt) s).2
        (by dsimp only [s']; rw [heval_eq]; exact state_writeReg32_sm _ rs 0#64)
        (by dsimp only [s']; rw [heval_eq]; exact state_writeReg32_sp _ rs 0#64)
      rw [← Iris.CMRA.assoc]
      exact hstep2
    · rw [ownFrag_op, ownFrag_op]
      exact Iris.BI.or_intro_l
  · -- Spurious failure (`s.exclWillFail = true`, `Ws := 1`)
    have hlen_pos : 0 < s.exclFails.length := by
      cases hf : s.exclFails with
      | nil => simp [CpuState.exclWillFail, hf] at hfail
      | cons _ _ => simp
    have hk_pos : 0 < k := by
      have hrel_ex : MachineRelProp s (fragExclFuel k) :=
        machineRelProp_mono hrel_b ⟨fragRegs rb • fragPtsToUninit ea sz.bytes, by
          rw [Iris.CMRA.comm (x := fragExclFuel k), ← Iris.CMRA.assoc]⟩
      have hle : s.exclFails.length ≤ k := hrel_ex.2.2.2.2.2.2.2.2.2.2.2.2.2.2.2.2.1 k rfl
      omega
    have heval_eq :
        Program.pureMem.evalInst (.stxr sz rel rs rn rt) s =
          ((s.stepExclOracle).writeReg .W32 rs 1#64).advancePC := by
      dsimp only [CpuProgram.evalInst, execInstWithSvc]
      simp only [hsp_s, hrn, hal, hcw, hfail, Bool.not_true, Bool.false_eq_true, ↓reduceIte]
    let s' := Program.pureMem.evalInst (.stxr sz rel rs rn rt) s
    have hrun' : s'.status = .Running := by
      dsimp only [s']; rw [heval_eq]
      show ((s.stepExclOracle).writeReg .W32 rs 1#64).status = .Running
      rw [state_writeReg32_status]; exact hrun
    have hpc' : s'.pc = pc + 4#64 := by
      dsimp only [s']; rw [heval_eq]
      show ((s.stepExclOracle).writeReg .W32 rs 1#64).pc + 4#64 = pc + 4#64
      rw [state_writeReg32_pc]; exact congrArg (· + 4#64) hpc
    have hrb' : MachineRegs.ofState s' = rb.writeReg .W32 rs 1#64 := by
      dsimp only [s']
      rw [heval_eq, MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg,
          MachineRegs.ofState_stepExclOracle, hrb]
    refine ⟨hrun', hpc',
      fragRegs (rb.writeReg .W32 rs 1#64) • (fragPtsToUninit ea sz.bytes • fragExclFuel (k - 1)),
      ?_, ?_⟩
    · intro bf hrel
      have hrel_re : MachineRelProp s
          ((fragRegs rb • fragExclFuel k) • (fragPtsToUninit ea sz.bytes • bf)) := by
        rw [← cmra_pair13_frame]; exact hrel
      have hmem' : s'.mem = s.mem := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_mem _ rs 1#64
      have htpidr' : s'.tpidrEl0 = s.tpidrEl0 := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_tpidr _ rs 1#64
      have hbrks' : s'.brkStart = s.brkStart := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_brkStart _ rs 1#64
      have hbrk' : s'.brk = s.brk := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_brk _ rs 1#64
      have hphys' : s'.physMemAvail = s.physMemAvail := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_phys _ rs 1#64
      have hfs' : s'.fs = s.fs := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_fs _ rs 1#64
      have htrace' : s'.trace = s.trace := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_trace _ rs 1#64
      have hsa' : s'.sigActions = s.sigActions := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_sa _ rs 1#64
      have hsas' : s'.sigAltStack = s.sigAltStack := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_sas _ rs 1#64
      have hexcl' : s'.exclFails.length = s.exclFails.length - 1 := by
        have heq_f : s'.exclFails = s.exclFails.tail := by
          dsimp only [s']; rw [heval_eq]; exact state_writeReg32_excl _ rs 1#64
        rw [heq_f, List.length_tail]
      have hstep := machineRelProp_update_regs_excl_dec
        hrb' hmem' htpidr' ⟨hbrks', hbrk'⟩ hphys' hfs' htrace' hsa' hsas' hlen_pos hexcl' hrel_re
        (evalInst_pureMem_oracle (.stxr sz rel rs rn rt) s).1
        (evalInst_pureMem_oracle (.stxr sz rel rs rn rt) s).2
        (by dsimp only [s']; rw [heval_eq]; exact state_writeReg32_sm _ rs 1#64)
        (by dsimp only [s']; rw [heval_eq]; exact state_writeReg32_sp _ rs 1#64)
      rw [cmra_pair13_frame]
      exact hstep
    · rw [ownFrag_op, ownFrag_op]
      exact (pure_sep_intro_l hk_pos .rfl).trans Iris.BI.or_intro_r

/-- Raw `STXR*` / `STLXR*` step on initialized writable memory `fragPtsTo ea (.own 1) oldBs`
    (`oldBs.length = sz.bytes`) with persistent failure fuel `fragExclFuel k`:
    on failure (`Ws = 1`), `oldBs` is preserved intact! -/
theorem step_stxr_ptsTo_raw {pc ea : BitVec 64} {word : BitVec 32}
    {sz : MemWidth} {rel : Bool} {rs rn rt : Reg}
    {rb : MachineRegs} {oldBs newBs : List (BitVec 8)} {k : Nat}
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some (.stxr sz rel rs rn rt))
    (hea : rb.readReg64 rn = ea)
    (hsp : (match rn with | .sp => rb.spAligned | _ => true) = true)
    (hal : sz.isAligned ea = true)
    (hlen_old : oldBs.length = sz.bytes)
    (hlen_new : newBs.length = sz.bytes)
    (hwrite : ∀ m : Memory, m.writeSized sz ea (rb.readReg64 rt) = m.writeBytes ea newBs) :
    RawStepAt4 word pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragPtsTo ea (.own 1) oldBs) ∗ ownFrag (fragExclFuel k))
      iprop((ownFrag (fragRegs (rb.writeReg .W32 rs 0#64)) ∗
             ownFrag (fragPtsTo ea (.own 1) newBs) ∗
             ownFrag (fragExclFuel k)) ∨
            (⌜0 < k⌝ ∗
             ownFrag (fragRegs (rb.writeReg .W32 rs 1#64)) ∗
             ownFrag (fragPtsTo ea (.own 1) oldBs) ∗
             ownFrag (fragExclFuel (k - 1)))) := by
  refine rawStepAt4_of_frag halign hdec
    (b := fragRegs rb • (fragPtsTo ea (.own 1) oldBs • fragExclFuel k))
    (by rw [ownFrag_op, ownFrag_op])
    (fun s hrun hpc hrel_b => ?_)
  have hrb : MachineRegs.ofState s = rb := regs_of_fragRegs hrel_b
  have hrn : s.readReg64 rn = ea := by rw [← MachineRegs.readReg64_ofState, hrb, hea]
  have hrt : s.readReg64 rt = rb.readReg64 rt := by rw [← MachineRegs.readReg64_ofState, hrb]
  have hsp_s : checkRegSPAligned s rn = true := by
    cases rn <;> simp only [checkRegSPAligned] at hsp ⊢
    all_goals try rfl
    change (MachineRegs.ofState s).spAligned = true
    rw [hrb]; exact hsp
  have hlen64 : oldBs.length ≤ 2 ^ 64 := by
    rw [hlen_old]; cases sz <;> simp [MemWidth.bytes]
  have hrel_p0 : MachineRelProp s (fragPtsTo ea (.own 1) oldBs • (fragRegs rb • fragExclFuel k)) := by
    rw [← cmra_swap12]; exact hrel_b
  obtain ⟨_, hcw0, _⟩ := ptsTo_full_cells_of_rel hlen64 hrel_p0
  have hcw : s.mem.canWrite ea sz.bytes = true := by rwa [← hlen_old]
  cases hfail : s.exclWillFail
  · -- Success (`s.exclWillFail = false`, `Ws := 0`)
    have heval_eq :
        Program.pureMem.evalInst (.stxr sz rel rs rn rt) s =
          (((s.stepExclOracle).setMem (s.mem.writeBytes ea newBs)).writeReg .W32 rs 0#64).advancePC := by
      dsimp only [CpuProgram.evalInst, execInstWithSvc]
      simp only [hsp_s, hrn, hal, hcw, hrt, hfail, Bool.not_true, Bool.false_eq_true, ↓reduceIte, hwrite]
    let s' := Program.pureMem.evalInst (.stxr sz rel rs rn rt) s
    have hrun' : s'.status = .Running := by
      dsimp only [s']; rw [heval_eq]
      show (((s.stepExclOracle).setMem (s.mem.writeBytes ea newBs)).writeReg .W32 rs 0#64).status = .Running
      rw [state_writeReg32_status]; exact hrun
    have hpc' : s'.pc = pc + 4#64 := by
      dsimp only [s']; rw [heval_eq]
      show (((s.stepExclOracle).setMem (s.mem.writeBytes ea newBs)).writeReg .W32 rs 0#64).pc + 4#64 = pc + 4#64
      rw [state_writeReg32_pc]; exact congrArg (· + 4#64) hpc
    have hrb' : MachineRegs.ofState s' = rb.writeReg .W32 rs 0#64 := by
      dsimp only [s']
      rw [heval_eq, MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg,
          MachineRegs.ofState_setMem, MachineRegs.ofState_stepExclOracle, hrb]
    refine ⟨hrun', hpc',
      fragRegs (rb.writeReg .W32 rs 0#64) • (fragPtsTo ea (.own 1) newBs • fragExclFuel k),
      ?_, ?_⟩
    · intro bf hrel
      have hrel_comm : MachineRelProp s
          (fragPtsTo ea (.own 1) oldBs • (fragRegs rb • (fragExclFuel k • bf))) := by
        rw [← cmra_pull2_of3_frame]; exact hrel
      obtain ⟨_, _, hrel_u⟩ := ptsTo_full_cells_of_rel hlen64 hrel_comm
      rw [hlen_old, ← hlen_new] at hrel_u
      have hstep1 := machineRelProp_setMem_writeBytes_uninit hrel_u
      have hstep1' : MachineRelProp (s.setMem (s.mem.writeBytes ea newBs))
          (fragRegs rb • ((fragPtsTo ea (.own 1) newBs • fragExclFuel k) • bf)) := by
        rw [← cmra_push1_to2_frame]; exact hstep1
      have hmem' : s'.mem = (s.setMem (s.mem.writeBytes ea newBs)).mem := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_mem _ rs 0#64
      have htpidr' : s'.tpidrEl0 = s.tpidrEl0 := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_tpidr _ rs 0#64
      have hbrks' : s'.brkStart = s.brkStart := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_brkStart _ rs 0#64
      have hbrk' : s'.brk = s.brk := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_brk _ rs 0#64
      have hphys' : s'.physMemAvail = s.physMemAvail := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_phys _ rs 0#64
      have hfs' : s'.fs = s.fs := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_fs _ rs 0#64
      have htrace' : s'.trace = s.trace := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_trace _ rs 0#64
      have hsa' : s'.sigActions = s.sigActions := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_sa _ rs 0#64
      have hsas' : s'.sigAltStack = s.sigAltStack := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_sas _ rs 0#64
      have hexcl' : s'.exclFails.length ≤ s.exclFails.length := by
        have heq_f : s'.exclFails = s.exclFails.tail := by
          dsimp only [s']; rw [heval_eq]; exact state_writeReg32_excl _ rs 0#64
        rw [heq_f, List.length_tail]; omega
      have hstep2 := machineRelProp_update_regs_excl_le
        (s := s.setMem (s.mem.writeBytes ea newBs)) (s' := s')
        hrb' hmem' htpidr' ⟨hbrks', hbrk'⟩ hphys' hfs' htrace' hsa' hsas' hexcl' hstep1'
        (evalInst_pureMem_oracle (.stxr sz rel rs rn rt) s).1
        (evalInst_pureMem_oracle (.stxr sz rel rs rn rt) s).2
        (by dsimp only [s']; rw [heval_eq]; exact state_writeReg32_sm _ rs 0#64)
        (by dsimp only [s']; rw [heval_eq]; exact state_writeReg32_sp _ rs 0#64)
      rw [← Iris.CMRA.assoc]
      exact hstep2
    · rw [ownFrag_op, ownFrag_op]
      exact Iris.BI.or_intro_l
  · -- Spurious failure (`s.exclWillFail = true`, `Ws := 1`)
    have hlen_pos : 0 < s.exclFails.length := by
      cases hf : s.exclFails with
      | nil => simp [CpuState.exclWillFail, hf] at hfail
      | cons _ _ => simp
    have hk_pos : 0 < k := by
      have hrel_ex : MachineRelProp s (fragExclFuel k) :=
        machineRelProp_mono hrel_b ⟨fragRegs rb • fragPtsTo ea (.own 1) oldBs, by
          rw [Iris.CMRA.comm (x := fragExclFuel k), ← Iris.CMRA.assoc]⟩
      have hle : s.exclFails.length ≤ k := hrel_ex.2.2.2.2.2.2.2.2.2.2.2.2.2.2.2.2.1 k rfl
      omega
    have heval_eq :
        Program.pureMem.evalInst (.stxr sz rel rs rn rt) s =
          ((s.stepExclOracle).writeReg .W32 rs 1#64).advancePC := by
      dsimp only [CpuProgram.evalInst, execInstWithSvc]
      simp only [hsp_s, hrn, hal, hcw, hfail, Bool.not_true, Bool.false_eq_true, ↓reduceIte]
    let s' := Program.pureMem.evalInst (.stxr sz rel rs rn rt) s
    have hrun' : s'.status = .Running := by
      dsimp only [s']; rw [heval_eq]
      show ((s.stepExclOracle).writeReg .W32 rs 1#64).status = .Running
      rw [state_writeReg32_status]; exact hrun
    have hpc' : s'.pc = pc + 4#64 := by
      dsimp only [s']; rw [heval_eq]
      show ((s.stepExclOracle).writeReg .W32 rs 1#64).pc + 4#64 = pc + 4#64
      rw [state_writeReg32_pc]; exact congrArg (· + 4#64) hpc
    have hrb' : MachineRegs.ofState s' = rb.writeReg .W32 rs 1#64 := by
      dsimp only [s']
      rw [heval_eq, MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg,
          MachineRegs.ofState_stepExclOracle, hrb]
    refine ⟨hrun', hpc',
      fragRegs (rb.writeReg .W32 rs 1#64) • (fragPtsTo ea (.own 1) oldBs • fragExclFuel (k - 1)),
      ?_, ?_⟩
    · intro bf hrel
      have hrel_re : MachineRelProp s
          ((fragRegs rb • fragExclFuel k) • (fragPtsTo ea (.own 1) oldBs • bf)) := by
        rw [← cmra_pair13_frame]; exact hrel
      have hmem' : s'.mem = s.mem := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_mem _ rs 1#64
      have htpidr' : s'.tpidrEl0 = s.tpidrEl0 := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_tpidr _ rs 1#64
      have hbrks' : s'.brkStart = s.brkStart := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_brkStart _ rs 1#64
      have hbrk' : s'.brk = s.brk := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_brk _ rs 1#64
      have hphys' : s'.physMemAvail = s.physMemAvail := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_phys _ rs 1#64
      have hfs' : s'.fs = s.fs := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_fs _ rs 1#64
      have htrace' : s'.trace = s.trace := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_trace _ rs 1#64
      have hsa' : s'.sigActions = s.sigActions := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_sa _ rs 1#64
      have hsas' : s'.sigAltStack = s.sigAltStack := by
        dsimp only [s']; rw [heval_eq]; exact state_writeReg32_sas _ rs 1#64
      have hexcl' : s'.exclFails.length = s.exclFails.length - 1 := by
        have heq_f : s'.exclFails = s.exclFails.tail := by
          dsimp only [s']; rw [heval_eq]; exact state_writeReg32_excl _ rs 1#64
        rw [heq_f, List.length_tail]
      have hstep := machineRelProp_update_regs_excl_dec
        hrb' hmem' htpidr' ⟨hbrks', hbrk'⟩ hphys' hfs' htrace' hsa' hsas' hlen_pos hexcl' hrel_re
        (evalInst_pureMem_oracle (.stxr sz rel rs rn rt) s).1
        (evalInst_pureMem_oracle (.stxr sz rel rs rn rt) s).2
        (by dsimp only [s']; rw [heval_eq]; exact state_writeReg32_sm _ rs 1#64)
        (by dsimp only [s']; rw [heval_eq]; exact state_writeReg32_sp _ rs 1#64)
      rw [cmra_pair13_frame]
      exact hstep
    · rw [ownFrag_op, ownFrag_op]
      exact (pure_sep_intro_l hk_pos .rfl).trans Iris.BI.or_intro_r

end Carbon
