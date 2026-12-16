/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Core.ModelVmSyscalls
public import ProofLib.Core.ModelSyscallsPpoll
import ProofLib.Core.Model

/-!
# Raw Virtual-Memory Syscall Soundness: `mprotect` & `munmap` (`ProofLib.Core.ModelVmProtect`)

- **Layer / Role**: Internal engine VM syscall model (`ProofLib:Proof`, imported **privately** by
  `ProofLib.Logic.Core`).
- **Purpose**: `RawStepAt4` soundness for `SYS_mprotect` (`226`) and `SYS_munmap` (`215` via
  composable `RawMunmapRegion`).
-/

set_option autoImplicit false

@[expose] public section

namespace Carbon

open Arm64

local infixr:65 " ⊙ " => Iris.CMRA.op
private local instance : Std.Associative (α := MachineFrag) Iris.CMRA.op :=
  ⟨fun _ _ _ => Iris.CMRA.assoc.symm⟩
private local instance : Std.Commutative (α := MachineFrag) Iris.CMRA.op :=
  ⟨fun _ _ => Iris.CMRA.comm⟩

/-! ## 1. `SYS_mprotect` (`226`) -/

/-- `SYS_mprotect` (`226`) with `len = 0`: returns `0` without modifying memory when `addr` is
    page-aligned within `[0, USER_VA_LIMIT]` and `prot ∈ {PROT_NONE, PROT_READ | PROT_WRITE}`. -/
theorem step_sys_mprotect_zero_raw {pc : BitVec 64} {rb : MachineRegs}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MPROTECT)
    (hprot : rb.x2 = MMAP_PROT_NONE ∨ rb.x2 = MMAP_PROT_RW)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen0 : rb.x1 = 0#64)
    (hlim : rb.x0.toNat ≤ USER_VA_LIMIT) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb))
      iprop(ownFrag (fragRegs { rb with x0 := 0#64 })) := by
  refine rawStepAt4_of_frag (b := fragRegs rb)
    halign decode_svc0Word .rfl fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := {})
    (by rw [Iris.CMRA.comm, ← MachineFrag.unit_eq, Iris.UCMRA.unit_left_id]; exact hrel_b)
  let sOut := (s.writeReg64 Reg.x0 0#64).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execMprotect s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execMprotect s
      rw [readReg64_x8 hrb, hnr]; rfl
    have huntag : untaggedAddr rb.x0 = rb.x0 := untaggedAddr_of_le_userVaLimit hlim
    rw [hd]; unfold execMprotect
    rw [readReg64_x0 hrb, readReg64_x1 hrb, readReg64_x2 hrb, huntag, hlen0]
    dsimp only
    have hp_ok :
        (rb.x2 != MMAP_PROT_NONE && rb.x2 != MMAP_PROT_RW && rb.x2 != MMAP_PROT_RX) = false := by
      rcases hprot with hp | hp <;> (rw [hp]; decide)
    have hpg_ok : (rb.x0.toNat % PAGE_SIZE != 0) = false := by simp [hpg]
    rw [hp_ok, hpg_ok]
    rfl
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a _; rw [hstd]; rfl
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  rw [heval]
  refine ⟨hrun, by dsimp only [sOut]; simp [CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := 0#64 },
    fun bf hrel => ?_, .rfl⟩
  refine upd_regs hrel ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
  dsimp only [sOut]
  rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64, hrb]; rfl

/-- `SYS_mprotect` (`226`) setting `PROT_NONE` on `fragPtsToUninit rb.x0 size`: charges `0`
    physical memory, refunds `0` physical memory, and produces `fragProtNone rb.x0 size`. -/
theorem step_sys_mprotect_uninit_to_protNone_raw {pc : BitVec 64} {rb : MachineRegs}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MPROTECT)
    (hprot : rb.x2 = MMAP_PROT_NONE)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT) :
    let size := pageAlignUp rb.x1.toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragPtsToUninit rb.x0 size))
      iprop(ownFrag (fragRegs { rb with x0 := 0#64 }) ∗ ownFrag (fragProtNone rb.x0 size)) := by
  intro size
  refine rawStepAt4_of_frag (b := fragRegs rb ⊙ fragPtsToUninit rb.x0 size)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := fragPtsToUninit rb.x0 size) hrel_b
  have hlim_val : USER_VA_LIMIT = 2 ^ 48 := rfl
  have hsize64 : size ≤ 2 ^ 64 := by dsimp only [size] at *; omega
  obtain ⟨hall_nf, hall_mp, _, _⟩ :=
    machineRelProp_setMem_setPerm (s := s) (inTag := false) (outTag := true)
      (addr := rb.x0) (size := size) (bf := fragRegs rb) hsize64 (rel_perm (by ac_rfl) hrel_b)
  let m' := s.mem.setPermNonFrozen rb.x0 size Perm.protNone
  let sOut := ((s.setMem m').writeReg64 Reg.x0 0#64).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execMprotect s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execMprotect s
      rw [readReg64_x8 hrb, hnr]; rfl
    have huntag : untaggedAddr rb.x0 = rb.x0 :=
      untaggedAddr_of_le_userVaLimit (Nat.le_of_add_right_le hlim)
    rw [hd]; unfold execMprotect
    rw [readReg64_x0 hrb, readReg64_x1 hrb, readReg64_x2 hrb, huntag, hprot]
    dsimp only
    have hp_ok :
        (MMAP_PROT_NONE != MMAP_PROT_NONE && MMAP_PROT_NONE != MMAP_PROT_RW &&
          MMAP_PROT_NONE != MMAP_PROT_RX) = false := by
      decide
    have hp_rx : (MMAP_PROT_NONE == MMAP_PROT_RX) = false := by decide
    have hpg_ok : (rb.x0.toNat % PAGE_SIZE != 0) = false := by simp [hpg]
    have hlen_beq : (rb.x1.toNat == 0) = false := Bool.eq_false_iff.mpr fun h => by
      have := eq_of_beq h; omega
    have hlim48 : rb.x0.toNat + pageAlignUp rb.x1.toNat ≤ 2 ^ 48 := hlim
    have hlen_bound : rb.x1.toNat ≤ 2 ^ 64 - PAGE_SIZE := by
      have := le_pageAlignUp rb.x1.toNat
      unfold PAGE_SIZE; omega
    have hsum_lt64 : rb.x0.toNat + pageAlignUp rb.x1.toNat < 2 ^ 64 := by omega
    dsimp only [size] at hall_nf hall_mp
    rw [hp_ok, hpg_ok, hlen_beq, decide_eq_true hlen_bound, decide_eq_true hsum_lt64,
        decide_eq_true hlim48, hp_rx, hall_nf, hall_mp]
    rfl
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a hfr
      rw [hstd]
      exact setPermNonFrozen_preserves_frozen s.mem rb.x0 size Perm.protNone a hfr
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  rw [heval]
  refine ⟨hrun, by dsimp only [sOut]; simp [CpuState.setMem, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := 0#64 } ⊙ fragProtNone rb.x0 size,
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  obtain ⟨_, _, _, hm'⟩ :=
    machineRelProp_setMem_setPerm (s := s) (inTag := false) (outTag := true)
      (addr := rb.x0) (size := size) (bf := fragRegs rb ⊙ bf) hsize64 (rel_perm (by ac_rfl) hrel)
  change MachineRelProp (s.setMem m') (fragProtNone rb.x0 size ⊙ (fragRegs rb ⊙ bf)) at hm'
  rw [show (fragRegs { rb with x0 := 0#64 } ⊙ fragProtNone rb.x0 size) ⊙ bf =
      fragRegs { rb with x0 := 0#64 } ⊙ fragProtNone rb.x0 size ⊙ bf by ac_rfl]
  refine upd_regs (rel_perm (by ac_rfl) hm') ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
  dsimp only [sOut]
  rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
  change { MachineRegs.ofState s with x0 := 0#64 } = _
  rw [hrb]

/-- `SYS_mprotect` (`226`) setting `PROT_READ | PROT_WRITE` on `fragProtNone rb.x0 size`: charges
    `fragPhysMem size` (`countRw = 0`, `.OutOfMemory` unreachable) and produces
    `fragPtsToUninit rb.x0 size`. -/
theorem step_sys_mprotect_protNone_to_uninit_raw {pc : BitVec 64} {rb : MachineRegs}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MPROTECT)
    (hprot : rb.x2 = MMAP_PROT_RW)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT) :
    let size := pageAlignUp rb.x1.toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragProtNone rb.x0 size) ∗ ownFrag (fragPhysMem size))
      iprop(ownFrag (fragRegs { rb with x0 := 0#64 }) ∗ ownFrag (fragPtsToUninit rb.x0 size)) := by
  intro size
  refine rawStepAt4_of_frag (b := fragRegs rb ⊙ fragProtNone rb.x0 size ⊙ fragPhysMem size)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := fragProtNone rb.x0 size ⊙ fragPhysMem size) hrel_b
  have hlim_val : USER_VA_LIMIT = 2 ^ 48 := rfl
  have hsize64 : size ≤ 2 ^ 64 := by dsimp only [size] at *; omega
  obtain ⟨hall_nf, hall_mp, hcnt, _⟩ :=
    machineRelProp_setMem_setPerm (s := s) (inTag := true) (outTag := false)
      (addr := rb.x0) (size := size) (bf := fragRegs rb ⊙ fragPhysMem size) hsize64
      (rel_perm (by ac_rfl) hrel_b)
  have hphys_le : size ≤ s.physMemAvail :=
    (machineRelProp_sub_phys (bf := fragRegs rb ⊙ fragProtNone rb.x0 size)
      (rel_perm (by ac_rfl) hrel_b)).1
  let m' := s.mem.setPermNonFrozen rb.x0 size Perm.rw
  let sOut := (((s.setMem m').setPhysMemAvail (s.physMemAvail - size)).writeReg64
    Reg.x0 0#64).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execMprotect s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execMprotect s
      rw [readReg64_x8 hrb, hnr]; rfl
    have huntag : untaggedAddr rb.x0 = rb.x0 :=
      untaggedAddr_of_le_userVaLimit (Nat.le_of_add_right_le hlim)
    rw [hd]; unfold execMprotect
    rw [readReg64_x0 hrb, readReg64_x1 hrb, readReg64_x2 hrb, huntag, hprot]
    dsimp only
    have hp_ok :
        (MMAP_PROT_RW != MMAP_PROT_NONE && MMAP_PROT_RW != MMAP_PROT_RW &&
          MMAP_PROT_RW != MMAP_PROT_RX) = false := by
      decide
    have hp_rx : (MMAP_PROT_RW == MMAP_PROT_RX) = false := by decide
    have hp_none : (MMAP_PROT_RW == MMAP_PROT_NONE) = false := by decide
    have hpg_ok : (rb.x0.toNat % PAGE_SIZE != 0) = false := by simp [hpg]
    have hlen_beq : (rb.x1.toNat == 0) = false := Bool.eq_false_iff.mpr fun h => by
      have := eq_of_beq h; omega
    have hlim48 : rb.x0.toNat + pageAlignUp rb.x1.toNat ≤ 2 ^ 48 := hlim
    have hlen_bound : rb.x1.toNat ≤ 2 ^ 64 - PAGE_SIZE := by
      have := le_pageAlignUp rb.x1.toNat
      unfold PAGE_SIZE; omega
    have hsum_lt64 : rb.x0.toNat + pageAlignUp rb.x1.toNat < 2 ^ 64 := by omega
    have hcnt0 : s.mem.countRw rb.x0 (pageAlignUp rb.x1.toNat) = 0 := by
      dsimp only [size] at hcnt; simpa using hcnt
    dsimp only [size] at hall_nf hall_mp hphys_le
    rw [hp_ok, hpg_ok, hlen_beq, decide_eq_true hlen_bound, decide_eq_true hsum_lt64,
        decide_eq_true hlim48, hp_rx, hall_nf, hall_mp, hp_none, hcnt0, Nat.sub_zero,
        decide_eq_true hphys_le]
    rfl
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a hfr
      rw [hstd]
      exact setPermNonFrozen_preserves_frozen s.mem rb.x0 size Perm.rw a hfr
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  rw [heval]
  refine ⟨hrun, by dsimp only [sOut]; simp [CpuState.setMem, CpuState.setPhysMemAvail, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := 0#64 } ⊙ fragPtsToUninit rb.x0 size,
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  obtain ⟨_, _, _, hm'⟩ :=
    machineRelProp_setMem_setPerm (s := s) (inTag := true) (outTag := false)
      (addr := rb.x0) (size := size) (bf := fragPhysMem size ⊙ fragRegs rb ⊙ bf) hsize64
      (rel_perm (by ac_rfl) hrel)
  change MachineRelProp (s.setMem m')
    (fragPtsToUninit rb.x0 size ⊙ (fragPhysMem size ⊙ fragRegs rb ⊙ bf)) at hm'
  obtain ⟨_, hm2⟩ := machineRelProp_sub_phys (n := size)
    (bf := fragRegs rb ⊙ fragPtsToUninit rb.x0 size ⊙ bf) (rel_perm (by ac_rfl) hm')
  rw [show (fragRegs { rb with x0 := 0#64 } ⊙ fragPtsToUninit rb.x0 size) ⊙ bf =
      fragRegs { rb with x0 := 0#64 } ⊙ fragPtsToUninit rb.x0 size ⊙ bf by ac_rfl]
  refine upd_regs hm2 ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
  dsimp only [sOut]
  rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
  change { MachineRegs.ofState s with x0 := 0#64 } = _
  rw [hrb]

/-- `SYS_mprotect` (`226`) setting `PROT_READ | PROT_WRITE` on already-writable
    `fragPtsToUninit rb.x0 size`: charges `0` physical memory (`countRw = size`) and preserves
    `fragPtsToUninit rb.x0 size`. -/
theorem step_sys_mprotect_uninit_to_uninit_raw {pc : BitVec 64} {rb : MachineRegs}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MPROTECT)
    (hprot : rb.x2 = MMAP_PROT_RW)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT) :
    let size := pageAlignUp rb.x1.toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragPtsToUninit rb.x0 size))
      iprop(ownFrag (fragRegs { rb with x0 := 0#64 }) ∗ ownFrag (fragPtsToUninit rb.x0 size)) := by
  intro size
  refine rawStepAt4_of_frag (b := fragRegs rb ⊙ fragPtsToUninit rb.x0 size)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := fragPtsToUninit rb.x0 size) hrel_b
  have hlim_val : USER_VA_LIMIT = 2 ^ 48 := rfl
  have hsize64 : size ≤ 2 ^ 64 := by dsimp only [size] at *; omega
  obtain ⟨hall_nf, hall_mp, hcnt, _⟩ :=
    machineRelProp_setMem_setPerm (s := s) (inTag := false) (outTag := false)
      (addr := rb.x0) (size := size) (bf := fragRegs rb) hsize64 (rel_perm (by ac_rfl) hrel_b)
  let m' := s.mem.setPermNonFrozen rb.x0 size Perm.rw
  let sOut := (((s.setMem m').setPhysMemAvail (s.physMemAvail - 0)).writeReg64
    Reg.x0 0#64).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execMprotect s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execMprotect s
      rw [readReg64_x8 hrb, hnr]; rfl
    have huntag : untaggedAddr rb.x0 = rb.x0 :=
      untaggedAddr_of_le_userVaLimit (Nat.le_of_add_right_le hlim)
    rw [hd]; unfold execMprotect
    rw [readReg64_x0 hrb, readReg64_x1 hrb, readReg64_x2 hrb, huntag, hprot]
    dsimp only
    have hp_ok :
        (MMAP_PROT_RW != MMAP_PROT_NONE && MMAP_PROT_RW != MMAP_PROT_RW &&
          MMAP_PROT_RW != MMAP_PROT_RX) = false := by
      decide
    have hp_rx : (MMAP_PROT_RW == MMAP_PROT_RX) = false := by decide
    have hp_none : (MMAP_PROT_RW == MMAP_PROT_NONE) = false := by decide
    have hpg_ok : (rb.x0.toNat % PAGE_SIZE != 0) = false := by simp [hpg]
    have hlen_beq : (rb.x1.toNat == 0) = false := Bool.eq_false_iff.mpr fun h => by
      have := eq_of_beq h; omega
    have hlim48 : rb.x0.toNat + pageAlignUp rb.x1.toNat ≤ 2 ^ 48 := hlim
    have hlen_bound : rb.x1.toNat ≤ 2 ^ 64 - PAGE_SIZE := by
      have := le_pageAlignUp rb.x1.toNat
      unfold PAGE_SIZE; omega
    have hsum_lt64 : rb.x0.toNat + pageAlignUp rb.x1.toNat < 2 ^ 64 := by omega
    have hcnt_sz : s.mem.countRw rb.x0 (pageAlignUp rb.x1.toNat) = pageAlignUp rb.x1.toNat := by
      dsimp only [size] at hcnt; simpa using hcnt
    dsimp only [size] at hall_nf hall_mp
    rw [hp_ok, hpg_ok, hlen_beq, decide_eq_true hlen_bound, decide_eq_true hsum_lt64,
        decide_eq_true hlim48, hp_rx, hall_nf, hall_mp, hp_none, hcnt_sz, Nat.sub_self,
        decide_eq_true (Nat.zero_le s.physMemAvail)]
    rfl
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a hfr
      rw [hstd]
      exact setPermNonFrozen_preserves_frozen s.mem rb.x0 size Perm.rw a hfr
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  rw [heval]
  refine ⟨hrun, by dsimp only [sOut]; simp [CpuState.setMem, CpuState.setPhysMemAvail, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := 0#64 } ⊙ fragPtsToUninit rb.x0 size,
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  obtain ⟨_, _, _, hm'⟩ :=
    machineRelProp_setMem_setPerm (s := s) (inTag := false) (outTag := false)
      (addr := rb.x0) (size := size) (bf := fragRegs rb ⊙ bf) hsize64 (rel_perm (by ac_rfl) hrel)
  change MachineRelProp (s.setMem m')
    (fragPtsToUninit rb.x0 size ⊙ (fragRegs rb ⊙ bf)) at hm'
  have hs_eq : (s.setMem m').setPhysMemAvail (s.physMemAvail - 0) = s.setMem m' := by
    simp only [CpuState.setMem, CpuState.setPhysMemAvail, CpuState.physMemAvail, Nat.sub_zero]
  rw [show (fragRegs { rb with x0 := 0#64 } ⊙ fragPtsToUninit rb.x0 size) ⊙ bf =
      fragRegs { rb with x0 := 0#64 } ⊙ fragPtsToUninit rb.x0 size ⊙ bf by ac_rfl]
  refine upd_regs (s := s.setMem m') (rel_perm (by ac_rfl) hm') ?_
    (by dsimp only [sOut]; rw [hs_eq]; rfl)
    rfl ⟨rfl, rfl⟩
    (by dsimp only [sOut]; rw [hs_eq]; rfl)
    rfl rfl rfl rfl rfl
  dsimp only [sOut]
  rw [hs_eq, MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
  change { MachineRegs.ofState s with x0 := 0#64 } = _
  rw [hrb]

private theorem allPerm_rx_of_fragCodeAt {s : State} {addr : BitVec 64} {bs : List (BitVec 8)}
    {bf : MachineFrag}
    (hlen : bs.length ≤ 2 ^ 64)
    (hrel : MachineRelProp s (fragCodeAt addr bs • bf)) :
    s.mem.allPerm (· == some Perm.rx) addr bs.length = true := by
  have hcode : MachineRelProp s (fragCodeAt addr bs) :=
    machineRelProp_mono hrel ⟨bf, rfl⟩
  refine allPerm_of_pointwise fun i hi => ?_
  let a := addr + BitVec.ofNat 64 i
  have hi_lt : i < 2 ^ 64 := by omega
  have hsub : (a - addr).toNat = i := by
    have ha : a - addr = BitVec.ofNat 64 i := by
      dsimp only [a]
      rw [BitVec.add_comm addr, BitVec.add_sub_cancel]
    rw [ha, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hi_lt]
  have hidx : (a - addr).toNat < bs.length := by rw [hsub]; exact hi
  have hfrag : (fragCodeAt addr bs).codeMem a =
      some (Iris.toAgree (DiscreteVal.mk (bs[(a - addr).toNat]'hidx))) := by
    simp only [fragCodeAt, hlen, hidx, ↓reduceIte, ↓reduceDIte]
  obtain ⟨_, _, hperm, _, _⟩ := hcode.2.2.2.1 a _ hfrag
  simpa [a] using hperm

/-- `SYS_mprotect` (`226`) with `PROT_READ | PROT_EXEC` (`0x5`) on `fragCodeAt rb.x0 bs`
    (`bs.length = pageAlignUp rb.x1.toNat`): returns `0` without modifying memory or charging
    `physMem` (handles both `rb.x1 = 0` and `0 < rb.x1.toNat`). -/
theorem step_sys_mprotect_rx_raw {pc : BitVec 64} {rb : MachineRegs} {bs : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MPROTECT)
    (hprot : rb.x2 = MMAP_PROT_RX)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlim : rb.x0.toNat + pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hbs_len : bs.length = pageAlignUp rb.x1.toNat) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragCodeAt rb.x0 bs))
      iprop(ownFrag (fragRegs { rb with x0 := 0#64 }) ∗ ownFrag (fragCodeAt rb.x0 bs)) := by
  refine rawStepAt4_of_frag (b := fragRegs rb ⊙ fragCodeAt rb.x0 bs)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := fragCodeAt rb.x0 bs) hrel_b
  let sOut := (s.writeReg64 Reg.x0 0#64).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execMprotect s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execMprotect s
      rw [readReg64_x8 hrb, hnr]; rfl
    have huntag : untaggedAddr rb.x0 = rb.x0 :=
      untaggedAddr_of_le_userVaLimit (Nat.le_of_add_right_le hlim)
    rw [hd]; unfold execMprotect
    rw [readReg64_x0 hrb, readReg64_x1 hrb, readReg64_x2 hrb, huntag, hprot]
    dsimp only
    have hp_ok :
        (MMAP_PROT_RX != MMAP_PROT_NONE && MMAP_PROT_RX != MMAP_PROT_RW &&
          MMAP_PROT_RX != MMAP_PROT_RX) = false := by
      decide
    have hpg_ok : (rb.x0.toNat % PAGE_SIZE != 0) = false := by simp [hpg]
    rw [hp_ok, hpg_ok]
    by_cases hlen0 : rb.x1.toNat = 0
    · simp [hlen0, sOut]
    · have hlen_beq : (rb.x1.toNat == 0) = false := Bool.eq_false_iff.mpr fun h =>
        hlen0 (eq_of_beq h)
      have hlim_val : USER_VA_LIMIT = 2 ^ 48 := rfl
      have hlim48 : rb.x0.toNat + pageAlignUp rb.x1.toNat ≤ 2 ^ 48 := hlim
      have hlen_bound : rb.x1.toNat ≤ 2 ^ 64 - PAGE_SIZE := by
        have := le_pageAlignUp rb.x1.toNat
        unfold PAGE_SIZE; omega
      have hsum_lt64 : rb.x0.toNat + pageAlignUp rb.x1.toNat < 2 ^ 64 := by omega
      have hbs64 : bs.length ≤ 2 ^ 64 := by omega
      have hall_rx : s.mem.allPerm (· == some Perm.rx) rb.x0 (pageAlignUp rb.x1.toNat) = true := by
        rw [← hbs_len]
        exact allPerm_rx_of_fragCodeAt hbs64 (rel_perm (by ac_rfl) hrel_b)
      have hp_rx : (MMAP_PROT_RX == MMAP_PROT_RX) = true := by decide
      rw [hlen_beq, decide_eq_true hlen_bound, decide_eq_true hsum_lt64,
          decide_eq_true hlim48, hp_rx, hall_rx]
      rfl
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a _; rw [hstd]; rfl
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  rw [heval]
  refine ⟨hrun, by dsimp only [sOut]; simp [CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := 0#64 } ⊙ fragCodeAt rb.x0 bs,
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  rw [show (fragRegs { rb with x0 := 0#64 } ⊙ fragCodeAt rb.x0 bs) ⊙ bf =
      fragRegs { rb with x0 := 0#64 } ⊙ (fragCodeAt rb.x0 bs ⊙ bf) by ac_rfl]
  refine upd_regs (rel_perm (by ac_rfl) hrel) ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
  dsimp only [sOut]
  rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64, hrb]; rfl

/-! ## 2. Composable `RawMunmapRegion` & `SYS_munmap` (`215`) -/

/-- Composable region witness over `[addr, addr + size)` with writable physical-byte count `refund`
    (`countRw addr size = refund`), covering `ptsToUninit`, `ptsToLazyFree`, `protNoneRange`,
    `ptsTo .full`, and contiguous concatenations. -/
inductive RawMunmapRegion : MachineFrag → BitVec 64 → Nat → Nat → Prop where
  | zero (addr : BitVec 64) :
      RawMunmapRegion {} addr 0 0
  | uninit (addr : BitVec 64) (len : Nat) (hlen : len ≤ 2 ^ 64) :
      RawMunmapRegion (fragPtsToUninit addr len) addr len len
  | lazyFree (addr : BitVec 64) (len : Nat) (hlen : len ≤ 2 ^ 64) :
      RawMunmapRegion (fragLazyFree addr len) addr len len
  | protNone (addr : BitVec 64) (len : Nat) (hlen : len ≤ 2 ^ 64) :
      RawMunmapRegion (fragProtNone addr len) addr len 0
  | ptsTo (addr : BitVec 64) (bs : List (BitVec 8)) (hlen : bs.length ≤ 2 ^ 64) :
      RawMunmapRegion (fragPtsTo addr (.own 1) bs) addr bs.length bs.length
  | sep {f1 f2 : MachineFrag} {addr : BitVec 64} {n1 n2 r1 r2 : Nat}
      (h1 : RawMunmapRegion f1 addr n1 r1)
      (h2 : RawMunmapRegion f2 (addr + BitVec.ofNat 64 n1) n2 r2)
      (hsum : n1 + n2 ≤ 2 ^ 64) :
      RawMunmapRegion (f1 ⊙ f2) addr (n1 + n2) (r1 + r2)

theorem rawMunmapRegion_bounds {f : MachineFrag} {addr : BitVec 64} {size refund : Nat}
    (h : RawMunmapRegion f addr size refund) :
    size ≤ 2 ^ 64 ∧ refund ≤ size := by
  induction h with
  | zero => omega
  | uninit _ _ hlen => exact ⟨hlen, Nat.le_refl _⟩
  | lazyFree _ _ hlen => exact ⟨hlen, Nat.le_refl _⟩
  | protNone _ _ hlen => exact ⟨hlen, Nat.zero_le _⟩
  | ptsTo _ _ hlen => exact ⟨hlen, Nat.le_refl _⟩
  | sep _ _ hsum ih1 ih2 => exact ⟨hsum, by omega⟩

def permOfDataExclTag : DataExclTag → Perm
  | .uninit | .lazyFree => Perm.rw
  | .protNone => Perm.protNone

structure IsExclDataFrag (g : MachineFrag) (addr : BitVec 64) (size : Nat) : Prop where
  hsize   : size ≤ 2 ^ 64
  hregs   : g.regs = none
  htp     : g.tpidr = none
  hcode   : g.codeMem = fun _ => none
  hanon   : g.anonMem = fun _ => none
  hbrk    : g.brk = none
  hphys   : g.physBudget = ⟨0⟩
  hfds    : g.fds = fun _ => none
  hfdc    : g.fdCredit = ⟨0⟩
  hin     : g.stdin = none
  hout    : g.stdout = none
  herr    : g.stderr = none
  hfs     : g.fsEntries = none
  hvas    : g.vaSlots = {}
  hsa     : g.sigActions = none
  hsas    : g.sigAltStack = none
  hexcl   : g.exclBound = ⟨none⟩
  horacle : g.oracle = none
  horacleIdx : g.oracleIdx = none
  hsm     : g.sigMask = none
  hsp     : g.sigPending = none
  hdata_in : ∀ a, (a - addr).toNat < size → ∃ tag : DataExclTag, g.dataMem a = some (.inl (.excl ⟨tag⟩))
  hdata_out : ∀ a, ¬ (a - addr).toNat < size → g.dataMem a = none

theorem isExclDataFrag_of_rawMunmapRegion {f bf : MachineFrag} {s : State}
    {addr : BitVec 64} {size refund : Nat}
    (hr : RawMunmapRegion f addr size refund)
    (hrel : MachineRelProp s (f ⊙ bf)) :
    ∃ g : MachineFrag,
      IsExclDataFrag g addr size ∧
      s.mem.countRw addr size = refund ∧
      MachineRelProp s (g ⊙ bf) := by
  induction hr generalizing bf with
  | zero addr =>
    exact ⟨{}, ⟨by omega, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl,
      rfl, rfl, rfl, rfl, fun _ h => absurd h (Nat.not_lt_zero _), fun _ _ => rfl⟩, rfl, hrel⟩
  | uninit addr len hlen =>
    obtain ⟨_, _, hcnt, _⟩ :=
      machineRelProp_setMem_setPerm (s := s) (inTag := false) (outTag := false)
        (addr := addr) (size := len) (bf := bf) hlen hrel
    refine ⟨fragPtsToUninit addr len,
      ⟨hlen, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl,
       rfl, rfl, rfl, rfl, fun a hlt => ⟨.uninit, by simp only [fragPtsToUninit, hlen, hlt, ↓reduceIte]⟩,
       fun a hnlt => by simp only [fragPtsToUninit, hlen, hnlt, ↓reduceIte]⟩,
      by simpa using hcnt, hrel⟩
  | lazyFree addr len hlen =>
    have hr_lf : MachineRelProp s (fragLazyFree addr len) := machineRelProp_mono hrel ⟨bf, rfl⟩
    have hcnt : s.mem.countRw addr len = len := by
      refine countPerm_eq_len_of_pointwise fun i hi => ?_
      let a := addr + BitVec.ofNat 64 i
      have hsub : (a - addr).toNat = i := by
        have hd : a - addr = BitVec.ofNat 64 i := by
          dsimp only [a]; rw [BitVec.add_comm addr, BitVec.add_sub_cancel]
        rw [hd, BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega)]
      have hlt : (a - addr).toNat < len := by omega
      have hda : (fragLazyFree addr len).dataMem a = some (.inl (.excl ⟨.lazyFree⟩)) := by
        simp only [fragLazyFree, hlen, hlt, ↓reduceIte]
      have hp : s.mem.perm a = some Perm.rw := hr_lf.2.2.1 a _ hda
      rw [hp]; rfl
    refine ⟨fragLazyFree addr len,
      ⟨hlen, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl,
       rfl, rfl, rfl, rfl, fun a hlt => ⟨.lazyFree, by simp only [fragLazyFree, hlen, hlt, ↓reduceIte]⟩,
       fun a hnlt => by simp only [fragLazyFree, hlen, hnlt, ↓reduceIte]⟩,
      hcnt, hrel⟩
  | protNone addr len hlen =>
    obtain ⟨_, _, hcnt, _⟩ :=
      machineRelProp_setMem_setPerm (s := s) (inTag := true) (outTag := true)
        (addr := addr) (size := len) (bf := bf) hlen hrel
    refine ⟨fragProtNone addr len,
      ⟨hlen, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl,
       rfl, rfl, rfl, rfl, fun a hlt => ⟨.protNone, by simp only [fragProtNone, hlen, hlt, ↓reduceIte]⟩,
       fun a hnlt => by simp only [fragProtNone, hlen, hnlt, ↓reduceIte]⟩,
      by simpa using hcnt, hrel⟩
  | ptsTo addr bs hlen =>
    obtain ⟨_, _, hrel_u⟩ := ptsTo_full_cells_of_rel hlen hrel
    obtain ⟨_, _, hcnt, _⟩ :=
      machineRelProp_setMem_setPerm (s := s) (inTag := false) (outTag := false)
        (addr := addr) (size := bs.length) (bf := bf) hlen hrel_u
    refine ⟨fragPtsToUninit addr bs.length,
      ⟨hlen, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl,
       rfl, rfl, rfl, rfl, fun a hlt => ⟨.uninit, by simp only [fragPtsToUninit, hlen, hlt, ↓reduceIte]⟩,
       fun a hnlt => by simp only [fragPtsToUninit, hlen, hnlt, ↓reduceIte]⟩,
      by simpa using hcnt, hrel_u⟩
  | @sep f1 f2 addr n1 n2 r1 r2 _ _ hsum ih1 ih2 =>
    obtain ⟨g1, hg1, hcnt1, hrel1⟩ := ih1 (bf := f2 ⊙ bf) (rel_perm (by ac_rfl) hrel)
    obtain ⟨g2, hg2, hcnt2, hrel2⟩ := ih2 (bf := g1 ⊙ bf) (rel_perm (by ac_rfl) hrel1)
    refine ⟨g1 ⊙ g2, ?_, ?_, rel_perm (by ac_rfl) hrel2⟩
    · refine ⟨hsum,
        by simp [hg1.hregs, hg2.hregs, opt_none_op],
        by simp [hg1.htp, hg2.htp, opt_none_op],
        by simp [hg1.hcode, hg2.hcode, dfun_none_op],
        by simp [hg1.hanon, hg2.hanon, dfun_none_op],
        by simp [hg1.hbrk, hg2.hbrk, opt_none_op],
        by simp [hg1.hphys, hg2.hphys],
        by simp [hg1.hfds, hg2.hfds, dfun_none_op],
        by simp [hg1.hfdc, hg2.hfdc],
        by simp [hg1.hin, hg2.hin, opt_none_op],
        by simp [hg1.hout, hg2.hout, opt_none_op],
        by simp [hg1.herr, hg2.herr, opt_none_op],
        by simp [hg1.hfs, hg2.hfs, opt_none_op],
        by simp [hg1.hvas, hg2.hvas, vaAccount_zero_op],
        by simp [hg1.hsa, hg2.hsa, opt_none_op],
        by simp [hg1.hsas, hg2.hsas, opt_none_op],
        by simp [hg1.hexcl, hg2.hexcl, exclBound_none_op],
        by simp [hg1.horacle, hg2.horacle, opt_none_op],
        by simp [hg1.horacleIdx, hg2.horacleIdx, opt_none_op],
        by simp [hg1.hsm, hg2.hsm, opt_none_op],
        by simp [hg1.hsp, hg2.hsp, opt_none_op],
        fun a hlt => ?_, fun a hnlt => ?_⟩
      · have hiff := (sub_add_ofNat_toNat_lt_iff (a := a) (addr := addr) hsum).1
        by_cases hlt1 : (a - addr).toNat < n1
        · obtain ⟨tag, ht1⟩ := hg1.hdata_in a hlt1
          have hnlt2 : ¬ (a - (addr + BitVec.ofNat 64 n1)).toNat < n2 := by
            rw [hiff]; omega
          have ht2 := hg2.hdata_out a hnlt2
          refine ⟨tag, ?_⟩
          change g1.dataMem a • g2.dataMem a = _
          rw [ht1, ht2]; rfl
        · have hlt2 : (a - (addr + BitVec.ofNat 64 n1)).toNat < n2 := by
            rw [hiff]; omega
          obtain ⟨tag, ht2⟩ := hg2.hdata_in a hlt2
          have ht1 := hg1.hdata_out a hlt1
          refine ⟨tag, ?_⟩
          change g1.dataMem a • g2.dataMem a = _
          rw [ht1, ht2, opt_none_op]
      · have hiff := (sub_add_ofNat_toNat_lt_iff (a := a) (addr := addr) hsum).1
        have hn1 : ¬ (a - addr).toNat < n1 := by omega
        have hn2 : ¬ (a - (addr + BitVec.ofNat 64 n1)).toNat < n2 := by
          rw [hiff]; omega
        change g1.dataMem a • g2.dataMem a = none
        rw [hg1.hdata_out a hn1, hg2.hdata_out a hn2]; rfl
    · unfold Mem.countRw at hcnt1 hcnt2 ⊢
      rw [countPerm_add, hcnt1, hcnt2]

/-- Frame-preserving `unmapNonFrozen` soundness for any `RawMunmapRegion`: establishes that `[addr,
    addr + size)` is non-frozen and fully mapped, has writable count `refund`, becomes `canMap`
    after `unmapNonFrozen`, and leaves `MachineRelProp (s.setMem (s.mem.unmapNonFrozen addr size)) bf`. -/
theorem rawMunmapRegion_sound {f bf : MachineFrag} {s : State}
    {addr : BitVec 64} {size refund : Nat}
    (hr : RawMunmapRegion f addr size refund)
    (hrel : MachineRelProp s (f ⊙ bf)) :
    size ≤ 2 ^ 64 ∧
    refund ≤ size ∧
    s.mem.allPerm (fun p => !p.frozen) addr size = true ∧
    s.mem.allPerm (·.mapped) addr size = true ∧
    s.mem.countRw addr size = refund ∧
    (s.mem.unmapNonFrozen addr size).canMap addr size = true ∧
    VaSlotsRel s.mem bf.vaSlots ∧
    MachineRelProp (s.setMem (s.mem.unmapNonFrozen addr size)) bf := by
  obtain ⟨hsize64, href_le⟩ := rawMunmapRegion_bounds hr
  obtain ⟨g, hg, hcnt, hrel_g⟩ := isExclDataFrag_of_rawMunmapRegion hr hrel
  have hr_only_g : MachineRelProp s g := machineRelProp_mono hrel_g ⟨bf, rfl⟩
  have hpoint : ∀ i, i < size → ∃ tag : DataExclTag, s.mem.perm (addr + BitVec.ofNat 64 i) = some (permOfDataExclTag tag) := by
    intro i hi
    let a := addr + BitVec.ofNat 64 i
    have hsub : (a - addr).toNat = i := by
      have hd : a - addr = BitVec.ofNat 64 i := by
        dsimp only [a]; rw [BitVec.add_comm addr, BitVec.add_sub_cancel]
      rw [hd, BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega)]
    obtain ⟨tag, hga⟩ := hg.hdata_in a (by omega)
    have hdc := hr_only_g.2.2.1 a _ hga
    refine ⟨tag, ?_⟩
    cases tag with
    | uninit => exact hdc.1
    | protNone => exact hdc.1
    | lazyFree => exact hdc
  have hall_nf : s.mem.allPerm (fun p => !p.frozen) addr size = true := by
    apply allPerm_of_pointwise
    intro i hi; obtain ⟨tag, hp⟩ := hpoint i hi; rw [hp]; cases tag <;> rfl
  have hall_mp : s.mem.allPerm (·.mapped) addr size = true := by
    apply allPerm_of_pointwise
    intro i hi; obtain ⟨tag, hp⟩ := hpoint i hi; rw [hp]; cases tag <;> rfl
  let m' := s.mem.unmapNonFrozen addr size
  have hcanMap : m'.canMap addr size = true := by
    apply allPerm_of_pointwise
    intro i hi
    obtain ⟨tag, hp⟩ := hpoint i hi
    let a := addr + BitVec.ofNat 64 i
    have hsub : (a - addr).toNat = i := by
      have hd : a - addr = BitVec.ofNat 64 i := by
        dsimp only [a]; rw [BitVec.add_comm addr, BitVec.add_sub_cancel]
      rw [hd, BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega)]
    have hlt : (a - addr).toNat < size := by omega
    have hnf : (s.mem.perm a).frozen = false := by
      dsimp only [a]; rw [hp]; cases tag <;> rfl
    have hm'_none : m'.cells a = none := by
      change (if (a - addr).toNat < size && !(s.mem.perm a).frozen then none else s.mem.cells a) = none
      rw [hnf]
      simp only [hlt, decide_true, Bool.not_false, Bool.and_self, ↓reduceIte]
    show (!(m'.perm a).mapped) = true
    simp [Mem.perm, hm'_none]
  rcases hrel_g with ⟨hr_regs, hr_tp, hr_data, hr_code, hr_anon, hr_brk, hr_phys,
                      hr_fds, hr_fdc, hr_in, hr_out, hr_err, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl,
                      hr_or, hr_oi, hr_sm, hr_sp⟩
  have hvas0 : VaSlotsRel s.mem bf.vaSlots := by
    simpa [hg.hvas, vaAccount_zero_op] using hr_vas
  refine ⟨hsize64, href_le, hall_nf, hall_mp, hcnt, hcanMap, hvas0, ?_⟩
  refine ⟨by simpa [hg.hregs, opt_none_op] using hr_regs,
          by simpa [CpuState.setMem, hg.htp, opt_none_op] using hr_tp,
          ?_,
          by
            have hcode_bf : ∀ a ag, bf.codeMem a = some ag →
                ∃ b : BitVec 8, ag = Iris.toAgree ⟨b⟩ ∧
                  s.mem.perm a = some Perm.rx ∧ s.mem.isLazyFree a = false ∧ s.mem.read8 a = b := by
              intro a ag hc
              exact hr_code a ag (by simpa [hg.hcode, dfun_none_op] using hc)
            intro a ag hc
            exact codeMem_rel_of_preserves_frozen
              (unmapNonFrozen_preserves_frozen s.mem addr size) hcode_bf a ag hc,
          ?_,
          by simpa [CpuState.setMem, CpuState.brkStart, CpuState.brk, hg.hbrk, opt_none_op] using hr_brk,
          by simpa [CpuState.setMem, CpuState.physMemAvail, hg.hphys, natAdd_zero_op] using hr_phys,
          by intro fd x hc; exact hr_fds fd x (by simpa [hg.hfds, dfun_none_op] using hc),
          by simpa [CpuState.setMem, CpuState.fs, hg.hfdc, natAdd_zero_op] using hr_fdc,
          by simpa [CpuState.setMem, CpuState.fs, hg.hin, opt_none_op] using hr_in,
          by simpa [CpuState.setMem, CpuState.trace, hg.hout, opt_none_op] using hr_out,
          by simpa [CpuState.setMem, CpuState.trace, hg.herr, opt_none_op] using hr_err,
          by simpa [CpuState.setMem, CpuState.fs, hg.hfs, opt_none_op] using hr_fs,
          ?_,
          by simpa [CpuState.setMem, CpuState.sigActions, hg.hsa, opt_none_op] using hr_sa,
          by simpa [CpuState.setMem, CpuState.sigAltStack, hg.hsas, opt_none_op] using hr_sas,
          by intro k hk; exact hr_excl k (by simpa [hg.hexcl, exclBound_none_op] using hk),
          by simpa [CpuState.setMem, CpuState.oracle, hg.horacle, opt_none_op] using hr_or,
          by simpa [CpuState.setMem, CpuState.oracleIdx, hg.horacleIdx, opt_none_op] using hr_oi,
          by simpa [CpuState.setMem, CpuState.sigMask, hg.hsm, opt_none_op] using hr_sm,
          by simpa [CpuState.setMem, CpuState.sigPending, hg.hsp, opt_none_op] using hr_sp⟩
  · -- `dataMem`
    intro a c hc
    by_cases hidx : (a - addr).toNat < size
    · obtain ⟨tag, hga⟩ := hg.hdata_in a hidx
      have hcell : ∀ c0,
          Iris.CMRA.op (some (.inl (.excl (DiscreteVal.mk tag)) : DataCellUR)) (bf.dataMem a) = some c0 →
            DataCellRel s.mem a c0 := by
        intro c0 hc0
        apply hr_data a c0
        change g.dataMem a • bf.dataMem a = some c0
        rw [hga]; exact hc0
      have hbfa : bf.dataMem a = none := by
        cases tag with
        | uninit => exact (dataCellRel_op_uninit_frame_none hcell).1
        | protNone => exact (dataCellRel_op_protNone_frame_none hcell).1
        | lazyFree => exact (dataCellRel_op_lazyFree_frame_none hcell).1
      rw [hbfa] at hc; cases hc
    · have hga := hg.hdata_out a hidx
      have hdc : DataCellRel s.mem a c := by
        apply hr_data a c
        change g.dataMem a • bf.dataMem a = some c
        rw [hga, opt_none_op]; exact hc
      have hm'_cell : m'.cells a = s.mem.cells a := by
        change (if (a - addr).toNat < size && !(s.mem.perm a).frozen then none else s.mem.cells a) = _
        simp only [hidx, decide_false, Bool.false_and, Bool.false_eq_true, ↓reduceIte]
      exact dataCellRel_congr_cells hm'_cell hdc
  · -- `anonMem`
    intro a ag hc
    have h2 : (g ⊙ bf).anonMem a = some ag := by simpa [hg.hanon, dfun_none_op] using hc
    obtain ⟨hag, han⟩ := hr_anon a ag h2
    refine ⟨hag, fun hmp => ?_⟩
    dsimp only [CpuState.setMem] at hmp ⊢
    by_cases hcond : ((a - addr).toNat < size && !(s.mem.perm a).frozen) = true
    · have hm'_none : m'.cells a = none := by
        change (if (a - addr).toNat < size && !(s.mem.perm a).frozen then none else s.mem.cells a) = none
        rw [hcond]; rfl
      dsimp only [m'] at hm'_none
      simp [Mem.perm, hm'_none] at hmp
    · have hm'_eq : m'.cells a = s.mem.cells a := by
        change (if (a - addr).toNat < size && !(s.mem.perm a).frozen then none else s.mem.cells a) = _
        split
        · next htrue => exact absurd htrue hcond
        · rfl
      dsimp only [m'] at hm'_eq
      have hmp0 : (s.mem.perm a).mapped = true := by simpa [Mem.perm, hm'_eq] using hmp
      simpa [Mem.isAnon, hm'_eq] using han hmp0
  · -- `vaSlots`
    refine vaSlotsRel_mono_mem hvas0 fun a hp0 => ?_
    dsimp only [CpuState.setMem]
    by_cases hcond : ((a - addr).toNat < size && !(s.mem.perm a).frozen) = true
    · have hm'_none : m'.cells a = none := by
        change (if (a - addr).toNat < size && !(s.mem.perm a).frozen then none else s.mem.cells a) = none
        rw [hcond]; rfl
      dsimp only [m'] at hm'_none
      simp [Mem.perm, hm'_none]
    · have hm'_eq : m'.cells a = s.mem.cells a := by
        change (if (a - addr).toNat < size && !(s.mem.perm a).frozen then none else s.mem.cells a) = _
        split
        · next htrue => exact absurd htrue hcond
        · rfl
      dsimp only [m'] at hm'_eq
      simpa [Mem.perm, hm'_eq] using hp0

/-- `SYS_munmap` (`215`) over any owned `RawMunmapRegion f rb.x0 (pageAlignUp rb.x1.toNat) refund`:
    unmaps `[rb.x0, rb.x0 + size)`, refunds `fragPhysMem refund`, and sets `X0 := 0`. -/
theorem step_sys_munmap_raw {pc : BitVec 64} {rb : MachineRegs} {f : MachineFrag} {refund : Nat}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MUNMAP)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hreg : RawMunmapRegion f rb.x0 (pageAlignUp rb.x1.toNat) refund) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag f)
      iprop(ownFrag (fragRegs { rb with x0 := 0#64 }) ∗ ownFrag (fragPhysMem refund)) := by
  let size := pageAlignUp rb.x1.toNat
  refine rawStepAt4_of_frag (b := fragRegs rb ⊙ f)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := f) hrel_b
  obtain ⟨_, _, hall_nf, _, hcnt, _, _, _⟩ :=
    rawMunmapRegion_sound (bf := fragRegs rb) hreg (rel_perm (by ac_rfl) hrel_b)
  let m' := s.mem.unmapNonFrozen rb.x0 size
  let sOut := (((s.setMem m').setPhysMemAvail (s.physMemAvail + refund)).writeReg64
    Reg.x0 0#64).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execMunmap s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execMunmap s
      rw [readReg64_x8 hrb, hnr]; rfl
    have huntag : untaggedAddr rb.x0 = rb.x0 :=
      untaggedAddr_of_le_userVaLimit (Nat.le_of_add_right_le hlim)
    rw [hd]; unfold execMunmap
    rw [readReg64_x0 hrb, readReg64_x1 hrb, huntag]
    dsimp only
    have hpg_ok : (rb.x0.toNat % PAGE_SIZE != 0) = false := by simp [hpg]
    have hlen_beq : (rb.x1.toNat == 0) = false := Bool.eq_false_iff.mpr fun h => by
      have := eq_of_beq h; omega
    have hlim48 : rb.x0.toNat + pageAlignUp rb.x1.toNat ≤ 2 ^ 48 := hlim
    rw [hpg_ok, hlen_beq, decide_eq_true hlim48, hall_nf, hcnt]
    rfl
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a hfr
      rw [hstd]
      exact unmapNonFrozen_preserves_frozen s.mem rb.x0 size a hfr
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  rw [heval]
  refine ⟨hrun, by dsimp only [sOut]; simp [CpuState.setMem, CpuState.setPhysMemAvail, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := 0#64 } ⊙ fragPhysMem refund,
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  obtain ⟨_, _, _, _, _, _, _, hm1⟩ :=
    rawMunmapRegion_sound (bf := fragRegs rb ⊙ bf) hreg (rel_perm (by ac_rfl) hrel)
  have hm2 := machineRelProp_add_phys (n := refund) hm1
  rw [show (fragRegs { rb with x0 := 0#64 } ⊙ fragPhysMem refund) ⊙ bf =
      fragRegs { rb with x0 := 0#64 } ⊙ fragPhysMem refund ⊙ bf by ac_rfl]
  refine upd_regs (rel_perm (by ac_rfl) hm2) ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
  dsimp only [sOut]
  rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
  change { MachineRegs.ofState s with x0 := 0#64 } = _
  rw [hrb]

/-- `SYS_munmap` (`215`) over an owned `RawMunmapRegion f rb.x0 size refund` paired with its
    redeemable `fragVmaTokenAt g rb.x0 size`: unmaps `[rb.x0, rb.x0 + size)`, refunds both
    `fragPhysMem refund` and `fragVaSlotsAt g 2`, and sets `X0 := 0`. -/
theorem step_sys_munmap_vma_raw_at (g : VaGranularity) {pc : BitVec 64} {rb : MachineRegs}
    {f : MachineFrag} {refund : Nat}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MUNMAP)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hreg : RawMunmapRegion f rb.x0 (pageAlignUp rb.x1.toNat) refund) :
    let size := pageAlignUp rb.x1.toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag f ∗ ownFrag (fragVmaTokenAt g rb.x0 size))
      iprop(ownFrag (fragRegs { rb with x0 := 0#64 }) ∗ ownFrag (fragPhysMem refund) ∗
            ownFrag (fragVaSlotsAt g 2)) := by
  intro size
  refine rawStepAt4_of_frag (b := fragRegs rb ⊙ f ⊙ fragVmaTokenAt g rb.x0 size)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := f ⊙ fragVmaTokenAt g rb.x0 size) hrel_b
  obtain ⟨_, _, hall_nf, _, hcnt, _, _, _⟩ :=
    rawMunmapRegion_sound (bf := fragRegs rb ⊙ fragVmaTokenAt g rb.x0 size) hreg
      (rel_perm (by ac_rfl) hrel_b)
  let m' := s.mem.unmapNonFrozen rb.x0 size
  let sOut := (((s.setMem m').setPhysMemAvail (s.physMemAvail + refund)).writeReg64
    Reg.x0 0#64).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execMunmap s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execMunmap s
      rw [readReg64_x8 hrb, hnr]; rfl
    have huntag : untaggedAddr rb.x0 = rb.x0 :=
      untaggedAddr_of_le_userVaLimit (Nat.le_of_add_right_le hlim)
    rw [hd]; unfold execMunmap
    rw [readReg64_x0 hrb, readReg64_x1 hrb, huntag]
    dsimp only
    have hpg_ok : (rb.x0.toNat % PAGE_SIZE != 0) = false := by simp [hpg]
    have hlen_beq : (rb.x1.toNat == 0) = false := Bool.eq_false_iff.mpr fun h => by
      have := eq_of_beq h; omega
    have hlim48 : rb.x0.toNat + pageAlignUp rb.x1.toNat ≤ 2 ^ 48 := hlim
    rw [hpg_ok, hlen_beq, decide_eq_true hlim48, hall_nf, hcnt]
    rfl
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a hfr; rw [hstd]; exact unmapNonFrozen_preserves_frozen s.mem rb.x0 size a hfr
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  rw [heval]
  refine ⟨hrun, by dsimp only [sOut]; simp [CpuState.setMem, CpuState.setPhysMemAvail, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := 0#64 } ⊙ fragPhysMem refund ⊙ fragVaSlotsAt g 2,
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  obtain ⟨_, _, _, _, _, _, hvas0, hm1⟩ :=
    rawMunmapRegion_sound (bf := fragVmaTokenAt g rb.x0 size ⊙ (fragRegs rb ⊙ bf)) hreg
      (rel_perm (by ac_rfl) hrel)
  have hm1_base : MachineRelProp (s.setMem m') (fragRegs rb ⊙ bf) :=
    machineRelProp_mono (rel_perm (by ac_rfl) hm1) ⟨fragVmaTokenAt g rb.x0 size, rfl⟩
  have hvas_out : VaSlotsRel m' ((fragVaSlotsAt g 2).vaSlots • (fragRegs rb ⊙ bf).vaSlots) := by
    refine vaSlotsRel_redeem_vmaToken_at (g := g) hvas0 (pageAlignUp_pos hlen_pos) (fun a hlt => ?_) (fun a hp0 => ?_)
    · have ha_eq : rb.x0 + BitVec.ofNat 64 (a - rb.x0).toNat = a := by
        have h1 : BitVec.ofNat 64 (a - rb.x0).toNat = a - rb.x0 :=
          (BitVec.ofNat_toNat 64 (a - rb.x0)).trans (BitVec.setWidth_eq _)
        rw [h1, BitVec.add_comm rb.x0, BitVec.sub_add_cancel]
      have hnf : (!(s.mem.perm a).frozen) = true := by
        have hp := pointwise_of_allPerm hall_nf hlt
        rwa [ha_eq] at hp
      have hm'_none : m'.cells a = none := by
        change (if (a - rb.x0).toNat < size && !(s.mem.perm a).frozen then none else s.mem.cells a) = none
        rw [hnf]; simp only [hlt, decide_true, Bool.and_self, ↓reduceIte]
      simp [Mem.perm, hm'_none]
    · by_cases hcond : ((a - rb.x0).toNat < size && !(s.mem.perm a).frozen) = true
      · have hm'_none : m'.cells a = none := by
          change (if (a - rb.x0).toNat < size && !(s.mem.perm a).frozen then none else s.mem.cells a) = none
          rw [hcond]; rfl
        simp [Mem.perm, hm'_none]
      · have hm'_eq : m'.cells a = s.mem.cells a := by
          change (if (a - rb.x0).toNat < size && !(s.mem.perm a).frozen then none else s.mem.cells a) = _
          split
          · next htrue => exact absurd htrue hcond
          · rfl
        simpa [Mem.perm, hm'_eq] using hp0
  have hm1_va := machineRelProp_insert_vaSlots_at hm1_base hvas_out
  have hm2 := machineRelProp_add_phys (n := refund) hm1_va
  rw [show (fragRegs { rb with x0 := 0#64 } ⊙ fragPhysMem refund ⊙ fragVaSlotsAt g 2) ⊙ bf =
      fragRegs { rb with x0 := 0#64 } ⊙ (fragPhysMem refund ⊙ fragVaSlotsAt g 2 ⊙ bf) by ac_rfl]
  refine upd_regs (rel_perm (by ac_rfl) hm2) ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
  dsimp only [sOut]
  rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
  change { MachineRegs.ofState s with x0 := 0#64 } = _
  rw [hrb]

theorem step_sys_munmap_vma_raw {pc : BitVec 64} {rb : MachineRegs} {f : MachineFrag} {refund : Nat}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MUNMAP)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hreg : RawMunmapRegion f rb.x0 (pageAlignUp rb.x1.toNat) refund) :
    let size := pageAlignUp rb.x1.toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag f ∗ ownFrag (fragVmaToken rb.x0 size))
      iprop(ownFrag (fragRegs { rb with x0 := 0#64 }) ∗ ownFrag (fragPhysMem refund) ∗
            ownFrag (fragVaSlots 2)) :=
  step_sys_munmap_vma_raw_at .gib64 halign hnr hpg hlen_pos hlim hreg

end Carbon
