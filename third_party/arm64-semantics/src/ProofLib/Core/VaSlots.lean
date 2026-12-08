/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Core.World
public import Arm64.Trusted.Syscalls.Mm.Mmap

/-!
# Virtual-Address Interval-Gap Accounting & Non-OOM Placement (`ProofLib.Core.VaSlots`)

- **Layer / Role**: Internal soundness model (`ProofLib:Core`).
- **Purpose**: Proves the core invariants of `vaSlotsAt` / `vmaTokenAt` via interval-gap pigeonhole
  accounting in `[2 ^ 38, 2 ^ 48)`:
  1. **Non-OOM (`findUnmappedArea` / `sanitizeMmapAddr`)**: Holding `vaSlotsAt g k` with `0 < k`
     guarantees an unmapped page-aligned window of size `g.maxVmaBytes`, ensuring `sanitizeMmapAddr`
     succeeds for every page-aligned `0 < size ≤ g.maxVmaBytes` (and for `≤ 3 * 2 ^ 31` at `.gib2`
     when `87380 ≤ k`), regardless of adversarial oracle hints.
  2. **Bounded Slot Consumption & Redeemable VMA Tokens**: Standard anonymous `mmap` (`≤ g.maxVmaBytes`)
     consumes `2` VA slots (minting a redeemable `vmaTokenAt g base size`), `munmap` redeems
     `vmaTokenAt` for `2` VA slots, and `mremap` atomically replaces `vmaTokenAt` in-place.
  3. **Initial `ElfImage.loadState` Supply (`g.initSupply`)**: When all mappings at or above
     `2 ^ 38` lie inside a single stack window of size `≤ 2 * g.slotBytes`, `freeVaSlotsAt g m`
     provides `g.initSupply` initial credits.
-/

@[expose] public section

set_option autoImplicit false

namespace Carbon

open Arm64

/-! ## 1. Initial Window Predicate & `freeVaSlotsAt` -/

/-- `m` is completely unmapped at or above `2 ^ 38` outside a single stack window of width
    `≤ 2 * g.slotBytes`. -/
def HasVaWindowAt (g : VaGranularity) (m : Memory) : Prop :=
  ∃ (stackLo stackSize : Nat),
    stackSize ≤ 2 * g.slotBytes ∧
    ∀ a : BitVec 64, 2 ^ 38 ≤ a.toNat →
      (a.toNat < stackLo ∨ stackLo + stackSize ≤ a.toNat) → m.perm a = none

/-- Initial virtual-address slot supply available from `m` at granularity `g`. -/
noncomputable def freeVaSlotsAt (g : VaGranularity) (m : Memory) : Nat :=
  @ite _ (HasVaWindowAt g m) (Classical.propDecidable _) g.initSupply 0

/-- Initial virtual-address slot supply available from `m` at `.gib64`. -/
noncomputable abbrev freeVaSlots (m : Memory) : Nat :=
  freeVaSlotsAt .gib64 m

/-- Whenever every address `≥ 2 ^ 38` outside a single window `[stackBaseNat, stackBaseNat + stackSize)`
    of size `≤ 2 * g.slotBytes` is unmapped in `m`, `m` provides at least `g.initSupply` VA slots. -/
theorem freeVaSlotsAt_ge_initSupply_of_window2 (g : VaGranularity) {m : Memory}
    {stackBaseNat stackSize : Nat}
    (hsize : stackSize ≤ 2 * g.slotBytes)
    (hunmap : ∀ a : BitVec 64, 2 ^ 38 ≤ a.toNat →
      (a.toNat < stackBaseNat ∨ stackBaseNat + stackSize ≤ a.toNat) → m.perm a = none) :
    g.initSupply ≤ freeVaSlotsAt g m := by
  unfold freeVaSlotsAt
  split
  · exact Nat.le_refl _
  · next h => exact absurd ⟨stackBaseNat, stackSize, hsize, hunmap⟩ h

/-- Single-slot-window specialization of `freeVaSlotsAt_ge_initSupply_of_window2`. -/
theorem freeVaSlotsAt_ge_initSupply_of_window (g : VaGranularity) {m : Memory}
    {stackBaseNat stackSize : Nat}
    (hsize : stackSize ≤ g.slotBytes)
    (hunmap : ∀ a : BitVec 64, 2 ^ 38 ≤ a.toNat →
      (a.toNat < stackBaseNat ∨ stackBaseNat + stackSize ≤ a.toNat) → m.perm a = none) :
    g.initSupply ≤ freeVaSlotsAt g m :=
  freeVaSlotsAt_ge_initSupply_of_window2 g (Nat.le_trans hsize (Nat.le_mul_of_pos_left _ (by decide))) hunmap

/-- `.gib64` specialization (`≥ 3998` VA slots). -/
theorem freeVaSlots_ge_3998_of_window {m : Memory} {stackBaseNat stackSize : Nat}
    (hsize : stackSize ≤ 2 ^ 36)
    (hunmap : ∀ a : BitVec 64, 2 ^ 38 ≤ a.toNat →
      (a.toNat < stackBaseNat ∨ stackBaseNat + stackSize ≤ a.toNat) → m.perm a = none) :
    3998 ≤ freeVaSlots m :=
  freeVaSlotsAt_ge_initSupply_of_window .gib64 hsize hunmap

theorem vaSlotsRel_freeVaSlots_at (g : VaGranularity) (m : Memory) :
    VaSlotsRel m (VaAccount.ofPool g { val := freeVaSlotsAt g m }) := by
  unfold freeVaSlotsAt
  split
  · next h =>
    obtain ⟨stackLo, stackSize, hsize, hunmap⟩ := h
    exact vaSlotsRel_of_window g hsize hunmap
  · unfold VaSlotsRel
    rw [VaAccount.brkWin_ofPool]
    refine ⟨g, fun g' hne => ?_, ?_⟩
    · rw [VaAccount.pool_ofPool_ne _ hne]; exact VaPool.empty_unit
    · rw [VaAccount.pool_ofPool_self]; exact Or.inl VaPool.empty_unit

theorem vaSlotsRel_freeVaSlots (m : Memory) :
    VaSlotsRel m { gib64 := { val := freeVaSlots m } } :=
  vaSlotsRel_freeVaSlots_at .gib64 m

/-! ## 2. Interval-Gap Pigeonhole & `sanitizeMmapAddr` Non-OOM -/

private def insertObs (e : Nat × Nat) : List (Nat × Nat) → List (Nat × Nat)
  | [] => [e]
  | x :: xs => if e.1 ≤ x.1 then e :: x :: xs else x :: insertObs e xs

private def sortObs : List (Nat × Nat) → List (Nat × Nat)
  | [] => []
  | x :: xs => insertObs x (sortObs xs)

private theorem insertObs_length (e : Nat × Nat) :
    ∀ l : List (Nat × Nat), (insertObs e l).length = l.length + 1
  | [] => rfl
  | x :: xs => by
    unfold insertObs
    split
    · rfl
    · simp only [List.length_cons, insertObs_length e xs]

private theorem sortObs_length : ∀ l : List (Nat × Nat), (sortObs l).length = l.length
  | [] => rfl
  | x :: xs => by simp only [sortObs, insertObs_length, sortObs_length xs, List.length_cons]

private theorem insertObs_sum (e : Nat × Nat) :
    ∀ l : List (Nat × Nat), ((insertObs e l).map Prod.snd).sum = e.2 + (l.map Prod.snd).sum
  | [] => by simp [insertObs]
  | x :: xs => by
    unfold insertObs
    split
    · simp [List.map_cons, List.sum_cons]
    · simp only [List.map_cons, List.sum_cons, insertObs_sum e xs]
      omega

private theorem sortObs_sum :
    ∀ l : List (Nat × Nat), ((sortObs l).map Prod.snd).sum = (l.map Prod.snd).sum
  | [] => rfl
  | x :: xs => by simp only [sortObs, insertObs_sum, sortObs_sum xs, List.map_cons, List.sum_cons]

private theorem mem_insertObs_iff (e y : Nat × Nat) :
    ∀ l : List (Nat × Nat), y ∈ insertObs e l ↔ y = e ∨ y ∈ l
  | [] => by simp [insertObs]
  | x :: xs => by
    unfold insertObs
    split
    · simp [List.mem_cons]
    · simp only [List.mem_cons, mem_insertObs_iff e y xs]
      constructor
      · rintro (h | h | h)
        · exact Or.inr (Or.inl h)
        · exact Or.inl h
        · exact Or.inr (Or.inr h)
      · rintro (h | h | h)
        · exact Or.inr (Or.inl h)
        · exact Or.inl h
        · exact Or.inr (Or.inr h)

private theorem mem_sortObs_iff (y : Nat × Nat) :
    ∀ l : List (Nat × Nat), y ∈ sortObs l ↔ y ∈ l
  | [] => by simp [sortObs]
  | x :: xs => by simp only [sortObs, mem_insertObs_iff, mem_sortObs_iff y xs, List.mem_cons]

private theorem pairwise_insertObs (e : Nat × Nat) :
    ∀ {l : List (Nat × Nat)}, List.Pairwise (fun a b => a.1 ≤ b.1) l →
      List.Pairwise (fun a b => a.1 ≤ b.1) (insertObs e l)
  | [], _ => List.pairwise_singleton _ _
  | x :: xs, hpw => by
    obtain ⟨hx_le, hxs⟩ := List.pairwise_cons.mp hpw
    unfold insertObs
    split
    · next hle =>
      exact List.pairwise_cons.mpr ⟨fun y hy => by
        rcases List.mem_cons.mp hy with rfl | hys
        · exact hle
        · exact Nat.le_trans hle (hx_le y hys), hpw⟩
    · next hgt =>
      refine List.pairwise_cons.mpr ⟨fun y hy => ?_, pairwise_insertObs e hxs⟩
      rcases (mem_insertObs_iff e y xs).mp hy with rfl | hys
      · omega
      · exact hx_le y hys

private theorem pairwise_sortObs :
    ∀ l : List (Nat × Nat), List.Pairwise (fun a b => a.1 ≤ b.1) (sortObs l)
  | [] => List.Pairwise.nil
  | x :: xs => pairwise_insertObs x (pairwise_sortObs xs)

private theorem find_gap_in_sorted {size R : Nat} (hsize_pos : 0 < size) :
    ∀ (l : List (Nat × Nat)) (cur : Nat),
      List.Pairwise (fun a b => a.1 ≤ b.1) l →
      cur % 4096 = 0 →
      cur + l.length * (size + 4095) + (l.map Prod.snd).sum + size ≤ R →
      ∃ w : Nat,
        cur ≤ w ∧ w % 4096 = 0 ∧ w + size ≤ R ∧
        ∀ e ∈ l, ∀ x : Nat, w ≤ x → x < w + size → x < e.1 ∨ e.1 + e.2 ≤ x
  | [], cur, _, hmod, hbud =>
    ⟨cur, Nat.le_refl _, hmod, by simpa using hbud, fun _ hm => nomatch hm⟩
  | (a, len) :: rest, cur, hpw, hmod, hbud => by
    obtain ⟨ha_le, hrest_pw⟩ := List.pairwise_cons.mp hpw
    by_cases hfit : cur + size ≤ a
    · refine ⟨cur, Nat.le_refl _, hmod, ?_, fun e he x hxlo hxhi => ?_⟩
      · simp only [List.length_cons, List.map_cons, List.sum_cons] at hbud
        omega
      · rcases List.mem_cons.mp he with rfl | hmem
        · exact Or.inl (by omega)
        · have := ha_le e hmem
          exact Or.inl (by omega)
    · let endAligned := ((a + len + 4095) / 4096) * 4096
      let nextCur := if cur ≤ endAligned then endAligned else cur
      have hnext_ge_cur : cur ≤ nextCur := by dsimp only [nextCur]; split <;> omega
      have hnext_ge_end : a + len ≤ nextCur := by
        dsimp only [nextCur, endAligned]; split <;> omega
      have hnext_mod : nextCur % 4096 = 0 := by
        dsimp only [nextCur]
        split
        · exact Nat.mul_mod_left _ _
        · exact hmod
      have hnext_le : nextCur ≤ cur + (size + 4095) + len := by
        dsimp only [nextCur, endAligned]
        have h1 : ((a + len + 4095) / 4096) * 4096 ≤ a + len + 4095 := Nat.div_mul_le_self _ _
        split <;> omega
      have hbud_next : nextCur + rest.length * (size + 4095) + (rest.map Prod.snd).sum + size ≤ R := by
        simp only [List.length_cons, List.map_cons, List.sum_cons, Nat.add_mul, Nat.one_mul] at hbud
        omega
      obtain ⟨w, hw_ge, hw_mod, hw_lim, hw_out⟩ :=
        find_gap_in_sorted hsize_pos rest nextCur hrest_pw hnext_mod hbud_next
      refine ⟨w, Nat.le_trans hnext_ge_cur hw_ge, hw_mod, hw_lim, fun e he x hxlo hxhi => ?_⟩
      rcases List.mem_cons.mp he with rfl | hmem
      · exact Or.inr (by omega)
      · exact hw_out e hmem x hxlo hxhi

private theorem allPerm_unmapped_shift (m : Memory) (base : BitVec 64) (curOff rem : Nat)
    (h : ∀ k < rem, (m.perm (base + BitVec.ofNat 64 (curOff + k))).mapped = false) :
    m.allPerm (fun p => !p.mapped) (base + BitVec.ofNat 64 curOff) rem = true := by
  induction rem generalizing curOff with
  | zero => rfl
  | succ r ih =>
    simp only [Mem.allPerm]
    have h0 := h 0 (Nat.zero_lt_succ r)
    rw [Nat.add_zero] at h0
    have hstep : (base + BitVec.ofNat 64 curOff) + 1#64 = base + BitVec.ofNat 64 (curOff + 1) := by
      rw [BitVec.add_assoc]
      congr 1
      apply BitVec.eq_of_toNat_eq
      simp [BitVec.toNat_add, BitVec.toNat_ofNat]
    rw [h0, Bool.not_false, Bool.true_and, hstep]
    apply ih (curOff + 1)
    intro k hk
    have h1 : (curOff + 1) + k = curOff + (k + 1) := by omega
    rw [h1]
    exact h (k + 1) (Nat.succ_lt_succ hk)

private theorem findMappedByte_none_iff_unmapped (m : Memory) (base : BitVec 64) (curOff rem : Nat)
    (hnone : findMappedByte m base curOff rem = none) :
    ∀ k < rem, (m.perm (base + BitVec.ofNat 64 (curOff + k))).mapped = false := by
  induction rem generalizing curOff with
  | zero => intro _ hk; omega
  | succ r ih =>
    simp only [findMappedByte] at hnone
    by_cases hm : (m.perm (base + BitVec.ofNat 64 curOff)).mapped = true
    · simp [hm] at hnone
    · simp only [Bool.not_eq_true] at hm
      simp only [hm, Bool.false_eq_true, ↓reduceIte] at hnone
      intro k hk
      cases k with
      | zero => simpa using hm
      | succ k' =>
        have h1 : curOff + (k' + 1) = (curOff + 1) + k' := by omega
        rw [h1]
        exact ih (curOff + 1) hnone k' (by omega)

private theorem findMappedByte_some_props (m : Memory) (base : BitVec 64) (curOff rem off : Nat)
    (hsome : findMappedByte m base curOff rem = some off) :
    curOff ≤ off ∧ off < curOff + rem ∧ (m.perm (base + BitVec.ofNat 64 off)).mapped = true := by
  induction rem generalizing curOff with
  | zero => cases hsome
  | succ r ih =>
    simp only [findMappedByte] at hsome
    by_cases hm : (m.perm (base + BitVec.ofNat 64 curOff)).mapped = true
    · simp only [hm, ↓reduceIte] at hsome
      injection hsome with heq
      subst heq
      exact ⟨Nat.le_refl _, by omega, hm⟩
    · simp only [hm, Bool.false_eq_true, ↓reduceIte] at hsome
      obtain ⟨h1, h2, h3⟩ := ih (curOff + 1) hsome
      exact ⟨by omega, by omega, h3⟩

private theorem findUnmappedAreaLoop_of_page_window {m : Memory} {w size fuel addr : Nat}
    (hw_mod : w % 4096 = 0)
    (hw_lim : w + size ≤ USER_VA_LIMIT)
    (hw_unmap : ∀ off < size, m.perm (BitVec.ofNat 64 (w + off)) = none)
    (hmin : MMAP_MIN_ADDR ≤ addr)
    (halign : addr % PAGE_SIZE = 0)
    (hle_w : addr ≤ w)
    (hfuel : (w - addr) / PAGE_SIZE < fuel) :
    ∃ base : BitVec 64,
      findUnmappedAreaLoop m size fuel addr = some base ∧
      MMAP_MIN_ADDR ≤ base.toNat ∧
      base.toNat % PAGE_SIZE = 0 ∧
      base.toNat + size ≤ USER_VA_LIMIT ∧
      m.canMap base size = true := by
  induction fuel generalizing addr with
  | zero => exact False.elim (Nat.not_lt_zero _ hfuel)
  | succ f ih =>
    have hlim_def : USER_VA_LIMIT = 2 ^ 48 := rfl
    have hpg_def : PAGE_SIZE = 4096 := rfl
    have hmin_def : MMAP_MIN_ADDR = 65536 := rfl
    have hfit : addr + size ≤ USER_VA_LIMIT := by omega
    have haddr_lt64 : addr < 2 ^ 64 := by omega
    simp only [findUnmappedAreaLoop, decide_eq_true hfit, Bool.not_true, Bool.false_eq_true, ↓reduceIte]
    let base := BitVec.ofNat 64 addr
    have hbase_nat : base.toNat = addr := by
      dsimp only [base]
      rw [BitVec.toNat_ofNat, Nat.mod_eq_of_lt haddr_lt64]
    cases hfm : findMappedByte m base 0 size with
    | none =>
      refine ⟨base, rfl, by omega, ?_, by omega, ?_⟩
      · rw [hbase_nat]; exact halign
      · unfold Mem.canMap
        have hun := findMappedByte_none_iff_unmapped m base 0 size hfm
        have h0 : base + BitVec.ofNat 64 0 = base := by simp
        rw [← h0]
        exact allPerm_unmapped_shift m base 0 size hun
    | some off =>
      dsimp only
      obtain ⟨_, hoff_lt, hmapped⟩ := findMappedByte_some_props m base 0 size off hfm
      rw [Nat.zero_add] at hoff_lt
      have hao_lt_w : addr + off < w := by
        apply Classical.byContradiction
        intro hge
        have hoff_w : (addr + off) - w < size := by omega
        have hbv_eq : base + BitVec.ofNat 64 off = BitVec.ofNat 64 (w + ((addr + off) - w)) := by
          apply BitVec.eq_of_toNat_eq
          rw [BitVec.toNat_add, hbase_nat, BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega),
            Nat.mod_eq_of_lt (by omega), BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega)]
          omega
        have hperm_none := hw_unmap ((addr + off) - w) hoff_w
        rw [hbv_eq, hperm_none] at hmapped
        cases hmapped
      let nextPage := ((addr + off) / PAGE_SIZE + 1) * PAGE_SIZE
      have halign4 : addr % 4096 = 0 := by rw [← hpg_def]; exact halign
      have hfuel4 : (w - addr) / 4096 < f + 1 := by rw [← hpg_def]; exact hfuel
      have hnext_def : nextPage = ((addr + off) / 4096 + 1) * 4096 := rfl
      have hnext_le_w : nextPage ≤ w := by omega
      have hnext_align : nextPage % PAGE_SIZE = 0 := Nat.mul_mod_left _ _
      have hnext_fuel : (w - nextPage) / PAGE_SIZE < f := by rw [hpg_def]; omega
      exact ih (by omega) hnext_align hnext_le_w hnext_fuel

private theorem sanitizeMmapAddr_some_of_page_window {m : Memory} {w size : Nat} (cand : BitVec 64)
    (hw_min : MMAP_MIN_ADDR ≤ w)
    (hw_mod : w % 4096 = 0)
    (hw_lim : w + size ≤ USER_VA_LIMIT)
    (hw_unmap : ∀ off < size, m.perm (BitVec.ofNat 64 (w + off)) = none)
    (hpos : 0 < size)
    (halign : size % PAGE_SIZE = 0) :
    ∃ base : BitVec 64,
      sanitizeMmapAddr m cand size = some base ∧
      MMAP_MIN_ADDR ≤ base.toNat ∧
      base.toNat % PAGE_SIZE = 0 ∧
      base.toNat + size ≤ USER_VA_LIMIT ∧
      m.canMap base size = true := by
  have hsz0 : (size == 0) = false := Bool.eq_false_iff.mpr fun h => by
    have := eq_of_beq h; omega
  have hszp : (size % PAGE_SIZE != 0) = false := by simp [halign]
  unfold sanitizeMmapAddr
  rw [hsz0, hszp, Bool.false_or]
  simp only [Bool.false_eq_true, ↓reduceIte]
  by_cases hcand : (decide (MMAP_MIN_ADDR ≤ cand.toNat) && (cand.toNat % PAGE_SIZE == 0) &&
      decide (cand.toNat + size ≤ USER_VA_LIMIT) && m.canMap cand size) = true
  · simp only [hcand, ↓reduceIte]
    simp only [Bool.and_eq_true, decide_eq_true_eq, beq_iff_eq] at hcand
    exact ⟨cand, rfl, hcand.1.1.1, hcand.1.1.2, hcand.1.2, hcand.2⟩
  · simp only [hcand, Bool.false_eq_true, ↓reduceIte]
    unfold findUnmappedArea
    rw [hsz0, hszp, Bool.false_or]
    simp only [Bool.false_eq_true, ↓reduceIte]
    have hlim_def : USER_VA_LIMIT = 2 ^ 48 := rfl
    have hpg_def : PAGE_SIZE = 4096 := rfl
    have hmin_def : MMAP_MIN_ADDR = 65536 := rfl
    refine findUnmappedAreaLoop_of_page_window hw_mod hw_lim hw_unmap (Nat.le_refl _) ?_ hw_min ?_
    · rw [hpg_def, hmin_def]
    · rw [hpg_def, hmin_def, hlim_def]; omega

private theorem obs_budget_step_normal (g : VaGranularity) (sz : Nat)
    (he : sz ≤ g.maxVmaBytes ∨ (g = .gib2 ∧ sz ≤ 3 * g.slotBytes)) :
    2 * ((g.maxVmaBytes + 4095) + sz) ≤ vaObsSlotCost g sz * (2 * g.maxVmaBytes + 4095) := by
  unfold vaObsSlotCost
  split
  · next hle => omega
  · next hgt =>
    rcases he with hle | ⟨hg2, h3⟩
    · exact absurd hle hgt
    · subst hg2
      have h3' : sz ≤ 3 * 2147483648 := h3
      show 2 * ((2147483648 + 4095) + sz) ≤ 4 * (2 * 2147483648 + 4095)
      omega

private theorem obs_budget_bound_normal (g : VaGranularity) (obs : List (Nat × Nat))
    (hobs : ∀ e ∈ obs, e.2 ≤ g.maxVmaBytes ∨ (g = .gib2 ∧ e.2 ≤ 3 * g.slotBytes)) :
    2 * (obs.length * (g.maxVmaBytes + 4095) + (obs.map Prod.snd).sum) ≤
      (obs.map (fun e => vaObsSlotCost g e.2)).sum * (2 * g.maxVmaBytes + 4095) := by
  induction obs with
  | nil => simp
  | cons e es ih =>
    have hstep := obs_budget_step_normal g e.2 (hobs e List.mem_cons_self)
    have hih := ih (fun x hx => hobs x (List.mem_cons_of_mem _ hx))
    simp only [List.length_cons, List.map_cons, List.sum_cons, Nat.add_mul, Nat.one_mul]
    calc 2 * (es.length * (g.maxVmaBytes + 4095) + (g.maxVmaBytes + 4095) +
            (e.2 + (es.map Prod.snd).sum))
        = 2 * ((g.maxVmaBytes + 4095) + e.2) +
          2 * (es.length * (g.maxVmaBytes + 4095) + (es.map Prod.snd).sum) := by omega
      _ ≤ vaObsSlotCost g e.2 * (2 * g.maxVmaBytes + 4095) +
          (es.map (fun e => vaObsSlotCost g e.2)).sum * (2 * g.maxVmaBytes + 4095) :=
        Nat.add_le_add hstep hih

private theorem obs_budget_step_gib2_triple (sz : Nat)
    (he : sz ≤ 2147483648 ∨ sz ≤ 3 * 2147483648) :
    2 * ((3 * 2147483648 + 4095) + sz) ≤ vaObsSlotCost .gib2 sz * (4 * 2147483648 + 4095) := by
  unfold vaObsSlotCost
  change 2 * ((3 * 2147483648 + 4095) + sz) ≤
    (if sz ≤ 2147483648 then 2 else 4) * (4 * 2147483648 + 4095)
  split
  · omega
  · rcases he with h | h <;> omega

private theorem obs_budget_bound_gib2_triple (obs : List (Nat × Nat))
    (hobs : ∀ e ∈ obs, e.2 ≤ 2147483648 ∨ e.2 ≤ 3 * 2147483648) :
    2 * (obs.length * (3 * 2147483648 + 4095) + (obs.map Prod.snd).sum) ≤
      (obs.map (fun e => vaObsSlotCost .gib2 e.2)).sum * (4 * 2147483648 + 4095) := by
  induction obs with
  | nil => simp
  | cons e es ih =>
    have hstep := obs_budget_step_gib2_triple e.2 (hobs e List.mem_cons_self)
    have hih := ih (fun x hx => hobs x (List.mem_cons_of_mem _ hx))
    simp only [List.length_cons, List.map_cons, List.sum_cons, Nat.add_mul, Nat.one_mul]
    calc 2 * (es.length * (3 * 2147483648 + 4095) + (3 * 2147483648 + 4095) +
            (e.2 + (es.map Prod.snd).sum))
        = 2 * ((3 * 2147483648 + 4095) + e.2) +
          2 * (es.length * (3 * 2147483648 + 4095) + (es.map Prod.snd).sum) := by omega
      _ ≤ vaObsSlotCost .gib2 e.2 * (4 * 2147483648 + 4095) +
          (es.map (fun e => vaObsSlotCost .gib2 e.2)).sum * (4 * 2147483648 + 4095) :=
        Nat.add_le_add hstep hih

private theorem gap_margin_normal (g : VaGranularity) :
    (g.initSupply - 1) * (2 * g.maxVmaBytes + 4095) +
      2 * ((g.maxVmaBytes + 4095) + 2 * g.slotBytes + g.maxVmaBytes) ≤
      2 * (2 ^ 48 - 2 ^ 38) := by
  cases g <;> (dsimp only [VaGranularity.initSupply, VaGranularity.maxVmaBytes, VaGranularity.slotBytes]; omega)

/-- Holding `vaSlotsAt g k` with `0 < k` guarantees `sanitizeMmapAddr` succeeds for every
    page-aligned `0 < size ≤ g.maxVmaBytes` and arbitrary adversarial oracle hint `cand`. -/
theorem vaSlotsRel_sanitizeMmapAddr_some_at (g : VaGranularity) {m : Memory} {k size : Nat}
    (cand : BitVec 64)
    (hk : 0 < k)
    (hr : VaSlotsRel m (VaAccount.ofPool g { val := k }))
    (hpos : 0 < size)
    (hle : size ≤ g.maxVmaBytes)
    (halign : size % PAGE_SIZE = 0) :
    ∃ base : BitVec 64,
      sanitizeMmapAddr m cand size = some base ∧
      MMAP_MIN_ADDR ≤ base.toNat ∧
      base.toNat % PAGE_SIZE = 0 ∧
      base.toNat + size ≤ USER_VA_LIMIT ∧
      m.canMap base size = true := by
  obtain ⟨obstacles, stackLo, stackSize, hst, hunmap, hobs, hbud⟩ := vaSlotsRel_to_gap g hk hr
  let allObs : List (Nat × Nat) := (stackLo, stackSize) :: obstacles
  let sorted := sortObs allObs
  have hobs_b := obs_budget_bound_normal g obstacles hobs
  have hcost_le : (obstacles.map (fun e => vaObsSlotCost g e.2)).sum ≤ g.initSupply - 1 := by omega
  have hcost_mul : (obstacles.map (fun e => vaObsSlotCost g e.2)).sum * (2 * g.maxVmaBytes + 4095) ≤
      (g.initSupply - 1) * (2 * g.maxVmaBytes + 4095) :=
    Nat.mul_le_mul_right _ hcost_le
  have hmarg := gap_margin_normal g
  have hlen_mul : obstacles.length * (size + 4095) ≤ obstacles.length * (g.maxVmaBytes + 4095) :=
    Nat.mul_le_mul_left _ (by omega)
  have hbud_sorted : 2 ^ 38 + sorted.length * (size + 4095) + (sorted.map Prod.snd).sum + size ≤ 2 ^ 48 := by
    rw [sortObs_length, sortObs_sum]
    dsimp only [allObs]
    simp only [List.length_cons, List.map_cons, List.sum_cons, Nat.add_mul, Nat.one_mul]
    omega
  obtain ⟨w, hw_ge, hw_mod, hw_lim, hw_out⟩ :=
    find_gap_in_sorted (R := 2 ^ 48) hpos sorted (2 ^ 38) (pairwise_sortObs allObs) (by decide) hbud_sorted
  refine sanitizeMmapAddr_some_of_page_window cand
    (by unfold MMAP_MIN_ADDR; omega) hw_mod hw_lim ?_ hpos halign
  intro off hoff
  have hlt64 : w + off < 2 ^ 64 := by omega
  have hnat : (BitVec.ofNat 64 (w + off)).toNat = w + off := by
    rw [BitVec.toNat_ofNat, Nat.mod_eq_of_lt hlt64]
  apply hunmap (BitVec.ofNat 64 (w + off)) (by rw [hnat]; omega) (by rw [hnat]; omega)
  · rw [hnat]
    exact hw_out (stackLo, stackSize) ((mem_sortObs_iff _ _).mpr List.mem_cons_self) (w + off) (by omega) (by omega)
  · intro e he
    rw [hnat]
    exact hw_out e ((mem_sortObs_iff _ _).mpr (List.mem_cons_of_mem _ he)) (w + off) (by omega) (by omega)

/-- Holding `vaSlotsAt .gib2 k` with `87380 ≤ k` guarantees `sanitizeMmapAddr` succeeds for every
    page-aligned `0 < size ≤ 3 * VaGranularity.gib2.slotBytes` (`6 GiB`). -/
theorem vaSlotsRel_sanitizeMmapAddr_some_gib2_triple {m : Memory} {k size : Nat}
    (cand : BitVec 64)
    (hk : 87380 ≤ k)
    (hr : VaSlotsRel m (VaAccount.ofPool .gib2 { val := k }))
    (hpos : 0 < size)
    (hle : size ≤ 3 * VaGranularity.gib2.slotBytes)
    (halign : size % PAGE_SIZE = 0) :
    ∃ base : BitVec 64,
      sanitizeMmapAddr m cand size = some base ∧
      MMAP_MIN_ADDR ≤ base.toNat ∧
      base.toNat % PAGE_SIZE = 0 ∧
      base.toNat + size ≤ USER_VA_LIMIT ∧
      m.canMap base size = true := by
  obtain ⟨obstacles, stackLo, stackSize, hst, hunmap, hobs, hbud⟩ :=
    vaSlotsRel_to_gap .gib2 (by omega) hr
  have hst' : stackSize ≤ 2 * 2147483648 := hst
  have hle' : size ≤ 3 * 2147483648 := hle
  have hbud' : k + (obstacles.map (fun e => vaObsSlotCost .gib2 e.2)).sum ≤ 130800 := hbud
  have hobs' : ∀ e ∈ obstacles, e.2 ≤ 2147483648 ∨ e.2 ≤ 3 * 2147483648 := fun e he => by
    rcases hobs e he with h1 | ⟨_, h2⟩
    · exact Or.inl h1
    · exact Or.inr h2
  let allObs : List (Nat × Nat) := (stackLo, stackSize) :: obstacles
  let sorted := sortObs allObs
  have hobs_b := obs_budget_bound_gib2_triple obstacles hobs'
  have hcost_le : (obstacles.map (fun e => vaObsSlotCost .gib2 e.2)).sum ≤ 43420 := by
    clear hobs hobs' hobs_b hst hle hunmap; omega
  have hcost_mul : (obstacles.map (fun e => vaObsSlotCost .gib2 e.2)).sum * (4 * 2147483648 + 4095) ≤
      43420 * (4 * 2147483648 + 4095) :=
    Nat.mul_le_mul_right _ hcost_le
  have hlen_mul : obstacles.length * (size + 4095) ≤ obstacles.length * (3 * 2147483648 + 4095) :=
    Nat.mul_le_mul_left _ (by clear hobs hobs' hobs_b hst hle hbud hbud' hunmap; omega)
  have hbud_sorted : 2 ^ 38 + sorted.length * (size + 4095) + (sorted.map Prod.snd).sum + size ≤ 2 ^ 48 := by
    rw [sortObs_length, sortObs_sum]
    dsimp only [allObs]
    simp only [List.length_cons, List.map_cons, List.sum_cons, Nat.add_mul, Nat.one_mul]
    clear hobs hobs' hst hle hbud hbud' hunmap
    omega
  obtain ⟨w, hw_ge, hw_mod, hw_lim, hw_out⟩ :=
    find_gap_in_sorted (R := 2 ^ 48) hpos sorted (2 ^ 38) (pairwise_sortObs allObs) (by decide) hbud_sorted
  refine sanitizeMmapAddr_some_of_page_window cand
    (by unfold MMAP_MIN_ADDR; clear hobs hobs' hobs_b hst hle hbud hbud' hunmap hcost_mul hlen_mul; omega)
    hw_mod hw_lim ?_ hpos halign
  intro off hoff
  have hlt64 : w + off < 2 ^ 64 := by
    clear hobs hobs' hobs_b hst hle hbud hbud' hunmap hcost_mul hlen_mul; omega
  have hnat : (BitVec.ofNat 64 (w + off)).toNat = w + off := by
    rw [BitVec.toNat_ofNat, Nat.mod_eq_of_lt hlt64]
  have hlo_w : 2 ^ 38 ≤ w + off := by
    clear hobs hobs' hobs_b hst hle hbud hbud' hunmap hcost_mul hlen_mul; omega
  have hhi_w : w + off < 2 ^ 48 := by
    clear hobs hobs' hobs_b hst hle hbud hbud' hunmap hcost_mul hlen_mul; omega
  have hw_lo : w ≤ w + off := Nat.le_add_right w off
  have hw_hi : w + off < w + size := Nat.add_lt_add_left hoff w
  apply hunmap (BitVec.ofNat 64 (w + off)) (by rw [hnat]; exact hlo_w) (by rw [hnat]; exact hhi_w)
  · rw [hnat]
    exact hw_out (stackLo, stackSize) ((mem_sortObs_iff _ _).mpr List.mem_cons_self) (w + off) hw_lo hw_hi
  · intro e he
    rw [hnat]
    exact hw_out e ((mem_sortObs_iff _ _).mpr (List.mem_cons_of_mem _ he)) (w + off) hw_lo hw_hi

/-! ## 3. `VaSlotsRel` Combinators & Redeemable `vmaToken` Accounting -/

private theorem vaPool_empty_add {a b : VaPool} (ha : VaPool.Empty a) (hb : VaPool.Empty b) :
    VaPool.Empty (VaPool.add a b) :=
  ⟨by have := ha.1; have := hb.1; dsimp only [VaPool.add]; omega,
   fun addr sz => by have := ha.2 addr sz; have := hb.2 addr sz; dsimp only [VaPool.add]; omega⟩

private theorem vaPoolRelAt_mono_mem {g : VaGranularity} {m m' : Memory} {p : VaPool}
    (hr : VaPoolRelAt g m p)
    (h : ∀ a : BitVec 64, m.perm a = none → m'.perm a = none) :
    VaPoolRelAt g m' p := by
  rcases hr with hemp | ⟨entries, obstacles, stackLo, stackSize, hst, hcnt, hbnd, hunmap, hobs, hbud⟩
  · exact Or.inl hemp
  · exact Or.inr ⟨entries, obstacles, stackLo, stackSize, hst, hcnt, hbnd,
      fun a hlo hhi hs he ho => h a (hunmap a hlo hhi hs he ho), hobs, hbud⟩

theorem vaSlotsRel_mono_mem {m m' : Memory} {va : VaAccount}
    (hr : VaSlotsRel m va)
    (h : ∀ a : BitVec 64, m.perm a = none → m'.perm a = none) :
    VaSlotsRel m' va := by
  unfold VaSlotsRel at hr ⊢
  cases hbw : va.brkWin with
  | none =>
    rw [hbw] at hr
    obtain ⟨g, hemp, hrg⟩ := hr
    exact ⟨g, hemp, vaPoolRelAt_mono_mem hrg h⟩
  | some z =>
    rw [hbw] at hr
    cases z with
    | invalid => exact False.elim hr
    | excl q =>
      rcases q with ⟨⟨lo, hi⟩⟩
      obtain ⟨he_all, hlo, hhi, hun⟩ := hr
      exact ⟨he_all, hlo, hhi, fun a ha_lo ha_hi => h a (hun a ha_lo ha_hi)⟩

private theorem brkWin_none_of_pool_nonempty (g : VaGranularity) {m : Memory}
    {p : VaPool} {va : VaAccount}
    (hr : VaSlotsRel m (VaAccount.ofPool g p • va))
    (hne : ¬ VaPool.Empty p) :
    va.brkWin = none := by
  have hbw_op : (VaAccount.ofPool g p • va).brkWin = va.brkWin := by
    cases g <;> exact Iris.UCMRA.unit_left_id (x := va.brkWin)
  unfold VaSlotsRel at hr
  rw [hbw_op] at hr
  cases hbw : va.brkWin with
  | none => rfl
  | some z =>
    rw [hbw] at hr
    cases z with
    | invalid => exact False.elim hr
    | excl q =>
      rcases q with ⟨⟨_, _⟩⟩
      have heg := hr.1 g
      rw [VaAccount.pool_op, VaAccount.pool_ofPool_self] at heg
      exact absurd (VaPool.empty_of_add heg).1 hne

private theorem vaPoolRelAt_preserve_after_map (g : VaGranularity) {m m' : Memory}
    {p : VaPool} {baseNat size : Nat}
    (hr : VaPoolRelAt g m (VaPool.add { val := 2 } p))
    (hsize : size ≤ g.maxVmaBytes)
    (hunmap_out : ∀ a : BitVec 64,
      (a.toNat < baseNat ∨ baseNat + size ≤ a.toNat) → m.perm a = none → m'.perm a = none) :
    VaPoolRelAt g m' p := by
  rcases hr with hemp | ⟨entries, obstacles, stackLo, stackSize, hst, hcnt, hbnd, hunmap, hobs, hbud⟩
  · have h0 := hemp.1; dsimp only [VaPool.add] at h0; omega
  · refine Or.inr ⟨entries, (baseNat, size) :: obstacles, stackLo, stackSize, hst,
      fun addr sz => by have hc := hcnt addr sz; change entries.count (addr, sz) = 0 + p.tokens addr sz at hc; omega,
      hbnd, ?_, ?_, ?_⟩
    · intro a hlo hhi hs he ho
      have hout_b := ho (baseNat, size) List.mem_cons_self
      exact hunmap_out a hout_b
        (hunmap a hlo hhi hs he (fun e hmem => ho e (List.mem_cons_of_mem _ hmem)))
    · intro e he
      rcases List.mem_cons.mp he with rfl | hmem
      · exact Or.inl hsize
      · exact hobs e hmem
    · have hv_op : (VaPool.add { val := 2 } p).val = 2 + p.val := rfl
      have hc : vaObsSlotCost g size = 2 := by simp [vaObsSlotCost, hsize]
      simp only [List.map_cons, List.sum_cons, hc]
      omega

theorem vaSlotsRel_preserve_after_map_at (g : VaGranularity) {m m' : Memory}
    {va : VaAccount} {baseNat size : Nat}
    (hr : VaSlotsRel m ((fragVaSlotsAt g 2).vaSlots • va))
    (hsize : size ≤ g.maxVmaBytes)
    (hunmap_out : ∀ a : BitVec 64,
      (a.toNat < baseNat ∨ baseNat + size ≤ a.toNat) → m.perm a = none → m'.perm a = none) :
    VaSlotsRel m' va := by
  have hbw : va.brkWin = none :=
    brkWin_none_of_pool_nonempty g hr (fun he => absurd he.1 (by decide))
  have hbw_in : ((fragVaSlotsAt g 2).vaSlots • va).brkWin = none := by
    cases g <;> exact (Iris.UCMRA.unit_left_id (x := va.brkWin)).trans hbw
  unfold VaSlotsRel at hr ⊢
  rw [hbw_in] at hr
  rw [hbw]
  obtain ⟨g0, hemp, hr0⟩ := hr
  by_cases hgg : g = g0
  · subst hgg
    refine ⟨g, fun g' hne => ?_, ?_⟩
    · have he := hemp g' hne
      dsimp only [fragVaSlotsAt] at he
      rw [VaAccount.pool_op] at he
      exact (VaPool.empty_of_add he).2
    · dsimp only [fragVaSlotsAt] at hr0
      rw [VaAccount.pool_op, VaAccount.pool_ofPool_self] at hr0
      exact vaPoolRelAt_preserve_after_map g hr0 hsize hunmap_out
  · have he := hemp g hgg
    dsimp only [fragVaSlotsAt] at he
    rw [VaAccount.pool_op, VaAccount.pool_ofPool_self] at he
    have h0 := he.1
    dsimp only [VaPool.add] at h0
    omega

theorem vaSlotsRel_preserve_after_map {m m' : Memory} {va : VaAccount} {baseNat size : Nat}
    (hr : VaSlotsRel m ((fragVaSlots 2).vaSlots • va))
    (hsize : size ≤ 2 ^ 36)
    (hunmap_out : ∀ a : BitVec 64,
      (a.toNat < baseNat ∨ baseNat + size ≤ a.toNat) → m.perm a = none → m'.perm a = none) :
    VaSlotsRel m' va :=
  vaSlotsRel_preserve_after_map_at .gib64 hr hsize hunmap_out

private theorem vaPoolRelAt_preserve_after_map3_gib2 {m m' : Memory}
    {p : VaPool} {baseNat size : Nat}
    (hr : VaPoolRelAt .gib2 m (VaPool.add { val := 4 } p))
    (hsize : size ≤ 3 * VaGranularity.gib2.slotBytes)
    (hunmap_out : ∀ a : BitVec 64,
      (a.toNat < baseNat ∨ baseNat + size ≤ a.toNat) → m.perm a = none → m'.perm a = none) :
    VaPoolRelAt .gib2 m' p := by
  rcases hr with hemp | ⟨entries, obstacles, stackLo, stackSize, hst, hcnt, hbnd, hunmap, hobs, hbud⟩
  · have h0 := hemp.1; dsimp only [VaPool.add] at h0; omega
  · refine Or.inr ⟨entries, (baseNat, size) :: obstacles, stackLo, stackSize, hst,
      fun addr sz => by have hc := hcnt addr sz; change entries.count (addr, sz) = 0 + p.tokens addr sz at hc; omega,
      hbnd, ?_, ?_, ?_⟩
    · intro a hlo hhi hs he ho
      have hout_b := ho (baseNat, size) List.mem_cons_self
      exact hunmap_out a hout_b
        (hunmap a hlo hhi hs he (fun e hmem => ho e (List.mem_cons_of_mem _ hmem)))
    · intro e he
      rcases List.mem_cons.mp he with rfl | hmem
      · exact Or.inr ⟨rfl, hsize⟩
      · exact hobs e hmem
    · have hv_op : (VaPool.add { val := 4 } p).val = 4 + p.val := rfl
      have hcost : vaObsSlotCost .gib2 size ≤ 4 := by unfold vaObsSlotCost; split <;> omega
      simp only [List.map_cons, List.sum_cons]
      omega

/-- Mapping `[baseNat, baseNat + size)` with `size ≤ 3 * VaGranularity.gib2.slotBytes` preserves
    framed `VaSlotsRel` when consuming `fragVaSlotsAt .gib2 4`. -/
theorem vaSlotsRel_preserve_after_map3_gib2 {m m' : Memory}
    {va : VaAccount} {baseNat size : Nat}
    (hr : VaSlotsRel m ((fragVaSlotsAt .gib2 4).vaSlots • va))
    (hsize : size ≤ 3 * VaGranularity.gib2.slotBytes)
    (hunmap_out : ∀ a : BitVec 64,
      (a.toNat < baseNat ∨ baseNat + size ≤ a.toNat) → m.perm a = none → m'.perm a = none) :
    VaSlotsRel m' va := by
  have hbw : va.brkWin = none :=
    brkWin_none_of_pool_nonempty .gib2 hr (fun he => absurd he.1 (by decide))
  have hbw_in : ((fragVaSlotsAt .gib2 4).vaSlots • va).brkWin = none :=
    (Iris.UCMRA.unit_left_id (x := va.brkWin)).trans hbw
  unfold VaSlotsRel at hr ⊢
  rw [hbw_in] at hr
  rw [hbw]
  obtain ⟨g0, hemp, hr0⟩ := hr
  by_cases hgg : VaGranularity.gib2 = g0
  · subst hgg
    refine ⟨.gib2, fun g' hne => ?_, ?_⟩
    · have he := hemp g' hne
      dsimp only [fragVaSlotsAt] at he
      rw [VaAccount.pool_op] at he
      exact (VaPool.empty_of_add he).2
    · dsimp only [fragVaSlotsAt] at hr0
      rw [VaAccount.pool_op, VaAccount.pool_ofPool_self] at hr0
      exact vaPoolRelAt_preserve_after_map3_gib2 hr0 hsize hunmap_out
  · have he := hemp .gib2 hgg
    dsimp only [fragVaSlotsAt] at he
    rw [VaAccount.pool_op, VaAccount.pool_ofPool_self] at he
    have h0 := he.1
    dsimp only [VaPool.add] at h0
    omega

private theorem mem_of_count_pos {α : Type} [BEq α] [LawfulBEq α] {x : α} :
    ∀ {l : List α}, 0 < l.count x → x ∈ l
  | [], h => by rw [List.count_nil] at h; omega
  | y :: ys, h => by
    by_cases hyx : y = x
    · subst hyx; exact List.mem_cons_self
    · rw [List.count_cons_of_ne hyx] at h
      exact List.mem_cons_of_mem _ (mem_of_count_pos h)

private theorem mem_or_mem_erase {α : Type} [BEq α] [LawfulBEq α] (x : α) :
    ∀ {l : List α} {e : α}, e ∈ l → e = x ∨ e ∈ l.erase x
  | [], _, he => nomatch he
  | y :: ys, e, he => by
    simp only [List.erase_cons]
    by_cases hyx : (y == x) = true
    · simp only [hyx, ↓reduceIte]
      rcases List.mem_cons.mp he with rfl | he'
      · exact Or.inl (eq_of_beq hyx)
      · exact Or.inr he'
    · simp only [hyx, Bool.false_eq_true, ↓reduceIte]
      rcases List.mem_cons.mp he with rfl | he'
      · exact Or.inr List.mem_cons_self
      · rcases mem_or_mem_erase x he' with rfl | her
        · exact Or.inl rfl
        · exact Or.inr (List.mem_cons_of_mem _ her)

private def singleTokenPool (base : BitVec 64) (size : Nat) : VaPool :=
  { tokens := fun a sz => if (size != 0) && (a == base && sz == size) then 1 else 0 }

private theorem vaPoolRelAt_issue_vmaToken (g : VaGranularity) {m m' : Memory} {p : VaPool}
    {base : BitVec 64} {size : Nat}
    (hr : VaPoolRelAt g m (VaPool.add { val := 2 } p))
    (hpos : 0 < size)
    (hsize : size ≤ g.maxVmaBytes)
    (hnowrap : base.toNat + size ≤ 2 ^ 64)
    (hunmap_out : ∀ a : BitVec 64,
      (a.toNat < base.toNat ∨ base.toNat + size ≤ a.toNat) → m.perm a = none → m'.perm a = none) :
    VaPoolRelAt g m' (VaPool.add (singleTokenPool base size) p) := by
  rcases hr with hemp | ⟨entries, obstacles, stackLo, stackSize, hst, hcnt, hbnd, hunmap, hobs, hbud⟩
  · have h0 := hemp.1; dsimp only [VaPool.add] at h0; omega
  · have hv_op : (VaPool.add { val := 2 } p).val = 2 + p.val := rfl
    have hsz_ne : (size != 0) = true := bne_iff_ne.mpr (by omega)
    have hf_tok : singleTokenPool base size =
        { tokens := fun a sz => if a == base && sz == size then 1 else 0 } := by
      simp [singleTokenPool, hsz_ne]
    rw [hf_tok]
    refine Or.inr ⟨(base, size) :: entries, obstacles, stackLo, stackSize, hst,
      fun addr sz => ?_, fun e he => ?_, ?_, hobs, ?_⟩
    · have hc : entries.count (addr, sz) = 0 + p.tokens addr sz := hcnt addr sz
      by_cases heq : (base, size) = (addr, sz)
      · rcases Prod.mk.inj heq with ⟨rfl, rfl⟩
        rw [List.count_cons_self]
        change entries.count (base, size) + 1 =
          (if base == base && size == size then 1 else 0) + p.tokens base size
        simp only [beq_self_eq_true, Bool.and_self, ↓reduceIte]
        omega
      · rw [List.count_cons_of_ne heq]
        have hneq : (addr == base && sz == size) = false := by
          cases ha : addr == base <;> cases hs : sz == size <;> simp_all [beq_iff_eq]
        change entries.count (addr, sz) =
          (if addr == base && sz == size then 1 else 0) + p.tokens addr sz
        rw [hneq]
        simp only [Bool.false_eq_true, ↓reduceIte]
        omega
    · rcases List.mem_cons.mp he with rfl | he'
      · exact ⟨hsize, hnowrap⟩
      · exact hbnd e he'
    · intro a hlo hhi hs hout_ent hout_obs
      have hout_base := hout_ent (base, size) List.mem_cons_self
      exact hunmap_out a hout_base
        (hunmap a hlo hhi hs (fun e he => hout_ent e (List.mem_cons_of_mem _ he)) hout_obs)
    · change (0 + p.val) + 2 * ((base, size) :: entries).length +
        (obstacles.map (fun e => vaObsSlotCost g e.2)).sum ≤ g.initSupply
      simp only [List.length_cons]
      omega

theorem vaSlotsRel_issue_vmaToken_at (g : VaGranularity) {m m' : Memory} {va : VaAccount}
    {base : BitVec 64} {size : Nat}
    (hr : VaSlotsRel m ((fragVaSlotsAt g 2).vaSlots • va))
    (hpos : 0 < size)
    (hsize : size ≤ g.maxVmaBytes)
    (hnowrap : base.toNat + size ≤ 2 ^ 64)
    (hunmap_out : ∀ a : BitVec 64,
      (a.toNat < base.toNat ∨ base.toNat + size ≤ a.toNat) → m.perm a = none → m'.perm a = none) :
    VaSlotsRel m' ((fragVmaTokenAt g base size).vaSlots • va) := by
  have hbw : va.brkWin = none :=
    brkWin_none_of_pool_nonempty g hr (fun he => absurd he.1 (by decide))
  have hbw_in : ((fragVaSlotsAt g 2).vaSlots • va).brkWin = none := by
    cases g <;> exact (Iris.UCMRA.unit_left_id (x := va.brkWin)).trans hbw
  have hbw_out : ((fragVmaTokenAt g base size).vaSlots • va).brkWin = none := by
    cases g <;> exact (Iris.UCMRA.unit_left_id (x := va.brkWin)).trans hbw
  unfold VaSlotsRel at hr ⊢
  rw [hbw_in] at hr
  rw [hbw_out]
  obtain ⟨g0, hemp, hr0⟩ := hr
  by_cases hgg : g = g0
  · subst hgg
    refine ⟨g, fun g' hne => ?_, ?_⟩
    · have he := hemp g' hne
      dsimp only [fragVaSlotsAt] at he
      rw [VaAccount.pool_op] at he
      dsimp only [fragVmaTokenAt]
      rw [VaAccount.pool_op, VaAccount.pool_ofPool_ne _ hne]
      exact vaPool_empty_add VaPool.empty_unit (VaPool.empty_of_add he).2
    · dsimp only [fragVaSlotsAt] at hr0
      rw [VaAccount.pool_op, VaAccount.pool_ofPool_self] at hr0
      dsimp only [fragVmaTokenAt]
      rw [VaAccount.pool_op, VaAccount.pool_ofPool_self]
      exact vaPoolRelAt_issue_vmaToken g hr0 hpos hsize hnowrap hunmap_out
  · have he := hemp g hgg
    dsimp only [fragVaSlotsAt] at he
    rw [VaAccount.pool_op, VaAccount.pool_ofPool_self] at he
    have h0 := he.1
    dsimp only [VaPool.add] at h0
    omega

theorem vaSlotsRel_issue_vmaToken {m m' : Memory} {va : VaAccount}
    {base : BitVec 64} {size : Nat}
    (hr : VaSlotsRel m ((fragVaSlots 2).vaSlots • va))
    (hpos : 0 < size)
    (hsize : size ≤ 2 ^ 36)
    (hnowrap : base.toNat + size ≤ 2 ^ 64)
    (hunmap_out : ∀ a : BitVec 64,
      (a.toNat < base.toNat ∨ base.toNat + size ≤ a.toNat) → m.perm a = none → m'.perm a = none) :
    VaSlotsRel m' ((fragVmaToken base size).vaSlots • va) :=
  vaSlotsRel_issue_vmaToken_at .gib64 hr hpos hsize hnowrap hunmap_out

private theorem vaPoolRelAt_redeem_vmaToken (g : VaGranularity) {m m' : Memory} {p : VaPool}
    {addr : BitVec 64} {size : Nat}
    (hr : VaPoolRelAt g m (VaPool.add (singleTokenPool addr size) p))
    (hpos : 0 < size)
    (hunmap_in : ∀ a : BitVec 64, (a - addr).toNat < size → m'.perm a = none)
    (hunmap_mono : ∀ a : BitVec 64, m.perm a = none → m'.perm a = none) :
    VaPoolRelAt g m' (VaPool.add { val := 2 } p) := by
  have hsz_ne : (size != 0) = true := bne_iff_ne.mpr (by omega)
  have hf_tok : singleTokenPool addr size =
      { tokens := fun a sz => if a == addr && sz == size then 1 else 0 } := by
    simp [singleTokenPool, hsz_ne]
  rw [hf_tok] at hr
  rcases hr with hemp | ⟨entries, obstacles, stackLo, stackSize, hst, hcnt, hbnd, hunmap, hobs, hbud⟩
  · have h0 := hemp.2 addr size
    dsimp only [VaPool.add] at h0
    simp only [beq_self_eq_true, Bool.and_self, ↓reduceIte] at h0
    omega
  · have hcnt_self : entries.count (addr, size) = 1 + p.tokens addr size := by
      have hc := hcnt addr size
      change entries.count (addr, size) =
        (if addr == addr && size == size then 1 else 0) + p.tokens addr size at hc
      simp only [beq_self_eq_true, Bool.and_self, ↓reduceIte] at hc
      exact hc
    have hmem : (addr, size) ∈ entries := mem_of_count_pos (by omega)
    have hnowrap : addr.toNat + size ≤ 2 ^ 64 := (hbnd (addr, size) hmem).2
    let entries' := entries.erase (addr, size)
    have helen : entries'.length = entries.length - 1 := List.length_erase_of_mem hmem
    have hepos : 1 ≤ entries.length := by
      cases entries with
      | nil => cases hmem
      | cons _ _ => simp
    refine Or.inr ⟨entries', obstacles, stackLo, stackSize, hst, fun a sz => ?_,
      fun e he => hbnd e (List.mem_of_mem_erase he), ?_, hobs, ?_⟩
    · by_cases heq : (a, sz) = (addr, size)
      · rcases Prod.mk.inj heq with ⟨rfl, rfl⟩
        dsimp only [entries']
        rw [List.count_erase_self, hcnt_self]
        change (1 + p.tokens a sz) - 1 = 0 + p.tokens a sz
        omega
      · dsimp only [entries']
        rw [List.count_erase_of_ne heq]
        have hc := hcnt a sz
        have hneq : (a == addr && sz == size) = false := by
          cases ha : a == addr <;> cases hs : sz == size <;> simp_all [beq_iff_eq]
        change entries.count (a, sz) =
          (if a == addr && sz == size then 1 else 0) + p.tokens a sz at hc
        rw [hneq] at hc
        exact hc
    · intro a hlo hhi hs hout_ent hout_obs
      by_cases hin : addr.toNat ≤ a.toNat ∧ a.toNat < addr.toNat + size
      · apply hunmap_in a
        have ha_eq : a = addr + BitVec.ofNat 64 (a.toNat - addr.toNat) := by
          apply BitVec.eq_of_toNat_eq
          rw [BitVec.toNat_add, BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega),
            Nat.mod_eq_of_lt (by omega)]
          omega
        have hsub : a - addr = BitVec.ofNat 64 (a.toNat - addr.toNat) := by
          conv => lhs; rw [ha_eq]
          rw [BitVec.add_comm addr, BitVec.add_sub_cancel]
        rw [hsub, BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega)]
        omega
      · apply hunmap_mono a
        refine hunmap a hlo hhi hs (fun e he => ?_) hout_obs
        rcases mem_or_mem_erase (addr, size) he with rfl | her
        · dsimp only; omega
        · exact hout_ent e her
    · change (0 + p.val) + 2 * entries.length +
        (obstacles.map (fun e => vaObsSlotCost g e.2)).sum ≤ g.initSupply at hbud
      change (2 + p.val) + 2 * entries'.length +
        (obstacles.map (fun e => vaObsSlotCost g e.2)).sum ≤ g.initSupply
      omega

theorem vaSlotsRel_redeem_vmaToken_at (g : VaGranularity) {m m' : Memory} {va : VaAccount}
    {addr : BitVec 64} {size : Nat}
    (hr : VaSlotsRel m ((fragVmaTokenAt g addr size).vaSlots • va))
    (hpos : 0 < size)
    (hunmap_in : ∀ a : BitVec 64, (a - addr).toNat < size → m'.perm a = none)
    (hunmap_mono : ∀ a : BitVec 64, m.perm a = none → m'.perm a = none) :
    VaSlotsRel m' ((fragVaSlotsAt g 2).vaSlots • va) := by
  have hsz_ne : (size != 0) = true := bne_iff_ne.mpr (by omega)
  have hbw : va.brkWin = none :=
    brkWin_none_of_pool_nonempty g hr (fun he => by
      have h0 := he.2 addr size
      simp only [hsz_ne, beq_self_eq_true, Bool.and_self, ↓reduceIte] at h0
      omega)
  have hbw_in : ((fragVmaTokenAt g addr size).vaSlots • va).brkWin = none := by
    cases g <;> exact (Iris.UCMRA.unit_left_id (x := va.brkWin)).trans hbw
  have hbw_out : ((fragVaSlotsAt g 2).vaSlots • va).brkWin = none := by
    cases g <;> exact (Iris.UCMRA.unit_left_id (x := va.brkWin)).trans hbw
  unfold VaSlotsRel at hr ⊢
  rw [hbw_in] at hr
  rw [hbw_out]
  obtain ⟨g0, hemp, hr0⟩ := hr
  by_cases hgg : g = g0
  · subst hgg
    refine ⟨g, fun g' hne => ?_, ?_⟩
    · have he := hemp g' hne
      dsimp only [fragVmaTokenAt] at he
      rw [VaAccount.pool_op] at he
      dsimp only [fragVaSlotsAt]
      rw [VaAccount.pool_op, VaAccount.pool_ofPool_ne _ hne]
      exact vaPool_empty_add VaPool.empty_unit (VaPool.empty_of_add he).2
    · dsimp only [fragVmaTokenAt] at hr0
      rw [VaAccount.pool_op, VaAccount.pool_ofPool_self] at hr0
      dsimp only [fragVaSlotsAt]
      rw [VaAccount.pool_op, VaAccount.pool_ofPool_self]
      exact vaPoolRelAt_redeem_vmaToken g hr0 hpos hunmap_in hunmap_mono
  · have he := hemp g hgg
    dsimp only [fragVmaTokenAt] at he
    rw [VaAccount.pool_op, VaAccount.pool_ofPool_self] at he
    have h0 := he.2 addr size
    dsimp only [VaPool.add] at h0
    simp only [hsz_ne, beq_self_eq_true, Bool.and_self, ↓reduceIte] at h0
    omega

theorem vaSlotsRel_redeem_vmaToken {m m' : Memory} {va : VaAccount}
    {addr : BitVec 64} {size : Nat}
    (hr : VaSlotsRel m ((fragVmaToken addr size).vaSlots • va))
    (hpos : 0 < size)
    (hunmap_in : ∀ a : BitVec 64, (a - addr).toNat < size → m'.perm a = none)
    (hunmap_mono : ∀ a : BitVec 64, m.perm a = none → m'.perm a = none) :
    VaSlotsRel m' ((fragVaSlots 2).vaSlots • va) :=
  vaSlotsRel_redeem_vmaToken_at .gib64 hr hpos hunmap_in hunmap_mono

private theorem vaPoolRelAt_remap_vmaToken (g : VaGranularity) {m m' : Memory} {p : VaPool}
    {oldAddr newBase : BitVec 64} {oldSize newSize : Nat}
    (hr : VaPoolRelAt g m (VaPool.add (singleTokenPool oldAddr oldSize) (VaPool.add { val := 2 } p)))
    (hold_pos : 0 < oldSize)
    (hnew_pos : 0 < newSize)
    (hnew_le : newSize ≤ g.maxVmaBytes)
    (hnew_nowrap : newBase.toNat + newSize ≤ 2 ^ 64)
    (hunmap_old : ∀ a : BitVec 64,
      (a.toNat < newBase.toNat ∨ newBase.toNat + newSize ≤ a.toNat) →
      (a - oldAddr).toNat < oldSize → m'.perm a = none)
    (hunmap_out : ∀ a : BitVec 64,
      (a.toNat < newBase.toNat ∨ newBase.toNat + newSize ≤ a.toNat) →
      ¬ (a - oldAddr).toNat < oldSize → m.perm a = none → m'.perm a = none) :
    VaPoolRelAt g m' (VaPool.add (singleTokenPool newBase newSize) (VaPool.add { val := 2 } p)) := by
  have hold_ne : (oldSize != 0) = true := bne_iff_ne.mpr (by omega)
  have hnew_ne : (newSize != 0) = true := bne_iff_ne.mpr (by omega)
  have hf_old : singleTokenPool oldAddr oldSize =
      { tokens := fun a sz => if a == oldAddr && sz == oldSize then 1 else 0 } := by
    simp [singleTokenPool, hold_ne]
  have hf_new : singleTokenPool newBase newSize =
      { tokens := fun a sz => if a == newBase && sz == newSize then 1 else 0 } := by
    simp [singleTokenPool, hnew_ne]
  rw [hf_old] at hr
  rw [hf_new]
  rcases hr with hemp | ⟨entries, obstacles, stackLo, stackSize, hst, hcnt, hbnd, hunmap, hobs, hbud⟩
  · have h0 := hemp.1; dsimp only [VaPool.add] at h0; omega
  · have hcnt_self : entries.count (oldAddr, oldSize) = 1 + (0 + p.tokens oldAddr oldSize) := by
      have hc := hcnt oldAddr oldSize
      change entries.count (oldAddr, oldSize) =
        (if oldAddr == oldAddr && oldSize == oldSize then 1 else 0) +
          (0 + p.tokens oldAddr oldSize) at hc
      simp only [beq_self_eq_true, Bool.and_self, ↓reduceIte] at hc
      exact hc
    have hmem : (oldAddr, oldSize) ∈ entries := mem_of_count_pos (by omega)
    have hold_nowrap : oldAddr.toNat + oldSize ≤ 2 ^ 64 := (hbnd (oldAddr, oldSize) hmem).2
    let mid := entries.erase (oldAddr, oldSize)
    have hmid_len : mid.length = entries.length - 1 := List.length_erase_of_mem hmem
    have hepos : 1 ≤ entries.length := by
      cases entries with
      | nil => cases hmem
      | cons _ _ => simp
    have hmid_cnt : ∀ a sz, mid.count (a, sz) = p.tokens a sz := by
      intro a sz
      by_cases heq : (a, sz) = (oldAddr, oldSize)
      · rcases Prod.mk.inj heq with ⟨rfl, rfl⟩
        dsimp only [mid]
        rw [List.count_erase_self, hcnt_self]
        omega
      · dsimp only [mid]
        rw [List.count_erase_of_ne heq]
        have hc := hcnt a sz
        have hneq : (a == oldAddr && sz == oldSize) = false := by
          cases ha : a == oldAddr <;> cases hs : sz == oldSize <;> simp_all [beq_iff_eq]
        change entries.count (a, sz) =
          (if a == oldAddr && sz == oldSize then 1 else 0) + (0 + p.tokens a sz) at hc
        rw [hneq] at hc
        simp only [Bool.false_eq_true, ↓reduceIte] at hc
        omega
    refine Or.inr ⟨(newBase, newSize) :: mid, obstacles, stackLo, stackSize, hst,
      fun a sz => ?_, fun e he => ?_, ?_, hobs, ?_⟩
    · by_cases heq : (newBase, newSize) = (a, sz)
      · rcases Prod.mk.inj heq with ⟨rfl, rfl⟩
        rw [List.count_cons_self, hmid_cnt]
        change p.tokens newBase newSize + 1 =
          (if newBase == newBase && newSize == newSize then 1 else 0) +
            (0 + p.tokens newBase newSize)
        simp only [beq_self_eq_true, Bool.and_self, ↓reduceIte]
        omega
      · rw [List.count_cons_of_ne heq, hmid_cnt]
        have hneq : (a == newBase && sz == newSize) = false := by
          cases ha : a == newBase <;> cases hs : sz == newSize <;> simp_all [beq_iff_eq]
        change p.tokens a sz =
          (if a == newBase && sz == newSize then 1 else 0) + (0 + p.tokens a sz)
        rw [hneq]
        simp only [Bool.false_eq_true, ↓reduceIte]
        omega
    · rcases List.mem_cons.mp he with rfl | he'
      · exact ⟨hnew_le, hnew_nowrap⟩
      · exact hbnd e (List.mem_of_mem_erase he')
    · intro a hlo hhi hs hout_ent hout_obs
      have hout_new := hout_ent (newBase, newSize) List.mem_cons_self
      by_cases hin_old : oldAddr.toNat ≤ a.toNat ∧ a.toNat < oldAddr.toNat + oldSize
      · apply hunmap_old a hout_new
        have ha_eq : a = oldAddr + BitVec.ofNat 64 (a.toNat - oldAddr.toNat) := by
          apply BitVec.eq_of_toNat_eq
          rw [BitVec.toNat_add, BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega),
            Nat.mod_eq_of_lt (by omega)]
          omega
        have hsub : a - oldAddr = BitVec.ofNat 64 (a.toNat - oldAddr.toNat) := by
          conv => lhs; rw [ha_eq]
          rw [BitVec.add_comm oldAddr, BitVec.add_sub_cancel]
        rw [hsub, BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega)]
        omega
      · have hnot_sub : ¬ (a - oldAddr).toNat < oldSize := by
          intro hlt
          have h1 : BitVec.ofNat 64 (a - oldAddr).toNat = a - oldAddr :=
            (BitVec.ofNat_toNat 64 (a - oldAddr)).trans (BitVec.setWidth_eq _)
          have ha_eq : oldAddr + BitVec.ofNat 64 (a - oldAddr).toNat = a := by
            rw [h1, BitVec.add_comm oldAddr, BitVec.sub_add_cancel]
          have htonat := congrArg BitVec.toNat ha_eq
          rw [BitVec.toNat_add, BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega),
            Nat.mod_eq_of_lt (by omega)] at htonat
          omega
        apply hunmap_out a hout_new hnot_sub
        refine hunmap a hlo hhi hs (fun e he => ?_) hout_obs
        rcases mem_or_mem_erase (oldAddr, oldSize) he with rfl | her
        · dsimp only; omega
        · exact hout_ent e (List.mem_cons_of_mem _ her)
    · change (0 + (2 + p.val)) + 2 * entries.length +
        (obstacles.map (fun e => vaObsSlotCost g e.2)).sum ≤ g.initSupply at hbud
      change (0 + (2 + p.val)) + 2 * ((newBase, newSize) :: mid).length +
        (obstacles.map (fun e => vaObsSlotCost g e.2)).sum ≤ g.initSupply
      simp only [List.length_cons]
      omega

theorem vaSlotsRel_remap_vmaToken_at (g : VaGranularity) {m m' : Memory} {va : VaAccount}
    {oldAddr newBase : BitVec 64} {oldSize newSize : Nat}
    (hr : VaSlotsRel m ((fragVmaTokenAt g oldAddr oldSize).vaSlots • ((fragVaSlotsAt g 2).vaSlots • va)))
    (hold_pos : 0 < oldSize)
    (hnew_pos : 0 < newSize)
    (hnew_le : newSize ≤ g.maxVmaBytes)
    (hnew_nowrap : newBase.toNat + newSize ≤ 2 ^ 64)
    (hunmap_old : ∀ a : BitVec 64,
      (a.toNat < newBase.toNat ∨ newBase.toNat + newSize ≤ a.toNat) →
      (a - oldAddr).toNat < oldSize → m'.perm a = none)
    (hunmap_out : ∀ a : BitVec 64,
      (a.toNat < newBase.toNat ∨ newBase.toNat + newSize ≤ a.toNat) →
      ¬ (a - oldAddr).toNat < oldSize → m.perm a = none → m'.perm a = none) :
    VaSlotsRel m' ((fragVmaTokenAt g newBase newSize).vaSlots • ((fragVaSlotsAt g 2).vaSlots • va)) := by
  have hsz_old : (oldSize != 0) = true := bne_iff_ne.mpr (by omega)
  have hbw_inner : ((fragVaSlotsAt g 2).vaSlots • va).brkWin = none :=
    brkWin_none_of_pool_nonempty g hr (fun he => by
      have h0 := he.2 oldAddr oldSize
      simp only [hsz_old, beq_self_eq_true, Bool.and_self, ↓reduceIte] at h0
      omega)
  have hbw_in : ((fragVmaTokenAt g oldAddr oldSize).vaSlots •
      ((fragVaSlotsAt g 2).vaSlots • va)).brkWin = none := by
    cases g <;> exact (Iris.UCMRA.unit_left_id (x := ((fragVaSlotsAt _ 2).vaSlots • va).brkWin)).trans hbw_inner
  have hbw_out : ((fragVmaTokenAt g newBase newSize).vaSlots •
      ((fragVaSlotsAt g 2).vaSlots • va)).brkWin = none := by
    cases g <;> exact (Iris.UCMRA.unit_left_id (x := ((fragVaSlotsAt _ 2).vaSlots • va).brkWin)).trans hbw_inner
  unfold VaSlotsRel at hr ⊢
  rw [hbw_in] at hr
  rw [hbw_out]
  obtain ⟨g0, hemp, hr0⟩ := hr
  by_cases hgg : g = g0
  · subst hgg
    refine ⟨g, fun g' hne => ?_, ?_⟩
    · have he := hemp g' hne
      dsimp only [fragVmaTokenAt, fragVaSlotsAt] at he
      rw [VaAccount.pool_op, VaAccount.pool_op] at he
      have he_va := (VaPool.empty_of_add (VaPool.empty_of_add he).2).2
      dsimp only [fragVmaTokenAt, fragVaSlotsAt]
      rw [VaAccount.pool_op, VaAccount.pool_op,
        VaAccount.pool_ofPool_ne _ hne, VaAccount.pool_ofPool_ne _ hne]
      exact vaPool_empty_add VaPool.empty_unit (vaPool_empty_add VaPool.empty_unit he_va)
    · dsimp only [fragVmaTokenAt, fragVaSlotsAt] at hr0
      rw [VaAccount.pool_op, VaAccount.pool_op,
        VaAccount.pool_ofPool_self, VaAccount.pool_ofPool_self] at hr0
      dsimp only [fragVmaTokenAt, fragVaSlotsAt]
      rw [VaAccount.pool_op, VaAccount.pool_op,
        VaAccount.pool_ofPool_self, VaAccount.pool_ofPool_self]
      exact vaPoolRelAt_remap_vmaToken g hr0 hold_pos hnew_pos hnew_le
        hnew_nowrap hunmap_old hunmap_out
  · have he := hemp g hgg
    dsimp only [fragVmaTokenAt, fragVaSlotsAt] at he
    rw [VaAccount.pool_op, VaAccount.pool_op,
      VaAccount.pool_ofPool_self, VaAccount.pool_ofPool_self] at he
    have h0 := he.1
    dsimp only [VaPool.add] at h0
    omega

theorem vaSlotsRel_remap_vmaToken {m m' : Memory} {va : VaAccount}
    {oldAddr newBase : BitVec 64} {oldSize newSize : Nat}
    (hr : VaSlotsRel m ((fragVmaToken oldAddr oldSize).vaSlots • ((fragVaSlots 2).vaSlots • va)))
    (hold_pos : 0 < oldSize)
    (hnew_pos : 0 < newSize)
    (hnew36 : newSize ≤ 2 ^ 36)
    (hnew_nowrap : newBase.toNat + newSize ≤ 2 ^ 64)
    (hunmap_old : ∀ a : BitVec 64,
      (a.toNat < newBase.toNat ∨ newBase.toNat + newSize ≤ a.toNat) →
      (a - oldAddr).toNat < oldSize → m'.perm a = none)
    (hunmap_out : ∀ a : BitVec 64,
      (a.toNat < newBase.toNat ∨ newBase.toNat + newSize ≤ a.toNat) →
      ¬ (a - oldAddr).toNat < oldSize → m.perm a = none → m'.perm a = none) :
    VaSlotsRel m' ((fragVmaToken newBase newSize).vaSlots • ((fragVaSlots 2).vaSlots • va)) :=
  vaSlotsRel_remap_vmaToken_at .gib64 hr hold_pos hnew_pos hnew36 hnew_nowrap hunmap_old hunmap_out

end Carbon
