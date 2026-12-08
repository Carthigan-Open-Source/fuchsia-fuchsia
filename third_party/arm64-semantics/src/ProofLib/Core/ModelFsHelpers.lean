/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Core.ModelSyscalls
public import ProofLib.Core.ModelSyscallsPpoll
import ProofLib.Core.Model

/-!
# Shared `MachineRelProp`, Oracle, & VFS Frame-Update Helpers (`ProofLib.Core.ModelFsHelpers`)

- **Layer / Role**: Internal engine syscall model (`ProofLib:Proof`, imported **privately** by
  `ProofLib.Core.ModelOracleSyscalls`, `ProofLib.Core.ModelFileSyscalls`, and `ProofLib.Logic.Core`
  with zero `Iris` or `Model` leakage into public `ProofLib.Logic`).
- **Purpose**: Provides reusable `MachineRelProp` extraction and frame-update lemmas for
  `fragOracle`, `fragOracleIdx`, `fragFsEntries`, `fragFdOwn`, non-stdio `appendTrace`, and `svc #0`
  `Program.pureMem.evalInst` frozen-state preservation.
-/

set_option autoImplicit false

@[expose] public section

namespace Carbon

open Arm64 Arm64.Process

local infixr:65 " ⊙ " => Iris.CMRA.op

private local instance : Std.Associative (α := MachineFrag) Iris.CMRA.op :=
  ⟨fun _ _ _ => Iris.CMRA.assoc.symm⟩
private local instance : Std.Commutative (α := MachineFrag) Iris.CMRA.op :=
  ⟨fun _ _ => Iris.CMRA.comm⟩

theorem readReg32_x2 {s : State} {rb : MachineRegs} (h : MachineRegs.ofState s = rb) :
    s.readReg32 Reg.x2 = rb.x2.truncate 32 := by
  change (s.readReg64 Reg.x2).truncate 32 = _; rw [readReg64_x2 h]

theorem bupd_frame_left_raw_fs {P Q : Iris.UPred WorldUR} :
    iprop(P ∗ |==> Q) ⊢ |==> iprop(P ∗ Q) :=
  Iris.BI.sep_symm.trans (Iris.BIUpdate.frame_right.trans (Iris.BIUpdate.mono Iris.BI.sep_symm))

theorem rawStepAt4_bupd_pre {word : BitVec 32} {pc : BitVec 64}
    {P' P Q : Iris.UPred WorldUR}
    (hpre : P' ⊢ |==> P)
    (hstep : RawStepAt4 word pc P Q) :
    RawStepAt4 word pc P' Q := by
  obtain ⟨halign, inst, hdec, hs⟩ := hstep
  refine ⟨halign, inst, hdec, fun s hrun hpc => ?_⟩
  have h1 :
      iprop(StateInterp s ∗ ownFrag (fragCodeAt pc (leBytes32 word)) ∗ P') ⊢
        |==> iprop(StateInterp s ∗ ownFrag (fragCodeAt pc (leBytes32 word)) ∗ P) := by
    refine (Iris.BI.sep_mono .rfl
      ((Iris.BI.sep_mono .rfl hpre).trans bupd_frame_left_raw_fs)).trans ?_
    exact bupd_frame_left_raw_fs
  exact h1.trans ((Iris.BIUpdate.mono (hs s hrun hpc)).trans Iris.BIUpdate.trans)

theorem evalInst_svc_nomem {s sOut : State}
    (hstd : Syscall.standard s = sOut)
    (hmem : sOut.mem = s.mem)
    (htpidr : sOut.tpidrEl0 = s.tpidrEl0)
    (hsym : sOut.symtab = s.symtab) :
    Program.pureMem.evalInst (.system false 0#16) s = sOut := by
  change evalSvc Syscall.standard s = _
  rw [evalSvc_eq_of_preserves_frozen]
  · exact hstd
  · intro a _; rw [hstd, hmem]
  · rw [hstd, htpidr]
  · rw [hstd, hsym]

theorem evalInst_svc_writeBytes {s sOut : State} {ea : BitVec 64} {bs : List (BitVec 8)}
    (hstd : Syscall.standard s = sOut)
    (hcw : s.mem.canWrite ea bs.length = true)
    (hmem : sOut.mem = s.mem.writeBytes ea bs)
    (htpidr : sOut.tpidrEl0 = s.tpidrEl0)
    (hsym : sOut.symtab = s.symtab) :
    Program.pureMem.evalInst (.system false 0#16) s = sOut := by
  change evalSvc Syscall.standard s = _
  rw [evalSvc_eq_of_preserves_frozen]
  · exact hstd
  · intro a hfr; rw [hstd, hmem]; exact writeBytes_preserves_frozen hcw a hfr
  · rw [hstd, htpidr]
  · rw [hstd, hsym]

theorem oracle_of_fragOracle {s : State} {dq : Iris.DFrac} {o : Oracle} {bf : MachineFrag}
    (hrel : MachineRelProp s (fragOracle dq o ⊙ bf)) :
    s.oracle = o := by
  have hr : MachineRelProp s (fragOracle dq o) := machineRelProp_mono hrel ⟨bf, rfl⟩
  have hv : Iris.toAgree (⟨o⟩ : DiscreteVal Oracle) = Iris.toAgree ⟨s.oracle⟩ :=
    hr.2.2.2.2.2.2.2.2.2.2.2.2.2.2.2.2.2.1.2
  exact congrArg DiscreteVal.val (Iris.toAgree.inj (Iris.OFE.Dist.of_eq (n := 0) hv.symm))

theorem oracleIdx_of_fragOracleIdx {s : State} {lb : Nat} {bf : MachineFrag}
    (hrel : MachineRelProp s (fragOracleIdx lb ⊙ bf)) :
    lb ≤ s.oracleIdx := by
  have hr : MachineRelProp s (fragOracleIdx lb) := machineRelProp_mono hrel ⟨bf, rfl⟩
  exact hr.2.2.2.2.2.2.2.2.2.2.2.2.2.2.2.2.2.2.1

theorem machineRelProp_nextOracle_upd {s : State} {lb : Nat} {bf : MachineFrag}
    (hrel : MachineRelProp s (fragOracleIdx lb ⊙ bf)) :
    MachineRelProp s.nextOracle (fragOracleIdx (s.oracleIdx + 1) ⊙ bf) := by
  rcases hrel with ⟨hr_r, hr_tp, hr_d, hr_c, hr_v, hr_b, hr_p, hr_f, hr_fc, hr_si,
                    hr_so, hr_se, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi, hr_sm, hr_sp⟩
  obtain ⟨hbf_oi, _⟩ := exclOptRel_op_some_frame_none
    (show ExclOptRel (fun k => k ≤ s.oracleIdx) ((fragOracleIdx lb).oracleIdx • bf.oracleIdx)
      from hr_oi)
  refine ⟨hr_r, hr_tp, hr_d, hr_c, hr_v, hr_b, hr_p, hr_f, hr_fc, hr_si,
          hr_so, hr_se, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl, hr_or, ?_, hr_sm, hr_sp⟩
  change ExclOptRel (fun k => k ≤ s.oracleIdx + 1)
    ((fragOracleIdx (s.oracleIdx + 1)).oracleIdx • bf.oracleIdx)
  rw [hbf_oi]
  exact Nat.le_refl _

theorem entries_of_fragFsEntries {s : State} {dq : Iris.DFrac}
    {entries : FsPath → Option FsEntry} {bf : MachineFrag}
    (hrel : MachineRelProp s (fragFsEntries dq entries ⊙ bf)) :
    s.fs.entries = entries := by
  have hr : MachineRelProp s (fragFsEntries dq entries) := machineRelProp_mono hrel ⟨bf, rfl⟩
  have hv : Iris.toAgree (⟨entries⟩ : DiscreteVal (FsPath → Option FsEntry)) =
      Iris.toAgree ⟨s.fs.entries⟩ :=
    hr.2.2.2.2.2.2.2.2.2.2.2.2.1.2
  exact congrArg DiscreteVal.val (Iris.toAgree.inj (Iris.OFE.Dist.of_eq (n := 0) hv.symm))

theorem fdEntry_of_fragFdOwn {s : State} {fd : BitVec 64} {dq : Iris.DFrac}
    {desc : FdEntry} {bf : MachineFrag}
    (hne0 : fd ≠ 0#64)
    (hrel : MachineRelProp s (fragFdOwn fd dq desc ⊙ bf)) :
    s.fs.fds fd = some desc := by
  have hr : MachineRelProp s (fragFdOwn fd dq desc) := machineRelProp_mono hrel ⟨bf, rfl⟩
  have hbeq0 : (fd == 0#64) = false := beq_eq_false_iff_ne.mpr hne0
  have hf : (fragFdOwn fd dq desc).fds fd = some (dq, Iris.toAgree ⟨desc⟩) := by
    simp [fragFdOwn, hbeq0]
  obtain ⟨_, _, e0, he0, hs0⟩ := hr.2.2.2.2.2.2.2.1 fd _ hf
  have heq : (⟨desc⟩ : DiscreteVal FdEntry) = ⟨e0⟩ :=
    Iris.toAgree.inj (Iris.OFE.Dist.of_eq (n := 0) he0)
  cases heq; exact hs0

theorem machineRelProp_update_fdOwn {s : State} {fd : BitVec 64}
    {desc desc' : FdEntry} {bf : MachineFrag}
    (hne0 : fd ≠ 0#64)
    (hrel : MachineRelProp s (fragFdOwn fd (.own 1) desc ⊙ bf)) :
    MachineRelProp (s.setFs (s.fs.setFd fd (some desc'))) (fragFdOwn fd (.own 1) desc' ⊙ bf) := by
  have hsfd : s.fs.fds fd = some desc := fdEntry_of_fragFdOwn hne0 hrel
  have hbeq0 : (fd == 0#64) = false := beq_eq_false_iff_ne.mpr hne0
  have hfrag_fd : (fragFdOwn fd (.own 1) desc).fds fd = some (.own 1, Iris.toAgree ⟨desc⟩) := by
    simp [fragFdOwn, hbeq0]
  rcases hrel with ⟨hr_r, hr_tp, hr_d, hr_c, hr_v, hr_b, hr_p, hr_f, hr_fc, hr_si,
                    hr_so, hr_se, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
  have hbf_fd_none : bf.fds fd = none := by
    cases hbff : bf.fds fd with
    | none => rfl
    | some p2 =>
      rcases p2 with ⟨dq2, ag2⟩
      have hl : (fragFdOwn fd (.own 1) desc ⊙ bf).fds fd =
          some (Iris.DFrac.own 1 • dq2, Iris.CMRA.op (Iris.toAgree ⟨desc⟩) ag2) := by
        change (fragFdOwn fd (.own 1) desc).fds fd • bf.fds fd = _
        rw [hfrag_fd, hbff]; rfl
      obtain ⟨_, hdq_op, _⟩ := hr_f fd _ hl
      exact False.elim (Iris.DFrac.own_whole_exclusive.exclusive0_l dq2 hdq_op.validN)
  refine ⟨hr_r, hr_tp, hr_d, hr_c, hr_v, hr_b, hr_p, ?_, ?_, ?_,
          hr_so, hr_se, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
  · intro k x hk_x
    by_cases hk : k = fd
    · subst hk
      have hfrag_fd' : (fragFdOwn k (.own 1) desc').fds k = some (.own 1, Iris.toAgree ⟨desc'⟩) := by
        simp [fragFdOwn, hbeq0]
      change (fragFdOwn k (.own 1) desc').fds k • bf.fds k = some x at hk_x
      rw [hfrag_fd', hbf_fd_none] at hk_x
      injection hk_x with hx; subst hx
      exact ⟨hne0, Iris.DFrac.valid_own_one, desc', rfl, by simp [CpuState.fs, CpuState.setFs, FsState.setFd]⟩
    · have hprev : (fragFdOwn fd (.own 1) desc ⊙ bf).fds k = some x := by
        change (fragFdOwn fd (.own 1) desc').fds k • bf.fds k = some x at hk_x
        change (fragFdOwn fd (.own 1) desc).fds k • bf.fds k = some x
        simp [fragFdOwn, hne0, hk] at hk_x ⊢
        exact hk_x
      obtain ⟨hne0_k, hdq_x, e0, hag_x, hs0⟩ := hr_f k x hprev
      refine ⟨hne0_k, hdq_x, e0, hag_x, ?_⟩
      show (s.fs.setFd fd (some desc')).fds k = some e0
      simp [FsState.setFd, hk, hs0]
  · show (fragFdOwn fd (.own 1) desc' ⊙ bf).fdCredit.val ≤
        freeDynamicFds (s.fs.setFd fd (some desc'))
    have hcnt : freeDynamicFds (s.fs.setFd fd (some desc')) = freeDynamicFds s.fs := by
      unfold freeDynamicFds
      refine List.countP_congr fun i _ => ?_
      by_cases hi : BitVec.ofNat 64 (i + 3) = fd
      · simp [FsState.setFd, hi, hsfd]
      · simp [FsState.setFd, hi]
    rw [hcnt]; exact hr_fc
  · cases hbf_si : (fragFdOwn fd (.own 1) desc' ⊙ bf).stdin with
    | none => trivial
    | some v =>
      cases v with
      | invalid => exact False.elim (by change (fragFdOwn fd (.own 1) desc ⊙ bf).stdin = some .invalid at *; rw [hbf_si] at hr_si; exact hr_si)
      | excl dv =>
        have hsi0 : (fragFdOwn fd (.own 1) desc ⊙ bf).stdin = some (.excl dv) := hbf_si
        rw [hsi0] at hr_si
        obtain ⟨pos0, hfd0, hdrop0⟩ := hr_si
        refine ⟨pos0, ?_, hdrop0⟩
        show (s.fs.setFd fd (some desc')).fds 0#64 = some (stdioStdinFd pos0)
        simp [FsState.setFd, Ne.symm hne0, hfd0]

theorem machineRelProp_update_fsEntries {s : State}
    {entries entries' : FsPath → Option FsEntry} {bf : MachineFrag}
    (hrel : MachineRelProp s (fragFsEntries (.own 1) entries ⊙ bf)) :
    MachineRelProp (s.setFs { s.fs with entries := entries' })
      (fragFsEntries (.own 1) entries' ⊙ bf) := by
  rcases hrel with ⟨hr_r, hr_tp, hr_d, hr_c, hr_v, hr_b, hr_p, hr_f, hr_fc, hr_si,
                    hr_so, hr_se, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
  have hbf_fs_none : bf.fsEntries = none := by
    cases hbff : bf.fsEntries with
    | none => rfl
    | some p2 =>
      rcases p2 with ⟨dq2, ag2⟩
      have hl : (fragFsEntries (.own 1) entries ⊙ bf).fsEntries =
          some (Iris.DFrac.own 1 • dq2, Iris.CMRA.op (Iris.toAgree ⟨entries⟩) ag2) := by
        change (fragFsEntries (.own 1) entries).fsEntries • bf.fsEntries = _
        simp [fragFsEntries, hbff]; rfl
      rw [hl] at hr_fs
      exact False.elim (Iris.DFrac.own_whole_exclusive.exclusive0_l dq2 hr_fs.1.validN)
  refine ⟨hr_r, hr_tp, hr_d, hr_c, hr_v, hr_b, hr_p, hr_f, hr_fc, hr_si,
          hr_so, hr_se, ?_, hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
  change DfracAgreeOptRel entries' ((fragFsEntries (.own 1) entries').fsEntries • bf.fsEntries)
  rw [hbf_fs_none]
  exact ⟨Iris.DFrac.valid_own_one, rfl⟩

theorem machineRelProp_appendTrace_nonstdio {s : State} {evs : List TraceEvent} {f : MachineFrag}
    (hout : ProcessOutcome.traceStreamBytes .stdout evs = [])
    (herr : ProcessOutcome.traceStreamBytes .stderr evs = [])
    (hrel : MachineRelProp s f) :
    MachineRelProp (s.appendTrace evs) f := by
  rcases hrel with ⟨hr_r, hr_tp, hr_d, hr_c, hr_v, hr_b, hr_p, hr_f, hr_fc, hr_si,
                    hr_so, hr_se, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
  refine ⟨hr_r, hr_tp, hr_d, hr_c, hr_v, hr_b, hr_p, hr_f, hr_fc, hr_si,
          ?_, ?_, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
  · show ExclOptRel (fun r => ProcessOutcome.traceStreamBytes .stdout (s.trace ++ evs) = r) f.stdout
    rw [traceStreamBytes_append, hout, List.append_nil]
    exact hr_so
  · show ExclOptRel (fun r => ProcessOutcome.traceStreamBytes .stderr (s.trace ++ evs) = r) f.stderr
    rw [traceStreamBytes_append, herr, List.append_nil]
    exact hr_se

end Carbon
