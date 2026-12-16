/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Logic
public import ProofLib.Process.ElfInit
public import ProofLib.Process.StaticCarve

/-!
# Exclusive Deterministic `SYS_brk` Growth & Whole-Process Adequacy (`ProofLib.Process.Brk`)

- **Layer / Role**: Untrusted process & VM proof infrastructure (`ProofLib:Proof`, zero `Iris` imports).
- **Purpose & Key Exports**:
  1. Persistent-code-context `SYS_brk` (`214`) rules (`Reaches.step_sys_brk_query_det_in_ctx`,
     `Reaches.step_sys_brk_same_det_in_ctx`, `Reaches.step_sys_brk_noop_det_in_ctx`,
     `Reaches.step_sys_brk_grow_zero_det_in_ctx`, and page-aligned
     `Reaches.step_sys_brk_grow_zero_aligned_det_in_ctx`) yielding exclusive RW zero-initialized
     bytes `ptsTo ... .full (List.replicate len 0#8) ∗ anonRange ...` at `0` `vaSlots` cost.
  2. Post-`execve` unmapped heap-to-stack gap proof (`Carbon.Process.loadState_unmapped_brk_gap`),
     whole-binary `ElfRunsTo` / `ElfCorrect` / `ElfSafe` adequacy bridges seeded with
     `brkUnmapped img.brkStart.toNat STACK_BASE_MIN`, and `world_init_brk_of_carve_static`.
-/

set_option autoImplicit false

public section

namespace Carbon

open Arm64
open Arm64.Process hiding pageAlignUp

namespace Reaches

/-- Deterministic `SYS_brk` (`214`) query (`rb.x0 = 0#64` or `rb.x0 < brkStart`): returns `curBrk`
    in `X0` while preserving `brkOwn brkStart curBrk`. -/
theorem step_sys_brk_query_det_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {brkStart curBrk : BitVec 64} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_BRK)
    (hq : rb.x0 = 0#64 ∨ rb.x0.ult brkStart = true)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := curBrk } ∗ brkOwn brkStart curBrk ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ brkOwn brkStart curBrk ∗ R) post :=
  step_sys_brk_query_in_ctx hcode halign hnr hq hcont

/-- Deterministic same-page `SYS_brk` (`214`) adjustment (`rb.x0 ≠ 0#64`, `rb.x0 ≥ brkStart`,
    `pageAlignUp rb.x0.toNat = pageAlignUp curBrk.toNat`): updates `brkOwn` to `rb.x0` and returns
    `X0 = rb.x0` without consuming physical memory or VA slots. -/
theorem step_sys_brk_same_det_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {brkStart curBrk : BitVec 64} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_BRK)
    (hne0 : rb.x0 ≠ 0#64)
    (hge_start : rb.x0.ult brkStart = false)
    (hsame_pg : Arm64.pageAlignUp rb.x0.toNat = Arm64.pageAlignUp curBrk.toNat)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := rb.x0 } ∗ brkOwn brkStart rb.x0 ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ brkOwn brkStart curBrk ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ brkOwn brkStart curBrk ∗ R) =
      (ctx ∗ (regsOwn rb ∗ brkOwn brkStart curBrk) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode (step_sys_brk_same_det halign hnr hne0 hge_start hsame_pg) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := rb.x0 } ∗ brkOwn brkStart rb.x0) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := rb.x0 } ∗ brkOwn brkStart rb.x0 ∗ R) by ac_rfl]
  exact hcont

/-- Deterministic no-op `SYS_brk` (`214`) call at `rb.x0 = curBrk` (`curBrk ≠ 0#64`,
    `curBrk ≥ brkStart`). -/
theorem step_sys_brk_noop_det_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {brkStart curBrk : BitVec 64} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_BRK)
    (hx0 : rb.x0 = curBrk)
    (hne0 : curBrk ≠ 0#64)
    (hge_start : curBrk.ult brkStart = false)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := curBrk } ∗ brkOwn brkStart curBrk ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ brkOwn brkStart curBrk ∗ R) post := by
  cases hx0
  exact step_sys_brk_same_det_in_ctx hcode halign hnr hne0 hge_start rfl hcont

/-- Exclusive deterministic zero-filled `SYS_brk` (`214`) growth in persistent code context `ctx`:
    when `lo ≤ oldPage`, `oldPage < newPage`, and `newPage + BRK_GUARD_GAP ≤ hi` inside
    `brkUnmapped lo hi`, `SYS_brk(rb.x0)` deterministically returns `X0 = rb.x0`, updates `brkOwn`
    to `rb.x0`, advances `brkUnmapped` to `[newPage, hi)`, consumes `physMem growBytes`, and yields
    exclusive RW zero-initialized bytes `ptsTo (BitVec.ofNat 64 oldPage) .full (List.replicate growBytes 0#8)`
    paired with `anonRange`. -/
theorem step_sys_brk_grow_zero_det_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {brkStart curBrk : BitVec 64} {lo hi : Nat}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_BRK)
    (hne0 : rb.x0 ≠ 0#64)
    (hge_start : rb.x0.ult brkStart = false)
    (hlo : lo ≤ Arm64.pageAlignUp curBrk.toNat)
    (hgrow : Arm64.pageAlignUp curBrk.toNat < Arm64.pageAlignUp rb.x0.toNat)
    (hhi : Arm64.pageAlignUp rb.x0.toNat + BRK_GUARD_GAP ≤ hi)
    (hcont :
      let oldPage := Arm64.pageAlignUp curBrk.toNat
      let newPage := Arm64.pageAlignUp rb.x0.toNat
      let growBytes := newPage - oldPage
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := rb.x0 } ∗ brkOwn brkStart rb.x0 ∗
         brkUnmapped newPage hi ∗
         ptsTo (BitVec.ofNat 64 oldPage) .full (List.replicate growBytes 0#8) ∗
         anonRange (BitVec.ofNat 64 oldPage) growBytes ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ brkOwn brkStart curBrk ∗ brkUnmapped lo hi ∗
       physMem (Arm64.pageAlignUp rb.x0.toNat - Arm64.pageAlignUp curBrk.toNat) ∗ R) post := by
  let oldPage := Arm64.pageAlignUp curBrk.toNat
  let newPage := Arm64.pageAlignUp rb.x0.toNat
  let growBytes := newPage - oldPage
  rw [show (ctx ∗ regsOwn rb ∗ brkOwn brkStart curBrk ∗ brkUnmapped lo hi ∗ physMem growBytes ∗ R) =
      (ctx ∗ (regsOwn rb ∗ brkOwn brkStart curBrk ∗ brkUnmapped lo hi ∗ physMem growBytes) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_brk_grow_zero_det halign hnr hne0 hge_start hlo hgrow hhi) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := rb.x0 } ∗ brkOwn brkStart rb.x0 ∗
        brkUnmapped newPage hi ∗
        ptsTo (BitVec.ofNat 64 oldPage) .full (List.replicate growBytes 0#8) ∗
        anonRange (BitVec.ofNat 64 oldPage) growBytes) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := rb.x0 } ∗ brkOwn brkStart rb.x0 ∗
        brkUnmapped newPage hi ∗
        ptsTo (BitVec.ofNat 64 oldPage) .full (List.replicate growBytes 0#8) ∗
        anonRange (BitVec.ofNat 64 oldPage) growBytes ∗ R) by ac_rfl]
  exact hcont

private theorem pageAlignUp_eq_self_of_aligned {n : Nat} (h : n % PAGE_SIZE = 0) :
    Arm64.pageAlignUp n = n := by
  unfold Arm64.pageAlignUp
  have hps : PAGE_SIZE = 4096 := rfl
  rw [hps] at h ⊢
  omega

/-- Page-aligned specialization of `step_sys_brk_grow_zero_det_in_ctx`: when `curBrk` and `len > 0`
    are 4 KiB page-aligned (`curBrk.toNat % PAGE_SIZE = 0`, `len % PAGE_SIZE = 0`) and
    `rb.x0 = curBrk + BitVec.ofNat 64 len` fits with `BRK_GUARD_GAP` inside `brkUnmapped lo hi`,
    `SYS_brk(newBrk)` deterministically returns `newBrk`, advances `brkOwn` and `brkUnmapped`,
    consumes `physMem len`, and yields `ptsTo curBrk .full (List.replicate len 0#8) ∗ anonRange curBrk len`. -/
theorem step_sys_brk_grow_zero_aligned_det_in_ctx {onExit : ProcessOutcome → Prop}
    {pc : BitVec 64} {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {brkStart curBrk : BitVec 64} {len lo hi : Nat}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_BRK)
    (hx0 : rb.x0 = curBrk + BitVec.ofNat 64 len)
    (hcur_pg : curBrk.toNat % PAGE_SIZE = 0)
    (hlen_pg : len % PAGE_SIZE = 0)
    (hlen_pos : 0 < len)
    (hge_start : brkStart.toNat ≤ curBrk.toNat)
    (hlo : lo ≤ curBrk.toNat)
    (hhi : curBrk.toNat + len + BRK_GUARD_GAP ≤ hi)
    (hcont :
      let newBrk := curBrk + BitVec.ofNat 64 len
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := newBrk } ∗ brkOwn brkStart newBrk ∗
         brkUnmapped (curBrk.toNat + len) hi ∗
         ptsTo curBrk .full (List.replicate len 0#8) ∗
         anonRange curBrk len ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ brkOwn brkStart curBrk ∗ brkUnmapped lo hi ∗ physMem len ∗ R) post := by
  have hass :
      (ctx ∗ regsOwn rb ∗ brkOwn brkStart curBrk ∗ brkUnmapped lo hi ∗ physMem len ∗ R) ⊢
      (⌜lo ≤ hi ∧ hi ≤ USER_VA_LIMIT⌝ ∗
        (ctx ∗ regsOwn rb ∗ brkOwn brkStart curBrk ∗ brkUnmapped lo hi ∗ physMem len ∗ R)) := by
    rw [show (ctx ∗ regsOwn rb ∗ brkOwn brkStart curBrk ∗ brkUnmapped lo hi ∗ physMem len ∗ R) =
        (brkUnmapped lo hi ∗ (ctx ∗ regsOwn rb ∗ brkOwn brkStart curBrk ∗ physMem len ∗ R)) by ac_rfl]
    refine Entails.trans (sepConj_mono_left _ (assert_pure_left (brkUnmapped_bounds lo hi))) ?_
    exact Entails.of_eq (by ac_rfl)
  refine mono_pre hass (pure_left fun ⟨_, hhi_va⟩ => ?_)
  have hva_val : USER_VA_LIMIT = 2 ^ 48 := rfl
  have hnew_lt64 : curBrk.toNat + len < 2 ^ 64 := by omega
  have hnew_nat : rb.x0.toNat = curBrk.toNat + len := by
    rw [hx0, BitVec.toNat_add, BitVec.toNat_ofNat]; omega
  have hold_pg : Arm64.pageAlignUp curBrk.toNat = curBrk.toNat :=
    pageAlignUp_eq_self_of_aligned hcur_pg
  have hnew_pg : Arm64.pageAlignUp rb.x0.toNat = curBrk.toNat + len := by
    rw [hnew_nat]
    apply pageAlignUp_eq_self_of_aligned
    have hps : PAGE_SIZE = 4096 := rfl
    rw [hps] at hcur_pg hlen_pg ⊢
    omega
  have hne0 : rb.x0 ≠ 0#64 := fun h0 => by
    have : rb.x0.toNat = 0 := by rw [h0]; rfl
    omega
  have hult_f : rb.x0.ult brkStart = false := by
    rw [BitVec.ult_eq_decide]
    exact decide_eq_false (by omega)
  have hgrow_eq : Arm64.pageAlignUp rb.x0.toNat - Arm64.pageAlignUp curBrk.toNat = len := by
    rw [hold_pg, hnew_pg]; omega
  have hold_bv : BitVec.ofNat 64 (Arm64.pageAlignUp curBrk.toNat) = curBrk := by
    rw [hold_pg]; exact BitVec.ofNat_toNat 64 curBrk
  rw [← hgrow_eq]
  refine step_sys_brk_grow_zero_det_in_ctx hcode halign hnr hne0 hult_f
    (by rw [hold_pg]; exact hlo) (by rw [hold_pg, hnew_pg]; omega)
    (by rw [hnew_pg]; exact hhi) ?_
  dsimp only
  rw [hgrow_eq, hnew_pg, hold_bv, hx0]
  have hrb_eq : { rb with x0 := curBrk + BitVec.ofNat 64 len } = rb := by
    cases rb; dsimp only at hx0; subst hx0; rfl
  dsimp only at hcont
  rwa [hrb_eq] at hcont

end Reaches

namespace Process

open Arm64 Arm64.Process

private theorem except_ite_err_ok_local {ε α : Type} {P : Prop} [Decidable P]
    {msg : ε} {k : Except ε α} {v : α}
    (h : (if P then Except.error msg else k) = Except.ok v) :
    ¬ P ∧ k = Except.ok v := by
  split at h
  · cases h
  · rename_i hnp; exact ⟨hnp, h⟩

private theorem except_bind_ok_local {ε α β : Type} {m : Except ε α} {f : α → Except ε β} {v : β}
    (h : (m >>= f) = Except.ok v) :
    ∃ x, m = Except.ok x ∧ f x = Except.ok v := by
  cases m with
  | error _ => cases h
  | ok x => exact ⟨x, rfl, h⟩

private theorem findSome_append_of_none_local {α β : Type} (xs ys : List α) (f : α → Option β)
    (hnone : ∀ x ∈ xs, f x = none) :
    (xs ++ ys).findSome? f = ys.findSome? f := by
  induction xs with
  | nil => rfl
  | cons x xs ih =>
    simp [hnone x (List.mem_cons_self ..), ih fun y hy => hnone y (List.mem_cons_of_mem x hy)]

private theorem bv_sub_toNat_of_le_local {a b : BitVec 64} (hle : b.toNat ≤ a.toNat) :
    (a - b).toNat = a.toNat - b.toNat := by
  have ha := a.isLt; have hb := b.isLt
  rw [BitVec.toNat_sub]
  have heq : 2 ^ 64 - b.toNat + a.toNat = 2 ^ 64 + (a.toNat - b.toNat) := by omega
  rw [heq, Nat.add_mod_left, Nat.mod_eq_of_lt (by omega)]

private theorem bv_sub_toNat_of_lt_local {a b : BitVec 64} (hlt : a.toNat < b.toNat) :
    (a - b).toNat = 2 ^ 64 + a.toNat - b.toNat := by
  have ha := a.isLt; have hb := b.isLt
  rw [BitVec.toNat_sub]
  have heq : 2 ^ 64 - b.toNat + a.toNat = 2 ^ 64 + a.toNat - b.toNat := by omega
  rw [heq, Nat.mod_eq_of_lt (by omega)]

/-- Every virtual address in `[img.brkStart.toNat, STACK_BASE_MIN)` is unmapped (`s0.mem.perm a = none`)
    in a freshly loaded ELF state `img.loadState inputs = .ok s0`. -/
theorem loadState_unmapped_brk_gap {img : ElfImage} {inputs : ProcessInputs} {s0 : State}
    (hvalid : inputs.Valid)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hload : img.loadState inputs = .ok s0) :
    ∀ a : BitVec 64, img.brkStart.toNat ≤ a.toNat → a.toNat < STACK_BASE_MIN →
      s0.mem.perm a = none := by
  have hb := execve_nat_bounds hvalid
  have hbld_ok := buildInitialStack_eq_ok (img := img) hvalid (by omega)
  have hload_cp := hload
  unfold ElfImage.loadState at hload_cp
  dsimp only at hload_cp
  obtain ⟨hnwf, hload_cp⟩ := except_ite_err_ok_local hload_cp
  obtain ⟨_, hload_cp⟩ := except_ite_err_ok_local hload_cp
  obtain ⟨_, hload_cp⟩ := except_ite_err_ok_local hload_cp
  obtain ⟨⟨sp, stackRegion⟩, hbld, hok⟩ := except_bind_ok_local hload_cp
  rw [hbld_ok] at hbld
  injection hbld with hpair
  injection hpair with hsp hreg
  subst hsp hreg
  injection hok with hs0
  subst hs0
  simp only [Bool.not_eq_true', Bool.not_eq_false] at hnwf
  have hwf_u := hnwf
  unfold ElfImage.WellFormed at hwf_u
  simp only [Bool.and_eq_true, and_assoc] at hwf_u
  rcases hwf_u with ⟨_, _, _, _, _, hall_seg⟩
  let frame := execveFrameBytes inputs img.phdrVaddr img.phent img.phnum img.entry
  have hframe_len : frame.length = 8 * execveTableWordCount inputs + execveInfoLen inputs :=
    length_execveFrameBytes _ _ _ _ hvalid.2.1.1.random16
  intro a ha_lo ha_hi
  have hbase_none :
      Snapshot.loadCellAt
        (img.segments ++ [{ start := execveInitialSp inputs, perm := Perm.rw, bytes := frame }]) a =
      none := by
    unfold Snapshot.loadCellAt
    rw [findSome_append_of_none_local]
    · have hlt_sp : a.toNat < (execveInitialSp inputs).toNat := by omega
      have hwrap := bv_sub_toNat_of_lt_local hlt_sp
      have hnlt : ¬ ((a - execveInitialSp inputs).toNat < frame.length) := by omega
      simp only [List.findSome?_cons, List.findSome?_nil, hnlt, ↓reduceDIte]
    · intro r hr
      have hr_le : r.start.toNat + r.bytes.length ≤ img.brkStart.toNat :=
        of_decide_eq_true (List.all_eq_true.mp hall_seg r hr)
      have hnlt : ¬ ((a - r.start).toNat < r.bytes.length) := by
        by_cases hle : r.start.toNat ≤ a.toNat
        · have hsub := bv_sub_toNat_of_le_local hle; omega
        · have hwrap := bv_sub_toNat_of_lt_local (a := a) (b := r.start) (by omega)
          have := r.start.isLt; omega
      simp only [hnlt, ↓reduceDIte]
  have ha_off : decide ((a - execveStackBase inputs).toNat < inputs.init.stackSize) = false := by
    apply decide_eq_false
    have hlt_b : a.toNat < (execveStackBase inputs).toNat := by omega
    have hwrap := bv_sub_toNat_of_lt_local hlt_b
    have htask : TASK_SIZE = 2 ^ 48 := rfl
    omega
  have hs0_cell :
      ((⟨Snapshot.loadCellAt
          (img.segments ++ [{ start := execveInitialSp inputs, perm := Perm.rw, bytes := frame }])⟩ :
          Memory).mapZero (execveStackBase inputs) inputs.init.stackSize).cells a = none := by
    dsimp only [Mem.mapZero]
    rw [ha_off, Bool.false_and]
    exact hbase_none
  dsimp only [execveStackBase, execveStackBaseNat, frame] at hs0_cell
  simp [Mem.perm, hs0_cell]

/-- Whole-binary `ElfRunsTo` adequacy from `ExecAt` on `fullStateWorldBrk img.brkStart.toNat STACK_BASE_MIN s0`. -/
theorem elfRunsTo_of_loadState_execAt_brk {elfBytes : List (BitVec 8)} {img : ElfImage}
    {pre : ProcessInputs → Prop} {post : ProcessInputs → ProcessOutcome → Prop}
    {oom : ProcessInputs → State → Prop}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hvalid : ∀ inputs, pre inputs → inputs.Valid)
    (hexec : ∀ inputs s0, pre inputs → img.loadState inputs = .ok s0 →
      fullStateWorldBrk img.brkStart.toNat STACK_BASE_MIN s0 ⊢ ExecAt (post inputs) img.entry) :
    ElfRunsTo elfBytes pre post oom Program.pureMem := by
  refine ⟨img, hparse, fun inputs hpre => ?_⟩
  have hv := hvalid inputs hpre
  obtain ⟨s0, hs0⟩ := loadState_ok_of_valid (elfImage_parse_props hparse).1 hbrk hv
  have hlim : STACK_BASE_MIN ≤ USER_VA_LIMIT := by decide
  exact ⟨s0, hs0, elf_loadState_adequacy_brk hv.2.1.2.top_aligned.2 hs0 hbrk hlim
    (loadState_unmapped_brk_gap hv hbrk hs0) (hexec inputs s0 hpre hs0)⟩

/-- Whole-binary `ElfRunsTo` adequacy from `Reaches ... (fullStateWorldBrk img.brkStart.toNat STACK_BASE_MIN s0) (fun _ => ⌜False⌝)`. -/
theorem elfRunsTo_of_loadState_reaches_brk {elfBytes : List (BitVec 8)} {img : ElfImage}
    {pre : ProcessInputs → Prop} {post : ProcessInputs → ProcessOutcome → Prop}
    {oom : ProcessInputs → State → Prop}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hvalid : ∀ inputs, pre inputs → inputs.Valid)
    (hrun : ∀ inputs s0, pre inputs → img.loadState inputs = .ok s0 →
      Reaches (post inputs) img.entry
        (fullStateWorldBrk img.brkStart.toNat STACK_BASE_MIN s0) (fun _ => ⌜False⌝)) :
    ElfRunsTo elfBytes pre post oom Program.pureMem :=
  elfRunsTo_of_loadState_execAt_brk hparse hbrk hvalid fun inputs s0 hpre hs0 =>
    (hrun inputs s0 hpre hs0).to_execAt fun _ => false_elim _

/-- Whole-binary `ElfCorrect` bridge seeded with `brkUnmapped img.brkStart.toNat STACK_BASE_MIN`. -/
theorem elfCorrect_of_loadState_reaches_brk {elfBytes : List (BitVec 8)} {img : ElfImage}
    {pre : ProcessInputs → Prop} {post : ProcessInputs → ProcessOutcome → Prop}
    {minPhysMem : ProcessInputs → Nat}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hvalid : ∀ inputs, inputs.init.physMemAvail ≥ minPhysMem inputs ∧ pre inputs → inputs.Valid)
    (hreaches : ∀ inputs s0,
      inputs.init.physMemAvail ≥ minPhysMem inputs ∧ pre inputs →
      img.loadState inputs = .ok s0 →
      Reaches (fun out => out.exitCode = 0#64 ∧ out.signal = none ∧ post inputs out)
        img.entry (fullStateWorldBrk img.brkStart.toNat STACK_BASE_MIN s0) (fun _ => ⌜False⌝)) :
    ElfCorrect elfBytes pre post Program.pureMem minPhysMem :=
  elfRunsTo_of_loadState_reaches_brk hparse hbrk hvalid hreaches

/-- Whole-binary `ElfSafe` bridge seeded with `brkUnmapped img.brkStart.toNat STACK_BASE_MIN`. -/
theorem elfSafe_of_loadState_reaches_brk {elfBytes : List (BitVec 8)} {img : ElfImage}
    {pre : ProcessInputs → Prop} {minPhysMem : ProcessInputs → Nat}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hvalid : ∀ inputs, inputs.init.physMemAvail ≥ minPhysMem inputs ∧ pre inputs → inputs.Valid)
    (hreaches : ∀ inputs s0,
      inputs.init.physMemAvail ≥ minPhysMem inputs ∧ pre inputs →
      img.loadState inputs = .ok s0 →
      Reaches (fun out => out.exitCode = 0#64 ∧ out.signal = none ∧ True)
        img.entry (fullStateWorldBrk img.brkStart.toNat STACK_BASE_MIN s0) (fun _ => ⌜False⌝)) :
    ElfSafe elfBytes pre Program.pureMem minPhysMem :=
  elfCorrect_of_loadState_reaches_brk hparse hbrk hvalid hreaches

/-- One-shot initial separation-logic world extraction from `fullStateWorldBrk lo hi s0`,
    retaining `sigActionsOwn (fun _ => {})`, `sigMaskOwn 0#64`, and `sigPendingOwn 0#64`. -/
theorem loadState_world_init_with_sigs_brk {lo hi : Nat}
    {img : ElfImage} {inputs : ProcessInputs} {s0 : State}
    (hvalid : inputs.Valid)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hload : img.loadState inputs = .ok s0) :
    fullStateWorldBrk lo hi s0 ⊢
      |==> (stdinStream inputs.stdin ∗
            fdOwn 1#64 .full stdioOutFdEntry ∗
            fdOwn 2#64 .full stdioOutFdEntry ∗
            regsOwn (initMachineRegs s0.sp) ∗
            tpidrOwn .full 0#64 ∗
            brkOwn img.brkStart img.brkStart ∗
            physMem inputs.init.physMemAvail ∗
            fdCredit (FsState.maxOpenFds - 3) ∗
            brkUnmapped lo hi ∗
            sigActionsOwn (fun _ => {}) ∗
            sigAltStackOwn {} ∗
            sigMaskOwn 0#64 ∗
            sigPendingOwn 0#64 ∗
            stdoutStream [] ∗
            stderrStream [] ∗
            fsEntries .full (initFsState inputs).entries ∗
            memPool s0.mem (fun a => decide (a.toNat < STACK_BASE_MIN)) ∗
            StackBelow s0.sp (s0.sp.toNat - execveStackBaseNat inputs) ∗
            ExecveStackLayout s0.sp inputs img.phdrVaddr img.phent img.phnum img.entry) := by
  obtain ⟨_, _, _, _, _, _, _, hregs, _, htp, hbrks, hbrke, hpm, hfs, htr⟩ :=
    loadState_state_props hvalid hbrk hload
  obtain ⟨_, hsas⟩ := loadState_vaSlots_and_sigAltStack hvalid hbrk hload
  have hsa := loadState_sigActions hload
  obtain ⟨hsm, hsp⟩ := loadState_sigMask_and_sigPending hload
  obtain ⟨horc, hoidx⟩ := loadState_oracle_and_idx hload
  have hstdin : s0.fs.stdin = inputs.stdin := by rw [hfs]; rfl
  have hfdc : countFreeDynamicFds s0.fs = FsState.maxOpenFds - 3 := by
    rw [hfs]; exact countFreeDynamicFds_initFsState inputs
  have hout : ProcessOutcome.traceStreamBytes .stdout s0.trace = [] := by rw [htr]; rfl
  have herr : ProcessOutcome.traceStreamBytes .stderr s0.trace = [] := by rw [htr]; rfl
  have hent : s0.fs.entries = (initFsState inputs).entries := by rw [hfs]
  let Wpre : SepProp :=
    stdinStream inputs.stdin ∗
    fdOwn 1#64 .full stdioOutFdEntry ∗
    fdOwn 2#64 .full stdioOutFdEntry ∗
    regsOwn (initMachineRegs s0.sp) ∗
    tpidrOwn .full 0#64 ∗
    brkOwn img.brkStart img.brkStart ∗
    physMem inputs.init.physMemAvail ∗
    fdCredit (FsState.maxOpenFds - 3) ∗
    brkUnmapped lo hi ∗
    sigActionsOwn (fun _ => {}) ∗
    sigAltStackOwn {} ∗
    sigMaskOwn 0#64 ∗
    sigPendingOwn 0#64 ∗
    stdoutStream [] ∗
    stderrStream [] ∗
    fsEntries .full (initFsState inputs).entries ∗
    memPool s0.mem (fun a => decide (a.toNat < STACK_BASE_MIN))
  have hworld : fullStateWorldBrk lo hi s0 =
      ((oracleOwn .full inputs.init.oracle ∗ oracleIdxOwn 0) ∗
       (Wpre ∗ memPool s0.mem (fun a => decide (STACK_BASE_MIN ≤ a.toNat)))) := by
    rw [fullStateWorldBrk_eq, stateBaseWorldBrk_eq, hstdin, hregs, htp, hbrks, hbrke, hpm, hfdc,
      hsa, hsas, hsm, hsp, horc, hoidx, hout, herr, hent,
      memPool_split_at_bound s0.mem STACK_BASE_MIN]
    dsimp only [Wpre]
    ac_rfl
  rw [hworld]
  refine Entails.trans (sepConj_elim_right _ _) ?_
  refine Entails.trans
    (Entails.trans
      (sepConj_mono_right Wpre (loadState_stack_extract hvalid hbrk hload))
      (bupd_frame_l Wpre _))
    (bupd_mono ?_)
  dsimp only [Wpre]
  exact Entails.of_eq (by ac_rfl)

/-- One-shot initial separation-logic world extraction from `fullStateWorldBrk lo hi s0`. -/
theorem loadState_world_init_brk {lo hi : Nat}
    {img : ElfImage} {inputs : ProcessInputs} {s0 : State}
    (hvalid : inputs.Valid)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hload : img.loadState inputs = .ok s0) :
    fullStateWorldBrk lo hi s0 ⊢
      |==> (stdinStream inputs.stdin ∗
            fdOwn 1#64 .full stdioOutFdEntry ∗
            fdOwn 2#64 .full stdioOutFdEntry ∗
            regsOwn (initMachineRegs s0.sp) ∗
            tpidrOwn .full 0#64 ∗
            brkOwn img.brkStart img.brkStart ∗
            physMem inputs.init.physMemAvail ∗
            fdCredit (FsState.maxOpenFds - 3) ∗
            brkUnmapped lo hi ∗
            sigAltStackOwn {} ∗
            stdoutStream [] ∗
            stderrStream [] ∗
            fsEntries .full (initFsState inputs).entries ∗
            memPool s0.mem (fun a => decide (a.toNat < STACK_BASE_MIN)) ∗
            StackBelow s0.sp (s0.sp.toNat - execveStackBaseNat inputs) ∗
            ExecveStackLayout s0.sp inputs img.phdrVaddr img.phent img.phnum img.entry) := by
  refine Entails.trans (loadState_world_init_with_sigs_brk hvalid hbrk hload) (bupd_mono ?_)
  refine Entails.trans (Entails.of_eq ?_)
    (sepConj_elim_right (sigActionsOwn (fun _ => {}) ∗ sigMaskOwn 0#64 ∗ sigPendingOwn 0#64) _)
  ac_rfl

private theorem bupd_frame_mid_brk {L M M' R : SepProp} (h : M ⊢ |==> M') :
    (L ∗ (M ∗ R)) ⊢ |==> (L ∗ (M' ∗ R)) :=
  Entails.trans
    (sepConj_mono_right L (Entails.trans (sepConj_mono_left R h) (bupd_frame_r M' R)))
    (bupd_frame_l L (M' ∗ R))

private theorem world_init_brk_group
    (A1 A2 A3 A4 A5 A6 A7 A8 A8b A8c A9 A10 A11 M A13 A14 : SepProp) :
    (A1 ∗ A2 ∗ A3 ∗ A4 ∗ A5 ∗ A6 ∗ A7 ∗ A8 ∗ A8b ∗ A8c ∗ A9 ∗ A10 ∗ A11 ∗ M ∗ A13 ∗ A14) =
      ((A1 ∗ A2 ∗ A3 ∗ A4 ∗ A5 ∗ A6 ∗ A7 ∗ A8 ∗ A8b ∗ A8c ∗ A9 ∗ A10 ∗ A11) ∗
        (M ∗ (A13 ∗ A14))) := by
  ac_rfl

private theorem world_init_brk_rearrange
    (A1 A2 A3 A4 A5 A6 A7 A8 A8b A8c A9 A10 A11 L W A13 A14 : SepProp) :
    ((A1 ∗ A2 ∗ A3 ∗ A4 ∗ A5 ∗ A6 ∗ A7 ∗ A8 ∗ A8b ∗ A8c ∗ A9 ∗ A10 ∗ A11) ∗
      ((L ∗ W) ∗ (A13 ∗ A14))) =
      (L ∗ A4 ∗ A14 ∗ A13 ∗ W ∗ A5 ∗ A6 ∗ A7 ∗ A8 ∗ A8b ∗ A8c ∗ A1 ∗ A2 ∗ A3 ∗ A9 ∗ A10 ∗ A11) := by
  ac_rfl

/-- Generic `fullStateWorldBrk img.brkStart.toNat STACK_BASE_MIN s0` initialization combining
    `loadState_world_init_brk` with any static lower-memory carving proof `hcarve` (such as
    `elab_static_carve`'s `<stem>_carve_static`). -/
theorem world_init_brk_of_carve_static {elfBytes : List (BitVec 8)} {img : ElfImage}
    {inputs : ProcessInputs} {s0 : State}
    {LoadedCtx WritableInit : SepProp}
    {entry phdrVaddr : BitVec 64} {ePhnum : Nat}
    (hcarve : ElfImage.parse elfBytes = .ok img → img.loadState inputs = .ok s0 →
      memPool s0.mem (fun a => decide (a.toNat < STACK_BASE_MIN)) ⊢
        |==> (LoadedCtx ∗ WritableInit))
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hentry : img.entry = entry)
    (hphdr : img.phdrVaddr = phdrVaddr)
    (hphent : img.phent = 56)
    (hphnum : img.phnum = ePhnum)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hvalid : inputs.Valid)
    (hload : img.loadState inputs = .ok s0) :
    fullStateWorldBrk img.brkStart.toNat STACK_BASE_MIN s0 ⊢
      |==> (LoadedCtx ∗
            regsOwn (initMachineRegs s0.sp) ∗
            ExecveStackLayout s0.sp inputs phdrVaddr 56 ePhnum entry ∗
            StackBelow s0.sp (s0.sp.toNat - execveStackBaseNat inputs) ∗
            WritableInit ∗
            tpidrOwn .full 0#64 ∗
            brkOwn img.brkStart img.brkStart ∗
            physMem inputs.init.physMemAvail ∗
            fdCredit (FsState.maxOpenFds - 3) ∗
            brkUnmapped img.brkStart.toNat STACK_BASE_MIN ∗
            sigAltStackOwn {} ∗
            stdinStream inputs.stdin ∗
            fdOwn 1#64 .full stdioOutFdEntry ∗
            fdOwn 2#64 .full stdioOutFdEntry ∗
            stdoutStream [] ∗
            stderrStream [] ∗
            fsEntries .full (initFsState inputs).entries) := by
  have hinit := loadState_world_init_brk (lo := img.brkStart.toNat) (hi := STACK_BASE_MIN)
    hvalid hbrk hload
  rw [hphdr, hphent, hphnum, hentry] at hinit
  refine Entails.trans hinit (bupd_bind ?_)
  rw [world_init_brk_group]
  refine Entails.trans (bupd_frame_mid_brk (hcarve hparse hload)) ?_
  rw [world_init_brk_rearrange]
  exact Entails.rfl

end Process

end Carbon
