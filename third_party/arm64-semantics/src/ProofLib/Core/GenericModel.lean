/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Core.World
import ProofLib.Core.Model

/-!
# OS-Portable Execution Model & Reactive Safety (`ProofLib.Core.GenericModel`)

- **Layer / Role**: Internal engine model (`ProofLib:Proof`, imported privately by
  `ProofLib.Logic.Generic`).
- **Purpose**: Generalizes `AtomSep`'s execution judgments over any `MachineModel` (`WorldModel` +
  relational `MachineSemantics` with `step : State → Option Event → State → Prop`):
  1. Trace-prefix safety `prefixOk : List Event → Prop` over finite (`SafeRunUntil`) and
     reactive / non-terminating (`SafeForN`, `SafeForeverState`) executions, with adequacy
     (`SafeForeverState.to_all_reachable`).
  2. Separation-logic judgments `ReachesRawFor`, `ReachesOrRunsForeverRaw`, and `SafeForeverRaw`
     with unconditional lifting (`ReachesRawFor.to_reachesOrRunsForever`), terminating-in-infinite
     composition (`ReachesOrRunsForeverRaw.bind_reaches`), and coinductive loop safety
     (`SafeForeverRaw.coind_loop`).
  3. Generic 1-step rules for arbitrary OS/MMIO/hypercall/IRQ transitions (`step_raw_event`) and
     architectural AArch64 CPU instructions (`step_pure`, `step_mrs_tpidr`, `step_msr_tpidr`).
  4. `linuxMachine : MachineModel` instantiation bridging back to `ProcessRunsTo` and
     `ProcessPartialRunsTo`.
-/

@[expose] public section

set_option autoImplicit false

namespace Carbon

open Arm64 Arm64.Process

/-! ## 1. Polymorphic `UPred (WorldURFor W)` BI Helpers -/

theorem bupd_pure_elim_for {W : WorldModel} {φ : Prop} :
    (|==> (⌜φ⌝ : Iris.UPred (WorldURFor W))) ⊢ ⌜φ⌝ := by
  intro n x h
  have hv : ✓{0} (x.val • (Iris.UCMRA.unit : WorldURFor W)) := by
    rw [Iris.CMRA.comm, Iris.UCMRA.unit_left_id]
    exact Iris.CMRA.validN_of_le (Nat.zero_le n) x.property
  rcases h 0 Iris.UCMRA.unit (Nat.zero_le n) hv with ⟨_, _, hφ⟩
  exact hφ

theorem pure_sep_intro_l_for {W : WorldModel} {φ : Prop} {P Q : Iris.UPred (WorldURFor W)}
    (hφ : φ) (h : P ⊢ Q) : P ⊢ iprop(⌜φ⌝ ∗ Q) :=
  Iris.BI.sep_intro_emp_valid_left (Iris.BI.pure_intro hφ) h

theorem pure_sep_elim_l_for {W : WorldModel} {φ : Prop} {Q R : Iris.UPred (WorldURFor W)}
    (h : φ → (Q ⊢ R)) : iprop(⌜φ⌝ ∗ Q) ⊢ R :=
  (Iris.BI.sep_mono_left Iris.BI.persistently_pure.2).trans <|
    Iris.BI.persistently_and_iff_sep.2.trans <|
      (Iris.BI.and_mono_left Iris.BI.persistently_elim).trans (Iris.BI.pure_elim_left h)

theorem assert_pure_l_for {W : WorldModel} {φ : Prop} {P : Iris.UPred (WorldURFor W)}
    (h : P ⊢ ⌜φ⌝) : P ⊢ iprop(⌜φ⌝ ∗ P) :=
  (Iris.BI.and_intro (h.trans Iris.BI.persistently_pure.2) .rfl).trans <|
    Iris.BI.persistently_and_imp_sep.trans (Iris.BI.sep_mono_left Iris.BI.persistently_elim)

private theorem sep_elim_l_for {W : WorldModel} {P Q : Iris.UPred (WorldURFor W)} :
    iprop(P ∗ Q) ⊢ P := by
  intro n x ⟨x1, x2, hx, hp, _⟩
  exact Iris.UPred.mono P hp ⟨x2, hx⟩ (Nat.le_refl n)

private theorem sep_elim_r_for {W : WorldModel} {P Q : Iris.UPred (WorldURFor W)} :
    iprop(P ∗ Q) ⊢ Q :=
  Iris.BI.sep_symm.trans sep_elim_l_for

/-! ## 3. Generic Execution Anchors & Separation-Logic Judgments -/

/-- Stopping execution anchor over `WorldURFor M.world`. -/
def ExecAtRawFor (M : MachineModel) (prefixOk : List M.Event → Prop)
    (onExit : M.Outcome → Prop) (onStop : List M.Event → M.world.State → Prop)
    (pc : BitVec 64) : Iris.UPred (WorldURFor M.world) :=
  iprop(∀ (tr : List M.Event) (s : M.world.State),
    ⌜M.sem.isRunning s ∧ (M.world.cpuOf s).pc = pc ∧ prefixOk tr⌝ -∗
    StateInterpFor M.world s -∗
    |==> ⌜SafeRunUntil M prefixOk onExit onStop tr s⌝)

/-- Step-indexed reactive/infinite execution anchor over `WorldURFor M.world`. -/
def ExecAtInfRawFor (M : MachineModel) (prefixOk : List M.Event → Prop)
    (onExit : M.Outcome → Prop) (k : Nat) (pc : BitVec 64) : Iris.UPred (WorldURFor M.world) :=
  iprop(∀ (tr : List M.Event) (s : M.world.State),
    ⌜M.sem.isRunning s ∧ (M.world.cpuOf s).pc = pc ∧ prefixOk tr⌝ -∗
    StateInterpFor M.world s -∗
    |==> ⌜SafeForN M prefixOk onExit k tr s⌝)

theorem bupd_execAtRawFor {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {onStop : List M.Event → M.world.State → Prop} {pc : BitVec 64} :
    (|==> ExecAtRawFor M prefixOk onExit onStop pc) ⊢
      ExecAtRawFor M prefixOk onExit onStop pc := by
  unfold ExecAtRawFor
  refine Iris.BI.forall_intro fun tr => Iris.BI.forall_intro fun s => ?_
  refine Iris.BI.wand_intro (Iris.BI.wand_intro ?_)
  refine Iris.BI.sep_assoc.mp.trans ?_
  refine Iris.BIUpdate.frame_right.trans ?_
  refine (Iris.BIUpdate.mono ?_).trans Iris.BIUpdate.trans
  refine (Iris.BI.sep_mono (Iris.BI.forall_elim tr) .rfl).trans ?_
  refine (Iris.BI.sep_mono (Iris.BI.forall_elim s) .rfl).trans ?_
  refine Iris.BI.sep_assoc.mpr.trans ?_
  exact (Iris.BI.sep_mono (Iris.BI.wand_elim .rfl) .rfl).trans (Iris.BI.wand_elim .rfl)

theorem bupd_execAtInfRawFor {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {k : Nat} {pc : BitVec 64} :
    (|==> ExecAtInfRawFor M prefixOk onExit k pc) ⊢
      ExecAtInfRawFor M prefixOk onExit k pc := by
  unfold ExecAtInfRawFor
  refine Iris.BI.forall_intro fun tr => Iris.BI.forall_intro fun s => ?_
  refine Iris.BI.wand_intro (Iris.BI.wand_intro ?_)
  refine Iris.BI.sep_assoc.mp.trans ?_
  refine Iris.BIUpdate.frame_right.trans ?_
  refine (Iris.BIUpdate.mono ?_).trans Iris.BIUpdate.trans
  refine (Iris.BI.sep_mono (Iris.BI.forall_elim tr) .rfl).trans ?_
  refine (Iris.BI.sep_mono (Iris.BI.forall_elim s) .rfl).trans ?_
  refine Iris.BI.sep_assoc.mpr.trans ?_
  exact (Iris.BI.sep_mono (Iris.BI.wand_elim .rfl) .rfl).trans (Iris.BI.wand_elim .rfl)

theorem ExecAtInfRawFor.zero {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {pc : BitVec 64} {P : Iris.UPred (WorldURFor M.world)} :
    P ⊢ ExecAtInfRawFor M prefixOk onExit 0 pc := by
  unfold ExecAtInfRawFor
  refine Iris.BI.forall_intro fun tr => Iris.BI.forall_intro fun s => ?_
  refine Iris.BI.wand_intro (Iris.BI.wand_intro ?_)
  refine (Iris.BI.sep_mono Iris.BI.sep_symm .rfl).trans ?_
  refine Iris.BI.sep_assoc.mp.trans ?_
  exact pure_sep_elim_l_for fun hcond => (Iris.BI.pure_intro hcond.2.2).trans Iris.BIUpdate.intro

theorem ExecAtInfRawFor.anti_mono {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {k1 k2 : Nat} {pc : BitVec 64} (hle : k1 ≤ k2) :
    ExecAtInfRawFor M prefixOk onExit k2 pc ⊢ ExecAtInfRawFor M prefixOk onExit k1 pc := by
  unfold ExecAtInfRawFor
  refine Iris.BI.forall_intro fun tr => Iris.BI.forall_intro fun s => ?_
  refine Iris.BI.wand_intro (Iris.BI.wand_intro ?_)
  refine (Iris.BI.sep_mono (Iris.BI.sep_mono ((Iris.BI.forall_elim tr).trans (Iris.BI.forall_elim s)) .rfl) .rfl).trans ?_
  refine (Iris.BI.sep_mono (Iris.BI.wand_elim .rfl) .rfl).trans ?_
  exact (Iris.BI.wand_elim .rfl).trans (Iris.BIUpdate.mono (Iris.BI.pure_mono (SafeForN.anti_mono hle)))

theorem execAtRawFor_to_execAtInfRawFor (M : MachineModel) (prefixOk : List M.Event → Prop)
    (onExit : M.Outcome → Prop) (k : Nat) (pc : BitVec 64) :
    ExecAtRawFor M prefixOk onExit (SafeForN M prefixOk onExit k) pc ⊢
      ExecAtInfRawFor M prefixOk onExit k pc := by
  unfold ExecAtRawFor ExecAtInfRawFor
  refine Iris.BI.forall_intro fun tr => Iris.BI.forall_intro fun s => ?_
  refine Iris.BI.wand_intro (Iris.BI.wand_intro ?_)
  have h1 :
      iprop((∀ tr' s', ⌜M.sem.isRunning s' ∧ (M.world.cpuOf s').pc = pc ∧ prefixOk tr'⌝ -∗
        StateInterpFor M.world s' -∗ |==> ⌜SafeRunUntil M prefixOk onExit (SafeForN M prefixOk onExit k) tr' s'⌝) ∗
        ⌜M.sem.isRunning s ∧ (M.world.cpuOf s).pc = pc ∧ prefixOk tr⌝ ∗
        StateInterpFor M.world s) ⊢
      |==> ⌜SafeRunUntil M prefixOk onExit (SafeForN M prefixOk onExit k) tr s⌝ := by
    refine (Iris.BI.sep_mono (Iris.BI.forall_elim tr) .rfl).trans ?_
    refine (Iris.BI.sep_mono (Iris.BI.forall_elim s) .rfl).trans ?_
    refine Iris.BI.sep_assoc.mpr.trans ?_
    refine (Iris.BI.sep_mono (Iris.BI.wand_elim .rfl) .rfl).trans ?_
    exact Iris.BI.wand_elim .rfl
  refine (Iris.BI.sep_assoc.mp.trans h1).trans ?_
  refine Iris.BIUpdate.mono ?_
  exact Iris.BI.pure_elim' fun h => Iris.BI.pure_intro h.to_safeForN

theorem execAtInfRawFor_to_execAtRawFor (M : MachineModel) (prefixOk : List M.Event → Prop)
    (onExit : M.Outcome → Prop) (k : Nat) (pc : BitVec 64) :
    ExecAtInfRawFor M prefixOk onExit k pc ⊢
      ExecAtRawFor M prefixOk onExit (SafeForN M prefixOk onExit k) pc := by
  unfold ExecAtRawFor ExecAtInfRawFor
  refine Iris.BI.forall_intro fun tr => Iris.BI.forall_intro fun s => ?_
  refine Iris.BI.wand_intro (Iris.BI.wand_intro ?_)
  refine (Iris.BI.sep_mono Iris.BI.sep_symm .rfl).trans ?_
  refine Iris.BI.sep_assoc.mp.trans ?_
  refine pure_sep_elim_l_for fun hcond => ?_
  have h1 :
      iprop((∀ tr' s', ⌜M.sem.isRunning s' ∧ (M.world.cpuOf s').pc = pc ∧ prefixOk tr'⌝ -∗
        StateInterpFor M.world s' -∗ |==> ⌜SafeForN M prefixOk onExit k tr' s'⌝) ∗
        StateInterpFor M.world s) ⊢
      |==> ⌜SafeForN M prefixOk onExit k tr s⌝ := by
    refine (Iris.BI.sep_mono (Iris.BI.forall_elim tr) .rfl).trans ?_
    refine (Iris.BI.sep_mono (Iris.BI.forall_elim s) .rfl).trans ?_
    have hp : iprop((⌜M.sem.isRunning s ∧ (M.world.cpuOf s).pc = pc ∧ prefixOk tr⌝ -∗
          StateInterpFor M.world s -∗ |==> ⌜SafeForN M prefixOk onExit k tr s⌝) ∗
          StateInterpFor M.world s) ⊢
        iprop(((⌜M.sem.isRunning s ∧ (M.world.cpuOf s).pc = pc ∧ prefixOk tr⌝ -∗
          StateInterpFor M.world s -∗ |==> ⌜SafeForN M prefixOk onExit k tr s⌝) ∗
          ⌜M.sem.isRunning s ∧ (M.world.cpuOf s).pc = pc ∧ prefixOk tr⌝) ∗
          StateInterpFor M.world s) :=
      Iris.BI.sep_mono ((pure_sep_intro_l_for hcond .rfl).trans Iris.BI.sep_symm) .rfl
    exact hp.trans ((Iris.BI.sep_mono (Iris.BI.wand_elim .rfl) .rfl).trans (Iris.BI.wand_elim .rfl))
  exact h1.trans (Iris.BIUpdate.mono (Iris.BI.pure_elim' fun hs =>
    Iris.BI.pure_intro (.stop hcond.2.2 hcond.1 hs)))

/-- Terminating / stopping separation-logic reachability over any `MachineModel`. -/
def ReachesRawFor (M : MachineModel) (prefixOk : List M.Event → Prop)
    (onExit : M.Outcome → Prop) (pc : BitVec 64)
    (P : Iris.UPred (WorldURFor M.world))
    (Q : BitVec 64 → Iris.UPred (WorldURFor M.world)) : Prop :=
  ∀ onStop : List M.Event → M.world.State → Prop,
    iprop(P ∗ (∀ pc' : BitVec 64, Q pc' -∗ ExecAtRawFor M prefixOk onExit onStop pc')) ⊢
      ExecAtRawFor M prefixOk onExit onStop pc

/-- Reactive / partial reachability: either reaches `Q pc'` safely or runs forever preserving
    `prefixOk` (and `onExit` on any terminating branch). -/
def ReachesOrRunsForeverRaw (M : MachineModel) (prefixOk : List M.Event → Prop)
    (onExit : M.Outcome → Prop) (pc : BitVec 64)
    (P : Iris.UPred (WorldURFor M.world))
    (Q : BitVec 64 → Iris.UPred (WorldURFor M.world)) : Prop :=
  ∀ k : Nat,
    iprop(P ∗ (∀ pc' : BitVec 64, Q pc' -∗ ExecAtInfRawFor M prefixOk onExit k pc')) ⊢
      ExecAtInfRawFor M prefixOk onExit k pc

/-- Non-terminating / reactive all-horizons safety from `(pc, P)`. -/
def SafeForeverRaw (M : MachineModel) (prefixOk : List M.Event → Prop)
    (onExit : M.Outcome → Prop) (pc : BitVec 64)
    (P : Iris.UPred (WorldURFor M.world)) : Prop :=
  ∀ k : Nat, P ⊢ ExecAtInfRawFor M prefixOk onExit k pc

/-! ## 4. Structural, Composition, & Coinduction Rules -/

theorem ReachesRawFor.refl {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {pc : BitVec 64}
    {P : Iris.UPred (WorldURFor M.world)} {Q : BitVec 64 → Iris.UPred (WorldURFor M.world)}
    (h : P ⊢ Q pc) :
    ReachesRawFor M prefixOk onExit pc P Q := fun _ =>
  (Iris.BI.sep_mono h (Iris.BI.forall_elim pc)).trans (Iris.BI.sep_symm.trans (Iris.BI.wand_elim .rfl))

theorem ReachesRawFor.conseq {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {pc : BitVec 64}
    {P P' : Iris.UPred (WorldURFor M.world)} {Q Q' : BitVec 64 → Iris.UPred (WorldURFor M.world)}
    (hpre : P' ⊢ P) (hpost : ∀ pc', Q pc' ⊢ Q' pc')
    (h : ReachesRawFor M prefixOk onExit pc P Q) :
    ReachesRawFor M prefixOk onExit pc P' Q' := by
  intro onStop
  have hcont :
      iprop(∀ pc', Q' pc' -∗ ExecAtRawFor M prefixOk onExit onStop pc') ⊢
      iprop(∀ pc', Q pc' -∗ ExecAtRawFor M prefixOk onExit onStop pc') :=
    Iris.BI.forall_intro fun pc' =>
      Iris.BI.wand_intro ((Iris.BI.sep_mono (Iris.BI.forall_elim pc') (hpost pc')).trans (Iris.BI.wand_elim .rfl))
  exact (Iris.BI.sep_mono hpre hcont).trans (h onStop)

theorem ReachesRawFor.frame {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {pc : BitVec 64}
    {P : Iris.UPred (WorldURFor M.world)} {Q : BitVec 64 → Iris.UPred (WorldURFor M.world)}
    (R : Iris.UPred (WorldURFor M.world))
    (h : ReachesRawFor M prefixOk onExit pc P Q) :
    ReachesRawFor M prefixOk onExit pc iprop(P ∗ R) (fun pc' => iprop(Q pc' ∗ R)) := by
  intro onStop
  refine Iris.BI.sep_assoc.mp.trans ?_
  refine (Iris.BI.sep_mono .rfl ?_).trans (h onStop)
  refine Iris.BI.forall_intro fun pc' => Iris.BI.wand_intro ?_
  refine (Iris.BI.sep_mono Iris.BI.sep_symm .rfl).trans ?_
  refine Iris.BI.sep_assoc.mp.trans ?_
  refine (Iris.BI.sep_mono (Iris.BI.forall_elim pc') Iris.BI.sep_symm).trans ?_
  exact Iris.BI.wand_elim .rfl

theorem ReachesRawFor.bind {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {pc : BitVec 64}
    {P : Iris.UPred (WorldURFor M.world)}
    {Q R : BitVec 64 → Iris.UPred (WorldURFor M.world)}
    (h1 : ReachesRawFor M prefixOk onExit pc P Q)
    (h2 : ∀ pc', ReachesRawFor M prefixOk onExit pc' (Q pc') R) :
    ReachesRawFor M prefixOk onExit pc P R := by
  intro onStop
  refine (Iris.BI.sep_mono .rfl ?_).trans (h1 onStop)
  refine Iris.BI.forall_intro fun pc' => Iris.BI.wand_intro ?_
  exact Iris.BI.sep_symm.trans (h2 pc' onStop)

theorem ReachesRawFor.bupd_pre {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {pc : BitVec 64}
    {P : Iris.UPred (WorldURFor M.world)} {Q : BitVec 64 → Iris.UPred (WorldURFor M.world)}
    (h : ReachesRawFor M prefixOk onExit pc P Q) :
    ReachesRawFor M prefixOk onExit pc iprop(|==> P) Q := fun onStop =>
  (Iris.BIUpdate.frame_right.trans (Iris.BIUpdate.mono (h onStop))).trans bupd_execAtRawFor

theorem ReachesRawFor.exists_pre {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {pc : BitVec 64} {α : Type}
    {P : α → Iris.UPred (WorldURFor M.world)} {Q : BitVec 64 → Iris.UPred (WorldURFor M.world)}
    (h : ∀ a, ReachesRawFor M prefixOk onExit pc (P a) Q) :
    ReachesRawFor M prefixOk onExit pc iprop(∃ a, P a) Q := fun onStop =>
  Iris.BI.sep_exists_right.mp.trans (Iris.BI.exists_elim fun a => h a onStop)

theorem ReachesRawFor.pure_pre {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {pc : BitVec 64} {φ : Prop}
    {P : Iris.UPred (WorldURFor M.world)} {Q : BitVec 64 → Iris.UPred (WorldURFor M.world)}
    (h : φ → ReachesRawFor M prefixOk onExit pc P Q) :
    ReachesRawFor M prefixOk onExit pc iprop(⌜φ⌝ ∗ P) Q := fun onStop =>
  Iris.BI.sep_assoc.mp.trans (pure_sep_elim_l_for fun hφ => h hφ onStop)

/-- **Unconditional Lifting**: any terminating `ReachesRawFor` lifts directly into
    `ReachesOrRunsForeverRaw` with zero side conditions. -/
theorem ReachesRawFor.to_reachesOrRunsForever {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {pc : BitVec 64}
    {P : Iris.UPred (WorldURFor M.world)} {Q : BitVec 64 → Iris.UPred (WorldURFor M.world)}
    (h : ReachesRawFor M prefixOk onExit pc P Q) :
    ReachesOrRunsForeverRaw M prefixOk onExit pc P Q := by
  intro k
  have hcont :
      iprop(∀ pc', Q pc' -∗ ExecAtInfRawFor M prefixOk onExit k pc') ⊢
      iprop(∀ pc', Q pc' -∗ ExecAtRawFor M prefixOk onExit (SafeForN M prefixOk onExit k) pc') :=
    Iris.BI.forall_intro fun pc' =>
      Iris.BI.wand_intro ((Iris.BI.sep_mono (Iris.BI.forall_elim pc') .rfl).trans
        ((Iris.BI.wand_elim .rfl).trans (execAtInfRawFor_to_execAtRawFor M prefixOk onExit k pc')))
  exact ((Iris.BI.sep_mono .rfl hcont).trans (h (SafeForN M prefixOk onExit k))).trans
    (execAtRawFor_to_execAtInfRawFor M prefixOk onExit k pc)

theorem ReachesOrRunsForeverRaw.refl {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {pc : BitVec 64}
    {P : Iris.UPred (WorldURFor M.world)} {Q : BitVec 64 → Iris.UPred (WorldURFor M.world)}
    (h : P ⊢ Q pc) :
    ReachesOrRunsForeverRaw M prefixOk onExit pc P Q := fun _ =>
  (Iris.BI.sep_mono h (Iris.BI.forall_elim pc)).trans (Iris.BI.sep_symm.trans (Iris.BI.wand_elim .rfl))

theorem ReachesOrRunsForeverRaw.conseq {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {pc : BitVec 64}
    {P P' : Iris.UPred (WorldURFor M.world)} {Q Q' : BitVec 64 → Iris.UPred (WorldURFor M.world)}
    (hpre : P' ⊢ P) (hpost : ∀ pc', Q pc' ⊢ Q' pc')
    (h : ReachesOrRunsForeverRaw M prefixOk onExit pc P Q) :
    ReachesOrRunsForeverRaw M prefixOk onExit pc P' Q' := by
  intro k
  have hcont :
      iprop(∀ pc', Q' pc' -∗ ExecAtInfRawFor M prefixOk onExit k pc') ⊢
      iprop(∀ pc', Q pc' -∗ ExecAtInfRawFor M prefixOk onExit k pc') :=
    Iris.BI.forall_intro fun pc' =>
      Iris.BI.wand_intro ((Iris.BI.sep_mono (Iris.BI.forall_elim pc') (hpost pc')).trans (Iris.BI.wand_elim .rfl))
  exact (Iris.BI.sep_mono hpre hcont).trans (h k)

theorem ReachesOrRunsForeverRaw.frame {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {pc : BitVec 64}
    {P : Iris.UPred (WorldURFor M.world)} {Q : BitVec 64 → Iris.UPred (WorldURFor M.world)}
    (R : Iris.UPred (WorldURFor M.world))
    (h : ReachesOrRunsForeverRaw M prefixOk onExit pc P Q) :
    ReachesOrRunsForeverRaw M prefixOk onExit pc iprop(P ∗ R) (fun pc' => iprop(Q pc' ∗ R)) := by
  intro k
  refine Iris.BI.sep_assoc.mp.trans ?_
  refine (Iris.BI.sep_mono .rfl ?_).trans (h k)
  refine Iris.BI.forall_intro fun pc' => Iris.BI.wand_intro ?_
  refine (Iris.BI.sep_mono Iris.BI.sep_symm .rfl).trans ?_
  refine Iris.BI.sep_assoc.mp.trans ?_
  refine (Iris.BI.sep_mono (Iris.BI.forall_elim pc') Iris.BI.sep_symm).trans ?_
  exact Iris.BI.wand_elim .rfl

theorem ReachesOrRunsForeverRaw.bind {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {pc : BitVec 64}
    {P : Iris.UPred (WorldURFor M.world)}
    {Q R : BitVec 64 → Iris.UPred (WorldURFor M.world)}
    (h1 : ReachesOrRunsForeverRaw M prefixOk onExit pc P Q)
    (h2 : ∀ pc', ReachesOrRunsForeverRaw M prefixOk onExit pc' (Q pc') R) :
    ReachesOrRunsForeverRaw M prefixOk onExit pc P R := by
  intro k
  refine (Iris.BI.sep_mono .rfl ?_).trans (h1 k)
  refine Iris.BI.forall_intro fun pc' => Iris.BI.wand_intro ?_
  exact Iris.BI.sep_symm.trans (h2 pc' k)

/-- Compose a terminating `ReachesRawFor` prefix before a reactive `ReachesOrRunsForeverRaw` tail. -/
theorem ReachesOrRunsForeverRaw.bind_reaches {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {pc : BitVec 64}
    {P : Iris.UPred (WorldURFor M.world)}
    {Q R : BitVec 64 → Iris.UPred (WorldURFor M.world)}
    (h1 : ReachesRawFor M prefixOk onExit pc P Q)
    (h2 : ∀ pc', ReachesOrRunsForeverRaw M prefixOk onExit pc' (Q pc') R) :
    ReachesOrRunsForeverRaw M prefixOk onExit pc P R :=
  ReachesOrRunsForeverRaw.bind h1.to_reachesOrRunsForever h2

/-- Prepend a terminating `ReachesRawFor` segment onto a `SafeForeverRaw` continuation. -/
theorem SafeForeverRaw.prepend_reaches {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {pc : BitVec 64}
    {P : Iris.UPred (WorldURFor M.world)} {Q : BitVec 64 → Iris.UPred (WorldURFor M.world)}
    (h1 : ReachesRawFor M prefixOk onExit pc P Q)
    (h2 : ∀ pc', SafeForeverRaw M prefixOk onExit pc' (Q pc')) :
    SafeForeverRaw M prefixOk onExit pc P := by
  intro k
  have hcont : (iprop(emp) : Iris.UPred (WorldURFor M.world)) ⊢
      iprop(∀ pc', Q pc' -∗ ExecAtInfRawFor M prefixOk onExit k pc') :=
    Iris.BI.forall_intro fun pc' =>
      Iris.BI.wand_intro (Iris.BI.emp_sep.mp.trans (h2 pc' k))
  exact Iris.BI.sep_emp.mpr.trans ((Iris.BI.sep_mono .rfl hcont).trans (h1.to_reachesOrRunsForever k))

/-- **Coinductive Loop Rule (`SafeForeverRaw.coind_loop`)**: if every iteration of an indexed
    invariant `Inv a pc` takes at least one productive step (`k → k + 1`) and re-establishes
    `Inv a' pc'`, then `SafeForeverRaw` holds for all horizons `k : Nat`. -/
theorem SafeForeverRaw.coind_loop {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {α : Type}
    (Inv : α → BitVec 64 → Iris.UPred (WorldURFor M.world))
    (hstep : ∀ k a pc,
      iprop((∀ a' pc', Inv a' pc' -∗ ExecAtInfRawFor M prefixOk onExit k pc') ∗ Inv a pc) ⊢
        ExecAtInfRawFor M prefixOk onExit (k + 1) pc) :
    ∀ a pc, SafeForeverRaw M prefixOk onExit pc (Inv a pc) := by
  have hall : ∀ k a pc, Inv a pc ⊢ ExecAtInfRawFor M prefixOk onExit k pc := by
    intro k
    induction k with
    | zero => intro a pc; exact ExecAtInfRawFor.zero
    | succ k ih =>
      intro a pc
      have hih : (iprop(emp) : Iris.UPred (WorldURFor M.world)) ⊢
          iprop(∀ a' pc', Inv a' pc' -∗ ExecAtInfRawFor M prefixOk onExit k pc') :=
        Iris.BI.forall_intro fun a' => Iris.BI.forall_intro fun pc' =>
          Iris.BI.wand_intro (Iris.BI.emp_sep.mp.trans (ih a' pc'))
      exact Iris.BI.emp_sep.mpr.trans ((Iris.BI.sep_mono hih .rfl).trans (hstep k a pc))
  intro a pc k
  exact hall k a pc

/-! ## 5. Generic Operational Step Rules (OS Events & Architectural AArch64 CPU Steps) -/

/-- Generic 1-step transition rule for `ExecAtRawFor` supporting arbitrary relational OS, MMIO,
    hypercall, or interrupt transitions `M.sem.step s ev s'`. -/
theorem ExecAtRawFor.step_raw_event {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {onStop : List M.Event → M.world.State → Prop}
    {pc : BitVec 64} {P : Iris.UPred (WorldURFor M.world)}
    {Q : BitVec 64 → Iris.UPred (WorldURFor M.world)}
    (hstep : ∀ (tr : List M.Event) (s : M.world.State),
      M.sem.isRunning s → (M.world.cpuOf s).pc = pc → prefixOk tr →
      iprop(StateInterpFor M.world s ∗ P) ⊢
        |==> (⌜(∃ ev s', M.sem.step s ev s') ∧
              ∀ ev s', M.sem.step s ev s' →
                prefixOk (tr ++ ev.toList) ∧
                ((∃ out, M.sem.isTerminated s' out ∧ onExit out) ∨
                 (M.sem.isRunning s' ∧
                  ∃ nextPc, (M.world.cpuOf s').pc = nextPc))⌝ ∗
             (∀ ev s', ⌜M.sem.step s ev s' ∧ M.sem.isRunning s'⌝ -∗
                |==> iprop(StateInterpFor M.world s' ∗ Q (M.world.cpuOf s').pc)))) :
    iprop(P ∗ (∀ nextPc : BitVec 64, Q nextPc -∗ ExecAtRawFor M prefixOk onExit onStop nextPc)) ⊢
      ExecAtRawFor M prefixOk onExit onStop pc := by
  let Cont := iprop(∀ nextPc : BitVec 64, Q nextPc -∗ ExecAtRawFor M prefixOk onExit onStop nextPc)
  change iprop(P ∗ Cont) ⊢ ExecAtRawFor M prefixOk onExit onStop pc
  unfold ExecAtRawFor
  refine Iris.BI.forall_intro fun tr => Iris.BI.forall_intro fun s => ?_
  refine Iris.BI.wand_intro (Iris.BI.wand_intro ?_)
  refine (Iris.BI.sep_mono Iris.BI.sep_symm .rfl).trans ?_
  refine Iris.BI.sep_assoc.mp.trans ?_
  refine pure_sep_elim_l_for fun ⟨hrun, hpc, hpref⟩ => ?_
  have hrearr :
      iprop((P ∗ Cont) ∗ StateInterpFor M.world s) ⊢
      iprop((StateInterpFor M.world s ∗ P) ∗ Cont) := by
    refine Iris.BI.sep_symm.trans ?_
    exact Iris.BI.sep_assoc.mpr
  refine hrearr.trans ?_
  refine ((Iris.BI.sep_mono (hstep tr s hrun hpc hpref) .rfl).trans Iris.BIUpdate.frame_right).trans ?_
  refine (Iris.BIUpdate.mono ?_).trans Iris.BIUpdate.trans
  refine Iris.BI.sep_assoc.mp.trans ?_
  refine pure_sep_elim_l_for fun ⟨hprog, hnext_all⟩ => ?_
  intro n x hx
  have hsafe : SafeRunUntil M prefixOk onExit onStop tr s := by
    refine .step hpref hrun hprog fun ev s' hs' => ?_
    obtain ⟨hpref', hcase⟩ := hnext_all ev s' hs'
    rcases hcase with ⟨out, hterm, hout⟩ | ⟨hrun', nextPc, hpc'⟩
    · exact .exited hpref' hterm hout
    · have hrun_s' :
          iprop((∀ ev s', ⌜M.sem.step s ev s' ∧ M.sem.isRunning s'⌝ -∗
              |==> iprop(StateInterpFor M.world s' ∗ Q (M.world.cpuOf s').pc)) ∗ Cont) ⊢
          |==> ⌜SafeRunUntil M prefixOk onExit onStop (tr ++ ev.toList) s'⌝ := by
        have hupd :
            iprop(∀ ev s', ⌜M.sem.step s ev s' ∧ M.sem.isRunning s'⌝ -∗
              |==> iprop(StateInterpFor M.world s' ∗ Q (M.world.cpuOf s').pc)) ⊢
            |==> iprop(StateInterpFor M.world s' ∗ Q nextPc) := by
          rw [← hpc']
          refine (Iris.BI.forall_elim ev).trans ((Iris.BI.forall_elim s').trans ?_)
          exact (pure_sep_intro_l_for ⟨hs', hrun'⟩ .rfl).trans
            (Iris.BI.sep_symm.trans (Iris.BI.wand_elim .rfl))
        refine ((Iris.BI.sep_mono hupd .rfl).trans Iris.BIUpdate.frame_right).trans ?_
        refine (Iris.BIUpdate.mono ?_).trans Iris.BIUpdate.trans
        have hcont1 :
            iprop((StateInterpFor M.world s' ∗ Q nextPc) ∗ Cont) ⊢
            iprop((Cont ∗ Q nextPc) ∗ StateInterpFor M.world s') := by
          refine (Iris.BI.sep_mono Iris.BI.sep_symm .rfl).trans ?_
          refine Iris.BI.sep_assoc.mp.trans ?_
          refine (Iris.BI.sep_mono .rfl Iris.BI.sep_symm).trans ?_
          refine Iris.BI.sep_assoc.mpr.trans ?_
          exact Iris.BI.sep_mono Iris.BI.sep_symm .rfl
        refine hcont1.trans ?_
        have hcont2 : iprop(Cont ∗ Q nextPc) ⊢ ExecAtRawFor M prefixOk onExit onStop nextPc :=
          (Iris.BI.sep_mono (Iris.BI.forall_elim nextPc) .rfl).trans (Iris.BI.wand_elim .rfl)
        refine (Iris.BI.sep_mono hcont2 .rfl).trans ?_
        unfold ExecAtRawFor
        refine (Iris.BI.sep_mono ((Iris.BI.forall_elim (tr ++ ev.toList)).trans (Iris.BI.forall_elim s')) .rfl).trans ?_
        refine (Iris.BI.sep_mono ((pure_sep_intro_l_for (φ := M.sem.isRunning s' ∧ (M.world.cpuOf s').pc = nextPc ∧ prefixOk (tr ++ ev.toList)) ⟨hrun', hpc', hpref'⟩ .rfl).trans Iris.BI.sep_symm) .rfl).trans ?_
        exact (Iris.BI.sep_mono (Iris.BI.wand_elim .rfl) .rfl).trans (Iris.BI.wand_elim .rfl)
      exact (hrun_s'.trans bupd_pure_elim_for) n x hx
  exact fun _ _ _ hv => ⟨x.val, hv, hsafe⟩

/-- Step-productive 1-step transition rule for `ExecAtInfRawFor` (`k → k + 1`): every step
    decrements the horizon `k + 1 → k`, powering `SafeForeverRaw.coind_loop`! -/
theorem ExecAtInfRawFor.step_raw_event_succ {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {k : Nat}
    {pc : BitVec 64} {P : Iris.UPred (WorldURFor M.world)}
    {Q : BitVec 64 → Iris.UPred (WorldURFor M.world)}
    (hstep : ∀ (tr : List M.Event) (s : M.world.State),
      M.sem.isRunning s → (M.world.cpuOf s).pc = pc → prefixOk tr →
      iprop(StateInterpFor M.world s ∗ P) ⊢
        |==> (⌜(∃ ev s', M.sem.step s ev s') ∧
              ∀ ev s', M.sem.step s ev s' →
                prefixOk (tr ++ ev.toList) ∧
                ((∃ out, M.sem.isTerminated s' out ∧ onExit out) ∨
                 (M.sem.isRunning s' ∧
                  ∃ nextPc, (M.world.cpuOf s').pc = nextPc))⌝ ∗
             (∀ ev s', ⌜M.sem.step s ev s' ∧ M.sem.isRunning s'⌝ -∗
                |==> iprop(StateInterpFor M.world s' ∗ Q (M.world.cpuOf s').pc)))) :
    iprop(P ∗ (∀ nextPc : BitVec 64, Q nextPc -∗ ExecAtInfRawFor M prefixOk onExit k nextPc)) ⊢
      ExecAtInfRawFor M prefixOk onExit (k + 1) pc := by
  let Cont := iprop(∀ nextPc : BitVec 64, Q nextPc -∗ ExecAtInfRawFor M prefixOk onExit k nextPc)
  change iprop(P ∗ Cont) ⊢ ExecAtInfRawFor M prefixOk onExit (k + 1) pc
  unfold ExecAtInfRawFor
  refine Iris.BI.forall_intro fun tr => Iris.BI.forall_intro fun s => ?_
  refine Iris.BI.wand_intro (Iris.BI.wand_intro ?_)
  refine (Iris.BI.sep_mono Iris.BI.sep_symm .rfl).trans ?_
  refine Iris.BI.sep_assoc.mp.trans ?_
  refine pure_sep_elim_l_for fun ⟨hrun, hpc, hpref⟩ => ?_
  have hrearr :
      iprop((P ∗ Cont) ∗ StateInterpFor M.world s) ⊢
      iprop((StateInterpFor M.world s ∗ P) ∗ Cont) :=
    Iris.BI.sep_symm.trans Iris.BI.sep_assoc.mpr
  refine hrearr.trans ?_
  refine ((Iris.BI.sep_mono (hstep tr s hrun hpc hpref) .rfl).trans Iris.BIUpdate.frame_right).trans ?_
  refine (Iris.BIUpdate.mono ?_).trans Iris.BIUpdate.trans
  refine Iris.BI.sep_assoc.mp.trans ?_
  refine pure_sep_elim_l_for fun ⟨hprog, hnext_all⟩ => ?_
  intro n x hx
  have hsafe : SafeForN M prefixOk onExit (k + 1) tr s := by
    refine ⟨hpref, Or.inr ⟨hrun, hprog, fun ev s' hs' => ?_⟩⟩
    obtain ⟨hpref', hcase⟩ := hnext_all ev s' hs'
    rcases hcase with ⟨out, hterm, hout⟩ | ⟨hrun', nextPc, hpc'⟩
    · cases k with
      | zero => exact hpref'
      | succ _ => exact ⟨hpref', Or.inl ⟨out, hterm, hout⟩⟩
    · have hrun_s' :
          iprop((∀ ev s', ⌜M.sem.step s ev s' ∧ M.sem.isRunning s'⌝ -∗
              |==> iprop(StateInterpFor M.world s' ∗ Q (M.world.cpuOf s').pc)) ∗ Cont) ⊢
          |==> ⌜SafeForN M prefixOk onExit k (tr ++ ev.toList) s'⌝ := by
        have hupd :
            iprop(∀ ev s', ⌜M.sem.step s ev s' ∧ M.sem.isRunning s'⌝ -∗
              |==> iprop(StateInterpFor M.world s' ∗ Q (M.world.cpuOf s').pc)) ⊢
            |==> iprop(StateInterpFor M.world s' ∗ Q nextPc) := by
          rw [← hpc']
          refine (Iris.BI.forall_elim ev).trans ((Iris.BI.forall_elim s').trans ?_)
          exact (pure_sep_intro_l_for ⟨hs', hrun'⟩ .rfl).trans
            (Iris.BI.sep_symm.trans (Iris.BI.wand_elim .rfl))
        refine ((Iris.BI.sep_mono hupd .rfl).trans Iris.BIUpdate.frame_right).trans ?_
        refine (Iris.BIUpdate.mono ?_).trans Iris.BIUpdate.trans
        have hcont1 :
            iprop((StateInterpFor M.world s' ∗ Q nextPc) ∗ Cont) ⊢
            iprop((Cont ∗ Q nextPc) ∗ StateInterpFor M.world s') := by
          refine (Iris.BI.sep_mono Iris.BI.sep_symm .rfl).trans ?_
          refine Iris.BI.sep_assoc.mp.trans ?_
          refine (Iris.BI.sep_mono .rfl Iris.BI.sep_symm).trans ?_
          refine Iris.BI.sep_assoc.mpr.trans ?_
          exact Iris.BI.sep_mono Iris.BI.sep_symm .rfl
        refine hcont1.trans ?_
        have hcont2 : iprop(Cont ∗ Q nextPc) ⊢ ExecAtInfRawFor M prefixOk onExit k nextPc :=
          (Iris.BI.sep_mono (Iris.BI.forall_elim nextPc) .rfl).trans (Iris.BI.wand_elim .rfl)
        refine (Iris.BI.sep_mono hcont2 .rfl).trans ?_
        unfold ExecAtInfRawFor
        refine (Iris.BI.sep_mono ((Iris.BI.forall_elim (tr ++ ev.toList)).trans (Iris.BI.forall_elim s')) .rfl).trans ?_
        refine (Iris.BI.sep_mono ((pure_sep_intro_l_for (φ := M.sem.isRunning s' ∧ (M.world.cpuOf s').pc = nextPc ∧ prefixOk (tr ++ ev.toList)) ⟨hrun', hpc', hpref'⟩ .rfl).trans Iris.BI.sep_symm) .rfl).trans ?_
        exact (Iris.BI.sep_mono (Iris.BI.wand_elim .rfl) .rfl).trans (Iris.BI.wand_elim .rfl)
      exact (hrun_s'.trans bupd_pure_elim_for) n x hx
  exact fun _ _ _ hv => ⟨x.val, hv, hsafe⟩

/-! ### Universal Architectural AArch64 CPU Step Rules (OS-Independent!) -/

theorem cpuRelProp_codeAt_fetch {V : Type} [VmMeta V] {c : CpuView V} {pc : BitVec 64} {word : BitVec 32}
    (hrel : CpuRelProp c (cpuFragCodeAt pc (leBytes32 word))) :
    c.mem.canExec pc 4 = true ∧ c.mem.read32 pc = word := by
  have hbyte : ∀ (i : Nat) (hi : i < 4),
      c.mem.perm (pc + BitVec.ofNat 64 i) = some .rx ∧
      c.mem.read8 (pc + BitVec.ofNat 64 i) = (leBytes32 word)[i]'hi := by
    intro i hi
    have hsub : ((pc + BitVec.ofNat 64 i) - pc).toNat = i := by
      rw [BitVec.add_comm pc, BitVec.add_sub_cancel]
      have : i % 2 ^ 64 = i := Nat.mod_eq_of_lt (by omega)
      simpa [BitVec.toNat_ofNat] using this
    have hcode_at :
        (cpuFragCodeAt pc (leBytes32 word)).codeMem (pc + BitVec.ofNat 64 i) =
          some (Iris.toAgree ⟨(leBytes32 word)[i]'(by simp [leBytes32]; omega)⟩) := by
      simp only [cpuFragCodeAt, leBytes32, List.length_cons, List.length_nil]
      have hlen : 4 ≤ 2 ^ 64 := by decide
      simp only [hlen, ↓reduceIte, hsub, hi, ↓reduceDIte]
    obtain ⟨b, hag, hperm, _, hread⟩ := hrel.2.2.2.1 _ _ hcode_at
    have hbeq : b = (leBytes32 word)[i]'(by simp [leBytes32]; omega) := by
      have hinj := Iris.toAgree.inj (Iris.OFE.Dist.of_eq (n := 0) hag)
      cases hinj; rfl
    exact ⟨hperm, hread.trans hbeq⟩
  obtain ⟨hp0, hr0⟩ := hbyte 0 (by omega)
  obtain ⟨hp1, hr1⟩ := hbyte 1 (by omega)
  obtain ⟨hp2, hr2⟩ := hbyte 2 (by omega)
  obtain ⟨hp3, hr3⟩ := hbyte 3 (by omega)
  have ha0 : pc + BitVec.ofNat 64 0 = pc := BitVec.add_zero pc
  have ha1 : pc + BitVec.ofNat 64 1 = pc + 1#64 := rfl
  have ha2 : pc + BitVec.ofNat 64 2 = (pc + 1#64) + 1#64 := by
    rw [add_one_add_ofNat64 pc 1]
  have ha3 : pc + BitVec.ofNat 64 3 = ((pc + 1#64) + 1#64) + 1#64 := by
    calc
      pc + BitVec.ofNat 64 3 = (pc + 1#64) + BitVec.ofNat 64 2 := (add_one_add_ofNat64 pc 2).symm
      _ = ((pc + 1#64) + 1#64) + 1#64 := (add_one_add_ofNat64 (pc + 1#64) 1).symm
  have hcan : c.mem.canExec pc 4 = true := by
    simp only [Mem.canExec, Mem.allPerm]
    rw [ha0] at hp0; rw [ha1] at hp1; rw [ha2] at hp2; rw [ha3] at hp3
    simp [hp0, hp1, hp2, hp3, Perm.rx]
  have hread32 : c.mem.read32 pc = word := by
    simp only [Mem.read32]
    have hpc0 : pc + 0#64 = pc + BitVec.ofNat 64 0 := rfl
    have hpc1 : pc + 1#64 = pc + BitVec.ofNat 64 1 := rfl
    have hpc2 : pc + 2#64 = pc + BitVec.ofNat 64 2 := rfl
    have hpc3 : pc + 3#64 = pc + BitVec.ofNat 64 3 := rfl
    rw [hpc0, hr0, hpc1, hr1, hpc2, hr2, hpc3, hr3]
    exact concat_leBytes32 word
  exact ⟨hcan, hread32⟩

private theorem cpuRelProp_update_regs {V : Type} [VmMeta V] {c : CpuView V} {nextPc : BitVec 64} {rb rb' : MachineRegs}
    {bc : CpuFrag}
    (hrel : CpuRelProp c (cpuFragRegs rb • bc)) :
    CpuRelProp { c with pc := nextPc, regs := rb' } (cpuFragRegs rb' • bc) := by
  rcases hrel with ⟨hr, htp, hd, hc, hex⟩
  obtain ⟨hbc_none, _⟩ := exclOptRel_op_some_frame_none
    (show ExclOptRel (fun r => c.regs = r) ((cpuFragRegs rb).regs • bc.regs) from hr)
  refine ⟨?_, htp, hd, hc, hex⟩
  change ExclOptRel (fun r => rb' = r) (some (Iris.Excl.excl (DiscreteVal.mk rb')) • bc.regs)
  rw [hbc_none]
  exact rfl

private theorem cpuRelProp_update_tpidr {V : Type} [VmMeta V] {c : CpuView V} {nextPc : BitVec 64} {rb : MachineRegs}
    {oldTp newTp : BitVec 64} {bc : CpuFrag}
    (hrel : CpuRelProp c ((cpuFragRegs rb • cpuFragTpidr (.own 1) oldTp) • bc)) :
    CpuRelProp { c with pc := nextPc, tpidrEl0 := newTp }
      ((cpuFragRegs rb • cpuFragTpidr (.own 1) newTp) • bc) := by
  rcases hrel with ⟨hr, htp, hd, hc, hex⟩
  have htp' : DfracAgreeOptRel c.tpidrEl0 ((cpuFragTpidr (.own 1) oldTp).tpidr • bc.tpidr) := by
    change DfracAgreeOptRel c.tpidrEl0
      (((none : Option (Iris.DFrac × Iris.Agree (DiscreteVal (BitVec 64)))) •
        (cpuFragTpidr (.own 1) oldTp).tpidr) • bc.tpidr) at htp
    exact htp
  obtain ⟨hbc_tp, _⟩ := dfracAgreeOptRel_op_own_one_frame_none htp'
  refine ⟨hr, ?_, hd, hc, hex⟩
  change DfracAgreeOptRel newTp
    (some (Iris.DFrac.own 1, Iris.toAgree (DiscreteVal.mk newTp)) • bc.tpidr)
  rw [hbc_tp]
  exact ⟨Iris.DFrac.valid_own_one, rfl⟩

/-- Shared pure-instruction transition hypothesis for `ExecAtRawFor` and `ExecAtInfRawFor`. -/
private theorem step_pure_hyp {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {pc nextPc : BitVec 64}
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (heval : evalPureInstr? pc inst rb = some (nextPc, rb')) :
    ∀ (tr : List M.Event) (s : M.world.State),
      M.sem.isRunning s → (M.world.cpuOf s).pc = pc → prefixOk tr →
      iprop(StateInterpFor M.world s ∗
        (ownCpuFragFor M.world (cpuFragCodeAt pc (leBytes32 word)) ∗
         ownCpuFragFor M.world (cpuFragRegs rb))) ⊢
        |==> (⌜(∃ ev s', M.sem.step s ev s') ∧
              ∀ ev s', M.sem.step s ev s' →
                prefixOk (tr ++ ev.toList) ∧
                ((∃ out, M.sem.isTerminated s' out ∧ onExit out) ∨
                 (M.sem.isRunning s' ∧
                  ∃ npc, (M.world.cpuOf s').pc = npc))⌝ ∗
             (∀ ev s', ⌜M.sem.step s ev s' ∧ M.sem.isRunning s'⌝ -∗
                |==> iprop(StateInterpFor M.world s' ∗
                  (⌜(M.world.cpuOf s').pc = nextPc⌝ ∗ ownCpuFragFor M.world (cpuFragRegs rb'))))) := by
  intro tr s hrun hpc hpref
  rw [← ownCpuFragFor_op]
  refine (assert_pure_l_for (stateInterpFor_ownFragFor_rel M.world s _)).trans ?_
  refine pure_sep_elim_l_for fun ⟨hinv, hcpu, _⟩ => ?_
  have hcode_rel : CpuRelProp (M.world.cpuOf s) (cpuFragCodeAt pc (leBytes32 word)) :=
    cpuRelProp_mono_left hcpu
  have hregs_rel : CpuRelProp (M.world.cpuOf s) (cpuFragRegs rb) :=
    cpuRelProp_mono_left (by rwa [Iris.CMRA.comm] at hcpu)
  obtain ⟨hcan, hread⟩ := cpuRelProp_codeAt_fetch hcode_rel
  have hrb : (M.world.cpuOf s).regs = rb := hregs_rel.1
  have hpc_align : (M.world.cpuOf s).pc.toNat % 4 = 0 := by rw [hpc]; exact halign
  have hcan' : (M.world.cpuOf s).mem.canExec (M.world.cpuOf s).pc 4 = true := by rw [hpc]; exact hcan
  have hread' : (M.world.cpuOf s).mem.read32 (M.world.cpuOf s).pc = word := by rw [hpc]; exact hread
  have heval' : evalPureInstr? (M.world.cpuOf s).pc inst (M.world.cpuOf s).regs = some (nextPc, rb') := by
    rw [hpc, hrb]; exact heval
  obtain ⟨⟨s1, hs1⟩, hall⟩ := M.sem.step_pure s word inst nextPc rb' hinv hrun hpc_align hcan' hread' hdec heval'
  refine Iris.BI.Entails.trans ?_ Iris.BIUpdate.intro
  refine pure_sep_intro_l_for ⟨⟨none, s1, hs1⟩, fun ev s' hs' => ?_⟩ ?_
  · obtain ⟨rfl, hrun', _, hcpu', _⟩ := hall ev s' hs'
    refine ⟨by simpa using hpref, Or.inr ⟨hrun', nextPc, by rw [hcpu']⟩⟩
  · refine Iris.BI.forall_intro fun ev => Iris.BI.forall_intro fun s' => Iris.BI.wand_intro ?_
    refine Iris.BI.sep_symm.trans (pure_sep_elim_l_for fun ⟨hs', _⟩ => ?_)
    obtain ⟨_, _, hinv', hcpu', hos'⟩ := hall ev s' hs'
    have hdrop :
        iprop(StateInterpFor M.world s ∗ ownCpuFragFor M.world (cpuFragCodeAt pc (leBytes32 word) • cpuFragRegs rb)) ⊢
        iprop(StateInterpFor M.world s ∗ ownCpuFragFor M.world (cpuFragRegs rb)) := by
      rw [ownCpuFragFor_op]
      exact Iris.BI.sep_mono .rfl sep_elim_r_for
    refine hdrop.trans ?_
    have hupd := stateInterpFor_cpu_update M.world s s' (cpuFragRegs rb) (cpuFragRegs rb')
      (fun _ => hinv') hos' (fun bc hbc => by rw [hcpu']; exact cpuRelProp_update_regs hbc)
    refine hupd.trans (Iris.BIUpdate.mono ?_)
    exact Iris.BI.sep_mono .rfl (pure_sep_intro_l_for (by rw [hcpu']) .rfl)

/-- Universal OS-independent pure AArch64 instruction step for `ExecAtRawFor` (frames all
    untouched `CpuFrag` and `OsUR` resources automatically!). -/
theorem ExecAtRawFor.step_pure {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {onStop : List M.Event → M.world.State → Prop}
    {pc nextPc : BitVec 64} {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (heval : evalPureInstr? pc inst rb = some (nextPc, rb')) :
    iprop(ownCpuFragFor M.world (cpuFragCodeAt pc (leBytes32 word)) ∗
      ownCpuFragFor M.world (cpuFragRegs rb) ∗
      (ownCpuFragFor M.world (cpuFragRegs rb') -∗ ExecAtRawFor M prefixOk onExit onStop nextPc)) ⊢
      ExecAtRawFor M prefixOk onExit onStop pc := by
  have h := ExecAtRawFor.step_raw_event (M := M) (prefixOk := prefixOk) (onExit := onExit)
    (onStop := onStop)
    (P := iprop(ownCpuFragFor M.world (cpuFragCodeAt pc (leBytes32 word)) ∗ ownCpuFragFor M.world (cpuFragRegs rb)))
    (Q := fun npc => iprop(⌜npc = nextPc⌝ ∗ ownCpuFragFor M.world (cpuFragRegs rb')))
    (step_pure_hyp halign hdec heval)
  refine (Iris.BI.sep_assoc.mpr.trans ?_).trans h
  refine Iris.BI.sep_mono .rfl (Iris.BI.forall_intro fun npc => Iris.BI.wand_intro ?_)
  refine Iris.BI.sep_symm.trans (Iris.BI.sep_assoc.mp.trans (pure_sep_elim_l_for fun heq => ?_))
  subst heq
  exact Iris.BI.sep_symm.trans (Iris.BI.wand_elim .rfl)

/-- Universal OS-independent step-productive (`k → k + 1`) pure AArch64 instruction step for
    `ExecAtInfRawFor`. -/
theorem ExecAtInfRawFor.step_pure_succ {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {k : Nat}
    {pc nextPc : BitVec 64} {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (heval : evalPureInstr? pc inst rb = some (nextPc, rb')) :
    iprop(ownCpuFragFor M.world (cpuFragCodeAt pc (leBytes32 word)) ∗
      ownCpuFragFor M.world (cpuFragRegs rb) ∗
      (ownCpuFragFor M.world (cpuFragRegs rb') -∗ ExecAtInfRawFor M prefixOk onExit k nextPc)) ⊢
      ExecAtInfRawFor M prefixOk onExit (k + 1) pc := by
  have h := ExecAtInfRawFor.step_raw_event_succ (M := M) (prefixOk := prefixOk) (onExit := onExit)
    (k := k)
    (P := iprop(ownCpuFragFor M.world (cpuFragCodeAt pc (leBytes32 word)) ∗ ownCpuFragFor M.world (cpuFragRegs rb)))
    (Q := fun npc => iprop(⌜npc = nextPc⌝ ∗ ownCpuFragFor M.world (cpuFragRegs rb')))
    (step_pure_hyp halign hdec heval)
  refine (Iris.BI.sep_assoc.mpr.trans ?_).trans h
  refine Iris.BI.sep_mono .rfl (Iris.BI.forall_intro fun npc => Iris.BI.wand_intro ?_)
  refine Iris.BI.sep_symm.trans (Iris.BI.sep_assoc.mp.trans (pure_sep_elim_l_for fun heq => ?_))
  subst heq
  exact Iris.BI.sep_symm.trans (Iris.BI.wand_elim .rfl)

/-- Universal OS-independent `ReachesRawFor` pure AArch64 instruction step. -/
theorem ReachesRawFor.step_pure {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {pc nextPc : BitVec 64}
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {P : Iris.UPred (WorldURFor M.world)} {Q : BitVec 64 → Iris.UPred (WorldURFor M.world)}
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (heval : evalPureInstr? pc inst rb = some (nextPc, rb'))
    (hcont : ReachesRawFor M prefixOk onExit nextPc
      iprop(ownCpuFragFor M.world (cpuFragCodeAt pc (leBytes32 word)) ∗
            ownCpuFragFor M.world (cpuFragRegs rb') ∗ P) Q) :
    ReachesRawFor M prefixOk onExit pc
      iprop(ownCpuFragFor M.world (cpuFragCodeAt pc (leBytes32 word)) ∗
            ownCpuFragFor M.world (cpuFragRegs rb) ∗ P) Q := by
  intro onStop
  let C := ownCpuFragFor M.world (cpuFragCodeAt pc (leBytes32 word))
  have hdup : C ⊢ iprop(C ∗ C) := by
    haveI : Iris.CMRA.CoreId (machineFragWorldFor M.world (MachineFragFor.ofCpuOs (cpuFragCodeAt pc (leBytes32 word)) Iris.UCMRA.unit)) :=
      coreId_cpuFragCodeAtFor M.world pc (leBytes32 word)
    dsimp only [C, ownCpuFragFor, ownFragFor]
    exact (Iris.BI.and_intro (Iris.BI.persistent (P := UPred.ownM _)) .rfl).trans
      (Iris.BI.persistently_and_imp_sep.trans (Iris.BI.sep_mono_left Iris.BI.persistently_elim))
  have h1 :
      iprop((C ∗ ownCpuFragFor M.world (cpuFragRegs rb) ∗ P) ∗
        (∀ pc', Q pc' -∗ ExecAtRawFor M prefixOk onExit onStop pc')) ⊢
      iprop(C ∗ ownCpuFragFor M.world (cpuFragRegs rb) ∗
        (ownCpuFragFor M.world (cpuFragRegs rb') -∗ ExecAtRawFor M prefixOk onExit onStop nextPc)) := by
    refine (Iris.BI.sep_mono (Iris.BI.sep_mono hdup .rfl) .rfl).trans ?_
    refine (Iris.BI.sep_mono Iris.BI.sep_assoc.mp .rfl).trans ?_
    refine Iris.BI.sep_assoc.mp.trans ?_
    refine Iris.BI.sep_mono .rfl ?_
    refine (Iris.BI.sep_mono Iris.BI.sep_assoc.mpr .rfl).trans ?_
    refine (Iris.BI.sep_mono (Iris.BI.sep_mono Iris.BI.sep_symm .rfl) .rfl).trans ?_
    refine (Iris.BI.sep_mono Iris.BI.sep_assoc.mp .rfl).trans ?_
    refine Iris.BI.sep_assoc.mp.trans ?_
    refine Iris.BI.sep_mono .rfl ?_
    refine Iris.BI.wand_intro ?_
    have hpack :
        iprop(((C ∗ P) ∗ (∀ pc', Q pc' -∗ ExecAtRawFor M prefixOk onExit onStop pc')) ∗
          ownCpuFragFor M.world (cpuFragRegs rb')) ⊢
        iprop((C ∗ ownCpuFragFor M.world (cpuFragRegs rb') ∗ P) ∗
          (∀ pc', Q pc' -∗ ExecAtRawFor M prefixOk onExit onStop pc')) := by
      refine Iris.BI.sep_symm.trans ?_
      refine Iris.BI.sep_assoc.mpr.trans ?_
      refine Iris.BI.sep_mono ?_ .rfl
      refine Iris.BI.sep_symm.trans ?_
      refine Iris.BI.sep_assoc.mp.trans ?_
      exact Iris.BI.sep_mono .rfl Iris.BI.sep_symm
    exact hpack.trans (hcont onStop)
  exact h1.trans (ExecAtRawFor.step_pure halign hdec heval)

/-! ## 6. Adequacy Theorems (`ReachesRawFor.adequate` & `SafeForeverRaw.adequate`) -/

private theorem init_world_holds {W : WorldModel} {s0 : W.State}
    {f0 : MachineFragFor (DiscreteUCMRA.Wrap W.OsUR)}
    (hinv : W.stateInv s0) (hcpu : CpuRelProp (W.cpuOf s0) f0.cpu) (hos : W.osRel s0 f0.os.val) :
    ∃ (w0 : WorldURFor W) (hv : ✓{0} w0),
      iprop(StateInterpFor W s0 ∗ ownFragFor W f0) 0 ⟨w0, hv⟩ := by
  let m0 : MachineURFor W := Iris.CMRA.op (●V (DiscreteVal.mk s0) : MachineURFor W) (◯V f0)
  let w0 : WorldURFor W := (m0, Iris.UCMRA.unit)
  have hm0 : ✓{0} m0 :=
    (View.auth_one_op_frag_validN_iff (R := MachineViewRelFor W) (n := 0)).mpr ⟨hinv, hcpu, hos⟩
  have hv : ✓{0} w0 := ⟨hm0, Iris.UCMRA.unit_valid.validN⟩
  refine ⟨w0, hv, ?_⟩
  have hcomb : iprop(StateInterpFor W s0 ∗ ownFragFor W f0) = UPred.ownM w0 := by
    unfold StateInterpFor ownFragFor machineFragWorldFor
    rw [(UPred.ownM_op _ _).to_eq.symm]
    exact congrArg UPred.ownM (Prod.ext rfl Iris.UCMRA.unit_left_id)
  rw [hcomb]
  exact ⟨Iris.UCMRA.unit, Iris.OFE.Dist.of_eq (by rw [Iris.CMRA.comm, Iris.UCMRA.unit_left_id])⟩

/-- End-to-end adequacy of `ReachesRawFor` to `SafeRunUntil M prefixOk onExit (fun _ _ => False)`. -/
theorem ReachesRawFor.adequate {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {tr0 : List M.Event} {s0 : M.world.State} {pc0 : BitVec 64}
    {f0 : MachineFragFor (DiscreteUCMRA.Wrap M.world.OsUR)}
    {P : Iris.UPred (WorldURFor M.world)}
    (hrun : M.sem.isRunning s0) (hpc : (M.world.cpuOf s0).pc = pc0) (hpref : prefixOk tr0)
    (hinv : M.world.stateInv s0) (hcpu : CpuRelProp (M.world.cpuOf s0) f0.cpu)
    (hos : M.world.osRel s0 f0.os.val)
    (hpre : ownFragFor M.world f0 ⊢ P)
    (hreach : ReachesRawFor M prefixOk onExit pc0 P (fun _ => iprop(⌜False⌝))) :
    SafeRunUntil M prefixOk onExit (fun _ _ => False) tr0 s0 := by
  obtain ⟨w0, hv0, hinit⟩ := init_world_holds hinv hcpu hos
  have hgoal :
      iprop(StateInterpFor M.world s0 ∗ ownFragFor M.world f0) ⊢
        ⌜SafeRunUntil M prefixOk onExit (fun _ _ => False) tr0 s0⌝ := by
    have hcont : (iprop(emp) : Iris.UPred (WorldURFor M.world)) ⊢
        iprop(∀ pc', ⌜False⌝ -∗ ExecAtRawFor M prefixOk onExit (fun _ _ => False) pc') :=
      Iris.BI.forall_intro fun _ => Iris.BI.wand_intro (Iris.BI.sep_symm.trans (pure_sep_elim_l_for False.elim))
    have hex : ownFragFor M.world f0 ⊢ ExecAtRawFor M prefixOk onExit (fun _ _ => False) pc0 :=
      Iris.BI.sep_emp.mpr.trans ((Iris.BI.sep_mono hpre hcont).trans (hreach (fun _ _ => False)))
    refine (Iris.BI.sep_mono .rfl hex).trans ?_
    refine Iris.BI.sep_symm.trans ?_
    unfold ExecAtRawFor
    refine (Iris.BI.sep_mono ((Iris.BI.forall_elim tr0).trans (Iris.BI.forall_elim s0)) .rfl).trans ?_
    refine (Iris.BI.sep_mono ((pure_sep_intro_l_for (φ := M.sem.isRunning s0 ∧ (M.world.cpuOf s0).pc = pc0 ∧ prefixOk tr0) ⟨hrun, hpc, hpref⟩ .rfl).trans Iris.BI.sep_symm) .rfl).trans ?_
    exact ((Iris.BI.sep_mono (Iris.BI.wand_elim .rfl) .rfl).trans (Iris.BI.wand_elim .rfl)).trans bupd_pure_elim_for
  exact hgoal 0 ⟨w0, hv0⟩ hinit

/-- End-to-end adequacy of `SafeForeverRaw` to `SafeForeverState`. -/
theorem SafeForeverRaw.adequate {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {tr0 : List M.Event} {s0 : M.world.State} {pc0 : BitVec 64}
    {f0 : MachineFragFor (DiscreteUCMRA.Wrap M.world.OsUR)}
    {P : Iris.UPred (WorldURFor M.world)}
    (hrun : M.sem.isRunning s0) (hpc : (M.world.cpuOf s0).pc = pc0) (hpref : prefixOk tr0)
    (hinv : M.world.stateInv s0) (hcpu : CpuRelProp (M.world.cpuOf s0) f0.cpu)
    (hos : M.world.osRel s0 f0.os.val)
    (hpre : ownFragFor M.world f0 ⊢ P)
    (hsafe : SafeForeverRaw M prefixOk onExit pc0 P) :
    SafeForeverState M prefixOk onExit tr0 s0 := by
  obtain ⟨w0, hv0, hinit⟩ := init_world_holds hinv hcpu hos
  change ∀ k, SafeForN M prefixOk onExit k tr0 s0
  intro k
  have hgoal :
      iprop(StateInterpFor M.world s0 ∗ ownFragFor M.world f0) ⊢
        ⌜SafeForN M prefixOk onExit k tr0 s0⌝ := by
    refine (Iris.BI.sep_mono .rfl (hpre.trans (hsafe k))).trans ?_
    refine Iris.BI.sep_symm.trans ?_
    unfold ExecAtInfRawFor
    refine (Iris.BI.sep_mono ((Iris.BI.forall_elim tr0).trans (Iris.BI.forall_elim s0)) .rfl).trans ?_
    refine (Iris.BI.sep_mono ((pure_sep_intro_l_for (φ := M.sem.isRunning s0 ∧ (M.world.cpuOf s0).pc = pc0 ∧ prefixOk tr0) ⟨hrun, hpc, hpref⟩ .rfl).trans Iris.BI.sep_symm) .rfl).trans ?_
    exact ((Iris.BI.sep_mono (Iris.BI.wand_elim .rfl) .rfl).trans (Iris.BI.wand_elim .rfl)).trans bupd_pure_elim_for
  exact hgoal 0 ⟨w0, hv0⟩ hinit

/-- Reachability adequacy of `SafeForeverRaw`: every state reachable from `(tr0, s0)` preserves
    `prefixOk` and never gets stuck or faults. -/
theorem SafeForeverRaw.adequate_reachable {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {tr0 tr' : List M.Event} {s0 s' : M.world.State} {pc0 : BitVec 64}
    {f0 : MachineFragFor (DiscreteUCMRA.Wrap M.world.OsUR)}
    {P : Iris.UPred (WorldURFor M.world)}
    (hrun : M.sem.isRunning s0) (hpc : (M.world.cpuOf s0).pc = pc0) (hpref : prefixOk tr0)
    (hinv : M.world.stateInv s0) (hcpu : CpuRelProp (M.world.cpuOf s0) f0.cpu)
    (hos : M.world.osRel s0 f0.os.val)
    (hpre : ownFragFor M.world f0 ⊢ P)
    (hsafe : SafeForeverRaw M prefixOk onExit pc0 P)
    (hreach : Reachable M tr0 s0 tr' s') :
    prefixOk tr' ∧
      ((∃ out, M.sem.isTerminated s' out ∧ onExit out) ∨
       (M.sem.isRunning s' ∧ ∃ ev s'', M.sem.step s' ev s'')) :=
  (SafeForeverRaw.adequate hrun hpc hpref hinv hcpu hos hpre hsafe).to_all_reachable hreach

/-! ## 7. Linux Instantiation (`linuxMachine`) & Bridges to `ProcessRunsTo` / `ProcessPartialRunsTo` -/

private theorem linux_step_fetch {s : State} {word : BitVec 32} {inst : Instr}
    (hrun : s.status = .Running)
    (halign : s.pc.toNat % 4 = 0)
    (hcan : s.mem.canExec s.pc 4 = true)
    (hread : s.mem.read32 s.pc = word)
    (hdec : Arm64.decode word = some inst) :
    Step Program.pureMem s (Program.pureMem.evalInst inst s) := by
  refine .exec hrun ?_
  show CpuProgram.fetchMem Program.pureMem s.mem s.pc = some inst
  simp [CpuProgram.fetchMem, halign, hcan, hread, hdec]

private theorem linux_eval_os_frame {s s' : State}
    (hmem : s'.mem = s.mem)
    (hbrks : s'.brkStart = s.brkStart) (hbrk : s'.brk = s.brk)
    (hphys : s'.physMemAvail = s.physMemAvail) (hfs : s'.fs = s.fs)
    (htr : s'.trace = s.trace) (hsa : s'.sigActions = s.sigActions)
    (hsas : s'.sigAltStack = s.sigAltStack) (hsm : s'.sigMask = s.sigMask)
    (hsp : s'.sigPending = s.sigPending) (hor : s'.oracle = s.oracle)
    (hoi : s.oracleIdx ≤ s'.oracleIdx) :
    ∀ os : LinuxUR, LinuxRelProp s os → LinuxRelProp s' os := by
  intro os hos
  rcases hos with ⟨h1, h2, h3, h4, h5, h6, h7, h8, h9, h10, h11, h12, h13, h14, h15, h16⟩
  refine ⟨by rw [hmem]; exact h1, by rw [hbrks, hbrk]; exact h2, by rw [hphys]; exact h3,
          by rw [hfs]; exact h4, by rw [hfs]; exact h5, by rw [hfs]; exact h6,
          by rw [htr]; exact h7, by rw [htr]; exact h8, by rw [hfs]; exact h9,
          by rw [hmem]; exact h10, by rw [hsa]; exact h11, by rw [hsas]; exact h12,
          by rw [hor]; exact h13, ?_, by rw [hsm]; exact h15, by rw [hsp]; exact h16⟩
  cases ho : os.oracleIdx with
  | none => trivial
  | some z =>
    rw [ho] at h14
    cases z with
    | excl v => exact Nat.le_trans h14 hoi
    | invalid => exact h14

/-- `MachineSemantics` instance for Linux user-space `Step Program.pureMem` over `linuxWorld`. -/
instance linuxMachineSem : MachineSemantics linuxWorld Empty ProcessOutcome where
  step s ev s' := ev = none ∧ Step Program.pureMem s s'
  isRunning s := s.status = .Running
  isTerminated s out := ProcessTerminatedOutcome s out
  step_running _ _ _ h := by
    cases h.2 with
    | exec hrun _ | halt_unmapped hrun _ | extern hrun _ _ _ | extern_fault hrun _ _ =>
      exact hrun
  running_not_terminated s out hrun hterm := by
    rcases hterm with ⟨_, hst, _⟩ | ⟨_, hst, _⟩ <;> rw [hrun] at hst <;> cases hst
  step_pure (s : State) word inst nextPc rb' hinv hrun halign hcan hread hdec heval := by
    have hstep0 := linux_step_fetch hrun halign hcan hread hdec
    refine ⟨⟨_, rfl, hstep0⟩, fun ev s' ⟨hev, hst⟩ => ?_⟩
    have hs'_eq : s' = Program.pureMem.evalInst inst s := step_pureMem_det hst hstep0
    subst hev; subst hs'_eq
    have heval_st : Program.pureMem.evalInst inst s =
        ((rb'.applyToState s).setDit (Program.pureMem.evalInst inst s).dit).setPC nextPc :=
      evalPureInstr?_sound (prog := Program.pureMem) rfl heval
    have hst' : (Program.pureMem.evalInst inst s).status = .Running := by
      rw [heval_st]; exact hrun
    have hpc' : (Program.pureMem.evalInst inst s).pc = nextPc := by rw [heval_st]; rfl
    have hrb' : MachineRegs.ofState (Program.pureMem.evalInst inst s) = rb' := by
      rw [heval_st]
      exact MachineRegs.ofState_applyToState rb' s
    have hmem' : (Program.pureMem.evalInst inst s).mem = s.mem := by rw [heval_st]; rfl
    have htp' : (Program.pureMem.evalInst inst s).tpidrEl0 = s.tpidrEl0 := by rw [heval_st]; rfl
    have hbrks' : (Program.pureMem.evalInst inst s).brkStart = s.brkStart := by rw [heval_st]; rfl
    have hbrk' : (Program.pureMem.evalInst inst s).brk = s.brk := by rw [heval_st]; rfl
    have hphys' : (Program.pureMem.evalInst inst s).physMemAvail = s.physMemAvail := by rw [heval_st]; rfl
    have hfs' : (Program.pureMem.evalInst inst s).fs = s.fs := by rw [heval_st]; rfl
    have htr' : (Program.pureMem.evalInst inst s).trace = s.trace := by rw [heval_st]; rfl
    have hsa' : (Program.pureMem.evalInst inst s).sigActions = s.sigActions := by rw [heval_st]; rfl
    have hsas' : (Program.pureMem.evalInst inst s).sigAltStack = s.sigAltStack := by rw [heval_st]; rfl
    have hsm' : (Program.pureMem.evalInst inst s).sigMask = s.sigMask := by rw [heval_st]; rfl
    have hsp' : (Program.pureMem.evalInst inst s).sigPending = s.sigPending := by rw [heval_st]; rfl
    have hexcl' : (Program.pureMem.evalInst inst s).exclFails = s.exclFails := by rw [heval_st]; rfl
    have hor' : (Program.pureMem.evalInst inst s).oracle = s.oracle := by rw [heval_st]; rfl
    have hoi' : s.oracleIdx ≤ (Program.pureMem.evalInst inst s).oracleIdx := by
      rw [heval_st]; exact Nat.le_refl _
    refine ⟨rfl, hst', ⟨evalInst_pureMem_userVaMapped inst hinv.1, evalInst_pureMem_sigStateInv inst hst' hinv.2⟩,
      CpuView.ext hpc' hrb' htp' hmem' hexcl',
      linux_eval_os_frame hmem' hbrks' hbrk' hphys' hfs' htr' hsa' hsas' hsm' hsp' hor' hoi'⟩
  step_mrs_tpidr (s : State) word rt hinv hrun halign hcan hread hdec := by
    have hstep0 := linux_step_fetch hrun halign hcan hread hdec
    refine ⟨⟨_, rfl, hstep0⟩, fun ev s' ⟨hev, hst⟩ => ?_⟩
    have hs'_eq : s' = Program.pureMem.evalInst (.sysReg true 0x5e82#15 rt) s := step_pureMem_det hst hstep0
    subst hev; subst hs'_eq
    have heval_eq : Program.pureMem.evalInst (.sysReg true 0x5e82#15 rt) s =
        (s.writeReg64 rt s.tpidrEl0).advancePC := rfl
    have hst' : (Program.pureMem.evalInst (.sysReg true 0x5e82#15 rt) s).status = .Running := by
      rw [heval_eq]; cases rt <;> simpa [CpuState.advancePC, CpuState.writeReg64] using hrun
    refine ⟨rfl, hst',
      ⟨evalInst_pureMem_userVaMapped _ hinv.1, evalInst_pureMem_sigStateInv _ hst' hinv.2⟩,
      CpuView.ext
        (by rw [heval_eq]; cases rt <;> rfl)
        (by
          show MachineRegs.ofState (Program.pureMem.evalInst (.sysReg true 0x5e82#15 rt) s) =
            (MachineRegs.ofState s).writeReg64 rt s.tpidrEl0
          rw [heval_eq, MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64])
        (by rw [heval_eq]; cases rt <;> rfl)
        (by rw [heval_eq]; cases rt <;> rfl)
        (by rw [heval_eq]; cases rt <;> rfl),
      linux_eval_os_frame
        (by rw [heval_eq]; cases rt <;> rfl) (by rw [heval_eq]; cases rt <;> rfl)
        (by rw [heval_eq]; cases rt <;> rfl) (by rw [heval_eq]; cases rt <;> rfl)
        (by rw [heval_eq]; cases rt <;> rfl) (by rw [heval_eq]; cases rt <;> rfl)
        (by rw [heval_eq]; cases rt <;> rfl) (by rw [heval_eq]; cases rt <;> rfl)
        (by rw [heval_eq]; cases rt <;> rfl) (by rw [heval_eq]; cases rt <;> rfl)
        (by rw [heval_eq]; cases rt <;> rfl) (by rw [heval_eq]; cases rt <;> exact Nat.le_refl _)⟩
  step_msr_tpidr (s : State) word rt hinv hrun halign hcan hread hdec := by
    have hstep0 := linux_step_fetch hrun halign hcan hread hdec
    refine ⟨⟨_, rfl, hstep0⟩, fun ev s' ⟨hev, hst⟩ => ?_⟩
    have hs'_eq : s' = Program.pureMem.evalInst (.sysReg false 0x5e82#15 rt) s := step_pureMem_det hst hstep0
    subst hev; subst hs'_eq
    have heval_eq : Program.pureMem.evalInst (.sysReg false 0x5e82#15 rt) s =
        ({ s with tpidrEl0 := s.readReg64 rt }).advancePC := rfl
    have hst' : (Program.pureMem.evalInst (.sysReg false 0x5e82#15 rt) s).status = .Running := by
      rw [heval_eq]; exact hrun
    refine ⟨rfl, hst',
      ⟨evalInst_pureMem_userVaMapped _ hinv.1, evalInst_pureMem_sigStateInv _ hst' hinv.2⟩,
      CpuView.ext
        (by rw [heval_eq]; rfl)
        (by rw [heval_eq]; rfl)
        (by
          show (Program.pureMem.evalInst (.sysReg false 0x5e82#15 rt) s).tpidrEl0 =
            (MachineRegs.ofState s).readReg64 rt
          rw [heval_eq]
          exact (MachineRegs.readReg64_ofState s rt).symm)
        (by rw [heval_eq]; rfl)
        (by rw [heval_eq]; rfl),
      linux_eval_os_frame
        (by rw [heval_eq]; rfl) (by rw [heval_eq]; rfl) (by rw [heval_eq]; rfl)
        (by rw [heval_eq]; rfl) (by rw [heval_eq]; rfl) (by rw [heval_eq]; rfl)
        (by rw [heval_eq]; rfl) (by rw [heval_eq]; rfl) (by rw [heval_eq]; rfl)
        (by rw [heval_eq]; rfl) (by rw [heval_eq]; rfl) (by rw [heval_eq]; exact Nat.le_refl _)⟩

/-- Bundled Linux user-space `MachineModel` (`linuxWorld` + `Step Program.pureMem`). -/
def linuxMachine : MachineModel where
  world := linuxWorld
  Event := Empty
  Outcome := ProcessOutcome
  sem := linuxMachineSem

private theorem steps_to_linux_reachable {s0 s' : State} (h : Steps Program.pureMem s0 s') :
    Reachable linuxMachine [] s0 [] s' := by
  induction h with
  | refl _ => exact .refl [] _
  | step hs _ ih => exact .step (ev := none) ⟨rfl, hs⟩ ih

/-- Bridge from `linuxMachine` finite safety (`SafeRunUntil ... (fun _ _ => False)`) to
    trusted Linux total correctness `ProcessRunsTo Program.pureMem`. -/
theorem linuxMachine_safeRunUntil_to_processRunsTo {onExit : ProcessOutcome → Prop} {s0 : State}
    (h : SafeRunUntil linuxMachine (fun _ => True) onExit (fun _ _ => False) [] s0) :
    ProcessRunsTo Program.pureMem s0 onExit := by
  have hgen : ∀ tr s, SafeRunUntil linuxMachine (fun _ => True) onExit (fun _ _ => False) tr s →
      SafeRun onExit s := by
    intro tr s hsr
    induction hsr with
    | exited _ hterm hout =>
      rcases hterm with ⟨code, hst, rfl⟩ | ⟨sig, hst, rfl⟩
      · exact .exited hst hout
      · exact .signaled hst hout
    | stop _ _ hf => exact False.elim hf
    | step _ hrun hprog _ ih =>
      rcases hprog with ⟨ev, s', hev, hs'⟩
      subst hev
      exact .step hrun hs' (ih none s' ⟨rfl, hs'⟩)
  exact (hgen [] s0 h).to_processRunsTo

/-- Bridge from `linuxMachine` reactive safety (`SafeForeverState`) to trusted Linux
    partial correctness `ProcessPartialRunsTo Program.pureMem`. -/
theorem linuxMachine_safeForever_to_processPartialRunsTo {onExit : ProcessOutcome → Prop} {s0 : State}
    (h : SafeForeverState linuxMachine (fun _ => True) onExit [] s0) :
    ProcessPartialRunsTo Program.pureMem s0 onExit := by
  intro s' hsteps
  obtain ⟨_, hcase⟩ := h.to_all_reachable (steps_to_linux_reachable hsteps)
  rcases hcase with hex | ⟨hrun, ⟨_, s'', _, hs''⟩⟩
  · exact Or.inl hex
  · exact Or.inr (Or.inr ⟨hrun, s'', hs''⟩)

end Carbon
