/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Core.ModelVmProtect
import ProofLib.Core.Model

/-!
# Raw Virtual-Memory Syscall Soundness: `MAP_FIXED` `mmap` & `mremap` (`ProofLib.Core.ModelVmRemap`)

- **Layer / Role**: Internal engine VM syscall model (`ProofLib:Proof`, imported **privately** by
  `ProofLib.Logic.Core`).
- **Purpose**: `RawStepAt4` soundness for `MAP_FIXED` `SYS_mmap` (`222`) and `MREMAP_MAYMOVE`
  `SYS_mremap` (`216`).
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

/-! ## 1. `MAP_FIXED` `SYS_mmap` (`222`) -/

/-- In-place `mapZero` after `unmapNonFrozen` on an already-mapped `[addr, addr + size)` range:
    consumes **zero** `vaSlots` because every slot `j` unmapped in `s.mem` was already disjoint
    from `[addr, addr + size)`. -/
theorem machineRelProp_setMem_mapZero_inplace {s : State} {addr : BitVec 64} {size : Nat}
    {bf : MachineFrag}
    (hsize64 : size ≤ 2 ^ 64)
    (hall_mp : s.mem.allPerm (·.mapped) addr size = true)
    (hcanMap1 : (s.mem.unmapNonFrozen addr size).canMap addr size = true)
    (hvas0 : VaSlotsRel s.mem bf.vaSlots)
    (hrel1 : MachineRelProp (s.setMem (s.mem.unmapNonFrozen addr size)) bf) :
    MachineRelProp (s.setMem ((s.mem.unmapNonFrozen addr size).mapZero addr size))
      (fragPtsToUninit addr size ⊙ fragAnonRange addr size ⊙ bf) := by
  let m1 := s.mem.unmapNonFrozen addr size
  let m2 := m1.mapZero addr size
  rcases hrel1 with ⟨hr_regs, hr_tp, hr_data, hr_code, hr_anon, hr_brk, hr_phys,
                     hr_fds, hr_fdc, hr_in, hr_out, hr_err, hr_fs, _, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
  refine ⟨hr_regs,
          hr_tp,
          ?_,
          by
            intro a ag hc
            exact codeMem_rel_of_preserves_frozen (mapZero_preserves_frozen m1 addr size) hr_code a ag hc,
          ?_,
          hr_brk,
          by simpa [fragPtsToUninit, fragAnonRange, CpuState.setMem, CpuState.physMemAvail, natAdd_zero_op] using hr_phys,
          hr_fds,
          by simpa [fragPtsToUninit, fragAnonRange, CpuState.setMem, CpuState.fs, natAdd_zero_op] using hr_fdc,
          hr_in,
          hr_out,
          hr_err,
          hr_fs,
          ?_,
          hr_sa,
          hr_sas,
          hr_excl,
          hr_or,
          hr_oi⟩
  · -- `dataMem`
    intro a c hc
    change ((fragPtsToUninit addr size).dataMem a • ((fragAnonRange addr size).dataMem a • bf.dataMem a)) = some c at hc
    have han_d : (fragAnonRange addr size).dataMem a = none := rfl
    rw [han_d, opt_none_op] at hc
    by_cases hidx : (a - addr).toNat < size
    · have ha_eq : addr + BitVec.ofNat 64 (a - addr).toNat = a := by
        have h1 : BitVec.ofNat 64 (a - addr).toNat = a - addr :=
          (BitVec.ofNat_toNat 64 (a - addr)).trans (BitVec.setWidth_eq _)
        rw [h1, BitVec.add_comm addr, BitVec.sub_add_cancel]
      have hunmapped : (m1.perm a).mapped = false := by
        have hp := pointwise_of_allPerm hcanMap1 hidx
        rw [ha_eq] at hp; simpa using hp
      have hbf_none : bf.dataMem a = none := by
        cases hbfa : bf.dataMem a with
        | none => rfl
        | some c0 =>
          have hm := dataCellRel_mapped (hr_data a c0 hbfa)
          dsimp only [CpuState.setMem, m1] at hm hunmapped
          rw [hm] at hunmapped; cases hunmapped
      have hfu : (fragPtsToUninit addr size).dataMem a = some (.inl (.excl ⟨.uninit⟩)) := by
        simp only [fragPtsToUninit, hsize64, hidx, ↓reduceIte]
      rw [hfu, hbf_none] at hc
      injection hc with hc_eq; subst hc_eq
      have hm2_cell : m2.cells a =
          some (some (Perm.rw, ({ lazyFree := false, anon := true } : LinuxVmMeta)), 0#8) := by
        change (if (a - addr).toNat < size && !(m1.perm a).mapped then
          some (some (Perm.rw, ({ lazyFree := false, anon := true } : LinuxVmMeta)), 0#8) else m1.cells a) = _
        rw [hunmapped]
        simp only [hidx, decide_true, Bool.not_false, Bool.and_self, ↓reduceIte]
      show m2.perm a = some Perm.rw ∧ m2.isLazyFree a = false
      simp [Mem.perm, Mem.isLazyFree, hm2_cell]
    · have hfu : (fragPtsToUninit addr size).dataMem a = none := by
        simp only [fragPtsToUninit, hsize64, hidx, ↓reduceIte]
      rw [hfu, opt_none_op] at hc
      have hm2_cell : m2.cells a = m1.cells a := by
        change (if (a - addr).toNat < size && !(m1.perm a).mapped then
          _ else m1.cells a) = _
        simp only [hidx, decide_false, Bool.false_and, Bool.false_eq_true, ↓reduceIte]
      exact dataCellRel_congr_cells hm2_cell (hr_data a c hc)
  · -- `anonMem`
    intro a ag hc
    change ((fragPtsToUninit addr size).anonMem a • ((fragAnonRange addr size).anonMem a • bf.anonMem a)) = some ag at hc
    have hfu_a : (fragPtsToUninit addr size).anonMem a = none := rfl
    rw [hfu_a, opt_none_op] at hc
    by_cases hidx : (a - addr).toNat < size
    · have ha_eq : addr + BitVec.ofNat 64 (a - addr).toNat = a := by
        have h1 : BitVec.ofNat 64 (a - addr).toNat = a - addr :=
          (BitVec.ofNat_toNat 64 (a - addr)).trans (BitVec.setWidth_eq _)
        rw [h1, BitVec.add_comm addr, BitVec.sub_add_cancel]
      have hunmapped : (m1.perm a).mapped = false := by
        have hp := pointwise_of_allPerm hcanMap1 hidx
        rw [ha_eq] at hp; simpa using hp
      have hm2_cell : m2.cells a =
          some (some (Perm.rw, ({ lazyFree := false, anon := true } : LinuxVmMeta)), 0#8) := by
        change (if (a - addr).toNat < size && !(m1.perm a).mapped then
          some (some (Perm.rw, ({ lazyFree := false, anon := true } : LinuxVmMeta)), 0#8) else m1.cells a) = _
        rw [hunmapped]
        simp only [hidx, decide_true, Bool.not_false, Bool.and_self, ↓reduceIte]
      have hm2_anon : m2.isAnon a = true := by simp [Mem.isAnon, hm2_cell]
      have hfan : (fragAnonRange addr size).anonMem a = some (Iris.toAgree (DiscreteVal.mk true)) := by
        simp only [MachineFragFor.anonMem, fragAnonRange, hsize64, hidx, ↓reduceIte]
      rw [hfan] at hc
      cases hbfa : bf.anonMem a with
      | none =>
        rw [hbfa] at hc
        injection hc with hc_eq; subst hc_eq
        exact ⟨rfl, fun _ => hm2_anon⟩
      | some ag2 =>
        have hag2 := (hr_anon a ag2 hbfa).1
        rw [hbfa, hag2] at hc
        change some (Iris.toAgree (DiscreteVal.mk true) • Iris.toAgree (DiscreteVal.mk true)) = some ag at hc
        rw [Iris.Agree.idemp] at hc
        injection hc with hc_eq; subst hc_eq
        exact ⟨rfl, fun _ => hm2_anon⟩
    · have hfan : (fragAnonRange addr size).anonMem a = none := by
        simp only [MachineFragFor.anonMem, fragAnonRange, hsize64, hidx, ↓reduceIte]
      rw [hfan, opt_none_op] at hc
      have hm2_cell : m2.cells a = m1.cells a := by
        change (if (a - addr).toNat < size && !(m1.perm a).mapped then
          _ else m1.cells a) = _
        simp only [hidx, decide_false, Bool.false_and, Bool.false_eq_true, ↓reduceIte]
      obtain ⟨hag, han⟩ := hr_anon a ag hc
      refine ⟨hag, fun hmp => ?_⟩
      dsimp only [m2, m1] at hm2_cell
      have hmp1 : (m1.perm a).mapped = true := by
        simpa [CpuState.setMem, Mem.perm, hm2_cell] using hmp
      simpa [CpuState.setMem, Mem.isAnon, hm2_cell] using han hmp1
  · -- `vaSlots`
    have hva_eq : (fragPtsToUninit addr size ⊙ fragAnonRange addr size ⊙ bf).vaSlots = bf.vaSlots := by
      simp [fragPtsToUninit, fragAnonRange, vaAccount_zero_op]
    rw [hva_eq]
    refine vaSlotsRel_mono_mem hvas0 fun a hp0 => ?_
    have hnidx : ¬ (a - addr).toNat < size := by
      intro hidx
      have ha_eq : addr + BitVec.ofNat 64 (a - addr).toNat = a := by
        have h1 : BitVec.ofNat 64 (a - addr).toNat = a - addr :=
          (BitVec.ofNat_toNat 64 (a - addr)).trans (BitVec.setWidth_eq _)
        rw [h1, BitVec.add_comm addr, BitVec.sub_add_cancel]
      have hmp0 := pointwise_of_allPerm hall_mp hidx
      rw [ha_eq, hp0] at hmp0
      cases hmp0
    have hm1_eq : m1.cells a = s.mem.cells a := by
      change (if (a - addr).toNat < size && !(s.mem.perm a).frozen then none else s.mem.cells a) = _
      simp only [hnidx, decide_false, Bool.false_and, Bool.false_eq_true, ↓reduceIte]
    have hm2_eq : m2.cells a = m1.cells a := by
      change (if (a - addr).toNat < size && !(m1.perm a).mapped then
        _ else m1.cells a) = _
      simp only [hnidx, decide_false, Bool.false_and, Bool.false_eq_true, ↓reduceIte]
    have hc : m2.cells a = s.mem.cells a := hm2_eq.trans hm1_eq
    dsimp only [m2, m1] at hc
    simpa [CpuState.setMem, Mem.perm, hc] using hp0

/-- `MAP_FIXED` anonymous `SYS_mmap` (`222`) with `PROT_NONE` overwriting an owned
    `RawMunmapRegion f rb.x0 size refund`: refunds `fragPhysMem refund`, consumes `0` `vaSlots`,
    produces `fragProtNone rb.x0 size ∗ fragAnonRange rb.x0 size`, and returns `rb.x0`. -/
theorem step_sys_mmap_fixed_protNone_raw {pc : BitVec 64} {rb : MachineRegs}
    {f : MachineFrag} {refund : Nat}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hprot : rb.x2 = MMAP_PROT_NONE)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON_FIXED)
    (hoff0 : rb.x5 = 0#64)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hmin : MMAP_MIN_ADDR ≤ rb.x0.toNat)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hreg : RawMunmapRegion f rb.x0 (pageAlignUp rb.x1.toNat) refund) :
    let size := pageAlignUp rb.x1.toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag f)
      iprop(ownFrag (fragRegs { rb with x0 := rb.x0 }) ∗
            ownFrag (fragProtNone rb.x0 size) ∗
            ownFrag (fragAnonRange rb.x0 size) ∗
            ownFrag (fragPhysMem refund)) := by
  intro size
  refine rawStepAt4_of_frag (b := fragRegs rb ⊙ f)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := f) hrel_b
  obtain ⟨hsize64, _, hall_nf, _, hcnt, _, _, _⟩ :=
    rawMunmapRegion_sound (bf := fragRegs rb) hreg (rel_perm (by ac_rfl) hrel_b)
  let m1 := s.mem.unmapNonFrozen rb.x0 size
  let m2 := m1.mapZero rb.x0 size
  let m3 := m2.setPermNonFrozen rb.x0 size Perm.protNone
  let sOut := (((s.setMem m3).setPhysMemAvail (s.physMemAvail + refund)).writeReg64
    Reg.x0 rb.x0).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execMmap s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execMmap s
      rw [readReg64_x8 hrb, hnr]; rfl
    rw [hd]; unfold execMmap
    rw [readReg64_x0 hrb, readReg64_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, readReg64_x5 hrb,
      hprot, hflags, hoff0]
    dsimp only
    have hp_ok : (MMAP_PROT_NONE != MMAP_PROT_RW && MMAP_PROT_NONE != MMAP_PROT_NONE) = false := by
      decide
    have hfl_ok : (MMAP_FLAGS_PRIVATE_ANON_FIXED != MMAP_FLAGS_PRIVATE_ANON &&
        MMAP_FLAGS_PRIVATE_ANON_FIXED != MMAP_FLAGS_PRIVATE_ANON_STACK &&
        MMAP_FLAGS_PRIVATE_ANON_FIXED != MMAP_FLAGS_PRIVATE_ANON_FIXED) = false := by decide
    have hfl_fix : (MMAP_FLAGS_PRIVATE_ANON_FIXED == MMAP_FLAGS_PRIVATE_ANON_FIXED) = true := by
      decide
    have hlen_beq : (rb.x1.toNat == 0) = false := Bool.eq_false_iff.mpr fun h => by
      have := eq_of_beq h; omega
    have hpg_ok : (rb.x0.toNat % PAGE_SIZE != 0) = false := by simp [hpg]
    have hmin_not : ¬ (rb.x0.toNat < MMAP_MIN_ADDR) := Nat.not_lt.mpr hmin
    have hlim48 : rb.x0.toNat + pageAlignUp rb.x1.toNat ≤ 2 ^ 48 := hlim
    rw [hp_ok, hfl_ok, hlen_beq, hfl_fix, hpg_ok, hall_nf, hcnt]
    dsimp only [sOut, m3, m2, m1, size]
    simp [hmin_not, hlim48]
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a hfr
      rw [hstd]
      have hc1 := unmapNonFrozen_preserves_frozen s.mem rb.x0 size a hfr
      have hfr1 : (m1.perm a).frozen = true := by dsimp only [m1]; simpa [Mem.perm, hc1] using hfr
      have hc2 := mapZero_preserves_frozen m1 rb.x0 size a hfr1
      have hfr2 : (m2.perm a).frozen = true := by dsimp only [m2]; simpa [Mem.perm, hc2] using hfr1
      have hc3 := setPermNonFrozen_preserves_frozen m2 rb.x0 size Perm.protNone a hfr2
      exact hc3.trans (hc2.trans hc1)
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  rw [heval]
  refine ⟨hrun, by dsimp only [sOut]; simp [CpuState.setMem, CpuState.setPhysMemAvail, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := rb.x0 } ⊙ fragProtNone rb.x0 size ⊙
      fragAnonRange rb.x0 size ⊙ fragPhysMem refund,
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  obtain ⟨_, _, _, hall_mp, _, hcanMap1, hvas0, hr1⟩ :=
    rawMunmapRegion_sound (bf := fragRegs rb ⊙ bf) hreg (rel_perm (by ac_rfl) hrel)
  have hr2 := machineRelProp_setMem_mapZero_inplace hsize64 hall_mp hcanMap1 hvas0 hr1
  obtain ⟨_, _, _, hr3⟩ := machineRelProp_setMem_setPerm (s := s.setMem m2)
    (inTag := false) (outTag := true) (addr := rb.x0) (size := size)
    (bf := fragAnonRange rb.x0 size ⊙ fragRegs rb ⊙ bf) hsize64 hr2
  change MachineRelProp (s.setMem m3)
    (fragProtNone rb.x0 size ⊙ (fragAnonRange rb.x0 size ⊙ fragRegs rb ⊙ bf)) at hr3
  have hr4 := machineRelProp_add_phys (n := refund) hr3
  rw [show (fragRegs { rb with x0 := rb.x0 } ⊙ fragProtNone rb.x0 size ⊙
        fragAnonRange rb.x0 size ⊙ fragPhysMem refund) ⊙ bf =
      fragRegs { rb with x0 := rb.x0 } ⊙ fragProtNone rb.x0 size ⊙
        fragAnonRange rb.x0 size ⊙ fragPhysMem refund ⊙ bf by ac_rfl]
  refine upd_regs (rel_perm (by ac_rfl) hr4) ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
  dsimp only [sOut]
  rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
  change { MachineRegs.ofState s with x0 := rb.x0 } = _
  rw [hrb]

/-- `MAP_FIXED` anonymous `SYS_mmap` (`222`) with `PROT_READ | PROT_WRITE` overwriting an owned
    `RawMunmapRegion f rb.x0 size refund` and net commitment `fragPhysMem (size - refund)`:
    consumes `0` `vaSlots`, `.OutOfMemory` is unreachable, produces
    `fragPtsToUninit rb.x0 size ∗ fragAnonRange rb.x0 size`, and returns `rb.x0`. -/
theorem step_sys_mmap_fixed_rw_raw {pc : BitVec 64} {rb : MachineRegs}
    {f : MachineFrag} {refund : Nat}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hprot : rb.x2 = MMAP_PROT_RW)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON_FIXED)
    (hoff0 : rb.x5 = 0#64)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hmin : MMAP_MIN_ADDR ≤ rb.x0.toNat)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hreg : RawMunmapRegion f rb.x0 (pageAlignUp rb.x1.toNat) refund) :
    let size := pageAlignUp rb.x1.toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag f ∗ ownFrag (fragPhysMem (size - refund)))
      iprop(ownFrag (fragRegs { rb with x0 := rb.x0 }) ∗
            ownFrag (fragPtsToUninit rb.x0 size) ∗
            ownFrag (fragAnonRange rb.x0 size)) := by
  intro size
  refine rawStepAt4_of_frag (b := fragRegs rb ⊙ f ⊙ fragPhysMem (size - refund))
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := f ⊙ fragPhysMem (size - refund)) hrel_b
  obtain ⟨hsize64, href_le, hall_nf, _, hcnt, _, _, _⟩ :=
    rawMunmapRegion_sound (bf := fragRegs rb ⊙ fragPhysMem (size - refund)) hreg
      (rel_perm (by ac_rfl) hrel_b)
  have hphys_net : size - refund ≤ s.physMemAvail :=
    (machineRelProp_sub_phys (bf := fragRegs rb ⊙ f) (rel_perm (by ac_rfl) hrel_b)).1
  have hphys_ok : size ≤ s.physMemAvail + refund := by omega
  let m1 := s.mem.unmapNonFrozen rb.x0 size
  let m2 := m1.mapZero rb.x0 size
  let sOut := (((s.setMem m2).setPhysMemAvail (s.physMemAvail + refund - size)).writeReg64
    Reg.x0 rb.x0).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execMmap s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execMmap s
      rw [readReg64_x8 hrb, hnr]; rfl
    rw [hd]; unfold execMmap
    rw [readReg64_x0 hrb, readReg64_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, readReg64_x5 hrb,
      hprot, hflags, hoff0]
    dsimp only
    have hp_ok : (MMAP_PROT_RW != MMAP_PROT_RW && MMAP_PROT_RW != MMAP_PROT_NONE) = false := by
      decide
    have hp_none : (MMAP_PROT_RW == MMAP_PROT_NONE) = false := by decide
    have hfl_ok : (MMAP_FLAGS_PRIVATE_ANON_FIXED != MMAP_FLAGS_PRIVATE_ANON &&
        MMAP_FLAGS_PRIVATE_ANON_FIXED != MMAP_FLAGS_PRIVATE_ANON_STACK &&
        MMAP_FLAGS_PRIVATE_ANON_FIXED != MMAP_FLAGS_PRIVATE_ANON_FIXED) = false := by decide
    have hfl_fix : (MMAP_FLAGS_PRIVATE_ANON_FIXED == MMAP_FLAGS_PRIVATE_ANON_FIXED) = true := by
      decide
    have hlen_beq : (rb.x1.toNat == 0) = false := Bool.eq_false_iff.mpr fun h => by
      have := eq_of_beq h; omega
    have hpg_ok : (rb.x0.toNat % PAGE_SIZE != 0) = false := by simp [hpg]
    have hmin_not : ¬ (rb.x0.toNat < MMAP_MIN_ADDR) := Nat.not_lt.mpr hmin
    have hlim48 : rb.x0.toNat + pageAlignUp rb.x1.toNat ≤ 2 ^ 48 := hlim
    dsimp only [size] at hphys_ok
    rw [hp_ok, hfl_ok, hlen_beq, hfl_fix, hpg_ok, hall_nf, hcnt, hp_none]
    dsimp only [sOut, m2, m1, size]
    simp [hmin_not, hlim48, hphys_ok]
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a hfr
      rw [hstd]
      have hc1 := unmapNonFrozen_preserves_frozen s.mem rb.x0 size a hfr
      have hfr1 : (m1.perm a).frozen = true := by dsimp only [m1]; simpa [Mem.perm, hc1] using hfr
      have hc2 := mapZero_preserves_frozen m1 rb.x0 size a hfr1
      exact hc2.trans hc1
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  rw [heval]
  refine ⟨hrun, by dsimp only [sOut]; simp [CpuState.setMem, CpuState.setPhysMemAvail, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := rb.x0 } ⊙ fragPtsToUninit rb.x0 size ⊙ fragAnonRange rb.x0 size,
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  obtain ⟨_, _, _, hall_mp, _, hcanMap1, hvas0, hr1⟩ :=
    rawMunmapRegion_sound (bf := fragPhysMem (size - refund) ⊙ fragRegs rb ⊙ bf) hreg
      (rel_perm (by ac_rfl) hrel)
  have hr2 := machineRelProp_setMem_mapZero_inplace hsize64 hall_mp hcanMap1 hvas0 hr1
  obtain ⟨_, hr3⟩ := machineRelProp_sub_phys (s := s.setMem m2) (n := size - refund)
    (bf := fragRegs rb ⊙ fragPtsToUninit rb.x0 size ⊙ fragAnonRange rb.x0 size ⊙ bf)
    (rel_perm (by ac_rfl) hr2)
  have hphys_eq : s.physMemAvail + refund - size = s.physMemAvail - (size - refund) := by omega
  have hs_eq : (s.setMem m2).setPhysMemAvail (s.physMemAvail + refund - size) =
      (s.setMem m2).setPhysMemAvail (s.physMemAvail - (size - refund)) := by rw [hphys_eq]
  rw [show (fragRegs { rb with x0 := rb.x0 } ⊙ fragPtsToUninit rb.x0 size ⊙
        fragAnonRange rb.x0 size) ⊙ bf =
      fragRegs { rb with x0 := rb.x0 } ⊙ fragPtsToUninit rb.x0 size ⊙
        fragAnonRange rb.x0 size ⊙ bf by ac_rfl]
  refine upd_regs (s := (s.setMem m2).setPhysMemAvail (s.physMemAvail - (size - refund))) hr3 ?_
    (by dsimp only [sOut]; rw [hs_eq]; rfl)
    rfl ⟨rfl, rfl⟩
    (by dsimp only [sOut]; rw [hs_eq]; rfl)
    rfl rfl rfl rfl rfl
  dsimp only [sOut]
  rw [hs_eq, MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
  change { MachineRegs.ofState s with x0 := rb.x0 } = _
  rw [hrb]

/-! ## 4. `SYS_mremap` (`216`, `MREMAP_MAYMOVE`) -/

theorem remapRw_preserves_frozen (m : Memory) (oldBase : BitVec 64) (oldSize : Nat)
    (newBase : BitVec 64) (newSize : Nat) :
    ∀ a, (m.perm a).frozen = true →
      (m.remapRw oldBase oldSize newBase newSize).cells a = m.cells a := by
  intro a hfr
  change (if (m.perm a).frozen then m.cells a else _) = m.cells a
  simp only [hfr, ↓reduceIte]

private theorem frozen_implies_mapped {p : Option Perm} (h : p.frozen = true) :
    p.mapped = true := by
  cases p with
  | none => cases h
  | some q => rfl

/-- Frame-preserving `Mem.remapRw` transition moving `[oldBase, oldBase + oldSize)` (`bs` prefix
    followed by `oldSize - bs.length` uninitialized bytes) onto `[newBase, newBase + newSize)`,
    consuming `fragVaSlotsAt g 2`. -/
private theorem machineRelProp_setMem_remapRw_gen_at {g : VaGranularity} {s : State}
    {oldBase newBase : BitVec 64} {oldSize newSize : Nat} {bs : List (BitVec 8)} {bf : MachineFrag}
    (hnew : newSize ≤ g.maxVmaBytes)
    (hold64 : oldSize ≤ 2 ^ 64)
    (hnew_nowrap : newBase.toNat + newSize ≤ 2 ^ 64)
    (hbs_old : bs.length ≤ oldSize)
    (hbs_new : bs.length ≤ newSize)
    (hcells_bs : ∀ (k : Nat) (hk : k < bs.length),
      s.mem.perm (oldBase + BitVec.ofNat 64 k) = some Perm.rw ∧
      s.mem.isLazyFree (oldBase + BitVec.ofNat 64 k) = false ∧
      s.mem.read8 (oldBase + BitVec.ofNat 64 k) = bs[k]'hk)
    (hall_anon : ∀ i, i < oldSize → s.mem.isAnon (oldBase + BitVec.ofNat 64 i) = true)
    (hcanMap_u : (s.mem.unmapNonFrozen oldBase oldSize).canMap newBase newSize = true)
    (hrel : MachineRelProp s
      (fragPtsToUninit oldBase oldSize ⊙ fragAnonRange oldBase oldSize ⊙ fragVaSlotsAt g 2 ⊙ bf)) :
    MachineRelProp (s.setMem (s.mem.remapRw oldBase oldSize newBase newSize))
      (fragPtsTo newBase (.own 1) bs ⊙
        fragPtsToUninit (newBase + BitVec.ofNat 64 bs.length) (newSize - bs.length) ⊙
        fragAnonRange newBase newSize ⊙ bf) := by
  have hsb_le : g.maxVmaBytes ≤ 2 ^ 36 := g.maxVmaBytes_le_2_36
  have hnew64 : newSize ≤ 2 ^ 64 := by omega
  have hbs64 : bs.length ≤ 2 ^ 64 := by omega
  have htail64 : newSize - bs.length ≤ 2 ^ 64 := by omega
  let mU := s.mem.unmapNonFrozen oldBase oldSize
  let m' := s.mem.remapRw oldBase oldSize newBase newSize
  have hrel_bf : MachineRelProp s bf :=
    machineRelProp_mono (rel_perm (by ac_rfl) hrel)
      ⟨fragPtsToUninit oldBase oldSize ⊙ fragAnonRange oldBase oldSize ⊙ fragVaSlotsAt g 2, rfl⟩
  rcases hrel with ⟨hr_regs, hr_tp, hr_data, hr_code, hr_anon, hr_brk, hr_phys,
                    hr_fds, hr_fdc, hr_in, hr_out, hr_err, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
  have hbf_old : ∀ a, (a - oldBase).toNat < oldSize →
      bf.dataMem a = none ∧ s.mem.perm a = some Perm.rw ∧ s.mem.isLazyFree a = false := by
    intro a hidx
    have hfu : (fragPtsToUninit oldBase oldSize).dataMem a = some (.inl (.excl ⟨.uninit⟩)) := by
      simp only [fragPtsToUninit, hold64, hidx, ↓reduceIte]
    have hcell : ∀ c0,
        Iris.CMRA.op (some (.inl (.excl (DiscreteVal.mk .uninit)) : DataCellUR)) (bf.dataMem a) = some c0 →
          DataCellRel s.mem a c0 := by
      intro c0 hc0
      apply hr_data a c0
      change (fragPtsToUninit oldBase oldSize).dataMem a •
        ((fragAnonRange oldBase oldSize).dataMem a • ((fragVaSlotsAt g 2).dataMem a • bf.dataMem a)) = some c0
      have h1 : (fragAnonRange oldBase oldSize).dataMem a = none := rfl
      have h2 : (fragVaSlotsAt g 2).dataMem a = none := rfl
      rw [hfu, h1, h2, opt_none_op, opt_none_op]
      exact hc0
    exact dataCellRel_op_uninit_frame_none hcell
  have hnew_cell : ∀ a, (hidx : (a - newBase).toNat < newSize) →
      (s.mem.perm a).frozen = false ∧
      bf.dataMem a = none ∧
      m'.perm a = some Perm.rw ∧
      m'.isLazyFree a = false ∧
      m'.isAnon a = true ∧
      ((hbk : (a - newBase).toNat < bs.length) →
        m'.read8 a = bs[(a - newBase).toNat]'hbk) := by
    intro a hidx
    have ha_eq : newBase + BitVec.ofNat 64 (a - newBase).toNat = a := by
      have h1 : BitVec.ofNat 64 (a - newBase).toNat = a - newBase :=
        (BitVec.ofNat_toNat 64 (a - newBase)).trans (BitVec.setWidth_eq _)
      rw [h1, BitVec.add_comm newBase, BitVec.sub_add_cancel]
    have hmU_unmap : (mU.perm a).mapped = false := by
      have hp := pointwise_of_allPerm hcanMap_u hidx
      rw [ha_eq] at hp; simpa using hp
    have hnf : (s.mem.perm a).frozen = false := by
      cases hfr : (s.mem.perm a).frozen
      · rfl
      · have hcU := unmapNonFrozen_preserves_frozen s.mem oldBase oldSize a hfr
        have hmp0 := frozen_implies_mapped hfr
        dsimp only [mU] at hmU_unmap
        rw [show (s.mem.unmapNonFrozen oldBase oldSize).perm a = s.mem.perm a by
          simp [Mem.perm, hcU]] at hmU_unmap
        rw [hmp0] at hmU_unmap; cases hmU_unmap
    have hbfa : bf.dataMem a = none := by
      by_cases hold_idx : (a - oldBase).toNat < oldSize
      · exact (hbf_old a hold_idx).1
      · cases hbf_val : bf.dataMem a with
        | none => rfl
        | some c0 =>
          have hdc : DataCellRel s.mem a c0 := by
            apply hr_data a c0
            change (fragPtsToUninit oldBase oldSize).dataMem a •
              ((fragAnonRange oldBase oldSize).dataMem a • ((fragVaSlotsAt g 2).dataMem a • bf.dataMem a)) = some c0
            have hfu : (fragPtsToUninit oldBase oldSize).dataMem a = none := by
              simp only [fragPtsToUninit, hold64, hold_idx, ↓reduceIte]
            have h1 : (fragAnonRange oldBase oldSize).dataMem a = none := rfl
            have h2 : (fragVaSlotsAt g 2).dataMem a = none := rfl
            rw [hfu, h1, h2, opt_none_op, opt_none_op, opt_none_op]
            exact hbf_val
          have hm0 := dataCellRel_mapped hdc
          have hcU : mU.cells a = s.mem.cells a := by
            change (if (a - oldBase).toNat < oldSize && !(s.mem.perm a).frozen then none else s.mem.cells a) = _
            simp only [hold_idx, decide_false, Bool.false_and, Bool.false_eq_true, ↓reduceIte]
          dsimp only [mU] at hmU_unmap hcU
          rw [show (s.mem.unmapNonFrozen oldBase oldSize).perm a = s.mem.perm a by
            simp [Mem.perm, hcU], hm0] at hmU_unmap
          cases hmU_unmap
    let off := (a - newBase).toNat
    let src := oldBase + BitVec.ofNat 64 off
    let b := if off < oldSize then s.mem.read8 src else 0#8
    let vm : LinuxVmMeta := if off < oldSize then
      { lazyFree := s.mem.isLazyFree src, anon := s.mem.isAnon src }
    else {}
    have hm'_c : m'.cells a = some (some (Perm.rw, vm), b) := by
      change (if (s.mem.perm a).frozen then s.mem.cells a
        else if (a - newBase).toNat < newSize then some (some (Perm.rw, vm), b)
        else _) = some (some (Perm.rw, vm), b)
      rw [hnf]
      simp only [Bool.false_eq_true, ↓reduceIte, hidx]
    have hm'_perm : m'.perm a = some Perm.rw := by
      simp [Mem.perm, hm'_c]
    have hvm_anon : vm.anon = true := by
      dsimp only [vm]
      split
      · next hlt_old => exact hall_anon off hlt_old
      · rfl
    have hm'_anon : m'.isAnon a = true := by
      simp [Mem.isAnon, hm'_c, hvm_anon]
    have hvm_lf : vm.lazyFree = false := by
      dsimp only [vm]
      split
      · next hlt_old =>
        have hsrc_lt : (src - oldBase).toNat < oldSize := by
          have hd : src - oldBase = BitVec.ofNat 64 off := by
            dsimp only [src]; rw [BitVec.add_comm oldBase, BitVec.add_sub_cancel]
          rw [hd, BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega)]
          exact hlt_old
        exact (hbf_old src hsrc_lt).2.2
      · rfl
    have hm'_nlf : m'.isLazyFree a = false := by
      simp [Mem.isLazyFree, hm'_c, hvm_lf]
    refine ⟨hnf, hbfa, hm'_perm, hm'_nlf, hm'_anon, fun hbk => ?_⟩
    have hlt_old : off < oldSize := by dsimp only [off]; omega
    obtain ⟨_, _, hr8_src⟩ := hcells_bs off hbk
    have hb_eq : b = bs[off]'hbk := by
      dsimp only [b]; simp only [hlt_old, ↓reduceIte]; exact hr8_src
    simp [Mem.read8, hm'_c, hb_eq, off]
  refine ⟨hr_regs,
          hr_tp,
          ?_,
          by
            intro a ag hc
            exact codeMem_rel_of_preserves_frozen
              (remapRw_preserves_frozen s.mem oldBase oldSize newBase newSize) hr_code a ag hc,
          ?_,
          hr_brk,
          by simpa [fragPtsTo, fragPtsToUninit, fragAnonRange, fragVaSlotsAt, CpuState.setMem, CpuState.physMemAvail, natAdd_zero_op] using hr_phys,
          hr_fds,
          by simpa [fragPtsTo, fragPtsToUninit, fragAnonRange, fragVaSlotsAt, CpuState.setMem, CpuState.fs, natAdd_zero_op] using hr_fdc,
          hr_in,
          hr_out,
          hr_err,
          hr_fs,
          ?_,
          hr_sa,
          hr_sas,
          hr_excl,
          hr_or,
          hr_oi⟩
  · -- `dataMem`
    intro a c hc
    change (fragPtsTo newBase (.own 1) bs).dataMem a •
      ((fragPtsToUninit (newBase + BitVec.ofNat 64 bs.length) (newSize - bs.length)).dataMem a •
        ((fragAnonRange newBase newSize).dataMem a • bf.dataMem a)) = some c at hc
    have han_d : (fragAnonRange newBase newSize).dataMem a = none := rfl
    rw [han_d, opt_none_op] at hc
    have hsum_new : bs.length + (newSize - bs.length) = newSize := by omega
    have hiff := (sub_add_ofNat_toNat_lt_iff (a := a) (addr := newBase)
      (m := bs.length) (n := newSize - bs.length) (by omega)).1
    by_cases hidx : (a - newBase).toNat < newSize
    · obtain ⟨_, hbfa, hm'_perm, hm'_nlf, _, hbs_props⟩ := hnew_cell a hidx
      rw [hbfa] at hc
      by_cases hbk : (a - newBase).toNat < bs.length
      · have hnlt_tail : ¬ (a - (newBase + BitVec.ofNat 64 bs.length)).toNat < newSize - bs.length := by
          rw [hiff]; omega
        have hfp : (fragPtsTo newBase (.own 1) bs).dataMem a =
            some (.inr (.own 1, Iris.toAgree (DiscreteVal.mk (bs[(a - newBase).toNat]'hbk)))) := by
          simp only [fragPtsTo, hbs64, hbk, ↓reduceIte, ↓reduceDIte]
        have hft : (fragPtsToUninit (newBase + BitVec.ofNat 64 bs.length) (newSize - bs.length)).dataMem a = none := by
          simp only [fragPtsToUninit, htail64, hnlt_tail, ↓reduceIte]
        rw [hfp, hft] at hc
        change some (.inr (.own 1, Iris.toAgree (DiscreteVal.mk (bs[(a - newBase).toNat]'hbk)))) = some c at hc
        injection hc with hc_eq; subst hc_eq
        exact ⟨Iris.DFrac.valid_own_one, bs[(a - newBase).toNat]'hbk, rfl, hm'_nlf, hbs_props hbk, hm'_perm⟩
      · have hlt_tail : (a - (newBase + BitVec.ofNat 64 bs.length)).toNat < newSize - bs.length := by
          rw [hiff]; omega
        have hfp : (fragPtsTo newBase (.own 1) bs).dataMem a = none := by
          simp only [fragPtsTo, hbs64, hbk, ↓reduceDIte, ↓reduceIte]
        have hft : (fragPtsToUninit (newBase + BitVec.ofNat 64 bs.length) (newSize - bs.length)).dataMem a =
            some (.inl (.excl ⟨.uninit⟩)) := by
          simp only [fragPtsToUninit, htail64, hlt_tail, ↓reduceIte]
        rw [hfp, hft, opt_none_op] at hc
        change some (.inl (.excl ⟨.uninit⟩)) = some c at hc
        injection hc with hc_eq; subst hc_eq
        exact ⟨hm'_perm, hm'_nlf⟩
    · have hn_bk : ¬ (a - newBase).toNat < bs.length := by omega
      have hn_tail : ¬ (a - (newBase + BitVec.ofNat 64 bs.length)).toNat < newSize - bs.length := by
        rw [hiff]; omega
      have hfp : (fragPtsTo newBase (.own 1) bs).dataMem a = none := by
        simp only [fragPtsTo, hbs64, hn_bk, ↓reduceDIte, ↓reduceIte]
      have hft : (fragPtsToUninit (newBase + BitVec.ofNat 64 bs.length) (newSize - bs.length)).dataMem a = none := by
        simp only [fragPtsToUninit, htail64, hn_tail, ↓reduceIte]
      rw [hfp, hft, opt_none_op, opt_none_op] at hc
      have hn_old : ¬ (a - oldBase).toNat < oldSize := by
        intro hold_idx
        rw [(hbf_old a hold_idx).1] at hc; cases hc
      have hdc : DataCellRel s.mem a c := by
        apply hr_data a c
        change (fragPtsToUninit oldBase oldSize).dataMem a •
          ((fragAnonRange oldBase oldSize).dataMem a • ((fragVaSlotsAt g 2).dataMem a • bf.dataMem a)) = some c
        have hfu : (fragPtsToUninit oldBase oldSize).dataMem a = none := by
          simp only [fragPtsToUninit, hold64, hn_old, ↓reduceIte]
        have h1 : (fragAnonRange oldBase oldSize).dataMem a = none := rfl
        have h2 : (fragVaSlotsAt g 2).dataMem a = none := rfl
        rw [hfu, h1, h2, opt_none_op, opt_none_op, opt_none_op]
        exact hc
      have hm'_eq : m'.cells a = s.mem.cells a := by
        change (if (s.mem.perm a).frozen then s.mem.cells a
          else if (a - newBase).toNat < newSize then _
          else if (a - oldBase).toNat < oldSize then none
          else s.mem.cells a) = s.mem.cells a
        by_cases hfr : (s.mem.perm a).frozen = true
        · rw [hfr]; simp only [↓reduceIte]
        · have hnf : (s.mem.perm a).frozen = false := Bool.eq_false_iff.mpr hfr
          rw [hnf]; simp only [Bool.false_eq_true, ↓reduceIte, hidx, hn_old]
      exact dataCellRel_congr_cells hm'_eq hdc
  · -- `anonMem`
    intro a ag hc
    change (fragPtsTo newBase (.own 1) bs).anonMem a •
      ((fragPtsToUninit (newBase + BitVec.ofNat 64 bs.length) (newSize - bs.length)).anonMem a •
        ((fragAnonRange newBase newSize).anonMem a • bf.anonMem a)) = some ag at hc
    have h1 : (fragPtsTo newBase (.own 1) bs).anonMem a = none := rfl
    have h2 : (fragPtsToUninit (newBase + BitVec.ofNat 64 bs.length) (newSize - bs.length)).anonMem a = none := rfl
    rw [h1, h2, opt_none_op, opt_none_op] at hc
    by_cases hidx : (a - newBase).toNat < newSize
    · obtain ⟨_, _, _, _, hm'_anon, _⟩ := hnew_cell a hidx
      have hfan : (fragAnonRange newBase newSize).anonMem a = some (Iris.toAgree (DiscreteVal.mk true)) := by
        simp only [MachineFragFor.anonMem, fragAnonRange, hnew64, hidx, ↓reduceIte]
      rw [hfan] at hc
      cases hbfa : bf.anonMem a with
      | none =>
        rw [hbfa] at hc
        injection hc with hc_eq; subst hc_eq
        exact ⟨rfl, fun _ => hm'_anon⟩
      | some ag2 =>
        have hag2 : ag2 = Iris.toAgree (DiscreteVal.mk true) :=
          (hrel_bf.2.2.2.2.1 a ag2 hbfa).1
        rw [hbfa, hag2] at hc
        change some (Iris.toAgree (DiscreteVal.mk true) • Iris.toAgree (DiscreteVal.mk true)) = some ag at hc
        rw [Iris.Agree.idemp] at hc
        injection hc with hc_eq; subst hc_eq
        exact ⟨rfl, fun _ => hm'_anon⟩
    · have hfan : (fragAnonRange newBase newSize).anonMem a = none := by
        simp only [MachineFragFor.anonMem, fragAnonRange, hnew64, hidx, ↓reduceIte]
      rw [hfan, opt_none_op] at hc
      obtain ⟨hag, han⟩ := hrel_bf.2.2.2.2.1 a ag hc
      refine ⟨hag, fun hmp => ?_⟩
      dsimp only [CpuState.setMem] at hmp ⊢
      by_cases hfr : (s.mem.perm a).frozen = true
      · have hm'_eq := remapRw_preserves_frozen s.mem oldBase oldSize newBase newSize a hfr
        have hmp0 : (s.mem.perm a).mapped = true := by simpa [Mem.perm, hm'_eq] using hmp
        simpa [Mem.isAnon, hm'_eq] using han hmp0
      · have hnf : (s.mem.perm a).frozen = false := Bool.eq_false_iff.mpr hfr
        by_cases hold_idx : (a - oldBase).toNat < oldSize
        · have hm'_none : m'.cells a = none := by
            change (if (s.mem.perm a).frozen then s.mem.cells a
              else if (a - newBase).toNat < newSize then _
              else if (a - oldBase).toNat < oldSize then none
              else s.mem.cells a) = none
            rw [hnf]
            simp only [Bool.false_eq_true, ↓reduceIte, hidx, hold_idx]
          dsimp only [m'] at hm'_none
          simp [Mem.perm, hm'_none] at hmp
        · have hm'_eq : m'.cells a = s.mem.cells a := by
            change (if (s.mem.perm a).frozen then s.mem.cells a
              else if (a - newBase).toNat < newSize then _
              else if (a - oldBase).toNat < oldSize then none
              else s.mem.cells a) = s.mem.cells a
            rw [hnf]
            simp only [Bool.false_eq_true, ↓reduceIte, hidx, hold_idx]
          dsimp only [m'] at hm'_eq
          have hmp0 : (s.mem.perm a).mapped = true := by simpa [Mem.perm, hm'_eq] using hmp
          simpa [Mem.isAnon, hm'_eq] using han hmp0
  · -- `vaSlots`
    have hin_eq : (fragPtsToUninit oldBase oldSize ⊙ fragAnonRange oldBase oldSize ⊙
        fragVaSlotsAt g 2 ⊙ bf).vaSlots = (fragVaSlotsAt g 2).vaSlots • bf.vaSlots := by
      simp [fragPtsToUninit, fragAnonRange, vaAccount_zero_op]
    have hout_eq : (fragPtsTo newBase (.own 1) bs ⊙
        fragPtsToUninit (newBase + BitVec.ofNat 64 bs.length) (newSize - bs.length) ⊙
        fragAnonRange newBase newSize ⊙ bf).vaSlots = bf.vaSlots := by
      simp [fragPtsTo, fragPtsToUninit, fragAnonRange, vaAccount_zero_op]
    rw [hin_eq] at hr_vas
    rw [hout_eq]
    exact vaSlotsRel_preserve_after_map_at (g := g) (m := s.mem) (m' := m') (baseNat := newBase.toNat)
      (size := newSize) hr_vas hnew
      (fun a hout hp0 => by
        have hnidx := not_sub_lt_of_outside hnew_nowrap hout
        have hnf : (s.mem.perm a).frozen = false := by rw [hp0]
        by_cases hold_idx : (a - oldBase).toNat < oldSize
        · have hm'_none : m'.cells a = none := by
            change (if (s.mem.perm a).frozen then s.mem.cells a
              else if (a - newBase).toNat < newSize then _
              else if (a - oldBase).toNat < oldSize then none
              else s.mem.cells a) = none
            rw [hnf]
            simp only [Bool.false_eq_true, ↓reduceIte, hnidx, hold_idx]
          simp [Mem.perm, hm'_none]
        · have hm'_eq : m'.cells a = s.mem.cells a := by
            change (if (s.mem.perm a).frozen then s.mem.cells a
              else if (a - newBase).toNat < newSize then _
              else if (a - oldBase).toNat < oldSize then none
              else s.mem.cells a) = s.mem.cells a
            rw [hnf]
            simp only [Bool.false_eq_true, ↓reduceIte, hnidx, hold_idx]
          simpa [Mem.perm, hm'_eq] using hp0)

theorem machineRelProp_setMem_remapRw_at {g : VaGranularity} {s : State} {oldBase newBase : BitVec 64}
    {oldSize newSize : Nat} {bs : List (BitVec 8)} {bf : MachineFrag}
    (hnew : newSize ≤ g.maxVmaBytes)
    (hold64 : oldSize ≤ 2 ^ 64)
    (hnew_nowrap : newBase.toNat + newSize ≤ 2 ^ 64)
    (hbs_le : bs.length ≤ oldSize)
    (hgrow : oldSize ≤ newSize)
    (hcells_bs : ∀ (k : Nat) (hk : k < bs.length),
      s.mem.perm (oldBase + BitVec.ofNat 64 k) = some Perm.rw ∧
      s.mem.isLazyFree (oldBase + BitVec.ofNat 64 k) = false ∧
      s.mem.read8 (oldBase + BitVec.ofNat 64 k) = bs[k]'hk)
    (hall_anon : ∀ i, i < oldSize → s.mem.isAnon (oldBase + BitVec.ofNat 64 i) = true)
    (hcanMap_u : (s.mem.unmapNonFrozen oldBase oldSize).canMap newBase newSize = true)
    (hrel : MachineRelProp s
      (fragPtsToUninit oldBase oldSize ⊙ fragAnonRange oldBase oldSize ⊙ fragVaSlotsAt g 2 ⊙ bf)) :
    MachineRelProp (s.setMem (s.mem.remapRw oldBase oldSize newBase newSize))
      (fragPtsTo newBase (.own 1) bs ⊙
        fragPtsToUninit (newBase + BitVec.ofNat 64 bs.length) (newSize - bs.length) ⊙
        fragAnonRange newBase newSize ⊙ bf) :=
  machineRelProp_setMem_remapRw_gen_at hnew hold64 hnew_nowrap hbs_le (Nat.le_trans hbs_le hgrow)
    hcells_bs hall_anon hcanMap_u hrel

theorem machineRelProp_setMem_remapRw {s : State} {oldBase newBase : BitVec 64}
    {oldSize newSize : Nat} {bs : List (BitVec 8)} {bf : MachineFrag}
    (hnew36 : newSize ≤ 2 ^ 36)
    (hold64 : oldSize ≤ 2 ^ 64)
    (hnew_nowrap : newBase.toNat + newSize ≤ 2 ^ 64)
    (hbs_le : bs.length ≤ oldSize)
    (hgrow : oldSize ≤ newSize)
    (hcells_bs : ∀ (k : Nat) (hk : k < bs.length),
      s.mem.perm (oldBase + BitVec.ofNat 64 k) = some Perm.rw ∧
      s.mem.isLazyFree (oldBase + BitVec.ofNat 64 k) = false ∧
      s.mem.read8 (oldBase + BitVec.ofNat 64 k) = bs[k]'hk)
    (hall_anon : ∀ i, i < oldSize → s.mem.isAnon (oldBase + BitVec.ofNat 64 i) = true)
    (hcanMap_u : (s.mem.unmapNonFrozen oldBase oldSize).canMap newBase newSize = true)
    (hrel : MachineRelProp s
      (fragPtsToUninit oldBase oldSize ⊙ fragAnonRange oldBase oldSize ⊙ fragVaSlots 2 ⊙ bf)) :
    MachineRelProp (s.setMem (s.mem.remapRw oldBase oldSize newBase newSize))
      (fragPtsTo newBase (.own 1) bs ⊙
        fragPtsToUninit (newBase + BitVec.ofNat 64 bs.length) (newSize - bs.length) ⊙
        fragAnonRange newBase newSize ⊙ bf) :=
  machineRelProp_setMem_remapRw_at (g := .gib64) hnew36 hold64 hnew_nowrap hbs_le hgrow
    hcells_bs hall_anon hcanMap_u hrel

/-- Frame-preserving in-place `Mem.remapRw` shrink (`newSize ≤ oldSize`, `bs.length ≤ newSize`)
    at `oldBase`, requiring **zero** `fragVaSlotsAt` or `fragVmaTokenAt`. -/
private theorem machineRelProp_setMem_remapRw_inplace_shrink {s : State}
    {oldBase : BitVec 64} {oldSize newSize : Nat} {bs : List (BitVec 8)} {bf : MachineFrag}
    (hshrink : newSize ≤ oldSize)
    (hold64 : oldSize ≤ 2 ^ 64)
    (hbs_new : bs.length ≤ newSize)
    (hcells_bs : ∀ (k : Nat) (hk : k < bs.length),
      s.mem.perm (oldBase + BitVec.ofNat 64 k) = some Perm.rw ∧
      s.mem.isLazyFree (oldBase + BitVec.ofNat 64 k) = false ∧
      s.mem.read8 (oldBase + BitVec.ofNat 64 k) = bs[k]'hk)
    (hall_anon : ∀ i, i < oldSize → s.mem.isAnon (oldBase + BitVec.ofNat 64 i) = true)
    (hrel : MachineRelProp s
      (fragPtsToUninit oldBase oldSize ⊙ fragAnonRange oldBase oldSize ⊙ bf)) :
    MachineRelProp (s.setMem (s.mem.remapRw oldBase oldSize oldBase newSize))
      (fragPtsTo oldBase (.own 1) bs ⊙
        fragPtsToUninit (oldBase + BitVec.ofNat 64 bs.length) (newSize - bs.length) ⊙
        fragAnonRange oldBase newSize ⊙ bf) := by
  have hnew64 : newSize ≤ 2 ^ 64 := by omega
  have hbs64 : bs.length ≤ 2 ^ 64 := by omega
  have htail64 : newSize - bs.length ≤ 2 ^ 64 := by omega
  let m' := s.mem.remapRw oldBase oldSize oldBase newSize
  have hrel_bf : MachineRelProp s bf :=
    machineRelProp_mono (rel_perm (by ac_rfl) hrel)
      ⟨fragPtsToUninit oldBase oldSize ⊙ fragAnonRange oldBase oldSize, rfl⟩
  rcases hrel with ⟨hr_regs, hr_tp, hr_data, hr_code, hr_anon, hr_brk, hr_phys,
                    hr_fds, hr_fdc, hr_in, hr_out, hr_err, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
  have hbf_old : ∀ a, (a - oldBase).toNat < oldSize →
      bf.dataMem a = none ∧ s.mem.perm a = some Perm.rw ∧ s.mem.isLazyFree a = false := by
    intro a hidx
    have hfu : (fragPtsToUninit oldBase oldSize).dataMem a = some (.inl (.excl ⟨.uninit⟩)) := by
      simp only [fragPtsToUninit, hold64, hidx, ↓reduceIte]
    refine dataCellRel_op_uninit_frame_none fun c0 hc0 => hr_data a c0 ?_
    change (fragPtsToUninit oldBase oldSize).dataMem a •
      ((fragAnonRange oldBase oldSize).dataMem a • bf.dataMem a) = some c0
    have h1 : (fragAnonRange oldBase oldSize).dataMem a = none := rfl
    rw [hfu, h1, opt_none_op]
    exact hc0
  have hnew_cell : ∀ a, (hidx : (a - oldBase).toNat < newSize) →
      bf.dataMem a = none ∧ m'.perm a = some Perm.rw ∧ m'.isLazyFree a = false ∧
      m'.isAnon a = true ∧
      ((hbk : (a - oldBase).toNat < bs.length) → m'.read8 a = bs[(a - oldBase).toNat]'hbk) := by
    intro a hidx
    have hold_idx : (a - oldBase).toNat < oldSize := by omega
    obtain ⟨hbfa, hp_old, hlf_old⟩ := hbf_old a hold_idx
    have hnf : (s.mem.perm a).frozen = false := by rw [hp_old]; rfl
    let off := (a - oldBase).toNat
    let src := oldBase + BitVec.ofNat 64 off
    let b := if off < oldSize then s.mem.read8 src else 0#8
    let vm : LinuxVmMeta := if off < oldSize then
      { lazyFree := s.mem.isLazyFree src, anon := s.mem.isAnon src }
    else {}
    have hm'_c : m'.cells a = some (some (Perm.rw, vm), b) := by
      change (if (s.mem.perm a).frozen then s.mem.cells a
        else if (a - oldBase).toNat < newSize then some (some (Perm.rw, vm), b)
        else _) = some (some (Perm.rw, vm), b)
      rw [hnf]; simp only [Bool.false_eq_true, ↓reduceIte, hidx]
    have hm'_perm : m'.perm a = some Perm.rw := by simp [Mem.perm, hm'_c]
    have hvm_anon : vm.anon = true := by
      dsimp only [vm, off]; simp only [hold_idx, ↓reduceIte]; exact hall_anon (a - oldBase).toNat hold_idx
    have hm'_anon : m'.isAnon a = true := by simp [Mem.isAnon, hm'_c, hvm_anon]
    have hsrc_eq : src = a := by
      dsimp only [src, off]
      have h1 : BitVec.ofNat 64 (a - oldBase).toNat = a - oldBase :=
        (BitVec.ofNat_toNat 64 (a - oldBase)).trans (BitVec.setWidth_eq _)
      rw [h1, BitVec.add_comm oldBase, BitVec.sub_add_cancel]
    have hvm_lf : vm.lazyFree = false := by
      dsimp only [vm, off]; simp only [hold_idx, ↓reduceIte]
      rw [hsrc_eq]; exact hlf_old
    have hm'_nlf : m'.isLazyFree a = false := by simp [Mem.isLazyFree, hm'_c, hvm_lf]
    refine ⟨hbfa, hm'_perm, hm'_nlf, hm'_anon, fun hbk => ?_⟩
    obtain ⟨_, _, hr8_src⟩ := hcells_bs off hbk
    have hb_eq : b = bs[off]'hbk := by
      dsimp only [b, off]; simp only [hold_idx, ↓reduceIte]; exact hr8_src
    simp [Mem.read8, hm'_c, hb_eq, off]
  refine ⟨hr_regs, hr_tp, ?_,
    fun a ag hc => codeMem_rel_of_preserves_frozen
      (remapRw_preserves_frozen s.mem oldBase oldSize oldBase newSize) hr_code a ag hc,
    ?_, hr_brk,
    by simpa [fragPtsTo, fragPtsToUninit, fragAnonRange, CpuState.setMem, CpuState.physMemAvail, natAdd_zero_op] using hr_phys,
    hr_fds,
    by simpa [fragPtsTo, fragPtsToUninit, fragAnonRange, CpuState.setMem, CpuState.fs, natAdd_zero_op] using hr_fdc,
    hr_in, hr_out, hr_err, hr_fs, ?_, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
  · intro a c hc
    change (fragPtsTo oldBase (.own 1) bs).dataMem a •
      ((fragPtsToUninit (oldBase + BitVec.ofNat 64 bs.length) (newSize - bs.length)).dataMem a •
        ((fragAnonRange oldBase newSize).dataMem a • bf.dataMem a)) = some c at hc
    have han_d : (fragAnonRange oldBase newSize).dataMem a = none := rfl
    rw [han_d, opt_none_op] at hc
    have hiff := (sub_add_ofNat_toNat_lt_iff (a := a) (addr := oldBase)
      (m := bs.length) (n := newSize - bs.length) (by omega)).1
    by_cases hidx : (a - oldBase).toNat < newSize
    · obtain ⟨hbfa, hm'_perm, hm'_nlf, _, hbs_props⟩ := hnew_cell a hidx
      rw [hbfa] at hc
      by_cases hbk : (a - oldBase).toNat < bs.length
      · have hnlt_tail : ¬ (a - (oldBase + BitVec.ofNat 64 bs.length)).toNat < newSize - bs.length := by
          rw [hiff]; omega
        have hfp : (fragPtsTo oldBase (.own 1) bs).dataMem a =
            some (.inr (.own 1, Iris.toAgree (DiscreteVal.mk (bs[(a - oldBase).toNat]'hbk)))) := by
          simp only [fragPtsTo, hbs64, hbk, ↓reduceIte, ↓reduceDIte]
        have hft : (fragPtsToUninit (oldBase + BitVec.ofNat 64 bs.length) (newSize - bs.length)).dataMem a = none := by
          simp only [fragPtsToUninit, htail64, hnlt_tail, ↓reduceIte]
        rw [hfp, hft] at hc
        change some (.inr (.own 1, Iris.toAgree (DiscreteVal.mk (bs[(a - oldBase).toNat]'hbk)))) = some c at hc
        injection hc with hc_eq; subst hc_eq
        exact ⟨Iris.DFrac.valid_own_one, bs[(a - oldBase).toNat]'hbk, rfl, hm'_nlf, hbs_props hbk, hm'_perm⟩
      · have hlt_tail : (a - (oldBase + BitVec.ofNat 64 bs.length)).toNat < newSize - bs.length := by
          rw [hiff]; omega
        have hfp : (fragPtsTo oldBase (.own 1) bs).dataMem a = none := by
          simp only [fragPtsTo, hbs64, hbk, ↓reduceDIte, ↓reduceIte]
        have hft : (fragPtsToUninit (oldBase + BitVec.ofNat 64 bs.length) (newSize - bs.length)).dataMem a =
            some (.inl (.excl ⟨.uninit⟩)) := by
          simp only [fragPtsToUninit, htail64, hlt_tail, ↓reduceIte]
        rw [hfp, hft, opt_none_op] at hc
        change some (.inl (.excl ⟨.uninit⟩)) = some c at hc
        injection hc with hc_eq; subst hc_eq
        exact ⟨hm'_perm, hm'_nlf⟩
    · have hn_bk : ¬ (a - oldBase).toNat < bs.length := by omega
      have hn_tail : ¬ (a - (oldBase + BitVec.ofNat 64 bs.length)).toNat < newSize - bs.length := by
        rw [hiff]; omega
      have hfp : (fragPtsTo oldBase (.own 1) bs).dataMem a = none := by
        simp only [fragPtsTo, hbs64, hn_bk, ↓reduceDIte, ↓reduceIte]
      have hft : (fragPtsToUninit (oldBase + BitVec.ofNat 64 bs.length) (newSize - bs.length)).dataMem a = none := by
        simp only [fragPtsToUninit, htail64, hn_tail, ↓reduceIte]
      rw [hfp, hft, opt_none_op, opt_none_op] at hc
      have hn_old : ¬ (a - oldBase).toNat < oldSize := fun hold_idx => by
        rw [(hbf_old a hold_idx).1] at hc; cases hc
      have hdc : DataCellRel s.mem a c := by
        apply hr_data a c
        change (fragPtsToUninit oldBase oldSize).dataMem a •
          ((fragAnonRange oldBase oldSize).dataMem a • bf.dataMem a) = some c
        have hfu : (fragPtsToUninit oldBase oldSize).dataMem a = none := by
          simp only [fragPtsToUninit, hold64, hn_old, ↓reduceIte]
        have h1 : (fragAnonRange oldBase oldSize).dataMem a = none := rfl
        rw [hfu, h1, opt_none_op, opt_none_op]
        exact hc
      have hm'_eq : m'.cells a = s.mem.cells a := by
        change (if (s.mem.perm a).frozen then s.mem.cells a
          else if (a - oldBase).toNat < newSize then _
          else if (a - oldBase).toNat < oldSize then none
          else s.mem.cells a) = s.mem.cells a
        by_cases hfr : (s.mem.perm a).frozen = true
        · rw [hfr]; simp only [↓reduceIte]
        · have hnf : (s.mem.perm a).frozen = false := Bool.eq_false_iff.mpr hfr
          rw [hnf]; simp only [Bool.false_eq_true, ↓reduceIte, hidx, hn_old]
      exact dataCellRel_congr_cells hm'_eq hdc
  · intro a ag hc
    change (fragPtsTo oldBase (.own 1) bs).anonMem a •
      ((fragPtsToUninit (oldBase + BitVec.ofNat 64 bs.length) (newSize - bs.length)).anonMem a •
        ((fragAnonRange oldBase newSize).anonMem a • bf.anonMem a)) = some ag at hc
    have h1 : (fragPtsTo oldBase (.own 1) bs).anonMem a = none := rfl
    have h2 : (fragPtsToUninit (oldBase + BitVec.ofNat 64 bs.length) (newSize - bs.length)).anonMem a = none := rfl
    rw [h1, h2, opt_none_op, opt_none_op] at hc
    by_cases hidx : (a - oldBase).toNat < newSize
    · obtain ⟨_, _, _, hm'_anon, _⟩ := hnew_cell a hidx
      have hfan : (fragAnonRange oldBase newSize).anonMem a = some (Iris.toAgree (DiscreteVal.mk true)) := by
        simp only [MachineFragFor.anonMem, fragAnonRange, hnew64, hidx, ↓reduceIte]
      rw [hfan] at hc
      cases hbfa : bf.anonMem a with
      | none =>
        rw [hbfa] at hc; injection hc with hc_eq; subst hc_eq; exact ⟨rfl, fun _ => hm'_anon⟩
      | some ag2 =>
        have hag2 : ag2 = Iris.toAgree (DiscreteVal.mk true) := (hrel_bf.2.2.2.2.1 a ag2 hbfa).1
        rw [hbfa, hag2] at hc
        change some (Iris.toAgree (DiscreteVal.mk true) • Iris.toAgree (DiscreteVal.mk true)) = some ag at hc
        rw [Iris.Agree.idemp] at hc; injection hc with hc_eq; subst hc_eq; exact ⟨rfl, fun _ => hm'_anon⟩
    · have hfan : (fragAnonRange oldBase newSize).anonMem a = none := by
        simp only [MachineFragFor.anonMem, fragAnonRange, hnew64, hidx, ↓reduceIte]
      rw [hfan, opt_none_op] at hc
      obtain ⟨hag, han⟩ := hrel_bf.2.2.2.2.1 a ag hc
      refine ⟨hag, fun hmp => ?_⟩
      dsimp only [CpuState.setMem] at hmp ⊢
      by_cases hfr : (s.mem.perm a).frozen = true
      · have hm'_eq := remapRw_preserves_frozen s.mem oldBase oldSize oldBase newSize a hfr
        have hmp0 : (s.mem.perm a).mapped = true := by simpa [Mem.perm, hm'_eq] using hmp
        simpa [Mem.isAnon, hm'_eq] using han hmp0
      · have hnf : (s.mem.perm a).frozen = false := Bool.eq_false_iff.mpr hfr
        by_cases hold_idx : (a - oldBase).toNat < oldSize
        · have hm'_none : m'.cells a = none := by
            change (if (s.mem.perm a).frozen then s.mem.cells a
              else if (a - oldBase).toNat < newSize then _
              else if (a - oldBase).toNat < oldSize then none
              else s.mem.cells a) = none
            rw [hnf]; simp only [Bool.false_eq_true, ↓reduceIte, hidx, hold_idx]
          dsimp only [m'] at hm'_none; simp [Mem.perm, hm'_none] at hmp
        · have hm'_eq : m'.cells a = s.mem.cells a := by
            change (if (s.mem.perm a).frozen then s.mem.cells a
              else if (a - oldBase).toNat < newSize then _
              else if (a - oldBase).toNat < oldSize then none
              else s.mem.cells a) = s.mem.cells a
            rw [hnf]; simp only [Bool.false_eq_true, ↓reduceIte, hidx, hold_idx]
          dsimp only [m'] at hm'_eq
          have hmp0 : (s.mem.perm a).mapped = true := by simpa [Mem.perm, hm'_eq] using hmp
          simpa [Mem.isAnon, hm'_eq] using han hmp0
  · have hin_eq : (fragPtsToUninit oldBase oldSize ⊙ fragAnonRange oldBase oldSize ⊙ bf).vaSlots =
        bf.vaSlots := by
      simp [fragPtsToUninit, fragAnonRange, vaAccount_zero_op]
    have hout_eq : (fragPtsTo oldBase (.own 1) bs ⊙
        fragPtsToUninit (oldBase + BitVec.ofNat 64 bs.length) (newSize - bs.length) ⊙
        fragAnonRange oldBase newSize ⊙ bf).vaSlots = bf.vaSlots := by
      simp [fragPtsTo, fragPtsToUninit, fragAnonRange, vaAccount_zero_op]
    rw [hin_eq] at hr_vas; rw [hout_eq]
    refine vaSlotsRel_mono_mem hr_vas fun a hp0 => ?_
    dsimp only [CpuState.setMem]
    have hnf : (s.mem.perm a).frozen = false := by rw [hp0]
    have hn_old : ¬ (a - oldBase).toNat < oldSize := fun hold_idx => by
      rw [(hbf_old a hold_idx).2.1] at hp0; cases hp0
    have hn_new : ¬ (a - oldBase).toNat < newSize := by omega
    have hm'_eq : m'.cells a = s.mem.cells a := by
      change (if (s.mem.perm a).frozen then s.mem.cells a
        else if (a - oldBase).toNat < newSize then _
        else if (a - oldBase).toNat < oldSize then none
        else s.mem.cells a) = s.mem.cells a
      rw [hnf]; simp only [Bool.false_eq_true, ↓reduceIte, hn_new, hn_old]
    dsimp only [m'] at hm'_eq
    simpa [Mem.perm, hm'_eq] using hp0

/-- `SYS_mremap` (`216`) with `MREMAP_MAYMOVE` (`1`) growing an anonymous writable allocation
    `[rb.x0, rb.x0 + oldAligned)` (with initialized prefix `bs` and uninitialized tail) to
    `newAligned ≤ g.slotBytes`: disjunctively either succeeds at `newBase` (moving `bs`,
    zero-extending to `newAligned`, and returning `newBase`) OR returns `errRet ∈ {-ENOMEM, EFAULT_RET}`
    (`s.oracle.mremapRefusal = some (.enomem | .efault)`, leaving all input resources untouched).
    Because `vaSlotsAt g 2` guarantees `sanitizeMmapAddr = some` and
    `fragPhysMem (newAligned - oldAligned)` covers the growth, `.OutOfMemory` is unreachable. -/
theorem step_sys_mremap_maymove_raw_at (g : VaGranularity) {pc : BitVec 64} {rb : MachineRegs}
    {bs : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MREMAP)
    (hflags : rb.x3 = MREMAP_MAYMOVE)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hold_pos : 0 < rb.x1.toNat)
    (hnew_pos : 0 < rb.x2.toNat)
    (hgrow : pageAlignUp rb.x1.toNat ≤ pageAlignUp rb.x2.toNat)
    (hnew : pageAlignUp rb.x2.toNat ≤ g.maxVmaBytes)
    (hold_lim : rb.x0.toNat + pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hbs_le : bs.length ≤ pageAlignUp rb.x1.toNat) :
    let oldAligned := pageAlignUp rb.x1.toNat
    let newAligned := pageAlignUp rb.x2.toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗
            ownFrag (fragPtsTo rb.x0 (.own 1) bs) ∗
            ownFrag (fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length)) ∗
            ownFrag (fragAnonRange rb.x0 oldAligned) ∗
            ownFrag (fragPhysMem (newAligned - oldAligned)) ∗
            ownFrag (fragVaSlotsAt g 2))
      iprop((∃ newBase : BitVec 64,
              ⌜MMAP_MIN_ADDR ≤ newBase.toNat ∧ newBase.toNat % PAGE_SIZE = 0 ∧
               newBase.toNat + newAligned ≤ USER_VA_LIMIT⌝ ∗
              ownFrag (fragRegs { rb with x0 := newBase }) ∗
              ownFrag (fragPtsTo newBase (.own 1) bs) ∗
              ownFrag (fragPtsToUninit (newBase + BitVec.ofNat 64 bs.length) (newAligned - bs.length)) ∗
              ownFrag (fragAnonRange newBase newAligned)) ∨
            (∃ errRet : BitVec 64,
              ⌜errRet = -ENOMEM ∨ errRet = EFAULT_RET⌝ ∗
              ownFrag (fragRegs { rb with x0 := errRet }) ∗
              ownFrag (fragPtsTo rb.x0 (.own 1) bs) ∗
              ownFrag (fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length)) ∗
              ownFrag (fragAnonRange rb.x0 oldAligned) ∗
              ownFrag (fragPhysMem (newAligned - oldAligned)) ∗
              ownFrag (fragVaSlotsAt g 2))) := by
  intro oldAligned newAligned
  let bIn := fragRegs rb ⊙ fragPtsTo rb.x0 (.own 1) bs ⊙
    fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
    fragAnonRange rb.x0 oldAligned ⊙ fragPhysMem (newAligned - oldAligned) ⊙ fragVaSlotsAt g 2
  refine rawStepAt4_of_frag (b := bIn)
    halign decode_svc0Word (by dsimp only [bIn]; simp only [ownFrag_op]; exact .rfl)
    fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs
    (bf := fragPtsTo rb.x0 (.own 1) bs ⊙
      fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
      fragAnonRange rb.x0 oldAligned ⊙ fragPhysMem (newAligned - oldAligned) ⊙ fragVaSlotsAt g 2)
    hrel_b
  have hlim_val : USER_VA_LIMIT = 2 ^ 48 := rfl
  have hpg_val : PAGE_SIZE = 4096 := rfl
  have hsb_le : g.maxVmaBytes ≤ 2 ^ 36 := g.maxVmaBytes_le_2_36
  have hold_pos_al : 0 < oldAligned := pageAlignUp_pos hold_pos
  have hnew_pos_al : 0 < newAligned := pageAlignUp_pos hnew_pos
  have hold64 : oldAligned ≤ 2 ^ 64 := by dsimp only [oldAligned] at *; omega
  have hbs64 : bs.length ≤ 2 ^ 64 := by omega
  have hx0_lim : rb.x0.toNat ≤ USER_VA_LIMIT := by omega
  have hunt : untaggedAddr rb.x0 = rb.x0 := untaggedAddr_of_le_userVaLimit hx0_lim
  have hnew_lim : rb.x2.toNat ≤ USER_VA_LIMIT := by
    have := le_pageAlignUp rb.x2.toNat
    omega
  have hold_le_max : rb.x1.toNat ≤ 2 ^ 64 - PAGE_SIZE := by
    have := le_pageAlignUp rb.x1.toNat
    omega
  -- Combine `fragPtsTo` + `fragPtsToUninit` into `fragPtsToUninit rb.x0 oldAligned`
  obtain ⟨hcells_bs, _, hrel_u0⟩ := ptsTo_full_cells_of_rel (s := s) (addr := rb.x0) (bs := bs)
    (bf := fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
      fragRegs rb ⊙ fragAnonRange rb.x0 oldAligned ⊙
      fragPhysMem (newAligned - oldAligned) ⊙ fragVaSlotsAt g 2)
    hbs64 (rel_perm (by dsimp only [bIn]; ac_rfl) hrel_b)
  have hcomb_eq :
      fragPtsToUninit rb.x0 bs.length ⊙
        fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) =
      fragPtsToUninit rb.x0 oldAligned := by
    have h1 := fragPtsToUninit_add (addr := rb.x0) (m := bs.length) (n := oldAligned - bs.length)
      (by omega)
    rw [show bs.length + (oldAligned - bs.length) = oldAligned by omega] at h1
    exact h1.symm
  have hrel_u : MachineRelProp s
      (fragPtsToUninit rb.x0 oldAligned ⊙
        (fragRegs rb ⊙ fragAnonRange rb.x0 oldAligned ⊙
          fragPhysMem (newAligned - oldAligned) ⊙ fragVaSlotsAt g 2)) := by
    refine rel_perm ?_ hrel_u0
    rw [← hcomb_eq]; ac_rfl
  obtain ⟨hall_nf, _, _, _⟩ :=
    machineRelProp_setMem_setPerm (s := s) (inTag := false) (outTag := false)
      (addr := rb.x0) (size := oldAligned)
      (bf := fragRegs rb ⊙ fragAnonRange rb.x0 oldAligned ⊙
        fragPhysMem (newAligned - oldAligned) ⊙ fragVaSlotsAt g 2)
      hold64 hrel_u
  have hpoint_rw : ∀ i, i < oldAligned → s.mem.perm (rb.x0 + BitVec.ofNat 64 i) = some Perm.rw := by
    have hro : MachineRelProp s (fragPtsToUninit rb.x0 oldAligned) :=
      machineRelProp_mono hrel_u ⟨_, rfl⟩
    intro i hi
    let a := rb.x0 + BitVec.ofNat 64 i
    have hsub : (a - rb.x0).toNat = i := by
      have hd : a - rb.x0 = BitVec.ofNat 64 i := by
        dsimp only [a]; rw [BitVec.add_comm rb.x0, BitVec.add_sub_cancel]
      rw [hd, BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega)]
    have hlt : (a - rb.x0).toNat < oldAligned := by omega
    have hda : (fragPtsToUninit rb.x0 oldAligned).dataMem a = some (.inl (.excl ⟨.uninit⟩)) := by
      simp only [fragPtsToUninit, hold64, hlt, ↓reduceIte]
    exact (hro.2.2.1 a _ hda).1
  have hall_rw : s.mem.allPerm (· == some Perm.rw) rb.x0 oldAligned = true := by
    apply allPerm_of_pointwise
    intro i hi; simp [hpoint_rw i hi]
  have hcanMap_old_f : s.mem.canMap rb.x0 oldAligned = false := by
    obtain ⟨k, hk⟩ := Nat.exists_eq_succ_of_ne_zero (Nat.ne_of_gt hold_pos_al)
    have hp0 : s.mem.perm rb.x0 = some Perm.rw := by
      simpa using hpoint_rw 0 hold_pos_al
    change s.mem.allPerm (fun p => !p.mapped) rb.x0 oldAligned = false
    rw [hk, Mem.allPerm, hp0]
    rfl
  have hall_anon_pt : ∀ i, i < oldAligned → s.mem.isAnon (rb.x0 + BitVec.ofNat 64 i) = true := by
    have hran : MachineRelProp s (fragAnonRange rb.x0 oldAligned) :=
      machineRelProp_mono hrel_u
        ⟨fragPtsToUninit rb.x0 oldAligned ⊙ fragRegs rb ⊙
          fragPhysMem (newAligned - oldAligned) ⊙ fragVaSlotsAt g 2, by ac_rfl⟩
    intro i hi
    let a := rb.x0 + BitVec.ofNat 64 i
    have hsub : (a - rb.x0).toNat = i := by
      have hd : a - rb.x0 = BitVec.ofNat 64 i := by
        dsimp only [a]; rw [BitVec.add_comm rb.x0, BitVec.add_sub_cancel]
      rw [hd, BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega)]
    have hlt : (a - rb.x0).toNat < oldAligned := by omega
    have han : (fragAnonRange rb.x0 oldAligned).anonMem a = some (Iris.toAgree (DiscreteVal.mk true)) := by
      simp only [MachineFragFor.anonMem, fragAnonRange, hold64, hlt, ↓reduceIte]
    exact (hran.2.2.2.2.1 a _ han).2 (by dsimp only [a]; rw [hpoint_rw i hi]; rfl)
  have hall_anon : s.mem.allAnon rb.x0 oldAligned = true :=
    allAnon_of_pointwise hall_anon_pt
  have hhd : Syscall.standard s = execMremap s := by
    change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
      | some (_, h) => h s
      | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execMremap s
    rw [readReg64_x8 hrb, hnr]; rfl
  have hfl_ok : (MREMAP_MAYMOVE != MREMAP_MAYMOVE) = false := rfl
  have hfl_zero : (MREMAP_MAYMOVE == 0#64) = false := rfl
  have hpg_ok : (rb.x0.toNat % PAGE_SIZE != 0) = false := by simp [hpg]
  have hnew_beq : (rb.x2.toNat == 0) = false := Bool.eq_false_iff.mpr fun h => by
    have := eq_of_beq h; omega
  have hold_beq : (rb.x1.toNat == 0) = false := Bool.eq_false_iff.mpr fun h => by
    have := eq_of_beq h; omega
  -- Branch on `s.oracle.mremapRefusal s.oracleIdx`
  rcases hmref : s.oracle.mremapRefusal s.oracleIdx with _ | (_ | _)
  · -- Oracle allows `mremap` -> succeeds at `newBase`!
    let mU := s.mem.unmapNonFrozen rb.x0 oldAligned
    -- Extract a free VA slot in `s.mem`, which remains free in `mU`!
    have hr_va : MachineRelProp s (fragVaSlotsAt g 2) :=
      machineRelProp_mono hrel_u
        ⟨fragPtsToUninit rb.x0 oldAligned ⊙ fragRegs rb ⊙
          fragAnonRange rb.x0 oldAligned ⊙ fragPhysMem (newAligned - oldAligned), by ac_rfl⟩
    have hvas_u : VaSlotsRel mU (VaAccount.ofPool g { val := 2 }) := by
      refine vaSlotsRel_mono_mem hr_va.2.2.2.2.2.2.2.2.2.2.2.2.2.1 fun a hp0 => ?_
      by_cases hcond : ((a - rb.x0).toNat < oldAligned && !(s.mem.perm a).frozen) = true
      · have hmU_none : mU.cells a = none := by
          change (if (a - rb.x0).toNat < oldAligned && !(s.mem.perm a).frozen then none else s.mem.cells a) = none
          rw [hcond]; rfl
        simp [Mem.perm, hmU_none]
      · have hmU_eq : mU.cells a = s.mem.cells a := by
          change (if (a - rb.x0).toNat < oldAligned && !(s.mem.perm a).frozen then none else s.mem.cells a) = _
          split
          · next htrue => exact absurd htrue hcond
          · rfl
        simpa [Mem.perm, hmU_eq] using hp0
    obtain ⟨newBase, hsan, hmin, hpg_new, hlim_new, hcanMap_u⟩ :=
      vaSlotsRel_sanitizeMmapAddr_some_at g (s.oracle.mmap s.oracleIdx) (by decide)
        hvas_u hnew_pos_al hnew (pageAlignUp_mod rb.x2.toNat)
    have hphys_net : newAligned - oldAligned ≤ s.physMemAvail :=
      (machineRelProp_sub_phys
        (bf := fragPtsToUninit rb.x0 oldAligned ⊙ fragRegs rb ⊙
          fragAnonRange rb.x0 oldAligned ⊙ fragVaSlotsAt g 2)
        (rel_perm (by ac_rfl) hrel_u)).1
    have hphys_ok : newAligned ≤ s.physMemAvail + oldAligned := by
      dsimp only [oldAligned, newAligned] at *; omega
    have hnew_nowrap : newBase.toNat + newAligned ≤ 2 ^ 64 := by omega
    let mem' := s.mem.remapRw rb.x0 oldAligned newBase newAligned
    let sOut := ((((s.setMem mem').setPhysMemAvail
      (s.physMemAvail + oldAligned - newAligned)).nextOracle).writeReg64 Reg.x0 newBase).advancePC
    have hm_enomem : (none == some MremapRefusal.enomem) = false := rfl
    have hm_efault : (none == some MremapRefusal.efault) = false := rfl
    have hstd : Syscall.standard s = sOut := by
      rw [hhd]; unfold execMremap
      rw [readReg64_x0 hrb, readReg64_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, hunt, hflags, hmref]
      dsimp only
      dsimp only [oldAligned, newAligned, mU] at hall_nf hcanMap_old_f hall_rw hall_anon hsan hphys_ok
      rw [hfl_ok, hfl_zero, hpg_ok, hnew_beq, hold_beq, hm_enomem, hm_efault,
          hall_nf, hcanMap_old_f, hall_rw, hall_anon]
      dsimp only [sOut, mem', oldAligned, newAligned]
      simp [hnew_lim, hold_le_max, hold_lim, hsan, hphys_ok]
    have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
      change evalSvc Syscall.standard s = _
      rw [evalSvc_eq_of_preserves_frozen]
      · exact hstd
      · intro a hfr
        rw [hstd]
        exact remapRw_preserves_frozen s.mem rb.x0 oldAligned newBase newAligned a hfr
      · rw [hstd]; rfl
      · rw [hstd]; rfl
    rw [heval]
    refine ⟨hrun, by dsimp only [sOut]; simp [CpuState.setMem, CpuState.setPhysMemAvail, CpuState.nextOracle, CpuState.advancePC, CpuState.writeReg64, hpc],
      fragRegs { rb with x0 := newBase } ⊙ fragPtsTo newBase (.own 1) bs ⊙
        fragPtsToUninit (newBase + BitVec.ofNat 64 bs.length) (newAligned - bs.length) ⊙
        fragAnonRange newBase newAligned,
      fun bf hrel => ?_,
      by
        simp only [ownFrag_op]
        refine (Iris.BI.exists_intro_trans newBase ?_).trans Iris.BI.or_intro_l
        exact pure_sep_intro_l ⟨hmin, hpg_new, hlim_new⟩ .rfl⟩
    obtain ⟨_, _, hrel_u0_bf⟩ := ptsTo_full_cells_of_rel (s := s) (addr := rb.x0) (bs := bs)
      (bf := fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
        fragRegs rb ⊙ fragAnonRange rb.x0 oldAligned ⊙
        fragPhysMem (newAligned - oldAligned) ⊙ fragVaSlotsAt g 2 ⊙ bf)
      hbs64 (rel_perm (by dsimp only [bIn]; ac_rfl) hrel)
    have hrel_u_bf : MachineRelProp s
        (fragPtsToUninit rb.x0 oldAligned ⊙ fragAnonRange rb.x0 oldAligned ⊙ fragVaSlotsAt g 2 ⊙
          (fragPhysMem (newAligned - oldAligned) ⊙ fragRegs rb ⊙ bf)) := by
      refine rel_perm ?_ hrel_u0_bf
      rw [← hcomb_eq]; ac_rfl
    have hr1 := machineRelProp_setMem_remapRw_at hnew hold64 hnew_nowrap hbs_le hgrow
      hcells_bs hall_anon_pt hcanMap_u hrel_u_bf
    obtain ⟨_, hr2⟩ := machineRelProp_sub_phys (s := s.setMem mem') (n := newAligned - oldAligned)
      (bf := fragRegs rb ⊙ fragPtsTo newBase (.own 1) bs ⊙
        fragPtsToUninit (newBase + BitVec.ofNat 64 bs.length) (newAligned - bs.length) ⊙
        fragAnonRange newBase newAligned ⊙ bf)
      (rel_perm (by ac_rfl) hr1)
    have hr3 := machineRelProp_nextOracle hr2
    have hphys_eq : s.physMemAvail + oldAligned - newAligned =
        s.physMemAvail - (newAligned - oldAligned) := by
      dsimp only [oldAligned, newAligned] at *; omega
    have hs_eq : ((s.setMem mem').setPhysMemAvail (s.physMemAvail + oldAligned - newAligned)).nextOracle =
        ((s.setMem mem').setPhysMemAvail (s.physMemAvail - (newAligned - oldAligned))).nextOracle := by
      rw [hphys_eq]
    rw [show (fragRegs { rb with x0 := newBase } ⊙ fragPtsTo newBase (.own 1) bs ⊙
          fragPtsToUninit (newBase + BitVec.ofNat 64 bs.length) (newAligned - bs.length) ⊙
          fragAnonRange newBase newAligned) ⊙ bf =
        fragRegs { rb with x0 := newBase } ⊙ fragPtsTo newBase (.own 1) bs ⊙
          fragPtsToUninit (newBase + BitVec.ofNat 64 bs.length) (newAligned - bs.length) ⊙
          fragAnonRange newBase newAligned ⊙ bf by ac_rfl]
    refine upd_regs
      (s := ((s.setMem mem').setPhysMemAvail (s.physMemAvail - (newAligned - oldAligned))).nextOracle)
      hr3 ?_
      (by dsimp only [sOut]; rw [hs_eq]; rfl)
      rfl ⟨rfl, rfl⟩
      (by dsimp only [sOut]; rw [hs_eq]; rfl)
      rfl rfl rfl rfl rfl
    dsimp only [sOut]
    rw [hs_eq, MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
    change { MachineRegs.ofState s with x0 := newBase } = _
    rw [hrb]
  · -- Oracle refuses `mremap` with `.enomem` -> returns `-ENOMEM`, preserves all resources!
    let sOut := ((s.nextOracle).writeReg64 Reg.x0 (-ENOMEM)).advancePC
    have hm_enomem : (some MremapRefusal.enomem == some MremapRefusal.enomem) = true := rfl
    have hstd : Syscall.standard s = sOut := by
      rw [hhd]; unfold execMremap
      rw [readReg64_x0 hrb, readReg64_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, hunt, hflags, hmref]
      dsimp only
      rw [hfl_ok, hpg_ok, hnew_beq, hold_beq, hm_enomem]
      dsimp only [sOut]
      simp [hnew_lim, hold_le_max]
    have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
      change evalSvc Syscall.standard s = _
      rw [evalSvc_eq_of_preserves_frozen]
      · exact hstd
      · intro a _; rw [hstd]; rfl
      · rw [hstd]; rfl
      · rw [hstd]; rfl
    rw [heval]
    refine ⟨hrun, by dsimp only [sOut]; simp [CpuState.nextOracle, CpuState.advancePC, CpuState.writeReg64, hpc],
      fragRegs { rb with x0 := -ENOMEM } ⊙ fragPtsTo rb.x0 (.own 1) bs ⊙
        fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
        fragAnonRange rb.x0 oldAligned ⊙ fragPhysMem (newAligned - oldAligned) ⊙ fragVaSlotsAt g 2,
      fun bf hrel => ?_,
      by
        simp only [ownFrag_op]
        refine (Iris.BI.exists_intro_trans (-ENOMEM) ?_).trans Iris.BI.or_intro_r
        exact pure_sep_intro_l (Or.inl rfl) .rfl⟩
    have hr1 : MachineRelProp s.nextOracle
        (fragRegs rb ⊙ fragPtsTo rb.x0 (.own 1) bs ⊙
          fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
          fragAnonRange rb.x0 oldAligned ⊙ fragPhysMem (newAligned - oldAligned) ⊙
          fragVaSlotsAt g 2 ⊙ bf) :=
      machineRelProp_nextOracle (rel_perm (by dsimp only [bIn]; ac_rfl) hrel)
    rw [show (fragRegs { rb with x0 := -ENOMEM } ⊙ fragPtsTo rb.x0 (.own 1) bs ⊙
          fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
          fragAnonRange rb.x0 oldAligned ⊙ fragPhysMem (newAligned - oldAligned) ⊙
          fragVaSlotsAt g 2) ⊙ bf =
        fragRegs { rb with x0 := -ENOMEM } ⊙ fragPtsTo rb.x0 (.own 1) bs ⊙
          fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
          fragAnonRange rb.x0 oldAligned ⊙ fragPhysMem (newAligned - oldAligned) ⊙
          fragVaSlotsAt g 2 ⊙ bf by ac_rfl]
    refine upd_regs (s := s.nextOracle) hr1 ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
    dsimp only [sOut]
    rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
    change { MachineRegs.ofState s with x0 := -ENOMEM } = _
    rw [hrb]
  · -- Oracle refuses `mremap` with `.efault` -> returns `EFAULT_RET`, preserves all resources!
    let sOut := ((s.nextOracle).writeReg64 Reg.x0 EFAULT_RET).advancePC
    have hm_enomem : (some MremapRefusal.efault == some MremapRefusal.enomem) = false := rfl
    have hm_efault : (some MremapRefusal.efault == some MremapRefusal.efault) = true := rfl
    have hstd : Syscall.standard s = sOut := by
      rw [hhd]; unfold execMremap
      rw [readReg64_x0 hrb, readReg64_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, hunt, hflags, hmref]
      dsimp only
      dsimp only [oldAligned] at hall_nf hcanMap_old_f hall_rw hall_anon
      rw [hfl_ok, hpg_ok, hnew_beq, hold_beq, hm_enomem, hall_nf, hcanMap_old_f, hall_rw, hall_anon, hm_efault]
      dsimp only [sOut]
      simp [hnew_lim, hold_le_max, hold_lim]
    have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
      change evalSvc Syscall.standard s = _
      rw [evalSvc_eq_of_preserves_frozen]
      · exact hstd
      · intro a _; rw [hstd]; rfl
      · rw [hstd]; rfl
      · rw [hstd]; rfl
    rw [heval]
    refine ⟨hrun, by dsimp only [sOut]; simp [CpuState.nextOracle, CpuState.advancePC, CpuState.writeReg64, hpc],
      fragRegs { rb with x0 := EFAULT_RET } ⊙ fragPtsTo rb.x0 (.own 1) bs ⊙
        fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
        fragAnonRange rb.x0 oldAligned ⊙ fragPhysMem (newAligned - oldAligned) ⊙ fragVaSlotsAt g 2,
      fun bf hrel => ?_,
      by
        simp only [ownFrag_op]
        refine (Iris.BI.exists_intro_trans EFAULT_RET ?_).trans Iris.BI.or_intro_r
        exact pure_sep_intro_l (Or.inr rfl) .rfl⟩
    have hr1 : MachineRelProp s.nextOracle
        (fragRegs rb ⊙ fragPtsTo rb.x0 (.own 1) bs ⊙
          fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
          fragAnonRange rb.x0 oldAligned ⊙ fragPhysMem (newAligned - oldAligned) ⊙
          fragVaSlotsAt g 2 ⊙ bf) :=
      machineRelProp_nextOracle (rel_perm (by dsimp only [bIn]; ac_rfl) hrel)
    rw [show (fragRegs { rb with x0 := EFAULT_RET } ⊙ fragPtsTo rb.x0 (.own 1) bs ⊙
          fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
          fragAnonRange rb.x0 oldAligned ⊙ fragPhysMem (newAligned - oldAligned) ⊙
          fragVaSlotsAt g 2) ⊙ bf =
        fragRegs { rb with x0 := EFAULT_RET } ⊙ fragPtsTo rb.x0 (.own 1) bs ⊙
          fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
          fragAnonRange rb.x0 oldAligned ⊙ fragPhysMem (newAligned - oldAligned) ⊙
          fragVaSlotsAt g 2 ⊙ bf by ac_rfl]
    refine upd_regs (s := s.nextOracle) hr1 ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
    dsimp only [sOut]
    rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
    change { MachineRegs.ofState s with x0 := EFAULT_RET } = _
    rw [hrb]

theorem step_sys_mremap_maymove_raw {pc : BitVec 64} {rb : MachineRegs} {bs : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MREMAP)
    (hflags : rb.x3 = MREMAP_MAYMOVE)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hold_pos : 0 < rb.x1.toNat)
    (hnew_pos : 0 < rb.x2.toNat)
    (hgrow : pageAlignUp rb.x1.toNat ≤ pageAlignUp rb.x2.toNat)
    (hnew36 : pageAlignUp rb.x2.toNat ≤ 2 ^ 36)
    (hold_lim : rb.x0.toNat + pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hbs_le : bs.length ≤ pageAlignUp rb.x1.toNat) :
    let oldAligned := pageAlignUp rb.x1.toNat
    let newAligned := pageAlignUp rb.x2.toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗
            ownFrag (fragPtsTo rb.x0 (.own 1) bs) ∗
            ownFrag (fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length)) ∗
            ownFrag (fragAnonRange rb.x0 oldAligned) ∗
            ownFrag (fragPhysMem (newAligned - oldAligned)) ∗
            ownFrag (fragVaSlots 2))
      iprop((∃ newBase : BitVec 64,
              ⌜MMAP_MIN_ADDR ≤ newBase.toNat ∧ newBase.toNat % PAGE_SIZE = 0 ∧
               newBase.toNat + newAligned ≤ USER_VA_LIMIT⌝ ∗
              ownFrag (fragRegs { rb with x0 := newBase }) ∗
              ownFrag (fragPtsTo newBase (.own 1) bs) ∗
              ownFrag (fragPtsToUninit (newBase + BitVec.ofNat 64 bs.length) (newAligned - bs.length)) ∗
              ownFrag (fragAnonRange newBase newAligned)) ∨
            (∃ errRet : BitVec 64,
              ⌜errRet = -ENOMEM ∨ errRet = EFAULT_RET⌝ ∗
              ownFrag (fragRegs { rb with x0 := errRet }) ∗
              ownFrag (fragPtsTo rb.x0 (.own 1) bs) ∗
              ownFrag (fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length)) ∗
              ownFrag (fragAnonRange rb.x0 oldAligned) ∗
              ownFrag (fragPhysMem (newAligned - oldAligned)) ∗
              ownFrag (fragVaSlots 2))) :=
  step_sys_mremap_maymove_raw_at .gib64 halign hnr hflags hpg hold_pos hnew_pos hgrow hnew36
    hold_lim hbs_le

/-- `vmaToken`-accounting `Mem.remapRw` transition: moves `fragVmaTokenAt g oldBase oldSize` onto
    `fragVmaTokenAt g newBase newSize` while **preserving** `fragVaSlotsAt g 2` (`0` net `vaSlots`
    consumed). -/
private theorem machineRelProp_setMem_remapRw_vma_gen_at {g : VaGranularity} {s : State}
    {oldBase newBase : BitVec 64} {oldSize newSize : Nat} {bs : List (BitVec 8)} {bf : MachineFrag}
    (hold_pos : 0 < oldSize)
    (hnew_pos : 0 < newSize)
    (hnew : newSize ≤ g.maxVmaBytes)
    (hold64 : oldSize ≤ 2 ^ 64)
    (hnew_nowrap : newBase.toNat + newSize ≤ 2 ^ 64)
    (hbs_old : bs.length ≤ oldSize)
    (hbs_new : bs.length ≤ newSize)
    (hcells_bs : ∀ (k : Nat) (hk : k < bs.length),
      s.mem.perm (oldBase + BitVec.ofNat 64 k) = some Perm.rw ∧
      s.mem.isLazyFree (oldBase + BitVec.ofNat 64 k) = false ∧
      s.mem.read8 (oldBase + BitVec.ofNat 64 k) = bs[k]'hk)
    (hall_anon : ∀ i, i < oldSize → s.mem.isAnon (oldBase + BitVec.ofNat 64 i) = true)
    (hcanMap_u : (s.mem.unmapNonFrozen oldBase oldSize).canMap newBase newSize = true)
    (hrel : MachineRelProp s
      (fragPtsToUninit oldBase oldSize ⊙ fragAnonRange oldBase oldSize ⊙
       fragVmaTokenAt g oldBase oldSize ⊙ fragVaSlotsAt g 2 ⊙ bf)) :
    MachineRelProp (s.setMem (s.mem.remapRw oldBase oldSize newBase newSize))
      (fragPtsTo newBase (.own 1) bs ⊙
        fragPtsToUninit (newBase + BitVec.ofNat 64 bs.length) (newSize - bs.length) ⊙
        fragAnonRange newBase newSize ⊙
        fragVmaTokenAt g newBase newSize ⊙ fragVaSlotsAt g 2 ⊙ bf) := by
  have hrel_no_vma : MachineRelProp s
      (fragPtsToUninit oldBase oldSize ⊙ fragAnonRange oldBase oldSize ⊙ fragVaSlotsAt g 2 ⊙ bf) :=
    machineRelProp_mono (rel_perm (by ac_rfl) hrel) ⟨fragVmaTokenAt g oldBase oldSize, rfl⟩
  have hm0 := machineRelProp_setMem_remapRw_gen_at hnew hold64 hnew_nowrap hbs_old hbs_new
    hcells_bs hall_anon hcanMap_u hrel_no_vma
  have hro : MachineRelProp s (fragPtsToUninit oldBase oldSize) :=
    machineRelProp_mono hrel ⟨_, rfl⟩
  let m' := s.mem.remapRw oldBase oldSize newBase newSize
  let outCore := fragPtsTo newBase (.own 1) bs ⊙
    fragPtsToUninit (newBase + BitVec.ofNat 64 bs.length) (newSize - bs.length) ⊙
    fragAnonRange newBase newSize ⊙ bf
  have hr_vas_in : VaSlotsRel s.mem
      ((fragVmaTokenAt g oldBase oldSize).vaSlots • ((fragVaSlotsAt g 2).vaSlots • bf.vaSlots)) := by
    have h0 := hrel.2.2.2.2.2.2.2.2.2.2.2.2.2.1
    have heq : (fragPtsToUninit oldBase oldSize ⊙ fragAnonRange oldBase oldSize ⊙
        fragVmaTokenAt g oldBase oldSize ⊙ fragVaSlotsAt g 2 ⊙ bf).vaSlots =
      (fragVmaTokenAt g oldBase oldSize).vaSlots • ((fragVaSlotsAt g 2).vaSlots • bf.vaSlots) := by
      simp [fragPtsToUninit, fragAnonRange, vaAccount_zero_op]
    rwa [heq] at h0
  have hvas_out : VaSlotsRel m'
      ((fragVmaTokenAt g newBase newSize).vaSlots • ((fragVaSlotsAt g 2).vaSlots • outCore.vaSlots)) := by
    have hout_eq : outCore.vaSlots = bf.vaSlots := by
      simp [outCore, fragPtsTo, fragPtsToUninit, fragAnonRange, vaAccount_zero_op]
    rw [hout_eq]
    refine vaSlotsRel_remap_vmaToken_at g hr_vas_in hold_pos hnew_pos hnew hnew_nowrap
      (fun a hout hold_idx => ?_) (fun a hout hnot_old hp0 => ?_)
    · have hnidx := not_sub_lt_of_outside hnew_nowrap hout
      have hda : (fragPtsToUninit oldBase oldSize).dataMem a = some (.inl (.excl ⟨.uninit⟩)) := by
        simp only [fragPtsToUninit, hold64, hold_idx, ↓reduceIte]
      have hperm_rw : s.mem.perm a = some Perm.rw := (hro.2.2.1 a _ hda).1
      have hnf : (s.mem.perm a).frozen = false := by rw [hperm_rw]; rfl
      have hm'_none : m'.cells a = none := by
        change (if (s.mem.perm a).frozen then s.mem.cells a
          else if (a - newBase).toNat < newSize then _
          else if (a - oldBase).toNat < oldSize then none
          else s.mem.cells a) = none
        rw [hnf]
        simp only [Bool.false_eq_true, ↓reduceIte, hnidx, hold_idx]
      simp [Mem.perm, hm'_none]
    · have hnidx := not_sub_lt_of_outside hnew_nowrap hout
      have hnf : (s.mem.perm a).frozen = false := by rw [hp0]
      have hm'_eq : m'.cells a = s.mem.cells a := by
        change (if (s.mem.perm a).frozen then s.mem.cells a
          else if (a - newBase).toNat < newSize then _
          else if (a - oldBase).toNat < oldSize then none
          else s.mem.cells a) = s.mem.cells a
        rw [hnf]
        simp only [Bool.false_eq_true, ↓reduceIte, hnidx, hnot_old]
      simpa [Mem.perm, hm'_eq] using hp0
  have hm_ins : MachineRelProp (s.setMem m')
      (fragVmaTokenAt g newBase newSize ⊙ fragVaSlotsAt g 2 ⊙ outCore) := by
    refine machineRelProp_of_eq_except_vaSlots (f := outCore) hm0 ?_ hvas_out
    refine MachineFrag.ext ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ rfl ?_ ?_ ?_ ?_ ?_ ?_ ?_
    all_goals simp [fragVmaTokenAt, fragVaSlotsAt, opt_none_op, dfun_none_op, natAdd_zero_op, exclBound_none_op]
  exact rel_perm (by dsimp only [outCore]; ac_rfl) hm_ins

theorem machineRelProp_setMem_remapRw_vma_at {g : VaGranularity} {s : State}
    {oldBase newBase : BitVec 64} {oldSize newSize : Nat} {bs : List (BitVec 8)} {bf : MachineFrag}
    (hold_pos : 0 < oldSize)
    (hnew_pos : 0 < newSize)
    (hnew : newSize ≤ g.maxVmaBytes)
    (hold64 : oldSize ≤ 2 ^ 64)
    (hnew_nowrap : newBase.toNat + newSize ≤ 2 ^ 64)
    (hbs_le : bs.length ≤ oldSize)
    (hgrow : oldSize ≤ newSize)
    (hcells_bs : ∀ (k : Nat) (hk : k < bs.length),
      s.mem.perm (oldBase + BitVec.ofNat 64 k) = some Perm.rw ∧
      s.mem.isLazyFree (oldBase + BitVec.ofNat 64 k) = false ∧
      s.mem.read8 (oldBase + BitVec.ofNat 64 k) = bs[k]'hk)
    (hall_anon : ∀ i, i < oldSize → s.mem.isAnon (oldBase + BitVec.ofNat 64 i) = true)
    (hcanMap_u : (s.mem.unmapNonFrozen oldBase oldSize).canMap newBase newSize = true)
    (hrel : MachineRelProp s
      (fragPtsToUninit oldBase oldSize ⊙ fragAnonRange oldBase oldSize ⊙
       fragVmaTokenAt g oldBase oldSize ⊙ fragVaSlotsAt g 2 ⊙ bf)) :
    MachineRelProp (s.setMem (s.mem.remapRw oldBase oldSize newBase newSize))
      (fragPtsTo newBase (.own 1) bs ⊙
        fragPtsToUninit (newBase + BitVec.ofNat 64 bs.length) (newSize - bs.length) ⊙
        fragAnonRange newBase newSize ⊙
        fragVmaTokenAt g newBase newSize ⊙ fragVaSlotsAt g 2 ⊙ bf) :=
  machineRelProp_setMem_remapRw_vma_gen_at hold_pos hnew_pos hnew hold64 hnew_nowrap hbs_le
    (Nat.le_trans hbs_le hgrow) hcells_bs hall_anon hcanMap_u hrel

theorem machineRelProp_setMem_remapRw_vma {s : State} {oldBase newBase : BitVec 64}
    {oldSize newSize : Nat} {bs : List (BitVec 8)} {bf : MachineFrag}
    (hold_pos : 0 < oldSize)
    (hnew_pos : 0 < newSize)
    (hnew36 : newSize ≤ 2 ^ 36)
    (hold64 : oldSize ≤ 2 ^ 64)
    (hnew_nowrap : newBase.toNat + newSize ≤ 2 ^ 64)
    (hbs_le : bs.length ≤ oldSize)
    (hgrow : oldSize ≤ newSize)
    (hcells_bs : ∀ (k : Nat) (hk : k < bs.length),
      s.mem.perm (oldBase + BitVec.ofNat 64 k) = some Perm.rw ∧
      s.mem.isLazyFree (oldBase + BitVec.ofNat 64 k) = false ∧
      s.mem.read8 (oldBase + BitVec.ofNat 64 k) = bs[k]'hk)
    (hall_anon : ∀ i, i < oldSize → s.mem.isAnon (oldBase + BitVec.ofNat 64 i) = true)
    (hcanMap_u : (s.mem.unmapNonFrozen oldBase oldSize).canMap newBase newSize = true)
    (hrel : MachineRelProp s
      (fragPtsToUninit oldBase oldSize ⊙ fragAnonRange oldBase oldSize ⊙
       fragVmaToken oldBase oldSize ⊙ fragVaSlots 2 ⊙ bf)) :
    MachineRelProp (s.setMem (s.mem.remapRw oldBase oldSize newBase newSize))
      (fragPtsTo newBase (.own 1) bs ⊙
        fragPtsToUninit (newBase + BitVec.ofNat 64 bs.length) (newSize - bs.length) ⊙
        fragAnonRange newBase newSize ⊙
        fragVmaToken newBase newSize ⊙ fragVaSlots 2 ⊙ bf) :=
  machineRelProp_setMem_remapRw_vma_at (g := .gib64) hold_pos hnew_pos hnew36 hold64 hnew_nowrap
    hbs_le hgrow hcells_bs hall_anon hcanMap_u hrel

private theorem execMremap_maymove_pre_at {g : VaGranularity} {s : State} {rb : MachineRegs}
    {bs : List (BitVec 8)}
    (hnr : rb.x8 = SYS_MREMAP)
    (hflags : rb.x3 = MREMAP_MAYMOVE)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hold_pos : 0 < rb.x1.toNat)
    (hnew_pos : 0 < rb.x2.toNat)
    (hgrow : pageAlignUp rb.x1.toNat ≤ pageAlignUp rb.x2.toNat)
    (hnew : pageAlignUp rb.x2.toNat ≤ g.maxVmaBytes)
    (hold_lim : rb.x0.toNat + pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hbs_le : bs.length ≤ pageAlignUp rb.x1.toNat)
    (hrel_b : MachineRelProp s
      (fragRegs rb ⊙ fragPtsTo rb.x0 (.own 1) bs ⊙
        fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (pageAlignUp rb.x1.toNat - bs.length) ⊙
        fragAnonRange rb.x0 (pageAlignUp rb.x1.toNat) ⊙
        fragPhysMem (pageAlignUp rb.x2.toNat - pageAlignUp rb.x1.toNat) ⊙ fragVaSlotsAt g 2)) :
    let oldAligned := pageAlignUp rb.x1.toNat
    let newAligned := pageAlignUp rb.x2.toNat
    MachineRegs.ofState s = rb ∧
    (∀ (k : Nat) (hk : k < bs.length),
      s.mem.perm (rb.x0 + BitVec.ofNat 64 k) = some Perm.rw ∧
      s.mem.isLazyFree (rb.x0 + BitVec.ofNat 64 k) = false ∧
      s.mem.read8 (rb.x0 + BitVec.ofNat 64 k) = bs[k]'hk) ∧
    (∀ i, i < oldAligned → s.mem.isAnon (rb.x0 + BitVec.ofNat 64 i) = true) ∧
    ((∃ newBase : BitVec 64,
        MMAP_MIN_ADDR ≤ newBase.toNat ∧
        newBase.toNat % PAGE_SIZE = 0 ∧
        newBase.toNat + newAligned ≤ USER_VA_LIMIT ∧
        (s.mem.unmapNonFrozen rb.x0 oldAligned).canMap newBase newAligned = true ∧
        Program.pureMem.evalInst (.system false 0#16) s =
          ((((s.setMem (s.mem.remapRw rb.x0 oldAligned newBase newAligned)).setPhysMemAvail
            (s.physMemAvail + oldAligned - newAligned)).nextOracle).writeReg64 Reg.x0 newBase).advancePC) ∨
     (∃ errRet : BitVec 64,
        (errRet = -ENOMEM ∨ errRet = EFAULT_RET) ∧
        Program.pureMem.evalInst (.system false 0#16) s =
          ((s.nextOracle).writeReg64 Reg.x0 errRet).advancePC)) := by
  intro oldAligned newAligned
  have hrb := regs_of_fragRegs
    (bf := fragPtsTo rb.x0 (.own 1) bs ⊙
      fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
      fragAnonRange rb.x0 oldAligned ⊙ fragPhysMem (newAligned - oldAligned) ⊙ fragVaSlotsAt g 2)
    hrel_b
  have hlim_val : USER_VA_LIMIT = 2 ^ 48 := rfl
  have hpg_val : PAGE_SIZE = 4096 := rfl
  have hsb_le : g.maxVmaBytes ≤ 2 ^ 36 := g.maxVmaBytes_le_2_36
  have hold_pos_al : 0 < oldAligned := pageAlignUp_pos hold_pos
  have hnew_pos_al : 0 < newAligned := pageAlignUp_pos hnew_pos
  have hold64 : oldAligned ≤ 2 ^ 64 := by dsimp only [oldAligned] at *; omega
  have hbs64 : bs.length ≤ 2 ^ 64 := by omega
  have hx0_lim : rb.x0.toNat ≤ USER_VA_LIMIT := by omega
  have hunt : untaggedAddr rb.x0 = rb.x0 := untaggedAddr_of_le_userVaLimit hx0_lim
  have hnew_lim : rb.x2.toNat ≤ USER_VA_LIMIT := by
    have := le_pageAlignUp rb.x2.toNat
    omega
  have hold_le_max : rb.x1.toNat ≤ 2 ^ 64 - PAGE_SIZE := by
    have := le_pageAlignUp rb.x1.toNat
    omega
  obtain ⟨hcells_bs, _, hrel_u0⟩ := ptsTo_full_cells_of_rel (s := s) (addr := rb.x0) (bs := bs)
    (bf := fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
      fragRegs rb ⊙ fragAnonRange rb.x0 oldAligned ⊙
      fragPhysMem (newAligned - oldAligned) ⊙ fragVaSlotsAt g 2)
    hbs64 (rel_perm (by dsimp only [oldAligned, newAligned]; ac_rfl) hrel_b)
  have hcomb_eq :
      fragPtsToUninit rb.x0 bs.length ⊙
        fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) =
      fragPtsToUninit rb.x0 oldAligned := by
    have h1 := fragPtsToUninit_add (addr := rb.x0) (m := bs.length) (n := oldAligned - bs.length)
      (by omega)
    rw [show bs.length + (oldAligned - bs.length) = oldAligned by omega] at h1
    exact h1.symm
  have hrel_u : MachineRelProp s
      (fragPtsToUninit rb.x0 oldAligned ⊙
        (fragRegs rb ⊙ fragAnonRange rb.x0 oldAligned ⊙
          fragPhysMem (newAligned - oldAligned) ⊙ fragVaSlotsAt g 2)) := by
    refine rel_perm ?_ hrel_u0
    rw [← hcomb_eq]; ac_rfl
  obtain ⟨hall_nf, _, _, _⟩ :=
    machineRelProp_setMem_setPerm (s := s) (inTag := false) (outTag := false)
      (addr := rb.x0) (size := oldAligned)
      (bf := fragRegs rb ⊙ fragAnonRange rb.x0 oldAligned ⊙
        fragPhysMem (newAligned - oldAligned) ⊙ fragVaSlotsAt g 2)
      hold64 hrel_u
  have hpoint_rw : ∀ i, i < oldAligned → s.mem.perm (rb.x0 + BitVec.ofNat 64 i) = some Perm.rw := by
    have hro : MachineRelProp s (fragPtsToUninit rb.x0 oldAligned) :=
      machineRelProp_mono hrel_u ⟨_, rfl⟩
    intro i hi
    let a := rb.x0 + BitVec.ofNat 64 i
    have hsub : (a - rb.x0).toNat = i := by
      have hd : a - rb.x0 = BitVec.ofNat 64 i := by
        dsimp only [a]; rw [BitVec.add_comm rb.x0, BitVec.add_sub_cancel]
      rw [hd, BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega)]
    have hlt : (a - rb.x0).toNat < oldAligned := by omega
    have hda : (fragPtsToUninit rb.x0 oldAligned).dataMem a = some (.inl (.excl ⟨.uninit⟩)) := by
      simp only [fragPtsToUninit, hold64, hlt, ↓reduceIte]
    exact (hro.2.2.1 a _ hda).1
  have hall_rw : s.mem.allPerm (· == some Perm.rw) rb.x0 oldAligned = true := by
    apply allPerm_of_pointwise
    intro i hi; simp [hpoint_rw i hi]
  have hcanMap_old_f : s.mem.canMap rb.x0 oldAligned = false := by
    obtain ⟨k, hk⟩ := Nat.exists_eq_succ_of_ne_zero (Nat.ne_of_gt hold_pos_al)
    have hp0 : s.mem.perm rb.x0 = some Perm.rw := by simpa using hpoint_rw 0 hold_pos_al
    change s.mem.allPerm (fun p => !p.mapped) rb.x0 oldAligned = false
    rw [hk, Mem.allPerm, hp0]; rfl
  have hall_anon_pt : ∀ i, i < oldAligned → s.mem.isAnon (rb.x0 + BitVec.ofNat 64 i) = true := by
    have hran : MachineRelProp s (fragAnonRange rb.x0 oldAligned) :=
      machineRelProp_mono hrel_u
        ⟨fragPtsToUninit rb.x0 oldAligned ⊙ fragRegs rb ⊙
          fragPhysMem (newAligned - oldAligned) ⊙ fragVaSlotsAt g 2, by ac_rfl⟩
    intro i hi
    let a := rb.x0 + BitVec.ofNat 64 i
    have hsub : (a - rb.x0).toNat = i := by
      have hd : a - rb.x0 = BitVec.ofNat 64 i := by
        dsimp only [a]; rw [BitVec.add_comm rb.x0, BitVec.add_sub_cancel]
      rw [hd, BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega)]
    have hlt : (a - rb.x0).toNat < oldAligned := by omega
    have han : (fragAnonRange rb.x0 oldAligned).anonMem a = some (Iris.toAgree (DiscreteVal.mk true)) := by
      simp only [MachineFragFor.anonMem, fragAnonRange, hold64, hlt, ↓reduceIte]
    exact (hran.2.2.2.2.1 a _ han).2 (by dsimp only [a]; rw [hpoint_rw i hi]; rfl)
  have hall_anon : s.mem.allAnon rb.x0 oldAligned = true :=
    allAnon_of_pointwise hall_anon_pt
  have hhd : Syscall.standard s = execMremap s := by
    change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
      | some (_, h) => h s
      | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execMremap s
    rw [readReg64_x8 hrb, hnr]; rfl
  refine ⟨hrb, hcells_bs, hall_anon_pt, ?_⟩
  have hfl_ok : (MREMAP_MAYMOVE != MREMAP_MAYMOVE) = false := rfl
  have hfl_zero : (MREMAP_MAYMOVE == 0#64) = false := rfl
  have hpg_ok : (rb.x0.toNat % PAGE_SIZE != 0) = false := by simp [hpg]
  have hnew_beq : (rb.x2.toNat == 0) = false := Bool.eq_false_iff.mpr fun h => by
    have := eq_of_beq h; omega
  have hold_beq : (rb.x1.toNat == 0) = false := Bool.eq_false_iff.mpr fun h => by
    have := eq_of_beq h; omega
  rcases hmref : s.oracle.mremapRefusal s.oracleIdx with _ | (_ | _)
  · let mU := s.mem.unmapNonFrozen rb.x0 oldAligned
    have hr_va : MachineRelProp s (fragVaSlotsAt g 2) :=
      machineRelProp_mono hrel_u
        ⟨fragPtsToUninit rb.x0 oldAligned ⊙ fragRegs rb ⊙
          fragAnonRange rb.x0 oldAligned ⊙ fragPhysMem (newAligned - oldAligned), by ac_rfl⟩
    have hvas_u : VaSlotsRel mU (VaAccount.ofPool g { val := 2 }) := by
      refine vaSlotsRel_mono_mem hr_va.2.2.2.2.2.2.2.2.2.2.2.2.2.1 fun a hp0 => ?_
      by_cases hcond : ((a - rb.x0).toNat < oldAligned && !(s.mem.perm a).frozen) = true
      · have hmU_none : mU.cells a = none := by
          change (if (a - rb.x0).toNat < oldAligned && !(s.mem.perm a).frozen then none else s.mem.cells a) = none
          rw [hcond]; rfl
        simp [Mem.perm, hmU_none]
      · have hmU_eq : mU.cells a = s.mem.cells a := by
          change (if (a - rb.x0).toNat < oldAligned && !(s.mem.perm a).frozen then none else s.mem.cells a) = _
          split
          · next htrue => exact absurd htrue hcond
          · rfl
        simpa [Mem.perm, hmU_eq] using hp0
    obtain ⟨newBase, hsan, hmin, hpg_new, hlim_new, hcanMap_u⟩ :=
      vaSlotsRel_sanitizeMmapAddr_some_at g (s.oracle.mmap s.oracleIdx) (by decide)
        hvas_u hnew_pos_al hnew (pageAlignUp_mod rb.x2.toNat)
    have hphys_net : newAligned - oldAligned ≤ s.physMemAvail :=
      (machineRelProp_sub_phys
        (bf := fragPtsToUninit rb.x0 oldAligned ⊙ fragRegs rb ⊙
          fragAnonRange rb.x0 oldAligned ⊙ fragVaSlotsAt g 2)
        (rel_perm (by ac_rfl) hrel_u)).1
    have hphys_ok : newAligned ≤ s.physMemAvail + oldAligned := by
      dsimp only [oldAligned, newAligned] at *; omega
    let sOut := ((((s.setMem (s.mem.remapRw rb.x0 oldAligned newBase newAligned)).setPhysMemAvail
      (s.physMemAvail + oldAligned - newAligned)).nextOracle).writeReg64 Reg.x0 newBase).advancePC
    have hm_enomem : (none == some MremapRefusal.enomem) = false := rfl
    have hm_efault : (none == some MremapRefusal.efault) = false := rfl
    have hstd : Syscall.standard s = sOut := by
      rw [hhd]; unfold execMremap
      rw [readReg64_x0 hrb, readReg64_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, hunt, hflags, hmref]
      dsimp only
      dsimp only [oldAligned, newAligned, mU] at hall_nf hcanMap_old_f hall_rw hall_anon hsan hphys_ok
      rw [hfl_ok, hfl_zero, hpg_ok, hnew_beq, hold_beq, hm_enomem, hm_efault,
          hall_nf, hcanMap_old_f, hall_rw, hall_anon]
      dsimp only [sOut, oldAligned, newAligned]
      simp [hnew_lim, hold_le_max, hold_lim, hsan, hphys_ok]
    refine Or.inl ⟨newBase, hmin, hpg_new, hlim_new, hcanMap_u, ?_⟩
    change evalSvc Syscall.standard s = sOut
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a hfr; rw [hstd]; exact remapRw_preserves_frozen s.mem rb.x0 oldAligned newBase newAligned a hfr
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  · let sOut := ((s.nextOracle).writeReg64 Reg.x0 (-ENOMEM)).advancePC
    have hm_enomem : (some MremapRefusal.enomem == some MremapRefusal.enomem) = true := rfl
    have hstd : Syscall.standard s = sOut := by
      rw [hhd]; unfold execMremap
      rw [readReg64_x0 hrb, readReg64_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, hunt, hflags, hmref]
      dsimp only
      rw [hfl_ok, hpg_ok, hnew_beq, hold_beq, hm_enomem]
      dsimp only [sOut]
      simp [hnew_lim, hold_le_max]
    refine Or.inr ⟨-ENOMEM, Or.inl rfl, ?_⟩
    change evalSvc Syscall.standard s = sOut
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a _; rw [hstd]; rfl
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  · let sOut := ((s.nextOracle).writeReg64 Reg.x0 EFAULT_RET).advancePC
    have hm_enomem : (some MremapRefusal.efault == some MremapRefusal.enomem) = false := rfl
    have hm_efault : (some MremapRefusal.efault == some MremapRefusal.efault) = true := rfl
    have hstd : Syscall.standard s = sOut := by
      rw [hhd]; unfold execMremap
      rw [readReg64_x0 hrb, readReg64_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, hunt, hflags, hmref]
      dsimp only
      dsimp only [oldAligned] at hall_nf hcanMap_old_f hall_rw hall_anon
      rw [hfl_ok, hpg_ok, hnew_beq, hold_beq, hm_enomem, hall_nf, hcanMap_old_f, hall_rw, hall_anon, hm_efault]
      dsimp only [sOut]
      simp [hnew_lim, hold_le_max, hold_lim]
    refine Or.inr ⟨EFAULT_RET, Or.inr rfl, ?_⟩
    change evalSvc Syscall.standard s = sOut
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a _; rw [hstd]; rfl
    · rw [hstd]; rfl
    · rw [hstd]; rfl

/-- `vmaToken`-accounting `SYS_mremap` (`216`, `MREMAP_MAYMOVE`): moves
    `fragVmaTokenAt g rb.x0 oldAligned` onto `fragVmaTokenAt g newBase newAligned` on success while
    **returning** `fragVaSlotsAt g 2` (`0` net `vaSlots` consumed), and preserves all input
    resources on refusal (`-ENOMEM` or `EFAULT_RET`). -/
theorem step_sys_mremap_maymove_vma_raw_at (g : VaGranularity) {pc : BitVec 64} {rb : MachineRegs}
    {bs : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MREMAP)
    (hflags : rb.x3 = MREMAP_MAYMOVE)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hold_pos : 0 < rb.x1.toNat)
    (hnew_pos : 0 < rb.x2.toNat)
    (hgrow : pageAlignUp rb.x1.toNat ≤ pageAlignUp rb.x2.toNat)
    (hnew : pageAlignUp rb.x2.toNat ≤ g.maxVmaBytes)
    (hold_lim : rb.x0.toNat + pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hbs_le : bs.length ≤ pageAlignUp rb.x1.toNat) :
    let oldAligned := pageAlignUp rb.x1.toNat
    let newAligned := pageAlignUp rb.x2.toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗
            ownFrag (fragPtsTo rb.x0 (.own 1) bs) ∗
            ownFrag (fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length)) ∗
            ownFrag (fragAnonRange rb.x0 oldAligned) ∗
            ownFrag (fragVmaTokenAt g rb.x0 oldAligned) ∗
            ownFrag (fragPhysMem (newAligned - oldAligned)) ∗
            ownFrag (fragVaSlotsAt g 2))
      iprop((∃ newBase : BitVec 64,
              ⌜MMAP_MIN_ADDR ≤ newBase.toNat ∧ newBase.toNat % PAGE_SIZE = 0 ∧
               newBase.toNat + newAligned ≤ USER_VA_LIMIT⌝ ∗
              ownFrag (fragRegs { rb with x0 := newBase }) ∗
              ownFrag (fragPtsTo newBase (.own 1) bs) ∗
              ownFrag (fragPtsToUninit (newBase + BitVec.ofNat 64 bs.length) (newAligned - bs.length)) ∗
              ownFrag (fragAnonRange newBase newAligned) ∗
              ownFrag (fragVmaTokenAt g newBase newAligned) ∗
              ownFrag (fragVaSlotsAt g 2)) ∨
            (∃ errRet : BitVec 64,
              ⌜errRet = -ENOMEM ∨ errRet = EFAULT_RET⌝ ∗
              ownFrag (fragRegs { rb with x0 := errRet }) ∗
              ownFrag (fragPtsTo rb.x0 (.own 1) bs) ∗
              ownFrag (fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length)) ∗
              ownFrag (fragAnonRange rb.x0 oldAligned) ∗
              ownFrag (fragVmaTokenAt g rb.x0 oldAligned) ∗
              ownFrag (fragPhysMem (newAligned - oldAligned)) ∗
              ownFrag (fragVaSlotsAt g 2))) := by
  intro oldAligned newAligned
  let bIn := fragRegs rb ⊙ fragPtsTo rb.x0 (.own 1) bs ⊙
    fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
    fragAnonRange rb.x0 oldAligned ⊙ fragVmaTokenAt g rb.x0 oldAligned ⊙
    fragPhysMem (newAligned - oldAligned) ⊙ fragVaSlotsAt g 2
  refine rawStepAt4_of_frag (b := bIn)
    halign decode_svc0Word (by dsimp only [bIn]; simp only [ownFrag_op]; exact .rfl)
    fun s hrun hpc hrel_b => ?_
  have hrel_b' : MachineRelProp s
      ((fragRegs rb ⊙ fragPtsTo rb.x0 (.own 1) bs ⊙
        fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
        fragAnonRange rb.x0 oldAligned ⊙ fragPhysMem (newAligned - oldAligned) ⊙ fragVaSlotsAt g 2) ⊙
        fragVmaTokenAt g rb.x0 oldAligned) :=
    rel_perm (by dsimp only [bIn]; ac_rfl) hrel_b
  have hrel_no_vma := machineRelProp_mono hrel_b' ⟨fragVmaTokenAt g rb.x0 oldAligned, rfl⟩
  obtain ⟨hrb, hcells_bs, hall_anon_pt, hev⟩ := execMremap_maymove_pre_at
    hnr hflags hpg hold_pos hnew_pos hgrow hnew hold_lim hbs_le hrel_no_vma
  have hold_pos_al : 0 < oldAligned := pageAlignUp_pos hold_pos
  have hnew_pos_al : 0 < newAligned := pageAlignUp_pos hnew_pos
  have hlim_val : USER_VA_LIMIT = 2 ^ 48 := rfl
  have hsb_le : g.maxVmaBytes ≤ 2 ^ 36 := g.maxVmaBytes_le_2_36
  have hold64 : oldAligned ≤ 2 ^ 64 := by dsimp only [oldAligned] at *; omega
  have hbs64 : bs.length ≤ 2 ^ 64 := by omega
  have hcomb_eq :
      fragPtsToUninit rb.x0 bs.length ⊙
        fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) =
      fragPtsToUninit rb.x0 oldAligned := by
    have h1 := fragPtsToUninit_add (addr := rb.x0) (m := bs.length) (n := oldAligned - bs.length)
      (by omega)
    rw [show bs.length + (oldAligned - bs.length) = oldAligned by omega] at h1
    exact h1.symm
  rcases hev with ⟨newBase, hmin, hpg_new, hlim_new, hcanMap_u, heval⟩ | ⟨errRet, herr, heval⟩
  · have hnew_nowrap : newBase.toNat + newAligned ≤ 2 ^ 64 := by dsimp only [newAligned] at *; omega
    let mem' := s.mem.remapRw rb.x0 oldAligned newBase newAligned
    rw [heval]
    refine ⟨hrun, by simp [CpuState.setMem, CpuState.setPhysMemAvail, CpuState.nextOracle, CpuState.advancePC, CpuState.writeReg64, hpc],
      fragRegs { rb with x0 := newBase } ⊙ fragPtsTo newBase (.own 1) bs ⊙
        fragPtsToUninit (newBase + BitVec.ofNat 64 bs.length) (newAligned - bs.length) ⊙
        fragAnonRange newBase newAligned ⊙ fragVmaTokenAt g newBase newAligned ⊙ fragVaSlotsAt g 2,
      fun bf hrel => ?_,
      by
        simp only [ownFrag_op]
        refine (Iris.BI.exists_intro_trans newBase ?_).trans Iris.BI.or_intro_l
        exact pure_sep_intro_l ⟨hmin, hpg_new, hlim_new⟩ .rfl⟩
    obtain ⟨_, _, hrel_u0_bf⟩ := ptsTo_full_cells_of_rel (s := s) (addr := rb.x0) (bs := bs)
      (bf := fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
        fragRegs rb ⊙ fragAnonRange rb.x0 oldAligned ⊙ fragVmaTokenAt g rb.x0 oldAligned ⊙
        fragPhysMem (newAligned - oldAligned) ⊙ fragVaSlotsAt g 2 ⊙ bf)
      hbs64 (rel_perm (by dsimp only [bIn]; ac_rfl) hrel)
    have hrel_u_bf : MachineRelProp s
        (fragPtsToUninit rb.x0 oldAligned ⊙ fragAnonRange rb.x0 oldAligned ⊙
          fragVmaTokenAt g rb.x0 oldAligned ⊙ fragVaSlotsAt g 2 ⊙
          (fragPhysMem (newAligned - oldAligned) ⊙ fragRegs rb ⊙ bf)) := by
      refine rel_perm ?_ hrel_u0_bf; rw [← hcomb_eq]; ac_rfl
    have hr1 := machineRelProp_setMem_remapRw_vma_at hold_pos_al hnew_pos_al hnew hold64
      hnew_nowrap hbs_le hgrow hcells_bs hall_anon_pt hcanMap_u hrel_u_bf
    obtain ⟨_, hr2⟩ := machineRelProp_sub_phys (s := s.setMem mem') (n := newAligned - oldAligned)
      (bf := fragRegs rb ⊙ fragPtsTo newBase (.own 1) bs ⊙
        fragPtsToUninit (newBase + BitVec.ofNat 64 bs.length) (newAligned - bs.length) ⊙
        fragAnonRange newBase newAligned ⊙ fragVmaTokenAt g newBase newAligned ⊙ fragVaSlotsAt g 2 ⊙ bf)
      (rel_perm (by ac_rfl) hr1)
    have hr3 := machineRelProp_nextOracle hr2
    have hphys_eq : s.physMemAvail + oldAligned - newAligned =
        s.physMemAvail - (newAligned - oldAligned) := by dsimp only [oldAligned, newAligned] at *; omega
    have hs_eq : ((s.setMem mem').setPhysMemAvail (s.physMemAvail + oldAligned - newAligned)).nextOracle =
        ((s.setMem mem').setPhysMemAvail (s.physMemAvail - (newAligned - oldAligned))).nextOracle := by
      rw [hphys_eq]
    rw [show (fragRegs { rb with x0 := newBase } ⊙ fragPtsTo newBase (.own 1) bs ⊙
          fragPtsToUninit (newBase + BitVec.ofNat 64 bs.length) (newAligned - bs.length) ⊙
          fragAnonRange newBase newAligned ⊙ fragVmaTokenAt g newBase newAligned ⊙ fragVaSlotsAt g 2) ⊙ bf =
        fragRegs { rb with x0 := newBase } ⊙ fragPtsTo newBase (.own 1) bs ⊙
          fragPtsToUninit (newBase + BitVec.ofNat 64 bs.length) (newAligned - bs.length) ⊙
          fragAnonRange newBase newAligned ⊙ fragVmaTokenAt g newBase newAligned ⊙ fragVaSlotsAt g 2 ⊙ bf by ac_rfl]
    refine upd_regs
      (s := ((s.setMem mem').setPhysMemAvail (s.physMemAvail - (newAligned - oldAligned))).nextOracle)
      hr3 ?_
      (by dsimp only [mem', oldAligned, newAligned] at hs_eq; rw [hs_eq]; rfl)
      rfl ⟨rfl, rfl⟩
      (by dsimp only [mem', oldAligned, newAligned] at hs_eq; rw [hs_eq]; rfl)
      rfl rfl rfl rfl rfl
    dsimp only [mem', oldAligned, newAligned] at hs_eq
    rw [hs_eq, MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
    change { MachineRegs.ofState s with x0 := newBase } = _; rw [hrb]
  · rw [heval]
    refine ⟨hrun, by simp [CpuState.nextOracle, CpuState.advancePC, CpuState.writeReg64, hpc],
      fragRegs { rb with x0 := errRet } ⊙ fragPtsTo rb.x0 (.own 1) bs ⊙
        fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
        fragAnonRange rb.x0 oldAligned ⊙ fragVmaTokenAt g rb.x0 oldAligned ⊙
        fragPhysMem (newAligned - oldAligned) ⊙ fragVaSlotsAt g 2,
      fun bf hrel => ?_,
      by
        simp only [ownFrag_op]
        refine (Iris.BI.exists_intro_trans errRet ?_).trans Iris.BI.or_intro_r
        exact pure_sep_intro_l herr .rfl⟩
    have hr1 : MachineRelProp s.nextOracle
        (fragRegs rb ⊙ fragPtsTo rb.x0 (.own 1) bs ⊙
          fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
          fragAnonRange rb.x0 oldAligned ⊙ fragVmaTokenAt g rb.x0 oldAligned ⊙
          fragPhysMem (newAligned - oldAligned) ⊙ fragVaSlotsAt g 2 ⊙ bf) :=
      machineRelProp_nextOracle (rel_perm (by dsimp only [bIn]; ac_rfl) hrel)
    rw [show (fragRegs { rb with x0 := errRet } ⊙ fragPtsTo rb.x0 (.own 1) bs ⊙
          fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
          fragAnonRange rb.x0 oldAligned ⊙ fragVmaTokenAt g rb.x0 oldAligned ⊙
          fragPhysMem (newAligned - oldAligned) ⊙ fragVaSlotsAt g 2) ⊙ bf =
        fragRegs { rb with x0 := errRet } ⊙ fragPtsTo rb.x0 (.own 1) bs ⊙
          fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
          fragAnonRange rb.x0 oldAligned ⊙ fragVmaTokenAt g rb.x0 oldAligned ⊙
          fragPhysMem (newAligned - oldAligned) ⊙ fragVaSlotsAt g 2 ⊙ bf by ac_rfl]
    refine upd_regs (s := s.nextOracle) hr1 ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
    rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
    change { MachineRegs.ofState s with x0 := errRet } = _; rw [hrb]

theorem step_sys_mremap_maymove_vma_raw {pc : BitVec 64} {rb : MachineRegs} {bs : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MREMAP)
    (hflags : rb.x3 = MREMAP_MAYMOVE)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hold_pos : 0 < rb.x1.toNat)
    (hnew_pos : 0 < rb.x2.toNat)
    (hgrow : pageAlignUp rb.x1.toNat ≤ pageAlignUp rb.x2.toNat)
    (hnew36 : pageAlignUp rb.x2.toNat ≤ 2 ^ 36)
    (hold_lim : rb.x0.toNat + pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hbs_le : bs.length ≤ pageAlignUp rb.x1.toNat) :
    let oldAligned := pageAlignUp rb.x1.toNat
    let newAligned := pageAlignUp rb.x2.toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗
            ownFrag (fragPtsTo rb.x0 (.own 1) bs) ∗
            ownFrag (fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length)) ∗
            ownFrag (fragAnonRange rb.x0 oldAligned) ∗
            ownFrag (fragVmaToken rb.x0 oldAligned) ∗
            ownFrag (fragPhysMem (newAligned - oldAligned)) ∗
            ownFrag (fragVaSlots 2))
      iprop((∃ newBase : BitVec 64,
              ⌜MMAP_MIN_ADDR ≤ newBase.toNat ∧ newBase.toNat % PAGE_SIZE = 0 ∧
               newBase.toNat + newAligned ≤ USER_VA_LIMIT⌝ ∗
              ownFrag (fragRegs { rb with x0 := newBase }) ∗
              ownFrag (fragPtsTo newBase (.own 1) bs) ∗
              ownFrag (fragPtsToUninit (newBase + BitVec.ofNat 64 bs.length) (newAligned - bs.length)) ∗
              ownFrag (fragAnonRange newBase newAligned) ∗
              ownFrag (fragVmaToken newBase newAligned) ∗
              ownFrag (fragVaSlots 2)) ∨
            (∃ errRet : BitVec 64,
              ⌜errRet = -ENOMEM ∨ errRet = EFAULT_RET⌝ ∗
              ownFrag (fragRegs { rb with x0 := errRet }) ∗
              ownFrag (fragPtsTo rb.x0 (.own 1) bs) ∗
              ownFrag (fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length)) ∗
              ownFrag (fragAnonRange rb.x0 oldAligned) ∗
              ownFrag (fragVmaToken rb.x0 oldAligned) ∗
              ownFrag (fragPhysMem (newAligned - oldAligned)) ∗
              ownFrag (fragVaSlots 2))) :=
  step_sys_mremap_maymove_vma_raw_at .gib64 halign hnr hflags hpg hold_pos hnew_pos hgrow hnew36
    hold_lim hbs_le

private theorem execMremap_maymove_shrink_pre_at {g : VaGranularity} {s : State} {rb : MachineRegs}
    {bs : List (BitVec 8)}
    (hnr : rb.x8 = SYS_MREMAP)
    (hflags : rb.x3 = MREMAP_MAYMOVE)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hold_pos : 0 < rb.x1.toNat)
    (hnew_pos : 0 < rb.x2.toNat)
    (hshrink : pageAlignUp rb.x2.toNat ≤ pageAlignUp rb.x1.toNat)
    (hnew : pageAlignUp rb.x2.toNat ≤ g.maxVmaBytes)
    (hold_lim : rb.x0.toNat + pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hbs_le : bs.length ≤ pageAlignUp rb.x1.toNat)
    (hrel_b : MachineRelProp s
      (fragRegs rb ⊙ fragPtsTo rb.x0 (.own 1) bs ⊙
        fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (pageAlignUp rb.x1.toNat - bs.length) ⊙
        fragAnonRange rb.x0 (pageAlignUp rb.x1.toNat) ⊙ fragVaSlotsAt g 2)) :
    let oldAligned := pageAlignUp rb.x1.toNat
    let newAligned := pageAlignUp rb.x2.toNat
    MachineRegs.ofState s = rb ∧
    (∀ (k : Nat) (hk : k < bs.length),
      s.mem.perm (rb.x0 + BitVec.ofNat 64 k) = some Perm.rw ∧
      s.mem.isLazyFree (rb.x0 + BitVec.ofNat 64 k) = false ∧
      s.mem.read8 (rb.x0 + BitVec.ofNat 64 k) = bs[k]'hk) ∧
    (∀ i, i < oldAligned → s.mem.isAnon (rb.x0 + BitVec.ofNat 64 i) = true) ∧
    ((∃ newBase : BitVec 64,
        MMAP_MIN_ADDR ≤ newBase.toNat ∧
        newBase.toNat % PAGE_SIZE = 0 ∧
        newBase.toNat + newAligned ≤ USER_VA_LIMIT ∧
        (s.mem.unmapNonFrozen rb.x0 oldAligned).canMap newBase newAligned = true ∧
        Program.pureMem.evalInst (.system false 0#16) s =
          ((((s.setMem (s.mem.remapRw rb.x0 oldAligned newBase newAligned)).setPhysMemAvail
            (s.physMemAvail + oldAligned - newAligned)).nextOracle).writeReg64 Reg.x0 newBase).advancePC) ∨
     (∃ errRet : BitVec 64,
        (errRet = -ENOMEM ∨ errRet = EFAULT_RET) ∧
        Program.pureMem.evalInst (.system false 0#16) s =
          ((s.nextOracle).writeReg64 Reg.x0 errRet).advancePC)) := by
  intro oldAligned newAligned
  have hrb := regs_of_fragRegs
    (bf := fragPtsTo rb.x0 (.own 1) bs ⊙
      fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
      fragAnonRange rb.x0 oldAligned ⊙ fragVaSlotsAt g 2)
    hrel_b
  have hlim_val : USER_VA_LIMIT = 2 ^ 48 := rfl
  have hpg_val : PAGE_SIZE = 4096 := rfl
  have hsb_le : g.maxVmaBytes ≤ 2 ^ 36 := g.maxVmaBytes_le_2_36
  have hold_pos_al : 0 < oldAligned := pageAlignUp_pos hold_pos
  have hnew_pos_al : 0 < newAligned := pageAlignUp_pos hnew_pos
  have hold64 : oldAligned ≤ 2 ^ 64 := by dsimp only [oldAligned] at *; omega
  have hbs_old : bs.length ≤ oldAligned := hbs_le
  have hbs64 : bs.length ≤ 2 ^ 64 := by omega
  have hx0_lim : rb.x0.toNat ≤ USER_VA_LIMIT := by omega
  have hunt : untaggedAddr rb.x0 = rb.x0 := untaggedAddr_of_le_userVaLimit hx0_lim
  have hnew_lim : rb.x2.toNat ≤ USER_VA_LIMIT := by
    have := le_pageAlignUp rb.x2.toNat
    dsimp only [oldAligned, newAligned] at *; omega
  have hold_le_max : rb.x1.toNat ≤ 2 ^ 64 - PAGE_SIZE := by
    have := le_pageAlignUp rb.x1.toNat
    dsimp only [oldAligned] at *; omega
  obtain ⟨hcells_bs, _, hrel_u0⟩ := ptsTo_full_cells_of_rel (s := s) (addr := rb.x0) (bs := bs)
    (bf := fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
      fragRegs rb ⊙ fragAnonRange rb.x0 oldAligned ⊙ fragVaSlotsAt g 2)
    hbs64 (rel_perm (by dsimp only [oldAligned]; ac_rfl) hrel_b)
  have hcomb_eq :
      fragPtsToUninit rb.x0 bs.length ⊙
        fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) =
      fragPtsToUninit rb.x0 oldAligned := by
    have h1 := fragPtsToUninit_add (addr := rb.x0) (m := bs.length) (n := oldAligned - bs.length)
      (by omega)
    rw [show bs.length + (oldAligned - bs.length) = oldAligned by omega] at h1
    exact h1.symm
  have hrel_u : MachineRelProp s
      (fragPtsToUninit rb.x0 oldAligned ⊙
        (fragRegs rb ⊙ fragAnonRange rb.x0 oldAligned ⊙ fragVaSlotsAt g 2)) := by
    refine rel_perm ?_ hrel_u0
    rw [← hcomb_eq]; ac_rfl
  obtain ⟨hall_nf, _, _, _⟩ :=
    machineRelProp_setMem_setPerm (s := s) (inTag := false) (outTag := false)
      (addr := rb.x0) (size := oldAligned)
      (bf := fragRegs rb ⊙ fragAnonRange rb.x0 oldAligned ⊙ fragVaSlotsAt g 2)
      hold64 hrel_u
  have hpoint_rw : ∀ i, i < oldAligned → s.mem.perm (rb.x0 + BitVec.ofNat 64 i) = some Perm.rw := by
    have hro : MachineRelProp s (fragPtsToUninit rb.x0 oldAligned) :=
      machineRelProp_mono hrel_u ⟨_, rfl⟩
    intro i hi
    let a := rb.x0 + BitVec.ofNat 64 i
    have hsub : (a - rb.x0).toNat = i := by
      have hd : a - rb.x0 = BitVec.ofNat 64 i := by
        dsimp only [a]; rw [BitVec.add_comm rb.x0, BitVec.add_sub_cancel]
      rw [hd, BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega)]
    have hlt : (a - rb.x0).toNat < oldAligned := by omega
    have hda : (fragPtsToUninit rb.x0 oldAligned).dataMem a = some (.inl (.excl ⟨.uninit⟩)) := by
      simp only [fragPtsToUninit, hold64, hlt, ↓reduceIte]
    exact (hro.2.2.1 a _ hda).1
  have hall_rw : s.mem.allPerm (· == some Perm.rw) rb.x0 oldAligned = true := by
    apply allPerm_of_pointwise
    intro i hi; simp [hpoint_rw i hi]
  have hcanMap_old_f : s.mem.canMap rb.x0 oldAligned = false := by
    obtain ⟨k, hk⟩ := Nat.exists_eq_succ_of_ne_zero (Nat.ne_of_gt hold_pos_al)
    have hp0 : s.mem.perm rb.x0 = some Perm.rw := by simpa using hpoint_rw 0 hold_pos_al
    change s.mem.allPerm (fun p => !p.mapped) rb.x0 oldAligned = false
    rw [hk, Mem.allPerm, hp0]; rfl
  have hall_anon_pt : ∀ i, i < oldAligned → s.mem.isAnon (rb.x0 + BitVec.ofNat 64 i) = true := by
    have hran : MachineRelProp s (fragAnonRange rb.x0 oldAligned) :=
      machineRelProp_mono hrel_u
        ⟨fragPtsToUninit rb.x0 oldAligned ⊙ fragRegs rb ⊙ fragVaSlotsAt g 2, by ac_rfl⟩
    intro i hi
    let a := rb.x0 + BitVec.ofNat 64 i
    have hsub : (a - rb.x0).toNat = i := by
      have hd : a - rb.x0 = BitVec.ofNat 64 i := by
        dsimp only [a]; rw [BitVec.add_comm rb.x0, BitVec.add_sub_cancel]
      rw [hd, BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega)]
    have hlt : (a - rb.x0).toNat < oldAligned := by omega
    have han : (fragAnonRange rb.x0 oldAligned).anonMem a = some (Iris.toAgree (DiscreteVal.mk true)) := by
      simp only [MachineFragFor.anonMem, fragAnonRange, hold64, hlt, ↓reduceIte]
    exact (hran.2.2.2.2.1 a _ han).2 (by dsimp only [a]; rw [hpoint_rw i hi]; rfl)
  have hall_anon : s.mem.allAnon rb.x0 oldAligned = true :=
    allAnon_of_pointwise hall_anon_pt
  have hhd : Syscall.standard s = execMremap s := by
    change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
      | some (_, h) => h s
      | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execMremap s
    rw [readReg64_x8 hrb, hnr]; rfl
  refine ⟨hrb, hcells_bs, hall_anon_pt, ?_⟩
  have hfl_ok : (MREMAP_MAYMOVE != MREMAP_MAYMOVE) = false := rfl
  have hfl_zero : (MREMAP_MAYMOVE == 0#64) = false := rfl
  have hpg_ok : (rb.x0.toNat % PAGE_SIZE != 0) = false := by simp [hpg]
  have hnew_beq : (rb.x2.toNat == 0) = false := Bool.eq_false_iff.mpr fun h => by
    have := eq_of_beq h; omega
  have hold_beq : (rb.x1.toNat == 0) = false := Bool.eq_false_iff.mpr fun h => by
    have := eq_of_beq h; omega
  rcases hmref : s.oracle.mremapRefusal s.oracleIdx with _ | (_ | _)
  · let mU := s.mem.unmapNonFrozen rb.x0 oldAligned
    have hr_va : MachineRelProp s (fragVaSlotsAt g 2) :=
      machineRelProp_mono hrel_u
        ⟨fragPtsToUninit rb.x0 oldAligned ⊙ fragRegs rb ⊙ fragAnonRange rb.x0 oldAligned, by ac_rfl⟩
    have hvas_u : VaSlotsRel mU (VaAccount.ofPool g { val := 2 }) := by
      refine vaSlotsRel_mono_mem hr_va.2.2.2.2.2.2.2.2.2.2.2.2.2.1 fun a hp0 => ?_
      by_cases hcond : ((a - rb.x0).toNat < oldAligned && !(s.mem.perm a).frozen) = true
      · have hmU_none : mU.cells a = none := by
          change (if (a - rb.x0).toNat < oldAligned && !(s.mem.perm a).frozen then none else s.mem.cells a) = none
          rw [hcond]; rfl
        simp [Mem.perm, hmU_none]
      · have hmU_eq : mU.cells a = s.mem.cells a := by
          change (if (a - rb.x0).toNat < oldAligned && !(s.mem.perm a).frozen then none else s.mem.cells a) = _
          split
          · next htrue => exact absurd htrue hcond
          · rfl
        simpa [Mem.perm, hmU_eq] using hp0
    obtain ⟨newBase, hsan, hmin, hpg_new, hlim_new, hcanMap_u⟩ :=
      vaSlotsRel_sanitizeMmapAddr_some_at g (s.oracle.mmap s.oracleIdx) (by decide)
        hvas_u hnew_pos_al hnew (pageAlignUp_mod rb.x2.toNat)
    have hphys_ok : newAligned ≤ s.physMemAvail + oldAligned := by
      dsimp only [oldAligned, newAligned] at *; omega
    let sOut := ((((s.setMem (s.mem.remapRw rb.x0 oldAligned newBase newAligned)).setPhysMemAvail
      (s.physMemAvail + oldAligned - newAligned)).nextOracle).writeReg64 Reg.x0 newBase).advancePC
    have hm_enomem : (none == some MremapRefusal.enomem) = false := rfl
    have hm_efault : (none == some MremapRefusal.efault) = false := rfl
    have hstd : Syscall.standard s = sOut := by
      rw [hhd]; unfold execMremap
      rw [readReg64_x0 hrb, readReg64_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, hunt, hflags, hmref]
      dsimp only
      dsimp only [oldAligned, newAligned, mU] at hall_nf hcanMap_old_f hall_rw hall_anon hsan hphys_ok
      rw [hfl_ok, hfl_zero, hpg_ok, hnew_beq, hold_beq, hm_enomem, hm_efault,
          hall_nf, hcanMap_old_f, hall_rw, hall_anon]
      dsimp only [sOut, oldAligned, newAligned]
      simp [hnew_lim, hold_le_max, hold_lim, hsan, hphys_ok]
    refine Or.inl ⟨newBase, hmin, hpg_new, hlim_new, hcanMap_u, ?_⟩
    change evalSvc Syscall.standard s = sOut
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a hfr; rw [hstd]; exact remapRw_preserves_frozen s.mem rb.x0 oldAligned newBase newAligned a hfr
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  · let sOut := ((s.nextOracle).writeReg64 Reg.x0 (-ENOMEM)).advancePC
    have hm_enomem : (some MremapRefusal.enomem == some MremapRefusal.enomem) = true := rfl
    have hstd : Syscall.standard s = sOut := by
      rw [hhd]; unfold execMremap
      rw [readReg64_x0 hrb, readReg64_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, hunt, hflags, hmref]
      dsimp only
      rw [hfl_ok, hpg_ok, hnew_beq, hold_beq, hm_enomem]
      dsimp only [sOut]
      simp [hnew_lim, hold_le_max]
    refine Or.inr ⟨-ENOMEM, Or.inl rfl, ?_⟩
    change evalSvc Syscall.standard s = sOut
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a _; rw [hstd]; rfl
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  · let sOut := ((s.nextOracle).writeReg64 Reg.x0 EFAULT_RET).advancePC
    have hm_enomem : (some MremapRefusal.efault == some MremapRefusal.enomem) = false := rfl
    have hm_efault : (some MremapRefusal.efault == some MremapRefusal.efault) = true := rfl
    have hstd : Syscall.standard s = sOut := by
      rw [hhd]; unfold execMremap
      rw [readReg64_x0 hrb, readReg64_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, hunt, hflags, hmref]
      dsimp only
      dsimp only [oldAligned] at hall_nf hcanMap_old_f hall_rw hall_anon
      rw [hfl_ok, hpg_ok, hnew_beq, hold_beq, hm_enomem, hall_nf, hcanMap_old_f, hall_rw, hall_anon, hm_efault]
      dsimp only [sOut]
      simp [hnew_lim, hold_le_max, hold_lim]
    refine Or.inr ⟨EFAULT_RET, Or.inr rfl, ?_⟩
    change evalSvc Syscall.standard s = sOut
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a _; rw [hstd]; rfl
    · rw [hstd]; rfl
    · rw [hstd]; rfl

/-- `vmaToken`-accounting `SYS_mremap` (`216`, `MREMAP_MAYMOVE`) shrink rule
    (`newAligned ≤ oldAligned`, `bs.length ≤ oldAligned`): moves `fragVmaTokenAt g rb.x0 oldAligned`
    onto `fragVmaTokenAt g newBase newAligned`, truncates `bs` to `bs.take newAligned`, refunds
    `fragPhysMem (oldAligned - newAligned)`, and returns `fragVaSlotsAt g 2` on success while
    preserving all input resources (including full `bs`) on refusal. -/
theorem step_sys_mremap_maymove_shrink_vma_raw_at (g : VaGranularity) {pc : BitVec 64}
    {rb : MachineRegs} {bs : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MREMAP)
    (hflags : rb.x3 = MREMAP_MAYMOVE)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hold_pos : 0 < rb.x1.toNat)
    (hnew_pos : 0 < rb.x2.toNat)
    (hshrink : pageAlignUp rb.x2.toNat ≤ pageAlignUp rb.x1.toNat)
    (hnew : pageAlignUp rb.x2.toNat ≤ g.maxVmaBytes)
    (hold_lim : rb.x0.toNat + pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hbs_le : bs.length ≤ pageAlignUp rb.x1.toNat) :
    let oldAligned := pageAlignUp rb.x1.toNat
    let newAligned := pageAlignUp rb.x2.toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗
            ownFrag (fragPtsTo rb.x0 (.own 1) bs) ∗
            ownFrag (fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length)) ∗
            ownFrag (fragAnonRange rb.x0 oldAligned) ∗
            ownFrag (fragVmaTokenAt g rb.x0 oldAligned) ∗
            ownFrag (fragVaSlotsAt g 2))
      iprop((∃ newBase : BitVec 64,
              ⌜MMAP_MIN_ADDR ≤ newBase.toNat ∧ newBase.toNat % PAGE_SIZE = 0 ∧
               newBase.toNat + newAligned ≤ USER_VA_LIMIT⌝ ∗
              ownFrag (fragRegs { rb with x0 := newBase }) ∗
              ownFrag (fragPtsTo newBase (.own 1) (bs.take newAligned)) ∗
              ownFrag (fragPtsToUninit (newBase + BitVec.ofNat 64 (bs.take newAligned).length)
                (newAligned - (bs.take newAligned).length)) ∗
              ownFrag (fragAnonRange newBase newAligned) ∗
              ownFrag (fragVmaTokenAt g newBase newAligned) ∗
              ownFrag (fragPhysMem (oldAligned - newAligned)) ∗
              ownFrag (fragVaSlotsAt g 2)) ∨
            (∃ errRet : BitVec 64,
              ⌜errRet = -ENOMEM ∨ errRet = EFAULT_RET⌝ ∗
              ownFrag (fragRegs { rb with x0 := errRet }) ∗
              ownFrag (fragPtsTo rb.x0 (.own 1) bs) ∗
              ownFrag (fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length)) ∗
              ownFrag (fragAnonRange rb.x0 oldAligned) ∗
              ownFrag (fragVmaTokenAt g rb.x0 oldAligned) ∗
              ownFrag (fragVaSlotsAt g 2))) := by
  intro oldAligned newAligned
  let bIn := fragRegs rb ⊙ fragPtsTo rb.x0 (.own 1) bs ⊙
    fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
    fragAnonRange rb.x0 oldAligned ⊙ fragVmaTokenAt g rb.x0 oldAligned ⊙ fragVaSlotsAt g 2
  refine rawStepAt4_of_frag (b := bIn)
    halign decode_svc0Word (by dsimp only [bIn]; simp only [ownFrag_op]; exact .rfl)
    fun s hrun hpc hrel_b => ?_
  have hrel_b' : MachineRelProp s
      ((fragRegs rb ⊙ fragPtsTo rb.x0 (.own 1) bs ⊙
        fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
        fragAnonRange rb.x0 oldAligned ⊙ fragVaSlotsAt g 2) ⊙
        fragVmaTokenAt g rb.x0 oldAligned) :=
    rel_perm (by dsimp only [bIn]; ac_rfl) hrel_b
  have hrel_no_vma := machineRelProp_mono hrel_b' ⟨fragVmaTokenAt g rb.x0 oldAligned, rfl⟩
  obtain ⟨hrb, hcells_bs, hall_anon_pt, hev⟩ := execMremap_maymove_shrink_pre_at
    hnr hflags hpg hold_pos hnew_pos hshrink hnew hold_lim hbs_le hrel_no_vma
  have hold_pos_al : 0 < oldAligned := pageAlignUp_pos hold_pos
  have hnew_pos_al : 0 < newAligned := pageAlignUp_pos hnew_pos
  have hlim_val : USER_VA_LIMIT = 2 ^ 48 := rfl
  have hsb_le : g.maxVmaBytes ≤ 2 ^ 36 := g.maxVmaBytes_le_2_36
  have hold64 : oldAligned ≤ 2 ^ 64 := by dsimp only [oldAligned] at *; omega
  have hbs_old : bs.length ≤ oldAligned := hbs_le
  have hbs64 : bs.length ≤ 2 ^ 64 := by omega
  have hcomb_eq :
      fragPtsToUninit rb.x0 bs.length ⊙
        fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) =
      fragPtsToUninit rb.x0 oldAligned := by
    have h1 := fragPtsToUninit_add (addr := rb.x0) (m := bs.length) (n := oldAligned - bs.length)
      (by omega)
    rw [show bs.length + (oldAligned - bs.length) = oldAligned by omega] at h1
    exact h1.symm
  rcases hev with ⟨newBase, hmin, hpg_new, hlim_new, hcanMap_u, heval⟩ | ⟨errRet, herr, heval⟩
  · have hnew_nowrap : newBase.toNat + newAligned ≤ 2 ^ 64 := by dsimp only [newAligned] at *; omega
    let bs' := bs.take newAligned
    have hbs'_old : bs'.length ≤ oldAligned := by dsimp only [bs']; simp only [List.length_take]; omega
    have hbs'_new : bs'.length ≤ newAligned := by dsimp only [bs']; simp only [List.length_take]; omega
    have hcells_bs' : ∀ (k : Nat) (hk : k < bs'.length),
        s.mem.perm (rb.x0 + BitVec.ofNat 64 k) = some Perm.rw ∧
        s.mem.isLazyFree (rb.x0 + BitVec.ofNat 64 k) = false ∧
        s.mem.read8 (rb.x0 + BitVec.ofNat 64 k) = bs'[k]'hk := by
      intro k hk
      have hk_bs : k < bs.length := by dsimp only [bs'] at hk; simp only [List.length_take] at hk; omega
      obtain ⟨hp, hlf, hr8⟩ := hcells_bs k hk_bs
      exact ⟨hp, hlf, by dsimp only [bs']; simpa only [List.getElem_take] using hr8⟩
    let mem' := s.mem.remapRw rb.x0 oldAligned newBase newAligned
    rw [heval]
    refine ⟨hrun, by simp [CpuState.setMem, CpuState.setPhysMemAvail, CpuState.nextOracle, CpuState.advancePC, CpuState.writeReg64, hpc],
      fragRegs { rb with x0 := newBase } ⊙ fragPtsTo newBase (.own 1) bs' ⊙
        fragPtsToUninit (newBase + BitVec.ofNat 64 bs'.length) (newAligned - bs'.length) ⊙
        fragAnonRange newBase newAligned ⊙ fragVmaTokenAt g newBase newAligned ⊙
        fragPhysMem (oldAligned - newAligned) ⊙ fragVaSlotsAt g 2,
      fun bf hrel => ?_,
      by
        simp only [ownFrag_op]
        refine (Iris.BI.exists_intro_trans newBase ?_).trans Iris.BI.or_intro_l
        exact pure_sep_intro_l ⟨hmin, hpg_new, hlim_new⟩ .rfl⟩
    obtain ⟨_, _, hrel_u0_bf⟩ := ptsTo_full_cells_of_rel (s := s) (addr := rb.x0) (bs := bs)
      (bf := fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
        fragRegs rb ⊙ fragAnonRange rb.x0 oldAligned ⊙ fragVmaTokenAt g rb.x0 oldAligned ⊙
        fragVaSlotsAt g 2 ⊙ bf)
      hbs64 (rel_perm (by dsimp only [bIn]; ac_rfl) hrel)
    have hrel_u_bf : MachineRelProp s
        (fragPtsToUninit rb.x0 oldAligned ⊙ fragAnonRange rb.x0 oldAligned ⊙
          fragVmaTokenAt g rb.x0 oldAligned ⊙ fragVaSlotsAt g 2 ⊙ (fragRegs rb ⊙ bf)) := by
      refine rel_perm ?_ hrel_u0_bf; rw [← hcomb_eq]; ac_rfl
    have hr1 := machineRelProp_setMem_remapRw_vma_gen_at hold_pos_al hnew_pos_al hnew hold64
      hnew_nowrap hbs'_old hbs'_new hcells_bs' hall_anon_pt hcanMap_u hrel_u_bf
    have hr2 := machineRelProp_add_phys (s := s.setMem mem') (n := oldAligned - newAligned) hr1
    have hr3 := machineRelProp_nextOracle (rel_perm (by ac_rfl) hr2 :
      MachineRelProp ((s.setMem mem').setPhysMemAvail (s.physMemAvail + (oldAligned - newAligned)))
        (fragRegs rb ⊙ fragPtsTo newBase (.own 1) bs' ⊙
          fragPtsToUninit (newBase + BitVec.ofNat 64 bs'.length) (newAligned - bs'.length) ⊙
          fragAnonRange newBase newAligned ⊙ fragVmaTokenAt g newBase newAligned ⊙
          fragPhysMem (oldAligned - newAligned) ⊙ fragVaSlotsAt g 2 ⊙ bf))
    have hphys_eq : s.physMemAvail + oldAligned - newAligned =
        s.physMemAvail + (oldAligned - newAligned) := by dsimp only [oldAligned, newAligned] at *; omega
    have hs_eq : ((s.setMem mem').setPhysMemAvail (s.physMemAvail + oldAligned - newAligned)).nextOracle =
        ((s.setMem mem').setPhysMemAvail (s.physMemAvail + (oldAligned - newAligned))).nextOracle := by
      rw [hphys_eq]
    rw [show (fragRegs { rb with x0 := newBase } ⊙ fragPtsTo newBase (.own 1) bs' ⊙
          fragPtsToUninit (newBase + BitVec.ofNat 64 bs'.length) (newAligned - bs'.length) ⊙
          fragAnonRange newBase newAligned ⊙ fragVmaTokenAt g newBase newAligned ⊙
          fragPhysMem (oldAligned - newAligned) ⊙ fragVaSlotsAt g 2) ⊙ bf =
        fragRegs { rb with x0 := newBase } ⊙ fragPtsTo newBase (.own 1) bs' ⊙
          fragPtsToUninit (newBase + BitVec.ofNat 64 bs'.length) (newAligned - bs'.length) ⊙
          fragAnonRange newBase newAligned ⊙ fragVmaTokenAt g newBase newAligned ⊙
          fragPhysMem (oldAligned - newAligned) ⊙ fragVaSlotsAt g 2 ⊙ bf by ac_rfl]
    refine upd_regs
      (s := ((s.setMem mem').setPhysMemAvail (s.physMemAvail + (oldAligned - newAligned))).nextOracle)
      hr3 ?_
      (by dsimp only [mem', oldAligned, newAligned] at hs_eq; rw [hs_eq]; rfl)
      rfl ⟨rfl, rfl⟩
      (by dsimp only [mem', oldAligned, newAligned] at hs_eq; rw [hs_eq]; rfl)
      rfl rfl rfl rfl rfl
    dsimp only [mem', oldAligned, newAligned] at hs_eq
    rw [hs_eq, MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
    change { MachineRegs.ofState s with x0 := newBase } = _; rw [hrb]
  · rw [heval]
    refine ⟨hrun, by simp [CpuState.nextOracle, CpuState.advancePC, CpuState.writeReg64, hpc],
      fragRegs { rb with x0 := errRet } ⊙ fragPtsTo rb.x0 (.own 1) bs ⊙
        fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
        fragAnonRange rb.x0 oldAligned ⊙ fragVmaTokenAt g rb.x0 oldAligned ⊙ fragVaSlotsAt g 2,
      fun bf hrel => ?_,
      by
        simp only [ownFrag_op]
        refine (Iris.BI.exists_intro_trans errRet ?_).trans Iris.BI.or_intro_r
        exact pure_sep_intro_l herr .rfl⟩
    have hr1 : MachineRelProp s.nextOracle
        (fragRegs rb ⊙ fragPtsTo rb.x0 (.own 1) bs ⊙
          fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
          fragAnonRange rb.x0 oldAligned ⊙ fragVmaTokenAt g rb.x0 oldAligned ⊙
          fragVaSlotsAt g 2 ⊙ bf) :=
      machineRelProp_nextOracle (rel_perm (by dsimp only [bIn]; ac_rfl) hrel)
    rw [show (fragRegs { rb with x0 := errRet } ⊙ fragPtsTo rb.x0 (.own 1) bs ⊙
          fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
          fragAnonRange rb.x0 oldAligned ⊙ fragVmaTokenAt g rb.x0 oldAligned ⊙
          fragVaSlotsAt g 2) ⊙ bf =
        fragRegs { rb with x0 := errRet } ⊙ fragPtsTo rb.x0 (.own 1) bs ⊙
          fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
          fragAnonRange rb.x0 oldAligned ⊙ fragVmaTokenAt g rb.x0 oldAligned ⊙
          fragVaSlotsAt g 2 ⊙ bf by ac_rfl]
    refine upd_regs (s := s.nextOracle) hr1 ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
    rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
    change { MachineRegs.ofState s with x0 := errRet } = _; rw [hrb]

theorem step_sys_mremap_maymove_shrink_vma_raw {pc : BitVec 64} {rb : MachineRegs}
    {bs : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MREMAP)
    (hflags : rb.x3 = MREMAP_MAYMOVE)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hold_pos : 0 < rb.x1.toNat)
    (hnew_pos : 0 < rb.x2.toNat)
    (hshrink : pageAlignUp rb.x2.toNat ≤ pageAlignUp rb.x1.toNat)
    (hnew36 : pageAlignUp rb.x2.toNat ≤ 2 ^ 36)
    (hold_lim : rb.x0.toNat + pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hbs_le : bs.length ≤ pageAlignUp rb.x1.toNat) :
    let oldAligned := pageAlignUp rb.x1.toNat
    let newAligned := pageAlignUp rb.x2.toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗
            ownFrag (fragPtsTo rb.x0 (.own 1) bs) ∗
            ownFrag (fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length)) ∗
            ownFrag (fragAnonRange rb.x0 oldAligned) ∗
            ownFrag (fragVmaToken rb.x0 oldAligned) ∗
            ownFrag (fragVaSlots 2))
      iprop((∃ newBase : BitVec 64,
              ⌜MMAP_MIN_ADDR ≤ newBase.toNat ∧ newBase.toNat % PAGE_SIZE = 0 ∧
               newBase.toNat + newAligned ≤ USER_VA_LIMIT⌝ ∗
              ownFrag (fragRegs { rb with x0 := newBase }) ∗
              ownFrag (fragPtsTo newBase (.own 1) (bs.take newAligned)) ∗
              ownFrag (fragPtsToUninit (newBase + BitVec.ofNat 64 (bs.take newAligned).length)
                (newAligned - (bs.take newAligned).length)) ∗
              ownFrag (fragAnonRange newBase newAligned) ∗
              ownFrag (fragVmaToken newBase newAligned) ∗
              ownFrag (fragPhysMem (oldAligned - newAligned)) ∗
              ownFrag (fragVaSlots 2)) ∨
            (∃ errRet : BitVec 64,
              ⌜errRet = -ENOMEM ∨ errRet = EFAULT_RET⌝ ∗
              ownFrag (fragRegs { rb with x0 := errRet }) ∗
              ownFrag (fragPtsTo rb.x0 (.own 1) bs) ∗
              ownFrag (fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length)) ∗
              ownFrag (fragAnonRange rb.x0 oldAligned) ∗
              ownFrag (fragVmaToken rb.x0 oldAligned) ∗
              ownFrag (fragVaSlots 2))) :=
  step_sys_mremap_maymove_shrink_vma_raw_at .gib64 halign hnr hflags hpg hold_pos hnew_pos hshrink
    hnew36 hold_lim hbs_le

/-- `SYS_mremap` (`216`, `flags = 0`) shrinking `[rb.x0, rb.x0 + oldAligned)` in-place
    (`newAligned ≤ oldAligned`, `bs.length ≤ oldAligned`): truncates `bs` to `bs.take newAligned`
    at `rb.x0` and refunds `fragPhysMem (oldAligned - newAligned)` with `0` `fragVaSlots` /
    `fragVmaToken` needed on success, or returns `-ENOMEM` / `EFAULT_RET` leaving all input
    resources intact. -/
theorem step_sys_mremap_shrink_zero_raw {pc : BitVec 64} {rb : MachineRegs}
    {bs : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MREMAP)
    (hflags : rb.x3 = 0#64)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hold_pos : 0 < rb.x1.toNat)
    (hnew_pos : 0 < rb.x2.toNat)
    (hshrink : pageAlignUp rb.x2.toNat ≤ pageAlignUp rb.x1.toNat)
    (hold_lim : rb.x0.toNat + pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hbs_le : bs.length ≤ pageAlignUp rb.x1.toNat) :
    let oldAligned := pageAlignUp rb.x1.toNat
    let newAligned := pageAlignUp rb.x2.toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗
            ownFrag (fragPtsTo rb.x0 (.own 1) bs) ∗
            ownFrag (fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length)) ∗
            ownFrag (fragAnonRange rb.x0 oldAligned))
      iprop((ownFrag (fragRegs { rb with x0 := rb.x0 }) ∗
             ownFrag (fragPtsTo rb.x0 (.own 1) (bs.take newAligned)) ∗
             ownFrag (fragPtsToUninit (rb.x0 + BitVec.ofNat 64 (bs.take newAligned).length)
               (newAligned - (bs.take newAligned).length)) ∗
             ownFrag (fragAnonRange rb.x0 newAligned) ∗
             ownFrag (fragPhysMem (oldAligned - newAligned))) ∨
            (∃ errRet : BitVec 64,
              ⌜errRet = -ENOMEM ∨ errRet = EFAULT_RET⌝ ∗
              ownFrag (fragRegs { rb with x0 := errRet }) ∗
              ownFrag (fragPtsTo rb.x0 (.own 1) bs) ∗
              ownFrag (fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length)) ∗
              ownFrag (fragAnonRange rb.x0 oldAligned))) := by
  intro oldAligned newAligned
  let bIn := fragRegs rb ⊙ fragPtsTo rb.x0 (.own 1) bs ⊙
    fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
    fragAnonRange rb.x0 oldAligned
  refine rawStepAt4_of_frag (b := bIn)
    halign decode_svc0Word (by dsimp only [bIn]; simp only [ownFrag_op]; exact .rfl)
    fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs
    (bf := fragPtsTo rb.x0 (.own 1) bs ⊙
      fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
      fragAnonRange rb.x0 oldAligned)
    hrel_b
  have hlim_val : USER_VA_LIMIT = 2 ^ 48 := rfl
  have hpg_val : PAGE_SIZE = 4096 := rfl
  have hold_pos_al : 0 < oldAligned := pageAlignUp_pos hold_pos
  have hold64 : oldAligned ≤ 2 ^ 64 := by dsimp only [oldAligned] at *; omega
  have hbs64 : bs.length ≤ 2 ^ 64 := by omega
  have hx0_lim : rb.x0.toNat ≤ USER_VA_LIMIT := by omega
  have hunt : untaggedAddr rb.x0 = rb.x0 := untaggedAddr_of_le_userVaLimit hx0_lim
  have hnew_lim : rb.x2.toNat ≤ USER_VA_LIMIT := by
    have := le_pageAlignUp rb.x2.toNat
    dsimp only [oldAligned, newAligned] at *; omega
  have hold_le_max : rb.x1.toNat ≤ 2 ^ 64 - PAGE_SIZE := by
    have := le_pageAlignUp rb.x1.toNat
    dsimp only [oldAligned] at *; omega
  obtain ⟨hcells_bs, _, hrel_u0⟩ := ptsTo_full_cells_of_rel (s := s) (addr := rb.x0) (bs := bs)
    (bf := fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
      fragRegs rb ⊙ fragAnonRange rb.x0 oldAligned)
    hbs64 (rel_perm (by dsimp only [bIn]; ac_rfl) hrel_b)
  have hcomb_eq :
      fragPtsToUninit rb.x0 bs.length ⊙
        fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) =
      fragPtsToUninit rb.x0 oldAligned := by
    have h1 := fragPtsToUninit_add (addr := rb.x0) (m := bs.length) (n := oldAligned - bs.length)
      (by omega)
    rw [show bs.length + (oldAligned - bs.length) = oldAligned by omega] at h1
    exact h1.symm
  have hrel_u : MachineRelProp s
      (fragPtsToUninit rb.x0 oldAligned ⊙ (fragRegs rb ⊙ fragAnonRange rb.x0 oldAligned)) := by
    refine rel_perm ?_ hrel_u0; rw [← hcomb_eq]; ac_rfl
  obtain ⟨hall_nf, _, _, _⟩ :=
    machineRelProp_setMem_setPerm (s := s) (inTag := false) (outTag := false)
      (addr := rb.x0) (size := oldAligned) (bf := fragRegs rb ⊙ fragAnonRange rb.x0 oldAligned)
      hold64 hrel_u
  have hpoint_rw : ∀ i, i < oldAligned → s.mem.perm (rb.x0 + BitVec.ofNat 64 i) = some Perm.rw := by
    have hro : MachineRelProp s (fragPtsToUninit rb.x0 oldAligned) :=
      machineRelProp_mono hrel_u ⟨_, rfl⟩
    intro i hi
    let a := rb.x0 + BitVec.ofNat 64 i
    have hsub : (a - rb.x0).toNat = i := by
      have hd : a - rb.x0 = BitVec.ofNat 64 i := by
        dsimp only [a]; rw [BitVec.add_comm rb.x0, BitVec.add_sub_cancel]
      rw [hd, BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega)]
    have hlt : (a - rb.x0).toNat < oldAligned := by omega
    have hda : (fragPtsToUninit rb.x0 oldAligned).dataMem a = some (.inl (.excl ⟨.uninit⟩)) := by
      simp only [fragPtsToUninit, hold64, hlt, ↓reduceIte]
    exact (hro.2.2.1 a _ hda).1
  have hall_rw : s.mem.allPerm (· == some Perm.rw) rb.x0 oldAligned = true := by
    apply allPerm_of_pointwise; intro i hi; simp [hpoint_rw i hi]
  have hcanMap_old_f : s.mem.canMap rb.x0 oldAligned = false := by
    obtain ⟨k, hk⟩ := Nat.exists_eq_succ_of_ne_zero (Nat.ne_of_gt hold_pos_al)
    have hp0 : s.mem.perm rb.x0 = some Perm.rw := by simpa using hpoint_rw 0 hold_pos_al
    change s.mem.allPerm (fun p => !p.mapped) rb.x0 oldAligned = false
    rw [hk, Mem.allPerm, hp0]; rfl
  have hall_anon_pt : ∀ i, i < oldAligned → s.mem.isAnon (rb.x0 + BitVec.ofNat 64 i) = true := by
    have hran : MachineRelProp s (fragAnonRange rb.x0 oldAligned) :=
      machineRelProp_mono hrel_u ⟨fragPtsToUninit rb.x0 oldAligned ⊙ fragRegs rb, by ac_rfl⟩
    intro i hi
    let a := rb.x0 + BitVec.ofNat 64 i
    have hsub : (a - rb.x0).toNat = i := by
      have hd : a - rb.x0 = BitVec.ofNat 64 i := by
        dsimp only [a]; rw [BitVec.add_comm rb.x0, BitVec.add_sub_cancel]
      rw [hd, BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega)]
    have hlt : (a - rb.x0).toNat < oldAligned := by omega
    have han : (fragAnonRange rb.x0 oldAligned).anonMem a = some (Iris.toAgree (DiscreteVal.mk true)) := by
      simp only [MachineFragFor.anonMem, fragAnonRange, hold64, hlt, ↓reduceIte]
    exact (hran.2.2.2.2.1 a _ han).2 (by dsimp only [a]; rw [hpoint_rw i hi]; rfl)
  have hall_anon : s.mem.allAnon rb.x0 oldAligned = true := allAnon_of_pointwise hall_anon_pt
  have hhd : Syscall.standard s = execMremap s := by
    change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
      | some (_, h) => h s
      | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execMremap s
    rw [readReg64_x8 hrb, hnr]; rfl
  have hfl_ok : (0#64 != 0#64) = false := rfl
  have hfl_zero : (0#64 == 0#64) = true := rfl
  have hpg_ok : (rb.x0.toNat % PAGE_SIZE != 0) = false := by simp [hpg]
  have hnew_beq : (rb.x2.toNat == 0) = false := Bool.eq_false_iff.mpr fun h => by
    have := eq_of_beq h; omega
  have hold_beq : (rb.x1.toNat == 0) = false := Bool.eq_false_iff.mpr fun h => by
    have := eq_of_beq h; omega
  rcases hmref : s.oracle.mremapRefusal s.oracleIdx with _ | (_ | _)
  · let mem' := s.mem.remapRw rb.x0 oldAligned rb.x0 newAligned
    let sOut := ((((s.setMem mem').setPhysMemAvail
      (s.physMemAvail + oldAligned - newAligned)).nextOracle).writeReg64 Reg.x0 rb.x0).advancePC
    have hm_enomem : (none == some MremapRefusal.enomem) = false := rfl
    have hm_efault : (none == some MremapRefusal.efault) = false := rfl
    have hstd : Syscall.standard s = sOut := by
      rw [hhd]; unfold execMremap
      rw [readReg64_x0 hrb, readReg64_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, hunt, hflags, hmref]
      dsimp only []
      dsimp only [oldAligned] at hall_nf hcanMap_old_f hall_rw hall_anon
      rw [hfl_ok, hfl_zero, hpg_ok, hnew_beq, hold_beq, hm_enomem, hm_efault,
          hall_nf, hcanMap_old_f, hall_rw, hall_anon]
      dsimp only [sOut, mem', oldAligned, newAligned]
      simp [hnew_lim, hold_le_max, hold_lim, hshrink]
    have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
      change evalSvc Syscall.standard s = sOut
      rw [evalSvc_eq_of_preserves_frozen]
      · exact hstd
      · intro a hfr; rw [hstd]; exact remapRw_preserves_frozen s.mem rb.x0 oldAligned rb.x0 newAligned a hfr
      · rw [hstd]; rfl
      · rw [hstd]; rfl
    let bs' := bs.take newAligned
    have hbs'_new : bs'.length ≤ newAligned := by dsimp only [bs']; simp only [List.length_take]; omega
    have hcells_bs' : ∀ (k : Nat) (hk : k < bs'.length),
        s.mem.perm (rb.x0 + BitVec.ofNat 64 k) = some Perm.rw ∧
        s.mem.isLazyFree (rb.x0 + BitVec.ofNat 64 k) = false ∧
        s.mem.read8 (rb.x0 + BitVec.ofNat 64 k) = bs'[k]'hk := by
      intro k hk
      have hk_bs : k < bs.length := by dsimp only [bs'] at hk; simp only [List.length_take] at hk; omega
      obtain ⟨hp, hlf, hr8⟩ := hcells_bs k hk_bs
      exact ⟨hp, hlf, by dsimp only [bs']; simpa only [List.getElem_take] using hr8⟩
    rw [heval]
    refine ⟨hrun, by simp [sOut, CpuState.setMem, CpuState.setPhysMemAvail, CpuState.nextOracle, CpuState.advancePC, CpuState.writeReg64, hpc],
      fragRegs { rb with x0 := rb.x0 } ⊙ fragPtsTo rb.x0 (.own 1) bs' ⊙
        fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs'.length) (newAligned - bs'.length) ⊙
        fragAnonRange rb.x0 newAligned ⊙ fragPhysMem (oldAligned - newAligned),
      fun bf hrel => ?_,
      by simp only [ownFrag_op]; exact Iris.BI.or_intro_l⟩
    obtain ⟨_, _, hrel_u0_bf⟩ := ptsTo_full_cells_of_rel (s := s) (addr := rb.x0) (bs := bs)
      (bf := fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
        fragRegs rb ⊙ fragAnonRange rb.x0 oldAligned ⊙ bf)
      hbs64 (rel_perm (by dsimp only [bIn]; ac_rfl) hrel)
    have hrel_u_bf : MachineRelProp s
        (fragPtsToUninit rb.x0 oldAligned ⊙ fragAnonRange rb.x0 oldAligned ⊙ (fragRegs rb ⊙ bf)) := by
      refine rel_perm ?_ hrel_u0_bf; rw [← hcomb_eq]; ac_rfl
    have hr1 := machineRelProp_setMem_remapRw_inplace_shrink hshrink hold64 hbs'_new
      hcells_bs' hall_anon_pt hrel_u_bf
    have hr2 := machineRelProp_add_phys (s := s.setMem mem') (n := oldAligned - newAligned) hr1
    have hr3 := machineRelProp_nextOracle (rel_perm (by ac_rfl) hr2 :
      MachineRelProp ((s.setMem mem').setPhysMemAvail (s.physMemAvail + (oldAligned - newAligned)))
        (fragRegs rb ⊙ fragPtsTo rb.x0 (.own 1) bs' ⊙
          fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs'.length) (newAligned - bs'.length) ⊙
          fragAnonRange rb.x0 newAligned ⊙ fragPhysMem (oldAligned - newAligned) ⊙ bf))
    have hphys_eq : s.physMemAvail + oldAligned - newAligned =
        s.physMemAvail + (oldAligned - newAligned) := by dsimp only [oldAligned, newAligned] at *; omega
    have hs_eq : ((s.setMem mem').setPhysMemAvail (s.physMemAvail + oldAligned - newAligned)).nextOracle =
        ((s.setMem mem').setPhysMemAvail (s.physMemAvail + (oldAligned - newAligned))).nextOracle := by
      rw [hphys_eq]
    rw [show (fragRegs { rb with x0 := rb.x0 } ⊙ fragPtsTo rb.x0 (.own 1) bs' ⊙
          fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs'.length) (newAligned - bs'.length) ⊙
          fragAnonRange rb.x0 newAligned ⊙ fragPhysMem (oldAligned - newAligned)) ⊙ bf =
        fragRegs { rb with x0 := rb.x0 } ⊙ fragPtsTo rb.x0 (.own 1) bs' ⊙
          fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs'.length) (newAligned - bs'.length) ⊙
          fragAnonRange rb.x0 newAligned ⊙ fragPhysMem (oldAligned - newAligned) ⊙ bf by ac_rfl]
    refine upd_regs
      (s := ((s.setMem mem').setPhysMemAvail (s.physMemAvail + (oldAligned - newAligned))).nextOracle)
      hr3 ?_
      (by dsimp only [sOut, mem', oldAligned, newAligned] at hs_eq ⊢; rw [hs_eq]; rfl)
      rfl ⟨rfl, rfl⟩
      (by dsimp only [sOut, mem', oldAligned, newAligned] at hs_eq ⊢; rw [hs_eq]; rfl)
      rfl rfl rfl rfl rfl
    dsimp only [sOut, mem', oldAligned, newAligned] at hs_eq ⊢
    rw [hs_eq, MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
    change { MachineRegs.ofState s with x0 := rb.x0 } = _; rw [hrb]
  · let sOut := ((s.nextOracle).writeReg64 Reg.x0 (-ENOMEM)).advancePC
    have hm_enomem : (some MremapRefusal.enomem == some MremapRefusal.enomem) = true := rfl
    have hstd : Syscall.standard s = sOut := by
      rw [hhd]; unfold execMremap
      rw [readReg64_x0 hrb, readReg64_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, hunt, hflags, hmref]
      dsimp only []
      rw [hfl_ok, hpg_ok, hnew_beq, hold_beq, hm_enomem]
      dsimp only [sOut]; simp [hnew_lim, hold_le_max]
    have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
      change evalSvc Syscall.standard s = sOut
      rw [evalSvc_eq_of_preserves_frozen]
      · exact hstd
      · intro a _; rw [hstd]; rfl
      · rw [hstd]; rfl
      · rw [hstd]; rfl
    rw [heval]
    refine ⟨hrun, by simp [sOut, CpuState.nextOracle, CpuState.advancePC, CpuState.writeReg64, hpc],
      fragRegs { rb with x0 := -ENOMEM } ⊙ fragPtsTo rb.x0 (.own 1) bs ⊙
        fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
        fragAnonRange rb.x0 oldAligned,
      fun bf hrel => ?_,
      by
        simp only [ownFrag_op]
        refine (Iris.BI.exists_intro_trans (-ENOMEM) ?_).trans Iris.BI.or_intro_r
        exact pure_sep_intro_l (Or.inl rfl) .rfl⟩
    have hr1 : MachineRelProp s.nextOracle
        (fragRegs rb ⊙ fragPtsTo rb.x0 (.own 1) bs ⊙
          fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
          fragAnonRange rb.x0 oldAligned ⊙ bf) :=
      machineRelProp_nextOracle (rel_perm (by dsimp only [bIn]; ac_rfl) hrel)
    rw [show (fragRegs { rb with x0 := -ENOMEM } ⊙ fragPtsTo rb.x0 (.own 1) bs ⊙
          fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
          fragAnonRange rb.x0 oldAligned) ⊙ bf =
        fragRegs { rb with x0 := -ENOMEM } ⊙ fragPtsTo rb.x0 (.own 1) bs ⊙
          fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
          fragAnonRange rb.x0 oldAligned ⊙ bf by ac_rfl]
    refine upd_regs (s := s.nextOracle) hr1 ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
    dsimp only [sOut]; rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
    change { MachineRegs.ofState s with x0 := -ENOMEM } = _; rw [hrb]
  · let sOut := ((s.nextOracle).writeReg64 Reg.x0 EFAULT_RET).advancePC
    have hm_enomem : (some MremapRefusal.efault == some MremapRefusal.enomem) = false := rfl
    have hm_efault : (some MremapRefusal.efault == some MremapRefusal.efault) = true := rfl
    have hstd : Syscall.standard s = sOut := by
      rw [hhd]; unfold execMremap
      rw [readReg64_x0 hrb, readReg64_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, hunt, hflags, hmref]
      dsimp only []
      dsimp only [oldAligned] at hall_nf hcanMap_old_f hall_rw hall_anon
      rw [hfl_ok, hpg_ok, hnew_beq, hold_beq, hm_enomem, hall_nf, hcanMap_old_f, hall_rw, hall_anon, hm_efault]
      dsimp only [sOut]; simp [hnew_lim, hold_le_max, hold_lim]
    have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
      change evalSvc Syscall.standard s = sOut
      rw [evalSvc_eq_of_preserves_frozen]
      · exact hstd
      · intro a _; rw [hstd]; rfl
      · rw [hstd]; rfl
      · rw [hstd]; rfl
    rw [heval]
    refine ⟨hrun, by simp [sOut, CpuState.nextOracle, CpuState.advancePC, CpuState.writeReg64, hpc],
      fragRegs { rb with x0 := EFAULT_RET } ⊙ fragPtsTo rb.x0 (.own 1) bs ⊙
        fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
        fragAnonRange rb.x0 oldAligned,
      fun bf hrel => ?_,
      by
        simp only [ownFrag_op]
        refine (Iris.BI.exists_intro_trans EFAULT_RET ?_).trans Iris.BI.or_intro_r
        exact pure_sep_intro_l (Or.inr rfl) .rfl⟩
    have hr1 : MachineRelProp s.nextOracle
        (fragRegs rb ⊙ fragPtsTo rb.x0 (.own 1) bs ⊙
          fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
          fragAnonRange rb.x0 oldAligned ⊙ bf) :=
      machineRelProp_nextOracle (rel_perm (by dsimp only [bIn]; ac_rfl) hrel)
    rw [show (fragRegs { rb with x0 := EFAULT_RET } ⊙ fragPtsTo rb.x0 (.own 1) bs ⊙
          fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
          fragAnonRange rb.x0 oldAligned) ⊙ bf =
        fragRegs { rb with x0 := EFAULT_RET } ⊙ fragPtsTo rb.x0 (.own 1) bs ⊙
          fragPtsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ⊙
          fragAnonRange rb.x0 oldAligned ⊙ bf by ac_rfl]
    refine upd_regs (s := s.nextOracle) hr1 ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
    dsimp only [sOut]; rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
    change { MachineRegs.ofState s with x0 := EFAULT_RET } = _; rw [hrb]

end Carbon
