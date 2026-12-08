/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Core.ModelVmRemap
import ProofLib.Core.Model

/-!
# Raw Virtual-Memory Syscall Soundness: Exclusive `brk`, Zero-Filled `MAP_FIXED` `mmap`, & `madvise` (`ProofLib.Core.ModelVmBrkMadvise`)

- **Layer / Role**: Internal engine VM syscall model (`ProofLib:Proof`, imported **privately** by
  `ProofLib.Logic.Core`).
- **Purpose**:
  1. Exclusive deterministic `SYS_brk` (`214`) rules (`step_sys_brk_same_det_raw`,
     `step_sys_brk_grow_zero_det_raw`) and `fullStateFragBrk` process adequacy (`elf_loadState_adequacy_raw_brk`).
  2. Zero-filled `MAP_FIXED` anonymous `SYS_mmap` (`222`, `PROT_READ | PROT_WRITE`) rule
     (`step_sys_mmap_fixed_rw_zero_raw`).
  3. `SYS_madvise` (`233`) rules (`step_sys_madvise_zero_raw`, `step_sys_madvise_noop_raw`,
     `step_sys_madvise_dontneed_raw`, `step_sys_madvise_free_raw`) and lazy-free store recovery
     (`step_mem_write_lazyFree`).
-/

set_option autoImplicit false

@[expose] public section

namespace Carbon

open Arm64
open Arm64.Process hiding pageAlignUp

local infixr:65 " ⊙ " => Iris.CMRA.op
private local instance : Std.Associative (α := MachineFrag) Iris.CMRA.op :=
  ⟨fun _ _ _ => Iris.CMRA.assoc.symm⟩
private local instance : Std.Commutative (α := MachineFrag) Iris.CMRA.op :=
  ⟨fun _ _ => Iris.CMRA.comm⟩

/-! ## 1. Shared `mapZero`, `countPerm`, `zeroNonFrozen`, & `madvFreeNonFrozen` Helpers -/

theorem zeroNonFrozen_preserves_frozen (m : Memory) (base : BitVec 64) (len : Nat) :
    ∀ a, (m.perm a).frozen = true → (m.zeroNonFrozen base len).cells a = m.cells a := by
  intro a hfr
  change (if (a - base).toNat < len && (m.perm a).mapped && !(m.perm a).frozen then _ else m.cells a) = m.cells a
  rw [hfr]
  simp

theorem madvFreeNonFrozen_preserves_frozen (m : Memory) (base : BitVec 64) (len : Nat) :
    ∀ a, (m.perm a).frozen = true → (m.madvFreeNonFrozen base len).cells a = m.cells a := by
  intro a hfr
  change (if (a - base).toNat < len && (m.perm a).mapped && !(m.perm a).frozen then _ else m.cells a) = m.cells a
  rw [hfr]
  simp

theorem countPerm_le (m : Memory) (p : Option Perm → Bool) (addr : BitVec 64) (n : Nat) :
    m.countPerm p addr n ≤ n := by
  induction n generalizing addr with
  | zero => simp [Mem.countPerm]
  | succ n ih =>
    simp only [Mem.countPerm]
    have hrest := ih (addr + 1#64)
    cases p (m.perm addr) <;> simp <;> omega

private theorem vaPool_empty_add {a b : VaPool} (ha : VaPool.Empty a) (hb : VaPool.Empty b) :
    VaPool.Empty (VaPool.add a b) :=
  ⟨by have := ha.1; have := hb.1; dsimp only [VaPool.add]; omega,
   fun addr sz => by have := ha.2 addr sz; have := hb.2 addr sz; dsimp only [VaPool.add]; omega⟩

private theorem opt_op_none {α : Type} [Iris.CMRA α] (x : Option α) :
    x • (none : Option α) = x := by
  cases x <;> rfl

private theorem dfun_op_none {ι : Type} {β : ι → Type} [∀ i, Iris.CMRA (β i)]
    (f : (i : ι) → Option (β i)) : f • (fun _ => none) = f :=
  funext fun a => opt_op_none (f a)

private theorem natAdd_op_zero (x : NatAdd) : x • (⟨0⟩ : NatAdd) = x := by
  rcases x with ⟨n⟩
  change NatAdd.mk (n + 0) = NatAdd.mk n
  rw [Nat.add_zero]

theorem pointwise_of_countPerm_eq_len {m : Memory} {p : Option Perm → Bool}
    {addr : BitVec 64} {n : Nat}
    (h : m.countPerm p addr n = n) {i : Nat} (hi : i < n) :
    p (m.perm (addr + BitVec.ofNat 64 i)) = true := by
  have hsplit : n = i + (1 + (n - 1 - i)) := by omega
  have hcnt := h
  conv at hcnt => lhs; rw [hsplit]
  rw [countPerm_add, countPerm_add] at hcnt
  have hle1 := countPerm_le m p addr i
  have hle2 := countPerm_le m p (addr + BitVec.ofNat 64 i + BitVec.ofNat 64 1) (n - 1 - i)
  have hmid : m.countPerm p (addr + BitVec.ofNat 64 i) 1 =
      (if p (m.perm (addr + BitVec.ofNat 64 i)) then 1 else 0) := by
    simp [Mem.countPerm]
  rw [hmid] at hcnt
  cases hp : p (m.perm (addr + BitVec.ofNat 64 i))
  · rw [hp] at hcnt; simp only [Bool.false_eq_true, ↓reduceIte] at hcnt; omega
  · rfl

/-- Upgrade any `MachineRelProp (s.setMem (m0.mapZero base size))` assertion from `fragPtsToUninit`
    to zero-filled `fragPtsTo base (.own 1) (List.replicate size 0#8)` when `m0.canMap base size = true`. -/
theorem machineRelProp_upgrade_mapZero_zero {s : State} {m0 : Memory}
    {base : BitVec 64} {size : Nat} {bf : MachineFrag}
    (hsize64 : size ≤ 2 ^ 64)
    (hmap : m0.canMap base size = true)
    (hm1 : MachineRelProp (s.setMem (m0.mapZero base size))
      (fragPtsToUninit base size ⊙ fragAnonRange base size ⊙ bf)) :
    MachineRelProp (s.setMem (m0.mapZero base size))
      (fragPtsTo base (.own 1) (List.replicate size 0#8) ⊙ fragAnonRange base size ⊙ bf) := by
  rcases hm1 with ⟨hr_regs, hr_tp, hr_data, hr_code, hr_anon, hr_brk, hr_phys,
                   hr_fds, hr_fdc, hr_in, hr_out, hr_err, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl,
                   hr_oracle, hr_oracleIdx⟩
  let bs : List (BitVec 8) := List.replicate size 0#8
  have hbs64 : bs.length ≤ 2 ^ 64 := by simp [bs, hsize64]
  refine ⟨hr_regs, hr_tp, ?_, hr_code, hr_anon, hr_brk, hr_phys, hr_fds, hr_fdc,
          hr_in, hr_out, hr_err, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl, hr_oracle, hr_oracleIdx⟩
  intro a c hc
  change (fragPtsTo base (.own 1) bs).dataMem a •
    ((fragAnonRange base size).dataMem a • bf.dataMem a) = some c at hc
  have han_d : (fragAnonRange base size).dataMem a = none := rfl
  rw [han_d, opt_none_op] at hc
  by_cases hidx : (a - base).toNat < bs.length
  · have hidx_sz : (a - base).toNat < size := by simpa [bs] using hidx
    have hfu : (fragPtsToUninit base size).dataMem a = some (.inl (.excl ⟨.uninit⟩)) := by
      simp only [fragPtsToUninit, hsize64, hidx_sz, ↓reduceIte]
    have hframe := dataCellRel_op_uninit_frame_none (m := m0.mapZero base size) (a := a)
      (fc := bf.dataMem a) fun c0 hc0 => hr_data a c0 (by
        change (fragPtsToUninit base size).dataMem a •
          ((fragAnonRange base size).dataMem a • bf.dataMem a) = some c0
        rw [han_d, opt_none_op, hfu]; exact hc0)
    obtain ⟨hbf_none, hperm_rw, hnlf⟩ := hframe
    have hfp : (fragPtsTo base (.own 1) bs).dataMem a =
        some (.inr (.own 1, Iris.toAgree (DiscreteVal.mk (bs[(a - base).toNat]'hidx)))) := by
      simp only [fragPtsTo, hbs64, hidx, ↓reduceIte, ↓reduceDIte]
    rw [hfp, hbf_none] at hc
    injection hc with hc_eq; subst hc_eq
    have ha_eq : base + BitVec.ofNat 64 (a - base).toNat = a := by
      have h1 : BitVec.ofNat 64 (a - base).toNat = a - base :=
        (BitVec.ofNat_toNat 64 (a - base)).trans (BitVec.setWidth_eq _)
      rw [h1, BitVec.add_comm base, BitVec.sub_add_cancel]
    have hunmapped : (m0.perm a).mapped = false := by
      have hp := pointwise_of_allPerm hmap hidx_sz
      rw [ha_eq] at hp; simpa using hp
    have hm'_cell : (m0.mapZero base size).cells a =
        some (some (Perm.rw, ({ lazyFree := false, anon := true } : LinuxVmMeta)), 0#8) := by
      change (if (a - base).toNat < size && !(m0.perm a).mapped then
        some (some (Perm.rw, ({ lazyFree := false, anon := true } : LinuxVmMeta)), 0#8) else m0.cells a) = _
      rw [hunmapped]
      simp only [hidx_sz, decide_true, Bool.not_false, Bool.and_self, ↓reduceIte]
    have hr8 : (m0.mapZero base size).read8 a = 0#8 := by
      simp [Mem.read8, hm'_cell]
    have hbs_get : bs[(a - base).toNat]'hidx = 0#8 := by simp [bs]
    exact ⟨Iris.DFrac.valid_own_one, bs[(a - base).toNat]'hidx, rfl, hnlf,
      hr8.trans hbs_get.symm, hperm_rw⟩
  · have hidx_sz : ¬ (a - base).toNat < size := by simpa [bs] using hidx
    have hfu : (fragPtsToUninit base size).dataMem a = none := by
      simp only [fragPtsToUninit, hsize64, hidx_sz, ↓reduceIte]
    have hfp : (fragPtsTo base (.own 1) bs).dataMem a = none := by
      simp only [fragPtsTo, hbs64, hidx, ↓reduceIte, ↓reduceDIte]
    rw [hfp, opt_none_op] at hc
    apply hr_data a c
    change (fragPtsToUninit base size).dataMem a •
      ((fragAnonRange base size).dataMem a • bf.dataMem a) = some c
    rw [han_d, opt_none_op, hfu, opt_none_op]; exact hc

/-! ## 2. Exclusive `SYS_brk` (`214`) Rules & `fullStateFragBrk` Process Adequacy -/

/-- Deterministic same-page `SYS_brk` (`214`) adjustment (`rb.x0 ≠ 0#64`, `rb.x0 ≥ brkStart`,
    `pageAlignUp rb.x0.toNat = pageAlignUp curBrk.toNat`): updates `fragBrk` to `rb.x0` and returns
    `x0 = rb.x0` with zero physical-memory or VA-slot cost. -/
theorem step_sys_brk_same_det_raw {pc : BitVec 64} {rb : MachineRegs}
    {brkStart curBrk : BitVec 64}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_BRK)
    (hne0 : rb.x0 ≠ 0#64)
    (hge_start : rb.x0.ult brkStart = false)
    (hsame_pg : pageAlignUp rb.x0.toNat = pageAlignUp curBrk.toNat) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragBrk brkStart curBrk))
      iprop(ownFrag (fragRegs { rb with x0 := rb.x0 }) ∗ ownFrag (fragBrk brkStart rb.x0)) := by
  refine rawStepAt4_of_frag (b := fragRegs rb ⊙ fragBrk brkStart curBrk)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := fragBrk brkStart curBrk) hrel_b
  obtain ⟨hbs, hcur⟩ := brk_of_fragBrk (bf := fragRegs rb) (rel_perm (by ac_rfl) hrel_b)
  have hhd : Syscall.standard s = execBrk s := by
    change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
      | some (_, h) => h s
      | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execBrk s
    rw [readReg64_x8 hrb, hnr]; rfl
  have hq_f : (rb.x0 == 0#64 || rb.x0.ult brkStart) = false := by
    simp [beq_eq_false_iff_ne.mpr hne0, hge_start]
  have hsame_beq : (pageAlignUp rb.x0.toNat == pageAlignUp curBrk.toNat) = true :=
    beq_iff_eq.mpr hsame_pg
  let sOut := ((s.setBrk rb.x0).writeReg64 Reg.x0 rb.x0).advancePC
  have hstd : Syscall.standard s = sOut := by
    rw [hhd]; unfold execBrk
    rw [readReg64_x0 hrb, hbs, hcur]
    dsimp only [sOut]
    simp only [hq_f, hsame_beq, Bool.false_eq_true, ↓reduceIte]
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a _; rw [hstd]; rfl
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  dsimp only; rw [heval]
  refine ⟨hrun, by dsimp only [sOut]; simp [CpuState.setBrk, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := rb.x0 } ⊙ fragBrk brkStart rb.x0,
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  have hrel2 := machineRelProp_setBrk (b' := rb.x0)
    (bf := fragRegs rb ⊙ bf) (rel_perm (by ac_rfl) hrel)
  rw [show (fragRegs { rb with x0 := rb.x0 } ⊙ fragBrk brkStart rb.x0) ⊙ bf =
      fragRegs { rb with x0 := rb.x0 } ⊙ (fragBrk brkStart rb.x0 ⊙ bf) by ac_rfl]
  refine upd_regs (s := s.setBrk rb.x0) (rel_perm (by ac_rfl) hrel2) ?_
    rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
  dsimp only [sOut]
  rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
  change { MachineRegs.ofState s with x0 := rb.x0 } = _
  rw [hrb]

private theorem brkUnmapped_extract {s : State} {lo hi : Nat} {bf : MachineFrag}
    (hrel : MachineRelProp s (fragBrkUnmapped lo hi ⊙ bf)) :
    bf.vaSlots.brkWin = none ∧
    (∀ g : VaGranularity, (bf.vaSlots.pool g).Empty) ∧
    lo ≤ hi ∧
    hi ≤ USER_VA_LIMIT ∧
    ∀ a : BitVec 64, lo ≤ a.toNat → a.toNat < hi → s.mem.perm a = none := by
  have hva := hrel.2.2.2.2.2.2.2.2.2.2.2.2.2.1
  unfold VaSlotsRel at hva
  rcases bf with ⟨_, _, _, _, _, ⟨_, _, _, _, _, _, _, _, _, ⟨g64, g2, g1, m512, m256, m64, _ | _⟩, _, _, _, _, _, _⟩⟩
  · obtain ⟨he_all, hlo_hi, hhi_lim, hun⟩ := hva
    refine ⟨rfl, fun g => ?_, hlo_hi, hhi_lim, hun⟩
    have heg := he_all g
    cases g <;> exact (VaPool.empty_of_add heg).2
  · exact False.elim hva

private theorem machineRelProp_setMem_mapZero_brk {s : State} {lo hi oldPage newPage : Nat}
    {bf : MachineFrag}
    (hlo : lo ≤ oldPage)
    (hgrow : oldPage < newPage)
    (hhi : newPage + BRK_GUARD_GAP ≤ hi)
    (hrel : MachineRelProp s (fragBrkUnmapped lo hi ⊙ bf)) :
    let growBytes := newPage - oldPage
    let base := BitVec.ofNat 64 oldPage
    newPage + BRK_GUARD_GAP ≤ USER_VA_LIMIT ∧
    s.mem.canMap base (growBytes + BRK_GUARD_GAP) = true ∧
    MachineRelProp (s.setMem (s.mem.mapZero base growBytes))
      (fragPtsTo base (.own 1) (List.replicate growBytes 0#8) ⊙
       fragAnonRange base growBytes ⊙
       fragBrkUnmapped newPage hi ⊙ bf) := by
  intro growBytes base
  obtain ⟨hbw_none, he_all, _, hhi_lim, hun_win⟩ := brkUnmapped_extract hrel
  have hlim_val : USER_VA_LIMIT = 2 ^ 48 := rfl
  have hgap_val : BRK_GUARD_GAP = 256 * PAGE_SIZE := rfl
  have hpg_val : PAGE_SIZE = 4096 := rfl
  have hguard_lim : newPage + BRK_GUARD_GAP ≤ USER_VA_LIMIT := by omega
  have hold_lt64 : oldPage < 2 ^ 64 := by omega
  have hbase_nat : base.toNat = oldPage := by
    dsimp only [base]; rw [BitVec.toNat_ofNat, Nat.mod_eq_of_lt hold_lt64]
  have hsize64 : growBytes ≤ 2 ^ 64 := by dsimp only [growBytes]; omega
  have hnowrap : base.toNat + growBytes ≤ 2 ^ 64 := by rw [hbase_nat]; dsimp only [growBytes]; omega
  have hcanMap_guard : s.mem.canMap base (growBytes + BRK_GUARD_GAP) = true := by
    apply allPerm_of_pointwise
    intro i hi_lt
    let a := base + BitVec.ofNat 64 i
    have ha_nat : a.toNat = oldPage + i := by
      dsimp only [a]
      rw [BitVec.toNat_add, hbase_nat, BitVec.toNat_ofNat,
        Nat.mod_eq_of_lt (by dsimp only [growBytes] at hi_lt; omega),
        Nat.mod_eq_of_lt (by dsimp only [growBytes] at hi_lt; omega)]
    have hp0 : s.mem.perm a = none :=
      hun_win a (by omega) (by dsimp only [growBytes] at hi_lt; omega)
    show (!(s.mem.perm a).mapped) = true
    rw [hp0]; rfl
  have hcanMap_grow : s.mem.canMap base growBytes = true := by
    have hsplit := allPerm_add s.mem (fun p => !p.mapped) base growBytes BRK_GUARD_GAP
    have hcm : s.mem.allPerm (fun p => !p.mapped) base (growBytes + BRK_GUARD_GAP) = true :=
      hcanMap_guard
    rw [hsplit] at hcm
    exact (Bool.and_eq_true _ _).mp hcm |>.1
  refine ⟨hguard_lim, hcanMap_guard, ?_⟩
  apply machineRelProp_upgrade_mapZero_zero hsize64 hcanMap_grow
  rcases hrel with ⟨hr_regs, hr_tp, hr_data, hr_code, hr_anon, hr_brk, hr_phys,
                    hr_fds, hr_fdc, hr_in, hr_out, hr_err, hr_fs, _, hr_sa, hr_sas, hr_excl,
                    hr_oracle, hr_oracleIdx⟩
  let m' := s.mem.mapZero base growBytes
  have hdata_bf : ∀ a c, bf.dataMem a = some c → DataCellRel s.mem a c := hr_data
  have hcode_bf : ∀ a ag, bf.codeMem a = some ag →
      ∃ b : BitVec 8, ag = Iris.toAgree ⟨b⟩ ∧
        s.mem.perm a = some Perm.rx ∧ s.mem.isLazyFree a = false ∧ s.mem.read8 a = b := hr_code
  have hanon_bf : ∀ a ag, bf.anonMem a = some ag →
      ag = Iris.toAgree ⟨true⟩ ∧ ((s.mem.perm a).mapped = true → s.mem.isAnon a = true) := hr_anon
  refine ⟨hr_regs,
          hr_tp,
          ?_,
          fun a ag hc =>
            codeMem_rel_of_preserves_frozen (mapZero_preserves_frozen s.mem base growBytes) hcode_bf a ag hc,
          ?_,
          hr_brk,
          by simpa [fragBrkUnmapped, fragPtsToUninit, fragAnonRange, CpuState.setMem, CpuState.physMemAvail, natAdd_zero_op] using hr_phys,
          hr_fds,
          by simpa [fragBrkUnmapped, fragPtsToUninit, fragAnonRange, CpuState.setMem, CpuState.fs, natAdd_zero_op] using hr_fdc,
          hr_in,
          hr_out,
          hr_err,
          hr_fs,
          ?_,
          hr_sa,
          hr_sas,
          hr_excl,
          hr_oracle,
          hr_oracleIdx⟩
  · -- `dataMem`
    intro a c hc
    change ((fragPtsToUninit base growBytes).dataMem a •
      ((fragAnonRange base growBytes).dataMem a •
       ((fragBrkUnmapped newPage hi).dataMem a • bf.dataMem a))) = some c at hc
    have han_d : (fragAnonRange base growBytes).dataMem a = none := rfl
    have hbw_d : (fragBrkUnmapped newPage hi).dataMem a = none := rfl
    rw [han_d, hbw_d, opt_none_op, opt_none_op] at hc
    by_cases hidx : (a - base).toNat < growBytes
    · have ha_eq : base + BitVec.ofNat 64 (a - base).toNat = a := by
        have h1 : BitVec.ofNat 64 (a - base).toNat = a - base :=
          (BitVec.ofNat_toNat 64 (a - base)).trans (BitVec.setWidth_eq _)
        rw [h1, BitVec.add_comm base, BitVec.sub_add_cancel]
      have hunmapped : (s.mem.perm a).mapped = false := by
        have hp := pointwise_of_allPerm hcanMap_grow hidx
        rw [ha_eq] at hp; simpa using hp
      have hbf_none : bf.dataMem a = none := by
        cases hbfa : bf.dataMem a with
        | none => rfl
        | some c0 =>
          have hm := dataCellRel_mapped (hdata_bf a c0 hbfa)
          rw [hm] at hunmapped; cases hunmapped
      have hfu : (fragPtsToUninit base growBytes).dataMem a = some (.inl (.excl ⟨.uninit⟩)) := by
        simp only [fragPtsToUninit, hsize64, hidx, ↓reduceIte]
      rw [hfu, hbf_none] at hc
      injection hc with hc_eq; subst hc_eq
      have hm'_cell : m'.cells a =
          some (some (Perm.rw, ({ lazyFree := false, anon := true } : LinuxVmMeta)), 0#8) := by
        change (if (a - base).toNat < growBytes && !(s.mem.perm a).mapped then
          some (some (Perm.rw, ({ lazyFree := false, anon := true } : LinuxVmMeta)), 0#8) else s.mem.cells a) = _
        rw [hunmapped]
        simp only [hidx, decide_true, Bool.not_false, Bool.and_self, ↓reduceIte]
      show m'.perm a = some Perm.rw ∧ m'.isLazyFree a = false
      simp [Mem.perm, Mem.isLazyFree, hm'_cell]
    · have hfu : (fragPtsToUninit base growBytes).dataMem a = none := by
        simp only [fragPtsToUninit, hsize64, hidx, ↓reduceIte]
      rw [hfu, opt_none_op] at hc
      have hm'_cell : m'.cells a = s.mem.cells a := by
        change (if (a - base).toNat < growBytes && !(s.mem.perm a).mapped then
          _ else s.mem.cells a) = _
        simp only [hidx, decide_false, Bool.false_and, Bool.false_eq_true, ↓reduceIte]
      exact dataCellRel_congr_cells hm'_cell (hdata_bf a c hc)
  · -- `anonMem`
    intro a ag hc
    change ((fragPtsToUninit base growBytes).anonMem a •
      ((fragAnonRange base growBytes).anonMem a •
       ((fragBrkUnmapped newPage hi).anonMem a • bf.anonMem a))) = some ag at hc
    have hfu_a : (fragPtsToUninit base growBytes).anonMem a = none := rfl
    have hbw_a : (fragBrkUnmapped newPage hi).anonMem a = none := rfl
    rw [hfu_a, hbw_a, opt_none_op, opt_none_op] at hc
    by_cases hidx : (a - base).toNat < growBytes
    · have ha_eq : base + BitVec.ofNat 64 (a - base).toNat = a := by
        have h1 : BitVec.ofNat 64 (a - base).toNat = a - base :=
          (BitVec.ofNat_toNat 64 (a - base)).trans (BitVec.setWidth_eq _)
        rw [h1, BitVec.add_comm base, BitVec.sub_add_cancel]
      have hunmapped : (s.mem.perm a).mapped = false := by
        have hp := pointwise_of_allPerm hcanMap_grow hidx
        rw [ha_eq] at hp; simpa using hp
      have hm'_cell : m'.cells a =
          some (some (Perm.rw, ({ lazyFree := false, anon := true } : LinuxVmMeta)), 0#8) := by
        change (if (a - base).toNat < growBytes && !(s.mem.perm a).mapped then
          some (some (Perm.rw, ({ lazyFree := false, anon := true } : LinuxVmMeta)), 0#8) else s.mem.cells a) = _
        rw [hunmapped]
        simp only [hidx, decide_true, Bool.not_false, Bool.and_self, ↓reduceIte]
      have hm'_anon : m'.isAnon a = true := by simp [Mem.isAnon, hm'_cell]
      have hfan : (fragAnonRange base growBytes).anonMem a = some (Iris.toAgree (DiscreteVal.mk true)) := by
        simp only [MachineFragFor.anonMem, fragAnonRange, hsize64, hidx, ↓reduceIte]
      rw [hfan] at hc
      cases hbfa : bf.anonMem a with
      | none =>
        rw [hbfa] at hc
        injection hc with hc_eq; subst hc_eq
        exact ⟨rfl, fun _ => hm'_anon⟩
      | some ag2 =>
        have hag2 := (hanon_bf a ag2 hbfa).1
        rw [hbfa, hag2] at hc
        change some (Iris.toAgree (DiscreteVal.mk true) • Iris.toAgree (DiscreteVal.mk true)) = some ag at hc
        rw [Iris.Agree.idemp] at hc
        injection hc with hc_eq; subst hc_eq
        exact ⟨rfl, fun _ => hm'_anon⟩
    · have hfan : (fragAnonRange base growBytes).anonMem a = none := by
        simp only [MachineFragFor.anonMem, fragAnonRange, hsize64, hidx, ↓reduceIte]
      rw [hfan, opt_none_op] at hc
      have hm'_cell : m'.cells a = s.mem.cells a := by
        change (if (a - base).toNat < growBytes && !(s.mem.perm a).mapped then
          _ else s.mem.cells a) = _
        simp only [hidx, decide_false, Bool.false_and, Bool.false_eq_true, ↓reduceIte]
      obtain ⟨hag, han⟩ := hanon_bf a ag hc
      refine ⟨hag, fun hmp => ?_⟩
      dsimp only [m'] at hm'_cell
      have hmp0 : (s.mem.perm a).mapped = true := by
        simpa [CpuState.setMem, Mem.perm, hm'_cell] using hmp
      simpa [CpuState.setMem, Mem.isAnon, hm'_cell] using han hmp0
  · -- `vaSlots` (`fragBrkUnmapped newPage hi`)
    have hout_va :
        (fragPtsToUninit base growBytes ⊙ fragAnonRange base growBytes ⊙
          fragBrkUnmapped newPage hi ⊙ bf).vaSlots =
        (fragBrkUnmapped newPage hi ⊙ bf).vaSlots := by
      simp [fragPtsToUninit, fragAnonRange, vaAccount_zero_op]
    rw [hout_va]
    unfold VaSlotsRel
    have hbw_out : (fragBrkUnmapped newPage hi ⊙ bf).vaSlots.brkWin =
        some (Iris.Excl.excl ⟨(newPage, hi)⟩) := by
      change (some (Iris.Excl.excl ⟨(newPage, hi)⟩) : Option (Iris.Excl (DiscreteVal (Nat × Nat)))) •
        bf.vaSlots.brkWin = _
      rw [hbw_none]; rfl
    rw [hbw_out]
    refine ⟨fun g => ?_, by omega, hhi_lim, fun a ha_lo ha_hi => ?_⟩
    · cases g
      · exact vaPool_empty_add VaPool.empty_unit (he_all .gib64)
      · exact vaPool_empty_add VaPool.empty_unit (he_all .gib2)
      · exact vaPool_empty_add VaPool.empty_unit (he_all .gib1)
      · exact vaPool_empty_add VaPool.empty_unit (he_all .mib512)
      · exact vaPool_empty_add VaPool.empty_unit (he_all .mib256)
      · exact vaPool_empty_add VaPool.empty_unit (he_all .mib64)
    have hout : a.toNat < base.toNat ∨ base.toNat + growBytes ≤ a.toNat := by
      right; rw [hbase_nat]; dsimp only [growBytes]; omega
    have hnidx := not_sub_lt_of_outside hnowrap hout
    have hm'_cell : m'.cells a = s.mem.cells a := by
      change (if (a - base).toNat < growBytes && !(s.mem.perm a).mapped then
        _ else s.mem.cells a) = _
      simp only [hnidx, decide_false, Bool.false_and, Bool.false_eq_true, ↓reduceIte]
    dsimp only [CpuState.setMem, m'] at hm'_cell ⊢
    rw [show (s.mem.mapZero base growBytes).perm a = s.mem.perm a by simp [Mem.perm, hm'_cell]]
    exact hun_win a (by omega) ha_hi

/-- Exclusive deterministic zero-filled `SYS_brk` (`214`) growth: when `lo ≤ oldPage`,
    `oldPage < newPage`, and `newPage + BRK_GUARD_GAP ≤ hi` inside `fragBrkUnmapped lo hi`,
    `SYS_brk(rb.x0)` deterministically succeeds (returning `x0 = rb.x0`, updating `fragBrk` to
    `rb.x0`, advancing the unmapped window to `fragBrkUnmapped newPage hi`, consuming
    `fragPhysMem growBytes`, and yielding exclusive RW zero-initialized bytes
    `fragPtsTo (BitVec.ofNat 64 oldPage) (.own 1) (List.replicate growBytes 0#8)` + `fragAnonRange`). -/
theorem step_sys_brk_grow_zero_det_raw {pc : BitVec 64} {rb : MachineRegs}
    {brkStart curBrk : BitVec 64} {lo hi : Nat}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_BRK)
    (hne0 : rb.x0 ≠ 0#64)
    (hge_start : rb.x0.ult brkStart = false)
    (hlo : lo ≤ pageAlignUp curBrk.toNat)
    (hgrow : pageAlignUp curBrk.toNat < pageAlignUp rb.x0.toNat)
    (hhi : pageAlignUp rb.x0.toNat + BRK_GUARD_GAP ≤ hi) :
    let oldPage := pageAlignUp curBrk.toNat
    let newPage := pageAlignUp rb.x0.toNat
    let growBytes := newPage - oldPage
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragBrk brkStart curBrk) ∗
            ownFrag (fragBrkUnmapped lo hi) ∗ ownFrag (fragPhysMem growBytes))
      iprop(ownFrag (fragRegs { rb with x0 := rb.x0 }) ∗
            ownFrag (fragBrk brkStart rb.x0) ∗
            ownFrag (fragBrkUnmapped newPage hi) ∗
            ownFrag (fragPtsTo (BitVec.ofNat 64 oldPage) (.own 1) (List.replicate growBytes 0#8)) ∗
            ownFrag (fragAnonRange (BitVec.ofNat 64 oldPage) growBytes)) := by
  intro oldPage newPage growBytes
  refine rawStepAt4_of_frag
    (b := fragRegs rb ⊙ fragBrk brkStart curBrk ⊙ fragBrkUnmapped lo hi ⊙ fragPhysMem growBytes)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs
    (bf := fragBrk brkStart curBrk ⊙ fragBrkUnmapped lo hi ⊙ fragPhysMem growBytes) hrel_b
  obtain ⟨hbs, hcur⟩ := brk_of_fragBrk
    (bf := fragRegs rb ⊙ fragBrkUnmapped lo hi ⊙ fragPhysMem growBytes) (rel_perm (by ac_rfl) hrel_b)
  obtain ⟨hguard_lim, hcanMap_guard, _⟩ := machineRelProp_setMem_mapZero_brk
    (bf := fragRegs rb ⊙ fragBrk brkStart curBrk ⊙ fragPhysMem growBytes)
    hlo hgrow hhi (rel_perm (by ac_rfl) hrel_b)
  have hphys_le : growBytes ≤ s.physMemAvail :=
    (machineRelProp_sub_phys (bf := fragRegs rb ⊙ fragBrk brkStart curBrk ⊙ fragBrkUnmapped lo hi)
      (rel_perm (by ac_rfl) hrel_b)).1
  have hhd : Syscall.standard s = execBrk s := by
    change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
      | some (_, h) => h s
      | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execBrk s
    rw [readReg64_x8 hrb, hnr]; rfl
  have hq_f : (rb.x0 == 0#64 || rb.x0.ult brkStart) = false := by
    simp [beq_eq_false_iff_ne.mpr hne0, hge_start]
  have hne_pg : (pageAlignUp rb.x0.toNat == pageAlignUp curBrk.toNat) = false :=
    beq_eq_false_iff_ne.mpr (by omega)
  have hnlt_pg : ¬ (pageAlignUp rb.x0.toNat < pageAlignUp curBrk.toNat) := by omega
  have hg_false : (!decide (pageAlignUp rb.x0.toNat + BRK_GUARD_GAP ≤ USER_VA_LIMIT) ||
      !s.mem.canMap (BitVec.ofNat 64 (pageAlignUp curBrk.toNat))
        (pageAlignUp rb.x0.toNat - pageAlignUp curBrk.toNat + BRK_GUARD_GAP)) = false := by
    simp [hguard_lim, hcanMap_guard]
  have hphys_f : (!decide (pageAlignUp rb.x0.toNat - pageAlignUp curBrk.toNat ≤ s.physMemAvail)) =
      false := by
    dsimp only [oldPage, newPage, growBytes] at hphys_le
    simp [hphys_le]
  let mem' := s.mem.mapZero (BitVec.ofNat 64 oldPage) growBytes
  let sOut := ((((s.setBrk rb.x0).setMem mem').setPhysMemAvail
    (s.physMemAvail - growBytes)).writeReg64 Reg.x0 rb.x0).advancePC
  have hstd : Syscall.standard s = sOut := by
    rw [hhd]; unfold execBrk
    rw [readReg64_x0 hrb, hbs, hcur]
    dsimp only [sOut, mem', oldPage, newPage, growBytes]
    simp only [hq_f, hne_pg, hnlt_pg, hg_false, hphys_f, Bool.false_eq_true, ↓reduceIte]
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a hfr
      rw [hstd]
      exact mapZero_preserves_frozen s.mem (BitVec.ofNat 64 oldPage) growBytes a hfr
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  rw [heval]
  refine ⟨hrun, by dsimp only [sOut]; simp [CpuState.setBrk, CpuState.setMem, CpuState.setPhysMemAvail, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := rb.x0 } ⊙ fragBrk brkStart rb.x0 ⊙
      fragBrkUnmapped newPage hi ⊙
      fragPtsTo (BitVec.ofNat 64 oldPage) (.own 1) (List.replicate growBytes 0#8) ⊙
      fragAnonRange (BitVec.ofNat 64 oldPage) growBytes,
    fun bf hrel => ?_,
    by simp only [ownFrag_op]; exact .rfl⟩
  have hr1 := machineRelProp_setBrk (b' := rb.x0)
    (bf := fragRegs rb ⊙ fragBrkUnmapped lo hi ⊙ fragPhysMem growBytes ⊙ bf)
    (rel_perm (by ac_rfl) hrel)
  obtain ⟨_, _, hr2⟩ := machineRelProp_setMem_mapZero_brk (s := s.setBrk rb.x0)
    (bf := fragPhysMem growBytes ⊙ fragRegs rb ⊙ fragBrk brkStart rb.x0 ⊙ bf)
    hlo hgrow hhi (rel_perm (by ac_rfl) hr1)
  obtain ⟨_, hr3⟩ := machineRelProp_sub_phys (n := growBytes)
    (bf := fragRegs rb ⊙ fragBrk brkStart rb.x0 ⊙ fragBrkUnmapped newPage hi ⊙
      fragPtsTo (BitVec.ofNat 64 oldPage) (.own 1) (List.replicate growBytes 0#8) ⊙
      fragAnonRange (BitVec.ofNat 64 oldPage) growBytes ⊙ bf)
    (rel_perm (by ac_rfl) hr2)
  rw [show (fragRegs { rb with x0 := rb.x0 } ⊙ fragBrk brkStart rb.x0 ⊙
        fragBrkUnmapped newPage hi ⊙
        fragPtsTo (BitVec.ofNat 64 oldPage) (.own 1) (List.replicate growBytes 0#8) ⊙
        fragAnonRange (BitVec.ofNat 64 oldPage) growBytes) ⊙ bf =
      fragRegs { rb with x0 := rb.x0 } ⊙ fragBrk brkStart rb.x0 ⊙
        fragBrkUnmapped newPage hi ⊙
        fragPtsTo (BitVec.ofNat 64 oldPage) (.own 1) (List.replicate growBytes 0#8) ⊙
        fragAnonRange (BitVec.ofNat 64 oldPage) growBytes ⊙ bf by ac_rfl]
  refine upd_regs hr3 ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
  dsimp only [sOut]
  rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
  change { MachineRegs.ofState s with x0 := rb.x0 } = _
  rw [hrb]

/-! ## 3. Zero-Filled `MAP_FIXED` Anonymous `SYS_mmap` (`222`) -/

/-- `MAP_FIXED` anonymous `SYS_mmap` (`222`) with `PROT_READ | PROT_WRITE` overwriting an owned
    `RawMunmapRegion f rb.x0 size refund` and net commitment `fragPhysMem (size - refund)`:
    consumes `0` `vaSlots`, `.OutOfMemory` is unreachable, produces zero-initialized
    `fragPtsTo rb.x0 (.own 1) (List.replicate size 0#8) ∗ fragAnonRange rb.x0 size`, and returns `rb.x0`. -/
theorem step_sys_mmap_fixed_rw_zero_raw {pc : BitVec 64} {rb : MachineRegs}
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
            ownFrag (fragPtsTo rb.x0 (.own 1) (List.replicate size 0#8)) ∗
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
    fragRegs { rb with x0 := rb.x0 } ⊙
      fragPtsTo rb.x0 (.own 1) (List.replicate size 0#8) ⊙ fragAnonRange rb.x0 size,
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  obtain ⟨_, _, _, hall_mp, _, hcanMap1, hvas0, hr1⟩ :=
    rawMunmapRegion_sound (bf := fragPhysMem (size - refund) ⊙ fragRegs rb ⊙ bf) hreg
      (rel_perm (by ac_rfl) hrel)
  have hr2 := machineRelProp_setMem_mapZero_inplace hsize64 hall_mp hcanMap1 hvas0 hr1
  have hr2z := machineRelProp_upgrade_mapZero_zero (s := s) (m0 := m1) hsize64 hcanMap1 hr2
  obtain ⟨_, hr3⟩ := machineRelProp_sub_phys (s := s.setMem m2) (n := size - refund)
    (bf := fragRegs rb ⊙ fragPtsTo rb.x0 (.own 1) (List.replicate size 0#8) ⊙
      fragAnonRange rb.x0 size ⊙ bf)
    (rel_perm (by ac_rfl) hr2z)
  have hphys_eq : s.physMemAvail + refund - size = s.physMemAvail - (size - refund) := by omega
  have hs_eq : (s.setMem m2).setPhysMemAvail (s.physMemAvail + refund - size) =
      (s.setMem m2).setPhysMemAvail (s.physMemAvail - (size - refund)) := by rw [hphys_eq]
  rw [show (fragRegs { rb with x0 := rb.x0 } ⊙
        fragPtsTo rb.x0 (.own 1) (List.replicate size 0#8) ⊙
        fragAnonRange rb.x0 size) ⊙ bf =
      fragRegs { rb with x0 := rb.x0 } ⊙
        fragPtsTo rb.x0 (.own 1) (List.replicate size 0#8) ⊙
        fragAnonRange rb.x0 size ⊙ bf by ac_rfl]
  refine upd_regs (s := (s.setMem m2).setPhysMemAvail (s.physMemAvail - (size - refund))) hr3 ?_
    (by dsimp only [sOut]; rw [hs_eq]; rfl)
    rfl ⟨rfl, rfl⟩
    (by dsimp only [sOut]; rw [hs_eq]; rfl)
    rfl rfl rfl rfl rfl
  dsimp only [sOut]
  rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
  change { MachineRegs.ofState s with x0 := rb.x0 } = _
  rw [hrb]

/-! ## 4. `SYS_madvise` (`233`) Rules (`invalid_advice`, `zero`, `noop`, `wipeonfork`, `MADV_DONTNEED`, `MADV_FREE`) -/

private theorem readReg32_x2_madv {s : State} {rb : MachineRegs} (h : MachineRegs.ofState s = rb) :
    s.readReg32 Reg.x2 = rb.x2.truncate 32 := by
  change (s.readReg64 Reg.x2).truncate 32 = _; rw [readReg64_x2 h]

private theorem signExtend_truncate32_of_isMadviseNoopHint {x : BitVec 64}
    (h : isMadviseNoopHint x = true) :
    (x.truncate 32).signExtend 64 = x := by
  unfold isMadviseNoopHint at h
  simp only [Bool.or_eq_true, beq_iff_eq] at h
  rcases h with (((((((rfl | rfl) | rfl) | rfl) | rfl) | rfl) | rfl) | rfl) | rfl <;> decide

private theorem madvise_guards_of_le_userVaLimit {x0 x1 : BitVec 64}
    (hpg : x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < x1.toNat)
    (hlim : x0.toNat + pageAlignUp x1.toNat ≤ USER_VA_LIMIT) :
    untaggedAddr x0 = x0 ∧
    (x0.toNat % PAGE_SIZE != 0 || !decide (x1.toNat ≤ 2 ^ 64 - PAGE_SIZE) ||
      !decide (x0.toNat + pageAlignUp x1.toNat < 2 ^ 64)) = false ∧
    (x1.toNat == 0) = false ∧
    (!decide (x0.toNat + pageAlignUp x1.toNat ≤ 2 ^ 48)) = false := by
  have h1 : x0.toNat ≤ USER_VA_LIMIT := by omega
  have hle_pg : x1.toNat ≤ pageAlignUp x1.toNat := le_pageAlignUp x1.toNat
  have huval : USER_VA_LIMIT = 2 ^ 48 := rfl
  have hps : PAGE_SIZE = 4096 := rfl
  have hlen_bound : x1.toNat ≤ 2 ^ 64 - PAGE_SIZE := by omega
  have hsum_lt64 : x0.toNat + pageAlignUp x1.toNat < 2 ^ 64 := by omega
  have hsum_le48 : x0.toNat + pageAlignUp x1.toNat ≤ 2 ^ 48 := by omega
  refine ⟨untaggedAddr_of_le_userVaLimit h1, ?_, ?_, ?_⟩
  · rw [decide_eq_true hlen_bound, decide_eq_true hsum_lt64]; simp [hpg]
  · exact beq_eq_false_iff_ne.mpr (by omega)
  · rw [decide_eq_true hsum_le48]; rfl

/-- `SYS_madvise` (`233`) with any `advice` whose sign-extended 32-bit `W2` value fails Linux `7.3`'s
    upfront `madvise_behavior_valid` check (`isMadviseBehaviorValid ((rb.x2.truncate 32).signExtend 64) = false`):
    returns `-EINVAL` immediately before alignment, length, or VMA checks, preserving memory and `physMemAvail`. -/
theorem step_sys_madvise_invalid_advice_raw {pc : BitVec 64} {rb : MachineRegs}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MADVISE)
    (hinv : isMadviseBehaviorValid ((rb.x2.truncate 32).signExtend 64) = false) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb))
      iprop(ownFrag (fragRegs { rb with x0 := -EINVAL })) := by
  refine rawStepAt4_of_frag (b := fragRegs rb)
    halign decode_svc0Word .rfl fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := Iris.UCMRA.unit)
    (by rw [Iris.CMRA.comm, Iris.UCMRA.unit_left_id]; exact hrel_b)
  have hstd : Syscall.standard s = (s.writeReg64 Reg.x0 (-EINVAL)).advancePC := by
    have hd : Syscall.standard s = execMadvise s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execMadvise s
      rw [readReg64_x8 hrb, hnr]; rfl
    rw [hd]; unfold execMadvise
    rw [readReg32_x2_madv hrb]
    change (if !isMadviseBehaviorValid ((rb.x2.truncate 32).signExtend 64) then
      (s.writeReg64 Reg.x0 (-EINVAL)).advancePC else _) = _
    rw [hinv]; rfl
  have heval : Program.pureMem.evalInst (.system false 0#16) s =
      (s.writeReg64 Reg.x0 (-EINVAL)).advancePC := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a _; rw [hstd]; rfl
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  rw [heval]
  refine ⟨hrun, by simp [CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := -EINVAL }, fun bf hrel => ?_, .rfl⟩
  refine upd_regs hrel ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
  rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
  change { MachineRegs.ofState s with x0 := -EINVAL } = _
  rw [hrb]

/-- `SYS_madvise` (`233`) with `len = 0` (`rb.x1 = 0#64`) and any modeled `advice`: returns `0`
    without modifying memory or `physMemAvail`. -/
theorem step_sys_madvise_zero_raw {pc : BitVec 64} {rb : MachineRegs}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MADVISE)
    (hadv : rb.x2 = MADV_DONTNEED ∨ rb.x2 = MADV_FREE ∨ rb.x2 = MADV_WIPEONFORK ∨
      isMadviseNoopHint rb.x2 = true)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen0 : rb.x1 = 0#64)
    (hlim : rb.x0.toNat ≤ USER_VA_LIMIT) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb))
      iprop(ownFrag (fragRegs { rb with x0 := 0#64 })) := by
  refine rawStepAt4_of_frag (b := fragRegs rb)
    halign decode_svc0Word .rfl fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := Iris.UCMRA.unit)
    (by rw [Iris.CMRA.comm, Iris.UCMRA.unit_left_id]; exact hrel_b)
  have hstd : Syscall.standard s = (s.writeReg64 Reg.x0 0#64).advancePC := by
    have hd : Syscall.standard s = execMadvise s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execMadvise s
      rw [readReg64_x8 hrb, hnr]; rfl
    have hse : (rb.x2.truncate 32).signExtend 64 = rb.x2 := by
      rcases hadv with hdn | hfr | hwf | hnoop
      · rw [hdn]; decide
      · rw [hfr]; decide
      · rw [hwf]; decide
      · exact signExtend_truncate32_of_isMadviseNoopHint hnoop
    have hvalid :
        (BitVec.ult rb.x2 5#64 ||
         (!BitVec.ult rb.x2 8#64 && BitVec.ult rb.x2 26#64) ||
         (!BitVec.ult rb.x2 100#64 && BitVec.ult rb.x2 104#64)) = true := by
      change isMadviseBehaviorValid rb.x2 = true
      rcases hadv with hdn | hfr | hwf | hnoop
      · rw [hdn]; rfl
      · rw [hfr]; rfl
      · rw [hwf]; rfl
      · exact isMadviseBehaviorValid_of_isMadviseNoopHint hnoop
    rw [hd]; unfold execMadvise
    rw [readReg64_x0 hrb, readReg64_x1 hrb, readReg32_x2_madv hrb, hlen0]
    dsimp only
    rw [hse]
    have hadv_ok :
        (rb.x2 != MADV_DONTNEED && rb.x2 != MADV_FREE && rb.x2 != MADV_WIPEONFORK &&
         !(rb.x2 == MADV_NORMAL || rb.x2 == MADV_RANDOM || rb.x2 == MADV_SEQUENTIAL ||
           rb.x2 == MADV_WILLNEED || rb.x2 == MADV_HUGEPAGE || rb.x2 == MADV_NOHUGEPAGE ||
           rb.x2 == MADV_DONTDUMP || rb.x2 == MADV_DODUMP || rb.x2 == MADV_KEEPONFORK)) = false := by
      rcases hadv with hdn | hfr | hwf | hnoop
      · rw [hdn]; decide
      · rw [hfr]; decide
      · rw [hwf]; decide
      · unfold isMadviseNoopHint at hnoop; rw [hnoop]; simp
    have heinval_f :
        (rb.x0.toNat % PAGE_SIZE != 0 || !decide ((0#64).toNat ≤ 2 ^ 64 - PAGE_SIZE) ||
          !decide (rb.x0.toNat + pageAlignUp (0#64).toNat < 2 ^ 64)) = false := by
      have huval : USER_VA_LIMIT = 2 ^ 48 := rfl
      have hp0 : pageAlignUp (0#64).toNat = 0 := by decide
      have hlen_bound : (0#64).toNat ≤ 2 ^ 64 - PAGE_SIZE := by decide
      have hlt64 : rb.x0.toNat + pageAlignUp (0#64).toNat < 2 ^ 64 := by omega
      rw [decide_eq_true hlen_bound, decide_eq_true hlt64]
      simp [hpg]
    have hlen_eq : ((0#64).toNat == 0) = true := by decide
    simp only [hvalid, hadv_ok, heinval_f, hlen_eq, Bool.not_true, Bool.false_eq_true, ↓reduceIte]
  have heval : Program.pureMem.evalInst (.system false 0#16) s =
      (s.writeReg64 Reg.x0 0#64).advancePC := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a _; rw [hstd]; rfl
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  rw [heval]
  refine ⟨hrun, by simp [CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := 0#64 }, fun bf hrel => ?_, .rfl⟩
  refine upd_regs hrel ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
  rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
  change { MachineRegs.ofState s with x0 := 0#64 } = _
  rw [hrb]

/-- `SYS_madvise` (`233`) with any behavioral, transparent-hugepage (`MADV_HUGEPAGE = 14`,
    `MADV_NOHUGEPAGE = 15`), or coredump hint (`isMadviseNoopHint rb.x2 = true`) on an owned
    `RawMunmapRegion f rb.x0 size refund`: returns `0` and preserves `ownFrag f` and `physMemAvail`. -/
theorem step_sys_madvise_noop_raw {pc : BitVec 64} {rb : MachineRegs}
    {f : MachineFrag} {refund : Nat}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MADVISE)
    (hadv : isMadviseNoopHint rb.x2 = true)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hreg : RawMunmapRegion f rb.x0 (pageAlignUp rb.x1.toNat) refund) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag f)
      iprop(ownFrag (fragRegs { rb with x0 := 0#64 }) ∗ ownFrag f) := by
  refine rawStepAt4_of_frag (b := fragRegs rb ⊙ f)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := f) hrel_b
  obtain ⟨_, _, hall_nf, hall_mp, _, _, _, _⟩ :=
    rawMunmapRegion_sound (bf := fragRegs rb) hreg (rel_perm (by ac_rfl) hrel_b)
  obtain ⟨hne_dn, hne_fr, hne_wf⟩ := isMadviseNoopHint_ne_dontneed_free_wipe hadv
  let sOut := (s.writeReg64 Reg.x0 0#64).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execMadvise s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execMadvise s
      rw [readReg64_x8 hrb, hnr]; rfl
    obtain ⟨hunt, heinval_f, hlen_beq, hlim48_f⟩ :=
      madvise_guards_of_le_userVaLimit hpg hlen_pos hlim
    have hse := signExtend_truncate32_of_isMadviseNoopHint hadv
    have hvalid :
        (BitVec.ult rb.x2 5#64 ||
         (!BitVec.ult rb.x2 8#64 && BitVec.ult rb.x2 26#64) ||
         (!BitVec.ult rb.x2 100#64 && BitVec.ult rb.x2 104#64)) = true :=
      isMadviseBehaviorValid_of_isMadviseNoopHint hadv
    rw [hd]; unfold execMadvise
    rw [readReg64_x0 hrb, readReg64_x1 hrb, readReg32_x2_madv hrb]
    dsimp only [sOut]
    rw [hunt, hse]
    have hadv_noop :
        (rb.x2 == MADV_NORMAL || rb.x2 == MADV_RANDOM || rb.x2 == MADV_SEQUENTIAL ||
         rb.x2 == MADV_WILLNEED || rb.x2 == MADV_HUGEPAGE || rb.x2 == MADV_NOHUGEPAGE ||
         rb.x2 == MADV_DONTDUMP || rb.x2 == MADV_DODUMP || rb.x2 == MADV_KEEPONFORK) = true := hadv
    simp only [hvalid, hadv_noop, heinval_f, hlen_beq, hlim48_f, hall_nf, hall_mp,
      hne_dn, hne_fr, hne_wf,
      Bool.not_true, Bool.and_false, Bool.or_false, Bool.false_and, Bool.false_eq_true, ↓reduceIte]
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a _; rw [hstd]; rfl
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  rw [heval]
  refine ⟨hrun, by dsimp only [sOut]; simp [CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := 0#64 } ⊙ f, fun bf hrel => ?_,
    by simp only [ownFrag_op]; exact .rfl⟩
  rw [show (fragRegs { rb with x0 := 0#64 } ⊙ f) ⊙ bf =
      fragRegs { rb with x0 := 0#64 } ⊙ (f ⊙ bf) by ac_rfl]
  refine upd_regs (rel_perm (by ac_rfl) hrel) ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
  dsimp only [sOut]
  rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
  change { MachineRegs.ofState s with x0 := 0#64 } = _
  rw [hrb]

private theorem allAnon_of_fragAnonRange {s : State} {addr : BitVec 64} {size : Nat}
    {bf : MachineFrag}
    (hsize64 : size ≤ 2 ^ 64)
    (hall_mp : s.mem.allPerm (·.mapped) addr size = true)
    (hrel : MachineRelProp s (fragAnonRange addr size ⊙ bf)) :
    s.mem.allAnon addr size = true := by
  have hr_an : MachineRelProp s (fragAnonRange addr size) := machineRelProp_mono hrel ⟨bf, rfl⟩
  apply allAnon_of_pointwise
  intro i hi
  let a := addr + BitVec.ofNat 64 i
  have hsub : (a - addr).toNat = i := by
    have hd : a - addr = BitVec.ofNat 64 i := by
      dsimp only [a]; rw [BitVec.add_comm addr, BitVec.add_sub_cancel]
    rw [hd, BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega)]
  have hlt : (a - addr).toNat < size := by omega
  have hfan : (fragAnonRange addr size).anonMem a = some (Iris.toAgree ⟨true⟩) := by
    simp only [MachineFragFor.anonMem, fragAnonRange, hsize64, hlt, ↓reduceIte]
  have hmp : (s.mem.perm a).mapped = true := pointwise_of_allPerm hall_mp hi
  exact (hr_an.2.2.2.2.1 a _ hfan).2 hmp

/-- `SYS_madvise` (`233`) with `MADV_WIPEONFORK` (`18`) on an owned anonymous mapped region
    `RawMunmapRegion f rb.x0 size refund ∗ fragAnonRange rb.x0 size`: returns `0` and preserves
    `ownFrag f`, `fragAnonRange rb.x0 size`, and `physMemAvail`. -/
theorem step_sys_madvise_wipeonfork_raw {pc : BitVec 64} {rb : MachineRegs}
    {f : MachineFrag} {refund : Nat}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MADVISE)
    (hadv : rb.x2 = MADV_WIPEONFORK)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hreg : RawMunmapRegion f rb.x0 (pageAlignUp rb.x1.toNat) refund) :
    let size := pageAlignUp rb.x1.toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag f ∗ ownFrag (fragAnonRange rb.x0 size))
      iprop(ownFrag (fragRegs { rb with x0 := 0#64 }) ∗ ownFrag f ∗
            ownFrag (fragAnonRange rb.x0 size)) := by
  intro size
  refine rawStepAt4_of_frag (b := fragRegs rb ⊙ f ⊙ fragAnonRange rb.x0 size)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := f ⊙ fragAnonRange rb.x0 size) hrel_b
  obtain ⟨hsize64, _⟩ := rawMunmapRegion_bounds hreg
  obtain ⟨_, _, hall_nf, hall_mp, _, _, _, _⟩ :=
    rawMunmapRegion_sound (bf := fragRegs rb ⊙ fragAnonRange rb.x0 size) hreg
      (rel_perm (by ac_rfl) hrel_b)
  have hall_an : s.mem.allAnon rb.x0 size = true :=
    allAnon_of_fragAnonRange (bf := fragRegs rb ⊙ f) hsize64 hall_mp (rel_perm (by ac_rfl) hrel_b)
  let sOut := (s.writeReg64 Reg.x0 0#64).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execMadvise s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execMadvise s
      rw [readReg64_x8 hrb, hnr]; rfl
    obtain ⟨hunt, heinval_f, hlen_beq, hlim48_f⟩ :=
      madvise_guards_of_le_userVaLimit hpg hlen_pos hlim
    have hse : (MADV_WIPEONFORK.truncate 32).signExtend 64 = MADV_WIPEONFORK := by decide
    have hvalid :
        (BitVec.ult MADV_WIPEONFORK 5#64 ||
         (!BitVec.ult MADV_WIPEONFORK 8#64 && BitVec.ult MADV_WIPEONFORK 26#64) ||
         (!BitVec.ult MADV_WIPEONFORK 100#64 && BitVec.ult MADV_WIPEONFORK 104#64)) = true := by decide
    have hadv_ok :
        (MADV_WIPEONFORK != MADV_DONTNEED && MADV_WIPEONFORK != MADV_FREE &&
         MADV_WIPEONFORK != MADV_WIPEONFORK &&
         !(MADV_WIPEONFORK == MADV_NORMAL || MADV_WIPEONFORK == MADV_RANDOM ||
           MADV_WIPEONFORK == MADV_SEQUENTIAL || MADV_WIPEONFORK == MADV_WILLNEED ||
           MADV_WIPEONFORK == MADV_HUGEPAGE || MADV_WIPEONFORK == MADV_NOHUGEPAGE ||
           MADV_WIPEONFORK == MADV_DONTDUMP || MADV_WIPEONFORK == MADV_DODUMP ||
           MADV_WIPEONFORK == MADV_KEEPONFORK)) = false := by decide
    have hne_dn : (MADV_WIPEONFORK == MADV_DONTNEED) = false := by decide
    have hne_fr : (MADV_WIPEONFORK == MADV_FREE) = false := by decide
    have hwf_eq : (MADV_WIPEONFORK == MADV_WIPEONFORK) = true := by decide
    rw [hd]; unfold execMadvise
    rw [readReg64_x0 hrb, readReg64_x1 hrb, readReg32_x2_madv hrb, hadv]
    dsimp only [sOut, size] at hall_an ⊢
    rw [hunt, hse]
    simp only [hvalid, hadv_ok, heinval_f, hlen_beq, hlim48_f, hall_nf, hall_mp, hall_an,
      hne_dn, hne_fr, hwf_eq,
      Bool.not_true, Bool.and_false, Bool.or_false, Bool.false_eq_true, ↓reduceIte]
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a _; rw [hstd]; rfl
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  rw [heval]
  refine ⟨hrun, by dsimp only [sOut]; simp [CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := 0#64 } ⊙ f ⊙ fragAnonRange rb.x0 size,
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  rw [show (fragRegs { rb with x0 := 0#64 } ⊙ f ⊙ fragAnonRange rb.x0 size) ⊙ bf =
      fragRegs { rb with x0 := 0#64 } ⊙ (f ⊙ fragAnonRange rb.x0 size ⊙ bf) by ac_rfl]
  refine upd_regs (rel_perm (by ac_rfl) hrel) ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
  dsimp only [sOut]
  rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
  change { MachineRegs.ofState s with x0 := 0#64 } = _
  rw [hrb]

private theorem machineRelProp_setMem_zeroNonFrozen_rw {f bf : MachineFrag} {s : State}
    {addr : BitVec 64} {size : Nat}
    (hr : RawMunmapRegion f addr size size)
    (hrel : MachineRelProp s (f ⊙ fragAnonRange addr size ⊙ bf)) :
    s.mem.allPerm (fun p => !p.frozen) addr size = true ∧
    s.mem.allPerm (·.mapped) addr size = true ∧
    s.mem.allAnon addr size = true ∧
    MachineRelProp (s.setMem (s.mem.zeroNonFrozen addr size))
      (fragPtsTo addr (.own 1) (List.replicate size 0#8) ⊙ fragAnonRange addr size ⊙ bf) := by
  obtain ⟨hsize64, _⟩ := rawMunmapRegion_bounds hr
  obtain ⟨_, _, hall_nf, hall_mp, hcnt, _, _, _⟩ :=
    rawMunmapRegion_sound (bf := fragAnonRange addr size ⊙ bf) hr hrel
  have hall_an : s.mem.allAnon addr size = true :=
    allAnon_of_fragAnonRange (bf := f ⊙ bf) hsize64 hall_mp (rel_perm (by ac_rfl) hrel)
  obtain ⟨g, hg, _, hrel_g⟩ :=
    isExclDataFrag_of_rawMunmapRegion (bf := fragAnonRange addr size ⊙ bf) hr hrel
  refine ⟨hall_nf, hall_mp, hall_an, ?_⟩
  rcases hrel_g with ⟨hr_regs, hr_tp, hr_data, hr_code, hr_anon, hr_brk, hr_phys,
                      hr_fds, hr_fdc, hr_in, hr_out, hr_err, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl,
                      hr_oracle, hr_oracleIdx, hr_sm, hr_sp⟩
  let m' := s.mem.zeroNonFrozen addr size
  let bs : List (BitVec 8) := List.replicate size 0#8
  have hbs64 : bs.length ≤ 2 ^ 64 := by simp [bs, hsize64]
  have hperm_rw_in : ∀ a : BitVec 64, (a - addr).toNat < size → s.mem.perm a = some Perm.rw := by
    intro a hidx
    have ha_eq : addr + BitVec.ofNat 64 (a - addr).toNat = a := by
      have h1 : BitVec.ofNat 64 (a - addr).toNat = a - addr :=
        (BitVec.ofNat_toNat 64 (a - addr)).trans (BitVec.setWidth_eq _)
      rw [h1, BitVec.add_comm addr, BitVec.sub_add_cancel]
    have hbeq := pointwise_of_countPerm_eq_len (p := (· == some Perm.rw)) hcnt hidx
    rw [ha_eq] at hbeq
    exact eq_of_beq hbeq
  refine ⟨by simpa [hg.hregs, fragPtsTo, opt_none_op] using hr_regs,
          by simpa [CpuState.setMem, hg.htp, fragPtsTo, opt_none_op] using hr_tp,
          ?_,
          by
            have hcode_bf : ∀ a ag, (fragAnonRange addr size ⊙ bf).codeMem a = some ag →
                ∃ b : BitVec 8, ag = Iris.toAgree ⟨b⟩ ∧
                  s.mem.perm a = some Perm.rx ∧ s.mem.isLazyFree a = false ∧ s.mem.read8 a = b := by
              intro a ag hc
              exact hr_code a ag (by simpa [hg.hcode, dfun_none_op] using hc)
            intro a ag hc
            exact codeMem_rel_of_preserves_frozen
              (zeroNonFrozen_preserves_frozen s.mem addr size) hcode_bf a ag
              (by simpa [fragPtsTo, dfun_none_op] using hc),
          ?_,
          by simpa [CpuState.setMem, CpuState.brkStart, CpuState.brk, hg.hbrk, fragPtsTo, opt_none_op] using hr_brk,
          by simpa [CpuState.setMem, CpuState.physMemAvail, hg.hphys, fragPtsTo, natAdd_zero_op] using hr_phys,
          by intro fd x hc; exact hr_fds fd x (by simpa [hg.hfds, fragPtsTo, dfun_none_op] using hc),
          by simpa [CpuState.setMem, CpuState.fs, hg.hfdc, fragPtsTo, natAdd_zero_op] using hr_fdc,
          by simpa [CpuState.setMem, CpuState.fs, hg.hin, fragPtsTo, opt_none_op] using hr_in,
          by simpa [CpuState.setMem, CpuState.trace, hg.hout, fragPtsTo, opt_none_op] using hr_out,
          by simpa [CpuState.setMem, CpuState.trace, hg.herr, fragPtsTo, opt_none_op] using hr_err,
          by simpa [CpuState.setMem, CpuState.fs, hg.hfs, fragPtsTo, opt_none_op] using hr_fs,
          ?_,
          by simpa [CpuState.setMem, CpuState.sigActions, hg.hsa, fragPtsTo, opt_none_op] using hr_sa,
          by simpa [CpuState.setMem, CpuState.sigAltStack, hg.hsas, fragPtsTo, opt_none_op] using hr_sas,
          by intro k hk; exact hr_excl k (by simpa [hg.hexcl, fragPtsTo, exclBound_none_op] using hk),
          by simpa [CpuState.setMem, CpuState.oracle, hg.horacle, fragPtsTo, opt_none_op] using hr_oracle,
          by simpa [CpuState.setMem, CpuState.oracleIdx, hg.horacleIdx, fragPtsTo, opt_none_op] using hr_oracleIdx,
          by simpa [CpuState.setMem, CpuState.sigMask, hg.hsm, fragPtsTo, opt_none_op] using hr_sm,
          by simpa [CpuState.setMem, CpuState.sigPending, hg.hsp, fragPtsTo, opt_none_op] using hr_sp⟩
  · -- `dataMem`
    intro a c hc
    change (fragPtsTo addr (.own 1) bs).dataMem a •
      ((fragAnonRange addr size).dataMem a • bf.dataMem a) = some c at hc
    have han_d : (fragAnonRange addr size).dataMem a = none := rfl
    rw [han_d, opt_none_op] at hc
    by_cases hidx : (a - addr).toNat < bs.length
    · have hidx_sz : (a - addr).toNat < size := by simpa [bs] using hidx
      obtain ⟨tag, hga⟩ := hg.hdata_in a hidx_sz
      have hcell : ∀ c0,
          Iris.CMRA.op (some (.inl (.excl (DiscreteVal.mk tag)) : DataCellUR)) (bf.dataMem a) = some c0 →
            DataCellRel s.mem a c0 := by
        intro c0 hc0
        apply hr_data a c0
        change g.dataMem a • ((fragAnonRange addr size).dataMem a • bf.dataMem a) = some c0
        rw [hga, han_d, opt_none_op]; exact hc0
      have hbfa : bf.dataMem a = none := by
        cases tag with
        | uninit => exact (dataCellRel_op_uninit_frame_none hcell).1
        | protNone => exact (dataCellRel_op_protNone_frame_none hcell).1
        | lazyFree => exact (dataCellRel_op_lazyFree_frame_none hcell).1
      have hfp : (fragPtsTo addr (.own 1) bs).dataMem a =
          some (.inr (.own 1, Iris.toAgree (DiscreteVal.mk (bs[(a - addr).toNat]'hidx)))) := by
        simp only [fragPtsTo, hbs64, hidx, ↓reduceIte, ↓reduceDIte]
      rw [hfp, hbfa] at hc
      injection hc with hc_eq; subst hc_eq
      have hperm_a := hperm_rw_in a hidx_sz
      have hmp : (s.mem.perm a).mapped = true := by rw [hperm_a]; rfl
      have hnf : (s.mem.perm a).frozen = false := by rw [hperm_a]; rfl
      have hm'_cell : m'.cells a =
          some (some (Perm.rw, ({ lazyFree := false, anon := s.mem.isAnon a } : LinuxVmMeta)), 0#8) := by
        change (if (a - addr).toNat < size && (s.mem.perm a).mapped && !(s.mem.perm a).frozen then
          some ((s.mem.perm a).map (fun p => (p, ({ lazyFree := false, anon := s.mem.isAnon a } : LinuxVmMeta))), 0#8)
          else s.mem.cells a) = _
        rw [hmp, hnf, hperm_a]
        simp only [hidx_sz, decide_true, Bool.not_false, Bool.and_self, ↓reduceIte, Option.map]
      have hbs_get : bs[(a - addr).toNat]'hidx = 0#8 := by simp [bs]
      refine ⟨Iris.DFrac.valid_own_one, bs[(a - addr).toNat]'hidx, rfl, ?_, ?_, ?_⟩
      · show m'.isLazyFree a = false; simp [Mem.isLazyFree, hm'_cell]
      · show m'.read8 a = bs[(a - addr).toNat]'hidx
        rw [show m'.read8 a = 0#8 by simp [Mem.read8, hm'_cell], hbs_get]
      · show m'.perm a = some Perm.rw; simp [Mem.perm, hm'_cell]
    · have hidx_sz : ¬ (a - addr).toNat < size := by simpa [bs] using hidx
      have hga := hg.hdata_out a hidx_sz
      have hfp : (fragPtsTo addr (.own 1) bs).dataMem a = none := by
        simp only [fragPtsTo, hbs64, hidx, ↓reduceIte, ↓reduceDIte]
      rw [hfp, opt_none_op] at hc
      have hdc : DataCellRel s.mem a c := by
        apply hr_data a c
        change g.dataMem a • ((fragAnonRange addr size).dataMem a • bf.dataMem a) = some c
        rw [hga, han_d, opt_none_op, opt_none_op]; exact hc
      have hm'_cell : m'.cells a = s.mem.cells a := by
        change (if (a - addr).toNat < size && (s.mem.perm a).mapped && !(s.mem.perm a).frozen then
          _ else s.mem.cells a) = _
        simp only [hidx_sz, decide_false, Bool.false_and, Bool.false_eq_true, ↓reduceIte]
      exact dataCellRel_congr_cells hm'_cell hdc
  · -- `anonMem`
    intro a ag hc
    have h2 : (g ⊙ fragAnonRange addr size ⊙ bf).anonMem a = some ag := by
      simpa [hg.hanon, fragPtsTo, dfun_none_op] using hc
    obtain ⟨hag, han⟩ := hr_anon a ag h2
    refine ⟨hag, fun hmp => ?_⟩
    dsimp only [CpuState.setMem] at hmp ⊢
    by_cases hcond : ((a - addr).toNat < size && (s.mem.perm a).mapped && !(s.mem.perm a).frozen) = true
    · have hmp0 : (s.mem.perm a).mapped = true :=
        (Bool.and_eq_true _ _).mp ((Bool.and_eq_true _ _).mp hcond).1 |>.2
      obtain ⟨p0, hp0⟩ : ∃ p0, s.mem.perm a = some p0 := Option.isSome_iff_exists.mp hmp0
      have hm'_cell : m'.cells a =
          some (some (p0, ({ lazyFree := false, anon := s.mem.isAnon a } : LinuxVmMeta)), 0#8) := by
        change (if (a - addr).toNat < size && (s.mem.perm a).mapped && !(s.mem.perm a).frozen then
          some ((s.mem.perm a).map (fun p => (p, ({ lazyFree := false, anon := s.mem.isAnon a } : LinuxVmMeta))), 0#8)
          else s.mem.cells a) = _
        rw [hcond, hp0]; rfl
      dsimp only [m'] at hm'_cell
      simpa [Mem.isAnon, hm'_cell] using han hmp0
    · have hm'_cell : m'.cells a = s.mem.cells a := by
        change (if (a - addr).toNat < size && (s.mem.perm a).mapped && !(s.mem.perm a).frozen then
          _ else s.mem.cells a) = _
        split
        · next htrue => exact absurd htrue hcond
        · rfl
      dsimp only [m'] at hm'_cell
      have hmp0 : (s.mem.perm a).mapped = true := by simpa [Mem.perm, hm'_cell] using hmp
      simpa [Mem.isAnon, hm'_cell] using han hmp0
  · -- `vaSlots`
    have hin_va : (g ⊙ fragAnonRange addr size ⊙ bf).vaSlots = bf.vaSlots := by
      simp [hg.hvas, fragAnonRange, vaAccount_zero_op]
    have hout_va : (fragPtsTo addr (.own 1) bs ⊙ fragAnonRange addr size ⊙ bf).vaSlots = bf.vaSlots := by
      simp [fragPtsTo, fragAnonRange, vaAccount_zero_op]
    rw [hin_va] at hr_vas
    rw [hout_va]
    refine vaSlotsRel_mono_mem hr_vas fun a hp0 => ?_
    have hmp_f : (s.mem.perm a).mapped = false := by rw [hp0]; rfl
    have hm'_cell : m'.cells a = s.mem.cells a := by
      change (if (a - addr).toNat < size && (s.mem.perm a).mapped && !(s.mem.perm a).frozen then
        _ else s.mem.cells a) = _
      simp only [hmp_f, Bool.and_false, Bool.false_and, Bool.false_eq_true, ↓reduceIte]
    dsimp only [m'] at hm'_cell
    simpa [CpuState.setMem, Mem.perm, hm'_cell] using hp0

/-- `SYS_madvise` (`233`) with `MADV_DONTNEED` (`4`) on an owned RW anonymous region
    `RawMunmapRegion f rb.x0 size size ∗ fragAnonRange rb.x0 size`: synchronously zero-fills
    `[rb.x0, rb.x0 + size)` to `fragPtsTo rb.x0 (.own 1) (List.replicate size 0#8)` (clearing any
    prior `lazyFree` state), preserves `fragAnonRange rb.x0 size` and `physMemAvail`, and returns `0`. -/
theorem step_sys_madvise_dontneed_raw {pc : BitVec 64} {rb : MachineRegs}
    {f : MachineFrag}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MADVISE)
    (hadv : rb.x2 = MADV_DONTNEED)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hreg : RawMunmapRegion f rb.x0 (pageAlignUp rb.x1.toNat) (pageAlignUp rb.x1.toNat)) :
    let size := pageAlignUp rb.x1.toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag f ∗ ownFrag (fragAnonRange rb.x0 size))
      iprop(ownFrag (fragRegs { rb with x0 := 0#64 }) ∗
            ownFrag (fragPtsTo rb.x0 (.own 1) (List.replicate size 0#8)) ∗
            ownFrag (fragAnonRange rb.x0 size)) := by
  intro size
  refine rawStepAt4_of_frag (b := fragRegs rb ⊙ f ⊙ fragAnonRange rb.x0 size)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := f ⊙ fragAnonRange rb.x0 size) hrel_b
  obtain ⟨hall_nf, hall_mp, hall_an, _⟩ :=
    machineRelProp_setMem_zeroNonFrozen_rw (bf := fragRegs rb) hreg (rel_perm (by ac_rfl) hrel_b)
  let m' := s.mem.zeroNonFrozen rb.x0 size
  let sOut := ((s.setMem m').writeReg64 Reg.x0 0#64).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execMadvise s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execMadvise s
      rw [readReg64_x8 hrb, hnr]; rfl
    obtain ⟨hunt, heinval_f, hlen_beq, hlim48_f⟩ :=
      madvise_guards_of_le_userVaLimit hpg hlen_pos hlim
    have hse : (MADV_DONTNEED.truncate 32).signExtend 64 = MADV_DONTNEED := by decide
    have hvalid :
        (BitVec.ult MADV_DONTNEED 5#64 ||
         (!BitVec.ult MADV_DONTNEED 8#64 && BitVec.ult MADV_DONTNEED 26#64) ||
         (!BitVec.ult MADV_DONTNEED 100#64 && BitVec.ult MADV_DONTNEED 104#64)) = true := by decide
    have hdn_eq : (MADV_DONTNEED == MADV_DONTNEED) = true := by decide
    have hne_wf : (MADV_DONTNEED == MADV_WIPEONFORK) = false := by decide
    rw [hd]; unfold execMadvise
    rw [readReg64_x0 hrb, readReg64_x1 hrb, readReg32_x2_madv hrb, hadv]
    dsimp only [sOut, m', size]
    rw [hunt, hse]
    have hadv_ok :
        (MADV_DONTNEED != MADV_DONTNEED && MADV_DONTNEED != MADV_FREE &&
         MADV_DONTNEED != MADV_WIPEONFORK &&
         !(MADV_DONTNEED == MADV_NORMAL || MADV_DONTNEED == MADV_RANDOM ||
           MADV_DONTNEED == MADV_SEQUENTIAL || MADV_DONTNEED == MADV_WILLNEED ||
           MADV_DONTNEED == MADV_HUGEPAGE || MADV_DONTNEED == MADV_NOHUGEPAGE ||
           MADV_DONTNEED == MADV_DONTDUMP || MADV_DONTNEED == MADV_DODUMP ||
           MADV_DONTNEED == MADV_KEEPONFORK)) = false := by decide
    simp only [hvalid, hadv_ok, heinval_f, hlen_beq, hlim48_f, hall_nf, hall_mp, hall_an,
      hdn_eq, hne_wf, Bool.not_true, Bool.and_false, Bool.false_eq_true, ↓reduceIte]
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a hfr; rw [hstd]; exact zeroNonFrozen_preserves_frozen s.mem rb.x0 size a hfr
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  rw [heval]
  refine ⟨hrun, by dsimp only [sOut]; simp [CpuState.setMem, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := 0#64 } ⊙
      fragPtsTo rb.x0 (.own 1) (List.replicate size 0#8) ⊙ fragAnonRange rb.x0 size,
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  obtain ⟨_, _, _, hr1⟩ :=
    machineRelProp_setMem_zeroNonFrozen_rw (bf := fragRegs rb ⊙ bf) hreg (rel_perm (by ac_rfl) hrel)
  rw [show (fragRegs { rb with x0 := 0#64 } ⊙
        fragPtsTo rb.x0 (.own 1) (List.replicate size 0#8) ⊙ fragAnonRange rb.x0 size) ⊙ bf =
      fragRegs { rb with x0 := 0#64 } ⊙
        (fragPtsTo rb.x0 (.own 1) (List.replicate size 0#8) ⊙ fragAnonRange rb.x0 size ⊙ bf) by ac_rfl]
  refine upd_regs (rel_perm (by ac_rfl) hr1) ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
  dsimp only [sOut]
  rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
  change { MachineRegs.ofState s with x0 := 0#64 } = _
  rw [hrb]

private theorem machineRelProp_setMem_madvFreeNonFrozen_rw {f bf : MachineFrag} {s : State}
    {addr : BitVec 64} {size : Nat}
    (hr : RawMunmapRegion f addr size size)
    (hrel : MachineRelProp s (f ⊙ fragAnonRange addr size ⊙ bf)) :
    s.mem.allPerm (fun p => !p.frozen) addr size = true ∧
    s.mem.allPerm (·.mapped) addr size = true ∧
    s.mem.allAnon addr size = true ∧
    MachineRelProp (s.setMem (s.mem.madvFreeNonFrozen addr size))
      (fragLazyFree addr size ⊙ fragAnonRange addr size ⊙ bf) := by
  obtain ⟨hsize64, _⟩ := rawMunmapRegion_bounds hr
  obtain ⟨_, _, hall_nf, hall_mp, hcnt, _, _, _⟩ :=
    rawMunmapRegion_sound (bf := fragAnonRange addr size ⊙ bf) hr hrel
  have hall_an : s.mem.allAnon addr size = true :=
    allAnon_of_fragAnonRange (bf := f ⊙ bf) hsize64 hall_mp (rel_perm (by ac_rfl) hrel)
  obtain ⟨g, hg, _, hrel_g⟩ :=
    isExclDataFrag_of_rawMunmapRegion (bf := fragAnonRange addr size ⊙ bf) hr hrel
  refine ⟨hall_nf, hall_mp, hall_an, ?_⟩
  rcases hrel_g with ⟨hr_regs, hr_tp, hr_data, hr_code, hr_anon, hr_brk, hr_phys,
                      hr_fds, hr_fdc, hr_in, hr_out, hr_err, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl,
                      hr_oracle, hr_oracleIdx, hr_sm, hr_sp⟩
  let m' := s.mem.madvFreeNonFrozen addr size
  have hperm_rw_in : ∀ a : BitVec 64, (a - addr).toNat < size → s.mem.perm a = some Perm.rw := by
    intro a hidx
    have ha_eq : addr + BitVec.ofNat 64 (a - addr).toNat = a := by
      have h1 : BitVec.ofNat 64 (a - addr).toNat = a - addr :=
        (BitVec.ofNat_toNat 64 (a - addr)).trans (BitVec.setWidth_eq _)
      rw [h1, BitVec.add_comm addr, BitVec.sub_add_cancel]
    have hbeq := pointwise_of_countPerm_eq_len (p := (· == some Perm.rw)) hcnt hidx
    rw [ha_eq] at hbeq
    exact eq_of_beq hbeq
  refine ⟨by simpa [hg.hregs, fragLazyFree, opt_none_op] using hr_regs,
          by simpa [CpuState.setMem, hg.htp, fragLazyFree, opt_none_op] using hr_tp,
          ?_,
          by
            have hcode_bf : ∀ a ag, (fragAnonRange addr size ⊙ bf).codeMem a = some ag →
                ∃ b : BitVec 8, ag = Iris.toAgree ⟨b⟩ ∧
                  s.mem.perm a = some Perm.rx ∧ s.mem.isLazyFree a = false ∧ s.mem.read8 a = b := by
              intro a ag hc
              exact hr_code a ag (by simpa [hg.hcode, dfun_none_op] using hc)
            intro a ag hc
            exact codeMem_rel_of_preserves_frozen
              (madvFreeNonFrozen_preserves_frozen s.mem addr size) hcode_bf a ag
              (by simpa [fragLazyFree, dfun_none_op] using hc),
          ?_,
          by simpa [CpuState.setMem, CpuState.brkStart, CpuState.brk, hg.hbrk, fragLazyFree, opt_none_op] using hr_brk,
          by simpa [CpuState.setMem, CpuState.physMemAvail, hg.hphys, fragLazyFree, natAdd_zero_op] using hr_phys,
          by intro fd x hc; exact hr_fds fd x (by simpa [hg.hfds, fragLazyFree, dfun_none_op] using hc),
          by simpa [CpuState.setMem, CpuState.fs, hg.hfdc, fragLazyFree, natAdd_zero_op] using hr_fdc,
          by simpa [CpuState.setMem, CpuState.fs, hg.hin, fragLazyFree, opt_none_op] using hr_in,
          by simpa [CpuState.setMem, CpuState.trace, hg.hout, fragLazyFree, opt_none_op] using hr_out,
          by simpa [CpuState.setMem, CpuState.trace, hg.herr, fragLazyFree, opt_none_op] using hr_err,
          by simpa [CpuState.setMem, CpuState.fs, hg.hfs, fragLazyFree, opt_none_op] using hr_fs,
          ?_,
          by simpa [CpuState.setMem, CpuState.sigActions, hg.hsa, fragLazyFree, opt_none_op] using hr_sa,
          by simpa [CpuState.setMem, CpuState.sigAltStack, hg.hsas, fragLazyFree, opt_none_op] using hr_sas,
          by intro k hk; exact hr_excl k (by simpa [hg.hexcl, fragLazyFree, exclBound_none_op] using hk),
          by simpa [CpuState.setMem, CpuState.oracle, hg.horacle, fragLazyFree, opt_none_op] using hr_oracle,
          by simpa [CpuState.setMem, CpuState.oracleIdx, hg.horacleIdx, fragLazyFree, opt_none_op] using hr_oracleIdx,
          by simpa [CpuState.setMem, CpuState.sigMask, hg.hsm, fragLazyFree, opt_none_op] using hr_sm,
          by simpa [CpuState.setMem, CpuState.sigPending, hg.hsp, fragLazyFree, opt_none_op] using hr_sp⟩
  · -- `dataMem`
    intro a c hc
    change (fragLazyFree addr size).dataMem a •
      ((fragAnonRange addr size).dataMem a • bf.dataMem a) = some c at hc
    have han_d : (fragAnonRange addr size).dataMem a = none := rfl
    rw [han_d, opt_none_op] at hc
    by_cases hidx : (a - addr).toNat < size
    · obtain ⟨tag, hga⟩ := hg.hdata_in a hidx
      have hcell : ∀ c0,
          Iris.CMRA.op (some (.inl (.excl (DiscreteVal.mk tag)) : DataCellUR)) (bf.dataMem a) = some c0 →
            DataCellRel s.mem a c0 := by
        intro c0 hc0
        apply hr_data a c0
        change g.dataMem a • ((fragAnonRange addr size).dataMem a • bf.dataMem a) = some c0
        rw [hga, han_d, opt_none_op]; exact hc0
      have hbfa : bf.dataMem a = none := by
        cases tag with
        | uninit => exact (dataCellRel_op_uninit_frame_none hcell).1
        | protNone => exact (dataCellRel_op_protNone_frame_none hcell).1
        | lazyFree => exact (dataCellRel_op_lazyFree_frame_none hcell).1
      have hfl : (fragLazyFree addr size).dataMem a = some (.inl (.excl ⟨.lazyFree⟩)) := by
        simp only [fragLazyFree, hsize64, hidx, ↓reduceIte]
      rw [hfl, hbfa] at hc
      injection hc with hc_eq; subst hc_eq
      have hperm_a := hperm_rw_in a hidx
      have hmp : (s.mem.perm a).mapped = true := by rw [hperm_a]; rfl
      have hnf : (s.mem.perm a).frozen = false := by rw [hperm_a]; rfl
      have hm'_cell : m'.cells a =
          some (some (Perm.rw, ({ lazyFree := true, anon := s.mem.isAnon a } : LinuxVmMeta)), s.mem.read8 a) := by
        change (if (a - addr).toNat < size && (s.mem.perm a).mapped && !(s.mem.perm a).frozen then
          some ((s.mem.perm a).map (fun p => (p, ({ lazyFree := true, anon := s.mem.isAnon a } : LinuxVmMeta))), s.mem.read8 a)
          else s.mem.cells a) = _
        rw [hmp, hnf, hperm_a]
        simp only [hidx, decide_true, Bool.not_false, Bool.and_self, ↓reduceIte, Option.map]
      show m'.perm a = some Perm.rw
      simp [Mem.perm, hm'_cell]
    · have hga := hg.hdata_out a hidx
      have hfl : (fragLazyFree addr size).dataMem a = none := by
        simp only [fragLazyFree, hsize64, hidx, ↓reduceIte]
      rw [hfl, opt_none_op] at hc
      have hdc : DataCellRel s.mem a c := by
        apply hr_data a c
        change g.dataMem a • ((fragAnonRange addr size).dataMem a • bf.dataMem a) = some c
        rw [hga, han_d, opt_none_op, opt_none_op]; exact hc
      have hm'_cell : m'.cells a = s.mem.cells a := by
        change (if (a - addr).toNat < size && (s.mem.perm a).mapped && !(s.mem.perm a).frozen then
          _ else s.mem.cells a) = _
        simp only [hidx, decide_false, Bool.false_and, Bool.false_eq_true, ↓reduceIte]
      exact dataCellRel_congr_cells hm'_cell hdc
  · -- `anonMem`
    intro a ag hc
    have h2 : (g ⊙ fragAnonRange addr size ⊙ bf).anonMem a = some ag := by
      simpa [hg.hanon, fragLazyFree, dfun_none_op] using hc
    obtain ⟨hag, han⟩ := hr_anon a ag h2
    refine ⟨hag, fun hmp => ?_⟩
    dsimp only [CpuState.setMem] at hmp ⊢
    by_cases hcond : ((a - addr).toNat < size && (s.mem.perm a).mapped && !(s.mem.perm a).frozen) = true
    · have hmp0 : (s.mem.perm a).mapped = true :=
        (Bool.and_eq_true _ _).mp ((Bool.and_eq_true _ _).mp hcond).1 |>.2
      obtain ⟨p0, hp0⟩ : ∃ p0, s.mem.perm a = some p0 := Option.isSome_iff_exists.mp hmp0
      have hm'_cell : m'.cells a =
          some (some (p0, ({ lazyFree := true, anon := s.mem.isAnon a } : LinuxVmMeta)), s.mem.read8 a) := by
        change (if (a - addr).toNat < size && (s.mem.perm a).mapped && !(s.mem.perm a).frozen then
          some ((s.mem.perm a).map (fun p => (p, ({ lazyFree := true, anon := s.mem.isAnon a } : LinuxVmMeta))), s.mem.read8 a)
          else s.mem.cells a) = _
        rw [hcond, hp0]; rfl
      dsimp only [m'] at hm'_cell
      simpa [Mem.isAnon, hm'_cell] using han hmp0
    · have hm'_cell : m'.cells a = s.mem.cells a := by
        change (if (a - addr).toNat < size && (s.mem.perm a).mapped && !(s.mem.perm a).frozen then
          _ else s.mem.cells a) = _
        split
        · next htrue => exact absurd htrue hcond
        · rfl
      dsimp only [m'] at hm'_cell
      have hmp0 : (s.mem.perm a).mapped = true := by simpa [Mem.perm, hm'_cell] using hmp
      simpa [Mem.isAnon, hm'_cell] using han hmp0
  · -- `vaSlots`
    have hin_va : (g ⊙ fragAnonRange addr size ⊙ bf).vaSlots = bf.vaSlots := by
      simp [hg.hvas, fragAnonRange, vaAccount_zero_op]
    have hout_va : (fragLazyFree addr size ⊙ fragAnonRange addr size ⊙ bf).vaSlots = bf.vaSlots := by
      simp [fragLazyFree, fragAnonRange, vaAccount_zero_op]
    rw [hin_va] at hr_vas
    rw [hout_va]
    refine vaSlotsRel_mono_mem hr_vas fun a hp0 => ?_
    have hmp_f : (s.mem.perm a).mapped = false := by rw [hp0]; rfl
    have hm'_cell : m'.cells a = s.mem.cells a := by
      change (if (a - addr).toNat < size && (s.mem.perm a).mapped && !(s.mem.perm a).frozen then
        _ else s.mem.cells a) = _
      simp only [hmp_f, Bool.and_false, Bool.false_and, Bool.false_eq_true, ↓reduceIte]
    dsimp only [m'] at hm'_cell
    simpa [CpuState.setMem, Mem.perm, hm'_cell] using hp0

/-- `SYS_madvise` (`233`) with `MADV_FREE` (`8`) on an owned RW anonymous region
    `RawMunmapRegion f rb.x0 size size ∗ fragAnonRange rb.x0 size`: marks `[rb.x0, rb.x0 + size)`
    as `fragLazyFree rb.x0 size` (write-only until dirtied by a store, or reclaimable/re-zeroable
    via `munmap` / `MAP_FIXED` / `MADV_DONTNEED`), preserves `fragAnonRange rb.x0 size` and
    `physMemAvail`, and returns `0`. -/
theorem step_sys_madvise_free_raw {pc : BitVec 64} {rb : MachineRegs}
    {f : MachineFrag}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MADVISE)
    (hadv : rb.x2 = MADV_FREE)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hreg : RawMunmapRegion f rb.x0 (pageAlignUp rb.x1.toNat) (pageAlignUp rb.x1.toNat)) :
    let size := pageAlignUp rb.x1.toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag f ∗ ownFrag (fragAnonRange rb.x0 size))
      iprop(ownFrag (fragRegs { rb with x0 := 0#64 }) ∗
            ownFrag (fragLazyFree rb.x0 size) ∗
            ownFrag (fragAnonRange rb.x0 size)) := by
  intro size
  refine rawStepAt4_of_frag (b := fragRegs rb ⊙ f ⊙ fragAnonRange rb.x0 size)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := f ⊙ fragAnonRange rb.x0 size) hrel_b
  obtain ⟨hall_nf, hall_mp, hall_an, _⟩ :=
    machineRelProp_setMem_madvFreeNonFrozen_rw (bf := fragRegs rb) hreg (rel_perm (by ac_rfl) hrel_b)
  let m' := s.mem.madvFreeNonFrozen rb.x0 size
  let sOut := ((s.setMem m').writeReg64 Reg.x0 0#64).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execMadvise s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execMadvise s
      rw [readReg64_x8 hrb, hnr]; rfl
    obtain ⟨hunt, heinval_f, hlen_beq, hlim48_f⟩ :=
      madvise_guards_of_le_userVaLimit hpg hlen_pos hlim
    have hse : (MADV_FREE.truncate 32).signExtend 64 = MADV_FREE := by decide
    have hvalid :
        (BitVec.ult MADV_FREE 5#64 ||
         (!BitVec.ult MADV_FREE 8#64 && BitVec.ult MADV_FREE 26#64) ||
         (!BitVec.ult MADV_FREE 100#64 && BitVec.ult MADV_FREE 104#64)) = true := by decide
    have hfr_eq : (MADV_FREE == MADV_FREE) = true := by decide
    have hne_wf : (MADV_FREE == MADV_WIPEONFORK) = false := by decide
    rw [hd]; unfold execMadvise
    rw [readReg64_x0 hrb, readReg64_x1 hrb, readReg32_x2_madv hrb, hadv]
    dsimp only [sOut, m', size]
    rw [hunt, hse]
    have hadv_ok :
        (MADV_FREE != MADV_DONTNEED && MADV_FREE != MADV_FREE &&
         MADV_FREE != MADV_WIPEONFORK &&
         !(MADV_FREE == MADV_NORMAL || MADV_FREE == MADV_RANDOM ||
           MADV_FREE == MADV_SEQUENTIAL || MADV_FREE == MADV_WILLNEED ||
           MADV_FREE == MADV_HUGEPAGE || MADV_FREE == MADV_NOHUGEPAGE ||
           MADV_FREE == MADV_DONTDUMP || MADV_FREE == MADV_DODUMP ||
           MADV_FREE == MADV_KEEPONFORK)) = false := by decide
    have hne_dn : (MADV_FREE == MADV_DONTNEED) = false := by decide
    simp only [hvalid, hadv_ok, heinval_f, hlen_beq, hlim48_f, hall_nf, hall_mp, hall_an,
      hne_dn, hfr_eq, hne_wf, Bool.not_true, Bool.and_false, Bool.false_eq_true, ↓reduceIte]
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a hfr; rw [hstd]; exact madvFreeNonFrozen_preserves_frozen s.mem rb.x0 size a hfr
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  rw [heval]
  refine ⟨hrun, by dsimp only [sOut]; simp [CpuState.setMem, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := 0#64 } ⊙ fragLazyFree rb.x0 size ⊙ fragAnonRange rb.x0 size,
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  obtain ⟨_, _, _, hr1⟩ :=
    machineRelProp_setMem_madvFreeNonFrozen_rw (bf := fragRegs rb ⊙ bf) hreg (rel_perm (by ac_rfl) hrel)
  rw [show (fragRegs { rb with x0 := 0#64 } ⊙ fragLazyFree rb.x0 size ⊙ fragAnonRange rb.x0 size) ⊙ bf =
      fragRegs { rb with x0 := 0#64 } ⊙ (fragLazyFree rb.x0 size ⊙ fragAnonRange rb.x0 size ⊙ bf) by ac_rfl]
  refine upd_regs (rel_perm (by ac_rfl) hr1) ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
  dsimp only [sOut]
  rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
  change { MachineRegs.ofState s with x0 := 0#64 } = _
  rw [hrb]

/-! ## 5. Store Instruction Recovery Across `fragLazyFree` (`MADV_FREE`) -/

theorem canWrite_of_fragLazyFree {s : State} {ea : BitVec 64} {len : Nat} {bf : MachineFrag}
    (hrel : MachineRelProp s (fragLazyFree ea len • bf)) :
    len ≤ 2 ^ 64 ∧ s.mem.canWrite ea len = true := by
  have hr_lf : MachineRelProp s (fragLazyFree ea len) := machineRelProp_mono hrel ⟨bf, rfl⟩
  have hlen : len ≤ 2 ^ 64 :=
    Classical.byContradiction fun hgt => by
      have hc0 : (fragLazyFree ea len).dataMem 0#64 = some .invalid := by
        simp [fragLazyFree, hgt]
      exact hr_lf.2.2.1 0#64 .invalid hc0
  refine ⟨hlen, ?_⟩
  apply allPerm_of_pointwise
  intro i hi
  let a := ea + BitVec.ofNat 64 i
  have hsub : (a - ea).toNat = i := by
    have hd : a - ea = BitVec.ofNat 64 i := by
      dsimp only [a]; rw [BitVec.add_comm ea, BitVec.add_sub_cancel]
    rw [hd, BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega)]
  have hlt : (a - ea).toNat < len := by omega
  have hda : (fragLazyFree ea len).dataMem a = some (.inl (.excl ⟨.lazyFree⟩)) := by
    simp only [fragLazyFree, hlen, hlt, ↓reduceIte]
  have hp : s.mem.perm a = some Perm.rw := hr_lf.2.2.1 a _ hda
  rw [hp]; rfl

theorem machineRelProp_setMem_writeBytes_lazyFree {s : State} {ea : BitVec 64}
    {newBs : List (BitVec 8)} {bf : MachineFrag}
    (hrel : MachineRelProp s (fragLazyFree ea newBs.length • bf)) :
    MachineRelProp (s.setMem (s.mem.writeBytes ea newBs)) (fragPtsTo ea (.own 1) newBs • bf) := by
  obtain ⟨hlen, _⟩ := canWrite_of_fragLazyFree hrel
  rcases hrel with ⟨hr_regs, hr_tpidr, hr_data, hr_code, hr_anon, hr_brk, hr_phys,
                    hr_fds, hr_fdc, hr_stdin, hr_stdout, hr_stderr, hr_fs,
                    hr_vas, hr_sa, hr_sas, hr_excl, hr_oracle, hr_oracleIdx⟩
  let m' := s.mem.writeBytes ea newBs
  have hregs_eq : MachineRegs.ofState (s.setMem m') = MachineRegs.ofState s :=
    MachineRegs.ofState_setMem s m'
  refine ⟨by
            show ExclOptRel (fun rb => MachineRegs.ofState (s.setMem m') = rb) (none • bf.regs)
            simp only [hregs_eq]
            exact hr_regs,
          hr_tpidr, ?_, ?_, ?_, hr_brk, hr_phys, hr_fds, hr_fdc,
          hr_stdin, hr_stdout, hr_stderr, hr_fs, ?_, hr_sa, hr_sas, hr_excl,
          hr_oracle, hr_oracleIdx⟩
  · -- `dataMem`
    intro a c hc
    have hpw := writeBytes_pointwise s.mem ea newBs hlen a
    by_cases hidx : (a - ea).toNat < newBs.length
    · simp only [hidx, ↓reduceDIte] at hpw
      have hfl : (fragLazyFree ea newBs.length).dataMem a = some (.inl (.excl ⟨.lazyFree⟩)) := by
        simp only [fragLazyFree, hlen, hidx, ↓reduceIte]
      have hframe := dataCellRel_op_lazyFree_frame_none (m := s.mem) (a := a) (fc := bf.dataMem a)
        fun c0 hc0 => hr_data a c0 (by
          change (fragLazyFree ea newBs.length).dataMem a • bf.dataMem a = some c0
          rw [hfl]; exact hc0)
      obtain ⟨hbf_none, hperm_rw⟩ := hframe
      have hfp : (fragPtsTo ea (.own 1) newBs).dataMem a =
          some (.inr (.own 1, Iris.toAgree (DiscreteVal.mk (newBs[(a - ea).toNat]'hidx)))) := by
        simp only [fragPtsTo, hlen, hidx, ↓reduceIte, ↓reduceDIte]
      change (fragPtsTo ea (.own 1) newBs).dataMem a • bf.dataMem a = some c at hc
      rw [hfp, hbf_none] at hc
      injection hc with hc_eq; subst hc_eq
      refine ⟨Iris.DFrac.valid_own_one, newBs[(a - ea).toNat]'hidx, rfl, hpw.2, hpw.1, ?_⟩
      show m'.perm a = some Perm.rw
      rw [perm_writeBytes]; exact hperm_rw
    · simp only [hidx, ↓reduceDIte] at hpw
      have hfl : (fragLazyFree ea newBs.length).dataMem a = none := by
        simp only [fragLazyFree, hlen, hidx, ↓reduceIte]
      have hfp : (fragPtsTo ea (.own 1) newBs).dataMem a = none := by
        simp only [fragPtsTo, hlen, hidx, ↓reduceIte, ↓reduceDIte]
      change (fragPtsTo ea (.own 1) newBs).dataMem a • bf.dataMem a = some c at hc
      rw [hfp] at hc
      have hprev : (fragLazyFree ea newBs.length • bf).dataMem a = some c := by
        change (fragLazyFree ea newBs.length).dataMem a • bf.dataMem a = some c
        rw [hfl]; exact hc
      exact dataCellRel_congr_cells hpw (hr_data a c hprev)
  · -- `codeMem`
    intro a ag hc
    obtain ⟨b, hag, hperm_rx, hnlf, hr8⟩ := hr_code a ag hc
    have hpw := writeBytes_pointwise s.mem ea newBs hlen a
    by_cases hidx : (a - ea).toNat < newBs.length
    · exfalso
      have hfl : (fragLazyFree ea newBs.length).dataMem a = some (.inl (.excl ⟨.lazyFree⟩)) := by
        simp only [fragLazyFree, hlen, hidx, ↓reduceIte]
      have hframe := dataCellRel_op_lazyFree_frame_none (m := s.mem) (a := a) (fc := bf.dataMem a)
        fun c0 hc0 => hr_data a c0 (by
          change (fragLazyFree ea newBs.length).dataMem a • bf.dataMem a = some c0
          rw [hfl]; exact hc0)
      rw [hframe.2] at hperm_rx
      cases hperm_rx
    · simp only [hidx, ↓reduceDIte] at hpw
      refine ⟨b, hag, ?_, ?_, ?_⟩
      · show m'.perm a = some Perm.rx; rw [perm_writeBytes]; exact hperm_rx
      · show m'.isLazyFree a = false; simp only [Mem.isLazyFree, m', hpw]; exact hnlf
      · show m'.read8 a = b; simp only [Mem.read8, m', hpw]; exact hr8
  · -- `anonMem`
    intro a ag hc
    obtain ⟨hag, hanon⟩ := hr_anon a ag hc
    refine ⟨hag, fun hmap' => ?_⟩
    have hmap : (s.mem.perm a).mapped = true := by
      change (m'.perm a).mapped = true at hmap'
      rwa [perm_writeBytes] at hmap'
    show m'.isAnon a = true
    rw [isAnon_writeBytes]
    exact hanon hmap
  · -- `vaSlots`
    exact vaSlotsRel_mono_mem hr_vas fun a hp => by
      show m'.perm a = none
      rw [perm_writeBytes]; exact hp

/-- `StateInterp` basic-update step for a memory store onto `MADV_FREE` writable bytes
    `fragLazyFree ea newBs.length`, dirtying the PTE (`lazyFree := false`) and initializing them
    to `fragPtsTo ea (.own 1) newBs`. -/
theorem step_mem_write_lazyFree_bupd {pc nextPc ea : BitVec 64}
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {newBs : List (BitVec 8)}
    (heval : ∀ s : State, s.status = .Running → s.pc = pc → MachineRegs.ofState s = rb →
      s.mem.canWrite ea newBs.length = true →
      let s' := Program.pureMem.evalInst inst s
      s'.status = .Running ∧
      s'.pc = nextPc ∧
      MachineRegs.ofState s' = rb' ∧
      s'.mem = s.mem.writeBytes ea newBs ∧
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
    ∀ s : State, s.status = .Running → s.pc = pc →
      iprop(StateInterp s ∗ ownFrag (fragCodeAt pc (leBytes32 word)) ∗
        (ownFrag (fragRegs rb) ∗ ownFrag (fragLazyFree ea newBs.length))) ⊢
      |==> ∃ nextPc' : BitVec 64,
        iprop(⌜(Program.pureMem.evalInst inst s).status = .Running ∧
               (Program.pureMem.evalInst inst s).pc = nextPc'⌝ ∗
              StateInterp (Program.pureMem.evalInst inst s) ∗
              (⌜nextPc' = nextPc⌝ ∗ (ownFrag (fragRegs rb') ∗ ownFrag (fragPtsTo ea (.own 1) newBs)))) := by
  intro s hrun hpc
  have hdrop :
      iprop(StateInterp s ∗ ownFrag (fragCodeAt pc (leBytes32 word)) ∗
        (ownFrag (fragRegs rb) ∗ ownFrag (fragLazyFree ea newBs.length))) ⊢
      iprop(StateInterp s ∗ ownFrag (fragRegs rb • fragLazyFree ea newBs.length)) := by
    rw [ownFrag_op]
    exact Iris.BI.sep_mono .rfl Iris.BI.sep_elim_right
  refine hdrop.trans ?_
  have hrel_pre :
      iprop(StateInterp s ∗ ownFrag (fragRegs rb • fragLazyFree ea newBs.length)) ⊢
      iprop(⌜MachineRelProp s (fragRegs rb • fragLazyFree ea newBs.length)⌝ ∗
        (StateInterp s ∗ ownFrag (fragRegs rb • fragLazyFree ea newBs.length))) :=
    assert_pure_l (stateInterp_ownFrag_rel s _)
  refine hrel_pre.trans ?_
  refine pure_sep_elim_l fun hrel0 => ?_
  have hrb : MachineRegs.ofState s = rb := (exclOptRel_op_some_frame_none hrel0.1).2
  have hrel_lf : MachineRelProp s (fragLazyFree ea newBs.length • fragRegs rb) := by
    rw [Iris.CMRA.comm]; exact hrel0
  obtain ⟨_, hcw⟩ := canWrite_of_fragLazyFree hrel_lf
  obtain ⟨hst', hpc', hrb', hmem', htpidr', hbrks', hbrk', hphys', hfs', htrace', hsa', hsas', hsm', hsp', hexcl'⟩ :=
    heval s hrun hpc hrb hcw
  refine (stateInterp_ownFrag_bupd_update (b := fragRegs rb • fragLazyFree ea newBs.length)
    (b' := fragRegs rb' • fragPtsTo ea (.own 1) newBs) (fun bf hrel => by
      have hrel_comm : MachineRelProp s (fragLazyFree ea newBs.length • (fragRegs rb • bf)) := by
        have heq : (fragRegs rb • fragLazyFree ea newBs.length) • bf =
            fragLazyFree ea newBs.length • (fragRegs rb • bf) := by ac_rfl
        rw [← heq]; exact hrel
      have hstep1 := machineRelProp_setMem_writeBytes_lazyFree hrel_comm
      have hstep1' : MachineRelProp (s.setMem (s.mem.writeBytes ea newBs))
          (fragRegs rb • (fragPtsTo ea (.own 1) newBs • bf)) := by
        have heq : fragPtsTo ea (.own 1) newBs • (fragRegs rb • bf) =
            fragRegs rb • (fragPtsTo ea (.own 1) newBs • bf) := by ac_rfl
        rw [← heq]; exact hstep1
      obtain ⟨hor', hoi'⟩ := evalInst_pureMem_oracle inst s
      have hstep2 := machineRelProp_update_regs (s := s.setMem (s.mem.writeBytes ea newBs))
        (s' := Program.pureMem.evalInst inst s) (rb := rb) (rb' := rb')
        hrb' hmem' htpidr' ⟨hbrks', hbrk'⟩ hphys' hfs' htrace' hsa' hsas' hexcl' hstep1' hor' hoi' hsm' hsp'
      rw [← Iris.CMRA.assoc]
      exact hstep2)
    (fun h => evalInst_pureMem_userVaMapped _ h)
    (evalInst_pureMem_sigStateInv inst hst')).trans ?_
  rw [ownFrag_op]
  apply Iris.BIUpdate.mono
  refine Iris.BI.exists_intro_trans nextPc ?_
  refine pure_sep_intro_l ⟨hst', hpc'⟩ ?_
  exact Iris.BI.sep_mono .rfl (pure_sep_intro_l rfl .rfl)

end Carbon
