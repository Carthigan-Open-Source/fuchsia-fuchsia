/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Core.SyscallFsDefs
public import ProofLib.Core.ModelFsHelpers
import ProofLib.Core.Model

/-!
# Raw Oracle, `fcntl`, `fstat`, & `lseek` Syscall Soundness (`ProofLib.Core.ModelOracleSyscalls`)

- **Layer / Role**: Internal engine syscall model (`ProofLib:Proof`, imported **privately** by
  `ProofLib.Logic.Core` with zero `Iris` or `Model` leakage into public `ProofLib.Logic`).
- **Purpose**: Proves `RawStepAt4` transition soundness against `Arm64.Program.pureMem.evalInst`
  and `MachineRelProp` for oracle-backed syscalls (`SYS_getrandom`, `SYS_clock_gettime`) and
  descriptor-control / metadata / seek syscalls (`SYS_fcntl`, `SYS_fstat`, `SYS_lseek`), together
  with fractional `fragOracle` splitting (`ownFrag_fragOracle_persist` and `ownFrag_fragOracle_agree`
  are re-exported from `ProofLib.Core.World`).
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

/-! ## 1. Oracle Fragment Algebra & Shared Pure / Permutation Helpers -/

/-- Split fractional ownership of `fragOracle (dq1 • dq2) o` into separating `ownFrag` assertions. -/
theorem ownFrag_fragOracle_split (dq1 dq2 : Iris.DFrac) (o : Oracle) :
    ownFrag (fragOracle (dq1 • dq2) o) =
      iprop(ownFrag (fragOracle dq1 o) ∗ ownFrag (fragOracle dq2 o)) := by
  rw [fragOracle_op_dfrac, ownFrag_op]

private theorem slt_zero32_false_of_zeroExtend64 {w : BitVec 32} {fd : BitVec 64}
    (hfd : w.zeroExtend 64 = fd) (hlt : fd.toNat < 2 ^ 31) :
    w.slt 0#32 = false := by
  have hw_lt : w.toNat < 2 ^ 31 := by
    have heq : (w.zeroExtend 64).toNat = fd.toNat := congrArg BitVec.toNat hfd
    simp only [BitVec.toNat_setWidth, Nat.mod_eq_of_lt (by omega : w.toNat < 2 ^ 64)] at heq
    omega
  rw [BitVec.slt_eq_decide]
  have hw_int : w.toInt = (w.toNat : Int) := by
    rw [BitVec.toInt_eq_toNat_cond]; simp [show 2 * w.toNat < 2 ^ 32 by omega]
  have h0_int : (0#32 : BitVec 32).toInt = 0 := rfl
  rw [hw_int, h0_int]; exact decide_eq_false (by omega)

private theorem fd_ne_zero_of_pos {fd : BitVec 64} (hpos : 0 < fd.toNat) : fd ≠ 0#64 := by
  intro h; subst h; simp at hpos

private theorem perm2_swap (a b : MachineFrag) : a ⊙ b = b ⊙ a := by ac_rfl
private theorem perm3_2 (a b c : MachineFrag) : a ⊙ b ⊙ c = b ⊙ (a ⊙ c) := by ac_rfl
private theorem perm3_3 (a b c : MachineFrag) : a ⊙ b ⊙ c = c ⊙ (a ⊙ b) := by ac_rfl
private theorem perm3_assoc (a b c : MachineFrag) : (a ⊙ b) ⊙ c = a ⊙ b ⊙ c := by ac_rfl
private theorem perm4_2 (a b c d : MachineFrag) : a ⊙ b ⊙ c ⊙ d = b ⊙ (a ⊙ c ⊙ d) := by ac_rfl
private theorem perm4_3 (a b c d : MachineFrag) : a ⊙ b ⊙ c ⊙ d = c ⊙ (a ⊙ b ⊙ d) := by ac_rfl
private theorem perm4_4 (a b c d : MachineFrag) : a ⊙ b ⊙ c ⊙ d = d ⊙ (a ⊙ b ⊙ c) := by ac_rfl
private theorem perm4_assoc (a b c d : MachineFrag) : (a ⊙ b ⊙ c) ⊙ d = a ⊙ b ⊙ c ⊙ d := by ac_rfl
private theorem perm5_2 (a b c d e : MachineFrag) :
    (a ⊙ b ⊙ c ⊙ d) ⊙ e = b ⊙ (a ⊙ c ⊙ d ⊙ e) := by ac_rfl
private theorem perm5_4 (a b c d e : MachineFrag) :
    (a ⊙ b ⊙ c ⊙ d) ⊙ e = d ⊙ (a ⊙ b ⊙ c ⊙ e) := by ac_rfl
private theorem perm5_assoc (a b c d e : MachineFrag) :
    (a ⊙ b ⊙ c ⊙ d) ⊙ e = a ⊙ b ⊙ c ⊙ d ⊙ e := by ac_rfl

private theorem standard_eq_of_x8 (handler : State → State) {s : State} {rb : MachineRegs}
    {nr : BitVec 64} (hrb : MachineRegs.ofState s = rb) (hnr : rb.x8 = nr)
    (hfind : Syscall.standardTable.find? (·.1 == nr) = some (nr, handler)) :
    Syscall.standard s = handler s := by
  change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
    | some (_, h) => h s
    | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = handler s
  rw [readReg64_x8 hrb, hnr, hfind]

private theorem bupd_ptsTo_to_uninit_mid {L R : Iris.UPred WorldUR} {addr : BitVec 64}
    {oldBytes : List (BitVec 8)} {len : Nat} (hlen : oldBytes.length = len) :
    iprop(L ∗ ownFrag (fragPtsTo addr (.own 1) oldBytes) ∗ R) ⊢
      |==> iprop(L ∗ ownFrag (fragPtsToUninit addr len) ∗ R) := by
  subst hlen
  have h1 : iprop(ownFrag (fragPtsTo addr (.own 1) oldBytes) ∗ R) ⊢
      |==> iprop(ownFrag (fragPtsToUninit addr oldBytes.length) ∗ R) :=
    (Iris.BI.sep_mono (ownFrag_fragPtsTo_uninit_of_full addr oldBytes) .rfl).trans
      Iris.BIUpdate.frame_right
  exact (Iris.BI.sep_mono .rfl h1).trans bupd_frame_left_raw_fs

private theorem bupd_ptsTo_to_uninit_4 {A B C : Iris.UPred WorldUR} {addr : BitVec 64}
    {oldBytes : List (BitVec 8)} {len : Nat} (hlen : oldBytes.length = len) :
    iprop(A ∗ B ∗ C ∗ ownFrag (fragPtsTo addr (.own 1) oldBytes)) ⊢
      |==> iprop(A ∗ B ∗ C ∗ ownFrag (fragPtsToUninit addr len)) := by
  subst hlen
  have h3 := (Iris.BI.sep_mono (P := C) .rfl
    (ownFrag_fragPtsTo_uninit_of_full addr oldBytes)).trans bupd_frame_left_raw_fs
  have h2 := (Iris.BI.sep_mono (P := B) .rfl h3).trans bupd_frame_left_raw_fs
  exact (Iris.BI.sep_mono .rfl h2).trans bupd_frame_left_raw_fs

private theorem step_sys_nomem_regs_raw {pc : BitVec 64} {rb : MachineRegs} {ret : BitVec 64}
    (halign : pc.toNat % 4 = 0)
    (hstd : ∀ s : State, MachineRegs.ofState s = rb →
      Syscall.standard s = (s.writeReg64 Reg.x0 ret).advancePC) :
    RawStepAt4 0xd4000001#32 pc
      (ownFrag (fragRegs rb))
      (ownFrag (fragRegs { rb with x0 := ret })) := by
  refine rawStepAt4_of_frag halign decode_svc0Word .rfl fun s hrun hpc hrel_b => ?_
  have hrb : MachineRegs.ofState s = rb := hrel_b.1
  have heval : Program.pureMem.evalInst (.system false 0#16) s =
      (s.writeReg64 Reg.x0 ret).advancePC :=
    evalInst_svc_nomem (hstd s hrb) rfl rfl rfl
  dsimp only; rw [heval]
  refine ⟨hrun, by rw [← hpc]; rfl, fragRegs { rb with x0 := ret }, fun bf hrel => ?_, .rfl⟩
  exact upd_regs hrel
    (by rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64, hrb]; rfl)
    rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl

private theorem step_sys_upd_fdOwn_raw {pc : BitVec 64} {rb : MachineRegs}
    {fd : BitVec 64} {desc desc' : FdEntry} {ret : BitVec 64}
    (halign : pc.toNat % 4 = 0)
    (hne0 : fd ≠ 0#64)
    (hstd : ∀ s : State, MachineRegs.ofState s = rb → s.fs.fds fd = some desc →
      Syscall.standard s =
        (((s.setFs (s.fs.setFd fd (some desc'))).writeReg64 Reg.x0 ret).advancePC)) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragFdOwn fd (.own 1) desc))
      iprop(ownFrag (fragRegs { rb with x0 := ret }) ∗ ownFrag (fragFdOwn fd (.own 1) desc')) := by
  refine rawStepAt4_of_frag (b := fragRegs rb ⊙ fragFdOwn fd (.own 1) desc)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := fragFdOwn fd (.own 1) desc) hrel_b
  have hsfd := fdEntry_of_fragFdOwn hne0 (bf := fragRegs rb) (rel_perm (perm2_swap _ _) hrel_b)
  let s1 := s.setFs (s.fs.setFd fd (some desc'))
  let sOut := (s1.writeReg64 Reg.x0 ret).advancePC
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut :=
    evalInst_svc_nomem (hstd s hrb hsfd) rfl rfl rfl
  dsimp only; rw [heval]
  refine ⟨hrun, by rw [← hpc]; rfl, fragRegs { rb with x0 := ret } ⊙ fragFdOwn fd (.own 1) desc',
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  have hs1 := machineRelProp_update_fdOwn (desc' := desc') hne0
    (bf := fragRegs rb ⊙ bf) (rel_perm (perm3_2 _ _ _) (rel_perm (perm3_assoc _ _ _) hrel))
  have hs1' : MachineRelProp s1 (fragRegs rb ⊙ fragFdOwn fd (.own 1) desc' ⊙ bf) :=
    rel_perm (perm3_2 _ _ _) hs1
  rw [perm3_assoc]
  refine upd_regs hs1' ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
  dsimp only [sOut, s1]
  rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
  change { MachineRegs.ofState s with x0 := ret } = _; rw [hrb]

private theorem step_sys_oracle_write_uninit_raw {pc : BitVec 64} {rb : MachineRegs}
    {ea : BitVec 64} {len : Nat} {ret : BitVec 64}
    {dq : Iris.DFrac} {o : Oracle} {lb : Nat}
    {mkBytes : Nat → List (BitVec 8)}
    (halign : pc.toNat % 4 = 0)
    (hlen : ∀ q, (mkBytes q).length = len)
    (hstd : ∀ s : State, MachineRegs.ofState s = rb → s.oracle = o →
      s.mem.canWrite ea len = true →
      Syscall.standard s =
        (((s.setMem (s.mem.writeBytes ea (mkBytes s.oracleIdx))).nextOracle).writeReg64
          Reg.x0 ret).advancePC) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragPtsToUninit ea len) ∗
            ownFrag (fragOracle dq o) ∗ ownFrag (fragOracleIdx lb))
      iprop(∃ q : Nat, ⌜lb ≤ q⌝ ∗
            ownFrag (fragRegs { rb with x0 := ret }) ∗
            ownFrag (fragPtsTo ea (.own 1) (mkBytes q)) ∗
            ownFrag (fragOracle dq o) ∗ ownFrag (fragOracleIdx (q + 1))) := by
  refine rawStepAt4_of_frag
    (b := fragRegs rb ⊙ fragPtsToUninit ea len ⊙ fragOracle dq o ⊙ fragOracleIdx lb)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs
    (bf := fragPtsToUninit ea len ⊙ fragOracle dq o ⊙ fragOracleIdx lb) hrel_b
  have ho := oracle_of_fragOracle
    (bf := fragRegs rb ⊙ fragPtsToUninit ea len ⊙ fragOracleIdx lb) (rel_perm (perm4_3 _ _ _ _) hrel_b)
  have hlb := oracleIdx_of_fragOracleIdx
    (bf := fragRegs rb ⊙ fragPtsToUninit ea len ⊙ fragOracle dq o) (rel_perm (perm4_4 _ _ _ _) hrel_b)
  obtain ⟨_, hcw⟩ := canWrite_of_fragPtsToUninit
    (bf := fragRegs rb ⊙ fragOracle dq o ⊙ fragOracleIdx lb) (rel_perm (perm4_2 _ _ _ _) hrel_b)
  let q := s.oracleIdx
  let bs := mkBytes q
  let sOut := (((s.setMem (s.mem.writeBytes ea bs)).nextOracle).writeReg64 Reg.x0 ret).advancePC
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut :=
    evalInst_svc_writeBytes (hstd s hrb ho hcw) (by rw [hlen q]; exact hcw) rfl rfl rfl
  dsimp only; rw [heval]
  refine ⟨hrun, by rw [← hpc]; rfl,
    fragRegs { rb with x0 := ret } ⊙ fragPtsTo ea (.own 1) bs ⊙
      fragOracle dq o ⊙ fragOracleIdx (q + 1),
    fun bf hrel => ?_,
    by simp only [ownFrag_op]; exact Iris.BI.exists_intro_trans q (pure_sep_intro_l hlb .rfl)⟩
  have hrel1 : MachineRelProp s
      (fragPtsToUninit ea bs.length ⊙ (fragRegs rb ⊙ fragOracle dq o ⊙ fragOracleIdx lb ⊙ bf)) := by
    rw [hlen q]; exact rel_perm (perm5_2 _ _ _ _ _) hrel
  have hs1 := machineRelProp_setMem_writeBytes_uninit hrel1
  have p_pre (p0 r0 o0 i0 f0 : MachineFrag) :
      p0 ⊙ (r0 ⊙ o0 ⊙ i0 ⊙ f0) = i0 ⊙ (p0 ⊙ r0 ⊙ o0 ⊙ f0) := by ac_rfl
  have p_post (x p0 r0 o0 f0 : MachineFrag) :
      x ⊙ (p0 ⊙ r0 ⊙ o0 ⊙ f0) = r0 ⊙ p0 ⊙ o0 ⊙ x ⊙ f0 := by ac_rfl
  have hs2 := machineRelProp_nextOracle_upd
    (s := s.setMem (s.mem.writeBytes ea bs))
    (bf := fragPtsTo ea (.own 1) bs ⊙ fragRegs rb ⊙ fragOracle dq o ⊙ bf)
    (rel_perm (p_pre _ _ _ _ _) hs1)
  have hs2' := rel_perm (p_post _ _ _ _ _) hs2
  rw [perm5_assoc]
  refine upd_regs hs2' ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
  dsimp only [sOut]
  rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
  change { MachineRegs.ofState s with x0 := ret } = _; rw [hrb]

/-! ## 2. `SYS_getrandom` (`278`) -/

/-- `SYS_getrandom` (`278`) with `0 < rb.x1.toNat ≤ MAX_RW_COUNT` into uninitialized
    `fragPtsToUninit rb.x0 rb.x1.toNat`, consuming one oracle step (`lb ≤ q`, advancing
    `fragOracleIdx` to `q + 1`) and returning `rb.x1` in `x0`. -/
theorem step_sys_getrandom_uninit_raw {pc : BitVec 64} {rb : MachineRegs}
    {dq : Iris.DFrac} {o : Oracle} {lb : Nat}
    (halign : pc.toNat % 4 = 0) (hnr : rb.x8 = SYS_GETRANDOM)
    (hflags_mask : rb.x2.truncate 32 &&& ~~~GRND_KNOWN_MASK = 0#32)
    (hflags_excl :
      rb.x2.truncate 32 &&& (GRND_RANDOM ||| GRND_INSECURE) ≠ (GRND_RANDOM ||| GRND_INSECURE))
    (hcount : rb.x1.toNat ≤ MAX_RW_COUNT)
    (hpos : 0 < rb.x1.toNat := by omega) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragPtsToUninit rb.x0 rb.x1.toNat) ∗
            ownFrag (fragOracle dq o) ∗ ownFrag (fragOracleIdx lb))
      iprop(∃ q : Nat, ⌜lb ≤ q⌝ ∗ ownFrag (fragRegs { rb with x0 := rb.x1 }) ∗
            ownFrag (fragPtsTo rb.x0 (.own 1) ((List.range rb.x1.toNat).map (o.getrandom q))) ∗
            ownFrag (fragOracle dq o) ∗ ownFrag (fragOracleIdx (q + 1))) := by
  refine step_sys_oracle_write_uninit_raw halign (fun _ => by simp) fun s hrb ho hcw => ?_
  rw [standard_eq_of_x8 execGetrandom hrb hnr rfl]; unfold execGetrandom
  rw [readReg64_x0 hrb, readReg64_x1 hrb, readReg32_x2 hrb, ho]; dsimp only
  have hexcl_beq :
      ((rb.x2.truncate 32 &&& (GRND_RANDOM ||| GRND_INSECURE)) ==
        (GRND_RANDOM ||| GRND_INSECURE)) = false := beq_eq_false_iff_ne.mpr hflags_excl
  have hcnt_gt : ¬ (rb.x1.toNat > MAX_RW_COUNT) := by omega
  have hcnt0 : (rb.x1 == 0#64) = false :=
    beq_eq_false_iff_ne.mpr fun h => by rw [h] at hpos; simp at hpos
  simp only [hflags_mask, bne_self_eq_false, hexcl_beq, Bool.false_or, hcnt_gt, hcnt0,
    Bool.false_eq_true, ↓reduceIte, hcw, Bool.not_true]

/-- `SYS_getrandom` (`278`) with `0 < rb.x1.toNat ≤ MAX_RW_COUNT` overwriting initialized
    `fragPtsTo rb.x0 (.own 1) oldBytes`. -/
theorem step_sys_getrandom_raw {pc : BitVec 64} {rb : MachineRegs}
    {oldBytes : List (BitVec 8)} {dq : Iris.DFrac} {o : Oracle} {lb : Nat}
    (halign : pc.toNat % 4 = 0) (hnr : rb.x8 = SYS_GETRANDOM)
    (hflags_mask : rb.x2.truncate 32 &&& ~~~GRND_KNOWN_MASK = 0#32)
    (hflags_excl :
      rb.x2.truncate 32 &&& (GRND_RANDOM ||| GRND_INSECURE) ≠ (GRND_RANDOM ||| GRND_INSECURE))
    (hcount : rb.x1.toNat ≤ MAX_RW_COUNT) (hlen : oldBytes.length = rb.x1.toNat)
    (hpos : 0 < rb.x1.toNat := by omega) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragPtsTo rb.x0 (.own 1) oldBytes) ∗
            ownFrag (fragOracle dq o) ∗ ownFrag (fragOracleIdx lb))
      iprop(∃ q : Nat, ⌜lb ≤ q⌝ ∗ ownFrag (fragRegs { rb with x0 := rb.x1 }) ∗
            ownFrag (fragPtsTo rb.x0 (.own 1) ((List.range rb.x1.toNat).map (o.getrandom q))) ∗
            ownFrag (fragOracle dq o) ∗ ownFrag (fragOracleIdx (q + 1))) :=
  rawStepAt4_bupd_pre (bupd_ptsTo_to_uninit_mid hlen)
    (step_sys_getrandom_uninit_raw halign hnr hflags_mask hflags_excl hcount hpos)

/-- `SYS_getrandom` (`278`) with `count = 0` (`rb.x1 = 0#64`) and `rb.x0.toNat ≤ USER_VA_LIMIT`,
    returning `0#64` in `x0` without touching memory or advancing `oracleIdx`. -/
theorem step_sys_getrandom_zero_raw {pc : BitVec 64} {rb : MachineRegs}
    (halign : pc.toNat % 4 = 0) (hnr : rb.x8 = SYS_GETRANDOM)
    (hflags_mask : rb.x2.truncate 32 &&& ~~~GRND_KNOWN_MASK = 0#32)
    (hflags_excl :
      rb.x2.truncate 32 &&& (GRND_RANDOM ||| GRND_INSECURE) ≠ (GRND_RANDOM ||| GRND_INSECURE))
    (hcount0 : rb.x1 = 0#64)
    (hva : rb.x0.toNat ≤ USER_VA_LIMIT := by omega) :
    RawStepAt4 0xd4000001#32 pc
      (ownFrag (fragRegs rb))
      (ownFrag (fragRegs { rb with x0 := 0#64 })) :=
  step_sys_nomem_regs_raw halign fun s hrb => by
    rw [standard_eq_of_x8 execGetrandom hrb hnr rfl]; unfold execGetrandom
    rw [readReg64_x0 hrb, readReg64_x1 hrb, readReg32_x2 hrb, hcount0]; dsimp only
    have hexcl_beq :
        ((rb.x2.truncate 32 &&& (GRND_RANDOM ||| GRND_INSECURE)) ==
          (GRND_RANDOM ||| GRND_INSECURE)) = false := beq_eq_false_iff_ne.mpr hflags_excl
    have hcnt_gt : ¬ ((0#64 : BitVec 64).toNat > MAX_RW_COUNT) := by decide
    simp only [hflags_mask, bne_self_eq_false, hexcl_beq, Bool.false_or, hcnt_gt,
      beq_self_eq_true, hva, decide_true, Bool.not_true, Bool.false_eq_true, ↓reduceIte]

/-! ## 3. `SYS_clock_gettime` (`113`) -/

/-- `SYS_clock_gettime` (`113`) into uninitialized `fragPtsToUninit rb.x1 16` for valid static
    POSIX clock IDs `0..7` (`W0`), consuming one oracle step (`lb ≤ q`, advancing `fragOracleIdx`
    to `q + 1`) and returning `0#64` in `x0`. -/
theorem step_sys_clock_gettime_uninit_raw {pc : BitVec 64} {rb : MachineRegs}
    {dq : Iris.DFrac} {o : Oracle} {lb : Nat}
    (halign : pc.toNat % 4 = 0) (hnr : rb.x8 = SYS_CLOCK_GETTIME)
    (hclk : (rb.x0.truncate 32).toNat ≤ 7) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragPtsToUninit rb.x1 16) ∗
            ownFrag (fragOracle dq o) ∗ ownFrag (fragOracleIdx lb))
      iprop(∃ q : Nat, ⌜lb ≤ q⌝ ∗ ownFrag (fragRegs { rb with x0 := 0#64 }) ∗
            ownFrag (fragPtsTo rb.x1 (.own 1) (encodeTimespec (o.clockGettime q))) ∗
            ownFrag (fragOracle dq o) ∗ ownFrag (fragOracleIdx (q + 1))) := by
  refine step_sys_oracle_write_uninit_raw halign (fun _ => length_encodeTimespec _)
    fun s hrb ho hcw16 => ?_
  rw [standard_eq_of_x8 execClockGettime hrb hnr rfl]; unfold execClockGettime
  rw [readReg32_x0 hrb, readReg64_x1 hrb, ho]; dsimp only
  have hnle : ¬ ((rb.x0.truncate 32).toNat > 7) := by omega
  simp only [hnle, ↓reduceIte, hcw16, Bool.not_true, Bool.false_eq_true]

/-- `SYS_clock_gettime` (`113`) overwriting initialized 16-byte `fragPtsTo rb.x1 (.own 1) oldBytes`. -/
theorem step_sys_clock_gettime_raw {pc : BitVec 64} {rb : MachineRegs}
    {oldBytes : List (BitVec 8)} {dq : Iris.DFrac} {o : Oracle} {lb : Nat}
    (halign : pc.toNat % 4 = 0) (hnr : rb.x8 = SYS_CLOCK_GETTIME)
    (hclk : (rb.x0.truncate 32).toNat ≤ 7) (hlen : oldBytes.length = 16) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragPtsTo rb.x1 (.own 1) oldBytes) ∗
            ownFrag (fragOracle dq o) ∗ ownFrag (fragOracleIdx lb))
      iprop(∃ q : Nat, ⌜lb ≤ q⌝ ∗ ownFrag (fragRegs { rb with x0 := 0#64 }) ∗
            ownFrag (fragPtsTo rb.x1 (.own 1) (encodeTimespec (o.clockGettime q))) ∗
            ownFrag (fragOracle dq o) ∗ ownFrag (fragOracleIdx (q + 1))) :=
  rawStepAt4_bupd_pre (bupd_ptsTo_to_uninit_mid hlen)
    (step_sys_clock_gettime_uninit_raw halign hnr hclk)

/-! ## 4. `SYS_fcntl` (`25`) -/

/-- `SYS_fcntl` (`25`) with `cmd = F_GETFD` (`1`) on an open `.localFile` or `.localDir` descriptor,
    preserving `fragFdOwn fd dq desc` for any fraction `dq` and returning `FD_CLOEXEC` (`0`/`1`). -/
theorem step_sys_fcntl_getfd_raw {pc : BitVec 64} {rb : MachineRegs}
    {fd : BitVec 64} {dq : Iris.DFrac} {desc : FdEntry}
    (halign : pc.toNat % 4 = 0) (hnr : rb.x8 = SYS_FCNTL)
    (hfd : (rb.x0.truncate 32).zeroExtend 64 = fd)
    (hfd_pos : 0 < fd.toNat) (hfd_lt : fd.toNat < 2 ^ 31)
    (hcmd : rb.x1.truncate 32 = F_GETFD_W32)
    (hkind : desc.kind = .localFile ∨ desc.kind = .localDir) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragFdOwn fd dq desc))
      iprop(ownFrag (fragRegs { rb with x0 := if desc.cloexec then 1#64 else 0#64 }) ∗
            ownFrag (fragFdOwn fd dq desc)) := by
  refine rawStepAt4_of_frag (b := fragRegs rb ⊙ fragFdOwn fd dq desc)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := fragFdOwn fd dq desc) hrel_b
  have hne0 := fd_ne_zero_of_pos hfd_pos
  have hslt := slt_zero32_false_of_zeroExtend64 hfd hfd_lt
  have hsfd := fdEntry_of_fragFdOwn hne0 (bf := fragRegs rb) (rel_perm (perm2_swap _ _) hrel_b)
  let ret := if desc.cloexec then 1#64 else 0#64
  let sOut := (s.writeReg64 Reg.x0 ret).advancePC
  have hstd : Syscall.standard s = sOut := by
    rw [standard_eq_of_x8 execFcntl hrb hnr rfl]; unfold execFcntl
    rw [readReg32_x0 hrb, readReg32_x1 hrb, hcmd]
    have hk_ok : (desc.kind == .localFile || desc.kind == .localDir) = true := by
      rcases hkind with hk | hk <;> (rw [hk]; decide)
    simp only [hslt, Bool.false_eq_true, ↓reduceIte, hfd, hsfd, hk_ok, Bool.not_true,
      beq_self_eq_true]
    rfl
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut :=
    evalInst_svc_nomem hstd rfl rfl rfl
  dsimp only; rw [heval]
  refine ⟨hrun, by rw [← hpc]; rfl, fragRegs { rb with x0 := ret } ⊙ fragFdOwn fd dq desc,
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  rw [perm3_assoc]
  exact upd_regs (rel_perm (perm3_assoc _ _ _) hrel)
    (by dsimp only [sOut]; rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64, hrb]; rfl)
    rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl

/-- `SYS_fcntl` (`25`) with `cmd = F_SETFD` (`2`) on an open `.localFile` or `.localDir` descriptor,
    updating `cloexec := (rb.x2 &&& 1#64) != 0#64` and returning `0#64` in `x0`. -/
theorem step_sys_fcntl_setfd_raw {pc : BitVec 64} {rb : MachineRegs}
    {fd : BitVec 64} {desc : FdEntry}
    (halign : pc.toNat % 4 = 0) (hnr : rb.x8 = SYS_FCNTL)
    (hfd : (rb.x0.truncate 32).zeroExtend 64 = fd)
    (hfd_pos : 0 < fd.toNat) (hfd_lt : fd.toNat < 2 ^ 31)
    (hcmd : rb.x1.truncate 32 = F_SETFD_W32)
    (hkind : desc.kind = .localFile ∨ desc.kind = .localDir) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragFdOwn fd (.own 1) desc))
      iprop(ownFrag (fragRegs { rb with x0 := 0#64 }) ∗
            ownFrag (fragFdOwn fd (.own 1) { desc with cloexec := (rb.x2 &&& 1#64) != 0#64 })) := by
  refine step_sys_upd_fdOwn_raw halign (fd_ne_zero_of_pos hfd_pos) fun s hrb hsfd => ?_
  have hslt := slt_zero32_false_of_zeroExtend64 hfd hfd_lt
  rw [standard_eq_of_x8 execFcntl hrb hnr rfl]; unfold execFcntl
  rw [readReg32_x0 hrb, readReg32_x1 hrb, readReg64_x2 hrb, hcmd]
  have hk_ok : (desc.kind == .localFile || desc.kind == .localDir) = true := by
    rcases hkind with hk | hk <;> (rw [hk]; decide)
  have hcmd_ne : (F_SETFD_W32 == F_GETFD_W32) = false := by decide
  simp only [hslt, Bool.false_eq_true, ↓reduceIte, hfd, hsfd, hk_ok, Bool.not_true, hcmd_ne,
    beq_self_eq_true]

/-- `SYS_fcntl` (`25`) on a negative 32-bit descriptor (`W0 <s 0`), returning `-EBADF` in `x0`. -/
theorem step_sys_fcntl_neg_ebadf_raw {pc : BitVec 64} {rb : MachineRegs}
    (halign : pc.toNat % 4 = 0) (hnr : rb.x8 = SYS_FCNTL)
    (hneg : (rb.x0.truncate 32).slt 0#32 = true) :
    RawStepAt4 0xd4000001#32 pc
      (ownFrag (fragRegs rb)) (ownFrag (fragRegs { rb with x0 := -EBADF })) :=
  step_sys_nomem_regs_raw halign fun s hrb => by
    rw [standard_eq_of_x8 execFcntl hrb hnr rfl]; unfold execFcntl; rw [readReg32_x0 hrb]
    simp only [hneg, ↓reduceIte]

/-! ## 5. `SYS_fstat` (`80`) -/

/-- `SYS_fstat` (`80`) on an open `.localFile` or `.localDir` descriptor (`fd ≠ 0#64`) into
    uninitialized `fragPtsToUninit rb.x1 128`, writing `encodeLinuxStat entry` (where `.localDir`
    synthesizes `FsEntry.dir` and `.localFile` reads `entries`) and returning `0#64`
    (note: `execFstat` intentionally fails closed on `.stdio` descriptors). -/
theorem step_sys_fstat_file_uninit_raw {pc : BitVec 64} {rb : MachineRegs}
    {fd : BitVec 64} {dqFd dqFs : Iris.DFrac} {desc : FdEntry}
    {entries : FsPath → Option FsEntry}
    (halign : pc.toNat % 4 = 0) (hnr : rb.x8 = SYS_FSTAT)
    (hfd : (rb.x0.truncate 32).zeroExtend 64 = fd)
    (hfd_pos : 0 < fd.toNat) (hfd_lt : fd.toNat < 2 ^ 31)
    (hkind : desc.kind = .localFile ∨ desc.kind = .localDir) :
    let entry :=
      if desc.kind == .localDir then FsEntry.dir
      else (({ entries := entries } : FsState).files desc.path).getD (.file [])
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragFdOwn fd dqFd desc) ∗
            ownFrag (fragFsEntries dqFs entries) ∗ ownFrag (fragPtsToUninit rb.x1 128))
      iprop(ownFrag (fragRegs { rb with x0 := 0#64 }) ∗ ownFrag (fragFdOwn fd dqFd desc) ∗
            ownFrag (fragFsEntries dqFs entries) ∗
            ownFrag (fragPtsTo rb.x1 (.own 1) (encodeLinuxStat entry))) := by
  intro entry
  generalize hbs_def : encodeLinuxStat entry = bs
  have hbs_len : bs.length = 128 := by rw [← hbs_def]; exact length_encodeLinuxStat _
  refine rawStepAt4_of_frag
    (b := fragRegs rb ⊙ fragFdOwn fd dqFd desc ⊙ fragFsEntries dqFs entries ⊙
      fragPtsToUninit rb.x1 128)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs
    (bf := fragFdOwn fd dqFd desc ⊙ fragFsEntries dqFs entries ⊙ fragPtsToUninit rb.x1 128) hrel_b
  have hne0 := fd_ne_zero_of_pos hfd_pos
  have hslt := slt_zero32_false_of_zeroExtend64 hfd hfd_lt
  have hsfd := fdEntry_of_fragFdOwn hne0
    (bf := fragRegs rb ⊙ fragFsEntries dqFs entries ⊙ fragPtsToUninit rb.x1 128)
    (rel_perm (perm4_2 _ _ _ _) hrel_b)
  have hent := entries_of_fragFsEntries
    (bf := fragRegs rb ⊙ fragFdOwn fd dqFd desc ⊙ fragPtsToUninit rb.x1 128)
    (rel_perm (perm4_3 _ _ _ _) hrel_b)
  obtain ⟨_, hcw128⟩ := canWrite_of_fragPtsToUninit
    (bf := fragRegs rb ⊙ fragFdOwn fd dqFd desc ⊙ fragFsEntries dqFs entries)
    (rel_perm (perm4_4 _ _ _ _) hrel_b)
  have hfiles :
      (if desc.kind == .localDir then FsEntry.dir
       else (s.fs.files desc.path).getD (.file [])) = entry := by
    dsimp only [entry]; simp [FsState.files, FsState.getEntry, hent]
  let sOut := ((s.setMem (s.mem.writeBytes rb.x1 bs)).writeReg64 Reg.x0 0#64).advancePC
  have hstd : Syscall.standard s = sOut := by
    rw [standard_eq_of_x8 execFstat hrb hnr rfl]; unfold execFstat
    rw [readReg32_x0 hrb, readReg64_x1 hrb]
    have hk_bad : (desc.kind != .localFile && desc.kind != .localDir) = false := by
      rcases hkind with hk | hk <;> (rw [hk]; decide)
    simp only [hslt, Bool.false_eq_true, ↓reduceIte, hfd, hsfd, hk_bad, hcw128, Bool.not_true]
    rw [hfiles, hbs_def]
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut :=
    evalInst_svc_writeBytes hstd (by rw [hbs_len]; exact hcw128) rfl rfl rfl
  dsimp only; rw [heval]
  refine ⟨hrun, by rw [← hpc]; rfl,
    fragRegs { rb with x0 := 0#64 } ⊙ fragFdOwn fd dqFd desc ⊙
      fragFsEntries dqFs entries ⊙ fragPtsTo rb.x1 (.own 1) bs,
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  have hrel1 : MachineRelProp s
      (fragPtsToUninit rb.x1 bs.length ⊙
        (fragRegs rb ⊙ fragFdOwn fd dqFd desc ⊙ fragFsEntries dqFs entries ⊙ bf)) := by
    rw [hbs_len]; exact rel_perm (perm5_4 _ _ _ _ _) hrel
  have hs1 := machineRelProp_setMem_writeBytes_uninit hrel1
  have p_back (p0 r0 d0 e0 f0 : MachineFrag) :
      p0 ⊙ (r0 ⊙ d0 ⊙ e0 ⊙ f0) = r0 ⊙ d0 ⊙ e0 ⊙ p0 ⊙ f0 := by ac_rfl
  have hs1' := rel_perm (p_back _ _ _ _ _) hs1
  rw [perm5_assoc]
  refine upd_regs hs1' ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
  dsimp only [sOut]
  rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
  change { MachineRegs.ofState s with x0 := 0#64 } = _; rw [hrb]

/-- `SYS_fstat` (`80`) overwriting initialized 128-byte `fragPtsTo rb.x1 (.own 1) oldBytes`. -/
theorem step_sys_fstat_file_raw {pc : BitVec 64} {rb : MachineRegs}
    {fd : BitVec 64} {dqFd dqFs : Iris.DFrac} {desc : FdEntry}
    {entries : FsPath → Option FsEntry} {oldBytes : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0) (hnr : rb.x8 = SYS_FSTAT)
    (hfd : (rb.x0.truncate 32).zeroExtend 64 = fd)
    (hfd_pos : 0 < fd.toNat) (hfd_lt : fd.toNat < 2 ^ 31)
    (hkind : desc.kind = .localFile ∨ desc.kind = .localDir) (hlen : oldBytes.length = 128) :
    let entry :=
      if desc.kind == .localDir then FsEntry.dir
      else (({ entries := entries } : FsState).files desc.path).getD (.file [])
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragFdOwn fd dqFd desc) ∗
            ownFrag (fragFsEntries dqFs entries) ∗ ownFrag (fragPtsTo rb.x1 (.own 1) oldBytes))
      iprop(ownFrag (fragRegs { rb with x0 := 0#64 }) ∗ ownFrag (fragFdOwn fd dqFd desc) ∗
            ownFrag (fragFsEntries dqFs entries) ∗
            ownFrag (fragPtsTo rb.x1 (.own 1) (encodeLinuxStat entry))) :=
  rawStepAt4_bupd_pre (bupd_ptsTo_to_uninit_4 hlen)
    (step_sys_fstat_file_uninit_raw halign hnr hfd hfd_pos hfd_lt hkind)

/-- `SYS_fstat` (`80`) on a negative 32-bit descriptor (`W0 <s 0`), returning `-EBADF` in `x0`. -/
theorem step_sys_fstat_neg_ebadf_raw {pc : BitVec 64} {rb : MachineRegs}
    (halign : pc.toNat % 4 = 0) (hnr : rb.x8 = SYS_FSTAT)
    (hneg : (rb.x0.truncate 32).slt 0#32 = true) :
    RawStepAt4 0xd4000001#32 pc
      (ownFrag (fragRegs rb)) (ownFrag (fragRegs { rb with x0 := -EBADF })) :=
  step_sys_nomem_regs_raw halign fun s hrb => by
    rw [standard_eq_of_x8 execFstat hrb hnr rfl]; unfold execFstat; rw [readReg32_x0 hrb]
    simp only [hneg, ↓reduceIte]

/-! ## 6. `SYS_lseek` (`62`) -/

/-- `SYS_lseek` (`62`) with `whence = SEEK_SET` (`0`) on an open `.localFile` descriptor,
    setting `offset := rb.x1.toNat` (`rb.x1.toNat < FS_SAFE_MAX_FILESIZE`) without requiring
    `fragFsEntries`. -/
theorem step_sys_lseek_set_raw {pc : BitVec 64} {rb : MachineRegs}
    {fd : BitVec 64} {desc : FdEntry}
    (halign : pc.toNat % 4 = 0) (hnr : rb.x8 = SYS_LSEEK)
    (hfd : (rb.x0.truncate 32).zeroExtend 64 = fd)
    (hfd_pos : 0 < fd.toNat) (hfd_lt : fd.toNat < 2 ^ 31)
    (hkind : desc.kind = .localFile) (hwhence : rb.x2.truncate 32 = SEEK_SET_W32)
    (hoff : rb.x1.toNat < FS_SAFE_MAX_FILESIZE) :
    let newPos := rb.x1.toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragFdOwn fd (.own 1) desc))
      iprop(ownFrag (fragRegs { rb with x0 := BitVec.ofNat 64 newPos }) ∗
            ownFrag (fragFdOwn fd (.own 1) { desc with offset := newPos })) := by
  refine step_sys_upd_fdOwn_raw halign (fd_ne_zero_of_pos hfd_pos) fun s hrb hsfd => ?_
  have hfs_max : FS_SAFE_MAX_FILESIZE = 0xffffffff := rfl
  have hslt := slt_zero32_false_of_zeroExtend64 hfd hfd_lt
  have hx1_int : rb.x1.toInt = (rb.x1.toNat : Int) := by
    rw [BitVec.toInt_eq_toNat_cond]; simp [show 2 * rb.x1.toNat < 2 ^ 64 by omega]
  rw [standard_eq_of_x8 execLseek hrb hnr rfl]; unfold execLseek
  rw [readReg32_x0 hrb, readReg64_x1 hrb, readReg32_x2 hrb, hwhence, hx1_int]
  have hk_f : (desc.kind != .localFile) = false := by rw [hkind]; decide
  have h34 : (SEEK_SET_W32 == 3#32 || SEEK_SET_W32 == 4#32) = false := by decide
  have h00 : (SEEK_SET_W32 == 0#32) = true := by decide
  have hbad_off : ((rb.x1.toNat : Int) < 0 || (rb.x1.toNat : Int) ≥ 2 ^ 63) = false := by
    simp only [Bool.or_eq_false_iff, decide_eq_false_iff_not]; omega
  have hsafe_off : decide ((rb.x1.toNat : Int) ≥ Int.ofNat FS_SAFE_MAX_FILESIZE) = false :=
    decide_eq_false (by change ¬ ((rb.x1.toNat : Int) ≥ (FS_SAFE_MAX_FILESIZE : Int)); omega)
  simp only [hslt, Bool.false_eq_true, ↓reduceIte, hfd, hsfd, hk_f, h34, h00, Int.zero_add,
    Int.toNat_natCast, hbad_off, hsafe_off]

/-- `SYS_lseek` (`62`) with `whence = SEEK_CUR` (`1`) on an open `.localFile` descriptor,
    updating `offset := ((desc.offset : Int) + rb.x1.toInt).toNat` below `FS_SAFE_MAX_FILESIZE`
    without requiring `fragFsEntries`. -/
theorem step_sys_lseek_cur_raw {pc : BitVec 64} {rb : MachineRegs}
    {fd : BitVec 64} {desc : FdEntry}
    (halign : pc.toNat % 4 = 0) (hnr : rb.x8 = SYS_LSEEK)
    (hfd : (rb.x0.truncate 32).zeroExtend 64 = fd)
    (hfd_pos : 0 < fd.toNat) (hfd_lt : fd.toNat < 2 ^ 31)
    (hkind : desc.kind = .localFile) (hwhence : rb.x2.truncate 32 = SEEK_CUR_W32)
    (hnew_nonneg : 0 ≤ (desc.offset : Int) + rb.x1.toInt)
    (hnew_lt : (desc.offset : Int) + rb.x1.toInt < (FS_SAFE_MAX_FILESIZE : Int)) :
    let newPos := ((desc.offset : Int) + rb.x1.toInt).toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragFdOwn fd (.own 1) desc))
      iprop(ownFrag (fragRegs { rb with x0 := BitVec.ofNat 64 newPos }) ∗
            ownFrag (fragFdOwn fd (.own 1) { desc with offset := newPos })) := by
  refine step_sys_upd_fdOwn_raw halign (fd_ne_zero_of_pos hfd_pos) fun s hrb hsfd => ?_
  have hfs_max : FS_SAFE_MAX_FILESIZE = 0xffffffff := rfl
  have hslt := slt_zero32_false_of_zeroExtend64 hfd hfd_lt
  rw [standard_eq_of_x8 execLseek hrb hnr rfl]; unfold execLseek
  rw [readReg32_x0 hrb, readReg64_x1 hrb, readReg32_x2 hrb, hwhence]
  have hk_f : (desc.kind != .localFile) = false := by rw [hkind]; decide
  have h34 : (SEEK_CUR_W32 == 3#32 || SEEK_CUR_W32 == 4#32) = false := by decide
  have h10 : (SEEK_CUR_W32 == 0#32) = false := by decide
  have h11 : (SEEK_CUR_W32 == 1#32) = true := by decide
  simp only [hslt, Bool.false_eq_true, ↓reduceIte, hfd, hsfd, hk_f, h34, h10, h11]
  have hbad_off : (Int.ofNat desc.offset + rb.x1.toInt < 0 ||
      Int.ofNat desc.offset + rb.x1.toInt ≥ 2 ^ 63) = false := by
    change ((desc.offset : Int) + rb.x1.toInt < 0 ||
        (desc.offset : Int) + rb.x1.toInt ≥ 2 ^ 63) = false
    simp only [Bool.or_eq_false_iff, decide_eq_false_iff_not]; omega
  have hsafe_off :
      decide (Int.ofNat desc.offset + rb.x1.toInt ≥ Int.ofNat FS_SAFE_MAX_FILESIZE) = false :=
    decide_eq_false
      (by change ¬ ((desc.offset : Int) + rb.x1.toInt ≥ (FS_SAFE_MAX_FILESIZE : Int)); omega)
  simp only [hbad_off, hsafe_off, Bool.false_eq_true, ↓reduceIte]
  rfl

private theorem ite_lseek_bounds {α : Type} (x : Int) (e1 e2 ok : α)
    (h0 : 0 ≤ x) (hlt : x < (FS_SAFE_MAX_FILESIZE : Int)) :
    (if (decide (x < 0) || decide (x ≥ 2 ^ 63)) = true then e1
     else if decide (x ≥ Int.ofNat FS_SAFE_MAX_FILESIZE) = true then e2
     else ok) = ok := by
  have hfs_max : FS_SAFE_MAX_FILESIZE = 0xffffffff := rfl
  have hb : (decide (x < 0) || decide (x ≥ 2 ^ 63)) = false := by
    simp only [Bool.or_eq_false_iff, decide_eq_false_iff_not]; omega
  have hs : decide (x ≥ Int.ofNat FS_SAFE_MAX_FILESIZE) = false :=
    decide_eq_false (by change ¬ (x ≥ (FS_SAFE_MAX_FILESIZE : Int)); omega)
  simp only [hb, hs, Bool.false_eq_true, ↓reduceIte]

/-- Unified `SYS_lseek` (`62`) on an open `.localFile` descriptor across `SEEK_SET` (`0`),
    `SEEK_CUR` (`1`), and `SEEK_END` (`2`) below `FS_SAFE_MAX_FILESIZE`, updating
    `offset := ((base : Int) + rb.x1.toInt).toNat` and returning `BitVec.ofNat 64 newPos` in `x0`
    (note: `execLseek` intentionally fails closed with `.Exception` on `.stdio`, `.localDir`, and
    offsets `≥ FS_SAFE_MAX_FILESIZE`). -/
theorem step_sys_lseek_file_raw {pc : BitVec 64} {rb : MachineRegs}
    {fd : BitVec 64} {dqFs : Iris.DFrac} {desc : FdEntry}
    {entries : FsPath → Option FsEntry} {base : Nat}
    (halign : pc.toNat % 4 = 0) (hnr : rb.x8 = SYS_LSEEK)
    (hfd : (rb.x0.truncate 32).zeroExtend 64 = fd)
    (hfd_pos : 0 < fd.toNat) (hfd_lt : fd.toNat < 2 ^ 31) (hkind : desc.kind = .localFile)
    (hbase : lseekBaseOffset entries desc (rb.x2.truncate 32) = some base)
    (hnew_nonneg : 0 ≤ (base : Int) + rb.x1.toInt)
    (hnew_lt : (base : Int) + rb.x1.toInt < (FS_SAFE_MAX_FILESIZE : Int)) :
    let newPos := ((base : Int) + rb.x1.toInt).toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragFdOwn fd (.own 1) desc) ∗
            ownFrag (fragFsEntries dqFs entries))
      iprop(ownFrag (fragRegs { rb with x0 := BitVec.ofNat 64 newPos }) ∗
            ownFrag (fragFdOwn fd (.own 1) { desc with offset := newPos }) ∗
            ownFrag (fragFsEntries dqFs entries)) := by
  intro newPos
  refine rawStepAt4_of_frag
    (b := fragRegs rb ⊙ fragFdOwn fd (.own 1) desc ⊙ fragFsEntries dqFs entries)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs
    (bf := fragFdOwn fd (.own 1) desc ⊙ fragFsEntries dqFs entries) hrel_b
  have hne0 := fd_ne_zero_of_pos hfd_pos
  have hslt := slt_zero32_false_of_zeroExtend64 hfd hfd_lt
  have hsfd := fdEntry_of_fragFdOwn hne0
    (bf := fragRegs rb ⊙ fragFsEntries dqFs entries) (rel_perm (perm3_2 _ _ _) hrel_b)
  have hent := entries_of_fragFsEntries
    (bf := fragRegs rb ⊙ fragFdOwn fd (.own 1) desc) (rel_perm (perm3_3 _ _ _) hrel_b)
  let desc' : FdEntry := { desc with offset := newPos }
  let s1 := s.setFs (s.fs.setFd fd (some desc'))
  let sOut := (s1.writeReg64 Reg.x0 (BitVec.ofNat 64 newPos)).advancePC
  have hstd : Syscall.standard s = sOut := by
    rw [standard_eq_of_x8 execLseek hrb hnr rfl]; unfold execLseek
    rw [readReg32_x0 hrb, readReg64_x1 hrb, readReg32_x2 hrb]
    have hk_f : (desc.kind != .localFile) = false := by rw [hkind]; decide
    simp only [hslt, Bool.false_eq_true, ↓reduceIte, hfd, hsfd, hk_f]
    unfold lseekBaseOffset SEEK_SET_W32 SEEK_CUR_W32 SEEK_END_W32 at hbase
    by_cases h0 : rb.x2.truncate 32 == 0#32
    · simp only [h0, ↓reduceIte, Option.some.injEq] at hbase; subst hbase
      rw [eq_of_beq h0]
      have hd0 : (0#32 == 3#32 || 0#32 == 4#32) = false := by decide
      simp only [hd0, beq_self_eq_true, Bool.false_eq_true, ↓reduceIte]
      exact ite_lseek_bounds _ _ _ _ hnew_nonneg hnew_lt
    · by_cases h1 : rb.x2.truncate 32 == 1#32
      · simp only [h0, h1, Bool.false_eq_true, ↓reduceIte, Option.some.injEq] at hbase; subst hbase
        rw [eq_of_beq h1]
        have hd1 : (1#32 == 3#32 || 1#32 == 4#32) = false := by decide
        have hd10 : (1#32 == 0#32) = false := by decide
        simp only [hd1, hd10, beq_self_eq_true, Bool.false_eq_true, ↓reduceIte]
        exact ite_lseek_bounds _ _ _ _ hnew_nonneg hnew_lt
      · by_cases h2 : rb.x2.truncate 32 == 2#32
        · simp only [h0, h1, h2, Bool.false_eq_true, ↓reduceIte, Option.some.injEq] at hbase
          subst hbase
          rw [eq_of_beq h2]
          have hd2 : (2#32 == 3#32 || 2#32 == 4#32) = false := by decide
          have hd20 : (2#32 == 0#32) = false := by decide
          have hd21 : (2#32 == 1#32) = false := by decide
          have hf : s.fs.files desc.path = ({ entries := entries } : FsState).files desc.path := by
            simp [FsState.files, FsState.getEntry, hent]
          rw [hf]; dsimp only [sOut, s1, desc', newPos]
          simp only [hd2, hd20, hd21, beq_self_eq_true, Bool.false_eq_true, ↓reduceIte]
          unfold FsState.fileBytes at hnew_nonneg hnew_lt ⊢
          cases hfe : ({ entries := entries } : FsState).files desc.path with
          | none =>
            simp only [hfe, List.length_nil] at hnew_nonneg hnew_lt ⊢
            exact ite_lseek_bounds _ _ _ _ hnew_nonneg hnew_lt
          | some e =>
            cases e <;> simp only [hfe, List.length_nil] at hnew_nonneg hnew_lt ⊢
            · exact ite_lseek_bounds _ _ _ _ hnew_nonneg hnew_lt
            · exact ite_lseek_bounds _ _ _ _ hnew_nonneg hnew_lt
        · simp [h0, h1, h2] at hbase
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut :=
    evalInst_svc_nomem hstd rfl rfl rfl
  dsimp only; rw [heval]
  refine ⟨hrun, by rw [← hpc]; rfl,
    fragRegs { rb with x0 := BitVec.ofNat 64 newPos } ⊙ fragFdOwn fd (.own 1) desc' ⊙
      fragFsEntries dqFs entries,
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  have p_in (r0 d0 e0 f0 : MachineFrag) : (r0 ⊙ d0 ⊙ e0) ⊙ f0 = d0 ⊙ (r0 ⊙ e0 ⊙ f0) := by ac_rfl
  have p_out (d0 r0 e0 f0 : MachineFrag) : d0 ⊙ (r0 ⊙ e0 ⊙ f0) = r0 ⊙ d0 ⊙ e0 ⊙ f0 := by ac_rfl
  have hs1 := machineRelProp_update_fdOwn (desc' := desc') hne0
    (bf := fragRegs rb ⊙ fragFsEntries dqFs entries ⊙ bf) (rel_perm (p_in _ _ _ _) hrel)
  have hs1' := rel_perm (p_out _ _ _ _) hs1
  rw [perm4_assoc]
  refine upd_regs hs1' ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
  dsimp only [sOut, s1]
  rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
  change { MachineRegs.ofState s with x0 := BitVec.ofNat 64 newPos } = _; rw [hrb]

/-- `SYS_lseek` (`62`) with `whence = SEEK_END` (`2`) on an open `.localFile` descriptor,
    updating `offset := ((fileLen : Int) + rb.x1.toInt).toNat` below `FS_SAFE_MAX_FILESIZE`
    against `fragFsEntries dqFs entries`. -/
theorem step_sys_lseek_end_raw {pc : BitVec 64} {rb : MachineRegs}
    {fd : BitVec 64} {dqFs : Iris.DFrac} {desc : FdEntry} {entries : FsPath → Option FsEntry}
    (halign : pc.toNat % 4 = 0) (hnr : rb.x8 = SYS_LSEEK)
    (hfd : (rb.x0.truncate 32).zeroExtend 64 = fd)
    (hfd_pos : 0 < fd.toNat) (hfd_lt : fd.toNat < 2 ^ 31)
    (hkind : desc.kind = .localFile) (hwhence : rb.x2.truncate 32 = SEEK_END_W32)
    (hnew_nonneg :
      0 ≤ ((({ entries := entries } : FsState).fileBytes desc.path).length : Int) + rb.x1.toInt)
    (hnew_lt :
      ((({ entries := entries } : FsState).fileBytes desc.path).length : Int) + rb.x1.toInt <
        (FS_SAFE_MAX_FILESIZE : Int)) :
    let fileLen := (({ entries := entries } : FsState).fileBytes desc.path).length
    let newPos := ((fileLen : Int) + rb.x1.toInt).toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragFdOwn fd (.own 1) desc) ∗
            ownFrag (fragFsEntries dqFs entries))
      iprop(ownFrag (fragRegs { rb with x0 := BitVec.ofNat 64 newPos }) ∗
            ownFrag (fragFdOwn fd (.own 1) { desc with offset := newPos }) ∗
            ownFrag (fragFsEntries dqFs entries)) :=
  step_sys_lseek_file_raw halign hnr hfd hfd_pos hfd_lt hkind
    (by simp [lseekBaseOffset, hwhence, SEEK_SET_W32, SEEK_CUR_W32, SEEK_END_W32])
    hnew_nonneg hnew_lt

/-- `SYS_lseek` (`62`) on a negative 32-bit descriptor (`W0 <s 0`), returning `-EBADF` in `x0`. -/
theorem step_sys_lseek_neg_ebadf_raw {pc : BitVec 64} {rb : MachineRegs}
    (halign : pc.toNat % 4 = 0) (hnr : rb.x8 = SYS_LSEEK)
    (hneg : (rb.x0.truncate 32).slt 0#32 = true) :
    RawStepAt4 0xd4000001#32 pc
      (ownFrag (fragRegs rb)) (ownFrag (fragRegs { rb with x0 := -EBADF })) :=
  step_sys_nomem_regs_raw halign fun s hrb => by
    rw [standard_eq_of_x8 execLseek hrb hnr rfl]; unfold execLseek; rw [readReg32_x0 hrb]
    simp only [hneg, ↓reduceIte]

end Carbon
