/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Core.ModelSyscalls
import ProofLib.Core.Model

/-!
# Raw Virtual-Memory Syscall Soundness: `brk`, Anonymous `mmap`, & `mprotect` (`ProofLib.Core.ModelVmSyscalls`)

- **Layer / Role**: Internal engine VM syscall model (`ProofLib:Proof`, imported **privately** by
  `ProofLib.Logic.Core`).
- **Purpose**: Pointwise `Memory` & `MachineRelProp` frame-preserving transitions for `mapZero` and
  `setPermNonFrozen`, plus `RawStepAt4` soundness for `SYS_brk` (`214`), anonymous `SYS_mmap` (`222`),
  and `SYS_mprotect` (`226`).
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

theorem opt_none_op {α : Type} [Iris.CMRA α] (x : Option α) : (none : Option α) • x = x := rfl

theorem natAdd_zero_op (x : NatAdd) : (⟨0⟩ : NatAdd) • x = x := by
  cases x; simp [Iris.CMRA.op]

theorem dfun_none_op {ι : Type} {β : ι → Type} [∀ i, Iris.CMRA (β i)]
    (g : (i : ι) → Option (β i)) : (fun _ => none) • g = g := rfl

theorem exclBound_none_op (x : ExclBound) : (⟨none⟩ : ExclBound) • x = x := rfl

/-! ## 1. `Memory` Range & `MachineRelProp` VM Helpers -/

theorem allPerm_add (m : Memory) (p : Option Perm → Bool) (addr : BitVec 64) (k1 k2 : Nat) :
    m.allPerm p addr (k1 + k2) =
      (m.allPerm p addr k1 && m.allPerm p (addr + BitVec.ofNat 64 k1) k2) := by
  induction k1 generalizing addr with
  | zero => simp [Mem.allPerm]
  | succ k1 ih =>
    rw [Nat.succ_add]
    simp only [Mem.allPerm, ih (addr + 1#64), Bool.and_assoc]
    rw [add_one_add_ofNat64]

theorem pointwise_of_allPerm {m : Memory} {p : Option Perm → Bool} {addr : BitVec 64} {n : Nat}
    (h : m.allPerm p addr n = true) {i : Nat} (hi : i < n) :
    p (m.perm (addr + BitVec.ofNat 64 i)) = true := by
  have hsplit : n = i + (1 + (n - 1 - i)) := by omega
  rw [hsplit, allPerm_add] at h
  have hr := (Bool.and_eq_true _ _).mp h |>.2
  rw [Nat.one_add] at hr
  exact (Bool.and_eq_true _ _).mp hr |>.1

theorem allAnon_of_pointwise {m : Memory} {addr : BitVec 64} {n : Nat}
    (h : ∀ i, i < n → m.isAnon (addr + BitVec.ofNat 64 i) = true) :
    m.allAnon addr n = true := by
  induction n generalizing addr with
  | zero => rfl
  | succ n ih =>
    simp only [Mem.allAnon, Bool.and_eq_true]
    refine ⟨?_, ?_⟩
    · simpa using h 0 (Nat.zero_lt_succ n)
    · apply ih
      intro j hj
      rw [add_one_add_ofNat64]
      exact h (j + 1) (Nat.succ_lt_succ hj)

theorem countPerm_add (m : Memory) (p : Option Perm → Bool) (addr : BitVec 64) (k1 k2 : Nat) :
    m.countPerm p addr (k1 + k2) =
      m.countPerm p addr k1 + m.countPerm p (addr + BitVec.ofNat 64 k1) k2 := by
  induction k1 generalizing addr with
  | zero => simp [Mem.countPerm]
  | succ k1 ih =>
    rw [Nat.succ_add]
    simp only [Mem.countPerm, ih (addr + 1#64), Nat.add_assoc]
    rw [add_one_add_ofNat64]

theorem countPerm_eq_len_of_pointwise {m : Memory} {p : Option Perm → Bool} {addr : BitVec 64}
    {n : Nat} (h : ∀ i, i < n → p (m.perm (addr + BitVec.ofNat 64 i)) = true) :
    m.countPerm p addr n = n := by
  induction n generalizing addr with
  | zero => rfl
  | succ n ih =>
    simp only [Mem.countPerm]
    have h0 : p (m.perm addr) = true := by simpa using h 0 (Nat.zero_lt_succ n)
    have hrest : m.countPerm p (addr + 1#64) n = n := by
      apply ih
      intro j hj
      rw [add_one_add_ofNat64]
      exact h (j + 1) (Nat.succ_lt_succ hj)
    simp [h0, hrest]; omega

theorem countPerm_eq_zero_of_pointwise {m : Memory} {p : Option Perm → Bool} {addr : BitVec 64}
    {n : Nat} (h : ∀ i, i < n → p (m.perm (addr + BitVec.ofNat 64 i)) = false) :
    m.countPerm p addr n = 0 := by
  induction n generalizing addr with
  | zero => rfl
  | succ n ih =>
    simp only [Mem.countPerm]
    have h0 : p (m.perm addr) = false := by simpa using h 0 (Nat.zero_lt_succ n)
    have hrest : m.countPerm p (addr + 1#64) n = 0 := by
      apply ih
      intro j hj
      rw [add_one_add_ofNat64]
      exact h (j + 1) (Nat.succ_lt_succ hj)
    simp [h0, hrest]

theorem dataCellRel_mapped {m : Memory} {a : BitVec 64} {c : DataCellUR}
    (h : DataCellRel m a c) : (m.perm a).mapped = true := by
  rcases c with (⟨⟨_ | _ | _⟩⟩ | _) | ⟨dq, ag⟩ | _
  · simp only [DataCellRel] at h; rw [h.1]; rfl
  · simp only [DataCellRel] at h; rw [h.1]; rfl
  · simp only [DataCellRel] at h; rw [h]; rfl
  · exact False.elim h
  · obtain ⟨_, _, _, _, _, hp⟩ := h
    cases dq with
    | discard =>
      cases hm : m.perm a with
      | none => rw [hm] at hp; cases hp
      | some _ => rfl
    | own _ | ownDiscard _ =>
      change m.perm a = some Perm.rw at hp
      rw [hp]; rfl
  · exact False.elim h

theorem dataCellRel_congr_cells {m m' : Memory} {a : BitVec 64} {c : DataCellUR}
    (hcells : m'.cells a = m.cells a) (h : DataCellRel m a c) : DataCellRel m' a c := by
  have hp : m'.perm a = m.perm a := by simp [Mem.perm, hcells]
  have hnlf : m'.isLazyFree a = m.isLazyFree a := by simp [Mem.isLazyFree, hcells]
  have hr8 : m'.read8 a = m.read8 a := by simp [Mem.read8, hcells]
  rcases c with (⟨⟨_ | _ | _⟩⟩ | _) | ⟨dq, ag⟩ | _
  · exact ⟨hp.trans h.1, hnlf.trans h.2⟩
  · exact ⟨hp.trans h.1, hnlf.trans h.2⟩
  · exact hp.trans h
  · exact False.elim h
  · obtain ⟨hdq, b, hag, h1, h2, h3⟩ := h
    refine ⟨hdq, b, hag, hnlf.trans h1, hr8.trans h2, ?_⟩
    cases dq <;> (dsimp only at h3 ⊢; rw [hp]; exact h3)
  · exact False.elim h

theorem codeMem_rel_of_preserves_frozen {m m' : Memory} {f : MachineFrag}
    (hfr : ∀ a, (m.perm a).frozen = true → m'.cells a = m.cells a)
    (hcode : ∀ a ag, f.codeMem a = some ag →
      ∃ b : BitVec 8, ag = Iris.toAgree ⟨b⟩ ∧
        m.perm a = some Perm.rx ∧ m.isLazyFree a = false ∧ m.read8 a = b) :
    ∀ a ag, f.codeMem a = some ag →
      ∃ b : BitVec 8, ag = Iris.toAgree ⟨b⟩ ∧
        m'.perm a = some Perm.rx ∧ m'.isLazyFree a = false ∧ m'.read8 a = b := by
  intro a ag hca
  obtain ⟨b, hag, hperm, hnlf, hr8⟩ := hcode a ag hca
  have hfrozen : (m.perm a).frozen = true := by rw [hperm]; rfl
  have hc := hfr a hfrozen
  have hp' : m'.perm a = m.perm a := by simp [Mem.perm, hc]
  have hnlf' : m'.isLazyFree a = m.isLazyFree a := by simp [Mem.isLazyFree, hc]
  have hr8' : m'.read8 a = m.read8 a := by simp [Mem.read8, hc]
  exact ⟨b, hag, hp'.trans hperm, hnlf'.trans hnlf, hr8'.trans hr8⟩

theorem machineRelProp_nextOracle {s : State} {f : MachineFrag}
    (h : MachineRelProp s f) : MachineRelProp s.nextOracle f := by
  rcases h with ⟨hr_regs, hr_tp, hr_data, hr_code, hr_anon, hr_brk, hr_phys,
                 hr_fds, hr_fdc, hr_in, hr_out, hr_err, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl,
                 hr_or, hr_oi, hr_sm, hr_sp⟩
  exact ⟨hr_regs, hr_tp, hr_data, hr_code, hr_anon, hr_brk, hr_phys,
         hr_fds, hr_fdc, hr_in, hr_out, hr_err, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl,
         hr_or, exclOptRel_mono (fun _ hle => Nat.le_succ_of_le hle) hr_oi, hr_sm, hr_sp⟩

theorem brk_of_fragBrk {s : State} {bs b : BitVec 64} {bf : MachineFrag}
    (hrel : MachineRelProp s (fragBrk bs b • bf)) :
    s.brkStart = bs ∧ s.brk = b := by
  have hr : MachineRelProp s (fragBrk bs b) := machineRelProp_mono hrel ⟨bf, rfl⟩
  exact hr.2.2.2.2.2.1

theorem machineRelProp_setBrk {s : State} {bs b b' : BitVec 64} {bf : MachineFrag}
    (hrel : MachineRelProp s (fragBrk bs b • bf)) :
    MachineRelProp (s.setBrk b') (fragBrk bs b' • bf) := by
  rcases hrel with ⟨hr_regs, hr_tp, hr_data, hr_code, hr_anon, hr_brk, hr_phys,
                    hr_fds, hr_fdc, hr_in, hr_out, hr_err, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
  obtain ⟨hbf_none, hbs, _⟩ := exclOptRel_op_some_frame_none hr_brk
  refine ⟨hr_regs, hr_tp, hr_data, hr_code, hr_anon, ?_, hr_phys,
          hr_fds, hr_fdc, hr_in, hr_out, hr_err, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
  show ExclOptRel (fun p : BitVec 64 × BitVec 64 => (s.setBrk b').brkStart = p.1 ∧ (s.setBrk b').brk = p.2)
    ((fragBrk bs b').os.brk • bf.os.brk)
  rw [hbf_none]
  exact ⟨hbs, rfl⟩

theorem machineRelProp_sub_phys {s : State} {n : Nat} {bf : MachineFrag}
    (hrel : MachineRelProp s (fragPhysMem n • bf)) :
    n ≤ s.physMemAvail ∧
    MachineRelProp (s.setPhysMemAvail (s.physMemAvail - n)) bf := by
  rcases hrel with ⟨hr_regs, hr_tp, hr_data, hr_code, hr_anon, hr_brk, hr_phys,
                    hr_fds, hr_fdc, hr_in, hr_out, hr_err, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
  change n + bf.physBudget.val ≤ s.physMemAvail at hr_phys
  refine ⟨by omega, ?_⟩
  refine ⟨hr_regs,
          hr_tp,
          hr_data,
          hr_code,
          hr_anon,
          hr_brk,
          by show bf.physBudget.val ≤ s.physMemAvail - n; omega,
          hr_fds,
          by simpa [fragPhysMem, CpuState.setPhysMemAvail, CpuState.fs, natAdd_zero_op] using hr_fdc,
          hr_in,
          hr_out,
          hr_err,
          hr_fs,
          by simpa [fragPhysMem, CpuState.setPhysMemAvail, vaAccount_zero_op] using hr_vas,
          hr_sa,
          hr_sas,
          hr_excl,
          hr_or,
          hr_oi⟩

theorem machineRelProp_add_phys {s : State} {n : Nat} {bf : MachineFrag}
    (hrel : MachineRelProp s bf) :
    MachineRelProp (s.setPhysMemAvail (s.physMemAvail + n)) (fragPhysMem n • bf) := by
  rcases hrel with ⟨hr_regs, hr_tp, hr_data, hr_code, hr_anon, hr_brk, hr_phys,
                    hr_fds, hr_fdc, hr_in, hr_out, hr_err, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
  refine ⟨hr_regs,
          hr_tp,
          hr_data,
          hr_code,
          hr_anon,
          hr_brk,
          by show n + bf.physBudget.val ≤ s.physMemAvail + n; omega,
          hr_fds,
          by simpa [fragPhysMem, CpuState.setPhysMemAvail, CpuState.fs, natAdd_zero_op] using hr_fdc,
          hr_in,
          hr_out,
          hr_err,
          hr_fs,
          by simpa [fragPhysMem, CpuState.setPhysMemAvail, vaAccount_zero_op] using hr_vas,
          hr_sa,
          hr_sas,
          hr_excl,
          hr_or,
          hr_oi⟩

theorem not_sub_lt_of_outside {a base : BitVec 64} {size : Nat}
    (hnowrap : base.toNat + size ≤ 2 ^ 64)
    (hout : a.toNat < base.toNat ∨ base.toNat + size ≤ a.toNat) :
    ¬ (a - base).toNat < size := by
  have ha_lt := a.isLt
  have hb_lt := base.isLt
  rw [BitVec.toNat_sub]
  rcases hout with hlt | hge
  · have hmod : (2 ^ 64 - base.toNat + a.toNat) % 2 ^ 64 = 2 ^ 64 - base.toNat + a.toNat :=
      Nat.mod_eq_of_lt (by omega)
    rw [hmod]; omega
  · have hmod : (2 ^ 64 - base.toNat + a.toNat) % 2 ^ 64 = a.toNat - base.toNat := by
      have heq : 2 ^ 64 - base.toNat + a.toNat = (a.toNat - base.toNat) + 1 * 2 ^ 64 := by omega
      rw [heq, Nat.add_mul_mod_self_right, Nat.mod_eq_of_lt (by omega)]
    rw [hmod]; omega

/-- Frame-preserving `mapZero` transition consuming `fragVaSlotsAt g 2` and producing
    `fragPtsToUninit base size ⊙ fragAnonRange base size`. -/
theorem machineRelProp_setMem_mapZero_at (g : VaGranularity) {s : State} {base : BitVec 64}
    {size : Nat} {bf : MachineFrag}
    (hsize_le : size ≤ g.maxVmaBytes)
    (hnowrap : base.toNat + size ≤ 2 ^ 64)
    (hmap : s.mem.canMap base size = true)
    (hrel : MachineRelProp s (fragVaSlotsAt g 2 • bf)) :
    MachineRelProp (s.setMem (s.mem.mapZero base size))
      (fragPtsToUninit base size ⊙ fragAnonRange base size ⊙ bf) := by
  have hsb_le : g.maxVmaBytes ≤ 2 ^ 36 := g.maxVmaBytes_le_2_36
  have hsize64 : size ≤ 2 ^ 64 := by omega
  rcases hrel with ⟨hr_regs, hr_tp, hr_data, hr_code, hr_anon, hr_brk, hr_phys,
                    hr_fds, hr_fdc, hr_in, hr_out, hr_err, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
  let m' := s.mem.mapZero base size
  have hdata_bf : ∀ a c, bf.dataMem a = some c → DataCellRel s.mem a c := hr_data
  have hcode_bf : ∀ a ag, bf.codeMem a = some ag →
      ∃ b : BitVec 8, ag = Iris.toAgree ⟨b⟩ ∧
        s.mem.perm a = some Perm.rx ∧ s.mem.isLazyFree a = false ∧ s.mem.read8 a = b := hr_code
  have hanon_bf : ∀ a ag, bf.anonMem a = some ag →
      ag = Iris.toAgree ⟨true⟩ ∧ ((s.mem.perm a).mapped = true → s.mem.isAnon a = true) := hr_anon
  refine ⟨hr_regs,
          hr_tp,
          ?_,
          ?_,
          ?_,
          hr_brk,
          by simpa [fragVaSlotsAt, fragPtsToUninit, fragAnonRange, CpuState.setMem, CpuState.physMemAvail, natAdd_zero_op] using hr_phys,
          hr_fds,
          by simpa [fragVaSlotsAt, fragPtsToUninit, fragAnonRange, CpuState.setMem, CpuState.fs, natAdd_zero_op] using hr_fdc,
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
    change ((fragPtsToUninit base size).dataMem a • ((fragAnonRange base size).dataMem a • bf.dataMem a)) = some c at hc
    have han_d : (fragAnonRange base size).dataMem a = none := rfl
    rw [han_d, opt_none_op] at hc
    by_cases hidx : (a - base).toNat < size
    · have ha_eq : base + BitVec.ofNat 64 (a - base).toNat = a := by
        have h1 : BitVec.ofNat 64 (a - base).toNat = a - base :=
          (BitVec.ofNat_toNat 64 (a - base)).trans (BitVec.setWidth_eq _)
        rw [h1, BitVec.add_comm base, BitVec.sub_add_cancel]
      have hunmapped : (s.mem.perm a).mapped = false := by
        have hp := pointwise_of_allPerm hmap hidx
        rw [ha_eq] at hp; simpa using hp
      have hbf_none : bf.dataMem a = none := by
        cases hbfa : bf.dataMem a with
        | none => rfl
        | some c0 =>
          have hm := dataCellRel_mapped (hdata_bf a c0 hbfa)
          rw [hm] at hunmapped; cases hunmapped
      have hfu : (fragPtsToUninit base size).dataMem a = some (.inl (.excl ⟨.uninit⟩)) := by
        simp only [fragPtsToUninit, hsize64, hidx, ↓reduceIte]
      rw [hfu, hbf_none] at hc
      injection hc with hc_eq; subst hc_eq
      have hm'_cell : m'.cells a =
          some (some (Perm.rw, ({ lazyFree := false, anon := true } : LinuxVmMeta)), 0#8) := by
        change (if (a - base).toNat < size && !(s.mem.perm a).mapped then
          some (some (Perm.rw, ({ lazyFree := false, anon := true } : LinuxVmMeta)), 0#8) else s.mem.cells a) = _
        rw [hunmapped]
        simp only [hidx, decide_true, Bool.not_false, Bool.and_self, ↓reduceIte]
      show m'.perm a = some Perm.rw ∧ m'.isLazyFree a = false
      simp [Mem.perm, Mem.isLazyFree, hm'_cell]
    · have hfu : (fragPtsToUninit base size).dataMem a = none := by
        simp only [fragPtsToUninit, hsize64, hidx, ↓reduceIte]
      rw [hfu, opt_none_op] at hc
      have hm'_cell : m'.cells a = s.mem.cells a := by
        change (if (a - base).toNat < size && !(s.mem.perm a).mapped then
          _ else s.mem.cells a) = _
        simp only [hidx, decide_false, Bool.false_and, Bool.false_eq_true, ↓reduceIte]
      exact dataCellRel_congr_cells hm'_cell (hdata_bf a c hc)
  · -- `codeMem`
    intro a ag hc
    exact codeMem_rel_of_preserves_frozen (mapZero_preserves_frozen s.mem base size) hcode_bf a ag hc
  · -- `anonMem`
    intro a ag hc
    change ((fragPtsToUninit base size).anonMem a • ((fragAnonRange base size).anonMem a • bf.anonMem a)) = some ag at hc
    have hfu_a : (fragPtsToUninit base size).anonMem a = none := rfl
    rw [hfu_a, opt_none_op] at hc
    by_cases hidx : (a - base).toNat < size
    · have ha_eq : base + BitVec.ofNat 64 (a - base).toNat = a := by
        have h1 : BitVec.ofNat 64 (a - base).toNat = a - base :=
          (BitVec.ofNat_toNat 64 (a - base)).trans (BitVec.setWidth_eq _)
        rw [h1, BitVec.add_comm base, BitVec.sub_add_cancel]
      have hunmapped : (s.mem.perm a).mapped = false := by
        have hp := pointwise_of_allPerm hmap hidx
        rw [ha_eq] at hp; simpa using hp
      have hm'_cell : m'.cells a =
          some (some (Perm.rw, ({ lazyFree := false, anon := true } : LinuxVmMeta)), 0#8) := by
        change (if (a - base).toNat < size && !(s.mem.perm a).mapped then
          some (some (Perm.rw, ({ lazyFree := false, anon := true } : LinuxVmMeta)), 0#8) else s.mem.cells a) = _
        rw [hunmapped]
        simp only [hidx, decide_true, Bool.not_false, Bool.and_self, ↓reduceIte]
      have hm'_anon : m'.isAnon a = true := by simp [Mem.isAnon, hm'_cell]
      have hfan : (fragAnonRange base size).anonMem a = some (Iris.toAgree (DiscreteVal.mk true)) := by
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
    · have hfan : (fragAnonRange base size).anonMem a = none := by
        simp only [MachineFragFor.anonMem, fragAnonRange, hsize64, hidx, ↓reduceIte]
      rw [hfan, opt_none_op] at hc
      have hm'_cell : m'.cells a = s.mem.cells a := by
        change (if (a - base).toNat < size && !(s.mem.perm a).mapped then
          _ else s.mem.cells a) = _
        simp only [hidx, decide_false, Bool.false_and, Bool.false_eq_true, ↓reduceIte]
      obtain ⟨hag, han⟩ := hanon_bf a ag hc
      refine ⟨hag, fun hmp => ?_⟩
      dsimp only [m'] at hm'_cell
      have hmp0 : (s.mem.perm a).mapped = true := by
        simpa [CpuState.setMem, Mem.perm, hm'_cell] using hmp
      simpa [CpuState.setMem, Mem.isAnon, hm'_cell] using han hmp0
  · -- `vaSlots`
    have hout_va : (fragPtsToUninit base size ⊙ fragAnonRange base size ⊙ bf).vaSlots = bf.vaSlots := by
      simp [fragPtsToUninit, fragAnonRange, vaAccount_zero_op]
    rw [hout_va]
    exact vaSlotsRel_preserve_after_map_at g hr_vas hsize_le fun a hout hp0 => by
      have hnidx := not_sub_lt_of_outside hnowrap hout
      have hc : m'.cells a = s.mem.cells a := by
        change (if (a - base).toNat < size && !(s.mem.perm a).mapped then
          _ else s.mem.cells a) = _
        simp only [hnidx, decide_false, Bool.false_and, Bool.false_eq_true, ↓reduceIte]
      dsimp only [m'] at hc
      simpa [CpuState.setMem, Mem.perm, hc] using hp0

theorem machineRelProp_setMem_mapZero {s : State} {base : BitVec 64} {size : Nat}
    {bf : MachineFrag}
    (hsize36 : size ≤ 2 ^ 36)
    (hnowrap : base.toNat + size ≤ 2 ^ 64)
    (hmap : s.mem.canMap base size = true)
    (hrel : MachineRelProp s (fragVaSlots 2 • bf)) :
    MachineRelProp (s.setMem (s.mem.mapZero base size))
      (fragPtsToUninit base size ⊙ fragAnonRange base size ⊙ bf) :=
  machineRelProp_setMem_mapZero_at .gib64 hsize36 hnowrap hmap hrel

/-- Unified helper for exclusive `DataCellUR` ranges (`false` = `fragPtsToUninit`, `true` = `fragProtNone`). -/
def fragDataExcl (tag : Bool) (addr : BitVec 64) (size : Nat) : MachineFrag :=
  if tag then fragProtNone addr size else fragPtsToUninit addr size

def permOfTag (tag : Bool) : Perm :=
  if tag then Perm.protNone else Perm.rw

def dataExclTagOfBool (tag : Bool) : DataExclTag :=
  if tag then .protNone else .uninit

/-- Frame-preserving `setPermNonFrozen` transition between `fragPtsToUninit` (`false`) and
    `fragProtNone` (`true`), also yielding `allPerm (!·.frozen)`, `allPerm (·.mapped)`, and `countRw`. -/
theorem machineRelProp_setMem_setPerm {s : State} {inTag outTag : Bool}
    {addr : BitVec 64} {size : Nat} {bf : MachineFrag}
    (hsize64 : size ≤ 2 ^ 64)
    (hrel : MachineRelProp s (fragDataExcl inTag addr size • bf)) :
    s.mem.allPerm (fun p => !p.frozen) addr size = true ∧
    s.mem.allPerm (·.mapped) addr size = true ∧
    s.mem.countRw addr size = (if inTag then 0 else size) ∧
    MachineRelProp (s.setMem (s.mem.setPermNonFrozen addr size (permOfTag outTag)))
      (fragDataExcl outTag addr size • bf) := by
  have hpoint : ∀ i, i < size → s.mem.perm (addr + BitVec.ofNat 64 i) = some (permOfTag inTag) := by
    have hr : MachineRelProp s (fragDataExcl inTag addr size) := machineRelProp_mono hrel ⟨bf, rfl⟩
    intro i hi
    let a := addr + BitVec.ofNat 64 i
    have hsub : (a - addr).toNat = i := by
      have hd : a - addr = BitVec.ofNat 64 i := by
        dsimp only [a]; rw [BitVec.add_comm addr, BitVec.add_sub_cancel]
      rw [hd, BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega)]
    have hlt : (a - addr).toNat < size := by omega
    cases inTag with
    | false =>
      have hda : (fragPtsToUninit addr size).dataMem a = some (.inl (.excl ⟨.uninit⟩)) := by
        simp only [fragPtsToUninit, hsize64, hlt, ↓reduceIte]
      exact (hr.2.2.1 a _ hda).1
    | true =>
      have hda : (fragProtNone addr size).dataMem a = some (.inl (.excl ⟨.protNone⟩)) := by
        simp only [fragProtNone, hsize64, hlt, ↓reduceIte]
      exact (hr.2.2.1 a _ hda).1
  have hall_nf : s.mem.allPerm (fun p => !p.frozen) addr size = true := by
    apply allPerm_of_pointwise
    intro i hi; rw [hpoint i hi]; cases inTag <;> rfl
  have hall_mp : s.mem.allPerm (·.mapped) addr size = true := by
    apply allPerm_of_pointwise
    intro i hi; rw [hpoint i hi]; cases inTag <;> rfl
  have hcnt : s.mem.countRw addr size = (if inTag then 0 else size) := by
    cases inTag with
    | false =>
      exact countPerm_eq_len_of_pointwise fun i hi => by rw [hpoint i hi]; rfl
    | true =>
      exact countPerm_eq_zero_of_pointwise fun i hi => by rw [hpoint i hi]; rfl
  refine ⟨hall_nf, hall_mp, hcnt, ?_⟩
  rcases hrel with ⟨hr_regs, hr_tp, hr_data, hr_code, hr_anon, hr_brk, hr_phys,
                    hr_fds, hr_fdc, hr_in, hr_out, hr_err, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl,
                    hr_or, hr_oi, hr_sm, hr_sp⟩
  let m' := s.mem.setPermNonFrozen addr size (permOfTag outTag)
  refine ⟨by cases inTag <;> cases outTag <;> exact hr_regs,
          by cases inTag <;> cases outTag <;> exact hr_tp,
          ?_,
          by
            have hcode_bf : ∀ a ag, bf.codeMem a = some ag →
                ∃ b : BitVec 8, ag = Iris.toAgree ⟨b⟩ ∧
                  s.mem.perm a = some Perm.rx ∧ s.mem.isLazyFree a = false ∧ s.mem.read8 a = b := by
              intro a ag hc
              cases inTag <;> exact hr_code a ag hc
            intro a ag hc
            have h1 : bf.codeMem a = some ag := by
              cases outTag <;> exact hc
            exact codeMem_rel_of_preserves_frozen
              (setPermNonFrozen_preserves_frozen s.mem addr size (permOfTag outTag)) hcode_bf a ag h1,
          ?_,
          by cases inTag <;> cases outTag <;> exact hr_brk,
          by cases inTag <;> cases outTag <;> exact hr_phys,
          by intro fd x hc; cases inTag <;> cases outTag <;> exact hr_fds fd x hc,
          by cases inTag <;> cases outTag <;> exact hr_fdc,
          by cases inTag <;> cases outTag <;> exact hr_in,
          by cases inTag <;> cases outTag <;> exact hr_out,
          by cases inTag <;> cases outTag <;> exact hr_err,
          by cases inTag <;> cases outTag <;> exact hr_fs,
          ?_,
          by cases inTag <;> cases outTag <;> exact hr_sa,
          by cases inTag <;> cases outTag <;> exact hr_sas,
          by intro k hk; cases inTag <;> cases outTag <;> exact hr_excl k hk,
          by cases inTag <;> cases outTag <;> exact hr_or,
          by cases inTag <;> cases outTag <;> exact hr_oi,
          by cases inTag <;> cases outTag <;> exact hr_sm,
          by cases inTag <;> cases outTag <;> exact hr_sp⟩
  · -- `dataMem`
    intro a c hc
    change ((fragDataExcl outTag addr size).dataMem a • bf.dataMem a) = some c at hc
    by_cases hidx : (a - addr).toNat < size
    · have hin_a : (fragDataExcl inTag addr size).dataMem a = some (.inl (.excl ⟨dataExclTagOfBool inTag⟩)) := by
        cases inTag
        · simp only [fragDataExcl, dataExclTagOfBool, Bool.false_eq_true, ↓reduceIte, fragPtsToUninit, hsize64, hidx]
        · simp only [fragDataExcl, dataExclTagOfBool, ↓reduceIte, fragProtNone, hsize64, hidx]
      have hcell_in : ∀ c0,
          Iris.CMRA.op (some (.inl (.excl (DiscreteVal.mk (dataExclTagOfBool inTag))) : DataCellUR)) (bf.dataMem a) = some c0 →
            DataCellRel s.mem a c0 := by
        intro c0 hc0
        apply hr_data a c0
        change (fragDataExcl inTag addr size).dataMem a • bf.dataMem a = some c0
        rw [hin_a]; exact hc0
      have hbfa_perm :
          bf.dataMem a = none ∧ s.mem.perm a = some (permOfTag inTag) ∧ s.mem.isLazyFree a = false := by
        cases inTag with
        | false => exact dataCellRel_op_uninit_frame_none hcell_in
        | true => exact dataCellRel_op_protNone_frame_none hcell_in
      obtain ⟨hbfa, hperm_a, hnlf_a⟩ := hbfa_perm
      have hout_a : (fragDataExcl outTag addr size).dataMem a = some (.inl (.excl ⟨dataExclTagOfBool outTag⟩)) := by
        cases outTag
        · simp only [fragDataExcl, dataExclTagOfBool, Bool.false_eq_true, ↓reduceIte, fragPtsToUninit, hsize64, hidx]
        · simp only [fragDataExcl, dataExclTagOfBool, ↓reduceIte, fragProtNone, hsize64, hidx]
      rw [hout_a, hbfa] at hc
      injection hc with hc_eq; subst hc_eq
      have hmp : (s.mem.perm a).mapped = true := by rw [hperm_a]; cases inTag <;> rfl
      have hnf : (s.mem.perm a).frozen = false := by rw [hperm_a]; cases inTag <;> rfl
      have hm'_cell : m'.cells a =
          some (some (permOfTag outTag, ({ lazyFree := s.mem.isLazyFree a, anon := s.mem.isAnon a } : LinuxVmMeta)),
                s.mem.read8 a) := by
        change (if (a - addr).toNat < size && (s.mem.perm a).mapped && !(s.mem.perm a).frozen then
          some (some (permOfTag outTag, ({ lazyFree := s.mem.isLazyFree a, anon := s.mem.isAnon a } : LinuxVmMeta)),
            s.mem.read8 a)
          else s.mem.cells a) = _
        rw [hmp, hnf]
        simp only [hidx, decide_true, Bool.not_false, Bool.and_self, ↓reduceIte]
      cases outTag <;>
        (dsimp only [DataCellRel, CpuState.setMem, m', permOfTag, Perm.protNone, Perm.rw,
           Mem.perm, Mem.isLazyFree] at hm'_cell ⊢
         rw [hm'_cell]
         exact ⟨rfl, hnlf_a⟩)
    · have hout_a : (fragDataExcl outTag addr size).dataMem a = none := by
        cases outTag
        · simp only [fragDataExcl, Bool.false_eq_true, ↓reduceIte, fragPtsToUninit, hsize64, hidx]
        · simp only [fragDataExcl, ↓reduceIte, fragProtNone, hsize64, hidx]
      have hin_a : (fragDataExcl inTag addr size).dataMem a = none := by
        cases inTag
        · simp only [fragDataExcl, Bool.false_eq_true, ↓reduceIte, fragPtsToUninit, hsize64, hidx]
        · simp only [fragDataExcl, ↓reduceIte, fragProtNone, hsize64, hidx]
      rw [hout_a, opt_none_op] at hc
      have hdata_a : DataCellRel s.mem a c := by
        apply hr_data a c
        change (fragDataExcl inTag addr size).dataMem a • bf.dataMem a = some c
        rw [hin_a, opt_none_op]; exact hc
      have hm'_cell : m'.cells a = s.mem.cells a := by
        change (if (a - addr).toNat < size && (s.mem.perm a).mapped && !(s.mem.perm a).frozen then
          _ else s.mem.cells a) = _
        simp only [hidx, decide_false, Bool.false_and, Bool.false_eq_true, ↓reduceIte]
      exact dataCellRel_congr_cells hm'_cell hdata_a
  · -- `anonMem`
    intro a ag hc
    have h1 : bf.anonMem a = some ag := by cases outTag <;> exact hc
    have h2 : (fragDataExcl inTag addr size • bf).anonMem a = some ag := by
      cases inTag <;> exact h1
    obtain ⟨hag, han⟩ := hr_anon a ag h2
    refine ⟨hag, fun hmp => ?_⟩
    dsimp only [CpuState.setMem] at hmp ⊢
    rw [isAnon_setPermNonFrozen]
    apply han
    by_cases hcond : ((a - addr).toNat < size && (s.mem.perm a).mapped && !(s.mem.perm a).frozen) = true
    · exact (Bool.and_eq_true _ _).mp ((Bool.and_eq_true _ _).mp hcond).1 |>.2
    · have hc_eq : m'.cells a = s.mem.cells a := by
        change (if (a - addr).toNat < size && (s.mem.perm a).mapped && !(s.mem.perm a).frozen then
          _ else s.mem.cells a) = _
        split
        · next htrue => exact absurd htrue hcond
        · rfl
      dsimp only [m'] at hc_eq
      simpa [Mem.perm, hc_eq] using hmp
  · -- `vaSlots`
    have hin : (fragDataExcl inTag addr size • bf).vaSlots = bf.vaSlots := by
      cases inTag <;> simp [fragDataExcl, fragProtNone, fragPtsToUninit]
    have hout : (fragDataExcl outTag addr size • bf).vaSlots = bf.vaSlots := by
      cases outTag <;> simp [fragDataExcl, fragProtNone, fragPtsToUninit]
    rw [hin] at hr_vas
    rw [hout]
    refine vaSlotsRel_mono_mem hr_vas fun a hp0 => ?_
    have hmp_f : (s.mem.perm a).mapped = false := by rw [hp0]; rfl
    have hc_eq : m'.cells a = s.mem.cells a := by
      change (if (a - addr).toNat < size && (s.mem.perm a).mapped && !(s.mem.perm a).frozen then
        _ else s.mem.cells a) = _
      simp only [hmp_f, Bool.and_false, Bool.false_and, Bool.false_eq_true, ↓reduceIte]
    dsimp only [m'] at hc_eq
    simpa [CpuState.setMem, Mem.perm, hc_eq] using hp0

/-! ## 2. `SYS_brk` (`214`) -/

/-- `SYS_brk` (`214`) query (`rb.x0 = 0#64` or `rb.x0 < brkStart`): returns `curBrk` in `X0` with
    memory and `brkOwn` unchanged. -/
theorem step_sys_brk_query_raw {pc : BitVec 64} {rb : MachineRegs} {brkStart curBrk : BitVec 64}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_BRK)
    (hq : rb.x0 = 0#64 ∨ rb.x0.ult brkStart = true) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragBrk brkStart curBrk))
      iprop(ownFrag (fragRegs { rb with x0 := curBrk }) ∗ ownFrag (fragBrk brkStart curBrk)) := by
  refine rawStepAt4_of_frag (b := fragRegs rb ⊙ fragBrk brkStart curBrk)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := fragBrk brkStart curBrk) hrel_b
  obtain ⟨hbs, hcur⟩ := brk_of_fragBrk (bf := fragRegs rb) (rel_perm (by ac_rfl) hrel_b)
  have hstd : Syscall.standard s = (s.writeReg64 Reg.x0 curBrk).advancePC := by
    have hd : Syscall.standard s = execBrk s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execBrk s
      rw [readReg64_x8 hrb, hnr]; rfl
    rw [hd]; unfold execBrk
    rw [readReg64_x0 hrb, hbs, hcur]
    have hcond : (rb.x0 == 0#64 || rb.x0.ult brkStart) = true := by
      rcases hq with h0 | hlt
      · simp [h0]
      · simp [hlt]
    simp [hcond]
  have heval : Program.pureMem.evalInst (.system false 0#16) s =
      (s.writeReg64 Reg.x0 curBrk).advancePC := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a _; rw [hstd]; rfl
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  dsimp only; rw [heval]
  refine ⟨hrun, by simp [CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := curBrk } ⊙ fragBrk brkStart curBrk,
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  have hrel' : MachineRelProp s (fragRegs rb ⊙ fragBrk brkStart curBrk ⊙ bf) :=
    rel_perm (by ac_rfl) hrel
  rw [show (fragRegs { rb with x0 := curBrk } ⊙ fragBrk brkStart curBrk) ⊙ bf =
      fragRegs { rb with x0 := curBrk } ⊙ fragBrk brkStart curBrk ⊙ bf by ac_rfl]
  exact upd_regs hrel'
    (by rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64, hrb]; rfl)
    rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl

/-- `SYS_brk` (`214`) non-shrinking adjustment (`brkStart ≤ rb.x0`, `pageAlignUp curBrk ≤ pageAlignUp rb.x0`,
    `growBytes ≤ 2 ^ 36`): disjunctively either succeeds (updating `fragBrk` to `rb.x0`, mapping
    `[oldPage, newPage)` as `fragPtsToUninit ∗ fragAnonRange`, and returning `x0 = rb.x0`) OR fails
    if the `[oldPage, newPage + BRK_GUARD_GAP)` guard range collides with an existing mapping
    (preserving `fragBrk`, `fragPhysMem`, and `fragVaSlots 2` and returning `x0 = curBrk`) — with
    zero `allUnmapped` precondition. -/
theorem step_sys_brk_raw_at (g : VaGranularity) {pc : BitVec 64} {rb : MachineRegs}
    {brkStart curBrk : BitVec 64}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_BRK)
    (hne0 : rb.x0 ≠ 0#64)
    (hge_start : rb.x0.ult brkStart = false)
    (hnosh : pageAlignUp curBrk.toNat ≤ pageAlignUp rb.x0.toNat)
    (hgrow_le : pageAlignUp rb.x0.toNat - pageAlignUp curBrk.toNat ≤ g.slotBytes) :
    let oldPage := pageAlignUp curBrk.toNat
    let newPage := pageAlignUp rb.x0.toNat
    let growBytes := newPage - oldPage
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragBrk brkStart curBrk) ∗
            ownFrag (fragPhysMem growBytes) ∗ ownFrag (fragVaSlotsAt g 2))
      iprop((ownFrag (fragRegs { rb with x0 := rb.x0 }) ∗
             ownFrag (fragBrk brkStart rb.x0) ∗
             ownFrag (fragPtsToUninit (BitVec.ofNat 64 oldPage) growBytes) ∗
             ownFrag (fragAnonRange (BitVec.ofNat 64 oldPage) growBytes)) ∨
            (ownFrag (fragRegs { rb with x0 := curBrk }) ∗
             ownFrag (fragBrk brkStart curBrk) ∗
             ownFrag (fragPhysMem growBytes) ∗
             ownFrag (fragVaSlotsAt g 2))) := by
  intro oldPage newPage growBytes
  refine rawStepAt4_of_frag
    (b := fragRegs rb ⊙ fragBrk brkStart curBrk ⊙ fragPhysMem growBytes ⊙ fragVaSlotsAt g 2)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs
    (bf := fragBrk brkStart curBrk ⊙ fragPhysMem growBytes ⊙ fragVaSlotsAt g 2) hrel_b
  obtain ⟨hbs, hcur⟩ := brk_of_fragBrk
    (bf := fragRegs rb ⊙ fragPhysMem growBytes ⊙ fragVaSlotsAt g 2) (rel_perm (by ac_rfl) hrel_b)
  have hhd : Syscall.standard s = execBrk s := by
    change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
      | some (_, h) => h s
      | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execBrk s
    rw [readReg64_x8 hrb, hnr]; rfl
  have hq_f : (rb.x0 == 0#64 || rb.x0.ult brkStart) = false := by
    simp [beq_eq_false_iff_ne.mpr hne0, hge_start]
  by_cases hsame : newPage ≤ oldPage
  · -- Same-page adjustment (`growBytes = 0`): `execBrk` always succeeds!
    have hgrow0 : growBytes = 0 := by dsimp only [growBytes]; omega
    have heq_pg : (newPage == oldPage) = true := beq_iff_eq.mpr (by dsimp only [oldPage, newPage] at *; omega)
    let sOut := ((s.setBrk rb.x0).writeReg64 Reg.x0 rb.x0).advancePC
    have hstd : Syscall.standard s = sOut := by
      rw [hhd]; unfold execBrk
      rw [readReg64_x0 hrb, hbs, hcur]
      dsimp only
      change (if (rb.x0 == 0#64 || rb.x0.ult brkStart) = true then _
        else if (newPage == oldPage) = true then sOut else _) = sOut
      rw [hq_f, heq_pg]
      simp
    have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
      change evalSvc Syscall.standard s = _
      rw [evalSvc_eq_of_preserves_frozen]
      · exact hstd
      · intro a _; rw [hstd]; rfl
      · rw [hstd]; rfl
      · rw [hstd]; rfl
    dsimp only; rw [heval]
    refine ⟨hrun, by dsimp only [sOut]; simp [CpuState.setBrk, CpuState.advancePC, CpuState.writeReg64, hpc],
      fragRegs { rb with x0 := rb.x0 } ⊙ fragBrk brkStart rb.x0 ⊙ fragVaSlotsAt g 2,
      fun bf hrel => ?_,
      by
        rw [hgrow0, fragPtsToUninit_zero, fragAnonRange_zero]
        have hdrop_va :
            iprop(ownFrag (fragRegs { rb with x0 := rb.x0 } ⊙ fragBrk brkStart rb.x0 ⊙ fragVaSlotsAt g 2)) ⊢
            iprop(ownFrag (fragRegs { rb with x0 := rb.x0 }) ∗
                  ownFrag (fragBrk brkStart rb.x0) ∗ ownFrag {} ∗ ownFrag {}) := by
          have heq_f :
              (fragRegs { rb with x0 := rb.x0 } ⊙ fragBrk brkStart rb.x0) ⊙ ({} : MachineFrag) ⊙ ({} : MachineFrag) =
              fragRegs { rb with x0 := rb.x0 } ⊙ fragBrk brkStart rb.x0 := rfl
          have h1 :
              iprop(ownFrag ((fragRegs { rb with x0 := rb.x0 } ⊙ fragBrk brkStart rb.x0) ⊙ fragVaSlotsAt g 2)) ⊢
              iprop(ownFrag ((fragRegs { rb with x0 := rb.x0 } ⊙ fragBrk brkStart rb.x0) ⊙ {} ⊙ {})) := by
            rw [ownFrag_op, heq_f]
            exact Iris.BI.sep_elim_left
          have h0 :
              fragRegs { rb with x0 := rb.x0 } ⊙ fragBrk brkStart rb.x0 ⊙ fragVaSlotsAt g 2 =
              (fragRegs { rb with x0 := rb.x0 } ⊙ fragBrk brkStart rb.x0) ⊙ fragVaSlotsAt g 2 := by ac_rfl
          rw [h0]
          refine h1.trans ?_
          simp only [ownFrag_op]
          exact Iris.BI.sep_assoc.1
        exact hdrop_va.trans Iris.BI.or_intro_l⟩
    rw [hgrow0, fragPhysMem_zero] at hrel
    have hrel1 : MachineRelProp s
        (fragBrk brkStart curBrk ⊙ (fragRegs rb ⊙ fragVaSlotsAt g 2 ⊙ bf)) := by
      refine rel_perm ?_ hrel
      rw [← MachineFrag.unit_eq, Iris.UCMRA.unit_left_id]; ac_rfl
    have hrel2 := machineRelProp_setBrk (b' := rb.x0) hrel1
    rw [show (fragRegs { rb with x0 := rb.x0 } ⊙ fragBrk brkStart rb.x0 ⊙ fragVaSlotsAt g 2) ⊙ bf =
        fragRegs { rb with x0 := rb.x0 } ⊙ (fragBrk brkStart rb.x0 ⊙ fragVaSlotsAt g 2 ⊙ bf) by ac_rfl]
    refine upd_regs (s := s.setBrk rb.x0) (rel_perm (by ac_rfl) hrel2) ?_
      rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
    dsimp only [sOut]
    rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
    change { MachineRegs.ofState s with x0 := rb.x0 } = _
    rw [hrb]
  · -- True page growth (`oldPage < newPage`)
    have hne_pg : (newPage == oldPage) = false :=
      beq_eq_false_iff_ne.mpr (by dsimp only [oldPage, newPage] at *; omega)
    have hnlt_pg : ¬ (newPage < oldPage) := by dsimp only [oldPage, newPage] at *; omega
    by_cases hguard_fail :
        (!decide (newPage + BRK_GUARD_GAP ≤ USER_VA_LIMIT) ||
          !s.mem.canMap (BitVec.ofNat 64 oldPage) (growBytes + BRK_GUARD_GAP)) = true
    · -- Collision / limit failure: returns `curBrk`, preserves all resources!
      let sOut := (s.writeReg64 Reg.x0 curBrk).advancePC
      have hstd : Syscall.standard s = sOut := by
        rw [hhd]; unfold execBrk
        rw [readReg64_x0 hrb, hbs, hcur]
        dsimp only
        change (if (rb.x0 == 0#64 || rb.x0.ult brkStart) = true then _
          else if (newPage == oldPage) = true then _
          else if newPage < oldPage then _
          else if (!decide (newPage + BRK_GUARD_GAP ≤ USER_VA_LIMIT) ||
              !s.mem.canMap (BitVec.ofNat 64 oldPage) (growBytes + BRK_GUARD_GAP)) = true then sOut
          else _) = sOut
        rw [hq_f, hne_pg, hguard_fail]
        simp [hnlt_pg]
      have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
        change evalSvc Syscall.standard s = _
        rw [evalSvc_eq_of_preserves_frozen]
        · exact hstd
        · intro a _; rw [hstd]; rfl
        · rw [hstd]; rfl
        · rw [hstd]; rfl
      dsimp only; rw [heval]
      refine ⟨hrun, by dsimp only [sOut]; simp [CpuState.advancePC, CpuState.writeReg64, hpc],
        fragRegs { rb with x0 := curBrk } ⊙ fragBrk brkStart curBrk ⊙
          fragPhysMem growBytes ⊙ fragVaSlotsAt g 2,
        fun bf hrel => ?_,
        by simp only [ownFrag_op]; exact Iris.BI.or_intro_r⟩
      have hrel' : MachineRelProp s
          (fragRegs rb ⊙ fragBrk brkStart curBrk ⊙ fragPhysMem growBytes ⊙ fragVaSlotsAt g 2 ⊙ bf) :=
        rel_perm (by ac_rfl) hrel
      rw [show (fragRegs { rb with x0 := curBrk } ⊙ fragBrk brkStart curBrk ⊙
            fragPhysMem growBytes ⊙ fragVaSlotsAt g 2) ⊙ bf =
          fragRegs { rb with x0 := curBrk } ⊙ fragBrk brkStart curBrk ⊙
            fragPhysMem growBytes ⊙ fragVaSlotsAt g 2 ⊙ bf by ac_rfl]
      exact upd_regs hrel'
        (by dsimp only [sOut]; rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64, hrb]; rfl)
        rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
    · -- Growth succeeds! `growBytes ≤ s.physMemAvail` makes `.OutOfMemory` unreachable!
      have hg_false : (!decide (newPage + BRK_GUARD_GAP ≤ USER_VA_LIMIT) ||
          !s.mem.canMap (BitVec.ofNat 64 oldPage) (growBytes + BRK_GUARD_GAP)) = false :=
        Bool.eq_false_iff.mpr hguard_fail
      obtain ⟨hg1, hg2⟩ := Bool.or_eq_false_iff.mp hg_false
      have hguard_ok : newPage + BRK_GUARD_GAP ≤ USER_VA_LIMIT ∧
          s.mem.canMap (BitVec.ofNat 64 oldPage) (growBytes + BRK_GUARD_GAP) = true :=
        ⟨of_decide_eq_true (by simpa using hg1), by simpa using hg2⟩
      have hlim_val : USER_VA_LIMIT = 2 ^ 48 := rfl
      have hgap_val : BRK_GUARD_GAP = 256 * PAGE_SIZE := rfl
      have hpg_val : PAGE_SIZE = 4096 := rfl
      have hold_lt64 : oldPage < 2 ^ 64 := by dsimp only [growBytes] at *; omega
      have hold_bv_nat : (BitVec.ofNat 64 oldPage).toNat = oldPage := by
        rw [BitVec.toNat_ofNat, Nat.mod_eq_of_lt hold_lt64]
      have hnowrap : (BitVec.ofNat 64 oldPage).toNat + growBytes ≤ 2 ^ 64 := by
        rw [hold_bv_nat]; dsimp only [growBytes] at *; omega
      have hcanMap_grow : s.mem.canMap (BitVec.ofNat 64 oldPage) growBytes = true := by
        have hsplit := allPerm_add s.mem (fun p => !p.mapped) (BitVec.ofNat 64 oldPage)
          growBytes BRK_GUARD_GAP
        have hcm : s.mem.allPerm (fun p => !p.mapped) (BitVec.ofNat 64 oldPage)
            (growBytes + BRK_GUARD_GAP) = true := hguard_ok.2
        rw [hsplit] at hcm
        exact (Bool.and_eq_true _ _).mp hcm |>.1
      have hphys_le : growBytes ≤ s.physMemAvail := by
        obtain ⟨hle, _⟩ := machineRelProp_sub_phys
          (bf := fragRegs rb ⊙ fragBrk brkStart curBrk ⊙ fragVaSlotsAt g 2)
          (rel_perm (by ac_rfl) hrel_b)
        exact hle
      let mem' := s.mem.mapZero (BitVec.ofNat 64 oldPage) growBytes
      let sOut := ((((s.setBrk rb.x0).setMem mem').setPhysMemAvail
        (s.physMemAvail - growBytes)).writeReg64 Reg.x0 rb.x0).advancePC
      have hstd : Syscall.standard s = sOut := by
        rw [hhd]; unfold execBrk
        rw [readReg64_x0 hrb, hbs, hcur]
        dsimp only
        change (if (rb.x0 == 0#64 || rb.x0.ult brkStart) = true then _
          else if (newPage == oldPage) = true then _
          else if newPage < oldPage then _
          else if (!decide (newPage + BRK_GUARD_GAP ≤ USER_VA_LIMIT) ||
              !s.mem.canMap (BitVec.ofNat 64 oldPage) (growBytes + BRK_GUARD_GAP)) = true then _
          else if (!decide (growBytes ≤ s.physMemAvail)) = true then _
          else sOut) = sOut
        rw [hq_f, hne_pg, hg_false]
        dsimp only [oldPage, newPage, growBytes] at hnlt_pg hphys_le
        dsimp only [sOut, mem', oldPage, newPage, growBytes]
        simp [hnlt_pg, hphys_le]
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
          fragPtsToUninit (BitVec.ofNat 64 oldPage) growBytes ⊙
          fragAnonRange (BitVec.ofNat 64 oldPage) growBytes,
        fun bf hrel => ?_,
        by simp only [ownFrag_op]; exact Iris.BI.or_intro_l⟩
      have hr1 := machineRelProp_setBrk (b' := rb.x0)
        (bf := fragRegs rb ⊙ fragPhysMem growBytes ⊙ fragVaSlotsAt g 2 ⊙ bf)
        (rel_perm (by ac_rfl) hrel)
      have hr2 := machineRelProp_setMem_mapZero_at g (s := s.setBrk rb.x0)
        (base := BitVec.ofNat 64 oldPage) (size := growBytes)
        (bf := fragPhysMem growBytes ⊙ fragRegs rb ⊙ fragBrk brkStart rb.x0 ⊙ bf)
        (Nat.le_trans hgrow_le g.slotBytes_le_maxVmaBytes) hnowrap hcanMap_grow (rel_perm (by ac_rfl) hr1)
      obtain ⟨_, hr3⟩ := machineRelProp_sub_phys (n := growBytes)
        (bf := fragRegs rb ⊙ fragBrk brkStart rb.x0 ⊙
          fragPtsToUninit (BitVec.ofNat 64 oldPage) growBytes ⊙
          fragAnonRange (BitVec.ofNat 64 oldPage) growBytes ⊙ bf)
        (rel_perm (by ac_rfl) hr2)
      rw [show (fragRegs { rb with x0 := rb.x0 } ⊙ fragBrk brkStart rb.x0 ⊙
            fragPtsToUninit (BitVec.ofNat 64 oldPage) growBytes ⊙
            fragAnonRange (BitVec.ofNat 64 oldPage) growBytes) ⊙ bf =
          fragRegs { rb with x0 := rb.x0 } ⊙ fragBrk brkStart rb.x0 ⊙
            fragPtsToUninit (BitVec.ofNat 64 oldPage) growBytes ⊙
            fragAnonRange (BitVec.ofNat 64 oldPage) growBytes ⊙ bf by ac_rfl]
      refine upd_regs hr3 ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
      dsimp only [sOut]
      rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
      change { MachineRegs.ofState s with x0 := rb.x0 } = _
      rw [hrb]

theorem step_sys_brk_raw {pc : BitVec 64} {rb : MachineRegs} {brkStart curBrk : BitVec 64}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_BRK)
    (hne0 : rb.x0 ≠ 0#64)
    (hge_start : rb.x0.ult brkStart = false)
    (hnosh : pageAlignUp curBrk.toNat ≤ pageAlignUp rb.x0.toNat)
    (hgrow36 : pageAlignUp rb.x0.toNat - pageAlignUp curBrk.toNat ≤ 2 ^ 36) :
    let oldPage := pageAlignUp curBrk.toNat
    let newPage := pageAlignUp rb.x0.toNat
    let growBytes := newPage - oldPage
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragBrk brkStart curBrk) ∗
            ownFrag (fragPhysMem growBytes) ∗ ownFrag (fragVaSlots 2))
      iprop((ownFrag (fragRegs { rb with x0 := rb.x0 }) ∗
             ownFrag (fragBrk brkStart rb.x0) ∗
             ownFrag (fragPtsToUninit (BitVec.ofNat 64 oldPage) growBytes) ∗
             ownFrag (fragAnonRange (BitVec.ofNat 64 oldPage) growBytes)) ∨
            (ownFrag (fragRegs { rb with x0 := curBrk }) ∗
             ownFrag (fragBrk brkStart curBrk) ∗
             ownFrag (fragPhysMem growBytes) ∗
             ownFrag (fragVaSlots 2))) :=
  step_sys_brk_raw_at .gib64 halign hnr hne0 hge_start hnosh hgrow36

/-! ## 3. Anonymous `SYS_mmap` (`222`) -/

/-- Anonymous `SYS_mmap` (`222`) with `PROT_NONE` (`0` physical memory charged, `fragVaSlotsAt g 2`
    consumed): always succeeds (`sanitizeMmapAddr = some base`) when `0 < len` and
    `pageAlignUp len ≤ g.slotBytes`. -/
theorem step_sys_mmap_anon_protNone_raw_at (g : VaGranularity) {pc : BitVec 64} {rb : MachineRegs}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hlen_pos : 0 < rb.x1.toNat)
    (hsize : pageAlignUp rb.x1.toNat ≤ g.maxVmaBytes)
    (hprot : rb.x2 = MMAP_PROT_NONE)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON ∨ rb.x3 = MMAP_FLAGS_PRIVATE_ANON_STACK)
    (hoff0 : rb.x5 = 0#64) :
    let size := pageAlignUp rb.x1.toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragVaSlotsAt g 2))
      iprop(∃ base : BitVec 64,
        ⌜MMAP_MIN_ADDR ≤ base.toNat ∧ base.toNat % PAGE_SIZE = 0 ∧
         base.toNat + size ≤ USER_VA_LIMIT⌝ ∗
        ownFrag (fragRegs { rb with x0 := base }) ∗
        ownFrag (fragProtNone base size) ∗
        ownFrag (fragAnonRange base size)) := by
  intro size
  refine rawStepAt4_of_frag (b := fragRegs rb ⊙ fragVaSlotsAt g 2)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := fragVaSlotsAt g 2) hrel_b
  have hr_va : MachineRelProp s (fragVaSlotsAt g 2) :=
    machineRelProp_mono (rel_perm (by ac_rfl) hrel_b) ⟨fragRegs rb, rfl⟩
  obtain ⟨base, hsan, hmin, hpg, hlim, hcanMap⟩ :=
    vaSlotsRel_sanitizeMmapAddr_some_at g (s.oracle.mmap s.oracleIdx) (by decide)
      hr_va.2.2.2.2.2.2.2.2.2.2.2.2.2.1 (pageAlignUp_pos hlen_pos) hsize (pageAlignUp_mod rb.x1.toNat)
  have hlim_val : USER_VA_LIMIT = 2 ^ 48 := rfl
  have hsb_le : g.maxVmaBytes ≤ 2 ^ 36 := g.maxVmaBytes_le_2_36
  have hnowrap : base.toNat + size ≤ 2 ^ 64 := by omega
  have hsize64 : size ≤ 2 ^ 64 := by omega
  let m1 := s.mem.mapZero base size
  let m2 := m1.setPermNonFrozen base size Perm.protNone
  let sOut := (((s.setMem m2).nextOracle).writeReg64 Reg.x0 base).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execMmap s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execMmap s
      rw [readReg64_x8 hrb, hnr]; rfl
    rw [hd]; unfold execMmap
    rw [readReg64_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, readReg64_x5 hrb, hprot, hoff0]
    dsimp only
    have hlen_beq : (rb.x1.toNat == 0) = false := Bool.eq_false_iff.mpr fun h => by
      have := eq_of_beq h; omega
    have hfl_bad : (rb.x3 != MMAP_FLAGS_PRIVATE_ANON && rb.x3 != MMAP_FLAGS_PRIVATE_ANON_STACK &&
        rb.x3 != MMAP_FLAGS_PRIVATE_ANON_FIXED) = false := by
      rcases hflags with hf | hf <;> (rw [hf]; decide)
    have hfl_fix : (rb.x3 == MMAP_FLAGS_PRIVATE_ANON_FIXED) = false := by
      rcases hflags with hf | hf <;> (rw [hf]; decide)
    have hp_bad : (MMAP_PROT_NONE != MMAP_PROT_RW && MMAP_PROT_NONE != MMAP_PROT_NONE) = false := by
      decide
    rw [hp_bad, hfl_bad, hlen_beq, hfl_fix]
    change (if (false || false || (0#64 : BitVec 64) != 0#64) = true then _
      else if false = true then _
      else if false = true then _
      else match sanitizeMmapAddr s.mem (s.oracle.mmap s.oracleIdx) size with
        | some b =>
          if MMAP_PROT_NONE == MMAP_PROT_NONE then
            (((s.setMem ((s.mem.mapZero b size).setPermNonFrozen b size Perm.protNone)).nextOracle).writeReg64
              Reg.x0 b).advancePC
          else _
        | none => _) = sOut
    rw [hsan]
    dsimp only [sOut, m2, m1, size]
    simp
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a hfr
      rw [hstd]
      have hc1 := mapZero_preserves_frozen s.mem base size a hfr
      have hfr1 : (m1.perm a).frozen = true := by dsimp only [m1]; simpa [Mem.perm, hc1] using hfr
      have hc2 := setPermNonFrozen_preserves_frozen m1 base size Perm.protNone a hfr1
      exact hc2.trans hc1
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  rw [heval]
  refine ⟨hrun, by dsimp only [sOut]; simp [CpuState.setMem, CpuState.nextOracle, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := base } ⊙ fragProtNone base size ⊙ fragAnonRange base size,
    fun bf hrel => ?_,
    by
      simp only [ownFrag_op]
      refine Iris.BI.exists_intro_trans base ?_
      exact pure_sep_intro_l ⟨hmin, hpg, hlim⟩ .rfl⟩
  have hm1 := machineRelProp_setMem_mapZero_at (g := g) (s := s) (base := base) (size := size)
    (bf := fragRegs rb ⊙ bf) hsize hnowrap hcanMap (rel_perm (by ac_rfl) hrel)
  obtain ⟨_, _, _, hm2⟩ := machineRelProp_setMem_setPerm (s := s.setMem m1)
    (inTag := false) (outTag := true) (addr := base) (size := size)
    (bf := fragAnonRange base size ⊙ fragRegs rb ⊙ bf) hsize64 hm1
  change MachineRelProp (s.setMem m2)
    (fragProtNone base size ⊙ (fragAnonRange base size ⊙ fragRegs rb ⊙ bf)) at hm2
  have hm3 : MachineRelProp (s.setMem m2).nextOracle
      (fragRegs rb ⊙ fragProtNone base size ⊙ fragAnonRange base size ⊙ bf) :=
    machineRelProp_nextOracle (rel_perm (by ac_rfl) hm2)
  rw [show (fragRegs { rb with x0 := base } ⊙ fragProtNone base size ⊙ fragAnonRange base size) ⊙ bf =
      fragRegs { rb with x0 := base } ⊙ fragProtNone base size ⊙ fragAnonRange base size ⊙ bf by ac_rfl]
  refine upd_regs hm3 ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
  dsimp only [sOut]
  rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
  change { MachineRegs.ofState s with x0 := base } = _
  rw [hrb]

theorem step_sys_mmap_anon_protNone_raw {pc : BitVec 64} {rb : MachineRegs}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hlen_pos : 0 < rb.x1.toNat)
    (hsize36 : pageAlignUp rb.x1.toNat ≤ 2 ^ 36)
    (hprot : rb.x2 = MMAP_PROT_NONE)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON ∨ rb.x3 = MMAP_FLAGS_PRIVATE_ANON_STACK)
    (hoff0 : rb.x5 = 0#64) :
    let size := pageAlignUp rb.x1.toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragVaSlots 2))
      iprop(∃ base : BitVec 64,
        ⌜MMAP_MIN_ADDR ≤ base.toNat ∧ base.toNat % PAGE_SIZE = 0 ∧
         base.toNat + size ≤ USER_VA_LIMIT⌝ ∗
        ownFrag (fragRegs { rb with x0 := base }) ∗
        ownFrag (fragProtNone base size) ∗
        ownFrag (fragAnonRange base size)) :=
  step_sys_mmap_anon_protNone_raw_at .gib64 halign hnr hlen_pos hsize36 hprot hflags hoff0

/-- Anonymous `SYS_mmap` (`222`) with `PROT_READ | PROT_WRITE` (`fragPhysMem size` charged,
    `fragVaSlotsAt g 2` consumed): always succeeds (`sanitizeMmapAddr = some base` and `.OutOfMemory`
    unreachable) when `0 < len` and `pageAlignUp len ≤ g.slotBytes`. -/
theorem step_sys_mmap_anon_rw_raw_at (g : VaGranularity) {pc : BitVec 64} {rb : MachineRegs}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hlen_pos : 0 < rb.x1.toNat)
    (hsize : pageAlignUp rb.x1.toNat ≤ g.maxVmaBytes)
    (hprot : rb.x2 = MMAP_PROT_RW)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON ∨ rb.x3 = MMAP_FLAGS_PRIVATE_ANON_STACK)
    (hoff0 : rb.x5 = 0#64) :
    let size := pageAlignUp rb.x1.toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragPhysMem size) ∗ ownFrag (fragVaSlotsAt g 2))
      iprop(∃ base : BitVec 64,
        ⌜MMAP_MIN_ADDR ≤ base.toNat ∧ base.toNat % PAGE_SIZE = 0 ∧
         base.toNat + size ≤ USER_VA_LIMIT⌝ ∗
        ownFrag (fragRegs { rb with x0 := base }) ∗
        ownFrag (fragPtsToUninit base size) ∗
        ownFrag (fragAnonRange base size)) := by
  intro size
  refine rawStepAt4_of_frag (b := fragRegs rb ⊙ fragPhysMem size ⊙ fragVaSlotsAt g 2)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := fragPhysMem size ⊙ fragVaSlotsAt g 2) hrel_b
  have hr_va : MachineRelProp s (fragVaSlotsAt g 2) :=
    machineRelProp_mono (rel_perm (by ac_rfl) hrel_b) ⟨fragRegs rb ⊙ fragPhysMem size, rfl⟩
  obtain ⟨base, hsan, hmin, hpg, hlim, hcanMap⟩ :=
    vaSlotsRel_sanitizeMmapAddr_some_at g (s.oracle.mmap s.oracleIdx) (by decide)
      hr_va.2.2.2.2.2.2.2.2.2.2.2.2.2.1 (pageAlignUp_pos hlen_pos) hsize (pageAlignUp_mod rb.x1.toNat)
  have hphys_le : size ≤ s.physMemAvail :=
    (machineRelProp_sub_phys (bf := fragRegs rb ⊙ fragVaSlotsAt g 2) (rel_perm (by ac_rfl) hrel_b)).1
  have hlim_val : USER_VA_LIMIT = 2 ^ 48 := rfl
  have hnowrap : base.toNat + size ≤ 2 ^ 64 := by omega
  let m1 := s.mem.mapZero base size
  let sOut := ((((s.setMem m1).setPhysMemAvail (s.physMemAvail - size)).nextOracle).writeReg64
    Reg.x0 base).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execMmap s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execMmap s
      rw [readReg64_x8 hrb, hnr]; rfl
    rw [hd]; unfold execMmap
    rw [readReg64_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, readReg64_x5 hrb, hprot, hoff0]
    dsimp only
    have hlen_beq : (rb.x1.toNat == 0) = false := Bool.eq_false_iff.mpr fun h => by
      have := eq_of_beq h; omega
    have hfl_bad : (rb.x3 != MMAP_FLAGS_PRIVATE_ANON && rb.x3 != MMAP_FLAGS_PRIVATE_ANON_STACK &&
        rb.x3 != MMAP_FLAGS_PRIVATE_ANON_FIXED) = false := by
      rcases hflags with hf | hf <;> (rw [hf]; decide)
    have hfl_fix : (rb.x3 == MMAP_FLAGS_PRIVATE_ANON_FIXED) = false := by
      rcases hflags with hf | hf <;> (rw [hf]; decide)
    have hp_bad : (MMAP_PROT_RW != MMAP_PROT_RW && MMAP_PROT_RW != MMAP_PROT_NONE) = false := by
      decide
    have hp_none : (MMAP_PROT_RW == MMAP_PROT_NONE) = false := by decide
    rw [hp_bad, hfl_bad, hlen_beq, hfl_fix]
    change (if (false || false || (0#64 : BitVec 64) != 0#64) = true then _
      else if false = true then _
      else if false = true then _
      else match sanitizeMmapAddr s.mem (s.oracle.mmap s.oracleIdx) size with
        | some b =>
          if MMAP_PROT_RW == MMAP_PROT_NONE then _
          else if (!decide (size ≤ s.physMemAvail)) = true then _
          else ((((s.setMem (s.mem.mapZero b size)).setPhysMemAvail
            (s.physMemAvail - size)).nextOracle).writeReg64 Reg.x0 b).advancePC
        | none => _) = sOut
    rw [hsan, hp_none]
    dsimp only [size] at hphys_le
    dsimp only [sOut, m1, size]
    simp [hphys_le]
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a hfr
      rw [hstd]
      exact mapZero_preserves_frozen s.mem base size a hfr
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  rw [heval]
  refine ⟨hrun, by dsimp only [sOut]; simp [CpuState.setMem, CpuState.setPhysMemAvail, CpuState.nextOracle, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := base } ⊙ fragPtsToUninit base size ⊙ fragAnonRange base size,
    fun bf hrel => ?_,
    by
      simp only [ownFrag_op]
      refine Iris.BI.exists_intro_trans base ?_
      exact pure_sep_intro_l ⟨hmin, hpg, hlim⟩ .rfl⟩
  have hm1 := machineRelProp_setMem_mapZero_at (g := g) (s := s) (base := base) (size := size)
    (bf := fragPhysMem size ⊙ fragRegs rb ⊙ bf) hsize hnowrap hcanMap (rel_perm (by ac_rfl) hrel)
  obtain ⟨_, hm2⟩ := machineRelProp_sub_phys (n := size)
    (bf := fragRegs rb ⊙ fragPtsToUninit base size ⊙ fragAnonRange base size ⊙ bf)
    (rel_perm (by ac_rfl) hm1)
  have hm3 := machineRelProp_nextOracle hm2
  rw [show (fragRegs { rb with x0 := base } ⊙ fragPtsToUninit base size ⊙ fragAnonRange base size) ⊙ bf =
      fragRegs { rb with x0 := base } ⊙ fragPtsToUninit base size ⊙ fragAnonRange base size ⊙ bf by ac_rfl]
  refine upd_regs hm3 ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
  dsimp only [sOut]
  rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
  change { MachineRegs.ofState s with x0 := base } = _
  rw [hrb]

theorem step_sys_mmap_anon_rw_raw {pc : BitVec 64} {rb : MachineRegs}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hlen_pos : 0 < rb.x1.toNat)
    (hsize36 : pageAlignUp rb.x1.toNat ≤ 2 ^ 36)
    (hprot : rb.x2 = MMAP_PROT_RW)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON ∨ rb.x3 = MMAP_FLAGS_PRIVATE_ANON_STACK)
    (hoff0 : rb.x5 = 0#64) :
    let size := pageAlignUp rb.x1.toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragPhysMem size) ∗ ownFrag (fragVaSlots 2))
      iprop(∃ base : BitVec 64,
        ⌜MMAP_MIN_ADDR ≤ base.toNat ∧ base.toNat % PAGE_SIZE = 0 ∧
         base.toNat + size ≤ USER_VA_LIMIT⌝ ∗
        ownFrag (fragRegs { rb with x0 := base }) ∗
        ownFrag (fragPtsToUninit base size) ∗
        ownFrag (fragAnonRange base size)) :=
  step_sys_mmap_anon_rw_raw_at .gib64 halign hnr hlen_pos hsize36 hprot hflags hoff0

/-- Frame-preserving `mapZero` transition consuming `fragVaSlotsAt g 2` and producing zero-filled
    `fragPtsTo base (.own 1) (List.replicate size 0#8) ⊙ fragAnonRange base size`. -/
theorem machineRelProp_setMem_mapZero_zero_at {g : VaGranularity} {s : State} {base : BitVec 64}
    {size : Nat} {bf : MachineFrag}
    (hsize : size ≤ g.maxVmaBytes)
    (hnowrap : base.toNat + size ≤ 2 ^ 64)
    (hmap : s.mem.canMap base size = true)
    (hrel : MachineRelProp s (fragVaSlotsAt g 2 • bf)) :
    MachineRelProp (s.setMem (s.mem.mapZero base size))
      (fragPtsTo base (.own 1) (List.replicate size 0#8) ⊙ fragAnonRange base size ⊙ bf) := by
  have hsb_le : g.maxVmaBytes ≤ 2 ^ 36 := g.maxVmaBytes_le_2_36
  have hsize64 : size ≤ 2 ^ 64 := by omega
  have hm1 := machineRelProp_setMem_mapZero_at g hsize hnowrap hmap hrel
  rcases hm1 with ⟨hr_regs, hr_tp, hr_data, hr_code, hr_anon, hr_brk, hr_phys,
                   hr_fds, hr_fdc, hr_in, hr_out, hr_err, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
  let bs : List (BitVec 8) := List.replicate size 0#8
  have hbs_len : bs.length = size := List.length_replicate
  have hbs64 : bs.length ≤ 2 ^ 64 := by omega
  refine ⟨hr_regs, hr_tp, ?_, hr_code, hr_anon, hr_brk, hr_phys, hr_fds, hr_fdc,
          hr_in, hr_out, hr_err, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
  intro a c hc
  change (fragPtsTo base (.own 1) bs).dataMem a •
    ((fragAnonRange base size).dataMem a • bf.dataMem a) = some c at hc
  have han_d : (fragAnonRange base size).dataMem a = none := rfl
  rw [han_d, opt_none_op] at hc
  by_cases hidx : (a - base).toNat < bs.length
  · have hidx_sz : (a - base).toNat < size := by omega
    have hfu : (fragPtsToUninit base size).dataMem a = some (.inl (.excl ⟨.uninit⟩)) := by
      simp only [fragPtsToUninit, hsize64, hidx_sz, ↓reduceIte]
    have hframe := dataCellRel_op_uninit_frame_none (m := s.mem.mapZero base size) (a := a)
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
    have hunmapped : (s.mem.perm a).mapped = false := by
      have hp := pointwise_of_allPerm hmap hidx_sz
      rw [ha_eq] at hp; simpa using hp
    have hm'_cell : (s.mem.mapZero base size).cells a =
        some (some (Perm.rw, ({ lazyFree := false, anon := true } : LinuxVmMeta)), 0#8) := by
      change (if (a - base).toNat < size && !(s.mem.perm a).mapped then
        some (some (Perm.rw, ({ lazyFree := false, anon := true } : LinuxVmMeta)), 0#8) else s.mem.cells a) = _
      rw [hunmapped]
      simp only [hidx_sz, decide_true, Bool.not_false, Bool.and_self, ↓reduceIte]
    have hr8 : (s.mem.mapZero base size).read8 a = 0#8 := by
      simp [Mem.read8, hm'_cell]
    have hbs_get : bs[(a - base).toNat]'hidx = 0#8 := by
      simp [bs]
    exact ⟨Iris.DFrac.valid_own_one, bs[(a - base).toNat]'hidx, rfl, hnlf,
      hr8.trans hbs_get.symm, hperm_rw⟩
  · have hidx_sz : ¬ (a - base).toNat < size := by omega
    have hfu : (fragPtsToUninit base size).dataMem a = none := by
      simp only [fragPtsToUninit, hsize64, hidx_sz, ↓reduceIte]
    have hfp : (fragPtsTo base (.own 1) bs).dataMem a = none := by
      simp only [fragPtsTo, hbs64, hidx, ↓reduceIte, ↓reduceDIte]
    rw [hfp, opt_none_op] at hc
    apply hr_data a c
    change (fragPtsToUninit base size).dataMem a •
      ((fragAnonRange base size).dataMem a • bf.dataMem a) = some c
    rw [han_d, opt_none_op, hfu, opt_none_op]; exact hc

theorem machineRelProp_setMem_mapZero_zero {s : State} {base : BitVec 64} {size : Nat}
    {bf : MachineFrag}
    (hsize36 : size ≤ 2 ^ 36)
    (hnowrap : base.toNat + size ≤ 2 ^ 64)
    (hmap : s.mem.canMap base size = true)
    (hrel : MachineRelProp s (fragVaSlots 2 • bf)) :
    MachineRelProp (s.setMem (s.mem.mapZero base size))
      (fragPtsTo base (.own 1) (List.replicate size 0#8) ⊙ fragAnonRange base size ⊙ bf) :=
  machineRelProp_setMem_mapZero_zero_at (g := .gib64) hsize36 hnowrap hmap hrel

/-- Anonymous `SYS_mmap` (`222`) with `PROT_READ | PROT_WRITE` (`fragPhysMem size` charged,
    `fragVaSlotsAt g 2` consumed), exposing Linux's zero-filled
    `fragPtsTo base (.own 1) (List.replicate size 0#8)` pages. -/
theorem step_sys_mmap_anon_rw_zero_raw_at (g : VaGranularity) {pc : BitVec 64} {rb : MachineRegs}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hlen_pos : 0 < rb.x1.toNat)
    (hsize : pageAlignUp rb.x1.toNat ≤ g.maxVmaBytes)
    (hprot : rb.x2 = MMAP_PROT_RW)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON ∨ rb.x3 = MMAP_FLAGS_PRIVATE_ANON_STACK)
    (hoff0 : rb.x5 = 0#64) :
    let size := pageAlignUp rb.x1.toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragPhysMem size) ∗ ownFrag (fragVaSlotsAt g 2))
      iprop(∃ base : BitVec 64,
        ⌜MMAP_MIN_ADDR ≤ base.toNat ∧ base.toNat % PAGE_SIZE = 0 ∧
         base.toNat + size ≤ USER_VA_LIMIT⌝ ∗
        ownFrag (fragRegs { rb with x0 := base }) ∗
        ownFrag (fragPtsTo base (.own 1) (List.replicate size 0#8)) ∗
        ownFrag (fragAnonRange base size)) := by
  intro size
  refine rawStepAt4_of_frag (b := fragRegs rb ⊙ fragPhysMem size ⊙ fragVaSlotsAt g 2)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := fragPhysMem size ⊙ fragVaSlotsAt g 2) hrel_b
  have hr_va : MachineRelProp s (fragVaSlotsAt g 2) :=
    machineRelProp_mono (rel_perm (by ac_rfl) hrel_b) ⟨fragRegs rb ⊙ fragPhysMem size, rfl⟩
  obtain ⟨base, hsan, hmin, hpg, hlim, hcanMap⟩ :=
    vaSlotsRel_sanitizeMmapAddr_some_at g (s.oracle.mmap s.oracleIdx) (by decide)
      hr_va.2.2.2.2.2.2.2.2.2.2.2.2.2.1 (pageAlignUp_pos hlen_pos) hsize (pageAlignUp_mod rb.x1.toNat)
  have hphys_le : size ≤ s.physMemAvail :=
    (machineRelProp_sub_phys (bf := fragRegs rb ⊙ fragVaSlotsAt g 2) (rel_perm (by ac_rfl) hrel_b)).1
  have hlim_val : USER_VA_LIMIT = 2 ^ 48 := rfl
  have hnowrap : base.toNat + size ≤ 2 ^ 64 := by omega
  let m1 := s.mem.mapZero base size
  let sOut := ((((s.setMem m1).setPhysMemAvail (s.physMemAvail - size)).nextOracle).writeReg64
    Reg.x0 base).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execMmap s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execMmap s
      rw [readReg64_x8 hrb, hnr]; rfl
    rw [hd]; unfold execMmap
    rw [readReg64_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, readReg64_x5 hrb, hprot, hoff0]
    dsimp only
    have hlen_beq : (rb.x1.toNat == 0) = false := Bool.eq_false_iff.mpr fun h => by
      have := eq_of_beq h; omega
    have hfl_bad : (rb.x3 != MMAP_FLAGS_PRIVATE_ANON && rb.x3 != MMAP_FLAGS_PRIVATE_ANON_STACK &&
        rb.x3 != MMAP_FLAGS_PRIVATE_ANON_FIXED) = false := by
      rcases hflags with hf | hf <;> (rw [hf]; decide)
    have hfl_fix : (rb.x3 == MMAP_FLAGS_PRIVATE_ANON_FIXED) = false := by
      rcases hflags with hf | hf <;> (rw [hf]; decide)
    have hp_bad : (MMAP_PROT_RW != MMAP_PROT_RW && MMAP_PROT_RW != MMAP_PROT_NONE) = false := by
      decide
    have hp_none : (MMAP_PROT_RW == MMAP_PROT_NONE) = false := by decide
    rw [hp_bad, hfl_bad, hlen_beq, hfl_fix]
    change (if (false || false || (0#64 : BitVec 64) != 0#64) = true then _
      else if false = true then _
      else if false = true then _
      else match sanitizeMmapAddr s.mem (s.oracle.mmap s.oracleIdx) size with
        | some b =>
          if MMAP_PROT_RW == MMAP_PROT_NONE then _
          else if (!decide (size ≤ s.physMemAvail)) = true then _
          else ((((s.setMem (s.mem.mapZero b size)).setPhysMemAvail
            (s.physMemAvail - size)).nextOracle).writeReg64 Reg.x0 b).advancePC
        | none => _) = sOut
    rw [hsan, hp_none]
    dsimp only [size] at hphys_le
    dsimp only [sOut, m1, size]
    simp [hphys_le]
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a hfr
      rw [hstd]
      exact mapZero_preserves_frozen s.mem base size a hfr
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  rw [heval]
  let zbs := List.replicate size 0#8
  refine ⟨hrun, by dsimp only [sOut]; simp [CpuState.setMem, CpuState.setPhysMemAvail, CpuState.nextOracle, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := base } ⊙ fragPtsTo base (.own 1) zbs ⊙ fragAnonRange base size,
    fun bf hrel => ?_,
    by
      simp only [ownFrag_op]
      refine Iris.BI.exists_intro_trans base ?_
      exact pure_sep_intro_l ⟨hmin, hpg, hlim⟩ .rfl⟩
  have hm1 := machineRelProp_setMem_mapZero_zero_at (g := g) (s := s) (base := base) (size := size)
    (bf := fragPhysMem size ⊙ fragRegs rb ⊙ bf) hsize hnowrap hcanMap (rel_perm (by ac_rfl) hrel)
  obtain ⟨_, hm2⟩ := machineRelProp_sub_phys (n := size)
    (bf := fragRegs rb ⊙ fragPtsTo base (.own 1) zbs ⊙ fragAnonRange base size ⊙ bf)
    (rel_perm (by ac_rfl) hm1)
  have hm3 := machineRelProp_nextOracle hm2
  rw [show (fragRegs { rb with x0 := base } ⊙ fragPtsTo base (.own 1) zbs ⊙ fragAnonRange base size) ⊙ bf =
      fragRegs { rb with x0 := base } ⊙ fragPtsTo base (.own 1) zbs ⊙ fragAnonRange base size ⊙ bf by ac_rfl]
  refine upd_regs hm3 ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
  dsimp only [sOut]
  rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
  change { MachineRegs.ofState s with x0 := base } = _
  rw [hrb]

theorem step_sys_mmap_anon_rw_zero_raw {pc : BitVec 64} {rb : MachineRegs}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hlen_pos : 0 < rb.x1.toNat)
    (hsize36 : pageAlignUp rb.x1.toNat ≤ 2 ^ 36)
    (hprot : rb.x2 = MMAP_PROT_RW)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON ∨ rb.x3 = MMAP_FLAGS_PRIVATE_ANON_STACK)
    (hoff0 : rb.x5 = 0#64) :
    let size := pageAlignUp rb.x1.toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragPhysMem size) ∗ ownFrag (fragVaSlots 2))
      iprop(∃ base : BitVec 64,
        ⌜MMAP_MIN_ADDR ≤ base.toNat ∧ base.toNat % PAGE_SIZE = 0 ∧
         base.toNat + size ≤ USER_VA_LIMIT⌝ ∗
        ownFrag (fragRegs { rb with x0 := base }) ∗
        ownFrag (fragPtsTo base (.own 1) (List.replicate size 0#8)) ∗
        ownFrag (fragAnonRange base size)) :=
  step_sys_mmap_anon_rw_zero_raw_at .gib64 halign hnr hlen_pos hsize36 hprot hflags hoff0

theorem machineRelProp_of_eq_except_vaSlots {s : State} {f g : MachineFrag}
    (hrel : MachineRelProp s f)
    (heq : ({ g with os := { g.os with vaSlots := f.vaSlots } } : MachineFrag) = f)
    (hvas : VaSlotsRel s.mem g.vaSlots) :
    MachineRelProp s g := by
  rw [← heq] at hrel
  rcases hrel with ⟨h1, h2, h3, h4, h5, h6, h7, h8, h9, h10, h11, h12, h13, _, h15, h16, h17, h18, h19⟩
  exact ⟨h1, h2, h3, h4, h5, h6, h7, h8, h9, h10, h11, h12, h13, hvas, h15, h16, h17, h18, h19⟩

theorem machineRelProp_insert_vmaToken_at {g : VaGranularity} {s : State} {addr : BitVec 64}
    {size : Nat} {f : MachineFrag}
    (hrel : MachineRelProp s f)
    (hvas : VaSlotsRel s.mem ((fragVmaTokenAt g addr size).vaSlots • f.vaSlots)) :
    MachineRelProp s (fragVmaTokenAt g addr size • f) := by
  refine machineRelProp_of_eq_except_vaSlots hrel ?_ hvas
  refine MachineFrag.ext ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ rfl ?_ ?_ ?_ ?_ ?_ ?_ ?_
  all_goals simp [fragVmaTokenAt, opt_none_op, dfun_none_op, natAdd_zero_op, exclBound_none_op]

theorem machineRelProp_insert_vmaToken {s : State} {addr : BitVec 64} {size : Nat} {f : MachineFrag}
    (hrel : MachineRelProp s f)
    (hvas : VaSlotsRel s.mem ((fragVmaToken addr size).vaSlots • f.vaSlots)) :
    MachineRelProp s (fragVmaToken addr size • f) :=
  machineRelProp_insert_vmaToken_at (g := .gib64) hrel hvas

theorem machineRelProp_insert_vaSlots_at {g : VaGranularity} {s : State} {k : Nat}
    {f : MachineFrag}
    (hrel : MachineRelProp s f)
    (hvas : VaSlotsRel s.mem ((fragVaSlotsAt g k).vaSlots • f.vaSlots)) :
    MachineRelProp s (fragVaSlotsAt g k • f) := by
  refine machineRelProp_of_eq_except_vaSlots hrel ?_ hvas
  refine MachineFrag.ext ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ rfl ?_ ?_ ?_ ?_ ?_ ?_ ?_
  all_goals simp [fragVaSlotsAt, opt_none_op, dfun_none_op, natAdd_zero_op, exclBound_none_op]

theorem machineRelProp_insert_vaSlots {s : State} {k : Nat} {f : MachineFrag}
    (hrel : MachineRelProp s f)
    (hvas : VaSlotsRel s.mem ((fragVaSlots k).vaSlots • f.vaSlots)) :
    MachineRelProp s (fragVaSlots k • f) :=
  machineRelProp_insert_vaSlots_at (g := .gib64) hrel hvas

theorem machineRelProp_setMem_mapZero_vma_at {g : VaGranularity} {s : State} {base : BitVec 64}
    {size : Nat} {bf : MachineFrag}
    (hpos : 0 < size)
    (hsize : size ≤ g.maxVmaBytes)
    (hnowrap : base.toNat + size ≤ 2 ^ 64)
    (hmap : s.mem.canMap base size = true)
    (hrel : MachineRelProp s (fragVaSlotsAt g 2 • bf)) :
    MachineRelProp (s.setMem (s.mem.mapZero base size))
      (fragPtsToUninit base size ⊙ fragAnonRange base size ⊙ fragVmaTokenAt g base size ⊙ bf) := by
  have hm0 := machineRelProp_setMem_mapZero_at g hsize hnowrap hmap hrel
  have hr_vas_in : VaSlotsRel s.mem ((fragVaSlotsAt g 2).vaSlots • bf.vaSlots) :=
    hrel.2.2.2.2.2.2.2.2.2.2.2.2.2.1
  have hvas_out : VaSlotsRel (s.mem.mapZero base size)
      ((fragVmaTokenAt g base size).vaSlots •
        (fragPtsToUninit base size ⊙ fragAnonRange base size ⊙ bf).vaSlots) := by
    have hbf_eq : (fragPtsToUninit base size ⊙ fragAnonRange base size ⊙ bf).vaSlots = bf.vaSlots := by
      simp [fragPtsToUninit, fragAnonRange, vaAccount_zero_op]
    rw [hbf_eq]
    exact vaSlotsRel_issue_vmaToken_at g hr_vas_in hpos hsize hnowrap fun a hout hp0 => by
      have hnidx := not_sub_lt_of_outside hnowrap hout
      have hc : (s.mem.mapZero base size).cells a = s.mem.cells a := by
        change (if (a - base).toNat < size && !(s.mem.perm a).mapped then
          _ else s.mem.cells a) = _
        simp only [hnidx, decide_false, Bool.false_and, Bool.false_eq_true, ↓reduceIte]
      simpa [Mem.perm, hc] using hp0
  exact rel_perm (by ac_rfl) (machineRelProp_insert_vmaToken_at hm0 hvas_out)

theorem machineRelProp_setMem_mapZero_vma {s : State} {base : BitVec 64} {size : Nat}
    {bf : MachineFrag}
    (hpos : 0 < size)
    (hsize36 : size ≤ 2 ^ 36)
    (hnowrap : base.toNat + size ≤ 2 ^ 64)
    (hmap : s.mem.canMap base size = true)
    (hrel : MachineRelProp s (fragVaSlots 2 • bf)) :
    MachineRelProp (s.setMem (s.mem.mapZero base size))
      (fragPtsToUninit base size ⊙ fragAnonRange base size ⊙ fragVmaToken base size ⊙ bf) :=
  machineRelProp_setMem_mapZero_vma_at (g := .gib64) hpos hsize36 hnowrap hmap hrel

theorem machineRelProp_setMem_mapZero_zero_vma_at {g : VaGranularity} {s : State} {base : BitVec 64}
    {size : Nat} {bf : MachineFrag}
    (hpos : 0 < size)
    (hsize : size ≤ g.maxVmaBytes)
    (hnowrap : base.toNat + size ≤ 2 ^ 64)
    (hmap : s.mem.canMap base size = true)
    (hrel : MachineRelProp s (fragVaSlotsAt g 2 • bf)) :
    MachineRelProp (s.setMem (s.mem.mapZero base size))
      (fragPtsTo base (.own 1) (List.replicate size 0#8) ⊙ fragAnonRange base size ⊙
       fragVmaTokenAt g base size ⊙ bf) := by
  have hm0 := machineRelProp_setMem_mapZero_zero_at hsize hnowrap hmap hrel
  have hr_vas_in : VaSlotsRel s.mem ((fragVaSlotsAt g 2).vaSlots • bf.vaSlots) :=
    hrel.2.2.2.2.2.2.2.2.2.2.2.2.2.1
  have hvas_out : VaSlotsRel (s.mem.mapZero base size)
      ((fragVmaTokenAt g base size).vaSlots •
        (fragPtsTo base (.own 1) (List.replicate size 0#8) ⊙ fragAnonRange base size ⊙ bf).vaSlots) := by
    have hbf_eq : (fragPtsTo base (.own 1) (List.replicate size 0#8) ⊙
        fragAnonRange base size ⊙ bf).vaSlots = bf.vaSlots := by
      simp [fragPtsTo, fragAnonRange, vaAccount_zero_op]
    rw [hbf_eq]
    exact vaSlotsRel_issue_vmaToken_at g hr_vas_in hpos hsize hnowrap fun a hout hp0 => by
      have hnidx := not_sub_lt_of_outside hnowrap hout
      have hc : (s.mem.mapZero base size).cells a = s.mem.cells a := by
        change (if (a - base).toNat < size && !(s.mem.perm a).mapped then
          _ else s.mem.cells a) = _
        simp only [hnidx, decide_false, Bool.false_and, Bool.false_eq_true, ↓reduceIte]
      simpa [Mem.perm, hc] using hp0
  exact rel_perm (by ac_rfl) (machineRelProp_insert_vmaToken_at hm0 hvas_out)

theorem machineRelProp_setMem_mapZero_zero_vma {s : State} {base : BitVec 64} {size : Nat}
    {bf : MachineFrag}
    (hpos : 0 < size)
    (hsize36 : size ≤ 2 ^ 36)
    (hnowrap : base.toNat + size ≤ 2 ^ 64)
    (hmap : s.mem.canMap base size = true)
    (hrel : MachineRelProp s (fragVaSlots 2 • bf)) :
    MachineRelProp (s.setMem (s.mem.mapZero base size))
      (fragPtsTo base (.own 1) (List.replicate size 0#8) ⊙ fragAnonRange base size ⊙
       fragVmaToken base size ⊙ bf) :=
  machineRelProp_setMem_mapZero_zero_vma_at (g := .gib64) hpos hsize36 hnowrap hmap hrel

private theorem execMmap_anon_rw_eval {s : State} {rb : MachineRegs} {base : BitVec 64}
    (hrb : MachineRegs.ofState s = rb)
    (hnr : rb.x8 = SYS_MMAP)
    (hlen_pos : 0 < rb.x1.toNat)
    (hprot : rb.x2 = MMAP_PROT_RW)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON ∨ rb.x3 = MMAP_FLAGS_PRIVATE_ANON_STACK)
    (hoff0 : rb.x5 = 0#64)
    (hsan : sanitizeMmapAddr s.mem (s.oracle.mmap s.oracleIdx) (pageAlignUp rb.x1.toNat) = some base)
    (hphys_le : pageAlignUp rb.x1.toNat ≤ s.physMemAvail) :
    let size := pageAlignUp rb.x1.toNat
    Program.pureMem.evalInst (.system false 0#16) s =
      ((((s.setMem (s.mem.mapZero base size)).setPhysMemAvail
        (s.physMemAvail - size)).nextOracle).writeReg64 Reg.x0 base).advancePC := by
  intro size
  let sOut := ((((s.setMem (s.mem.mapZero base size)).setPhysMemAvail
    (s.physMemAvail - size)).nextOracle).writeReg64 Reg.x0 base).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execMmap s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execMmap s
      rw [readReg64_x8 hrb, hnr]; rfl
    rw [hd]; unfold execMmap
    rw [readReg64_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, readReg64_x5 hrb, hprot, hoff0]
    dsimp only
    have hlen_beq : (rb.x1.toNat == 0) = false := Bool.eq_false_iff.mpr fun h => by
      have := eq_of_beq h; omega
    have hfl_bad : (rb.x3 != MMAP_FLAGS_PRIVATE_ANON && rb.x3 != MMAP_FLAGS_PRIVATE_ANON_STACK &&
        rb.x3 != MMAP_FLAGS_PRIVATE_ANON_FIXED) = false := by
      rcases hflags with hf | hf <;> (rw [hf]; decide)
    have hfl_fix : (rb.x3 == MMAP_FLAGS_PRIVATE_ANON_FIXED) = false := by
      rcases hflags with hf | hf <;> (rw [hf]; decide)
    have hp_bad : (MMAP_PROT_RW != MMAP_PROT_RW && MMAP_PROT_RW != MMAP_PROT_NONE) = false := by decide
    have hp_none : (MMAP_PROT_RW == MMAP_PROT_NONE) = false := by decide
    rw [hp_bad, hfl_bad, hlen_beq, hfl_fix]
    change (if (false || false || (0#64 : BitVec 64) != 0#64) = true then _
      else if false = true then _
      else if false = true then _
      else match sanitizeMmapAddr s.mem (s.oracle.mmap s.oracleIdx) size with
        | some b =>
          if MMAP_PROT_RW == MMAP_PROT_NONE then _
          else if (!decide (size ≤ s.physMemAvail)) = true then _
          else ((((s.setMem (s.mem.mapZero b size)).setPhysMemAvail
            (s.physMemAvail - size)).nextOracle).writeReg64 Reg.x0 b).advancePC
        | none => _) = sOut
    rw [hsan, hp_none]
    dsimp only [sOut, size] at hphys_le ⊢
    simp [hphys_le]
  change evalSvc Syscall.standard s = sOut
  rw [evalSvc_eq_of_preserves_frozen]
  · exact hstd
  · intro a hfr; rw [hstd]; exact mapZero_preserves_frozen s.mem base size a hfr
  · rw [hstd]; rfl
  · rw [hstd]; rfl

theorem step_sys_mmap_anon_rw_vma_raw_at (g : VaGranularity) {pc : BitVec 64} {rb : MachineRegs}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hlen_pos : 0 < rb.x1.toNat)
    (hsize : pageAlignUp rb.x1.toNat ≤ g.maxVmaBytes)
    (hprot : rb.x2 = MMAP_PROT_RW)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON ∨ rb.x3 = MMAP_FLAGS_PRIVATE_ANON_STACK)
    (hoff0 : rb.x5 = 0#64) :
    let size := pageAlignUp rb.x1.toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragPhysMem size) ∗ ownFrag (fragVaSlotsAt g 2))
      iprop(∃ base : BitVec 64,
        ⌜MMAP_MIN_ADDR ≤ base.toNat ∧ base.toNat % PAGE_SIZE = 0 ∧
         base.toNat + size ≤ USER_VA_LIMIT⌝ ∗
        ownFrag (fragRegs { rb with x0 := base }) ∗
        ownFrag (fragPtsToUninit base size) ∗
        ownFrag (fragAnonRange base size) ∗
        ownFrag (fragVmaTokenAt g base size)) := by
  intro size
  refine rawStepAt4_of_frag (b := fragRegs rb ⊙ fragPhysMem size ⊙ fragVaSlotsAt g 2)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := fragPhysMem size ⊙ fragVaSlotsAt g 2) hrel_b
  have hr_va : MachineRelProp s (fragVaSlotsAt g 2) :=
    machineRelProp_mono (rel_perm (by ac_rfl) hrel_b) ⟨fragRegs rb ⊙ fragPhysMem size, rfl⟩
  obtain ⟨base, hsan, hmin, hpg, hlim, hcanMap⟩ :=
    vaSlotsRel_sanitizeMmapAddr_some_at g (s.oracle.mmap s.oracleIdx) (by decide)
      hr_va.2.2.2.2.2.2.2.2.2.2.2.2.2.1 (pageAlignUp_pos hlen_pos) hsize (pageAlignUp_mod rb.x1.toNat)
  have hphys_le : size ≤ s.physMemAvail :=
    (machineRelProp_sub_phys (bf := fragRegs rb ⊙ fragVaSlotsAt g 2) (rel_perm (by ac_rfl) hrel_b)).1
  have hlim_val : USER_VA_LIMIT = 2 ^ 48 := rfl
  have hnowrap : base.toNat + size ≤ 2 ^ 64 := by omega
  rw [execMmap_anon_rw_eval hrb hnr hlen_pos hprot hflags hoff0 hsan hphys_le]
  refine ⟨hrun, by simp [CpuState.setMem, CpuState.setPhysMemAvail, CpuState.nextOracle, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := base } ⊙ fragPtsToUninit base size ⊙ fragAnonRange base size ⊙ fragVmaTokenAt g base size,
    fun bf hrel => ?_,
    by
      simp only [ownFrag_op]
      refine Iris.BI.exists_intro_trans base ?_
      exact pure_sep_intro_l ⟨hmin, hpg, hlim⟩ .rfl⟩
  have hm1 := machineRelProp_setMem_mapZero_vma_at (g := g) (s := s) (base := base) (size := size)
    (bf := fragPhysMem size ⊙ fragRegs rb ⊙ bf) (pageAlignUp_pos hlen_pos) hsize hnowrap hcanMap
    (rel_perm (by ac_rfl) hrel)
  obtain ⟨_, hm2⟩ := machineRelProp_sub_phys (n := size)
    (bf := fragRegs rb ⊙ fragPtsToUninit base size ⊙ fragAnonRange base size ⊙ fragVmaTokenAt g base size ⊙ bf)
    (rel_perm (by ac_rfl) hm1)
  have hm3 := machineRelProp_nextOracle hm2
  rw [show (fragRegs { rb with x0 := base } ⊙ fragPtsToUninit base size ⊙
        fragAnonRange base size ⊙ fragVmaTokenAt g base size) ⊙ bf =
      fragRegs { rb with x0 := base } ⊙ fragPtsToUninit base size ⊙
        fragAnonRange base size ⊙ fragVmaTokenAt g base size ⊙ bf by ac_rfl]
  refine upd_regs hm3 ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
  rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
  change { MachineRegs.ofState s with x0 := base } = _
  rw [hrb]

theorem step_sys_mmap_anon_rw_vma_raw {pc : BitVec 64} {rb : MachineRegs}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hlen_pos : 0 < rb.x1.toNat)
    (hsize36 : pageAlignUp rb.x1.toNat ≤ 2 ^ 36)
    (hprot : rb.x2 = MMAP_PROT_RW)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON ∨ rb.x3 = MMAP_FLAGS_PRIVATE_ANON_STACK)
    (hoff0 : rb.x5 = 0#64) :
    let size := pageAlignUp rb.x1.toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragPhysMem size) ∗ ownFrag (fragVaSlots 2))
      iprop(∃ base : BitVec 64,
        ⌜MMAP_MIN_ADDR ≤ base.toNat ∧ base.toNat % PAGE_SIZE = 0 ∧
         base.toNat + size ≤ USER_VA_LIMIT⌝ ∗
        ownFrag (fragRegs { rb with x0 := base }) ∗
        ownFrag (fragPtsToUninit base size) ∗
        ownFrag (fragAnonRange base size) ∗
        ownFrag (fragVmaToken base size)) :=
  step_sys_mmap_anon_rw_vma_raw_at .gib64 halign hnr hlen_pos hsize36 hprot hflags hoff0

theorem step_sys_mmap_anon_rw_zero_vma_raw_at (g : VaGranularity) {pc : BitVec 64}
    {rb : MachineRegs}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hlen_pos : 0 < rb.x1.toNat)
    (hsize : pageAlignUp rb.x1.toNat ≤ g.maxVmaBytes)
    (hprot : rb.x2 = MMAP_PROT_RW)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON ∨ rb.x3 = MMAP_FLAGS_PRIVATE_ANON_STACK)
    (hoff0 : rb.x5 = 0#64) :
    let size := pageAlignUp rb.x1.toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragPhysMem size) ∗ ownFrag (fragVaSlotsAt g 2))
      iprop(∃ base : BitVec 64,
        ⌜MMAP_MIN_ADDR ≤ base.toNat ∧ base.toNat % PAGE_SIZE = 0 ∧
         base.toNat + size ≤ USER_VA_LIMIT⌝ ∗
        ownFrag (fragRegs { rb with x0 := base }) ∗
        ownFrag (fragPtsTo base (.own 1) (List.replicate size 0#8)) ∗
        ownFrag (fragAnonRange base size) ∗
        ownFrag (fragVmaTokenAt g base size)) := by
  intro size
  refine rawStepAt4_of_frag (b := fragRegs rb ⊙ fragPhysMem size ⊙ fragVaSlotsAt g 2)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := fragPhysMem size ⊙ fragVaSlotsAt g 2) hrel_b
  have hr_va : MachineRelProp s (fragVaSlotsAt g 2) :=
    machineRelProp_mono (rel_perm (by ac_rfl) hrel_b) ⟨fragRegs rb ⊙ fragPhysMem size, rfl⟩
  obtain ⟨base, hsan, hmin, hpg, hlim, hcanMap⟩ :=
    vaSlotsRel_sanitizeMmapAddr_some_at g (s.oracle.mmap s.oracleIdx) (by decide)
      hr_va.2.2.2.2.2.2.2.2.2.2.2.2.2.1 (pageAlignUp_pos hlen_pos) hsize (pageAlignUp_mod rb.x1.toNat)
  have hphys_le : size ≤ s.physMemAvail :=
    (machineRelProp_sub_phys (bf := fragRegs rb ⊙ fragVaSlotsAt g 2) (rel_perm (by ac_rfl) hrel_b)).1
  have hlim_val : USER_VA_LIMIT = 2 ^ 48 := rfl
  have hnowrap : base.toNat + size ≤ 2 ^ 64 := by omega
  rw [execMmap_anon_rw_eval hrb hnr hlen_pos hprot hflags hoff0 hsan hphys_le]
  let zbs := List.replicate size 0#8
  refine ⟨hrun, by simp [CpuState.setMem, CpuState.setPhysMemAvail, CpuState.nextOracle, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := base } ⊙ fragPtsTo base (.own 1) zbs ⊙ fragAnonRange base size ⊙ fragVmaTokenAt g base size,
    fun bf hrel => ?_,
    by
      simp only [ownFrag_op]
      refine Iris.BI.exists_intro_trans base ?_
      exact pure_sep_intro_l ⟨hmin, hpg, hlim⟩ .rfl⟩
  have hm1 := machineRelProp_setMem_mapZero_zero_vma_at (g := g) (s := s) (base := base) (size := size)
    (bf := fragPhysMem size ⊙ fragRegs rb ⊙ bf) (pageAlignUp_pos hlen_pos) hsize hnowrap hcanMap
    (rel_perm (by ac_rfl) hrel)
  obtain ⟨_, hm2⟩ := machineRelProp_sub_phys (n := size)
    (bf := fragRegs rb ⊙ fragPtsTo base (.own 1) zbs ⊙ fragAnonRange base size ⊙ fragVmaTokenAt g base size ⊙ bf)
    (rel_perm (by ac_rfl) hm1)
  have hm3 := machineRelProp_nextOracle hm2
  rw [show (fragRegs { rb with x0 := base } ⊙ fragPtsTo base (.own 1) zbs ⊙
        fragAnonRange base size ⊙ fragVmaTokenAt g base size) ⊙ bf =
      fragRegs { rb with x0 := base } ⊙ fragPtsTo base (.own 1) zbs ⊙
        fragAnonRange base size ⊙ fragVmaTokenAt g base size ⊙ bf by ac_rfl]
  refine upd_regs hm3 ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
  rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
  change { MachineRegs.ofState s with x0 := base } = _
  rw [hrb]

theorem step_sys_mmap_anon_rw_zero_vma_raw {pc : BitVec 64} {rb : MachineRegs}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hlen_pos : 0 < rb.x1.toNat)
    (hsize36 : pageAlignUp rb.x1.toNat ≤ 2 ^ 36)
    (hprot : rb.x2 = MMAP_PROT_RW)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON ∨ rb.x3 = MMAP_FLAGS_PRIVATE_ANON_STACK)
    (hoff0 : rb.x5 = 0#64) :
    let size := pageAlignUp rb.x1.toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragPhysMem size) ∗ ownFrag (fragVaSlots 2))
      iprop(∃ base : BitVec 64,
        ⌜MMAP_MIN_ADDR ≤ base.toNat ∧ base.toNat % PAGE_SIZE = 0 ∧
         base.toNat + size ≤ USER_VA_LIMIT⌝ ∗
        ownFrag (fragRegs { rb with x0 := base }) ∗
        ownFrag (fragPtsTo base (.own 1) (List.replicate size 0#8)) ∗
        ownFrag (fragAnonRange base size) ∗
        ownFrag (fragVmaToken base size)) :=
  step_sys_mmap_anon_rw_zero_vma_raw_at .gib64 halign hnr hlen_pos hsize36 hprot hflags hoff0

/-! ## 4. Spatial Range Disjointness (`ownFrag_*`) -/

private theorem bv64_toNat_sub_of_le_vm {x y : BitVec 64} (h : y.toNat ≤ x.toNat) :
    (x - y).toNat = x.toNat - y.toNat := by
  have hx := x.isLt
  have hy := y.isLt
  rw [BitVec.toNat_sub]
  have heq : 2 ^ 64 - y.toNat + x.toNat = (x.toNat - y.toNat) + 1 * 2 ^ 64 := by omega
  rw [heq, Nat.add_mul_mod_self_right, Nat.mod_eq_of_lt (by omega)]

/-- Pairwise spatial disjointness for exclusive byte ranges (`fragProtNone` / `fragPtsToUninit`). -/
theorem ownFrag_fragDataExcl_disjoint {tag1 tag2 : Bool} {a1 a2 : BitVec 64} {n1 n2 : Nat} :
    iprop(ownFrag (fragDataExcl tag1 a1 n1) ∗ ownFrag (fragDataExcl tag2 a2 n2)) ⊢
      ⌜n1 = 0 ∨ n2 = 0 ∨ a1.toNat + n1 ≤ a2.toNat ∨ a2.toNat + n2 ≤ a1.toNat⌝ := by
  rw [← ownFrag_op]
  apply ownFrag_pure_of_rel
  intro s hrel
  by_cases hn1 : n1 = 0
  · exact Or.inl hn1
  · by_cases hn2 : n2 = 0
    · exact Or.inr (Or.inl hn2)
    · by_cases h12 : a1.toNat + n1 ≤ a2.toNat
      · exact Or.inr (Or.inr (Or.inl h12))
      · by_cases h21 : a2.toNat + n2 ≤ a1.toNat
        · exact Or.inr (Or.inr (Or.inr h21))
        · exfalso
          have hr1 : MachineRelProp s (fragDataExcl tag1 a1 n1) :=
            machineRelProp_mono hrel ⟨_, rfl⟩
          have hr2 : MachineRelProp s (fragDataExcl tag2 a2 n2) :=
            machineRelProp_mono hrel ⟨_, Iris.CMRA.comm⟩
          by_cases hlen1 : n1 ≤ 2 ^ 64
          · by_cases hlen2 : n2 ≤ 2 ^ 64
            · let a : BitVec 64 := if a1.toNat ≤ a2.toNat then a2 else a1
              have hidx1 : (a - a1).toNat < n1 := by
                dsimp only [a]
                by_cases hle : a1.toNat ≤ a2.toNat
                · simp only [hle, ↓reduceIte]
                  rw [bv64_toNat_sub_of_le_vm hle]; omega
                · simp only [hle, ↓reduceIte, BitVec.sub_self]
                  change 0 < n1; omega
              have hidx2 : (a - a2).toNat < n2 := by
                dsimp only [a]
                by_cases hle : a1.toNat ≤ a2.toNat
                · simp only [hle, ↓reduceIte, BitVec.sub_self]
                  change 0 < n2; omega
                · simp only [hle, ↓reduceIte]
                  rw [bv64_toNat_sub_of_le_vm (by omega)]; omega
              have hf1 : (fragDataExcl tag1 a1 n1).dataMem a =
                  some (.inl (.excl ⟨dataExclTagOfBool tag1⟩)) := by
                cases tag1 <;>
                  simp only [fragDataExcl, dataExclTagOfBool, fragProtNone, fragPtsToUninit,
                    Bool.false_eq_true, hlen1, hidx1, ↓reduceIte]
              have hf2 : (fragDataExcl tag2 a2 n2).dataMem a =
                  some (.inl (.excl ⟨dataExclTagOfBool tag2⟩)) := by
                cases tag2 <;>
                  simp only [fragDataExcl, dataExclTagOfBool, fragProtNone, fragPtsToUninit,
                    Bool.false_eq_true, hlen2, hidx2, ↓reduceIte]
              have hv : ✓ ((fragDataExcl tag1 a1 n1 • fragDataExcl tag2 a2 n2).dataMem a) :=
                (machineRelProp_valid hrel).2.2.1 a
              change ✓ ((fragDataExcl tag1 a1 n1).dataMem a • (fragDataExcl tag2 a2 n2).dataMem a) at hv
              rw [hf1, hf2] at hv
              exact hv
            · have hd0 : (fragDataExcl tag2 a2 n2).dataMem 0#64 = some .invalid := by
                cases tag2 <;> simp [fragDataExcl, fragProtNone, fragPtsToUninit, hlen2]
              exact hr2.2.2.1 0#64 .invalid hd0
          · have hd0 : (fragDataExcl tag1 a1 n1).dataMem 0#64 = some .invalid := by
              cases tag1 <;> simp [fragDataExcl, fragProtNone, fragPtsToUninit, hlen1]
            exact hr1.2.2.1 0#64 .invalid hd0

theorem ownFrag_fragProtNone_disjoint {a1 a2 : BitVec 64} {n1 n2 : Nat} :
    iprop(ownFrag (fragProtNone a1 n1) ∗ ownFrag (fragProtNone a2 n2)) ⊢
      ⌜n1 = 0 ∨ n2 = 0 ∨ a1.toNat + n1 ≤ a2.toNat ∨ a2.toNat + n2 ≤ a1.toNat⌝ :=
  ownFrag_fragDataExcl_disjoint (tag1 := true) (tag2 := true)

theorem ownFrag_fragPtsToUninit_disjoint_protNone {a1 a2 : BitVec 64} {n1 n2 : Nat} :
    iprop(ownFrag (fragPtsToUninit a1 n1) ∗ ownFrag (fragProtNone a2 n2)) ⊢
      ⌜n1 = 0 ∨ n2 = 0 ∨ a1.toNat + n1 ≤ a2.toNat ∨ a2.toNat + n2 ≤ a1.toNat⌝ :=
  ownFrag_fragDataExcl_disjoint (tag1 := false) (tag2 := true)

theorem ownFrag_fragPtsToUninit_disjoint_uninit {a1 a2 : BitVec 64} {n1 n2 : Nat} :
    iprop(ownFrag (fragPtsToUninit a1 n1) ∗ ownFrag (fragPtsToUninit a2 n2)) ⊢
      ⌜n1 = 0 ∨ n2 = 0 ∨ a1.toNat + n1 ≤ a2.toNat ∨ a2.toNat + n2 ≤ a1.toNat⌝ :=
  ownFrag_fragDataExcl_disjoint (tag1 := false) (tag2 := false)

theorem ownFrag_fragPtsTo_disjoint_protNone {a1 a2 : BitVec 64} {dq : Iris.DFrac}
    {bs : List (BitVec 8)} {n2 : Nat} :
    iprop(ownFrag (fragPtsTo a1 dq bs) ∗ ownFrag (fragProtNone a2 n2)) ⊢
      ⌜bs.length = 0 ∨ n2 = 0 ∨ a1.toNat + bs.length ≤ a2.toNat ∨ a2.toNat + n2 ≤ a1.toNat⌝ := by
  rw [← ownFrag_op]
  apply ownFrag_pure_of_rel
  intro s hrel
  by_cases hbs : bs.length = 0
  · exact Or.inl hbs
  · by_cases hn2 : n2 = 0
    · exact Or.inr (Or.inl hn2)
    · by_cases h12 : a1.toNat + bs.length ≤ a2.toNat
      · exact Or.inr (Or.inr (Or.inl h12))
      · by_cases h21 : a2.toNat + n2 ≤ a1.toNat
        · exact Or.inr (Or.inr (Or.inr h21))
        · exfalso
          have hr1 : MachineRelProp s (fragPtsTo a1 dq bs) :=
            machineRelProp_mono hrel ⟨_, rfl⟩
          have hr2 : MachineRelProp s (fragProtNone a2 n2) :=
            machineRelProp_mono hrel ⟨_, Iris.CMRA.comm⟩
          obtain ⟨hlen1, _⟩ := machineRelProp_fragPtsTo_read8 hr1
          by_cases hlen2 : n2 ≤ 2 ^ 64
          · let a : BitVec 64 := if a1.toNat ≤ a2.toNat then a2 else a1
            have hidx1 : (a - a1).toNat < bs.length := by
              dsimp only [a]
              by_cases hle : a1.toNat ≤ a2.toNat
              · simp only [hle, ↓reduceIte]
                rw [bv64_toNat_sub_of_le_vm hle]; omega
              · simp only [hle, ↓reduceIte, BitVec.sub_self]
                change 0 < bs.length; omega
            have hidx2 : (a - a2).toNat < n2 := by
              dsimp only [a]
              by_cases hle : a1.toNat ≤ a2.toNat
              · simp only [hle, ↓reduceIte, BitVec.sub_self]
                change 0 < n2; omega
              · simp only [hle, ↓reduceIte]
                rw [bv64_toNat_sub_of_le_vm (by omega)]; omega
            have hf1 : (fragPtsTo a1 dq bs).dataMem a =
                some (.inr (dq, Iris.toAgree (DiscreteVal.mk (bs[(a - a1).toNat]'hidx1)))) := by
              simp only [fragPtsTo, hlen1, hidx1, ↓reduceIte, ↓reduceDIte]
            have hf2 : (fragProtNone a2 n2).dataMem a =
                some (.inl (.excl (DiscreteVal.mk .protNone))) := by
              simp only [fragProtNone, hlen2, hidx2, ↓reduceIte]
            have hv : ✓ ((fragPtsTo a1 dq bs • fragProtNone a2 n2).dataMem a) :=
              (machineRelProp_valid hrel).2.2.1 a
            change ✓ ((fragPtsTo a1 dq bs).dataMem a • (fragProtNone a2 n2).dataMem a) at hv
            rw [hf1, hf2] at hv
            exact hv
          · have hd0 : (fragProtNone a2 n2).dataMem 0#64 = some .invalid := by
              simp [fragProtNone, hlen2]
            exact hr2.2.2.1 0#64 .invalid hd0

/-! ## 5. Contiguous 3-Slot (`≤ 6 GiB`) `.gib2` Anonymous `SYS_mmap` -/


/-- Frame-preserving `mapZero` transition for `size ≤ 3 * VaGranularity.gib2.slotBytes` consuming
    `fragVaSlotsAt .gib2 4` and producing `fragPtsToUninit base size ⊙ fragAnonRange base size`. -/
theorem machineRelProp_setMem_mapZero_triple_gib2 {s : State} {base : BitVec 64}
    {size : Nat} {bf : MachineFrag}
    (hsize_le : size ≤ 3 * VaGranularity.gib2.slotBytes)
    (hnowrap : base.toNat + size ≤ 2 ^ 64)
    (hmap : s.mem.canMap base size = true)
    (hrel : MachineRelProp s (fragVaSlotsAt .gib2 4 • bf)) :
    MachineRelProp (s.setMem (s.mem.mapZero base size))
      (fragPtsToUninit base size ⊙ fragAnonRange base size ⊙ bf) := by
  have hsb_le : VaGranularity.gib2.slotBytes ≤ 2 ^ 36 := by decide
  have hsize64 : size ≤ 2 ^ 64 := by omega
  rcases hrel with ⟨hr_regs, hr_tp, hr_data, hr_code, hr_anon, hr_brk, hr_phys,
                    hr_fds, hr_fdc, hr_in, hr_out, hr_err, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
  let m' := s.mem.mapZero base size
  have hdata_bf : ∀ a c, bf.dataMem a = some c → DataCellRel s.mem a c := hr_data
  have hcode_bf : ∀ a ag, bf.codeMem a = some ag →
      ∃ b : BitVec 8, ag = Iris.toAgree ⟨b⟩ ∧
        s.mem.perm a = some Perm.rx ∧ s.mem.isLazyFree a = false ∧ s.mem.read8 a = b := hr_code
  have hanon_bf : ∀ a ag, bf.anonMem a = some ag →
      ag = Iris.toAgree ⟨true⟩ ∧ ((s.mem.perm a).mapped = true → s.mem.isAnon a = true) := hr_anon
  refine ⟨hr_regs,
          hr_tp,
          ?_,
          ?_,
          ?_,
          hr_brk,
          by simpa [fragVaSlotsAt, fragPtsToUninit, fragAnonRange, CpuState.setMem, CpuState.physMemAvail, natAdd_zero_op] using hr_phys,
          hr_fds,
          by simpa [fragVaSlotsAt, fragPtsToUninit, fragAnonRange, CpuState.setMem, CpuState.fs, natAdd_zero_op] using hr_fdc,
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
  · intro a c hc
    change ((fragPtsToUninit base size).dataMem a • ((fragAnonRange base size).dataMem a • bf.dataMem a)) = some c at hc
    have han_d : (fragAnonRange base size).dataMem a = none := rfl
    rw [han_d, opt_none_op] at hc
    by_cases hidx : (a - base).toNat < size
    · have ha_eq : base + BitVec.ofNat 64 (a - base).toNat = a := by
        have h1 : BitVec.ofNat 64 (a - base).toNat = a - base :=
          (BitVec.ofNat_toNat 64 (a - base)).trans (BitVec.setWidth_eq _)
        rw [h1, BitVec.add_comm base, BitVec.sub_add_cancel]
      have hunmapped : (s.mem.perm a).mapped = false := by
        have hp := pointwise_of_allPerm hmap hidx
        rw [ha_eq] at hp; simpa using hp
      have hbf_none : bf.dataMem a = none := by
        cases hbfa : bf.dataMem a with
        | none => rfl
        | some c0 =>
          have hm := dataCellRel_mapped (hdata_bf a c0 hbfa)
          rw [hm] at hunmapped; cases hunmapped
      have hfu : (fragPtsToUninit base size).dataMem a = some (.inl (.excl ⟨.uninit⟩)) := by
        simp only [fragPtsToUninit, hsize64, hidx, ↓reduceIte]
      rw [hfu, hbf_none] at hc
      injection hc with hc_eq; subst hc_eq
      have hm'_cell : m'.cells a =
          some (some (Perm.rw, ({ lazyFree := false, anon := true } : LinuxVmMeta)), 0#8) := by
        change (if (a - base).toNat < size && !(s.mem.perm a).mapped then
          some (some (Perm.rw, ({ lazyFree := false, anon := true } : LinuxVmMeta)), 0#8) else s.mem.cells a) = _
        rw [hunmapped]
        simp only [hidx, decide_true, Bool.not_false, Bool.and_self, ↓reduceIte]
      show m'.perm a = some Perm.rw ∧ m'.isLazyFree a = false
      simp [Mem.perm, Mem.isLazyFree, hm'_cell]
    · have hfu : (fragPtsToUninit base size).dataMem a = none := by
        simp only [fragPtsToUninit, hsize64, hidx, ↓reduceIte]
      rw [hfu, opt_none_op] at hc
      have hm'_cell : m'.cells a = s.mem.cells a := by
        change (if (a - base).toNat < size && !(s.mem.perm a).mapped then
          _ else s.mem.cells a) = _
        simp only [hidx, decide_false, Bool.false_and, Bool.false_eq_true, ↓reduceIte]
      exact dataCellRel_congr_cells hm'_cell (hdata_bf a c hc)
  · intro a ag hc
    exact codeMem_rel_of_preserves_frozen (mapZero_preserves_frozen s.mem base size) hcode_bf a ag hc
  · intro a ag hc
    change ((fragPtsToUninit base size).anonMem a • ((fragAnonRange base size).anonMem a • bf.anonMem a)) = some ag at hc
    have hfu_a : (fragPtsToUninit base size).anonMem a = none := rfl
    rw [hfu_a, opt_none_op] at hc
    by_cases hidx : (a - base).toNat < size
    · have ha_eq : base + BitVec.ofNat 64 (a - base).toNat = a := by
        have h1 : BitVec.ofNat 64 (a - base).toNat = a - base :=
          (BitVec.ofNat_toNat 64 (a - base)).trans (BitVec.setWidth_eq _)
        rw [h1, BitVec.add_comm base, BitVec.sub_add_cancel]
      have hunmapped : (s.mem.perm a).mapped = false := by
        have hp := pointwise_of_allPerm hmap hidx
        rw [ha_eq] at hp; simpa using hp
      have hm'_cell : m'.cells a =
          some (some (Perm.rw, ({ lazyFree := false, anon := true } : LinuxVmMeta)), 0#8) := by
        change (if (a - base).toNat < size && !(s.mem.perm a).mapped then
          some (some (Perm.rw, ({ lazyFree := false, anon := true } : LinuxVmMeta)), 0#8) else s.mem.cells a) = _
        rw [hunmapped]
        simp only [hidx, decide_true, Bool.not_false, Bool.and_self, ↓reduceIte]
      have hm'_anon : m'.isAnon a = true := by simp [Mem.isAnon, hm'_cell]
      have hfan : (fragAnonRange base size).anonMem a = some (Iris.toAgree (DiscreteVal.mk true)) := by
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
    · have hfan : (fragAnonRange base size).anonMem a = none := by
        simp only [MachineFragFor.anonMem, fragAnonRange, hsize64, hidx, ↓reduceIte]
      rw [hfan, opt_none_op] at hc
      have hm'_cell : m'.cells a = s.mem.cells a := by
        change (if (a - base).toNat < size && !(s.mem.perm a).mapped then
          _ else s.mem.cells a) = _
        simp only [hidx, decide_false, Bool.false_and, Bool.false_eq_true, ↓reduceIte]
      obtain ⟨hag, han⟩ := hanon_bf a ag hc
      refine ⟨hag, fun hmp => ?_⟩
      dsimp only [m'] at hm'_cell
      have hmp0 : (s.mem.perm a).mapped = true := by
        simpa [CpuState.setMem, Mem.perm, hm'_cell] using hmp
      simpa [CpuState.setMem, Mem.isAnon, hm'_cell] using han hmp0
  · have hout_va : (fragPtsToUninit base size ⊙ fragAnonRange base size ⊙ bf).vaSlots = bf.vaSlots := by
      simp [fragPtsToUninit, fragAnonRange, vaAccount_zero_op]
    rw [hout_va]
    exact vaSlotsRel_preserve_after_map3_gib2 hr_vas hsize_le fun a hout hp0 => by
      have hnidx := not_sub_lt_of_outside hnowrap hout
      have hc : m'.cells a = s.mem.cells a := by
        change (if (a - base).toNat < size && !(s.mem.perm a).mapped then
          _ else s.mem.cells a) = _
        simp only [hnidx, decide_false, Bool.false_and, Bool.false_eq_true, ↓reduceIte]
      dsimp only [m'] at hc
      simpa [CpuState.setMem, Mem.perm, hc] using hp0

/-- Frame-preserving `mapZero` transition for `size ≤ 3 * VaGranularity.gib2.slotBytes` consuming
    `fragVaSlotsAt .gib2 4` and producing zero-filled
    `fragPtsTo base (.own 1) (List.replicate size 0#8) ⊙ fragAnonRange base size`. -/
theorem machineRelProp_setMem_mapZero_zero_triple_gib2 {s : State} {base : BitVec 64}
    {size : Nat} {bf : MachineFrag}
    (hsize : size ≤ 3 * VaGranularity.gib2.slotBytes)
    (hnowrap : base.toNat + size ≤ 2 ^ 64)
    (hmap : s.mem.canMap base size = true)
    (hrel : MachineRelProp s (fragVaSlotsAt .gib2 4 • bf)) :
    MachineRelProp (s.setMem (s.mem.mapZero base size))
      (fragPtsTo base (.own 1) (List.replicate size 0#8) ⊙ fragAnonRange base size ⊙ bf) := by
  have hsb_le : VaGranularity.gib2.slotBytes ≤ 2 ^ 36 := by decide
  have hsize64 : size ≤ 2 ^ 64 := by omega
  have hm1 := machineRelProp_setMem_mapZero_triple_gib2 hsize hnowrap hmap hrel
  rcases hm1 with ⟨hr_regs, hr_tp, hr_data, hr_code, hr_anon, hr_brk, hr_phys,
                   hr_fds, hr_fdc, hr_in, hr_out, hr_err, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
  let bs : List (BitVec 8) := List.replicate size 0#8
  have hbs_len : bs.length = size := List.length_replicate
  have hbs64 : bs.length ≤ 2 ^ 64 := by omega
  refine ⟨hr_regs, hr_tp, ?_, hr_code, hr_anon, hr_brk, hr_phys, hr_fds, hr_fdc,
          hr_in, hr_out, hr_err, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
  intro a c hc
  change (fragPtsTo base (.own 1) bs).dataMem a •
    ((fragAnonRange base size).dataMem a • bf.dataMem a) = some c at hc
  have han_d : (fragAnonRange base size).dataMem a = none := rfl
  rw [han_d, opt_none_op] at hc
  by_cases hidx : (a - base).toNat < bs.length
  · have hidx_sz : (a - base).toNat < size := by omega
    have hfu : (fragPtsToUninit base size).dataMem a = some (.inl (.excl ⟨.uninit⟩)) := by
      simp only [fragPtsToUninit, hsize64, hidx_sz, ↓reduceIte]
    have hframe := dataCellRel_op_uninit_frame_none (m := s.mem.mapZero base size) (a := a)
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
    have hunmapped : (s.mem.perm a).mapped = false := by
      have hp := pointwise_of_allPerm hmap hidx_sz
      rw [ha_eq] at hp; simpa using hp
    have hm'_cell : (s.mem.mapZero base size).cells a =
        some (some (Perm.rw, ({ lazyFree := false, anon := true } : LinuxVmMeta)), 0#8) := by
      change (if (a - base).toNat < size && !(s.mem.perm a).mapped then
        some (some (Perm.rw, ({ lazyFree := false, anon := true } : LinuxVmMeta)), 0#8) else s.mem.cells a) = _
      rw [hunmapped]
      simp only [hidx_sz, decide_true, Bool.not_false, Bool.and_self, ↓reduceIte]
    have hr8 : (s.mem.mapZero base size).read8 a = 0#8 := by
      simp [Mem.read8, hm'_cell]
    have hbs_get : bs[(a - base).toNat]'hidx = 0#8 := by
      simp [bs]
    exact ⟨Iris.DFrac.valid_own_one, bs[(a - base).toNat]'hidx, rfl, hnlf,
      hr8.trans hbs_get.symm, hperm_rw⟩
  · have hidx_sz : ¬ (a - base).toNat < size := by omega
    have hfu : (fragPtsToUninit base size).dataMem a = none := by
      simp only [fragPtsToUninit, hsize64, hidx_sz, ↓reduceIte]
    have hfp : (fragPtsTo base (.own 1) bs).dataMem a = none := by
      simp only [fragPtsTo, hbs64, hidx, ↓reduceIte, ↓reduceDIte]
    rw [hfp, opt_none_op] at hc
    apply hr_data a c
    change (fragPtsToUninit base size).dataMem a •
      ((fragAnonRange base size).dataMem a • bf.dataMem a) = some c
    rw [han_d, opt_none_op, hfu, opt_none_op]; exact hc

/-- Anonymous `SYS_mmap` (`222`) with `PROT_READ | PROT_WRITE` up to `3 * VaGranularity.gib2.slotBytes`
    (`6 GiB`) under `87380 ≤ k + 4` `.gib2` pigeonhole reserve: consumes `4` `.gib2` slots (leaving
    `fragVaSlotsAt .gib2 k`) and produces `fragPtsToUninit base size ⊙ fragAnonRange base size`. -/
theorem step_sys_mmap_anon_rw_gib2_triple_raw {pc : BitVec 64} {rb : MachineRegs} {k : Nat}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hlen_pos : 0 < rb.x1.toNat)
    (hsize : pageAlignUp rb.x1.toNat ≤ 3 * VaGranularity.gib2.slotBytes)
    (hprot : rb.x2 = MMAP_PROT_RW)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON ∨ rb.x3 = MMAP_FLAGS_PRIVATE_ANON_STACK)
    (hoff0 : rb.x5 = 0#64)
    (hk : 87380 ≤ k + 4) :
    let size := pageAlignUp rb.x1.toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragPhysMem size) ∗
            ownFrag (fragVaSlotsAt .gib2 (k + 4)))
      iprop(∃ base : BitVec 64,
        ⌜MMAP_MIN_ADDR ≤ base.toNat ∧ base.toNat % PAGE_SIZE = 0 ∧
         base.toNat + size ≤ USER_VA_LIMIT⌝ ∗
        ownFrag (fragRegs { rb with x0 := base }) ∗
        ownFrag (fragPtsToUninit base size) ∗
        ownFrag (fragAnonRange base size) ∗
        ownFrag (fragVaSlotsAt .gib2 k)) := by
  intro size
  refine rawStepAt4_of_frag (b := fragRegs rb ⊙ fragPhysMem size ⊙ fragVaSlotsAt .gib2 (k + 4))
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := fragPhysMem size ⊙ fragVaSlotsAt .gib2 (k + 4)) hrel_b
  have hr_va : MachineRelProp s (fragVaSlotsAt .gib2 (k + 4)) :=
    machineRelProp_mono (rel_perm (by ac_rfl) hrel_b) ⟨fragRegs rb ⊙ fragPhysMem size, rfl⟩
  obtain ⟨base, hsan, hmin, hpg, hlim, hcanMap⟩ :=
    vaSlotsRel_sanitizeMmapAddr_some_gib2_triple (s.oracle.mmap s.oracleIdx) hk
      hr_va.2.2.2.2.2.2.2.2.2.2.2.2.2.1 (pageAlignUp_pos hlen_pos) hsize (pageAlignUp_mod rb.x1.toNat)
  have hphys_le : size ≤ s.physMemAvail :=
    (machineRelProp_sub_phys (bf := fragRegs rb ⊙ fragVaSlotsAt .gib2 (k + 4))
      (rel_perm (by ac_rfl) hrel_b)).1
  have hlim_val : USER_VA_LIMIT = 2 ^ 48 := rfl
  have hnowrap : base.toNat + size ≤ 2 ^ 64 := by omega
  let m1 := s.mem.mapZero base size
  let sOut := ((((s.setMem m1).setPhysMemAvail (s.physMemAvail - size)).nextOracle).writeReg64
    Reg.x0 base).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execMmap s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execMmap s
      rw [readReg64_x8 hrb, hnr]; rfl
    rw [hd]; unfold execMmap
    rw [readReg64_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, readReg64_x5 hrb, hprot, hoff0]
    dsimp only
    have hlen_beq : (rb.x1.toNat == 0) = false := Bool.eq_false_iff.mpr fun h => by
      have := eq_of_beq h; omega
    have hfl_bad : (rb.x3 != MMAP_FLAGS_PRIVATE_ANON && rb.x3 != MMAP_FLAGS_PRIVATE_ANON_STACK &&
        rb.x3 != MMAP_FLAGS_PRIVATE_ANON_FIXED) = false := by
      rcases hflags with hf | hf <;> (rw [hf]; decide)
    have hfl_fix : (rb.x3 == MMAP_FLAGS_PRIVATE_ANON_FIXED) = false := by
      rcases hflags with hf | hf <;> (rw [hf]; decide)
    have hp_bad : (MMAP_PROT_RW != MMAP_PROT_RW && MMAP_PROT_RW != MMAP_PROT_NONE) = false := by
      decide
    have hp_none : (MMAP_PROT_RW == MMAP_PROT_NONE) = false := by decide
    rw [hp_bad, hfl_bad, hlen_beq, hfl_fix]
    change (if (false || false || (0#64 : BitVec 64) != 0#64) = true then _
      else if false = true then _
      else if false = true then _
      else match sanitizeMmapAddr s.mem (s.oracle.mmap s.oracleIdx) size with
        | some b =>
          if MMAP_PROT_RW == MMAP_PROT_NONE then _
          else if (!decide (size ≤ s.physMemAvail)) = true then _
          else ((((s.setMem (s.mem.mapZero b size)).setPhysMemAvail
            (s.physMemAvail - size)).nextOracle).writeReg64 Reg.x0 b).advancePC
        | none => _) = sOut
    rw [hsan, hp_none]
    dsimp only [size] at hphys_le
    dsimp only [sOut, m1, size]
    simp [hphys_le]
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a hfr; rw [hstd]; exact mapZero_preserves_frozen s.mem base size a hfr
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  rw [heval]
  refine ⟨hrun, by dsimp only [sOut]; simp [CpuState.setMem, CpuState.setPhysMemAvail, CpuState.nextOracle, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := base } ⊙ fragPtsToUninit base size ⊙
      fragAnonRange base size ⊙ fragVaSlotsAt .gib2 k,
    fun bf hrel => ?_,
    by
      simp only [ownFrag_op]
      refine Iris.BI.exists_intro_trans base ?_
      exact pure_sep_intro_l ⟨hmin, hpg, hlim⟩ .rfl⟩
  have hrel_split : MachineRelProp s
      (fragVaSlotsAt .gib2 4 ⊙ (fragPhysMem size ⊙ fragRegs rb ⊙ fragVaSlotsAt .gib2 k ⊙ bf)) := by
    have hsplit : fragVaSlotsAt .gib2 (k + 4) = fragVaSlotsAt .gib2 4 ⊙ fragVaSlotsAt .gib2 k := by
      rw [Nat.add_comm k 4, fragVaSlotsAt_add]
    rw [hsplit] at hrel
    exact rel_perm (by ac_rfl) hrel
  have hm1 := machineRelProp_setMem_mapZero_triple_gib2 (s := s) (base := base) (size := size)
    (bf := fragPhysMem size ⊙ fragRegs rb ⊙ fragVaSlotsAt .gib2 k ⊙ bf)
    hsize hnowrap hcanMap hrel_split
  obtain ⟨_, hm2⟩ := machineRelProp_sub_phys (n := size)
    (bf := fragRegs rb ⊙ fragPtsToUninit base size ⊙ fragAnonRange base size ⊙
      fragVaSlotsAt .gib2 k ⊙ bf)
    (rel_perm (by ac_rfl) hm1)
  have hm3 := machineRelProp_nextOracle hm2
  rw [show (fragRegs { rb with x0 := base } ⊙ fragPtsToUninit base size ⊙
        fragAnonRange base size ⊙ fragVaSlotsAt .gib2 k) ⊙ bf =
      fragRegs { rb with x0 := base } ⊙ fragPtsToUninit base size ⊙
        fragAnonRange base size ⊙ fragVaSlotsAt .gib2 k ⊙ bf by ac_rfl]
  refine upd_regs hm3 ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
  dsimp only [sOut]
  rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
  change { MachineRegs.ofState s with x0 := base } = _
  rw [hrb]

/-- Anonymous `SYS_mmap` (`222`) with `PROT_READ | PROT_WRITE` up to `3 * VaGranularity.gib2.slotBytes`
    (`6 GiB`) under `87380 ≤ k + 4` `.gib2` pigeonhole reserve: consumes `4` `.gib2` slots (leaving
    `fragVaSlotsAt .gib2 k`) and exposes zero-filled `fragPtsTo base (.own 1) (List.replicate size 0#8)`. -/
theorem step_sys_mmap_anon_rw_zero_gib2_triple_raw {pc : BitVec 64} {rb : MachineRegs} {k : Nat}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hlen_pos : 0 < rb.x1.toNat)
    (hsize : pageAlignUp rb.x1.toNat ≤ 3 * VaGranularity.gib2.slotBytes)
    (hprot : rb.x2 = MMAP_PROT_RW)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON ∨ rb.x3 = MMAP_FLAGS_PRIVATE_ANON_STACK)
    (hoff0 : rb.x5 = 0#64)
    (hk : 87380 ≤ k + 4) :
    let size := pageAlignUp rb.x1.toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragPhysMem size) ∗
            ownFrag (fragVaSlotsAt .gib2 (k + 4)))
      iprop(∃ base : BitVec 64,
        ⌜MMAP_MIN_ADDR ≤ base.toNat ∧ base.toNat % PAGE_SIZE = 0 ∧
         base.toNat + size ≤ USER_VA_LIMIT⌝ ∗
        ownFrag (fragRegs { rb with x0 := base }) ∗
        ownFrag (fragPtsTo base (.own 1) (List.replicate size 0#8)) ∗
        ownFrag (fragAnonRange base size) ∗
        ownFrag (fragVaSlotsAt .gib2 k)) := by
  intro size
  refine rawStepAt4_of_frag (b := fragRegs rb ⊙ fragPhysMem size ⊙ fragVaSlotsAt .gib2 (k + 4))
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := fragPhysMem size ⊙ fragVaSlotsAt .gib2 (k + 4)) hrel_b
  have hr_va : MachineRelProp s (fragVaSlotsAt .gib2 (k + 4)) :=
    machineRelProp_mono (rel_perm (by ac_rfl) hrel_b) ⟨fragRegs rb ⊙ fragPhysMem size, rfl⟩
  obtain ⟨base, hsan, hmin, hpg, hlim, hcanMap⟩ :=
    vaSlotsRel_sanitizeMmapAddr_some_gib2_triple (s.oracle.mmap s.oracleIdx) hk
      hr_va.2.2.2.2.2.2.2.2.2.2.2.2.2.1 (pageAlignUp_pos hlen_pos) hsize (pageAlignUp_mod rb.x1.toNat)
  have hphys_le : size ≤ s.physMemAvail :=
    (machineRelProp_sub_phys (bf := fragRegs rb ⊙ fragVaSlotsAt .gib2 (k + 4))
      (rel_perm (by ac_rfl) hrel_b)).1
  have hlim_val : USER_VA_LIMIT = 2 ^ 48 := rfl
  have hnowrap : base.toNat + size ≤ 2 ^ 64 := by omega
  let m1 := s.mem.mapZero base size
  let sOut := ((((s.setMem m1).setPhysMemAvail (s.physMemAvail - size)).nextOracle).writeReg64
    Reg.x0 base).advancePC
  have hstd : Syscall.standard s = sOut := by
    have hd : Syscall.standard s = execMmap s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execMmap s
      rw [readReg64_x8 hrb, hnr]; rfl
    rw [hd]; unfold execMmap
    rw [readReg64_x1 hrb, readReg64_x2 hrb, readReg64_x3 hrb, readReg64_x5 hrb, hprot, hoff0]
    dsimp only
    have hlen_beq : (rb.x1.toNat == 0) = false := Bool.eq_false_iff.mpr fun h => by
      have := eq_of_beq h; omega
    have hfl_bad : (rb.x3 != MMAP_FLAGS_PRIVATE_ANON && rb.x3 != MMAP_FLAGS_PRIVATE_ANON_STACK &&
        rb.x3 != MMAP_FLAGS_PRIVATE_ANON_FIXED) = false := by
      rcases hflags with hf | hf <;> (rw [hf]; decide)
    have hfl_fix : (rb.x3 == MMAP_FLAGS_PRIVATE_ANON_FIXED) = false := by
      rcases hflags with hf | hf <;> (rw [hf]; decide)
    have hp_bad : (MMAP_PROT_RW != MMAP_PROT_RW && MMAP_PROT_RW != MMAP_PROT_NONE) = false := by
      decide
    have hp_none : (MMAP_PROT_RW == MMAP_PROT_NONE) = false := by decide
    rw [hp_bad, hfl_bad, hlen_beq, hfl_fix]
    change (if (false || false || (0#64 : BitVec 64) != 0#64) = true then _
      else if false = true then _
      else if false = true then _
      else match sanitizeMmapAddr s.mem (s.oracle.mmap s.oracleIdx) size with
        | some b =>
          if MMAP_PROT_RW == MMAP_PROT_NONE then _
          else if (!decide (size ≤ s.physMemAvail)) = true then _
          else ((((s.setMem (s.mem.mapZero b size)).setPhysMemAvail
            (s.physMemAvail - size)).nextOracle).writeReg64 Reg.x0 b).advancePC
        | none => _) = sOut
    rw [hsan, hp_none]
    dsimp only [size] at hphys_le
    dsimp only [sOut, m1, size]
    simp [hphys_le]
  have heval : Program.pureMem.evalInst (.system false 0#16) s = sOut := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a hfr; rw [hstd]; exact mapZero_preserves_frozen s.mem base size a hfr
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  rw [heval]
  let zbs := List.replicate size 0#8
  refine ⟨hrun, by dsimp only [sOut]; simp [CpuState.setMem, CpuState.setPhysMemAvail, CpuState.nextOracle, CpuState.advancePC, CpuState.writeReg64, hpc],
    fragRegs { rb with x0 := base } ⊙ fragPtsTo base (.own 1) zbs ⊙
      fragAnonRange base size ⊙ fragVaSlotsAt .gib2 k,
    fun bf hrel => ?_,
    by
      simp only [ownFrag_op]
      refine Iris.BI.exists_intro_trans base ?_
      exact pure_sep_intro_l ⟨hmin, hpg, hlim⟩ .rfl⟩
  have hrel_split : MachineRelProp s
      (fragVaSlotsAt .gib2 4 ⊙ (fragPhysMem size ⊙ fragRegs rb ⊙ fragVaSlotsAt .gib2 k ⊙ bf)) := by
    have hsplit : fragVaSlotsAt .gib2 (k + 4) = fragVaSlotsAt .gib2 4 ⊙ fragVaSlotsAt .gib2 k := by
      rw [Nat.add_comm k 4, fragVaSlotsAt_add]
    rw [hsplit] at hrel
    exact rel_perm (by ac_rfl) hrel
  have hm1 := machineRelProp_setMem_mapZero_zero_triple_gib2 (s := s) (base := base)
    (size := size) (bf := fragPhysMem size ⊙ fragRegs rb ⊙ fragVaSlotsAt .gib2 k ⊙ bf)
    hsize hnowrap hcanMap hrel_split
  obtain ⟨_, hm2⟩ := machineRelProp_sub_phys (n := size)
    (bf := fragRegs rb ⊙ fragPtsTo base (.own 1) zbs ⊙ fragAnonRange base size ⊙
      fragVaSlotsAt .gib2 k ⊙ bf)
    (rel_perm (by ac_rfl) hm1)
  have hm3 := machineRelProp_nextOracle hm2
  rw [show (fragRegs { rb with x0 := base } ⊙ fragPtsTo base (.own 1) zbs ⊙
        fragAnonRange base size ⊙ fragVaSlotsAt .gib2 k) ⊙ bf =
      fragRegs { rb with x0 := base } ⊙ fragPtsTo base (.own 1) zbs ⊙
        fragAnonRange base size ⊙ fragVaSlotsAt .gib2 k ⊙ bf by ac_rfl]
  refine upd_regs hm3 ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl
  dsimp only [sOut]
  rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
  change { MachineRegs.ofState s with x0 := base } = _
  rw [hrb]

end Carbon
