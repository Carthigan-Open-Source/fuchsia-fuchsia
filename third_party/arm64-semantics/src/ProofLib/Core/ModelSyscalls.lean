/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Core.World
public import ProofLib.Core.VaSlots
public import ProofLib.Core.SyscallDefs
public import Iris.BI.DerivedLaws
import ProofLib.Core.Model

/-!
# Raw Linux AArch64 Syscall Step Soundness (`ProofLib.Core.ModelSyscalls`)

- **Layer / Role**: Internal engine syscall model (`ProofLib:Proof`, imported **privately** by
  `ProofLib.Logic.Core` with zero `Iris` or `Model` leakage into public `ProofLib.Logic`).
- **Purpose**: Proves `RawStepAt4` transition soundness against `Arm64.Program.pureMem.evalInst`
  and `MachineRelProp` for the 8 Wave 0 syscall families:
  `SYS_ppoll`, `SYS_rt_sigaction`, `SYS_sigaltstack`, `SYS_brk`, `SYS_mmap` (anonymous & `MAP_FIXED`),
  `SYS_mprotect`, `SYS_munmap`, and `SYS_mremap` (`MREMAP_MAYMOVE`).
-/

set_option autoImplicit false

@[expose] public section

namespace Carbon

open Arm64 Arm64.Process

local infixr:65 " ⊙ " => Iris.CMRA.op

/-- Single-instruction `pc -> pc + 4#64` raw transition contract over `WorldUR`, decoupling
    per-syscall and per-atomic `MachineRelProp` proofs from `ExecAtRaw` and `SepProp`. -/
def RawStepAt4 (word : BitVec 32) (pc : BitVec 64)
    (P Q : Iris.UPred WorldUR) : Prop :=
  pc.toNat % 4 = 0 ∧
  ∃ inst : Instr, Arm64.decode word = some inst ∧
    ∀ s : State, s.status = .Running → s.pc = pc →
      iprop(StateInterp s ∗ ownFrag (fragCodeAt pc (leBytes32 word)) ∗ P) ⊢
        |==> ∃ nextPc : BitVec 64,
          iprop(⌜(Program.pureMem.evalInst inst s).status = .Running ∧
                 (Program.pureMem.evalInst inst s).pc = nextPc⌝ ∗
                StateInterp (Program.pureMem.evalInst inst s) ∗
                (⌜nextPc = pc + 4#64⌝ ∗ Q))

/-- Prove `RawStepAt4` from a pure `MachineFrag` / `MachineRelProp` frame-preserving update
    with access to both `UserVaMapped s.mem` and `SigStateInv s`. -/
theorem rawStepAt4_of_frag_va_sig {word : BitVec 32} {inst : Instr} {pc : BitVec 64}
    {P : Iris.UPred WorldUR} {b : MachineFrag} {Q : Iris.UPred WorldUR}
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (hP : P ⊢ ownFrag b)
    (hstep : ∀ s : State, UserVaMapped s.mem → SigStateInv s → s.status = .Running → s.pc = pc →
      MachineRelProp s b →
      let s' := Program.pureMem.evalInst inst s
      s'.status = .Running ∧ s'.pc = pc + 4#64 ∧
      ∃ b' : MachineFrag,
        (∀ bf, MachineRelProp s (b • bf) → MachineRelProp s' (b' • bf)) ∧
        (ownFrag b' ⊢ Q)) :
    RawStepAt4 word pc P Q := by
  refine ⟨halign, inst, hdec, fun s hrun hpc => ?_⟩
  have hdrop :
      iprop(StateInterp s ∗ ownFrag (fragCodeAt pc (leBytes32 word)) ∗ P) ⊢
      iprop(StateInterp s ∗ ownFrag b) :=
    Iris.BI.sep_mono .rfl (Iris.BI.sep_elim_right.trans hP)
  refine hdrop.trans ?_
  have hextract :
      iprop(StateInterp s ∗ ownFrag b) ⊢
      iprop(⌜UserVaMapped s.mem ∧ SigStateInv s ∧ MachineRelProp s b⌝ ∗ (StateInterp s ∗ ownFrag b)) :=
    assert_pure_l (stateInterp_ownFrag_rel_va_sig s b)
  refine hextract.trans ?_
  refine pure_sep_elim_l fun ⟨hva, hsig, hrel_b⟩ => ?_
  obtain ⟨hrun', hpc', b', hupd, hQ⟩ := hstep s hva hsig hrun hpc hrel_b
  refine (stateInterp_ownFrag_bupd_update hupd (evalInst_pureMem_userVaMapped inst)
    (evalInst_pureMem_sigStateInv inst hrun')).trans ?_
  apply Iris.BIUpdate.mono
  refine (Iris.BI.sep_mono .rfl hQ).trans ?_
  refine Iris.BI.exists_intro_trans (pc + 4#64) ?_
  exact pure_sep_intro_l ⟨hrun', hpc'⟩ (Iris.BI.sep_mono .rfl (pure_sep_intro_l rfl .rfl))

/-- Prove `RawStepAt4` from a pure `MachineFrag` / `MachineRelProp` frame-preserving update
    with access to the authoritative `UserVaMapped s.mem` invariant. -/
theorem rawStepAt4_of_frag_va {word : BitVec 32} {inst : Instr} {pc : BitVec 64}
    {P : Iris.UPred WorldUR} {b : MachineFrag} {Q : Iris.UPred WorldUR}
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (hP : P ⊢ ownFrag b)
    (hstep : ∀ s : State, UserVaMapped s.mem → s.status = .Running → s.pc = pc →
      MachineRelProp s b →
      let s' := Program.pureMem.evalInst inst s
      s'.status = .Running ∧ s'.pc = pc + 4#64 ∧
      ∃ b' : MachineFrag,
        (∀ bf, MachineRelProp s (b • bf) → MachineRelProp s' (b' • bf)) ∧
        (ownFrag b' ⊢ Q)) :
    RawStepAt4 word pc P Q :=
  rawStepAt4_of_frag_va_sig halign hdec hP fun s hva _ hrun hpc hrel => hstep s hva hrun hpc hrel

/-- Prove `RawStepAt4` from a pure `MachineFrag` / `MachineRelProp` frame-preserving update
    (supporting deterministic, existential, and disjunctive postconditions `Q`). -/
theorem rawStepAt4_of_frag {word : BitVec 32} {inst : Instr} {pc : BitVec 64}
    {P : Iris.UPred WorldUR} {b : MachineFrag} {Q : Iris.UPred WorldUR}
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (hP : P ⊢ ownFrag b)
    (hstep : ∀ s : State, s.status = .Running → s.pc = pc →
      MachineRelProp s b →
      let s' := Program.pureMem.evalInst inst s
      s'.status = .Running ∧ s'.pc = pc + 4#64 ∧
      ∃ b' : MachineFrag,
        (∀ bf, MachineRelProp s (b • bf) → MachineRelProp s' (b' • bf)) ∧
        (ownFrag b' ⊢ Q)) :
    RawStepAt4 word pc P Q :=
  rawStepAt4_of_frag_va halign hdec hP fun s _ hrun hpc hrel => hstep s hrun hpc hrel

/-! ## 1. Shared Byte-Offset Readers & `SVC #0` Helpers -/

theorem bv_add_ofNat_add_local (base : BitVec 64) (m n : Nat) :
    base + BitVec.ofNat 64 m + BitVec.ofNat 64 n = base + BitVec.ofNat 64 (m + n) := by
  rw [BitVec.add_assoc, ← BitVec.ofNat_add]

private theorem list_getD_eq_getElem_local {α : Type} (xs : List α) (d : α) (i : Nat)
    (hi : i < xs.length) : xs.getD i d = xs[i]'hi := by
  simp [List.getD, hi]

theorem mem_read8_at_local (m : Memory) (ea : BitVec 64) (bs : List (BitVec 8))
    (hread8 : ∀ (i : Nat) (hi : i < bs.length), m.read8 (ea + BitVec.ofNat 64 i) = bs[i]'hi)
    {off : Nat} (hoff : off + 1 ≤ bs.length) :
    m.read8 (ea + BitVec.ofNat 64 off) = bs.getD off 0#8 := by
  rw [hread8 off (by omega), list_getD_eq_getElem_local bs 0#8 off (by omega)]

theorem mem_read16_at_local (m : Memory) (ea : BitVec 64) (bs : List (BitVec 8))
    (hread8 : ∀ (i : Nat) (hi : i < bs.length), m.read8 (ea + BitVec.ofNat 64 i) = bs[i]'hi)
    {off : Nat} (hoff : off + 2 ≤ bs.length) :
    m.read16 (ea + BitVec.ofNat 64 off) = word16OfBytesLE bs off := by
  simp only [Mem.read16, word16OfBytesLE]
  have h0 : ea + BitVec.ofNat 64 off + 0#64 = ea + BitVec.ofNat 64 off := BitVec.add_zero _
  have h1 : ea + BitVec.ofNat 64 off + 1#64 = ea + BitVec.ofNat 64 (off + 1) :=
    bv_add_ofNat_add_local ea off 1
  rw [h0, h1, mem_read8_at_local m ea bs hread8 (by omega),
      mem_read8_at_local m ea bs hread8 (by omega)]

theorem mem_read32_at_local (m : Memory) (ea : BitVec 64) (bs : List (BitVec 8))
    (hread8 : ∀ (i : Nat) (hi : i < bs.length), m.read8 (ea + BitVec.ofNat 64 i) = bs[i]'hi)
    {off : Nat} (hoff : off + 4 ≤ bs.length) :
    m.read32 (ea + BitVec.ofNat 64 off) = word32OfBytesLE bs off := by
  simp only [Mem.read32, word32OfBytesLE]
  have h0 : ea + BitVec.ofNat 64 off + 0#64 = ea + BitVec.ofNat 64 off := BitVec.add_zero _
  have h1 : ea + BitVec.ofNat 64 off + 1#64 = ea + BitVec.ofNat 64 (off + 1) :=
    bv_add_ofNat_add_local ea off 1
  have h2 : ea + BitVec.ofNat 64 off + 2#64 = ea + BitVec.ofNat 64 (off + 2) :=
    bv_add_ofNat_add_local ea off 2
  have h3 : ea + BitVec.ofNat 64 off + 3#64 = ea + BitVec.ofNat 64 (off + 3) :=
    bv_add_ofNat_add_local ea off 3
  rw [h0, h1, h2, h3,
      mem_read8_at_local m ea bs hread8 (by omega), mem_read8_at_local m ea bs hread8 (by omega),
      mem_read8_at_local m ea bs hread8 (by omega), mem_read8_at_local m ea bs hread8 (by omega)]

private theorem append32_4x8_eq_local (hi32 : BitVec 32) (b3 b2 b1 b0 : BitVec 8) :
    (hi32 ++ b3 ++ b2 ++ b1 ++ b0 : BitVec 64) =
      (hi32 ++ (b3 ++ b2 ++ b1 ++ b0 : BitVec 32)) := by
  apply BitVec.eq_of_getLsbD_eq
  intro i _hi
  simp only [BitVec.getLsbD_append]
  by_cases h32 : i < 32
  · simp only [show i - 8 - 8 - 8 < 8 by omega, h32, ↓reduceIte]
  · simp only [show ¬(i < 8) by omega,
               show ¬(i - 8 < 8) by omega,
               show ¬(i - 8 - 8 < 8) by omega,
               show ¬(i - 8 - 8 - 8 < 8) by omega,
               h32, ↓reduceIte]
    exact congrArg hi32.getLsbD (by omega)

theorem mem_read64_at_local (m : Memory) (ea : BitVec 64) (bs : List (BitVec 8))
    (hread8 : ∀ (i : Nat) (hi : i < bs.length), m.read8 (ea + BitVec.ofNat 64 i) = bs[i]'hi)
    {off : Nat} (hoff : off + 8 ≤ bs.length) :
    m.read64 (ea + BitVec.ofNat 64 off) = word64OfBytesLE bs off := by
  simp only [Mem.read64, append32_4x8_eq_local ( _ ++ _ ++ _ ++ _ ), word64OfBytesLE, word32OfBytesLE]
  have h0 : ea + BitVec.ofNat 64 off + 0#64 = ea + BitVec.ofNat 64 off := BitVec.add_zero _
  have h1 : ea + BitVec.ofNat 64 off + 1#64 = ea + BitVec.ofNat 64 (off + 1) := bv_add_ofNat_add_local ea off 1
  have h2 : ea + BitVec.ofNat 64 off + 2#64 = ea + BitVec.ofNat 64 (off + 2) := bv_add_ofNat_add_local ea off 2
  have h3 : ea + BitVec.ofNat 64 off + 3#64 = ea + BitVec.ofNat 64 (off + 3) := bv_add_ofNat_add_local ea off 3
  have h4 : ea + BitVec.ofNat 64 off + 4#64 = ea + BitVec.ofNat 64 (off + 4) := bv_add_ofNat_add_local ea off 4
  have h5 : ea + BitVec.ofNat 64 off + 5#64 = ea + BitVec.ofNat 64 (off + 4 + 1) := bv_add_ofNat_add_local ea off 5
  have h6 : ea + BitVec.ofNat 64 off + 6#64 = ea + BitVec.ofNat 64 (off + 4 + 2) := bv_add_ofNat_add_local ea off 6
  have h7 : ea + BitVec.ofNat 64 off + 7#64 = ea + BitVec.ofNat 64 (off + 4 + 3) := bv_add_ofNat_add_local ea off 7
  rw [h0, h1, h2, h3, h4, h5, h6, h7,
      mem_read8_at_local m ea bs hread8 (by omega), mem_read8_at_local m ea bs hread8 (by omega),
      mem_read8_at_local m ea bs hread8 (by omega), mem_read8_at_local m ea bs hread8 (by omega),
      mem_read8_at_local m ea bs hread8 (by omega), mem_read8_at_local m ea bs hread8 (by omega),
      mem_read8_at_local m ea bs hread8 (by omega), mem_read8_at_local m ea bs hread8 (by omega)]

theorem regs_of_fragRegs {s : State} {rb : MachineRegs} {bf : MachineFrag}
    (hrel : MachineRelProp s (fragRegs rb • bf)) :
    MachineRegs.ofState s = rb := by
  have hr : MachineRelProp s (fragRegs rb) := machineRelProp_mono hrel ⟨bf, rfl⟩
  exact hr.1

theorem readReg64_x0 {s : State} {rb : MachineRegs} (h : MachineRegs.ofState s = rb) :
    s.readReg64 Reg.x0 = rb.x0 := by rw [← h]; rfl
theorem readReg64_x1 {s : State} {rb : MachineRegs} (h : MachineRegs.ofState s = rb) :
    s.readReg64 Reg.x1 = rb.x1 := by rw [← h]; rfl
theorem readReg64_x2 {s : State} {rb : MachineRegs} (h : MachineRegs.ofState s = rb) :
    s.readReg64 Reg.x2 = rb.x2 := by rw [← h]; rfl
theorem readReg64_x3 {s : State} {rb : MachineRegs} (h : MachineRegs.ofState s = rb) :
    s.readReg64 Reg.x3 = rb.x3 := by rw [← h]; rfl
theorem readReg64_x4 {s : State} {rb : MachineRegs} (h : MachineRegs.ofState s = rb) :
    s.readReg64 Reg.x4 = rb.x4 := by rw [← h]; rfl
theorem readReg64_x5 {s : State} {rb : MachineRegs} (h : MachineRegs.ofState s = rb) :
    s.readReg64 Reg.x5 = rb.x5 := by rw [← h]; rfl
theorem readReg64_x8 {s : State} {rb : MachineRegs} (h : MachineRegs.ofState s = rb) :
    s.readReg64 Reg.x8 = rb.x8 := by rw [← h]; rfl
theorem readReg32_x0 {s : State} {rb : MachineRegs} (h : MachineRegs.ofState s = rb) :
    s.readReg32 Reg.x0 = rb.x0.truncate 32 := by
  change (s.readReg64 Reg.x0).truncate 32 = _; rw [readReg64_x0 h]
theorem readReg32_x1 {s : State} {rb : MachineRegs} (h : MachineRegs.ofState s = rb) :
    s.readReg32 Reg.x1 = rb.x1.truncate 32 := by
  change (s.readReg64 Reg.x1).truncate 32 = _; rw [readReg64_x1 h]
theorem sp_of_fragRegs {s : State} {rb : MachineRegs} (h : MachineRegs.ofState s = rb) :
    s.sp = rb.sp := by rw [← h]; rfl

private local instance : Std.Associative (α := MachineFrag) Iris.CMRA.op := ⟨fun _ _ _ => Iris.CMRA.assoc.symm⟩
private local instance : Std.Commutative (α := MachineFrag) Iris.CMRA.op := ⟨fun _ _ => Iris.CMRA.comm⟩

theorem rel_perm {s : State} {f1 f2 : MachineFrag} (h : f1 = f2)
    (hrel : MachineRelProp s f1) : MachineRelProp s f2 := h ▸ hrel

theorem upd_regs {s s' : State} {rb rb' : MachineRegs} {bf : MachineFrag}
    (hrel : MachineRelProp s (fragRegs rb ⊙ bf))
    (hrb' : MachineRegs.ofState s' = rb')
    (hmem : s'.mem = s.mem)
    (htpidr : s'.tpidrEl0 = s.tpidrEl0)
    (hbrk : s'.brkStart = s.brkStart ∧ s'.brk = s.brk)
    (hphys : s'.physMemAvail = s.physMemAvail)
    (hfs : s'.fs = s.fs)
    (htrace : s'.trace = s.trace)
    (hsa : s'.sigActions = s.sigActions)
    (hsas : s'.sigAltStack = s.sigAltStack)
    (hexcl : s'.exclFails = s.exclFails)
    (horacle : s'.oracle = s.oracle := by rfl)
    (horacleIdx : s.oracleIdx ≤ s'.oracleIdx := by first | exact Nat.le_of_eq rfl | exact Nat.le_succ _ | omega)
    (hsm : s'.sigMask = s.sigMask := by rfl)
    (hsp : s'.sigPending = s.sigPending := by rfl) :
    MachineRelProp s' (fragRegs rb' ⊙ bf) :=
  machineRelProp_update_regs hrb' hmem htpidr hbrk hphys hfs htrace hsa hsas hexcl hrel
    horacle horacleIdx hsm hsp

/-! ## 2. `SYS_rt_sigaction` (`134`) -/

private theorem acts_of_fragSigActions {s : State} {acts : BitVec 32 → SigAction}
    {bf : MachineFrag}
    (hrel : MachineRelProp s (fragSigActions acts • bf)) :
    s.sigActions = acts := by
  have hr : MachineRelProp s (fragSigActions acts) := machineRelProp_mono hrel ⟨bf, rfl⟩
  exact hr.2.2.2.2.2.2.2.2.2.2.2.2.2.2.1

private theorem machineRelProp_update_sigActions {s s' : State}
    {acts acts' : BitVec 32 → SigAction} {bf : MachineFrag}
    (hrel : MachineRelProp s (fragSigActions acts • bf))
    (hsa : s'.sigActions = acts')
    (hregs : MachineRegs.ofState s' = MachineRegs.ofState s)
    (htp : s'.tpidrEl0 = s.tpidrEl0)
    (hmem : s'.mem = s.mem)
    (hbrks : s'.brkStart = s.brkStart)
    (hbrke : s'.brk = s.brk)
    (hphys : s'.physMemAvail = s.physMemAvail)
    (hfs : s'.fs = s.fs)
    (htrace : s'.trace = s.trace)
    (hsas : s'.sigAltStack = s.sigAltStack)
    (hexcl : s'.exclFails = s.exclFails)
    (horacle : s'.oracle = s.oracle := by rfl)
    (horacleIdx : s.oracleIdx ≤ s'.oracleIdx := by first | exact Nat.le_of_eq rfl | exact Nat.le_succ _ | omega)
    (hsm : s'.sigMask = s.sigMask := by rfl)
    (hsp : s'.sigPending = s.sigPending := by rfl) :
    MachineRelProp s' (fragSigActions acts' • bf) := by
  rcases hrel with ⟨hr_regs, hr_tpidr, hr_data, hr_code, hr_anon, hr_brk, hr_phys,
                    hr_fds, hr_fdc, hr_stdin, hr_stdout, hr_stderr, hr_fs,
                    hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi, hr_sm, hr_sp⟩
  obtain ⟨hframe_none, _⟩ := exclOptRel_op_some_frame_none hr_sa
  refine ⟨by
            show ExclOptRel (fun rb => MachineRegs.ofState s' = rb)
              ((fragSigActions acts').regs ⊙ bf.regs)
            rw [hregs]; exact hr_regs,
          htp ▸ hr_tpidr,
          hmem ▸ hr_data, hmem ▸ hr_code, hmem ▸ hr_anon,
          by
            show ExclOptRel (fun p : BitVec 64 × BitVec 64 => s'.brkStart = p.1 ∧ s'.brk = p.2)
              ((fragSigActions acts').brk ⊙ bf.brk)
            rw [hbrks, hbrke]; exact hr_brk,
          hphys ▸ hr_phys,
          hfs ▸ hr_fds, hfs ▸ hr_fdc,
          hfs ▸ hr_stdin,
          htrace ▸ hr_stdout,
          htrace ▸ hr_stderr,
          hfs ▸ hr_fs,
          hmem ▸ hr_vas,
          by
            show ExclOptRel (fun v => s'.sigActions = v)
              ((fragSigActions acts').os.sigActions ⊙ bf.os.sigActions)
            rw [hframe_none]
            exact hsa,
          hsas ▸ hr_sas,
          hexcl ▸ hr_excl,
          horacle ▸ hr_or,
          exclOptRel_mono (fun _ h => Nat.le_trans h horacleIdx) hr_oi,
          hsm ▸ hr_sm,
          hsp ▸ hr_sp⟩

/-- `SYS_rt_sigaction` (`134`) query with `act = 0` and `oldact = 0` (`sigsetsize = 8`). -/
theorem step_sys_rt_sigaction_query_null_raw {pc : BitVec 64} {rb : MachineRegs}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_RT_SIGACTION)
    (hsig_pos : (rb.x0.truncate 32).sle 0#32 = false)
    (hsig_le : (rb.x0.truncate 32).toNat ≤ 64)
    (hact : rb.x1 = 0#64)
    (hold : rb.x2 = 0#64)
    (hsz : rb.x3 = 8#64) :
    RawStepAt4 0xd4000001#32 pc
      (ownFrag (fragRegs rb))
      (ownFrag (fragRegs { rb with x0 := 0#64 })) := by
  refine rawStepAt4_of_frag halign decode_svc0Word .rfl fun s hrun hpc hrel_b => ?_
  have hrb : MachineRegs.ofState s = rb := hrel_b.1
  have hstd : Syscall.standard s = (s.writeReg64 Reg.x0 0#64).advancePC := by
    have hd : Syscall.standard s = execRtSigaction s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execRtSigaction s
      rw [readReg64_x8 hrb, hnr]; rfl
    rw [hd]
    unfold execRtSigaction
    rw [readReg32_x0 hrb, readReg64_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, hact, hold, hsz]
    dsimp only
    have hnle : ¬ ((rb.x0.truncate 32).toNat > 64) := by omega
    simp only [bne_self_eq_false, Bool.false_and, Bool.false_eq_true, ↓reduceIte, hsig_pos,
      hnle, decide_false, Bool.or_false, beq_self_eq_true]
  have heval : Program.pureMem.evalInst (.system false 0#16) s =
      (s.writeReg64 Reg.x0 0#64).advancePC := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a _; rw [hstd]; rfl
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  dsimp only
  rw [heval]
  refine ⟨hrun, by simp [CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := 0#64 }, fun bf hrel => ?_, .rfl⟩
  exact upd_regs hrel
    (by rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64, hrb]; rfl)
    rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl

private theorem state_setSigPending_self (s : State) : s.setSigPending s.sigPending = s := by
  cases s; rfl

private theorem rtSigaction_s1_eq (s : State) (signum : BitVec 32) (actAddr : BitVec 64)
    (sa : SigAction) (actBs : List (BitVec 8))
    (hr0 : s.mem.read64 actAddr = word64OfBytesLE actBs 0) :
    (if (signum == LINUX_SIGABRT && s.mem.read64 actAddr == SIG_IGN) = true then
      (s.setSigAction signum sa).setSigPending ((s.setSigAction signum sa).sigPending &&& ~~~SIGABRT_MASK)
     else s.setSigAction signum sa) =
    (s.setSigPending (evalRtSigactionPending signum s.sigPending actBs)).setSigAction signum sa := by
  unfold evalRtSigactionPending
  rw [hr0]
  split
  · rfl
  · rw [state_setSigPending_self]

/-- `SYS_rt_sigaction` (`134`) update with readable 32-byte `act` (`act ≠ 0`) and `oldact = 0`
    when `SIGABRT` is not being set to `SIG_IGN` (preserving `s.sigPending` without requiring
    `sigPendingOwn`). -/
theorem step_sys_rt_sigaction_set_null_raw {pc : BitVec 64} {rb : MachineRegs}
    {acts : BitVec 32 → SigAction} {dq : Iris.DFrac} {actBs : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_RT_SIGACTION)
    (hact_ne : rb.x1 ≠ 0#64)
    (hact_nowrap : rb.x1.toNat + 32 ≤ 2 ^ 64)
    (hvalid : ValidRtSigactionSet (rb.x0.truncate 32) actBs)
    (hold : rb.x2 = 0#64)
    (hsz : rb.x3 = 8#64)
    (hnoflush : rb.x0.truncate 32 ≠ LINUX_SIGABRT ∨ word64OfBytesLE actBs 0 ≠ SIG_IGN := by
      first | exact Or.inl (by decide) | exact Or.inr (by decide) | assumption) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragSigActions acts) ∗
            ownFrag (fragPtsTo rb.x1 dq actBs))
      iprop(ownFrag (fragRegs { rb with x0 := 0#64 }) ∗
            ownFrag (fragSigActions
              (updateSigActions acts (rb.x0.truncate 32) (evalRtSigactionUpdate actBs))) ∗
            ownFrag (fragPtsTo rb.x1 dq actBs)) := by
  refine rawStepAt4_of_frag_va_sig (b := fragRegs rb ⊙ fragSigActions acts ⊙ fragPtsTo rb.x1 dq actBs)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s _ hsig hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs
    (bf := fragSigActions acts ⊙ fragPtsTo rb.x1 dq actBs) hrel_b
  have hacts := acts_of_fragSigActions
    (bf := fragRegs rb ⊙ fragPtsTo rb.x1 dq actBs)
    (rel_perm (by ac_rfl) hrel_b)
  obtain ⟨_, hcanRead, _, hr8⟩ :=
    canRead_and_readBytes_of_fragPtsTo
      (bf := fragRegs rb ⊙ fragSigActions acts) (rel_perm (by ac_rfl) hrel_b)
  obtain ⟨hlen32, hsig_pos, hsig_le, hne_kill, hne_stop, hdisp⟩ := hvalid
  have hallR : s.mem.allPerm (·.r) rb.x1 32 = true := by
    rw [hlen32] at hcanRead; exact (Bool.and_eq_true _ _).mp hcanRead |>.1
  have hcr32 : s.mem.canRead rb.x1 32 = true := by rwa [← hlen32]
  have hr0 : s.mem.read64 rb.x1 = word64OfBytesLE actBs 0 := by
    simpa using mem_read64_at_local s.mem rb.x1 actBs hr8 (off := 0) (by omega)
  have hr8_8 : s.mem.read64 (rb.x1 + 8#64) = word64OfBytesLE actBs 8 := by
    simpa using mem_read64_at_local s.mem rb.x1 actBs hr8 (off := 8) (by omega)
  have hr16 : s.mem.read64 (rb.x1 + 16#64) = word64OfBytesLE actBs 16 := by
    simpa using mem_read64_at_local s.mem rb.x1 actBs hr8 (off := 16) (by omega)
  have hr24 : s.mem.read64 (rb.x1 + 24#64) = word64OfBytesLE actBs 24 := by
    simpa using mem_read64_at_local s.mem rb.x1 actBs hr8 (off := 24) (by omega)
  let acts' := updateSigActions acts (rb.x0.truncate 32) (evalRtSigactionUpdate actBs)
  let s1 := s.setSigAction (rb.x0.truncate 32)
    { handler  := s.mem.read64 rb.x1
      flags    := s.mem.read64 (rb.x1 + 8#64) &&& UAPI_SA_FLAGS
      restorer := s.mem.read64 (rb.x1 + 16#64)
      mask     := s.mem.read64 (rb.x1 + 24#64) &&& ~~~SIG_UNBLOCKABLE_MASK }
  have hs1_sa : s1.sigActions = acts' := by
    dsimp only [s1, acts', CpuState.sigActions, CpuState.setSigAction, updateSigActions, evalRtSigactionUpdate]
    dsimp only [CpuState.sigActions] at hacts
    rw [hr0, hr8_8, hr16, hr24, hacts]; rfl
  have hs0_self : s.setSigPending (evalRtSigactionPending (rb.x0.truncate 32) s.sigPending actBs) = s := by
    rw [evalRtSigactionPending_eq_of_no_abrt_ign hsig_pos hsig_le hsig.2 hnoflush]
    exact state_setSigPending_self s
  have hstd : Syscall.standard s = (s1.writeReg64 Reg.x0 0#64).advancePC := by
    have hd : Syscall.standard s = execRtSigaction s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execRtSigaction s
      rw [readReg64_x8 hrb, hnr]; rfl
    rw [hd]
    unfold execRtSigaction
    rw [readReg32_x0 hrb, readReg64_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, hold, hsz]
    dsimp only
    have hnle : ¬ ((rb.x0.truncate 32).toNat > 64) := by omega
    have hact_beq : (rb.x1 == 0#64) = false := beq_eq_false_iff_ne.mpr hact_ne
    have hact_bne : (rb.x1 != 0#64) = true := bne_iff_ne.mpr hact_ne
    have hkill_f : (rb.x0.truncate 32 == LINUX_SIGKILL) = false := beq_eq_false_iff_ne.mpr hne_kill
    have hstop_f : (rb.x0.truncate 32 == LINUX_SIGSTOP) = false := beq_eq_false_iff_ne.mpr hne_stop
    have hguard_f :
        (rb.x1 != 0#64 && s.mem.read64 rb.x1 != SIG_DFL && s.mem.read64 rb.x1 != SIG_IGN &&
          rb.x0.truncate 32 != LINUX_SIGSEGV && rb.x0.truncate 32 != LINUX_SIGBUS) = false := by
      rw [hr0]
      rcases hdisp with hh | hh | hh | hh <;> simp [hh]
    rw [hguard_f]
    simp only [bne_self_eq_false, Bool.false_eq_true, ↓reduceIte, hact_bne, hact_nowrap,
      decide_true, Bool.not_true, hallR, Bool.or_false, Bool.and_false, hcr32, hsig_pos, hnle,
      decide_false, hkill_f, hstop_f, hact_beq, beq_self_eq_true]
    rw [rtSigaction_s1_eq s (rb.x0.truncate 32) rb.x1 _ actBs hr0, hs0_self]
  have heval : Program.pureMem.evalInst (.system false 0#16) s =
      (s1.writeReg64 Reg.x0 0#64).advancePC := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a _; rw [hstd]; rfl
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  dsimp only
  rw [heval]
  refine ⟨hrun, by simp [s1, CpuState.setSigAction, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := 0#64 } ⊙ fragSigActions acts' ⊙ fragPtsTo rb.x1 dq actBs,
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  have hrel' : MachineRelProp s
      (fragSigActions acts ⊙ fragRegs rb ⊙ fragPtsTo rb.x1 dq actBs ⊙ bf) :=
    rel_perm (by ac_rfl) hrel
  have hs1 := machineRelProp_update_sigActions (s' := s1) (acts' := acts')
    hrel' hs1_sa rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
  have hs1' : MachineRelProp s1
      (fragRegs rb ⊙ fragSigActions acts' ⊙ fragPtsTo rb.x1 dq actBs ⊙ bf) :=
    rel_perm (by ac_rfl) hs1
  rw [show (fragRegs { rb with x0 := 0#64 } ⊙ fragSigActions acts' ⊙ fragPtsTo rb.x1 dq actBs) ⊙ bf =
      fragRegs { rb with x0 := 0#64 } ⊙ fragSigActions acts' ⊙ fragPtsTo rb.x1 dq actBs ⊙ bf by ac_rfl]
  exact upd_regs hs1'
    (by
      rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
      change { MachineRegs.ofState s with x0 := 0#64 } = _
      rw [hrb])
    rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl

/-- `SYS_rt_sigaction` (`134`) update with readable 32-byte `act` (`act ≠ 0`) and writable 32-byte
    `oldact` (`oldact ≠ 0`, `ptsToUninit`) when `SIGABRT` is not being set to `SIG_IGN`. -/
theorem step_sys_rt_sigaction_set_old_raw {pc : BitVec 64} {rb : MachineRegs}
    {acts : BitVec 32 → SigAction} {dq : Iris.DFrac} {actBs : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_RT_SIGACTION)
    (hact_ne : rb.x1 ≠ 0#64)
    (hact_nowrap : rb.x1.toNat + 32 ≤ 2 ^ 64)
    (hvalid : ValidRtSigactionSet (rb.x0.truncate 32) actBs)
    (hold_ne : rb.x2 ≠ 0#64)
    (hold_nowrap : rb.x2.toNat + 32 ≤ 2 ^ 64)
    (hsz : rb.x3 = 8#64)
    (hnoflush : rb.x0.truncate 32 ≠ LINUX_SIGABRT ∨ word64OfBytesLE actBs 0 ≠ SIG_IGN := by
      first | exact Or.inl (by decide) | exact Or.inr (by decide) | assumption) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragSigActions acts) ∗
            ownFrag (fragPtsTo rb.x1 dq actBs) ∗ ownFrag (fragPtsToUninit rb.x2 32))
      iprop(ownFrag (fragRegs { rb with x0 := 0#64 }) ∗
            ownFrag (fragSigActions
              (updateSigActions acts (rb.x0.truncate 32) (evalRtSigactionUpdate actBs))) ∗
            ownFrag (fragPtsTo rb.x1 dq actBs) ∗
            ownFrag (fragPtsTo rb.x2 (.own 1) (SigAction.toBytes (acts (rb.x0.truncate 32))))) := by
  refine rawStepAt4_of_frag_va_sig
    (b := fragRegs rb ⊙ fragSigActions acts ⊙ fragPtsTo rb.x1 dq actBs ⊙ fragPtsToUninit rb.x2 32)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s _ hsig hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs
    (bf := fragSigActions acts ⊙ fragPtsTo rb.x1 dq actBs ⊙ fragPtsToUninit rb.x2 32) hrel_b
  have hacts := acts_of_fragSigActions
    (bf := fragRegs rb ⊙ fragPtsTo rb.x1 dq actBs ⊙ fragPtsToUninit rb.x2 32)
    (rel_perm (by ac_rfl) hrel_b)
  obtain ⟨_, hcanRead, _, hr8⟩ :=
    canRead_and_readBytes_of_fragPtsTo
      (bf := fragRegs rb ⊙ fragSigActions acts ⊙ fragPtsToUninit rb.x2 32)
      (rel_perm (by ac_rfl) hrel_b)
  obtain ⟨_, hcw32⟩ :=
    canWrite_of_fragPtsToUninit
      (bf := fragRegs rb ⊙ fragSigActions acts ⊙ fragPtsTo rb.x1 dq actBs)
      (rel_perm (by ac_rfl) hrel_b)
  obtain ⟨hlen32, hsig_pos, hsig_le, hne_kill, hne_stop, hdisp⟩ := hvalid
  have hallR : s.mem.allPerm (·.r) rb.x1 32 = true := by
    rw [hlen32] at hcanRead; exact (Bool.and_eq_true _ _).mp hcanRead |>.1
  have hcr32 : s.mem.canRead rb.x1 32 = true := by rwa [← hlen32]
  have hr0 : s.mem.read64 rb.x1 = word64OfBytesLE actBs 0 := by
    simpa using mem_read64_at_local s.mem rb.x1 actBs hr8 (off := 0) (by omega)
  have hr8_8 : s.mem.read64 (rb.x1 + 8#64) = word64OfBytesLE actBs 8 := by
    simpa using mem_read64_at_local s.mem rb.x1 actBs hr8 (off := 8) (by omega)
  have hr16 : s.mem.read64 (rb.x1 + 16#64) = word64OfBytesLE actBs 16 := by
    simpa using mem_read64_at_local s.mem rb.x1 actBs hr8 (off := 16) (by omega)
  have hr24 : s.mem.read64 (rb.x1 + 24#64) = word64OfBytesLE actBs 24 := by
    simpa using mem_read64_at_local s.mem rb.x1 actBs hr8 (off := 24) (by omega)
  let oldSa := acts (rb.x0.truncate 32)
  have holdSa : s.getSigAction (rb.x0.truncate 32) = oldSa := by
    dsimp only [oldSa, CpuState.getSigAction]
    dsimp only [CpuState.sigActions] at hacts
    rw [hacts]
  let acts' := updateSigActions acts (rb.x0.truncate 32) (evalRtSigactionUpdate actBs)
  let s1 := s.setSigAction (rb.x0.truncate 32)
    { handler  := s.mem.read64 rb.x1
      flags    := s.mem.read64 (rb.x1 + 8#64) &&& UAPI_SA_FLAGS
      restorer := s.mem.read64 (rb.x1 + 16#64)
      mask     := s.mem.read64 (rb.x1 + 24#64) &&& ~~~SIG_UNBLOCKABLE_MASK }
  have hs1_sa : s1.sigActions = acts' := by
    dsimp only [s1, acts', CpuState.sigActions, CpuState.setSigAction, updateSigActions, evalRtSigactionUpdate]
    dsimp only [CpuState.sigActions] at hacts
    rw [hr0, hr8_8, hr16, hr24, hacts]; rfl
  have hs0_self : s.setSigPending (evalRtSigactionPending (rb.x0.truncate 32) s.sigPending actBs) = s := by
    rw [evalRtSigactionPending_eq_of_no_abrt_ign hsig_pos hsig_le hsig.2 hnoflush]
    exact state_setSigPending_self s
  let sOut := ((s1.setMem (s.mem.writeBytes rb.x2 (SigAction.toBytes oldSa))).writeReg64
    Reg.x0 0#64).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execRtSigaction s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execRtSigaction s
      rw [readReg64_x8 hrb, hnr]; rfl
    rw [hd]
    unfold execRtSigaction
    rw [readReg32_x0 hrb, readReg64_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, hsz]
    dsimp only
    rw [holdSa]
    have hnle : ¬ ((rb.x0.truncate 32).toNat > 64) := by omega
    have hact_beq : (rb.x1 == 0#64) = false := beq_eq_false_iff_ne.mpr hact_ne
    have hact_bne : (rb.x1 != 0#64) = true := bne_iff_ne.mpr hact_ne
    have hold_beq : (rb.x2 == 0#64) = false := beq_eq_false_iff_ne.mpr hold_ne
    have hkill_f : (rb.x0.truncate 32 == LINUX_SIGKILL) = false := beq_eq_false_iff_ne.mpr hne_kill
    have hstop_f : (rb.x0.truncate 32 == LINUX_SIGSTOP) = false := beq_eq_false_iff_ne.mpr hne_stop
    have hguard_f :
        (rb.x1 != 0#64 && s.mem.read64 rb.x1 != SIG_DFL && s.mem.read64 rb.x1 != SIG_IGN &&
          rb.x0.truncate 32 != LINUX_SIGSEGV && rb.x0.truncate 32 != LINUX_SIGBUS) = false := by
      rw [hr0]
      rcases hdisp with hh | hh | hh | hh <;> simp [hh]
    rw [hguard_f]
    simp only [bne_self_eq_false, Bool.false_eq_true, ↓reduceIte, hact_bne, hact_nowrap,
      decide_true, Bool.not_true, hallR, Bool.or_false, Bool.and_false, hcr32, hsig_pos, hnle,
      decide_false, hkill_f, hstop_f, hact_beq, hold_beq, hold_nowrap]
    rw [rtSigaction_s1_eq s (rb.x0.truncate 32) rb.x1 _ actBs hr0, hs0_self]
    simp only [CpuState.setSigAction, hcw32, Bool.not_true]
    rfl
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a hfr
      rw [hstd]
      exact writeBytes_preserves_frozen (by rw [length_sigAction_toBytes]; exact hcw32) a hfr
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  dsimp only
  rw [heval]
  refine ⟨hrun, by simp [sOut, s1, CpuState.setSigAction, CpuState.setMem, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := 0#64 } ⊙ fragSigActions acts' ⊙ fragPtsTo rb.x1 dq actBs ⊙
      fragPtsTo rb.x2 (.own 1) (SigAction.toBytes oldSa),
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  have hrel' : MachineRelProp s
      (fragSigActions acts ⊙ fragRegs rb ⊙ fragPtsTo rb.x1 dq actBs ⊙ fragPtsToUninit rb.x2 32 ⊙ bf) :=
    rel_perm (by ac_rfl) hrel
  have hs1 := machineRelProp_update_sigActions (s' := s1) (acts' := acts')
    hrel' hs1_sa rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
  have hp_uninit :
      fragSigActions acts' ⊙ fragRegs rb ⊙ fragPtsTo rb.x1 dq actBs ⊙ fragPtsToUninit rb.x2 32 ⊙ bf =
      fragPtsToUninit rb.x2 (SigAction.toBytes oldSa).length ⊙
        fragRegs rb ⊙ fragSigActions acts' ⊙ fragPtsTo rb.x1 dq actBs ⊙ bf := by
    rw [length_sigAction_toBytes]; ac_rfl
  rw [hp_uninit] at hs1
  have hmem_upd := machineRelProp_setMem_writeBytes_uninit hs1
  have hs1_mem : s1.mem = s.mem := rfl
  rw [hs1_mem] at hmem_upd
  have hmem_upd' : MachineRelProp (s1.setMem (s.mem.writeBytes rb.x2 (SigAction.toBytes oldSa)))
      (fragRegs rb ⊙ fragSigActions acts' ⊙ fragPtsTo rb.x1 dq actBs ⊙
        fragPtsTo rb.x2 (.own 1) (SigAction.toBytes oldSa) ⊙ bf) := rel_perm (by ac_rfl) hmem_upd
  rw [show (fragRegs { rb with x0 := 0#64 } ⊙ fragSigActions acts' ⊙ fragPtsTo rb.x1 dq actBs ⊙
        fragPtsTo rb.x2 (.own 1) (SigAction.toBytes oldSa)) ⊙ bf =
      fragRegs { rb with x0 := 0#64 } ⊙ fragSigActions acts' ⊙ fragPtsTo rb.x1 dq actBs ⊙
        fragPtsTo rb.x2 (.own 1) (SigAction.toBytes oldSa) ⊙ bf by ac_rfl]
  exact upd_regs hmem_upd'
    (by
      dsimp only [sOut]
      rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64,
          MachineRegs.ofState_setMem]
      change { MachineRegs.ofState s with x0 := 0#64 } = _
      rw [hrb])
    rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl

/-- `SYS_rt_sigaction` (`134`) query with `act = 0` and writable 32-byte `oldact` (`oldact ≠ 0`). -/
theorem step_sys_rt_sigaction_query_old_raw {pc : BitVec 64} {rb : MachineRegs}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_RT_SIGACTION)
    (hsig_pos : (rb.x0.truncate 32).sle 0#32 = false)
    (hsig_le : (rb.x0.truncate 32).toNat ≤ 64)
    (hact : rb.x1 = 0#64)
    (hold_ne : rb.x2 ≠ 0#64)
    (hold_nowrap : rb.x2.toNat + 32 ≤ 2 ^ 64)
    (hsz : rb.x3 = 8#64) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragPtsToUninit rb.x2 32))
      iprop(∃ oldSa : SigAction,
        ownFrag (fragRegs { rb with x0 := 0#64 }) ∗
        ownFrag (fragPtsTo rb.x2 (.own 1) (SigAction.toBytes oldSa))) := by
  refine rawStepAt4_of_frag (b := fragRegs rb ⊙ fragPtsToUninit rb.x2 32)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := fragPtsToUninit rb.x2 32) hrel_b
  obtain ⟨_, hcw32⟩ :=
    canWrite_of_fragPtsToUninit (bf := fragRegs rb) (rel_perm (by ac_rfl) hrel_b)
  let oldSa := s.getSigAction (rb.x0.truncate 32)
  let sOut := ((s.setMem (s.mem.writeBytes rb.x2 (SigAction.toBytes oldSa))).writeReg64
    Reg.x0 0#64).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execRtSigaction s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execRtSigaction s
      rw [readReg64_x8 hrb, hnr]; rfl
    rw [hd]
    unfold execRtSigaction
    rw [readReg32_x0 hrb, readReg64_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, hact, hsz]
    dsimp only
    have hnle : ¬ ((rb.x0.truncate 32).toNat > 64) := by omega
    have hold_beq : (rb.x2 == 0#64) = false := beq_eq_false_iff_ne.mpr hold_ne
    simp only [bne_self_eq_false, Bool.false_and, Bool.false_eq_true, ↓reduceIte, hsig_pos, hnle,
      decide_false, Bool.or_false, beq_self_eq_true, hold_beq, hold_nowrap, decide_true,
      Bool.not_true, hcw32]
    rfl
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a hfr
      rw [hstd]
      exact writeBytes_preserves_frozen (by rw [length_sigAction_toBytes]; exact hcw32) a hfr
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  dsimp only
  rw [heval]
  refine ⟨hrun, by simp [sOut, CpuState.setMem, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := 0#64 } ⊙ fragPtsTo rb.x2 (.own 1) (SigAction.toBytes oldSa),
    fun bf hrel => ?_,
    (by simp only [ownFrag_op]; exact Iris.BI.exists_intro_trans oldSa .rfl)⟩
  have hperm_in :
      (fragRegs rb ⊙ fragPtsToUninit rb.x2 32) ⊙ bf =
      fragPtsToUninit rb.x2 (SigAction.toBytes oldSa).length ⊙ fragRegs rb ⊙ bf := by
    rw [length_sigAction_toBytes]; ac_rfl
  rw [hperm_in] at hrel
  have hmem_upd := machineRelProp_setMem_writeBytes_uninit hrel
  have hmem_upd' : MachineRelProp (s.setMem (s.mem.writeBytes rb.x2 (SigAction.toBytes oldSa)))
      (fragRegs rb ⊙ fragPtsTo rb.x2 (.own 1) (SigAction.toBytes oldSa) ⊙ bf) := rel_perm (by ac_rfl) hmem_upd
  rw [show (fragRegs { rb with x0 := 0#64 } ⊙ fragPtsTo rb.x2 (.own 1) (SigAction.toBytes oldSa)) ⊙ bf =
      fragRegs { rb with x0 := 0#64 } ⊙ fragPtsTo rb.x2 (.own 1) (SigAction.toBytes oldSa) ⊙ bf by ac_rfl]
  exact upd_regs hmem_upd'
    (by dsimp only [sOut]; rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64,
            MachineRegs.ofState_setMem, hrb]; rfl)
    rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl

/-- `SYS_rt_sigaction` (`134`) query with `act = 0`, `sigActionsOwn acts`, and writable 32-byte
    `oldact` (`oldact ≠ 0`), yielding the exact recorded `acts (rb.x0.truncate 32)`. -/
theorem step_sys_rt_sigaction_query_old_own_raw {pc : BitVec 64} {rb : MachineRegs}
    {acts : BitVec 32 → SigAction}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_RT_SIGACTION)
    (hsig_pos : (rb.x0.truncate 32).sle 0#32 = false)
    (hsig_le : (rb.x0.truncate 32).toNat ≤ 64)
    (hact : rb.x1 = 0#64)
    (hold_ne : rb.x2 ≠ 0#64)
    (hold_nowrap : rb.x2.toNat + 32 ≤ 2 ^ 64)
    (hsz : rb.x3 = 8#64) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragSigActions acts) ∗
            ownFrag (fragPtsToUninit rb.x2 32))
      iprop(ownFrag (fragRegs { rb with x0 := 0#64 }) ∗ ownFrag (fragSigActions acts) ∗
            ownFrag (fragPtsTo rb.x2 (.own 1) (SigAction.toBytes (acts (rb.x0.truncate 32))))) := by
  refine rawStepAt4_of_frag
    (b := fragRegs rb ⊙ fragSigActions acts ⊙ fragPtsToUninit rb.x2 32)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs
    (bf := fragSigActions acts ⊙ fragPtsToUninit rb.x2 32) hrel_b
  have hacts := acts_of_fragSigActions
    (bf := fragRegs rb ⊙ fragPtsToUninit rb.x2 32)
    (rel_perm (by ac_rfl) hrel_b)
  obtain ⟨_, hcw32⟩ :=
    canWrite_of_fragPtsToUninit
      (bf := fragRegs rb ⊙ fragSigActions acts)
      (rel_perm (by ac_rfl) hrel_b)
  let oldSa := acts (rb.x0.truncate 32)
  have holdSa : s.getSigAction (rb.x0.truncate 32) = oldSa := by
    dsimp only [oldSa, CpuState.getSigAction]
    dsimp only [CpuState.sigActions] at hacts
    rw [hacts]
  let sOut := ((s.setMem (s.mem.writeBytes rb.x2 (SigAction.toBytes oldSa))).writeReg64
    Reg.x0 0#64).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execRtSigaction s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execRtSigaction s
      rw [readReg64_x8 hrb, hnr]; rfl
    rw [hd]
    unfold execRtSigaction
    rw [readReg32_x0 hrb, readReg64_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, hact, hsz]
    dsimp only
    rw [holdSa]
    have hnle : ¬ ((rb.x0.truncate 32).toNat > 64) := by omega
    have hold_beq : (rb.x2 == 0#64) = false := beq_eq_false_iff_ne.mpr hold_ne
    simp only [bne_self_eq_false, Bool.false_and, Bool.false_eq_true, ↓reduceIte, hsig_pos, hnle,
      decide_false, Bool.or_false, beq_self_eq_true, hold_beq, hold_nowrap, decide_true,
      Bool.not_true, hcw32]
    rfl
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a hfr
      rw [hstd]
      exact writeBytes_preserves_frozen (by rw [length_sigAction_toBytes]; exact hcw32) a hfr
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  dsimp only
  rw [heval]
  refine ⟨hrun, by simp [sOut, CpuState.setMem, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := 0#64 } ⊙ fragSigActions acts ⊙
      fragPtsTo rb.x2 (.own 1) (SigAction.toBytes oldSa),
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  have hperm_in :
      (fragRegs rb ⊙ fragSigActions acts ⊙ fragPtsToUninit rb.x2 32) ⊙ bf =
      fragPtsToUninit rb.x2 (SigAction.toBytes oldSa).length ⊙
        fragRegs rb ⊙ fragSigActions acts ⊙ bf := by
    rw [length_sigAction_toBytes]; ac_rfl
  rw [hperm_in] at hrel
  have hmem_upd := machineRelProp_setMem_writeBytes_uninit hrel
  have hmem_upd' : MachineRelProp (s.setMem (s.mem.writeBytes rb.x2 (SigAction.toBytes oldSa)))
      (fragRegs rb ⊙ fragSigActions acts ⊙ fragPtsTo rb.x2 (.own 1) (SigAction.toBytes oldSa) ⊙ bf) :=
    rel_perm (by ac_rfl) hmem_upd
  rw [show (fragRegs { rb with x0 := 0#64 } ⊙ fragSigActions acts ⊙
        fragPtsTo rb.x2 (.own 1) (SigAction.toBytes oldSa)) ⊙ bf =
      fragRegs { rb with x0 := 0#64 } ⊙ fragSigActions acts ⊙
        fragPtsTo rb.x2 (.own 1) (SigAction.toBytes oldSa) ⊙ bf by ac_rfl]
  exact upd_regs hmem_upd'
    (by dsimp only [sOut]; rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64,
            MachineRegs.ofState_setMem, hrb]; rfl)
    rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl

/-! ## 3. `SYS_sigaltstack` (`132`) -/

private theorem sas_of_fragSigAltStack {s : State} {sas : SigAltStack} {bf : MachineFrag}
    (hrel : MachineRelProp s (fragSigAltStack sas • bf)) :
    s.sigAltStack = sas := by
  have hr : MachineRelProp s (fragSigAltStack sas) := machineRelProp_mono hrel ⟨bf, rfl⟩
  exact hr.2.2.2.2.2.2.2.2.2.2.2.2.2.2.2.1

private theorem machineRelProp_update_sigAltStack {s s' : State} {sas sas' : SigAltStack}
    {bf : MachineFrag}
    (hrel : MachineRelProp s (fragSigAltStack sas • bf))
    (hsas : s'.sigAltStack = sas')
    (hregs : MachineRegs.ofState s' = MachineRegs.ofState s)
    (htp : s'.tpidrEl0 = s.tpidrEl0)
    (hmem : s'.mem = s.mem)
    (hbrks : s'.brkStart = s.brkStart)
    (hbrke : s'.brk = s.brk)
    (hphys : s'.physMemAvail = s.physMemAvail)
    (hfs : s'.fs = s.fs)
    (htrace : s'.trace = s.trace)
    (hsa : s'.sigActions = s.sigActions)
    (hexcl : s'.exclFails = s.exclFails)
    (horacle : s'.oracle = s.oracle := by rfl)
    (horacleIdx : s.oracleIdx ≤ s'.oracleIdx := by first | exact Nat.le_of_eq rfl | exact Nat.le_succ _ | omega)
    (hsm : s'.sigMask = s.sigMask := by rfl)
    (hsp : s'.sigPending = s.sigPending := by rfl) :
    MachineRelProp s' (fragSigAltStack sas' • bf) := by
  rcases hrel with ⟨hr_regs, hr_tpidr, hr_data, hr_code, hr_anon, hr_brk, hr_phys,
                    hr_fds, hr_fdc, hr_stdin, hr_stdout, hr_stderr, hr_fs,
                    hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi, hr_sm, hr_sp⟩
  obtain ⟨hframe_none, _⟩ := exclOptRel_op_some_frame_none hr_sas
  refine ⟨by
            show ExclOptRel (fun rb => MachineRegs.ofState s' = rb)
              ((fragSigAltStack sas').regs ⊙ bf.regs)
            rw [hregs]; exact hr_regs,
          htp ▸ hr_tpidr,
          hmem ▸ hr_data, hmem ▸ hr_code, hmem ▸ hr_anon,
          by
            show ExclOptRel (fun p : BitVec 64 × BitVec 64 => s'.brkStart = p.1 ∧ s'.brk = p.2)
              ((fragSigAltStack sas').brk ⊙ bf.brk)
            rw [hbrks, hbrke]; exact hr_brk,
          hphys ▸ hr_phys,
          hfs ▸ hr_fds, hfs ▸ hr_fdc,
          hfs ▸ hr_stdin,
          htrace ▸ hr_stdout,
          htrace ▸ hr_stderr,
          hfs ▸ hr_fs,
          hmem ▸ hr_vas,
          hsa ▸ hr_sa,
          by
            show ExclOptRel (fun v => s'.sigAltStack = v)
              ((fragSigAltStack sas').os.sigAltStack ⊙ bf.os.sigAltStack)
            rw [hframe_none]
            exact hsas,
          hexcl ▸ hr_excl,
          horacle ▸ hr_or,
          exclOptRel_mono (fun _ h => Nat.le_trans h horacleIdx) hr_oi,
          hsm ▸ hr_sm,
          hsp ▸ hr_sp⟩

/-- `SYS_sigaltstack` (`132`) query with `uss = 0` and `uoss = 0`. -/
theorem step_sys_sigaltstack_query_null_raw {pc : BitVec 64} {rb : MachineRegs}
    {sas : SigAltStack}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_SIGALTSTACK)
    (huss : rb.x0 = 0#64)
    (huoss : rb.x1 = 0#64) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragSigAltStack sas))
      iprop(ownFrag (fragRegs { rb with x0 := 0#64 }) ∗ ownFrag (fragSigAltStack sas)) := by
  refine rawStepAt4_of_frag (b := fragRegs rb ⊙ fragSigAltStack sas)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := fragSigAltStack sas) hrel_b
  have hstd : Syscall.standard s = (s.writeReg64 Reg.x0 0#64).advancePC := by
    have hd : Syscall.standard s = execSigaltstack s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execSigaltstack s
      rw [readReg64_x8 hrb, hnr]; rfl
    rw [hd]
    unfold execSigaltstack
    rw [readReg64_x0 hrb, readReg64_x1 hrb, huss, huoss]
    rfl
  have heval : Program.pureMem.evalInst (.system false 0#16) s =
      (s.writeReg64 Reg.x0 0#64).advancePC := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a _; rw [hstd]; rfl
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  dsimp only
  rw [heval]
  refine ⟨hrun, by simp [CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := 0#64 } ⊙ fragSigAltStack sas,
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  have hrel' : MachineRelProp s (fragRegs rb ⊙ fragSigAltStack sas ⊙ bf) := rel_perm (by ac_rfl) hrel
  rw [show (fragRegs { rb with x0 := 0#64 } ⊙ fragSigAltStack sas) ⊙ bf =
      fragRegs { rb with x0 := 0#64 } ⊙ fragSigAltStack sas ⊙ bf by ac_rfl]
  exact upd_regs hrel'
    (by rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64, hrb]; rfl)
    rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl

/-- `SYS_sigaltstack` (`132`) query with `uss = 0` and writable 24-byte `uoss` (`uoss ≠ 0`). -/
theorem step_sys_sigaltstack_query_uoss_raw {pc : BitVec 64} {rb : MachineRegs}
    {sas : SigAltStack}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_SIGALTSTACK)
    (huss : rb.x0 = 0#64)
    (huoss_ne : rb.x1 ≠ 0#64)
    (huoss_nowrap : rb.x1.toNat + 24 ≤ 2 ^ 64) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragSigAltStack sas) ∗
            ownFrag (fragPtsToUninit rb.x1 24))
      iprop(ownFrag (fragRegs { rb with x0 := 0#64 }) ∗ ownFrag (fragSigAltStack sas) ∗
            ownFrag (fragPtsTo rb.x1 (.own 1) (sas.toBytes rb.sp))) := by
  refine rawStepAt4_of_frag
    (b := fragRegs rb ⊙ fragSigAltStack sas ⊙ fragPtsToUninit rb.x1 24)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs
    (bf := fragSigAltStack sas ⊙ fragPtsToUninit rb.x1 24) hrel_b
  have hsas := sas_of_fragSigAltStack
    (bf := fragRegs rb ⊙ fragPtsToUninit rb.x1 24)
    (rel_perm (by ac_rfl) hrel_b)
  obtain ⟨_, hcw24⟩ :=
    canWrite_of_fragPtsToUninit
      (bf := fragRegs rb ⊙ fragSigAltStack sas)
      (rel_perm (by ac_rfl) hrel_b)
  let sOut := ((s.setMem (s.mem.writeBytes rb.x1 (sas.toBytes rb.sp))).writeReg64
    Reg.x0 0#64).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execSigaltstack s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execSigaltstack s
      rw [readReg64_x8 hrb, hnr]; rfl
    rw [hd]
    unfold execSigaltstack
    rw [readReg64_x0 hrb, readReg64_x1 hrb, sp_of_fragRegs hrb, hsas, huss]
    dsimp only
    have huoss_beq : (rb.x1 == 0#64) = false := beq_eq_false_iff_ne.mpr huoss_ne
    simp only [bne_self_eq_false, Bool.false_and, Bool.false_eq_true, ↓reduceIte, beq_self_eq_true,
      huoss_beq, huoss_nowrap, decide_true, Bool.not_true, Bool.or_false, hcw24]
    rfl
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a hfr
      rw [hstd]
      exact writeBytes_preserves_frozen (by rw [length_sigAltStack_toBytes]; exact hcw24) a hfr
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  dsimp only
  rw [heval]
  refine ⟨hrun, by simp [sOut, CpuState.setMem, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := 0#64 } ⊙ fragSigAltStack sas ⊙
      fragPtsTo rb.x1 (.own 1) (sas.toBytes rb.sp),
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  have hperm_in :
      (fragRegs rb ⊙ fragSigAltStack sas ⊙ fragPtsToUninit rb.x1 24) ⊙ bf =
      fragPtsToUninit rb.x1 (sas.toBytes rb.sp).length ⊙ fragRegs rb ⊙ fragSigAltStack sas ⊙ bf := by
    rw [length_sigAltStack_toBytes]; ac_rfl
  rw [hperm_in] at hrel
  have hmem_upd := machineRelProp_setMem_writeBytes_uninit hrel
  have hmem_upd' : MachineRelProp (s.setMem (s.mem.writeBytes rb.x1 (sas.toBytes rb.sp)))
      (fragRegs rb ⊙ fragSigAltStack sas ⊙ fragPtsTo rb.x1 (.own 1) (sas.toBytes rb.sp) ⊙ bf) := rel_perm (by ac_rfl) hmem_upd
  rw [show (fragRegs { rb with x0 := 0#64 } ⊙ fragSigAltStack sas ⊙
        fragPtsTo rb.x1 (.own 1) (sas.toBytes rb.sp)) ⊙ bf =
      fragRegs { rb with x0 := 0#64 } ⊙ fragSigAltStack sas ⊙
        fragPtsTo rb.x1 (.own 1) (sas.toBytes rb.sp) ⊙ bf by ac_rfl]
  exact upd_regs hmem_upd'
    (by dsimp only [sOut]; rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64,
            MachineRegs.ofState_setMem, hrb]; rfl)
    rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl

/-- `SYS_sigaltstack` (`132`) update with readable 24-byte `uss` (`uss ≠ 0`) and `uoss = 0`. -/
theorem step_sys_sigaltstack_set_null_raw {pc : BitVec 64} {rb : MachineRegs}
    {sas : SigAltStack} {dq : Iris.DFrac} {ussBs : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_SIGALTSTACK)
    (huss_ne : rb.x0 ≠ 0#64)
    (huss_nowrap : rb.x0.toNat + 24 ≤ 2 ^ 64)
    (hvalid : ValidSigAltStackSet sas rb.sp ussBs)
    (huoss : rb.x1 = 0#64) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragSigAltStack sas) ∗
            ownFrag (fragPtsTo rb.x0 dq ussBs))
      iprop(ownFrag (fragRegs { rb with x0 := 0#64 }) ∗
            ownFrag (fragSigAltStack (evalSigAltStackUpdate ussBs)) ∗
            ownFrag (fragPtsTo rb.x0 dq ussBs)) := by
  refine rawStepAt4_of_frag
    (b := fragRegs rb ⊙ fragSigAltStack sas ⊙ fragPtsTo rb.x0 dq ussBs)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs
    (bf := fragSigAltStack sas ⊙ fragPtsTo rb.x0 dq ussBs) hrel_b
  have hsas := sas_of_fragSigAltStack
    (bf := fragRegs rb ⊙ fragPtsTo rb.x0 dq ussBs)
    (rel_perm (by ac_rfl) hrel_b)
  obtain ⟨_, hcanRead, _, hr8⟩ :=
    canRead_and_readBytes_of_fragPtsTo
      (bf := fragRegs rb ⊙ fragSigAltStack sas)
      (rel_perm (by ac_rfl) hrel_b)
  obtain ⟨hlen24, honstack_f, hmode_ok⟩ := hvalid
  have hallR : s.mem.allPerm (·.r) rb.x0 24 = true := by
    rw [hlen24] at hcanRead; exact (Bool.and_eq_true _ _).mp hcanRead |>.1
  have hcr24 : s.mem.canRead rb.x0 24 = true := by rwa [← hlen24]
  have hrSp : s.mem.read64 rb.x0 = word64OfBytesLE ussBs 0 := by
    simpa using mem_read64_at_local s.mem rb.x0 ussBs hr8 (off := 0) (by omega)
  have hrFl : s.mem.read32 (rb.x0 + 8#64) = word32OfBytesLE ussBs 8 := by
    simpa using mem_read32_at_local s.mem rb.x0 ussBs hr8 (off := 8) (by omega)
  have hrSz : s.mem.read64 (rb.x0 + 16#64) = word64OfBytesLE ussBs 16 := by
    simpa using mem_read64_at_local s.mem rb.x0 ussBs hr8 (off := 16) (by omega)
  let sas' := evalSigAltStackUpdate ussBs
  let sOut := ((s.setSigAltStack sas').writeReg64 Reg.x0 0#64).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execSigaltstack s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execSigaltstack s
      rw [readReg64_x8 hrb, hnr]; rfl
    rw [hd]
    unfold execSigaltstack
    rw [readReg64_x0 hrb, readReg64_x1 hrb, sp_of_fragRegs hrb, hsas, huoss]
    dsimp only at hmode_ok ⊢
    rw [hrSp, hrFl, hrSz]
    have huss_beq : (rb.x0 == 0#64) = false := beq_eq_false_iff_ne.mpr huss_ne
    have huss_bne : (rb.x0 != 0#64) = true := bne_iff_ne.mpr huss_ne
    let ssSp := word64OfBytesLE ussBs 0
    let ssFlags := word32OfBytesLE ussBs 8
    let ssSize := word64OfBytesLE ussBs 16
    let ssMode := ssFlags &&& ~~~SS_AUTODISARM
    have hbm2 : (ssMode != SS_DISABLE && ssMode != SS_ONSTACK && ssMode != 0#32) = false := by
      rcases hmode_ok with hm | ⟨hm | hm, _⟩ <;> simp [ssMode, ssFlags, hm]
    have hbs2 : (ssMode != SS_DISABLE && decide (ssSize.toNat < MINSIGSTKSZ) &&
        sas != { sp := ssSp, size := ssSize, ssFlags := ssFlags }) = false := by
      rcases hmode_ok with hm | ⟨_, hsz_ok | hsame⟩
      · simp [ssMode, ssFlags, hm]
      · have hnlt : ¬ (ssSize.toNat < MINSIGSTKSZ) := by dsimp only [ssSize]; omega
        simp [hnlt]
      · simp [ssSp, ssFlags, ssSize, hsame, bne, BEq.beq, instBEqSigAltStack.beq]
    simp only [huss_bne, huss_nowrap, decide_true, Bool.not_true, hallR, Bool.or_false,
      Bool.and_false, Bool.false_eq_true, ↓reduceIte, hcr24, honstack_f, huss_beq, beq_self_eq_true]
    change (if (ssMode != SS_DISABLE && ssMode != SS_ONSTACK && ssMode != 0#32) = true then _
      else if (ssMode != SS_DISABLE && decide (ssSize.toNat < MINSIGSTKSZ) &&
          sas != { sp := ssSp, size := ssSize, ssFlags := ssFlags }) = true then _
      else _) = sOut
    rw [hbm2, hbs2]
    simp only [Bool.false_eq_true, ↓reduceIte, sOut, sas', evalSigAltStackUpdate]
    by_cases hdis : (ssMode == SS_DISABLE) = true <;> simp [ssMode, ssFlags, hdis]
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a _; rw [hstd]; rfl
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  dsimp only
  rw [heval]
  refine ⟨hrun, by simp [sOut, CpuState.setSigAltStack, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := 0#64 } ⊙ fragSigAltStack sas' ⊙ fragPtsTo rb.x0 dq ussBs,
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  have hrel' : MachineRelProp s (fragSigAltStack sas ⊙ fragRegs rb ⊙ fragPtsTo rb.x0 dq ussBs ⊙ bf) := rel_perm (by ac_rfl) hrel
  have hs1 := machineRelProp_update_sigAltStack (s' := s.setSigAltStack sas') (sas' := sas')
    hrel' rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
  have hs1' : MachineRelProp (s.setSigAltStack sas')
      (fragRegs rb ⊙ fragSigAltStack sas' ⊙ fragPtsTo rb.x0 dq ussBs ⊙ bf) := rel_perm (by ac_rfl) hs1
  rw [show (fragRegs { rb with x0 := 0#64 } ⊙ fragSigAltStack sas' ⊙ fragPtsTo rb.x0 dq ussBs) ⊙ bf =
      fragRegs { rb with x0 := 0#64 } ⊙ fragSigAltStack sas' ⊙ fragPtsTo rb.x0 dq ussBs ⊙ bf by ac_rfl]
  exact upd_regs hs1'
    (by
      dsimp only [sOut]
      rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
      change { MachineRegs.ofState s with x0 := 0#64 } = _
      rw [hrb])
    rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl

/-- `SYS_sigaltstack` (`132`) update with readable 24-byte `uss` (`uss ≠ 0`) and writable 24-byte
    `uoss` (`uoss ≠ 0`, `ptsToUninit`). -/
theorem step_sys_sigaltstack_set_uoss_raw {pc : BitVec 64} {rb : MachineRegs}
    {sas : SigAltStack} {dq : Iris.DFrac} {ussBs : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_SIGALTSTACK)
    (huss_ne : rb.x0 ≠ 0#64)
    (huss_nowrap : rb.x0.toNat + 24 ≤ 2 ^ 64)
    (hvalid : ValidSigAltStackSet sas rb.sp ussBs)
    (huoss_ne : rb.x1 ≠ 0#64)
    (huoss_nowrap : rb.x1.toNat + 24 ≤ 2 ^ 64) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragSigAltStack sas) ∗
            ownFrag (fragPtsTo rb.x0 dq ussBs) ∗ ownFrag (fragPtsToUninit rb.x1 24))
      iprop(ownFrag (fragRegs { rb with x0 := 0#64 }) ∗
            ownFrag (fragSigAltStack (evalSigAltStackUpdate ussBs)) ∗
            ownFrag (fragPtsTo rb.x0 dq ussBs) ∗
            ownFrag (fragPtsTo rb.x1 (.own 1) (sas.toBytes rb.sp))) := by
  refine rawStepAt4_of_frag
    (b := fragRegs rb ⊙ fragSigAltStack sas ⊙ fragPtsTo rb.x0 dq ussBs ⊙ fragPtsToUninit rb.x1 24)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs
    (bf := fragSigAltStack sas ⊙ fragPtsTo rb.x0 dq ussBs ⊙ fragPtsToUninit rb.x1 24) hrel_b
  have hsas := sas_of_fragSigAltStack
    (bf := fragRegs rb ⊙ fragPtsTo rb.x0 dq ussBs ⊙ fragPtsToUninit rb.x1 24)
    (rel_perm (by ac_rfl) hrel_b)
  obtain ⟨_, hcanRead, _, hr8⟩ :=
    canRead_and_readBytes_of_fragPtsTo
      (bf := fragRegs rb ⊙ fragSigAltStack sas ⊙ fragPtsToUninit rb.x1 24)
      (rel_perm (by ac_rfl) hrel_b)
  obtain ⟨_, hcw24⟩ :=
    canWrite_of_fragPtsToUninit
      (bf := fragRegs rb ⊙ fragSigAltStack sas ⊙ fragPtsTo rb.x0 dq ussBs)
      (rel_perm (by ac_rfl) hrel_b)
  obtain ⟨hlen24, honstack_f, hmode_ok⟩ := hvalid
  have hallR : s.mem.allPerm (·.r) rb.x0 24 = true := by
    rw [hlen24] at hcanRead; exact (Bool.and_eq_true _ _).mp hcanRead |>.1
  have hcr24 : s.mem.canRead rb.x0 24 = true := by rwa [← hlen24]
  have hrSp : s.mem.read64 rb.x0 = word64OfBytesLE ussBs 0 := by
    simpa using mem_read64_at_local s.mem rb.x0 ussBs hr8 (off := 0) (by omega)
  have hrFl : s.mem.read32 (rb.x0 + 8#64) = word32OfBytesLE ussBs 8 := by
    simpa using mem_read32_at_local s.mem rb.x0 ussBs hr8 (off := 8) (by omega)
  have hrSz : s.mem.read64 (rb.x0 + 16#64) = word64OfBytesLE ussBs 16 := by
    simpa using mem_read64_at_local s.mem rb.x0 ussBs hr8 (off := 16) (by omega)
  let sas' := evalSigAltStackUpdate ussBs
  let s1 := s.setSigAltStack sas'
  let sOut := ((s1.setMem (s.mem.writeBytes rb.x1 (sas.toBytes rb.sp))).writeReg64
    Reg.x0 0#64).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execSigaltstack s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execSigaltstack s
      rw [readReg64_x8 hrb, hnr]; rfl
    rw [hd]
    unfold execSigaltstack
    rw [readReg64_x0 hrb, readReg64_x1 hrb, sp_of_fragRegs hrb, hsas]
    dsimp only at hmode_ok ⊢
    rw [hrSp, hrFl, hrSz]
    have huss_beq : (rb.x0 == 0#64) = false := beq_eq_false_iff_ne.mpr huss_ne
    have huss_bne : (rb.x0 != 0#64) = true := bne_iff_ne.mpr huss_ne
    have huoss_beq : (rb.x1 == 0#64) = false := beq_eq_false_iff_ne.mpr huoss_ne
    let ssSp := word64OfBytesLE ussBs 0
    let ssFlags := word32OfBytesLE ussBs 8
    let ssSize := word64OfBytesLE ussBs 16
    let ssMode := ssFlags &&& ~~~SS_AUTODISARM
    have hbm2 : (ssMode != SS_DISABLE && ssMode != SS_ONSTACK && ssMode != 0#32) = false := by
      rcases hmode_ok with hm | ⟨hm | hm, _⟩ <;> simp [ssMode, ssFlags, hm]
    have hbs2 : (ssMode != SS_DISABLE && decide (ssSize.toNat < MINSIGSTKSZ) &&
        sas != { sp := ssSp, size := ssSize, ssFlags := ssFlags }) = false := by
      rcases hmode_ok with hm | ⟨_, hsz_ok | hsame⟩
      · simp [ssMode, ssFlags, hm]
      · have hnlt : ¬ (ssSize.toNat < MINSIGSTKSZ) := by dsimp only [ssSize]; omega
        simp [hnlt]
      · simp [ssSp, ssFlags, ssSize, hsame, bne, BEq.beq, instBEqSigAltStack.beq]
    simp only [huss_bne, huss_nowrap, decide_true, Bool.not_true, hallR, Bool.or_false,
      Bool.and_false, Bool.false_eq_true, ↓reduceIte, hcr24, honstack_f, huss_beq, huoss_beq,
      huoss_nowrap]
    change (if (ssMode != SS_DISABLE && ssMode != SS_ONSTACK && ssMode != 0#32) = true then _
      else if (ssMode != SS_DISABLE && decide (ssSize.toNat < MINSIGSTKSZ) &&
          sas != { sp := ssSp, size := ssSize, ssFlags := ssFlags }) = true then _
      else _) = sOut
    rw [hbm2, hbs2]
    simp only [Bool.false_eq_true, ↓reduceIte, sOut, s1, sas', evalSigAltStackUpdate]
    by_cases hdis : (ssMode == SS_DISABLE) = true <;>
      simp [ssMode, ssFlags, hdis, CpuState.setSigAltStack, hcw24]
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a hfr
      rw [hstd]
      exact writeBytes_preserves_frozen (by rw [length_sigAltStack_toBytes]; exact hcw24) a hfr
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  dsimp only
  rw [heval]
  refine ⟨hrun, by simp [sOut, s1, CpuState.setSigAltStack, CpuState.setMem, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := 0#64 } ⊙ fragSigAltStack sas' ⊙ fragPtsTo rb.x0 dq ussBs ⊙
      fragPtsTo rb.x1 (.own 1) (sas.toBytes rb.sp),
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  have hrel' : MachineRelProp s
      (fragSigAltStack sas ⊙ fragRegs rb ⊙ fragPtsTo rb.x0 dq ussBs ⊙ fragPtsToUninit rb.x1 24 ⊙ bf) := rel_perm (by ac_rfl) hrel
  have hs1 := machineRelProp_update_sigAltStack (s' := s1) (sas' := sas')
    hrel' rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
  have hp_uninit :
      fragSigAltStack sas' ⊙ fragRegs rb ⊙ fragPtsTo rb.x0 dq ussBs ⊙ fragPtsToUninit rb.x1 24 ⊙ bf =
      fragPtsToUninit rb.x1 (sas.toBytes rb.sp).length ⊙
        fragRegs rb ⊙ fragSigAltStack sas' ⊙ fragPtsTo rb.x0 dq ussBs ⊙ bf := by
    rw [length_sigAltStack_toBytes]; ac_rfl
  rw [hp_uninit] at hs1
  have hmem_upd := machineRelProp_setMem_writeBytes_uninit hs1
  have hs1_mem : s1.mem = s.mem := rfl
  rw [hs1_mem] at hmem_upd
  have hmem_upd' : MachineRelProp (s1.setMem (s.mem.writeBytes rb.x1 (sas.toBytes rb.sp)))
      (fragRegs rb ⊙ fragSigAltStack sas' ⊙ fragPtsTo rb.x0 dq ussBs ⊙
        fragPtsTo rb.x1 (.own 1) (sas.toBytes rb.sp) ⊙ bf) := rel_perm (by ac_rfl) hmem_upd
  rw [show (fragRegs { rb with x0 := 0#64 } ⊙ fragSigAltStack sas' ⊙ fragPtsTo rb.x0 dq ussBs ⊙
        fragPtsTo rb.x1 (.own 1) (sas.toBytes rb.sp)) ⊙ bf =
      fragRegs { rb with x0 := 0#64 } ⊙ fragSigAltStack sas' ⊙ fragPtsTo rb.x0 dq ussBs ⊙
        fragPtsTo rb.x1 (.own 1) (sas.toBytes rb.sp) ⊙ bf by ac_rfl]
  exact upd_regs hmem_upd'
    (by
      dsimp only [sOut]
      rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64,
          MachineRegs.ofState_setMem]
      change { MachineRegs.ofState s with x0 := 0#64 } = _
      rw [hrb])
    rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl

/-! ## 4. `SYS_rt_sigprocmask` (`135`), Pending Flush, & Blocked `SYS_tkill` / `SYS_tgkill` -/

private theorem ofState_setSigMask (s : State) (mask : BitVec 64) :
    MachineRegs.ofState (s.setSigMask mask) = MachineRegs.ofState s := rfl

private theorem ofState_setSigPending (s : State) (pend : BitVec 64) :
    MachineRegs.ofState (s.setSigPending pend) = MachineRegs.ofState s := rfl

private theorem mask_of_fragSigMask {s : State} {mask : BitVec 64} {bf : MachineFrag}
    (hrel : MachineRelProp s (fragSigMask mask • bf)) :
    s.sigMask = mask := by
  have hr : MachineRelProp s (fragSigMask mask) := machineRelProp_mono hrel ⟨bf, rfl⟩
  exact hr.2.2.2.2.2.2.2.2.2.2.2.2.2.2.2.2.2.2.2.1

private theorem pend_of_fragSigPending {s : State} {pend : BitVec 64} {bf : MachineFrag}
    (hrel : MachineRelProp s (fragSigPending pend • bf)) :
    s.sigPending = pend := by
  have hr : MachineRelProp s (fragSigPending pend) := machineRelProp_mono hrel ⟨bf, rfl⟩
  exact hr.2.2.2.2.2.2.2.2.2.2.2.2.2.2.2.2.2.2.2.2

private theorem machineRelProp_update_sigMask {s s' : State} {mask mask' : BitVec 64}
    {bf : MachineFrag}
    (hrel : MachineRelProp s (fragSigMask mask • bf))
    (hsm : s'.sigMask = mask')
    (hregs : MachineRegs.ofState s' = MachineRegs.ofState s := by rfl)
    (htp : s'.tpidrEl0 = s.tpidrEl0 := by rfl)
    (hmem : s'.mem = s.mem := by rfl)
    (hbrks : s'.brkStart = s.brkStart := by rfl)
    (hbrke : s'.brk = s.brk := by rfl)
    (hphys : s'.physMemAvail = s.physMemAvail := by rfl)
    (hfs : s'.fs = s.fs := by rfl)
    (htrace : s'.trace = s.trace := by rfl)
    (hsa : s'.sigActions = s.sigActions := by rfl)
    (hsas : s'.sigAltStack = s.sigAltStack := by rfl)
    (hexcl : s'.exclFails = s.exclFails := by rfl)
    (horacle : s'.oracle = s.oracle := by rfl)
    (horacleIdx : s.oracleIdx ≤ s'.oracleIdx := by exact Nat.le_of_eq rfl)
    (hsp : s'.sigPending = s.sigPending := by rfl) :
    MachineRelProp s' (fragSigMask mask' • bf) := by
  rcases hrel with ⟨hr_regs, hr_tpidr, hr_data, hr_code, hr_anon, hr_brk, hr_phys,
                    hr_fds, hr_fdc, hr_stdin, hr_stdout, hr_stderr, hr_fs,
                    hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi, hr_sm, hr_sp⟩
  obtain ⟨hframe_none, _⟩ := exclOptRel_op_some_frame_none hr_sm
  refine ⟨by show ExclOptRel (fun rb => MachineRegs.ofState s' = rb)
               ((fragSigMask mask').regs ⊙ bf.regs); rw [hregs]; exact hr_regs,
          htp ▸ hr_tpidr, hmem ▸ hr_data, hmem ▸ hr_code, hmem ▸ hr_anon,
          by show ExclOptRel (fun p : BitVec 64 × BitVec 64 => s'.brkStart = p.1 ∧ s'.brk = p.2)
               ((fragSigMask mask').brk ⊙ bf.brk); rw [hbrks, hbrke]; exact hr_brk,
          hphys ▸ hr_phys, hfs ▸ hr_fds, hfs ▸ hr_fdc, hfs ▸ hr_stdin,
          htrace ▸ hr_stdout, htrace ▸ hr_stderr, hfs ▸ hr_fs, hmem ▸ hr_vas,
          hsa ▸ hr_sa, hsas ▸ hr_sas, hexcl ▸ hr_excl, horacle ▸ hr_or,
          exclOptRel_mono (fun _ h => Nat.le_trans h horacleIdx) hr_oi,
          by show ExclOptRel (fun v => s'.sigMask = v)
               ((fragSigMask mask').os.sigMask ⊙ bf.os.sigMask); rw [hframe_none]; exact hsm,
          hsp ▸ hr_sp⟩

private theorem machineRelProp_update_sigPending {s s' : State} {pend pend' : BitVec 64}
    {bf : MachineFrag}
    (hrel : MachineRelProp s (fragSigPending pend • bf))
    (hsp : s'.sigPending = pend')
    (hregs : MachineRegs.ofState s' = MachineRegs.ofState s := by rfl)
    (htp : s'.tpidrEl0 = s.tpidrEl0 := by rfl)
    (hmem : s'.mem = s.mem := by rfl)
    (hbrks : s'.brkStart = s.brkStart := by rfl)
    (hbrke : s'.brk = s.brk := by rfl)
    (hphys : s'.physMemAvail = s.physMemAvail := by rfl)
    (hfs : s'.fs = s.fs := by rfl)
    (htrace : s'.trace = s.trace := by rfl)
    (hsa : s'.sigActions = s.sigActions := by rfl)
    (hsas : s'.sigAltStack = s.sigAltStack := by rfl)
    (hexcl : s'.exclFails = s.exclFails := by rfl)
    (horacle : s'.oracle = s.oracle := by rfl)
    (horacleIdx : s.oracleIdx ≤ s'.oracleIdx := by exact Nat.le_of_eq rfl)
    (hsm : s'.sigMask = s.sigMask := by rfl) :
    MachineRelProp s' (fragSigPending pend' • bf) := by
  rcases hrel with ⟨hr_regs, hr_tpidr, hr_data, hr_code, hr_anon, hr_brk, hr_phys,
                    hr_fds, hr_fdc, hr_stdin, hr_stdout, hr_stderr, hr_fs,
                    hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi, hr_sm, hr_sp⟩
  obtain ⟨hframe_none, _⟩ := exclOptRel_op_some_frame_none hr_sp
  refine ⟨by show ExclOptRel (fun rb => MachineRegs.ofState s' = rb)
               ((fragSigPending pend').regs ⊙ bf.regs); rw [hregs]; exact hr_regs,
          htp ▸ hr_tpidr, hmem ▸ hr_data, hmem ▸ hr_code, hmem ▸ hr_anon,
          by show ExclOptRel (fun p : BitVec 64 × BitVec 64 => s'.brkStart = p.1 ∧ s'.brk = p.2)
               ((fragSigPending pend').brk ⊙ bf.brk); rw [hbrks, hbrke]; exact hr_brk,
          hphys ▸ hr_phys, hfs ▸ hr_fds, hfs ▸ hr_fdc, hfs ▸ hr_stdin,
          htrace ▸ hr_stdout, htrace ▸ hr_stderr, hfs ▸ hr_fs, hmem ▸ hr_vas,
          hsa ▸ hr_sa, hsas ▸ hr_sas, hexcl ▸ hr_excl, horacle ▸ hr_or,
          exclOptRel_mono (fun _ h => Nat.le_trans h horacleIdx) hr_oi,
          hsm ▸ hr_sm,
          by show ExclOptRel (fun v => s'.sigPending = v)
               ((fragSigPending pend').os.sigPending ⊙ bf.os.sigPending); rw [hframe_none]; exact hsp⟩

/-- `SYS_rt_sigaction` (`134`) update with `oldact = 0` owning `fragSigPending pend`, flushing any
    pending bit for `signum` when `SIG_IGN` (or `SIG_DFL` on default-ignored signals) is installed. -/
theorem step_sys_rt_sigaction_set_null_pending_raw {pc : BitVec 64} {rb : MachineRegs}
    {acts : BitVec 32 → SigAction} {pend : BitVec 64} {dq : Iris.DFrac} {actBs : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_RT_SIGACTION)
    (hact_ne : rb.x1 ≠ 0#64)
    (hact_nowrap : rb.x1.toNat + 32 ≤ 2 ^ 64)
    (hvalid : ValidRtSigactionSet (rb.x0.truncate 32) actBs)
    (hold : rb.x2 = 0#64)
    (hsz : rb.x3 = 8#64) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragSigActions acts) ∗
            ownFrag (fragSigPending pend) ∗ ownFrag (fragPtsTo rb.x1 dq actBs))
      iprop(ownFrag (fragRegs { rb with x0 := 0#64 }) ∗
            ownFrag (fragSigActions
              (updateSigActions acts (rb.x0.truncate 32) (evalRtSigactionUpdate actBs))) ∗
            ownFrag (fragSigPending (evalRtSigactionPending (rb.x0.truncate 32) pend actBs)) ∗
            ownFrag (fragPtsTo rb.x1 dq actBs)) := by
  refine rawStepAt4_of_frag
    (b := fragRegs rb ⊙ fragSigActions acts ⊙ fragSigPending pend ⊙ fragPtsTo rb.x1 dq actBs)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs
    (bf := fragSigActions acts ⊙ fragSigPending pend ⊙ fragPtsTo rb.x1 dq actBs) hrel_b
  have hacts := acts_of_fragSigActions
    (bf := fragRegs rb ⊙ fragSigPending pend ⊙ fragPtsTo rb.x1 dq actBs) (rel_perm (by ac_rfl) hrel_b)
  have hpend := pend_of_fragSigPending
    (bf := fragRegs rb ⊙ fragSigActions acts ⊙ fragPtsTo rb.x1 dq actBs) (rel_perm (by ac_rfl) hrel_b)
  obtain ⟨_, hcanRead, _, hr8⟩ :=
    canRead_and_readBytes_of_fragPtsTo
      (bf := fragRegs rb ⊙ fragSigActions acts ⊙ fragSigPending pend) (rel_perm (by ac_rfl) hrel_b)
  obtain ⟨hlen32, hsig_pos, hsig_le, hne_kill, hne_stop, hdisp⟩ := hvalid
  have hallR : s.mem.allPerm (·.r) rb.x1 32 = true := by
    rw [hlen32] at hcanRead; exact (Bool.and_eq_true _ _).mp hcanRead |>.1
  have hcr32 : s.mem.canRead rb.x1 32 = true := by rwa [← hlen32]
  have hr0 : s.mem.read64 rb.x1 = word64OfBytesLE actBs 0 := by
    simpa using mem_read64_at_local s.mem rb.x1 actBs hr8 (off := 0) (by omega)
  have hr8_8 : s.mem.read64 (rb.x1 + 8#64) = word64OfBytesLE actBs 8 := by
    simpa using mem_read64_at_local s.mem rb.x1 actBs hr8 (off := 8) (by omega)
  have hr16 : s.mem.read64 (rb.x1 + 16#64) = word64OfBytesLE actBs 16 := by
    simpa using mem_read64_at_local s.mem rb.x1 actBs hr8 (off := 16) (by omega)
  have hr24 : s.mem.read64 (rb.x1 + 24#64) = word64OfBytesLE actBs 24 := by
    simpa using mem_read64_at_local s.mem rb.x1 actBs hr8 (off := 24) (by omega)
  let pend' := evalRtSigactionPending (rb.x0.truncate 32) pend actBs
  let acts' := updateSigActions acts (rb.x0.truncate 32) (evalRtSigactionUpdate actBs)
  let s0 := s.setSigPending pend'
  let s1 := s0.setSigAction (rb.x0.truncate 32)
    { handler  := s.mem.read64 rb.x1
      flags    := s.mem.read64 (rb.x1 + 8#64) &&& UAPI_SA_FLAGS
      restorer := s.mem.read64 (rb.x1 + 16#64)
      mask     := s.mem.read64 (rb.x1 + 24#64) &&& ~~~SIG_UNBLOCKABLE_MASK }
  have hs1_sa : s1.sigActions = acts' := by
    dsimp only [s1, s0, acts', CpuState.sigActions, CpuState.setSigAction, CpuState.setSigPending, updateSigActions, evalRtSigactionUpdate]
    dsimp only [CpuState.sigActions] at hacts
    rw [hr0, hr8_8, hr16, hr24, hacts]; rfl
  have hstd : Syscall.standard s = (s1.writeReg64 Reg.x0 0#64).advancePC := by
    have hd : Syscall.standard s = execRtSigaction s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execRtSigaction s
      rw [readReg64_x8 hrb, hnr]; rfl
    rw [hd]; unfold execRtSigaction
    rw [readReg32_x0 hrb, readReg64_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, hold, hsz]
    dsimp only
    have hnle : ¬ ((rb.x0.truncate 32).toNat > 64) := by omega
    have hact_beq : (rb.x1 == 0#64) = false := beq_eq_false_iff_ne.mpr hact_ne
    have hact_bne : (rb.x1 != 0#64) = true := bne_iff_ne.mpr hact_ne
    have hkill_f : (rb.x0.truncate 32 == LINUX_SIGKILL) = false := beq_eq_false_iff_ne.mpr hne_kill
    have hstop_f : (rb.x0.truncate 32 == LINUX_SIGSTOP) = false := beq_eq_false_iff_ne.mpr hne_stop
    have hguard_f :
        (rb.x1 != 0#64 && s.mem.read64 rb.x1 != SIG_DFL && s.mem.read64 rb.x1 != SIG_IGN &&
          rb.x0.truncate 32 != LINUX_SIGSEGV && rb.x0.truncate 32 != LINUX_SIGBUS) = false := by
      rw [hr0]; rcases hdisp with hh | hh | hh | hh <;> simp [hh]
    rw [hguard_f]
    simp only [bne_self_eq_false, Bool.false_eq_true, ↓reduceIte, hact_bne, hact_nowrap,
      decide_true, Bool.not_true, hallR, Bool.or_false, Bool.and_false, hcr32, hsig_pos, hnle,
      decide_false, hkill_f, hstop_f, hact_beq, beq_self_eq_true]
    rw [rtSigaction_s1_eq s (rb.x0.truncate 32) rb.x1 _ actBs hr0, hpend]
  have heval : Program.pureMem.evalInst (.system false 0#16) s =
      (s1.writeReg64 Reg.x0 0#64).advancePC := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a _; rw [hstd]; rfl
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  dsimp only; rw [heval]
  refine ⟨hrun, by simp [s1, s0, CpuState.setSigAction, CpuState.setSigPending, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := 0#64 } ⊙ fragSigActions acts' ⊙ fragSigPending pend' ⊙ fragPtsTo rb.x1 dq actBs,
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  have hs0 := machineRelProp_update_sigPending (s' := s0) (pend' := pend')
    (rel_perm (by ac_rfl) hrel : MachineRelProp s
      (fragSigPending pend ⊙ (fragSigActions acts ⊙ fragRegs rb ⊙ fragPtsTo rb.x1 dq actBs ⊙ bf))) rfl
  have hs1 := machineRelProp_update_sigActions (s' := s1) (acts' := acts')
    (rel_perm (by ac_rfl) hs0 : MachineRelProp s0
      (fragSigActions acts ⊙ (fragRegs rb ⊙ fragSigPending pend' ⊙ fragPtsTo rb.x1 dq actBs ⊙ bf)))
    hs1_sa rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
  rw [show (fragRegs { rb with x0 := 0#64 } ⊙ fragSigActions acts' ⊙ fragSigPending pend' ⊙
        fragPtsTo rb.x1 dq actBs) ⊙ bf =
      fragRegs { rb with x0 := 0#64 } ⊙
        (fragSigActions acts' ⊙ fragSigPending pend' ⊙ fragPtsTo rb.x1 dq actBs ⊙ bf) by ac_rfl]
  exact upd_regs (rel_perm (by ac_rfl) hs1)
    (by rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
        change { MachineRegs.ofState s with x0 := 0#64 } = _; rw [hrb])
    rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl

/-- `SYS_rt_sigaction` (`134`) update with writable 32-byte `oldact` (`oldact ≠ 0`, `ptsToUninit`)
    owning `fragSigPending pend`. -/
theorem step_sys_rt_sigaction_set_old_pending_raw {pc : BitVec 64} {rb : MachineRegs}
    {acts : BitVec 32 → SigAction} {pend : BitVec 64} {dq : Iris.DFrac} {actBs : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_RT_SIGACTION)
    (hact_ne : rb.x1 ≠ 0#64)
    (hact_nowrap : rb.x1.toNat + 32 ≤ 2 ^ 64)
    (hvalid : ValidRtSigactionSet (rb.x0.truncate 32) actBs)
    (hold_ne : rb.x2 ≠ 0#64)
    (hold_nowrap : rb.x2.toNat + 32 ≤ 2 ^ 64)
    (hsz : rb.x3 = 8#64) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragSigActions acts) ∗
            ownFrag (fragSigPending pend) ∗ ownFrag (fragPtsTo rb.x1 dq actBs) ∗
            ownFrag (fragPtsToUninit rb.x2 32))
      iprop(ownFrag (fragRegs { rb with x0 := 0#64 }) ∗
            ownFrag (fragSigActions
              (updateSigActions acts (rb.x0.truncate 32) (evalRtSigactionUpdate actBs))) ∗
            ownFrag (fragSigPending (evalRtSigactionPending (rb.x0.truncate 32) pend actBs)) ∗
            ownFrag (fragPtsTo rb.x1 dq actBs) ∗
            ownFrag (fragPtsTo rb.x2 (.own 1) (SigAction.toBytes (acts (rb.x0.truncate 32))))) := by
  refine rawStepAt4_of_frag
    (b := fragRegs rb ⊙ fragSigActions acts ⊙ fragSigPending pend ⊙ fragPtsTo rb.x1 dq actBs ⊙
          fragPtsToUninit rb.x2 32)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs
    (bf := fragSigActions acts ⊙ fragSigPending pend ⊙ fragPtsTo rb.x1 dq actBs ⊙ fragPtsToUninit rb.x2 32) hrel_b
  have hacts := acts_of_fragSigActions
    (bf := fragRegs rb ⊙ fragSigPending pend ⊙ fragPtsTo rb.x1 dq actBs ⊙ fragPtsToUninit rb.x2 32)
    (rel_perm (by ac_rfl) hrel_b)
  have hpend := pend_of_fragSigPending
    (bf := fragRegs rb ⊙ fragSigActions acts ⊙ fragPtsTo rb.x1 dq actBs ⊙ fragPtsToUninit rb.x2 32)
    (rel_perm (by ac_rfl) hrel_b)
  obtain ⟨_, hcanRead, _, hr8⟩ :=
    canRead_and_readBytes_of_fragPtsTo
      (bf := fragRegs rb ⊙ fragSigActions acts ⊙ fragSigPending pend ⊙ fragPtsToUninit rb.x2 32)
      (rel_perm (by ac_rfl) hrel_b)
  obtain ⟨_, hcw32⟩ :=
    canWrite_of_fragPtsToUninit
      (bf := fragRegs rb ⊙ fragSigActions acts ⊙ fragSigPending pend ⊙ fragPtsTo rb.x1 dq actBs)
      (rel_perm (by ac_rfl) hrel_b)
  obtain ⟨hlen32, hsig_pos, hsig_le, hne_kill, hne_stop, hdisp⟩ := hvalid
  have hallR : s.mem.allPerm (·.r) rb.x1 32 = true := by
    rw [hlen32] at hcanRead; exact (Bool.and_eq_true _ _).mp hcanRead |>.1
  have hcr32 : s.mem.canRead rb.x1 32 = true := by rwa [← hlen32]
  have hr0 : s.mem.read64 rb.x1 = word64OfBytesLE actBs 0 := by
    simpa using mem_read64_at_local s.mem rb.x1 actBs hr8 (off := 0) (by omega)
  have hr8_8 : s.mem.read64 (rb.x1 + 8#64) = word64OfBytesLE actBs 8 := by
    simpa using mem_read64_at_local s.mem rb.x1 actBs hr8 (off := 8) (by omega)
  have hr16 : s.mem.read64 (rb.x1 + 16#64) = word64OfBytesLE actBs 16 := by
    simpa using mem_read64_at_local s.mem rb.x1 actBs hr8 (off := 16) (by omega)
  have hr24 : s.mem.read64 (rb.x1 + 24#64) = word64OfBytesLE actBs 24 := by
    simpa using mem_read64_at_local s.mem rb.x1 actBs hr8 (off := 24) (by omega)
  let oldSa := acts (rb.x0.truncate 32)
  have holdSa : s.getSigAction (rb.x0.truncate 32) = oldSa := by
    dsimp only [oldSa, CpuState.getSigAction]
    dsimp only [CpuState.sigActions] at hacts
    rw [hacts]
  let pend' := evalRtSigactionPending (rb.x0.truncate 32) pend actBs
  let acts' := updateSigActions acts (rb.x0.truncate 32) (evalRtSigactionUpdate actBs)
  let s0 := s.setSigPending pend'
  let s1 := s0.setSigAction (rb.x0.truncate 32)
    { handler  := s.mem.read64 rb.x1
      flags    := s.mem.read64 (rb.x1 + 8#64) &&& UAPI_SA_FLAGS
      restorer := s.mem.read64 (rb.x1 + 16#64)
      mask     := s.mem.read64 (rb.x1 + 24#64) &&& ~~~SIG_UNBLOCKABLE_MASK }
  have hs1_sa : s1.sigActions = acts' := by
    dsimp only [s1, s0, acts', CpuState.sigActions, CpuState.setSigAction, CpuState.setSigPending, updateSigActions, evalRtSigactionUpdate]
    dsimp only [CpuState.sigActions] at hacts
    rw [hr0, hr8_8, hr16, hr24, hacts]; rfl
  let sOut := ((s1.setMem (s.mem.writeBytes rb.x2 (SigAction.toBytes oldSa))).writeReg64
    Reg.x0 0#64).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execRtSigaction s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execRtSigaction s
      rw [readReg64_x8 hrb, hnr]; rfl
    rw [hd]; unfold execRtSigaction
    rw [readReg32_x0 hrb, readReg64_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, hsz]
    dsimp only; rw [holdSa]
    have hnle : ¬ ((rb.x0.truncate 32).toNat > 64) := by omega
    have hact_beq : (rb.x1 == 0#64) = false := beq_eq_false_iff_ne.mpr hact_ne
    have hact_bne : (rb.x1 != 0#64) = true := bne_iff_ne.mpr hact_ne
    have hold_beq : (rb.x2 == 0#64) = false := beq_eq_false_iff_ne.mpr hold_ne
    have hkill_f : (rb.x0.truncate 32 == LINUX_SIGKILL) = false := beq_eq_false_iff_ne.mpr hne_kill
    have hstop_f : (rb.x0.truncate 32 == LINUX_SIGSTOP) = false := beq_eq_false_iff_ne.mpr hne_stop
    have hguard_f :
        (rb.x1 != 0#64 && s.mem.read64 rb.x1 != SIG_DFL && s.mem.read64 rb.x1 != SIG_IGN &&
          rb.x0.truncate 32 != LINUX_SIGSEGV && rb.x0.truncate 32 != LINUX_SIGBUS) = false := by
      rw [hr0]; rcases hdisp with hh | hh | hh | hh <;> simp [hh]
    rw [hguard_f]
    simp only [bne_self_eq_false, Bool.false_eq_true, ↓reduceIte, hact_bne, hact_nowrap,
      decide_true, Bool.not_true, hallR, Bool.or_false, Bool.and_false, hcr32, hsig_pos, hnle,
      decide_false, hkill_f, hstop_f, hact_beq, hold_beq, hold_nowrap]
    rw [rtSigaction_s1_eq s (rb.x0.truncate 32) rb.x1 _ actBs hr0, hpend]
    simp only [CpuState.setSigAction, CpuState.setSigPending, hcw32, Bool.not_true]
    rfl
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a hfr; rw [hstd]
      exact writeBytes_preserves_frozen (by rw [length_sigAction_toBytes]; exact hcw32) a hfr
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  dsimp only; rw [heval]
  refine ⟨hrun, by simp [sOut, s1, s0, CpuState.setSigAction, CpuState.setSigPending, CpuState.setMem, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := 0#64 } ⊙ fragSigActions acts' ⊙ fragSigPending pend' ⊙
      fragPtsTo rb.x1 dq actBs ⊙ fragPtsTo rb.x2 (.own 1) (SigAction.toBytes oldSa),
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  have hs0 := machineRelProp_update_sigPending (s' := s0) (pend' := pend')
    (rel_perm (by ac_rfl) hrel : MachineRelProp s
      (fragSigPending pend ⊙ (fragSigActions acts ⊙ fragRegs rb ⊙ fragPtsTo rb.x1 dq actBs ⊙ fragPtsToUninit rb.x2 32 ⊙ bf))) rfl
  have hs1 := machineRelProp_update_sigActions (s' := s1) (acts' := acts')
    (rel_perm (by ac_rfl) hs0 : MachineRelProp s0
      (fragSigActions acts ⊙ (fragRegs rb ⊙ fragSigPending pend' ⊙ fragPtsTo rb.x1 dq actBs ⊙ fragPtsToUninit rb.x2 32 ⊙ bf)))
    hs1_sa rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
  have hp_uninit :
      fragSigActions acts' ⊙ (fragRegs rb ⊙ fragSigPending pend' ⊙ fragPtsTo rb.x1 dq actBs ⊙ fragPtsToUninit rb.x2 32 ⊙ bf) =
      fragPtsToUninit rb.x2 (SigAction.toBytes oldSa).length ⊙
        (fragRegs rb ⊙ fragSigActions acts' ⊙ fragSigPending pend' ⊙ fragPtsTo rb.x1 dq actBs ⊙ bf) := by
    rw [length_sigAction_toBytes]; ac_rfl
  rw [hp_uninit] at hs1
  have hmem_upd := machineRelProp_setMem_writeBytes_uninit hs1
  have hs1_mem : s1.mem = s.mem := rfl
  rw [hs1_mem] at hmem_upd
  rw [show (fragRegs { rb with x0 := 0#64 } ⊙ fragSigActions acts' ⊙ fragSigPending pend' ⊙
        fragPtsTo rb.x1 dq actBs ⊙ fragPtsTo rb.x2 (.own 1) (SigAction.toBytes oldSa)) ⊙ bf =
      fragRegs { rb with x0 := 0#64 } ⊙
        (fragSigActions acts' ⊙ fragSigPending pend' ⊙ fragPtsTo rb.x1 dq actBs ⊙
          fragPtsTo rb.x2 (.own 1) (SigAction.toBytes oldSa) ⊙ bf) by ac_rfl]
  exact upd_regs (rel_perm (by ac_rfl) hmem_upd)
    (by dsimp only [sOut]; rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64,
            MachineRegs.ofState_setMem]; change { MachineRegs.ofState s with x0 := 0#64 } = _; rw [hrb])
    rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl

/-- `SYS_rt_sigprocmask` (`135`) query with `set = 0` and writable 8-byte `oldset` (`oldset ≠ 0`),
    without requiring `sigMaskOwn` or `sigPendingOwn`. -/
theorem step_sys_rt_sigprocmask_query_old_raw {pc : BitVec 64} {rb : MachineRegs}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_RT_SIGPROCMASK)
    (hset : rb.x1 = 0#64)
    (hold_ne : rb.x2 ≠ 0#64)
    (hsz : rb.x3 = 8#64) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragPtsToUninit rb.x2 8))
      iprop(∃ mask : BitVec 64,
        ownFrag (fragRegs { rb with x0 := 0#64 }) ∗
        ownFrag (fragPtsTo rb.x2 (.own 1) (leBytes64 mask))) := by
  refine rawStepAt4_of_frag_va_sig (b := fragRegs rb ⊙ fragPtsToUninit rb.x2 8)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hva hsig hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := fragPtsToUninit rb.x2 8) hrel_b
  obtain ⟨_, hcw8⟩ := canWrite_of_fragPtsToUninit (bf := fragRegs rb) (rel_perm (by ac_rfl) hrel_b)
  have hva_le2 : rb.x2.toNat + 8 ≤ USER_VA_LIMIT := va_bound_of_canWrite hva (by decide) (by decide) hcw8
  have hlim_u64 : USER_VA_LIMIT ≤ 2 ^ 64 := by decide
  have hbound2 : decide (rb.x2.toNat + 8 ≤ 2 ^ 64) = true := decide_eq_true (by omega)
  let sOut := ((s.setMem (s.mem.writeBytes rb.x2 (leBytes64 s.sigMask))).writeReg64 Reg.x0 0#64).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execRtSigprocmask s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execRtSigprocmask s
      rw [readReg64_x8 hrb, hnr]; rfl
    rw [hd]; unfold execRtSigprocmask
    rw [readReg64_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, hset, hsz]
    dsimp only
    have hold_beq : (rb.x2 == 0#64) = false := beq_eq_false_iff_ne.mpr hold_ne
    have hpend : sOut.sigPending &&& ~~~sOut.sigMask = 0#64 := hsig.1
    rw [hbound2]
    simp [hold_beq, hcw8, sOut, hpend]
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a hfr; rw [hstd]; exact writeBytes_preserves_frozen (by simp [leBytes64]; exact hcw8) a hfr
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  dsimp only; rw [heval]
  refine ⟨hrun, by simp [sOut, CpuState.setMem, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := 0#64 } ⊙ fragPtsTo rb.x2 (.own 1) (leBytes64 s.sigMask),
    fun bf hrel => ?_,
    by simp only [ownFrag_op]; exact Iris.BI.exists_intro_trans s.sigMask .rfl⟩
  have hperm_in :
      (fragRegs rb ⊙ fragPtsToUninit rb.x2 8) ⊙ bf =
      fragPtsToUninit rb.x2 (leBytes64 s.sigMask).length ⊙ fragRegs rb ⊙ bf := by
    simp [leBytes64]; ac_rfl
  rw [hperm_in] at hrel
  have hmem_upd := machineRelProp_setMem_writeBytes_uninit hrel
  rw [show (fragRegs { rb with x0 := 0#64 } ⊙ fragPtsTo rb.x2 (.own 1) (leBytes64 s.sigMask)) ⊙ bf =
      fragRegs { rb with x0 := 0#64 } ⊙ fragPtsTo rb.x2 (.own 1) (leBytes64 s.sigMask) ⊙ bf by ac_rfl]
  exact upd_regs (rel_perm (by ac_rfl) hmem_upd)
    (by dsimp only [sOut]; rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64,
            MachineRegs.ofState_setMem, hrb]; rfl)
    rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl

/-- `SYS_rt_sigprocmask` (`135`) query with `set = 0`, `sigMaskOwn mask`, and writable 8-byte `oldset`. -/
theorem step_sys_rt_sigprocmask_query_old_own_raw {pc : BitVec 64} {rb : MachineRegs}
    {mask : BitVec 64}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_RT_SIGPROCMASK)
    (hset : rb.x1 = 0#64)
    (hold_ne : rb.x2 ≠ 0#64)
    (hsz : rb.x3 = 8#64) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragSigMask mask) ∗ ownFrag (fragPtsToUninit rb.x2 8))
      iprop(ownFrag (fragRegs { rb with x0 := 0#64 }) ∗ ownFrag (fragSigMask mask) ∗
            ownFrag (fragPtsTo rb.x2 (.own 1) (leBytes64 mask))) := by
  refine rawStepAt4_of_frag_va_sig
    (b := fragRegs rb ⊙ fragSigMask mask ⊙ fragPtsToUninit rb.x2 8)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hva hsig hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := fragSigMask mask ⊙ fragPtsToUninit rb.x2 8) hrel_b
  have hmask := mask_of_fragSigMask (bf := fragRegs rb ⊙ fragPtsToUninit rb.x2 8) (rel_perm (by ac_rfl) hrel_b)
  obtain ⟨_, hcw8⟩ := canWrite_of_fragPtsToUninit (bf := fragRegs rb ⊙ fragSigMask mask) (rel_perm (by ac_rfl) hrel_b)
  have hva_le2 : rb.x2.toNat + 8 ≤ USER_VA_LIMIT := va_bound_of_canWrite hva (by decide) (by decide) hcw8
  have hlim_u64 : USER_VA_LIMIT ≤ 2 ^ 64 := by decide
  have hbound2 : decide (rb.x2.toNat + 8 ≤ 2 ^ 64) = true := decide_eq_true (by omega)
  let sOut := ((s.setMem (s.mem.writeBytes rb.x2 (leBytes64 mask))).writeReg64 Reg.x0 0#64).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execRtSigprocmask s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execRtSigprocmask s
      rw [readReg64_x8 hrb, hnr]; rfl
    rw [hd]; unfold execRtSigprocmask
    rw [readReg64_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, hset, hsz]
    dsimp only
    have hold_beq : (rb.x2 == 0#64) = false := beq_eq_false_iff_ne.mpr hold_ne
    have hpend : sOut.sigPending &&& ~~~sOut.sigMask = 0#64 := hsig.1
    rw [hbound2, hmask]
    simp [hold_beq, hcw8, sOut, hpend]
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a hfr; rw [hstd]; exact writeBytes_preserves_frozen (by simp [leBytes64]; exact hcw8) a hfr
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  dsimp only; rw [heval]
  refine ⟨hrun, by simp [sOut, CpuState.setMem, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := 0#64 } ⊙ fragSigMask mask ⊙ fragPtsTo rb.x2 (.own 1) (leBytes64 mask),
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  have hperm_in :
      (fragRegs rb ⊙ fragSigMask mask ⊙ fragPtsToUninit rb.x2 8) ⊙ bf =
      fragPtsToUninit rb.x2 (leBytes64 mask).length ⊙ (fragRegs rb ⊙ fragSigMask mask ⊙ bf) := by
    simp [leBytes64]; ac_rfl
  rw [hperm_in] at hrel
  have hmem_upd := machineRelProp_setMem_writeBytes_uninit hrel
  rw [show (fragRegs { rb with x0 := 0#64 } ⊙ fragSigMask mask ⊙ fragPtsTo rb.x2 (.own 1) (leBytes64 mask)) ⊙ bf =
      fragRegs { rb with x0 := 0#64 } ⊙ (fragSigMask mask ⊙ fragPtsTo rb.x2 (.own 1) (leBytes64 mask) ⊙ bf) by ac_rfl]
  exact upd_regs (rel_perm (by ac_rfl) hmem_upd)
    (by dsimp only [sOut]; rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64,
            MachineRegs.ofState_setMem, hrb]; rfl)
    rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl

/-- `SYS_rt_sigprocmask` (`135`) mask update (`set ≠ 0`, `oldset = 0`, `sigsetsize = 8`) when no
    pending signal becomes deliverable (`(pend &&& ~~~newMask) = 0#64`). -/
theorem step_sys_rt_sigprocmask_set_mask_raw {pc : BitVec 64} {rb : MachineRegs}
    {mask pend : BitVec 64} {dq : Iris.DFrac} {setBs : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_RT_SIGPROCMASK)
    (hhow : ValidRtSigprocmaskHow (rb.x0.truncate 32))
    (hset_ne : rb.x1 ≠ 0#64)
    (hset_len : setBs.length = 8)
    (hold : rb.x2 = 0#64)
    (hsz : rb.x3 = 8#64)
    (hnodeliv : (pend &&& ~~~evalRtSigprocmaskUpdate (rb.x0.truncate 32) mask setBs) = 0#64 := by
      first | simp | decide | assumption) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragSigMask mask) ∗
            ownFrag (fragSigPending pend) ∗ ownFrag (fragPtsTo rb.x1 dq setBs))
      iprop(ownFrag (fragRegs { rb with x0 := 0#64 }) ∗
            ownFrag (fragSigMask (evalRtSigprocmaskUpdate (rb.x0.truncate 32) mask setBs)) ∗
            ownFrag (fragSigPending pend) ∗
            ownFrag (fragPtsTo rb.x1 dq setBs)) := by
  refine rawStepAt4_of_frag_va
    (b := fragRegs rb ⊙ fragSigMask mask ⊙ fragSigPending pend ⊙ fragPtsTo rb.x1 dq setBs)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hva hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs
    (bf := fragSigMask mask ⊙ fragSigPending pend ⊙ fragPtsTo rb.x1 dq setBs) hrel_b
  have hmask := mask_of_fragSigMask
    (bf := fragRegs rb ⊙ fragSigPending pend ⊙ fragPtsTo rb.x1 dq setBs) (rel_perm (by ac_rfl) hrel_b)
  have hpend := pend_of_fragSigPending
    (bf := fragRegs rb ⊙ fragSigMask mask ⊙ fragPtsTo rb.x1 dq setBs) (rel_perm (by ac_rfl) hrel_b)
  obtain ⟨_, hcanRead, _, hr8⟩ := canRead_and_readBytes_of_fragPtsTo
    (bf := fragRegs rb ⊙ fragSigMask mask ⊙ fragSigPending pend) (rel_perm (by ac_rfl) hrel_b)
  have hcr8 : s.mem.canRead rb.x1 8 = true := by rwa [← hset_len]
  have hallR : s.mem.allPerm (·.r) rb.x1 8 = true := (Bool.and_eq_true _ _).mp hcr8 |>.1
  have hva_le1 : rb.x1.toNat + 8 ≤ USER_VA_LIMIT := va_bound_of_canRead hva (by decide) (by decide) hcr8
  have hlim_u64 : USER_VA_LIMIT ≤ 2 ^ 64 := by decide
  have hbound1 : decide (rb.x1.toNat + 8 ≤ 2 ^ 64) = true := decide_eq_true (by omega)
  have hr64 : s.mem.read64 rb.x1 = word64OfBytesLE setBs 0 := by
    simpa using mem_read64_at_local s.mem rb.x1 setBs hr8 (off := 0) (by omega)
  let newMask := evalRtSigprocmaskUpdate (rb.x0.truncate 32) mask setBs
  let s1 := s.setSigMask newMask
  let sOut := (s1.writeReg64 Reg.x0 0#64).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execRtSigprocmask s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execRtSigprocmask s
      rw [readReg64_x8 hrb, hnr]; rfl
    rw [hd]; unfold execRtSigprocmask
    rw [readReg32_x0 hrb, readReg64_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, hold, hsz]
    dsimp only
    have hset_bne : (rb.x1 != 0#64) = true := bne_iff_ne.mpr hset_ne
    have hset_beq : (rb.x1 == 0#64) = false := beq_eq_false_iff_ne.mpr hset_ne
    have hhow_guard : (rb.x0.truncate 32 != 0#32 && rb.x0.truncate 32 != 1#32 &&
        rb.x0.truncate 32 != 2#32) = false := by
      rcases hhow with hh | hh | hh <;> simp [hh]
    have hnm_eq : ((if rb.x0.truncate 32 == 0#32 then mask ||| word64OfBytesLE setBs 0
        else if rb.x0.truncate 32 == 1#32 then mask &&& ~~~word64OfBytesLE setBs 0
        else word64OfBytesLE setBs 0) &&& ~~~SIG_UNBLOCKABLE_MASK) = newMask := rfl
    rw [hbound1, hr64, hmask]
    simp only [bne_self_eq_false, Bool.false_eq_true, ↓reduceIte, hset_bne,
      Bool.not_true, Bool.and_false, hallR, hcr8, hhow_guard, hset_beq, hnm_eq, beq_self_eq_true]
    change (if (sOut.sigPending &&& ~~~sOut.sigMask == 0#64) = true then sOut else _) = sOut
    have hsp_eq : sOut.sigPending = pend := hpend
    have hsm_eq : sOut.sigMask = newMask := rfl
    rw [hsp_eq, hsm_eq, hnodeliv]; rfl
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a _; rw [hstd]; rfl
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  dsimp only; rw [heval]
  refine ⟨hrun, by simp [sOut, s1, CpuState.setSigMask, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := 0#64 } ⊙ fragSigMask newMask ⊙ fragSigPending pend ⊙ fragPtsTo rb.x1 dq setBs,
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  have hs1 := machineRelProp_update_sigMask (s' := s1) (mask' := newMask)
    (rel_perm (by ac_rfl) hrel : MachineRelProp s
      (fragSigMask mask ⊙ (fragRegs rb ⊙ fragSigPending pend ⊙ fragPtsTo rb.x1 dq setBs ⊙ bf))) rfl
  rw [show (fragRegs { rb with x0 := 0#64 } ⊙ fragSigMask newMask ⊙ fragSigPending pend ⊙ fragPtsTo rb.x1 dq setBs) ⊙ bf =
      fragRegs { rb with x0 := 0#64 } ⊙ (fragSigMask newMask ⊙ fragSigPending pend ⊙ fragPtsTo rb.x1 dq setBs ⊙ bf) by ac_rfl]
  exact upd_regs (rel_perm (by ac_rfl) hs1)
    (by dsimp only [sOut, s1]; rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64,
            ofState_setSigMask, hrb]; rfl)
    rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl

/-- `SYS_rt_sigprocmask` (`135`) mask update (`set ≠ 0`, `oldset ≠ 0`, `ptsToUninit rb.x2 8`,
    `sigsetsize = 8`) when no pending signal becomes deliverable (`(pend &&& ~~~newMask) = 0#64`),
    writing `leBytes64 mask` to `rb.x2` and updating `sigMaskOwn`. -/
theorem step_sys_rt_sigprocmask_set_mask_old_raw {pc : BitVec 64} {rb : MachineRegs}
    {mask pend : BitVec 64} {dq : Iris.DFrac} {setBs : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_RT_SIGPROCMASK)
    (hhow : ValidRtSigprocmaskHow (rb.x0.truncate 32))
    (hset_ne : rb.x1 ≠ 0#64)
    (hset_len : setBs.length = 8)
    (hold_ne : rb.x2 ≠ 0#64)
    (hsz : rb.x3 = 8#64)
    (hnodeliv : (pend &&& ~~~evalRtSigprocmaskUpdate (rb.x0.truncate 32) mask setBs) = 0#64 := by
      first | simp | decide | assumption) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragSigMask mask) ∗
            ownFrag (fragSigPending pend) ∗ ownFrag (fragPtsTo rb.x1 dq setBs) ∗
            ownFrag (fragPtsToUninit rb.x2 8))
      iprop(ownFrag (fragRegs { rb with x0 := 0#64 }) ∗
            ownFrag (fragSigMask (evalRtSigprocmaskUpdate (rb.x0.truncate 32) mask setBs)) ∗
            ownFrag (fragSigPending pend) ∗
            ownFrag (fragPtsTo rb.x1 dq setBs) ∗
            ownFrag (fragPtsTo rb.x2 (.own 1) (leBytes64 mask))) := by
  refine rawStepAt4_of_frag_va
    (b := fragRegs rb ⊙ fragSigMask mask ⊙ fragSigPending pend ⊙ fragPtsTo rb.x1 dq setBs ⊙
          fragPtsToUninit rb.x2 8)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hva hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs
    (bf := fragSigMask mask ⊙ fragSigPending pend ⊙ fragPtsTo rb.x1 dq setBs ⊙ fragPtsToUninit rb.x2 8) hrel_b
  have hmask := mask_of_fragSigMask
    (bf := fragRegs rb ⊙ fragSigPending pend ⊙ fragPtsTo rb.x1 dq setBs ⊙ fragPtsToUninit rb.x2 8)
    (rel_perm (by ac_rfl) hrel_b)
  have hpend := pend_of_fragSigPending
    (bf := fragRegs rb ⊙ fragSigMask mask ⊙ fragPtsTo rb.x1 dq setBs ⊙ fragPtsToUninit rb.x2 8)
    (rel_perm (by ac_rfl) hrel_b)
  obtain ⟨_, hcanRead, _, hr8⟩ := canRead_and_readBytes_of_fragPtsTo
    (bf := fragRegs rb ⊙ fragSigMask mask ⊙ fragSigPending pend ⊙ fragPtsToUninit rb.x2 8)
    (rel_perm (by ac_rfl) hrel_b)
  obtain ⟨_, hcw8⟩ := canWrite_of_fragPtsToUninit
    (bf := fragRegs rb ⊙ fragSigMask mask ⊙ fragSigPending pend ⊙ fragPtsTo rb.x1 dq setBs)
    (rel_perm (by ac_rfl) hrel_b)
  have hcr8 : s.mem.canRead rb.x1 8 = true := by rwa [← hset_len]
  have hallR : s.mem.allPerm (·.r) rb.x1 8 = true := (Bool.and_eq_true _ _).mp hcr8 |>.1
  have hva_le1 : rb.x1.toNat + 8 ≤ USER_VA_LIMIT := va_bound_of_canRead hva (by decide) (by decide) hcr8
  have hva_le2 : rb.x2.toNat + 8 ≤ USER_VA_LIMIT := va_bound_of_canWrite hva (by decide) (by decide) hcw8
  have hlim_u64 : USER_VA_LIMIT ≤ 2 ^ 64 := by decide
  have hbound1 : decide (rb.x1.toNat + 8 ≤ 2 ^ 64) = true := decide_eq_true (by omega)
  have hbound2 : decide (rb.x2.toNat + 8 ≤ 2 ^ 64) = true := decide_eq_true (by omega)
  have hr64 : s.mem.read64 rb.x1 = word64OfBytesLE setBs 0 := by
    simpa using mem_read64_at_local s.mem rb.x1 setBs hr8 (off := 0) (by omega)
  let newMask := evalRtSigprocmaskUpdate (rb.x0.truncate 32) mask setBs
  let s1 := s.setSigMask newMask
  let sOut := ((s1.setMem (s.mem.writeBytes rb.x2 (leBytes64 mask))).writeReg64 Reg.x0 0#64).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execRtSigprocmask s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execRtSigprocmask s
      rw [readReg64_x8 hrb, hnr]; rfl
    rw [hd]; unfold execRtSigprocmask
    rw [readReg32_x0 hrb, readReg64_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, hsz]
    dsimp only
    have hset_bne : (rb.x1 != 0#64) = true := bne_iff_ne.mpr hset_ne
    have hset_beq : (rb.x1 == 0#64) = false := beq_eq_false_iff_ne.mpr hset_ne
    have hold_beq : (rb.x2 == 0#64) = false := beq_eq_false_iff_ne.mpr hold_ne
    have hhow_guard : (rb.x0.truncate 32 != 0#32 && rb.x0.truncate 32 != 1#32 &&
        rb.x0.truncate 32 != 2#32) = false := by
      rcases hhow with hh | hh | hh <;> simp [hh]
    have hnm_eq : ((if rb.x0.truncate 32 == 0#32 then mask ||| word64OfBytesLE setBs 0
        else if rb.x0.truncate 32 == 1#32 then mask &&& ~~~word64OfBytesLE setBs 0
        else word64OfBytesLE setBs 0) &&& ~~~SIG_UNBLOCKABLE_MASK) = newMask := rfl
    have hmem_s1 : (s.setSigMask newMask).mem = s.mem := rfl
    rw [hbound1, hbound2, hr64, hmask]
    simp only [bne_self_eq_false, Bool.false_eq_true, ↓reduceIte, hset_bne,
      Bool.not_true, Bool.and_false, Bool.or_false, hallR, hcr8, hhow_guard, hset_beq,
      hold_beq, hnm_eq, hmem_s1, hcw8]
    change (if (sOut.sigPending &&& ~~~sOut.sigMask == 0#64) = true then sOut else _) = sOut
    have hsp_eq : sOut.sigPending = pend := hpend
    have hsm_eq : sOut.sigMask = newMask := rfl
    rw [hsp_eq, hsm_eq, hnodeliv]; rfl
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a hfr; rw [hstd]; exact writeBytes_preserves_frozen (by simp [leBytes64]; exact hcw8) a hfr
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  dsimp only; rw [heval]
  refine ⟨hrun, by simp [sOut, s1, CpuState.setSigMask, CpuState.setMem, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := 0#64 } ⊙ fragSigMask newMask ⊙ fragSigPending pend ⊙
      fragPtsTo rb.x1 dq setBs ⊙ fragPtsTo rb.x2 (.own 1) (leBytes64 mask),
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  have hs1 := machineRelProp_update_sigMask (s' := s1) (mask' := newMask)
    (rel_perm (by ac_rfl) hrel : MachineRelProp s
      (fragSigMask mask ⊙ (fragRegs rb ⊙ fragSigPending pend ⊙ fragPtsTo rb.x1 dq setBs ⊙ fragPtsToUninit rb.x2 8 ⊙ bf))) rfl
  have hp_uninit :
      fragSigMask newMask ⊙ (fragRegs rb ⊙ fragSigPending pend ⊙ fragPtsTo rb.x1 dq setBs ⊙ fragPtsToUninit rb.x2 8 ⊙ bf) =
      fragPtsToUninit rb.x2 (leBytes64 mask).length ⊙
        (fragRegs rb ⊙ fragSigMask newMask ⊙ fragSigPending pend ⊙ fragPtsTo rb.x1 dq setBs ⊙ bf) := by
    simp [leBytes64]; ac_rfl
  rw [hp_uninit] at hs1
  have hmem_upd := machineRelProp_setMem_writeBytes_uninit hs1
  have hs1_mem : s1.mem = s.mem := rfl
  rw [hs1_mem] at hmem_upd
  rw [show (fragRegs { rb with x0 := 0#64 } ⊙ fragSigMask newMask ⊙ fragSigPending pend ⊙
        fragPtsTo rb.x1 dq setBs ⊙ fragPtsTo rb.x2 (.own 1) (leBytes64 mask)) ⊙ bf =
      fragRegs { rb with x0 := 0#64 } ⊙
        (fragSigMask newMask ⊙ fragSigPending pend ⊙ fragPtsTo rb.x1 dq setBs ⊙
          fragPtsTo rb.x2 (.own 1) (leBytes64 mask) ⊙ bf) by ac_rfl]
  exact upd_regs (rel_perm (by ac_rfl) hmem_upd)
    (by dsimp only [sOut, s1]; rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64,
            MachineRegs.ofState_setMem, ofState_setSigMask, hrb]; rfl)
    rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl

private theorem sigabrt_bit_5 : SIGABRT_BIT[5] = true := by decide

private theorem sig_unblockable_bit_5 : SIG_UNBLOCKABLE_MASK[5] = false := by decide

/-- `SYS_rt_sigprocmask` (`135`) `SIG_UNBLOCK` (`how = 1#32`, `set ≠ 0`, `oldset = 0`) of a mask
    that does not clear `SIGABRT_BIT` (`(word64OfBytesLE setBs 0 &&& SIGABRT_BIT) = 0#64`):
    updates `sigMaskOwn` without requiring `sigPendingOwn` (via `SigStateInv`). -/
theorem step_sys_rt_sigprocmask_unblock_nonabrt_raw {pc : BitVec 64} {rb : MachineRegs}
    {mask : BitVec 64} {dq : Iris.DFrac} {setBs : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_RT_SIGPROCMASK)
    (hhow : rb.x0.truncate 32 = 1#32)
    (hset_ne : rb.x1 ≠ 0#64)
    (hset_len : setBs.length = 8)
    (hold : rb.x2 = 0#64)
    (hsz : rb.x3 = 8#64)
    (hnoabrt : (word64OfBytesLE setBs 0 &&& SIGABRT_BIT) = 0#64 := by decide) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragSigMask mask) ∗ ownFrag (fragPtsTo rb.x1 dq setBs))
      iprop(ownFrag (fragRegs { rb with x0 := 0#64 }) ∗
            ownFrag (fragSigMask ((mask &&& ~~~word64OfBytesLE setBs 0) &&& ~~~SIG_UNBLOCKABLE_MASK)) ∗
            ownFrag (fragPtsTo rb.x1 dq setBs)) := by
  refine rawStepAt4_of_frag_va_sig
    (b := fragRegs rb ⊙ fragSigMask mask ⊙ fragPtsTo rb.x1 dq setBs)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hva hsig hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := fragSigMask mask ⊙ fragPtsTo rb.x1 dq setBs) hrel_b
  have hmask := mask_of_fragSigMask (bf := fragRegs rb ⊙ fragPtsTo rb.x1 dq setBs) (rel_perm (by ac_rfl) hrel_b)
  obtain ⟨_, hcanRead, _, hr8⟩ := canRead_and_readBytes_of_fragPtsTo
    (bf := fragRegs rb ⊙ fragSigMask mask) (rel_perm (by ac_rfl) hrel_b)
  have hcr8 : s.mem.canRead rb.x1 8 = true := by rwa [← hset_len]
  have hallR : s.mem.allPerm (·.r) rb.x1 8 = true := (Bool.and_eq_true _ _).mp hcr8 |>.1
  have hva_le1 : rb.x1.toNat + 8 ≤ USER_VA_LIMIT := va_bound_of_canRead hva (by decide) (by decide) hcr8
  have hlim_u64 : USER_VA_LIMIT ≤ 2 ^ 64 := by decide
  have hbound1 : decide (rb.x1.toNat + 8 ≤ 2 ^ 64) = true := decide_eq_true (by omega)
  have hr64 : s.mem.read64 rb.x1 = word64OfBytesLE setBs 0 := by
    simpa using mem_read64_at_local s.mem rb.x1 setBs hr8 (off := 0) (by omega)
  let newMask := (mask &&& ~~~word64OfBytesLE setBs 0) &&& ~~~SIG_UNBLOCKABLE_MASK
  have hdeliv0 : s.sigPending &&& ~~~newMask = 0#64 := by
    apply BitVec.eq_of_getElem_eq; intro i hi
    have h1 := congrArg (·[i]) hsig.1
    have h2 := congrArg (·[i]) hsig.2
    simp only [hmask, BitVec.getElem_and, BitVec.getElem_not, BitVec.getElem_zero] at h1 h2 ⊢
    by_cases hi5 : i = 5
    · subst hi5
      have hw5 := congrArg (·[5]) hnoabrt
      simp only [BitVec.getElem_and, BitVec.getElem_zero, sigabrt_bit_5, Bool.and_true] at hw5
      simpa [newMask, hw5, sig_unblockable_bit_5] using h1
    · have habrt : SIGABRT_BIT[i] = false := by clear h1 h2; revert i hi hi5; decide
      simp [habrt] at h2
      simp [h2]
  let s1 := s.setSigMask newMask
  let sOut := (s1.writeReg64 Reg.x0 0#64).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execRtSigprocmask s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execRtSigprocmask s
      rw [readReg64_x8 hrb, hnr]; rfl
    rw [hd]; unfold execRtSigprocmask
    rw [readReg32_x0 hrb, readReg64_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, hhow, hold, hsz]
    dsimp only
    have hset_bne : (rb.x1 != 0#64) = true := bne_iff_ne.mpr hset_ne
    have hset_beq : (rb.x1 == 0#64) = false := beq_eq_false_iff_ne.mpr hset_ne
    rw [hbound1, hr64, hmask]
    simp only [bne_self_eq_false, Bool.false_eq_true, ↓reduceIte, hset_bne,
      Bool.not_true, Bool.and_false, hallR, hcr8, hset_beq, beq_self_eq_true,
      show (1#32 == 0#32) = false from rfl]
    change (if (sOut.sigPending &&& ~~~sOut.sigMask == 0#64) = true then sOut else _) = sOut
    have hsp_eq : sOut.sigPending = s.sigPending := rfl
    have hsm_eq : sOut.sigMask = newMask := rfl
    rw [hsp_eq, hsm_eq, hdeliv0]; rfl
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a _; rw [hstd]; rfl
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  dsimp only; rw [heval]
  refine ⟨hrun, by simp [sOut, s1, CpuState.setSigMask, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := 0#64 } ⊙ fragSigMask newMask ⊙ fragPtsTo rb.x1 dq setBs,
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  have hs1 := machineRelProp_update_sigMask (s' := s1) (mask' := newMask)
    (rel_perm (by ac_rfl) hrel : MachineRelProp s
      (fragSigMask mask ⊙ (fragRegs rb ⊙ fragPtsTo rb.x1 dq setBs ⊙ bf))) rfl
  rw [show (fragRegs { rb with x0 := 0#64 } ⊙ fragSigMask newMask ⊙ fragPtsTo rb.x1 dq setBs) ⊙ bf =
      fragRegs { rb with x0 := 0#64 } ⊙ (fragSigMask newMask ⊙ fragPtsTo rb.x1 dq setBs ⊙ bf) by ac_rfl]
  exact upd_regs (rel_perm (by ac_rfl) hs1)
    (by dsimp only [sOut, s1]; rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64,
            ofState_setSigMask, hrb]; rfl)
    rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl

private theorem readReg32_x2_sig {s : State} {rb : MachineRegs} (h : MachineRegs.ofState s = rb) :
    s.readReg32 Reg.x2 = rb.x2.truncate 32 := by
  change (s.readReg64 Reg.x2).truncate 32 = _; rw [readReg64_x2 h]

/-- `SYS_tkill` (`130`) sending `SIGABRT` (`6`) to `tid = 1` while `SIGABRT` has `SIG_DFL`
    disposition and is blocked (`(mask &&& SIGABRT_BIT) ≠ 0#64`): queues `SIGABRT_BIT` in
    `sigPendingOwn`, returns `0#64` in `x0`, and advances PC by 4. -/
theorem step_sys_tkill_sigabrt_blocked_raw {pc : BitVec 64} {rb : MachineRegs}
    {acts : BitVec 32 → SigAction} {mask pend : BitVec 64}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_TKILL)
    (htid : rb.x0.truncate 32 = 1#32)
    (hsig : rb.x1.truncate 32 = LINUX_SIGABRT)
    (_hdfl : (acts LINUX_SIGABRT).handler = SIG_DFL)
    (hblk : (mask &&& SIGABRT_BIT) ≠ 0#64) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragSigActions acts) ∗
            ownFrag (fragSigMask mask) ∗ ownFrag (fragSigPending pend))
      iprop(ownFrag (fragRegs { rb with x0 := 0#64 }) ∗ ownFrag (fragSigActions acts) ∗
            ownFrag (fragSigMask mask) ∗ ownFrag (fragSigPending (pend ||| SIGABRT_BIT))) := by
  refine rawStepAt4_of_frag
    (b := fragRegs rb ⊙ fragSigActions acts ⊙ fragSigMask mask ⊙ fragSigPending pend)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs
    (bf := fragSigActions acts ⊙ fragSigMask mask ⊙ fragSigPending pend) hrel_b
  have hmask := mask_of_fragSigMask
    (bf := fragRegs rb ⊙ fragSigActions acts ⊙ fragSigPending pend) (rel_perm (by ac_rfl) hrel_b)
  have hpend := pend_of_fragSigPending
    (bf := fragRegs rb ⊙ fragSigActions acts ⊙ fragSigMask mask) (rel_perm (by ac_rfl) hrel_b)
  let s1 := s.setSigPending (pend ||| SIGABRT_BIT)
  let sOut := (s1.writeReg64 Reg.x0 0#64).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execTkill s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execTkill s
      rw [readReg64_x8 hrb, hnr]; rfl
    rw [hd]; unfold execTkill
    rw [readReg32_x0 hrb, readReg32_x1 hrb, htid, hsig]
    dsimp only
    have hblk_t : (mask &&& SIGABRT_MASK != 0#64) = true := bne_iff_ne.mpr hblk
    rw [hmask, hpend, hblk_t]; rfl
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a _; rw [hstd]; rfl
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  dsimp only; rw [heval]
  refine ⟨hrun, by simp [sOut, s1, CpuState.setSigPending, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := 0#64 } ⊙ fragSigActions acts ⊙ fragSigMask mask ⊙
      fragSigPending (pend ||| SIGABRT_BIT),
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  have hs1 := machineRelProp_update_sigPending (s' := s1) (pend' := pend ||| SIGABRT_BIT)
    (rel_perm (by ac_rfl) hrel : MachineRelProp s
      (fragSigPending pend ⊙ (fragRegs rb ⊙ fragSigActions acts ⊙ fragSigMask mask ⊙ bf))) rfl
  rw [show (fragRegs { rb with x0 := 0#64 } ⊙ fragSigActions acts ⊙ fragSigMask mask ⊙
        fragSigPending (pend ||| SIGABRT_BIT)) ⊙ bf =
      fragRegs { rb with x0 := 0#64 } ⊙
        (fragSigActions acts ⊙ fragSigMask mask ⊙ fragSigPending (pend ||| SIGABRT_BIT) ⊙ bf) by ac_rfl]
  exact upd_regs (rel_perm (by ac_rfl) hs1)
    (by dsimp only [sOut, s1]; rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64,
            ofState_setSigPending, hrb]; rfl)
    rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl

/-- `SYS_tgkill` (`131`) sending `SIGABRT` (`6`) to `(tgid, tid) = (1, 1)` while `SIGABRT` has
    `SIG_DFL` disposition and is blocked (`(mask &&& SIGABRT_BIT) ≠ 0#64`). -/
theorem step_sys_tgkill_sigabrt_blocked_raw {pc : BitVec 64} {rb : MachineRegs}
    {acts : BitVec 32 → SigAction} {mask pend : BitVec 64}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_TGKILL)
    (htgid : rb.x0.truncate 32 = 1#32)
    (htid : rb.x1.truncate 32 = 1#32)
    (hsig : rb.x2.truncate 32 = LINUX_SIGABRT)
    (_hdfl : (acts LINUX_SIGABRT).handler = SIG_DFL)
    (hblk : (mask &&& SIGABRT_BIT) ≠ 0#64) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragSigActions acts) ∗
            ownFrag (fragSigMask mask) ∗ ownFrag (fragSigPending pend))
      iprop(ownFrag (fragRegs { rb with x0 := 0#64 }) ∗ ownFrag (fragSigActions acts) ∗
            ownFrag (fragSigMask mask) ∗ ownFrag (fragSigPending (pend ||| SIGABRT_BIT))) := by
  refine rawStepAt4_of_frag
    (b := fragRegs rb ⊙ fragSigActions acts ⊙ fragSigMask mask ⊙ fragSigPending pend)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs
    (bf := fragSigActions acts ⊙ fragSigMask mask ⊙ fragSigPending pend) hrel_b
  have hmask := mask_of_fragSigMask
    (bf := fragRegs rb ⊙ fragSigActions acts ⊙ fragSigPending pend) (rel_perm (by ac_rfl) hrel_b)
  have hpend := pend_of_fragSigPending
    (bf := fragRegs rb ⊙ fragSigActions acts ⊙ fragSigMask mask) (rel_perm (by ac_rfl) hrel_b)
  let s1 := s.setSigPending (pend ||| SIGABRT_BIT)
  let sOut := (s1.writeReg64 Reg.x0 0#64).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execTgkill s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execTgkill s
      rw [readReg64_x8 hrb, hnr]; rfl
    rw [hd]; unfold execTgkill
    rw [readReg32_x0 hrb, readReg32_x1 hrb, readReg32_x2_sig hrb, htgid, htid, hsig]
    dsimp only
    have hblk_t : (mask &&& SIGABRT_MASK != 0#64) = true := bne_iff_ne.mpr hblk
    rw [hmask, hpend, hblk_t]; rfl
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a _; rw [hstd]; rfl
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  dsimp only; rw [heval]
  refine ⟨hrun, by simp [sOut, s1, CpuState.setSigPending, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := 0#64 } ⊙ fragSigActions acts ⊙ fragSigMask mask ⊙
      fragSigPending (pend ||| SIGABRT_BIT),
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  have hs1 := machineRelProp_update_sigPending (s' := s1) (pend' := pend ||| SIGABRT_BIT)
    (rel_perm (by ac_rfl) hrel : MachineRelProp s
      (fragSigPending pend ⊙ (fragRegs rb ⊙ fragSigActions acts ⊙ fragSigMask mask ⊙ bf))) rfl
  rw [show (fragRegs { rb with x0 := 0#64 } ⊙ fragSigActions acts ⊙ fragSigMask mask ⊙
        fragSigPending (pend ||| SIGABRT_BIT)) ⊙ bf =
      fragRegs { rb with x0 := 0#64 } ⊙
        (fragSigActions acts ⊙ fragSigMask mask ⊙ fragSigPending (pend ||| SIGABRT_BIT) ⊙ bf) by ac_rfl]
  exact upd_regs (rel_perm (by ac_rfl) hs1)
    (by dsimp only [sOut, s1]; rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64,
            ofState_setSigPending, hrb]; rfl)
    rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl

end Carbon
