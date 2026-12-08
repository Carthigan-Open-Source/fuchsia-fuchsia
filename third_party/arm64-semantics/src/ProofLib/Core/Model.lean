/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Core.World
public import ProofLib.Core.VaSlots
public import Iris.BI.DerivedLaws

/-!
# Operational Execution Anchor, Step Soundness, & Adequacy (`ProofLib.Core.Model`)

- **Layer / Role**: Internal engine model (`ProofLib:Proof`, imported **privately** by
  `ProofLib.Logic.Core` and forbidden everywhere else by `tcb-map`).
- **Purpose**: Connects the step-indexed camera `WorldUR` from `ProofLib.Core.World` to the
  trusted small-step operational semantics `Arm64.Step Arm64.Program.pureMem` and process-level
  total correctness `Arm64.Process.ProcessRunsTo`:
  1. Inductive total-safety witness `SafeRun` and determinism of `Step Program.pureMem`, yielding
     `SafeRun.to_processRunsTo`.
  2. Continuation-style execution anchor `ExecAtRaw` and `bupd` absorption `bupd_execAtRaw`.
  3. Byte-level `Memory` correspondence for `codeAt`, `ptsTo`, `ptsToUninit`, `protNoneRange`,
     `anonRange`, `vaSlots`, `sigAltStackOwn`, `exclFuel`, and `evalSvc` frozen-byte preservation.
  4. Primitive step soundness rules for pure/branching instructions, loads, stores, `TPIDR_EL0`
     system-register accesses, Linux AArch64 `SVC #0` syscalls, and initial-state adequacy.
-/

@[expose] public section

namespace Carbon

open Arm64 Arm64.Process

/-! ## Pure `bupd` Elimination in `UPred WorldUR` -/

/-- Soundness of the basic update modality on pure propositions in `UPred WorldUR`. -/
theorem bupd_pure_elim {φ : Prop} :
    (|==> (⌜φ⌝ : Iris.UPred WorldUR)) ⊢ ⌜φ⌝ := by
  intro n x h
  have hv : ✓{0} (x.val • (Iris.UCMRA.unit : WorldUR)) := by
    rw [Iris.CMRA.comm, Iris.UCMRA.unit_left_id]
    exact Iris.CMRA.validN_of_le (Nat.zero_le n) x.property
  rcases h 0 Iris.UCMRA.unit (Nat.zero_le n) hv with ⟨_, _, hφ⟩
  exact hφ

theorem pure_sep_intro_l {φ : Prop} {P Q : Iris.UPred WorldUR} (hφ : φ) (h : P ⊢ Q) :
    P ⊢ iprop(⌜φ⌝ ∗ Q) :=
  Iris.BI.sep_intro_emp_valid_left (Iris.BI.pure_intro hφ) h

theorem pure_sep_elim_l {φ : Prop} {Q R : Iris.UPred WorldUR} (h : φ → (Q ⊢ R)) :
    iprop(⌜φ⌝ ∗ Q) ⊢ R :=
  (Iris.BI.sep_mono_left Iris.BI.persistently_pure.2).trans <|
    Iris.BI.persistently_and_iff_sep.2.trans <|
      (Iris.BI.and_mono_left Iris.BI.persistently_elim).trans (Iris.BI.pure_elim_left h)

theorem assert_pure_l {φ : Prop} {P : Iris.UPred WorldUR} (h : P ⊢ ⌜φ⌝) :
    P ⊢ iprop(⌜φ⌝ ∗ P) :=
  (Iris.BI.and_intro (h.trans Iris.BI.persistently_pure.2) .rfl).trans <|
    Iris.BI.persistently_and_imp_sep.trans (Iris.BI.sep_mono_left Iris.BI.persistently_elim)

private theorem sep_elim_l {P Q : Iris.UPred WorldUR} : iprop(P ∗ Q) ⊢ P := by
  intro n x ⟨x1, x2, hx, hp, _⟩
  exact Iris.UPred.mono P hp ⟨x2, hx⟩ (Nat.le_refl n)

private theorem sep_elim_r {P Q : Iris.UPred WorldUR} : iprop(P ∗ Q) ⊢ Q :=
  Iris.BI.sep_symm.trans sep_elim_l

private theorem sep4_rot {A B C D : Iris.UPred WorldUR} :
    iprop((A ∗ B) ∗ (C ∗ D)) ⊢ iprop((B ∗ C) ∗ (D ∗ A)) := by
  refine (Iris.BI.sep_mono Iris.BI.sep_symm .rfl).trans ?_
  refine Iris.BI.sep_assoc.mp.trans ?_
  refine (Iris.BI.sep_mono .rfl ?_).trans Iris.BI.sep_assoc.mpr
  refine Iris.BI.sep_assoc.mpr.trans ?_
  refine (Iris.BI.sep_mono Iris.BI.sep_symm .rfl).trans ?_
  exact Iris.BI.sep_assoc.mp.trans (Iris.BI.sep_mono .rfl Iris.BI.sep_symm)

/-! ## Determinism of `Program.pureMem` & Inductive Total Safety (`SafeRun`) -/

@[simp]
theorem pureMem_externAt_none (pc : BitVec 64) :
    Program.pureMem.externAt? pc = none := rfl

theorem step_status_running {prog : Program} {s s' : State} (h : Step prog s s') :
    s.status = .Running := by
  cases h <;> assumption

/-- `Step Program.pureMem` is completely deterministic (no hooks, fetched from `s.mem`). -/
theorem step_pureMem_det {s s1 s2 : State}
    (h1 : Step Program.pureMem s s1) (h2 : Step Program.pureMem s s2) : s1 = s2 := by
  cases h1 with
  | exec _ hf1 =>
    cases h2 with
    | exec _ hf2 =>
      rw [hf1] at hf2
      injection hf2 with heq
      subst heq
      rfl
    | halt_unmapped _ hf2 _ =>
      rw [hf1] at hf2
      cases hf2
    | extern _ hext _ _ => cases hext
    | extern_fault _ hext _ => cases hext
  | halt_unmapped _ hf1 _ =>
    cases h2 with
    | exec _ hf2 =>
      rw [hf1] at hf2
      cases hf2
    | halt_unmapped _ _ _ => rfl
    | extern _ hext _ _ => cases hext
    | extern_fault _ hext _ => cases hext
  | extern _ hext _ _ => cases hext
  | extern_fault _ hext _ => cases hext

/-- Inductive total-correctness witness over `Step Program.pureMem`: `s` terminates in finitely
    many valid machine steps without faulting, halting on unmapped code, or exhausting memory, and
    its terminated `ProcessOutcome` satisfies `onExit`. -/
inductive SafeRun (onExit : ProcessOutcome → Prop) : State → Prop where
  | exited {s : State} {code : BitVec 64}
      (hst : s.status = .Exited code)
      (hout : onExit (ProcessOutcome.ofState code s)) :
      SafeRun onExit s
  | signaled {s : State} {sig : BitVec 7}
      (hst : s.status = .Signaled sig)
      (hout : onExit (ProcessOutcome.ofSignal sig s)) :
      SafeRun onExit s
  | step {s s' : State}
      (hrun : s.status = .Running)
      (hstep : Step Program.pureMem s s')
      (hnext : SafeRun onExit s') :
      SafeRun onExit s

namespace SafeRun

theorem mono {onExit1 onExit2 : ProcessOutcome → Prop}
    (himp : ∀ out, onExit1 out → onExit2 out) {s : State}
    (h : SafeRun onExit1 s) : SafeRun onExit2 s := by
  induction h with
  | exited hst hout => exact .exited hst (himp _ hout)
  | signaled hst hout => exact .signaled hst (himp _ hout)
  | step hrun hstep _ ih => exact .step hrun hstep ih

theorem to_processTerminates {onExit : ProcessOutcome → Prop} {s0 : State}
    (h : SafeRun onExit s0) :
    ProcessTerminates Program.pureMem s0 onExit (fun _ => False) := by
  induction h with
  | exited hst hout =>
    exact Or.inl ⟨_, ⟨_, .refl _, Or.inl ⟨_, hst, rfl⟩⟩, hout⟩
  | signaled hst hout =>
    exact Or.inl ⟨_, ⟨_, .refl _, Or.inr ⟨_, hst, rfl⟩⟩, hout⟩
  | step _ hstep _ ih =>
    rcases ih with ⟨out, ⟨sf, hsteps, hterm⟩, hout⟩ | ⟨_, _, _, hfalse⟩
    · exact Or.inl ⟨out, ⟨sf, .step hstep hsteps, hterm⟩, hout⟩
    · exact False.elim hfalse

theorem steps_inv {onExit : ProcessOutcome → Prop} {s0 s' : State}
    (h : SafeRun onExit s0) (hsteps : Steps Program.pureMem s0 s') :
    SafeRun onExit s' := by
  induction hsteps with
  | refl => exact h
  | step h1 _ ih =>
    cases h with
    | exited hst _ =>
      have hr := step_status_running h1
      rw [hst] at hr
      cases hr
    | signaled hst _ =>
      have hr := step_status_running h1
      rw [hst] at hr
      cases hr
    | step _ hstep hnext =>
      have heq := step_pureMem_det h1 hstep
      subst heq
      exact ih hnext

theorem to_processPartialRunsTo {onExit : ProcessOutcome → Prop} {s0 : State}
    (h : SafeRun onExit s0) :
    ProcessPartialRunsTo Program.pureMem s0 onExit (fun _ => False) := by
  intro s' hsteps
  cases steps_inv h hsteps with
  | exited hst hout =>
    exact Or.inl ⟨_, Or.inl ⟨_, hst, rfl⟩, hout⟩
  | signaled hst hout =>
    exact Or.inl ⟨_, Or.inr ⟨_, hst, rfl⟩, hout⟩
  | step hrun hstep _ =>
    exact Or.inr (Or.inr ⟨hrun, _, hstep⟩)

/-- `SafeRun` implies trusted `ProcessRunsTo Program.pureMem` with zero OOM allowance. -/
theorem to_processRunsTo {onExit : ProcessOutcome → Prop} {s0 : State}
    (h : SafeRun onExit s0) :
    ProcessRunsTo Program.pureMem s0 onExit (fun _ => False) :=
  ⟨h.to_processTerminates, h.to_processPartialRunsTo⟩

end SafeRun

/-- Inductive safety witness for `Program.pureMem` execution from `s` up to either normal
    process termination (`onExit`) or reaching a running excused-stop state (`onStop`). -/
inductive SafeRunOr (onExit : ProcessOutcome → Prop) (onStop : State → Prop) : State → Prop where
  | exited {s : State} {code : BitVec 64}
      (hst : s.status = .Exited code)
      (hout : onExit (ProcessOutcome.ofState code s)) :
      SafeRunOr onExit onStop s
  | signaled {s : State} {sig : BitVec 7}
      (hst : s.status = .Signaled sig)
      (hout : onExit (ProcessOutcome.ofSignal sig s)) :
      SafeRunOr onExit onStop s
  | stop {s : State}
      (hrun : s.status = .Running)
      (hstop : onStop s) :
      SafeRunOr onExit onStop s
  | step {s s' : State}
      (hrun : s.status = .Running)
      (hstep : Step Program.pureMem s s')
      (hnext : SafeRunOr onExit onStop s') :
      SafeRunOr onExit onStop s

namespace SafeRunOr

/-- Monotonicity of `SafeRunOr` in both `onExit` and `onStop`. -/
theorem mono {onExit1 onExit2 : ProcessOutcome → Prop} {onStop1 onStop2 : State → Prop}
    (hexit : ∀ out, onExit1 out → onExit2 out)
    (hstop : ∀ s, onStop1 s → onStop2 s)
    {s : State} (h : SafeRunOr onExit1 onStop1 s) :
    SafeRunOr onExit2 onStop2 s := by
  induction h with
  | exited hst hout => exact .exited hst (hexit _ hout)
  | signaled hst hout => exact .signaled hst (hexit _ hout)
  | stop hrun hs => exact .stop hrun (hstop _ hs)
  | step hrun hstep _ ih => exact .step hrun hstep ih

/-- Monotonicity of `SafeRunOr` in `onExit`. -/
theorem mono_exit {onExit1 onExit2 : ProcessOutcome → Prop} {onStop : State → Prop}
    (himp : ∀ out, onExit1 out → onExit2 out) {s : State}
    (h : SafeRunOr onExit1 onStop s) : SafeRunOr onExit2 onStop s :=
  h.mono himp (fun _ hs => hs)

/-- Lift an unconditional `SafeRun` witness into `SafeRunOr`. -/
theorem of_safeRun {onExit : ProcessOutcome → Prop} {onStop : State → Prop} {s : State}
    (h : SafeRun onExit s) : SafeRunOr onExit onStop s := by
  induction h with
  | exited hst hout => exact .exited hst hout
  | signaled hst hout => exact .signaled hst hout
  | step hrun hstep _ ih => exact .step hrun hstep ih

/-- Split `SafeRunOr` into either total `SafeRun` or a reachable `.Running` state satisfying
    `onStop`. -/
theorem to_safeRun_or_stop {onExit : ProcessOutcome → Prop} {onStop : State → Prop} {s0 : State}
    (h : SafeRunOr onExit onStop s0) :
    SafeRun onExit s0 ∨ (∃ u, Steps Program.pureMem s0 u ∧ u.status = .Running ∧ onStop u) := by
  induction h with
  | exited hst hout => exact .inl (.exited hst hout)
  | signaled hst hout => exact .inl (.signaled hst hout)
  | stop hrun hstop => exact .inr ⟨_, .refl _, hrun, hstop⟩
  | step hrun hstep _ ih =>
    rcases ih with hsafe | ⟨u, hsteps, hurun, hustop⟩
    · exact .inl (.step hrun hstep hsafe)
    · exact .inr ⟨u, .step hstep hsteps, hurun, hustop⟩

/-- Equivalence of `SafeRunOr onExit (fun _ => False)` and `SafeRun onExit`. -/
theorem iff_safeRun {onExit : ProcessOutcome → Prop} {s : State} :
    SafeRunOr onExit (fun _ => False) s ↔ SafeRun onExit s := by
  refine ⟨fun h => ?_, of_safeRun⟩
  rcases h.to_safeRun_or_stop with hsafe | ⟨_, _, _, hf⟩
  · exact hsafe
  · exact False.elim hf

/-- `SafeRunOr` implies either trusted `ProcessRunsTo Program.pureMem` (with zero OOM allowance)
    or reaching a `.Running` state `u` satisfying `onStop u`. -/
theorem to_processRunsTo_or_stop {onExit : ProcessOutcome → Prop} {onStop : State → Prop}
    {s0 : State} (h : SafeRunOr onExit onStop s0) :
    ProcessRunsTo Program.pureMem s0 onExit (fun _ => False) ∨
      (∃ u, Steps Program.pureMem s0 u ∧ u.status = .Running ∧ onStop u) := by
  rcases h.to_safeRun_or_stop with hsafe | hstop
  · exact .inl hsafe.to_processRunsTo
  · exact .inr hstop

/-- If every excused-stop state `u` satisfies `ProcessPartialRunsTo Program.pureMem u onExit oom`,
    then `SafeRunOr onExit onStop s0` implies `ProcessPartialRunsTo Program.pureMem s0 onExit oom`. -/
theorem to_processPartialRunsTo {onExit : ProcessOutcome → Prop} {onStop : State → Prop}
    {oom : State → Prop} {s0 : State}
    (h : SafeRunOr onExit onStop s0)
    (hstop_part : ∀ u, u.status = .Running → onStop u →
      ProcessPartialRunsTo Program.pureMem u onExit oom) :
    ProcessPartialRunsTo Program.pureMem s0 onExit oom := by
  induction h with
  | exited hst hout =>
    intro s' hsteps
    cases hsteps with
    | refl => exact Or.inl ⟨_, Or.inl ⟨_, hst, rfl⟩, hout⟩
    | step h1 _ =>
      have hr := step_status_running h1
      rw [hst] at hr
      nomatch hr
  | signaled hst hout =>
    intro s' hsteps
    cases hsteps with
    | refl => exact Or.inl ⟨_, Or.inr ⟨_, hst, rfl⟩, hout⟩
    | step h1 _ =>
      have hr := step_status_running h1
      rw [hst] at hr
      nomatch hr
  | stop hrun hs => exact hstop_part _ hrun hs
  | step hrun hstep _ ih =>
    intro s' hsteps
    cases hsteps with
    | refl => exact Or.inr (Or.inr ⟨hrun, _, hstep⟩)
    | step h1 hrest =>
      have heq := step_pureMem_det h1 hstep
      subst heq
      exact ih s' hrest

end SafeRunOr

/-- Any two states reachable from `s0` under deterministic `Program.pureMem` lie on a single
    execution spine. -/
theorem steps_pureMem_comparable {s0 u sf : State}
    (hu : Steps Program.pureMem s0 u) (hsf : Steps Program.pureMem s0 sf) :
    Steps Program.pureMem u sf ∨ Steps Program.pureMem sf u := by
  induction hu generalizing sf with
  | refl _ => exact .inl hsf
  | step h1 hu' ih =>
    cases hsf with
    | refl _ => exact .inr (.step h1 hu')
    | step h1' hsf' =>
      have heq := step_pureMem_det h1 h1'
      subst heq
      exact ih hsf'

/-- If `Program.pureMem` reaches `u` from `s0` and every state reachable from `u` remains
    `.Running`, then `s0` cannot satisfy `ProcessRunsTo Program.pureMem s0 onExit oom`. -/
theorem not_processRunsTo_of_steps_diverges {s0 u : State}
    {onExit : ProcessOutcome → Prop} {oom : State → Prop}
    (hsteps : Steps Program.pureMem s0 u)
    (hdiv : ∀ sf, Steps Program.pureMem u sf → sf.status = .Running) :
    ¬ ProcessRunsTo Program.pureMem s0 onExit oom := by
  intro hruns
  have hex_not_run : ∃ sf, Steps Program.pureMem s0 sf ∧ sf.status ≠ .Running := by
    rcases hruns.1 with ⟨out, ⟨sf, hsf, hterm⟩, _⟩ | ⟨sf, hsf, hoom, _⟩
    · refine ⟨sf, hsf, ?_⟩
      rcases hterm with ⟨code, hst, _⟩ | ⟨sig, hst, _⟩ <;> rw [hst] <;> intro h <;> nomatch h
    · refine ⟨sf, hsf, ?_⟩
      rw [hoom]; intro h; nomatch h
  obtain ⟨sf, hsf, hnot_run⟩ := hex_not_run
  rcases steps_pureMem_comparable hsteps hsf with husf | hsfu
  · exact hnot_run (hdiv sf husf)
  · cases hsfu with
    | refl _ => exact hnot_run (hdiv u (.refl u))
    | step h1 _ => exact hnot_run (step_status_running h1)

/-- `k`-step transition relation for `prog`. -/
inductive StepsN (prog : Program) : Nat → State → State → Prop where
  | zero (s : State) : StepsN prog 0 s s
  | succ {k : Nat} {s1 s2 s3 : State}
      (h1 : Step prog s1 s2) (h2 : StepsN prog k s2 s3) :
      StepsN prog (k + 1) s1 s3

/-- Extract a concrete step count `k` from `Steps prog s1 s2`. -/
theorem steps_to_stepsN {prog : Program} {s1 s2 : State} (h : Steps prog s1 s2) :
    ∃ k : Nat, StepsN prog k s1 s2 := by
  induction h with
  | refl s => exact ⟨0, .zero s⟩
  | step h1 _ ih =>
    obtain ⟨k, hk⟩ := ih
    exact ⟨k + 1, .succ h1 hk⟩

/-- Trace-indexed safety witness for `ExecAtRaw`, recording the sequence of visited states `tr`. -/
inductive SafeRunTrace (onExit : ProcessOutcome → Prop) (onStop : StopPred) :
    List State → State → Prop where
  | exited {tr : List State} {s : State} {code : BitVec 64}
      (hst : s.status = .Exited code)
      (hout : onExit (ProcessOutcome.ofState code s)) :
      SafeRunTrace onExit onStop tr s
  | signaled {tr : List State} {s : State} {sig : BitVec 7}
      (hst : s.status = .Signaled sig)
      (hout : onExit (ProcessOutcome.ofSignal sig s)) :
      SafeRunTrace onExit onStop tr s
  | stop {tr : List State} {s : State}
      (hrun : s.status = .Running)
      (hstop : onStop tr s) :
      SafeRunTrace onExit onStop tr s
  | step {tr : List State} {s s' : State}
      (hrun : s.status = .Running)
      (hstep : Step Program.pureMem s s')
      (hnext : SafeRunTrace onExit onStop (tr ++ [s']) s') :
      SafeRunTrace onExit onStop tr s

/-- Lift an unconditional `SafeRun` witness into `SafeRunTrace` for any trace prefix `tr`. -/
theorem SafeRun.to_safeRunTrace {onExit : ProcessOutcome → Prop} {onStop : StopPred}
    {tr : List State} {s : State} (h : SafeRun onExit s) :
    SafeRunTrace onExit onStop tr s := by
  induction h generalizing tr with
  | exited hst hout => exact .exited hst hout
  | signaled hst hout => exact .signaled hst hout
  | step hrun hstep _ ih => exact .step hrun hstep (ih (tr := tr ++ [_]))

/-- Monotonicity of `SafeRunTrace` in `onExit`. -/
theorem SafeRunTrace.mono_exit {onExit1 onExit2 : ProcessOutcome → Prop} {onStop : StopPred}
    (himp : ∀ out, onExit1 out → onExit2 out) {tr : List State} {s : State}
    (h : SafeRunTrace onExit1 onStop tr s) :
    SafeRunTrace onExit2 onStop tr s := by
  induction h with
  | exited hst hout => exact .exited hst (himp _ hout)
  | signaled hst hout => exact .signaled hst (himp _ hout)
  | stop hrun hstop => exact .stop hrun hstop
  | step hrun hstep _ ih => exact .step hrun hstep ih

/-- Project `SafeRunTrace` under a state-only stop predicate to `SafeRunOr`. -/
theorem SafeRunTrace.to_safeRunOr {onExit : ProcessOutcome → Prop} {onStop : State → Prop}
    {tr : List State} {s : State}
    (h : SafeRunTrace onExit (fun _ st => onStop st) tr s) :
    SafeRunOr onExit onStop s := by
  generalize hpred : (fun (_ : List State) (st : State) => onStop st) = pred at h
  induction h with
  | exited hst hout => exact .exited hst hout
  | signaled hst hout => exact .signaled hst hout
  | stop hrun hstop =>
    subst hpred
    exact .stop hrun hstop
  | step hrun hstep _ ih => exact .step hrun hstep ih

/-- Any `k`-step transition within a `SafeRunTrace (fun _ => False)` trace-length budget `M`
    remains `.Running`. -/
theorem safeRunTrace_stepsN_running {tr : List State} {u sf : State} {M k : Nat}
    (hsafe : SafeRunTrace (fun _ => False) (fun tr' _ => M ≤ tr'.length) tr u)
    (hsteps : StepsN Program.pureMem k u sf)
    (hlen : tr.length + k ≤ M) :
    sf.status = .Running := by
  generalize hexit : (fun (_ : ProcessOutcome) => False) = onExit at hsafe
  generalize hpred : (fun (tr' : List State) (_ : State) => M ≤ tr'.length) = pred at hsafe
  induction hsafe generalizing k with
  | exited _ hout =>
    subst hexit
    exact False.elim hout
  | signaled _ hout =>
    subst hexit
    exact False.elim hout
  | @stop tr0 s0 hrun hstop =>
    subst hpred
    have hk0 : k = 0 := by omega
    subst hk0
    cases hsteps with
    | zero _ => exact hrun
  | @step tr0 s0 s1 hrun hstep _ ih =>
    cases hsteps with
    | zero _ => exact hrun
    | @succ k' _ s1' _ h1 hrest =>
      have heq := step_pureMem_det hstep h1
      subst heq
      apply ih hrest
      rw [List.length_append]
      show (tr0.length + 1) + k' ≤ M
      omega

/-- Any `k`-step transition strictly inside (`tr.length + k < M`) a `SafeRunTrace (fun _ => False)`
    trace-length budget `M` is `.Running` and has a valid next `Step Program.pureMem`. -/
theorem safeRunTrace_stepsN_running_step {tr : List State} {u sf : State} {M k : Nat}
    (hsafe : SafeRunTrace (fun _ => False) (fun tr' _ => M ≤ tr'.length) tr u)
    (hsteps : StepsN Program.pureMem k u sf)
    (hlen : tr.length + k < M) :
    sf.status = .Running ∧ ∃ sf', Step Program.pureMem sf sf' := by
  generalize hexit : (fun (_ : ProcessOutcome) => False) = onExit at hsafe
  generalize hpred : (fun (tr' : List State) (_ : State) => M ≤ tr'.length) = pred at hsafe
  induction hsafe generalizing k with
  | exited _ hout =>
    subst hexit
    exact False.elim hout
  | signaled _ hout =>
    subst hexit
    exact False.elim hout
  | @stop tr0 s0 _ hstop =>
    subst hpred
    omega
  | @step tr0 s0 s1 hrun hstep _ ih =>
    cases hsteps with
    | zero _ => exact ⟨hrun, s1, hstep⟩
    | @succ k' _ s1' _ h1 hrest =>
      have heq := step_pureMem_det hstep h1
      subst heq
      apply ih hrest
      rw [List.length_append]
      show (tr0.length + 1) + k' < M
      omega

private theorem getLast?_concat (tr : List State) (s' : State) :
    (tr ++ [s']).getLast? = some s' := by
  induction tr with
  | nil => rfl
  | cons a tl ih =>
    cases tl with
    | nil => rfl
    | cons _ _ => exact ih

private theorem getLast?_to_getElem? {tr : List State} {s : State}
    (h : tr.getLast? = some s) : tr[tr.length - 1]? = some s := by
  induction tr with
  | nil => nomatch h
  | cons a tl ih =>
    cases tl with
    | nil =>
      injection h with heq
      subst heq
      rfl
    | cons b rest =>
      have htl : (b :: rest).getLast? = some s := h
      have hsub : (a :: b :: rest).length - 1 = (b :: rest).length - 1 + 1 := rfl
      rw [hsub]
      exact ih htl

/-! ## Execution Anchor `ExecAtRaw` & Modality Absorption -/

/-- Combined authoritative machine + stop/trace interpretation in `UPred WorldUR`. -/
def StateInterpTrace (onStop : StopPred) (tr : List State) (s : State) : Iris.UPred WorldUR :=
  iprop(StateInterp s ∗ StopTraceInterp onStop tr)

/-- Continuation-passing execution anchor at `pc` in `UPred WorldUR`. -/
def ExecAtRaw (onExit : ProcessOutcome → Prop) (pc : BitVec 64) : Iris.UPred WorldUR :=
  iprop(∀ (box : DiscreteVal StopPred) (tr : List State) (s : State),
    ⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝ -∗
    StateInterpTrace box.val tr s -∗
    |==> ⌜SafeRunTrace onExit box.val tr s⌝)

/-- `ExecAtRaw` absorbs leading basic updates (`|==> ExecAtRaw onExit pc ⊢ ExecAtRaw onExit pc`). -/
theorem bupd_execAtRaw {onExit : ProcessOutcome → Prop} {pc : BitVec 64} :
    (|==> ExecAtRaw onExit pc) ⊢ ExecAtRaw onExit pc := by
  let Body := ExecAtRaw onExit pc
  change (|==> Body) ⊢ ExecAtRaw onExit pc
  unfold ExecAtRaw
  refine Iris.BI.forall_intro fun box => ?_
  refine Iris.BI.forall_intro fun tr => ?_
  refine Iris.BI.forall_intro fun s => ?_
  apply Iris.BI.wand_intro
  apply Iris.BI.wand_intro
  have h1 :
      iprop(((|==> Body) ∗ ⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝) ∗
        StateInterpTrace box.val tr s) ⊢
      iprop(|==> ((Body ∗ ⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝) ∗
        StateInterpTrace box.val tr s)) :=
    (Iris.BI.sep_mono Iris.BIUpdate.frame_right .rfl).trans Iris.BIUpdate.frame_right
  refine h1.trans ?_
  refine (Iris.BIUpdate.mono ?_).trans Iris.BIUpdate.trans
  have hb : Body ⊢ iprop(⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝ -∗
      StateInterpTrace box.val tr s -∗ |==> ⌜SafeRunTrace onExit box.val tr s⌝) := by
    dsimp only [Body]
    unfold ExecAtRaw
    exact ((Iris.BI.forall_elim box).trans (Iris.BI.forall_elim tr)).trans
      (Iris.BI.forall_elim s)
  refine (Iris.BI.sep_mono (Iris.BI.sep_mono hb .rfl) .rfl).trans ?_
  exact (Iris.BI.sep_mono (Iris.BI.wand_elim .rfl) .rfl).trans (Iris.BI.wand_elim .rfl)

theorem execAtRaw_mono {onExit1 onExit2 : ProcessOutcome → Prop}
    (himp : ∀ out, onExit1 out → onExit2 out) (pc : BitVec 64) :
    ExecAtRaw onExit1 pc ⊢ ExecAtRaw onExit2 pc := by
  let Body1 := ExecAtRaw onExit1 pc
  change Body1 ⊢ ExecAtRaw onExit2 pc
  unfold ExecAtRaw
  refine Iris.BI.forall_intro fun box => ?_
  refine Iris.BI.forall_intro fun tr => ?_
  refine Iris.BI.forall_intro fun s => ?_
  apply Iris.BI.wand_intro
  apply Iris.BI.wand_intro
  have hb1 : Body1 ⊢ iprop(⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝ -∗
      StateInterpTrace box.val tr s -∗ |==> ⌜SafeRunTrace onExit1 box.val tr s⌝) := by
    dsimp only [Body1]
    unfold ExecAtRaw
    exact ((Iris.BI.forall_elim box).trans (Iris.BI.forall_elim tr)).trans
      (Iris.BI.forall_elim s)
  have h1 :
      iprop((Body1 ∗ ⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝) ∗
        StateInterpTrace box.val tr s) ⊢
      iprop(|==> ⌜SafeRunTrace onExit1 box.val tr s⌝) := by
    refine (Iris.BI.sep_mono (Iris.BI.sep_mono hb1 .rfl) .rfl).trans ?_
    exact (Iris.BI.sep_mono (Iris.BI.wand_elim .rfl) .rfl).trans (Iris.BI.wand_elim .rfl)
  refine h1.trans (Iris.BIUpdate.mono ?_)
  exact Iris.BI.pure_mono (SafeRunTrace.mono_exit himp)

/-! ## Byte-Level `Memory` Lemmas & `MachineRelProp` Correspondence -/

theorem add_one_add_ofNat64 (addr : BitVec 64) (j : Nat) :
    (addr + 1#64) + BitVec.ofNat 64 j = addr + BitVec.ofNat 64 (j + 1) := by
  have h1 : BitVec.ofNat 64 (j + 1) = 1#64 + BitVec.ofNat 64 j := by
    rw [Nat.add_comm j 1, BitVec.ofNat_add]
  rw [h1, ← BitVec.add_assoc]

theorem concat_leBytes32 (w : BitVec 32) :
    ((w.extractLsb' 24 8 ++ w.extractLsb' 16 8) ++ w.extractLsb' 8 8) ++ w.extractLsb' 0 8 = w := by
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  simp only [BitVec.getLsbD_append, BitVec.getLsbD_extractLsb']
  by_cases h8 : i < 8
  · simp [h8]
  · by_cases h16 : i - 8 < 8
    · have hadd : 8 + (i - 8) = i := by omega
      simp [h8, h16, hadd]
    · by_cases h24 : i - 8 - 8 < 8
      · have hadd : 16 + (i - 8 - 8) = i := by omega
        simp [h8, h16, h24, hadd]
      · have h32 : i - 8 - 8 - 8 < 8 := by omega
        have hadd : 24 + (i - 8 - 8 - 8) = i := by omega
        simp [h8, h16, h24, h32, hadd]

/-- Executable instruction fetch from `fragCodeAt pc (leBytes32 word)`. -/
theorem fetchMem_of_fragCodeAt_word {s : State} {pc : BitVec 64} {word : BitVec 32}
    {inst : Instr} {bf : MachineFrag}
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (hrel : MachineRelProp s (fragCodeAt pc (leBytes32 word) • bf)) :
    Program.pureMem.fetchMem s.mem pc = some inst := by
  have hcode : MachineRelProp s (fragCodeAt pc (leBytes32 word)) :=
    machineRelProp_mono hrel ⟨bf, rfl⟩
  have hlen : (leBytes32 word).length ≤ 2 ^ 64 := by
    show 4 ≤ 2 ^ 64
    decide
  have hbyte : ∀ (i : Nat) (hi : i < 4),
      s.mem.perm (pc + BitVec.ofNat 64 i) = some Perm.rx ∧
      s.mem.read8 (pc + BitVec.ofNat 64 i) = (leBytes32 word)[i]'hi := by
    intro i hi
    let a := pc + BitVec.ofNat 64 i
    have hi_lt : i < 2 ^ 64 := by omega
    have hsub : (a - pc).toNat = i := by
      have ha : a - pc = BitVec.ofNat 64 i := by
        dsimp only [a]
        rw [BitVec.add_comm pc, BitVec.add_sub_cancel]
      rw [ha, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hi_lt]
    have hidx : (a - pc).toNat < (leBytes32 word).length := by
      rw [hsub]; exact hi
    have hfrag : (fragCodeAt pc (leBytes32 word)).codeMem a =
        some (Iris.toAgree (DiscreteVal.mk ((leBytes32 word)[(a - pc).toNat]'hidx))) := by
      simp only [fragCodeAt, hlen, hidx, ↓reduceIte, ↓reduceDIte]
    obtain ⟨b, hb, hperm, _, hr8⟩ := hcode.2.2.2.1 a _ hfrag
    have heq : (⟨(leBytes32 word)[(a - pc).toNat]'hidx⟩ : DiscreteVal (BitVec 8)) = ⟨b⟩ :=
      Iris.toAgree.inj (Iris.OFE.Dist.of_eq (n := 0) hb)
    cases heq
    refine ⟨hperm, ?_⟩
    rw [hr8]
    congr 1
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
  have hexec : s.mem.canExec pc 4 = true := by
    simp only [Mem.canExec, Mem.allPerm]
    rw [ha0] at hp0
    rw [ha1] at hp1
    rw [ha2] at hp2
    rw [ha3] at hp3
    simp [hp0, hp1, hp2, hp3, Perm.rx]
  have hr32 : s.mem.read32 pc = word := by
    simp only [Mem.read32]
    have hpc0 : pc + 0#64 = pc + BitVec.ofNat 64 0 := rfl
    have hpc1 : pc + 1#64 = pc + BitVec.ofNat 64 1 := rfl
    have hpc2 : pc + 2#64 = pc + BitVec.ofNat 64 2 := rfl
    have hpc3 : pc + 3#64 = pc + BitVec.ofNat 64 3 := rfl
    rw [hpc0, hr0, hpc1, hr1, hpc2, hr2, hpc3, hr3]
    exact concat_leBytes32 word
  simp [CpuProgram.fetchMem, halign, hexec, hr32, hdec]

theorem allPerm_of_pointwise {m : Memory} {p : Option Perm → Bool} {addr : BitVec 64} {n : Nat}
    (h : ∀ i, i < n → p (m.perm (addr + BitVec.ofNat 64 i)) = true) :
    m.allPerm p addr n = true := by
  induction n generalizing addr with
  | zero => rfl
  | succ n ih =>
    simp only [Mem.allPerm, Bool.and_eq_true]
    refine ⟨?_, ?_⟩
    · have h0 := h 0 (Nat.zero_lt_succ n)
      simpa only [BitVec.ofNat_eq_ofNat, BitVec.add_zero] using h0
    · apply ih
      intro j hj
      rw [add_one_add_ofNat64]
      exact h (j + 1) (Nat.succ_lt_succ hj)

theorem metaReadable_eq_not_isLazyFree (m : Memory) (addr : BitVec 64) :
    m.metaReadable addr = !m.isLazyFree addr := by
  unfold Mem.metaReadable Mem.isLazyFree
  rcases m.cells addr with _ | ⟨_ | ⟨_, _⟩, _⟩ <;> rfl

theorem allNoLazyFree_of_pointwise {m : Memory} {addr : BitVec 64} {n : Nat}
    (h : ∀ i, i < n → m.isLazyFree (addr + BitVec.ofNat 64 i) = false) :
    m.allNoLazyFree addr n = true := by
  induction n generalizing addr with
  | zero => rfl
  | succ n ih =>
    simp only [Mem.allNoLazyFree, Bool.and_eq_true, Bool.not_eq_true']
    refine ⟨?_, ?_⟩
    · have h0 := h 0 (Nat.zero_lt_succ n)
      simpa only [BitVec.ofNat_eq_ofNat, BitVec.add_zero] using h0
    · apply ih
      intro j hj
      rw [add_one_add_ofNat64]
      exact h (j + 1) (Nat.succ_lt_succ hj)

theorem allMetaReadable_of_pointwise {m : Memory} {addr : BitVec 64} {n : Nat}
    (h : ∀ i, i < n → m.isLazyFree (addr + BitVec.ofNat 64 i) = false) :
    m.allMetaReadable addr n = true := by
  induction n generalizing addr with
  | zero => rfl
  | succ n ih =>
    simp only [Mem.allMetaReadable, metaReadable_eq_not_isLazyFree, Bool.and_eq_true,
      Bool.not_eq_true']
    refine ⟨?_, ?_⟩
    · have h0 := h 0 (Nat.zero_lt_succ n)
      simpa only [BitVec.ofNat_eq_ofNat, BitVec.add_zero] using h0
    · apply ih
      intro j hj
      rw [add_one_add_ofNat64]
      exact h (j + 1) (Nat.succ_lt_succ hj)

theorem readBytes_of_pointwise {m : Memory} {addr : BitVec 64} {bs : List (BitVec 8)}
    (h : ∀ (i : Nat) (hi : i < bs.length), m.read8 (addr + BitVec.ofNat 64 i) = bs[i]'hi) :
    m.readBytes addr bs.length = bs := by
  induction bs generalizing addr with
  | nil => rfl
  | cons b rest ih =>
    simp only [List.length_cons, Mem.readBytes]
    congr 1
    · have h0 := h 0 (Nat.zero_lt_succ rest.length)
      simpa only [BitVec.ofNat_eq_ofNat, BitVec.add_zero, List.getElem_cons_zero] using h0
    · apply ih
      intro j hj
      rw [add_one_add_ofNat64]
      exact h (j + 1) (Nat.succ_lt_succ hj)

/-- `fragPtsTo addr dq bs` (for ANY `dq : Iris.DFrac`) guarantees `canRead` and `readBytes = bs`. -/
theorem canRead_and_readBytes_of_fragPtsTo {s : State} {addr : BitVec 64} {dq : Iris.DFrac}
    {bs : List (BitVec 8)} {bf : MachineFrag}
    (hrel : MachineRelProp s (fragPtsTo addr dq bs • bf)) :
    bs.length ≤ 2 ^ 64 ∧
    s.mem.canRead addr bs.length = true ∧
    s.mem.readBytes addr bs.length = bs ∧
    (∀ (i : Nat) (hi : i < bs.length), s.mem.read8 (addr + BitVec.ofNat 64 i) = bs[i]'hi) := by
  have hpts : MachineRelProp s (fragPtsTo addr dq bs) :=
    machineRelProp_mono hrel ⟨bf, rfl⟩
  obtain ⟨hlen, hr8⟩ := machineRelProp_fragPtsTo_read8 hpts
  have hcell : ∀ (i : Nat), i < bs.length →
      (s.mem.perm (addr + BitVec.ofNat 64 i)).r = true ∧
      s.mem.isLazyFree (addr + BitVec.ofNat 64 i) = false := by
    intro i hi
    have hi_lt : i < 2 ^ 64 := Nat.lt_of_lt_of_le hi hlen
    let a := addr + BitVec.ofNat 64 i
    have hsub : (a - addr).toNat = i := by
      have ha : a - addr = BitVec.ofNat 64 i := by
        dsimp only [a]
        rw [BitVec.add_comm addr, BitVec.add_sub_cancel]
      rw [ha, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hi_lt]
    have hidx : (a - addr).toNat < bs.length := by rw [hsub]; exact hi
    have hfrag : (fragPtsTo addr dq bs).dataMem a =
        some (.inr (dq, Iris.toAgree (DiscreteVal.mk (bs[(a - addr).toNat]'hidx)))) := by
      simp only [fragPtsTo, hlen, hidx, ↓reduceIte, ↓reduceDIte]
    obtain ⟨_, _, _, hnlf, _, hperm⟩ := hpts.2.2.1 a _ hfrag
    refine ⟨?_, hnlf⟩
    cases dq with
    | discard => exact hperm
    | own _ | ownDiscard _ =>
      change s.mem.perm a = some Perm.rw at hperm
      rw [hperm]; rfl
  have hcan : s.mem.canRead addr bs.length = true := by
    simp only [Mem.canRead, Bool.and_eq_true]
    exact ⟨allPerm_of_pointwise (fun i hi => (hcell i hi).1),
           allMetaReadable_of_pointwise (fun i hi => (hcell i hi).2)⟩
  exact ⟨hlen, hcan, readBytes_of_pointwise hr8, hr8⟩

/-! ### Pointwise `Mem.write8` & `Mem.writeBytes` Characterization -/

@[simp]
theorem perm_write8 (m : Memory) (addr : BitVec 64) (val : BitVec 8) (a : BitVec 64) :
    (m.write8 addr val).perm a = m.perm a := by
  by_cases ha : a = addr
  · subst ha
    simp only [Mem.write8, ↓reduceIte, Mem.perm]
    cases hcell : m.cells a with
    | none => rfl
    | some p =>
      rcases p with ⟨mp, _⟩
      cases mp with
      | none => rfl
      | some pv => rcases pv with ⟨_, _⟩; rfl
  · simp [Mem.write8, ha, Mem.perm]

@[simp]
theorem read8_write8_self (m : Memory) (addr : BitVec 64) (val : BitVec 8) :
    (m.write8 addr val).read8 addr = val := by
  simp [Mem.write8, Mem.read8]

theorem read8_write8_ne (m : Memory) {addr a : BitVec 64} (val : BitVec 8) (hne : a ≠ addr) :
    (m.write8 addr val).read8 a = m.read8 a := by
  simp [Mem.write8, Mem.read8, hne]

@[simp]
theorem isLazyFree_write8_self (m : Memory) (addr : BitVec 64) (val : BitVec 8) :
    (m.write8 addr val).isLazyFree addr = false := by
  simp only [Mem.write8, ↓reduceIte, Mem.isLazyFree]
  cases hcell : m.cells addr with
  | none => rfl
  | some p =>
    rcases p with ⟨mp, _⟩
    cases mp with
    | none => rfl
    | some pv => rcases pv with ⟨_, _⟩; rfl

theorem cells_write8_ne (m : Memory) {addr a : BitVec 64} (val : BitVec 8) (hne : a ≠ addr) :
    (m.write8 addr val).cells a = m.cells a := by
  simp [Mem.write8, hne]

@[simp]
theorem perm_writeBytes (m : Memory) (base : BitVec 64) (bs : List (BitVec 8)) (a : BitVec 64) :
    (m.writeBytes base bs).perm a = m.perm a := by
  induction bs generalizing m base with
  | nil => rfl
  | cons b rest ih =>
    simp only [Mem.writeBytes]
    rw [ih, perm_write8]

theorem writeBytes_pointwise (m : Memory) (base : BitVec 64) (bs : List (BitVec 8))
    (hlen : bs.length ≤ 2 ^ 64) (a : BitVec 64) :
    (if hIdx : (a - base).toNat < bs.length then
      (m.writeBytes base bs).read8 a = bs[(a - base).toNat]'hIdx ∧
      (m.writeBytes base bs).isLazyFree a = false
    else
      (m.writeBytes base bs).cells a = m.cells a) := by
  induction bs generalizing m base with
  | nil =>
    simp [Mem.writeBytes]
  | cons b rest ih =>
    simp only [List.length_cons] at hlen ⊢
    simp only [Mem.writeBytes]
    have hlen_rest : rest.length ≤ 2 ^ 64 := by omega
    have hshift := sub_add_ofNat_toNat_lt_iff (a := a) (addr := base) (m := 1) (n := rest.length)
      (by omega)
    have hih := ih (m.write8 base b) (base + 1#64) hlen_rest
    have h1 : base + BitVec.ofNat 64 1 = base + 1#64 := rfl
    rw [h1] at hshift
    by_cases hlt_rest : (a - (base + 1#64)).toNat < rest.length
    · simp only [hlt_rest, ↓reduceDIte] at hih
      obtain ⟨hge1, hlt_total⟩ := hshift.1.mp hlt_rest
      have hlt_cons : (a - base).toNat < rest.length + 1 := by omega
      simp only [hlt_cons, ↓reduceDIte]
      have hidx_eq : (a - (base + 1#64)).toNat = (a - base).toNat - 1 :=
        hshift.2 hge1 hlt_total
      refine ⟨?_, hih.2⟩
      rw [hih.1]
      obtain ⟨k, hk⟩ := Nat.exists_eq_succ_of_ne_zero (by omega : (a - base).toNat ≠ 0)
      have hk_eq : (a - (base + 1#64)).toNat = k := by omega
      simp only [hk, List.getElem_cons_succ, hk_eq]
    · simp only [hlt_rest, ↓reduceDIte] at hih
      by_cases ha : a = base
      · subst ha
        have hzero : (a - a).toNat = 0 := by simp [BitVec.sub_self]
        have hlt_cons : (a - a).toNat < rest.length + 1 := by omega
        simp only [hlt_cons, ↓reduceDIte]
        have hr8 : ((m.write8 a b).writeBytes (a + 1#64) rest).read8 a =
            (m.write8 a b).read8 a := by
          simp only [Mem.read8, hih]
        have hnlf : ((m.write8 a b).writeBytes (a + 1#64) rest).isLazyFree a =
            (m.write8 a b).isLazyFree a := by
          simp only [Mem.isLazyFree, hih]
        rw [hr8, read8_write8_self, hnlf, isLazyFree_write8_self]
        exact ⟨by simp, rfl⟩
      · have hpos : 1 ≤ (a - base).toNat := by
          by_cases hz : (a - base).toNat = 0
          · exfalso
            have hsub0 : a - base = 0#64 := BitVec.eq_of_toNat_eq hz
            have heq : a = base := by
              have h2 := congrArg (· + base) hsub0
              simpa only [BitVec.sub_add_cancel, BitVec.zero_add] using h2
            exact ha heq
          · omega
        have hnlt_cons : ¬ (a - base).toNat < rest.length + 1 := by
          intro hlt_c
          exact hlt_rest (hshift.1.mpr ⟨hpos, by omega⟩)
        simp only [hnlt_cons, ↓reduceDIte]
        rw [hih, cells_write8_ne m b ha]

theorem write16_eq_writeBytes (m : Memory) (addr : BitVec 64) (v : BitVec 16) :
    m.write16 addr v = m.writeBytes addr (leBytes16 v) := by
  simp [Mem.write16, Mem.writeBytes, leBytes16]

theorem write32_eq_writeBytes (m : Memory) (addr : BitVec 64) (v : BitVec 32) :
    m.write32 addr v = m.writeBytes addr (leBytes32 v) := by
  have h1 : (addr + 1#64) + 1#64 = addr + 2#64 := by
    simpa using add_one_add_ofNat64 addr 1
  have h2 : (addr + 2#64) + 1#64 = addr + 3#64 := by
    calc
      (addr + 2#64) + 1#64 = ((addr + 1#64) + 1#64) + 1#64 := by rw [h1]
      _ = (addr + 1#64) + 2#64 := add_one_add_ofNat64 (addr + 1#64) 1
      _ = addr + 3#64 := add_one_add_ofNat64 addr 2
  simp only [Mem.write32, Mem.writeBytes, leBytes32, BitVec.add_zero]
  rw [h1, h2]

theorem writeBytes_append (m : Memory) (addr : BitVec 64) (bs1 bs2 : List (BitVec 8)) :
    (m.writeBytes addr bs1).writeBytes (addr + BitVec.ofNat 64 bs1.length) bs2 =
      m.writeBytes addr (bs1 ++ bs2) := by
  induction bs1 generalizing m addr with
  | nil =>
    simp [Mem.writeBytes]
  | cons b rest ih =>
    simp only [List.length_cons, List.cons_append, Mem.writeBytes]
    rw [← add_one_add_ofNat64 addr rest.length]
    exact ih (m.write8 addr b) (addr + 1#64)

theorem write64_eq_writeBytes (m : Memory) (addr : BitVec 64) (v : BitVec 64) :
    m.write64 addr v = m.writeBytes addr (leBytes64 v) := by
  have hb0 : (v.extractLsb' 0 32).extractLsb' 0 8 = v.extractLsb' 0 8 := by
    apply BitVec.eq_of_getLsbD_eq; intro i hi
    simp [BitVec.getLsbD_extractLsb']
  have hb1 : (v.extractLsb' 0 32).extractLsb' 8 8 = v.extractLsb' 8 8 := by
    apply BitVec.eq_of_getLsbD_eq; intro i hi
    simp [BitVec.getLsbD_extractLsb']
  have hb2 : (v.extractLsb' 0 32).extractLsb' 16 8 = v.extractLsb' 16 8 := by
    apply BitVec.eq_of_getLsbD_eq; intro i hi
    simp [BitVec.getLsbD_extractLsb']
  have hb3 : (v.extractLsb' 0 32).extractLsb' 24 8 = v.extractLsb' 24 8 := by
    apply BitVec.eq_of_getLsbD_eq; intro i hi
    simp [BitVec.getLsbD_extractLsb']
  have hb4 : (v.extractLsb' 32 32).extractLsb' 0 8 = v.extractLsb' 32 8 := by
    apply BitVec.eq_of_getLsbD_eq; intro i hi
    have hlt : i < 32 := by omega
    simp [BitVec.getLsbD_extractLsb', hlt]
  have hb5 : (v.extractLsb' 32 32).extractLsb' 8 8 = v.extractLsb' 40 8 := by
    apply BitVec.eq_of_getLsbD_eq; intro i hi
    have hlt : 8 + i < 32 := by omega
    have hadd : 32 + (8 + i) = 40 + i := by omega
    simp [BitVec.getLsbD_extractLsb', hlt, hadd]
  have hb6 : (v.extractLsb' 32 32).extractLsb' 16 8 = v.extractLsb' 48 8 := by
    apply BitVec.eq_of_getLsbD_eq; intro i hi
    have hlt : 16 + i < 32 := by omega
    have hadd : 32 + (16 + i) = 48 + i := by omega
    simp [BitVec.getLsbD_extractLsb', hlt, hadd]
  have hb7 : (v.extractLsb' 32 32).extractLsb' 24 8 = v.extractLsb' 56 8 := by
    apply BitVec.eq_of_getLsbD_eq; intro i hi
    have hlt : 24 + i < 32 := by omega
    have hadd : 32 + (24 + i) = 56 + i := by omega
    simp [BitVec.getLsbD_extractLsb', hlt, hadd]
  have hsplit : leBytes64 v = leBytes32 (v.extractLsb' 0 32) ++ leBytes32 (v.extractLsb' 32 32) := by
    simp only [leBytes64, leBytes32, hb0, hb1, hb2, hb3, hb4, hb5, hb6, hb7]
    rfl
  rw [hsplit, ← writeBytes_append]
  have hlen : BitVec.ofNat 64 (leBytes32 (v.extractLsb' 0 32)).length = 4#64 := rfl
  rw [hlen, ← write32_eq_writeBytes, ← write32_eq_writeBytes]
  simp only [Mem.write64, Mem.write32, BitVec.add_zero]
  have ha4_1 : (addr + 4#64) + 1#64 = addr + 5#64 := by
    rw [BitVec.add_assoc]; rfl
  have ha4_2 : (addr + 4#64) + 2#64 = addr + 6#64 := by
    rw [BitVec.add_assoc]; rfl
  have ha4_3 : (addr + 4#64) + 3#64 = addr + 7#64 := by
    rw [BitVec.add_assoc]; rfl
  rw [ha4_1, ha4_2, ha4_3, hb0, hb1, hb2, hb3, hb4, hb5, hb6, hb7]

theorem write128_eq_writeBytes (m : Memory) (addr : BitVec 64) (v : BitVec 128) :
    m.write128 addr v = m.writeBytes addr (leBytes128 v) := by
  simp only [Mem.write128, leBytes128]
  rw [write64_eq_writeBytes, write64_eq_writeBytes]
  have hlen : (8#64 : BitVec 64) = BitVec.ofNat 64 (leBytes64 (v.extractLsb' 0 64)).length := rfl
  rw [hlen, writeBytes_append]

theorem isAnon_write8 (m : Memory) (addr : BitVec 64) (val : BitVec 8) (a : BitVec 64) :
    (m.write8 addr val).isAnon a = m.isAnon a := by
  simp only [Mem.isAnon, Mem.write8]
  by_cases ha : a = addr
  · subst ha
    simp only [↓reduceIte]
    rcases m.cells a with _ | ⟨_ | ⟨_, _⟩, _⟩ <;> rfl
  · simp [ha]

theorem isAnon_writeBytes (m : Memory) (ea : BitVec 64) (bs : List (BitVec 8)) (a : BitVec 64) :
    (m.writeBytes ea bs).isAnon a = m.isAnon a := by
  induction bs generalizing m ea with
  | nil => rfl
  | cons b rest ih =>
    simp only [Mem.writeBytes, ih, isAnon_write8]

/-- `fragPtsToUninit ea len` guarantees `canWrite ea len = true` and `len ≤ 2 ^ 64`. -/
theorem canWrite_of_fragPtsToUninit {s : State} {ea : BitVec 64} {len : Nat} {bf : MachineFrag}
    (hrel : MachineRelProp s (fragPtsToUninit ea len • bf)) :
    len ≤ 2 ^ 64 ∧ s.mem.canWrite ea len = true := by
  have huninit : MachineRelProp s (fragPtsToUninit ea len) :=
    machineRelProp_mono hrel ⟨bf, rfl⟩
  by_cases hlen : len ≤ 2 ^ 64
  · refine ⟨hlen, ?_⟩
    simp only [Mem.canWrite]
    apply allPerm_of_pointwise
    intro i hi
    have hi_lt : i < 2 ^ 64 := Nat.lt_of_lt_of_le hi hlen
    let a := ea + BitVec.ofNat 64 i
    have hsub : (a - ea).toNat = i := by
      have ha : a - ea = BitVec.ofNat 64 i := by
        dsimp only [a]
        rw [BitVec.add_comm ea, BitVec.add_sub_cancel]
      rw [ha, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hi_lt]
    have hidx : (a - ea).toNat < len := by rw [hsub]; exact hi
    have hfrag : (fragPtsToUninit ea len).dataMem a = some (.inl (.excl ⟨.uninit⟩)) := by
      simp only [fragPtsToUninit, hlen, hidx, ↓reduceIte]
    have hperm : s.mem.perm a = some Perm.rw := (huninit.2.2.1 a _ hfrag).1
    rw [hperm]
    rfl
  · exfalso
    have hv1 : ✓ (fragPtsToUninit ea len) := machineRelProp_valid huninit
    have hv0 : ✓ ((fragPtsToUninit ea len).dataMem 0#64) := hv1.2.2.1 0#64
    have hfrag0 : (fragPtsToUninit ea len).dataMem 0#64 = some .invalid := by
      simp [fragPtsToUninit, hlen]
    rw [hfrag0] at hv0
    exact hv0

/-- Frame-preserving memory write on `fragPtsToUninit ea newBs.length`, turning it into
    `fragPtsTo ea (.own 1) newBs` on `s.setMem (s.mem.writeBytes ea newBs)`. -/
theorem machineRelProp_setMem_writeBytes_uninit {s : State} {ea : BitVec 64}
    {newBs : List (BitVec 8)} {bf : MachineFrag}
    (hrel : MachineRelProp s (fragPtsToUninit ea newBs.length • bf)) :
    MachineRelProp (s.setMem (s.mem.writeBytes ea newBs)) (fragPtsTo ea (.own 1) newBs • bf) := by
  obtain ⟨hlen, _⟩ := canWrite_of_fragPtsToUninit hrel
  rcases hrel with ⟨hr_regs, hr_tpidr, hr_data, hr_code, hr_anon, hr_brk, hr_phys,
                    hr_fds, hr_fdc, hr_stdin, hr_stdout, hr_stderr, hr_fs,
                    hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
  let m' := s.mem.writeBytes ea newBs
  have hregs_eq : MachineRegs.ofState (s.setMem m') = MachineRegs.ofState s :=
    MachineRegs.ofState_setMem s m'
  refine ⟨by
            show ExclOptRel (fun rb => MachineRegs.ofState (s.setMem m') = rb) (none • bf.regs)
            simp only [hregs_eq]
            exact hr_regs,
          hr_tpidr,
          ?_, ?_, ?_,
          hr_brk, hr_phys,
          hr_fds, hr_fdc,
          hr_stdin,
          hr_stdout,
          hr_stderr,
          hr_fs,
          ?_, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
  · -- dataMem
    intro a c hc
    have hpw := writeBytes_pointwise s.mem ea newBs hlen a
    by_cases hidx : (a - ea).toNat < newBs.length
    · simp only [hidx, ↓reduceDIte] at hpw
      have hfu : (fragPtsToUninit ea newBs.length).dataMem a = some (.inl (.excl ⟨.uninit⟩)) := by
        simp only [fragPtsToUninit, hlen, hidx, ↓reduceIte]
      have hframe := dataCellRel_op_uninit_frame_none (m := s.mem) (a := a) (fc := bf.dataMem a)
        fun c0 hc0 => hr_data a c0 (by
          change (fragPtsToUninit ea newBs.length).dataMem a • bf.dataMem a = some c0
          rw [hfu]; exact hc0)
      obtain ⟨hbf_none, hperm_rw, _⟩ := hframe
      have hfp : (fragPtsTo ea (.own 1) newBs).dataMem a =
          some (.inr (.own 1, Iris.toAgree (DiscreteVal.mk (newBs[(a - ea).toNat]'hidx)))) := by
        simp only [fragPtsTo, hlen, hidx, ↓reduceIte, ↓reduceDIte]
      change (fragPtsTo ea (.own 1) newBs).dataMem a • bf.dataMem a = some c at hc
      rw [hfp, hbf_none] at hc
      injection hc with hc_eq
      subst hc_eq
      refine ⟨Iris.DFrac.valid_own_one, newBs[(a - ea).toNat]'hidx, rfl, hpw.2, hpw.1, ?_⟩
      show m'.perm a = some Perm.rw
      rw [perm_writeBytes]
      exact hperm_rw
    · simp only [hidx, ↓reduceDIte] at hpw
      have hfu : (fragPtsToUninit ea newBs.length).dataMem a = none := by
        simp only [fragPtsToUninit, hlen, hidx, ↓reduceIte]
      have hfp : (fragPtsTo ea (.own 1) newBs).dataMem a = none := by
        simp only [fragPtsTo, hlen, hidx, ↓reduceIte, ↓reduceDIte]
      change (fragPtsTo ea (.own 1) newBs).dataMem a • bf.dataMem a = some c at hc
      rw [hfp] at hc
      have hprev : (fragPtsToUninit ea newBs.length • bf).dataMem a = some c := by
        change (fragPtsToUninit ea newBs.length).dataMem a • bf.dataMem a = some c
        rw [hfu]; exact hc
      have hdc := hr_data a c hprev
      have hperm_eq : m'.perm a = s.mem.perm a := perm_writeBytes s.mem ea newBs a
      have hr8_eq : m'.read8 a = s.mem.read8 a := by
        simp only [Mem.read8, m', hpw]
      have hnlf_eq : m'.isLazyFree a = s.mem.isLazyFree a := by
        simp only [Mem.isLazyFree, m', hpw]
      rcases c with (⟨⟨_ | _ | _⟩⟩ | _) | ⟨dq, ag⟩ | _
      · exact ⟨hperm_eq.trans hdc.1, hnlf_eq.trans hdc.2⟩
      · exact ⟨hperm_eq.trans hdc.1, hnlf_eq.trans hdc.2⟩
      · exact hperm_eq.trans hdc
      · exact hdc
      · obtain ⟨hdq, b, hag, hnlf, hr8, hp⟩ := hdc
        refine ⟨hdq, b, hag, ?_, ?_, ?_⟩
        · show m'.isLazyFree a = false; rw [hnlf_eq]; exact hnlf
        · show m'.read8 a = b; rw [hr8_eq]; exact hr8
        · cases dq
          · show m'.perm a = some Perm.rw; rw [hperm_eq]; exact hp
          · show (m'.perm a).r = true; rw [hperm_eq]; exact hp
          · show m'.perm a = some Perm.rw; rw [hperm_eq]; exact hp
      · exact hdc
  · -- codeMem
    intro a ag hc
    obtain ⟨b, hag, hperm_rx, hnlf, hr8⟩ := hr_code a ag hc
    have hpw := writeBytes_pointwise s.mem ea newBs hlen a
    by_cases hidx : (a - ea).toNat < newBs.length
    · exfalso
      have hfu : (fragPtsToUninit ea newBs.length).dataMem a = some (.inl (.excl ⟨.uninit⟩)) := by
        simp only [fragPtsToUninit, hlen, hidx, ↓reduceIte]
      have hframe := dataCellRel_op_uninit_frame_none (m := s.mem) (a := a) (fc := bf.dataMem a)
        fun c0 hc0 => hr_data a c0 (by
          change (fragPtsToUninit ea newBs.length).dataMem a • bf.dataMem a = some c0
          rw [hfu]; exact hc0)
      rw [hframe.2.1] at hperm_rx
      cases hperm_rx
    · simp only [hidx, ↓reduceDIte] at hpw
      refine ⟨b, hag, ?_, ?_, ?_⟩
      · show m'.perm a = some Perm.rx; rw [perm_writeBytes]; exact hperm_rx
      · show m'.isLazyFree a = false; simp only [Mem.isLazyFree, m', hpw]; exact hnlf
      · show m'.read8 a = b; simp only [Mem.read8, m', hpw]; exact hr8
  · -- anonMem
    intro a ag hc
    obtain ⟨hag, hanon⟩ := hr_anon a ag hc
    refine ⟨hag, fun hmap' => ?_⟩
    have hmap : (s.mem.perm a).mapped = true := by
      change (m'.perm a).mapped = true at hmap'
      rwa [perm_writeBytes] at hmap'
    show m'.isAnon a = true
    rw [isAnon_writeBytes]
    exact hanon hmap
  · -- vaSlots
    exact vaSlotsRel_mono_mem hr_vas fun a hp => by
      show m'.perm a = none
      rw [perm_writeBytes]
      exact hp

/-! ### `evalSvc` Frozen-Cell Preservation -/

/-- `evalSvc svc s = svc s` whenever `svc s` preserves frozen memory cells, `tpidrEl0`, and
    `symtab`. -/
theorem evalSvc_eq_of_preserves_frozen {svc : State → State} {s : State}
    (hmem : ∀ a, (s.mem.perm a).frozen = true → (svc s).mem.cells a = s.mem.cells a)
    (htpidr : (svc s).tpidrEl0 = s.tpidrEl0)
    (hsymtab : (svc s).symtab = s.symtab) :
    evalSvc svc s = svc s := by
  unfold evalSvc
  dsimp only
  have hm : (⟨fun a => if (s.mem.perm a).frozen then s.mem.cells a else (svc s).mem.cells a⟩ : Memory) =
      (svc s).mem := by
    apply Mem.ext
    funext a
    by_cases hf : (s.mem.perm a).frozen = true
    · simp [hf, hmem a hf]
    · simp [hf]
  rw [hm, ← htpidr, ← hsymtab]

theorem writeBytes_preserves_frozen {m : Memory} {ea : BitVec 64} {bs : List (BitVec 8)}
    (hcw : m.canWrite ea bs.length = true) :
    ∀ a, (m.perm a).frozen = true → (m.writeBytes ea bs).cells a = m.cells a := by
  induction bs generalizing m ea with
  | nil => intro _ _; rfl
  | cons b rest ih =>
    simp only [List.length_cons, Mem.canWrite, Mem.allPerm, Bool.and_eq_true] at hcw
    obtain ⟨hea_w, hrest_w⟩ := hcw
    have hrest_cw : (m.write8 ea b).canWrite (ea + 1#64) rest.length = true := by
      simp only [Mem.canWrite]
      have hrec : ∀ n addr, (m.write8 ea b).allPerm (fun p => p.w && !p.x) addr n =
          m.allPerm (fun p => p.w && !p.x) addr n := by
        intro n
        induction n with
        | zero => intro _; rfl
        | succ k ihk =>
          intro addr
          simp only [Mem.allPerm, perm_write8, ihk (addr + 1#64)]
      rw [hrec]
      exact hrest_w
    intro a hfrozen
    simp only [Mem.writeBytes]
    have hfrozen' : ((m.write8 ea b).perm a).frozen = true := by
      rw [perm_write8]; exact hfrozen
    rw [ih hrest_cw a hfrozen']
    by_cases ha : a = ea
    · subst ha
      exfalso
      cases hp : m.perm a with
      | none => rw [hp] at hfrozen; cases hfrozen
      | some p =>
        rw [hp] at hea_w hfrozen
        simp only [Option.w, Option.x] at hea_w
        simp only [Option.frozen, Perm.frozen, hea_w.1, Bool.not_true, Bool.and_false] at hfrozen
        cases hfrozen
    · exact cells_write8_ne m b ha

theorem mapZero_preserves_frozen (m : Memory) (base : BitVec 64) (len : Nat) :
    ∀ a, (m.perm a).frozen = true → (m.mapZero base len).cells a = m.cells a := by
  intro a hfrozen
  simp only [Mem.mapZero]
  have hmapped : (m.perm a).mapped = true := by
    cases hp : m.perm a with
    | none => rw [hp] at hfrozen; cases hfrozen
    | some _ => rfl
  simp [hmapped]

theorem unmapNonFrozen_preserves_frozen (m : Memory) (base : BitVec 64) (len : Nat) :
    ∀ a, (m.perm a).frozen = true → (m.unmapNonFrozen base len).cells a = m.cells a := by
  intro a hfrozen
  simp [Mem.unmapNonFrozen, hfrozen]

theorem setPermNonFrozen_preserves_frozen (m : Memory) (base : BitVec 64) (len : Nat)
    (newPerm : Perm) :
    ∀ a, (m.perm a).frozen = true → (m.setPermNonFrozen base len newPerm).cells a = m.cells a := by
  intro a hfrozen
  simp only [Mem.setPermNonFrozen, hfrozen, Bool.not_true, Bool.and_false, Bool.false_eq_true,
    ↓reduceIte]

theorem isAnon_setPermNonFrozen (m : Memory) (base : BitVec 64) (len : Nat)
    (newPerm : Perm) (a : BitVec 64) :
    (m.setPermNonFrozen base len newPerm).isAnon a = m.isAnon a := by
  unfold Mem.isAnon
  dsimp only [Mem.setPermNonFrozen]
  cases (decide ((a - base).toNat < len) && (m.perm a).mapped && !(m.perm a).frozen) <;> rfl

/-! ## Generic Instruction Step & Primitive ISA Rules (`ExecAtRaw`) -/

/-- Lift a pure `SafeRun onExit` obligation (needing no `StopTraceInterp`) into `ExecAtRaw`. -/
theorem execAtRaw_of_safeRun {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {P : Iris.UPred WorldUR}
    (h : P ⊢ iprop(∀ s : State, ⌜s.status = .Running ∧ s.pc = pc⌝ -∗ StateInterp s -∗ |==> ⌜SafeRun onExit s⌝)) :
    P ⊢ ExecAtRaw onExit pc := by
  unfold ExecAtRaw StateInterpTrace
  refine Iris.BI.forall_intro fun box => ?_
  refine Iris.BI.forall_intro fun tr => ?_
  refine Iris.BI.forall_intro fun s => ?_
  apply Iris.BI.wand_intro
  apply Iris.BI.wand_intro
  have hdrop :
      iprop((P ∗ ⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝) ∗
        (StateInterp s ∗ StopTraceInterp box.val tr)) ⊢
      iprop((P ∗ ⌜s.status = .Running ∧ s.pc = pc⌝) ∗ StateInterp s) :=
    Iris.BI.sep_mono
      (Iris.BI.sep_mono .rfl (Iris.BI.pure_mono fun hp => ⟨hp.1, hp.2.1⟩))
      sep_elim_l
  refine hdrop.trans ?_
  have hs1 := h.trans (Iris.BI.forall_elim s)
  have hs2 : iprop((P ∗ ⌜s.status = .Running ∧ s.pc = pc⌝) ∗ StateInterp s) ⊢
      iprop(|==> ⌜SafeRun onExit s⌝) :=
    (Iris.BI.sep_mono (Iris.BI.wand_elim hs1) .rfl).trans (Iris.BI.wand_elim .rfl)
  exact hs2.trans (Iris.BIUpdate.mono (Iris.BI.pure_mono SafeRun.to_safeRunTrace))

/-- Introduce persistent exclusive-monitor failure fuel `ownFrag (fragExclFuel k)` on demand
    from `StateInterp s` (`k := s.exclFails.length`) without adding any precondition to callers. -/
theorem execAtRaw_intro_exclFuel {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {P : Iris.UPred WorldUR}
    (h : ∀ k : Nat, iprop(ownFrag (fragExclFuel k) ∗ P) ⊢ ExecAtRaw onExit pc) :
    P ⊢ ExecAtRaw onExit pc := by
  unfold ExecAtRaw
  refine Iris.BI.forall_intro fun box => ?_
  refine Iris.BI.forall_intro fun tr => ?_
  refine Iris.BI.forall_intro fun s => ?_
  apply Iris.BI.wand_intro
  apply Iris.BI.wand_intro
  let onStop := box.val
  have hunit0 :
      StateInterp s ⊢
        iprop(|==> (StateInterp s ∗ ownFrag (fragExclFuel s.exclFails.length))) := by
    have h0 : StateInterp s ⊢ iprop(StateInterp s ∗ ownFrag (Iris.UCMRA.unit : MachineFrag)) := by
      have hu : ownFrag (Iris.UCMRA.unit : MachineFrag) = iprop(emp) := ownFrag_unit
      rw [hu]
      exact Iris.BI.sep_emp.mpr
    refine h0.trans (stateInterp_ownFrag_bupd_update fun bf hrel => ?_)
    have hrel_bf : MachineRelProp s bf := by
      rw [Iris.UCMRA.unit_left_id] at hrel
      exact hrel
    rcases hrel_bf with ⟨hr_r, hr_tp, hr_d, hr_c, hr_a, hr_b, hr_p, hr_f, hr_fc,
                         hr_si, hr_so, hr_se, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
    refine ⟨hr_r, hr_tp, hr_d, hr_c, hr_a, hr_b,
            by show 0 + bf.physBudget.val ≤ s.physMemAvail; omega,
            hr_f,
            by show 0 + bf.fdCredit.val ≤ freeDynamicFds s.fs; omega,
            hr_si, hr_so, hr_se, hr_fs,
            by simpa [fragExclFuel, vaAccount_zero_op] using hr_vas,
            hr_sa, hr_sas, ?_, hr_or, hr_oi⟩
    intro k hk
    change ExclBound.opOpt (some s.exclFails.length) bf.exclBound.bound = some k at hk
    cases hbf : bf.exclBound.bound with
    | none =>
      rw [hbf] at hk
      injection hk with hk_eq
      omega
    | some k2 =>
      have hk2 : s.exclFails.length ≤ k2 := hr_excl k2 hbf
      rw [hbf] at hk
      injection hk with hk_eq
      subst hk_eq
      exact Nat.le_min.mpr ⟨Nat.le_refl _, hk2⟩
  have hunit :
      StateInterpTrace onStop tr s ⊢
        iprop(|==> (StateInterpTrace onStop tr s ∗ ownFrag (fragExclFuel s.exclFails.length))) := by
    unfold StateInterpTrace
    refine (Iris.BI.sep_mono hunit0 .rfl).trans ?_
    refine Iris.BIUpdate.frame_right.trans (Iris.BIUpdate.mono ?_)
    exact Iris.BI.sep_assoc.mp.trans
      ((Iris.BI.sep_mono .rfl Iris.BI.sep_symm).trans Iris.BI.sep_assoc.mpr)
  refine (Iris.BI.sep_mono .rfl hunit).trans ?_
  refine (Iris.BI.sep_symm.trans (Iris.BIUpdate.frame_right.trans (Iris.BIUpdate.mono Iris.BI.sep_symm))).trans ?_
  refine (Iris.BIUpdate.mono ?_).trans Iris.BIUpdate.trans
  have hrearr :
      iprop((P ∗ ⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝) ∗
        (StateInterpTrace onStop tr s ∗ ownFrag (fragExclFuel s.exclFails.length))) ⊢
      iprop(((ownFrag (fragExclFuel s.exclFails.length) ∗ P) ∗
        ⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝) ∗ StateInterpTrace onStop tr s) := by
    have h1 :
        iprop((P ∗ ⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝) ∗
          (StateInterpTrace onStop tr s ∗ ownFrag (fragExclFuel s.exclFails.length))) ⊢
        iprop((P ∗ ⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝) ∗
          (ownFrag (fragExclFuel s.exclFails.length) ∗ StateInterpTrace onStop tr s)) :=
      Iris.BI.sep_mono .rfl Iris.BI.sep_symm
    refine h1.trans ?_
    refine Iris.BI.sep_assoc.mpr.trans ?_
    refine (Iris.BI.sep_mono ?_ .rfl).trans .rfl
    refine Iris.BI.sep_symm.trans ?_
    exact Iris.BI.sep_assoc.mpr
  refine hrearr.trans ?_
  have hs := h s.exclFails.length
  unfold ExecAtRaw at hs
  have hs1 := ((hs.trans (Iris.BI.forall_elim box)).trans
    (Iris.BI.forall_elim tr)).trans (Iris.BI.forall_elim s)
  exact (Iris.BI.sep_mono (Iris.BI.wand_elim hs1) .rfl).trans (Iris.BI.wand_elim .rfl)

/-- Materialize `ownFrag (fragPtsToUninit addr len)` into `ownFrag (fragPtsTo addr (.own 1) bs)`
    on demand from `StateInterp s` (`bs[i] = s.mem.read8 (addr + i)`), preserving any frame `P`. -/
theorem execAtRaw_materialize_uninit {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {P : Iris.UPred WorldUR} (addr : BitVec 64) (len : Nat)
    (h : ∀ bs : List (BitVec 8), bs.length = len →
      iprop(ownFrag (fragPtsTo addr (.own 1) bs) ∗ P) ⊢ ExecAtRaw onExit pc) :
    iprop(ownFrag (fragPtsToUninit addr len) ∗ P) ⊢ ExecAtRaw onExit pc := by
  unfold ExecAtRaw
  refine Iris.BI.forall_intro fun box => ?_
  refine Iris.BI.forall_intro fun tr => ?_
  refine Iris.BI.forall_intro fun s => ?_
  apply Iris.BI.wand_intro
  apply Iris.BI.wand_intro
  let onStop := box.val
  let bs : List (BitVec 8) :=
    List.ofFn fun i : Fin len => s.mem.read8 (addr + BitVec.ofNat 64 i.val)
  have hbs_len : bs.length = len := List.length_ofFn
  have hupd0 :
      iprop(StateInterp s ∗ ownFrag (fragPtsToUninit addr len)) ⊢
        |==> iprop(StateInterp s ∗ ownFrag (fragPtsTo addr (.own 1) bs)) := by
    refine stateInterp_ownFrag_bupd_update fun bf hrel => ?_
    by_cases hlen : len ≤ 2 ^ 64
    · have hbs64 : bs.length ≤ 2 ^ 64 := by omega
      rcases hrel with ⟨hr_r, hr_tp, hr_d, hr_c, hr_a, hr_b, hr_p, hr_f, hr_fc,
                        hr_si, hr_so, hr_se, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
      refine ⟨hr_r, hr_tp, ?_, hr_c, hr_a, hr_b, hr_p, hr_f, hr_fc,
              hr_si, hr_so, hr_se, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
      intro a c hc
      change (fragPtsTo addr (.own 1) bs).dataMem a • bf.dataMem a = some c at hc
      by_cases hidx : (a - addr).toNat < bs.length
      · have hidx_len : (a - addr).toNat < len := by omega
        have hfu : (fragPtsToUninit addr len).dataMem a = some (.inl (.excl ⟨.uninit⟩)) := by
          simp only [fragPtsToUninit, hlen, hidx_len, ↓reduceIte]
        have hframe := dataCellRel_op_uninit_frame_none (m := s.mem) (a := a) (fc := bf.dataMem a)
          fun c0 hc0 => hr_d a c0 (by
            change (fragPtsToUninit addr len).dataMem a • bf.dataMem a = some c0
            rw [hfu]; exact hc0)
        obtain ⟨hbf_none, hperm_rw, hnlf⟩ := hframe
        have hfp : (fragPtsTo addr (.own 1) bs).dataMem a =
            some (.inr (.own 1, Iris.toAgree (DiscreteVal.mk (bs[(a - addr).toNat]'hidx)))) := by
          simp only [fragPtsTo, hbs64, hidx, ↓reduceIte, ↓reduceDIte]
        rw [hfp, hbf_none] at hc
        injection hc with hc_eq
        subst hc_eq
        have ha_eq : addr + BitVec.ofNat 64 (a - addr).toNat = a := by
          rw [BitVec.ofNat_toNat, BitVec.setWidth_eq, BitVec.add_comm, BitVec.sub_add_cancel]
        have hget : bs[(a - addr).toNat]'hidx = s.mem.read8 a := by
          dsimp only [bs]
          rw [List.getElem_ofFn]
          dsimp only
          rw [ha_eq]
        exact ⟨Iris.DFrac.valid_own_one, bs[(a - addr).toNat]'hidx, rfl, hnlf, hget.symm, hperm_rw⟩
      · have hidx_len : ¬ (a - addr).toNat < len := by omega
        have hfu : (fragPtsToUninit addr len).dataMem a = none := by
          simp only [fragPtsToUninit, hlen, hidx_len, ↓reduceIte]
        have hfp : (fragPtsTo addr (.own 1) bs).dataMem a = none := by
          simp only [fragPtsTo, hbs64, hidx, ↓reduceIte, ↓reduceDIte]
        rw [hfp] at hc
        apply hr_d a c
        change (fragPtsToUninit addr len).dataMem a • bf.dataMem a = some c
        rw [hfu]; exact hc
    · exfalso
      have hr1 : MachineRelProp s (fragPtsToUninit addr len) :=
        machineRelProp_mono hrel ⟨bf, rfl⟩
      have hd0 : (fragPtsToUninit addr len).dataMem 0#64 = some .invalid := by
        simp [fragPtsToUninit, hlen]
      exact hr1.2.2.1 0#64 .invalid hd0
  have hupd :
      iprop(StateInterpTrace onStop tr s ∗ ownFrag (fragPtsToUninit addr len)) ⊢
        |==> iprop(StateInterpTrace onStop tr s ∗ ownFrag (fragPtsTo addr (.own 1) bs)) := by
    unfold StateInterpTrace
    have hin :
        iprop((StateInterp s ∗ StopTraceInterp onStop tr) ∗ ownFrag (fragPtsToUninit addr len)) ⊢
        iprop((StateInterp s ∗ ownFrag (fragPtsToUninit addr len)) ∗ StopTraceInterp onStop tr) :=
      Iris.BI.sep_assoc.mp.trans
        ((Iris.BI.sep_mono .rfl Iris.BI.sep_symm).trans Iris.BI.sep_assoc.mpr)
    have hout :
        iprop((StateInterp s ∗ ownFrag (fragPtsTo addr (.own 1) bs)) ∗ StopTraceInterp onStop tr) ⊢
        iprop((StateInterp s ∗ StopTraceInterp onStop tr) ∗ ownFrag (fragPtsTo addr (.own 1) bs)) :=
      Iris.BI.sep_assoc.mp.trans
        ((Iris.BI.sep_mono .rfl Iris.BI.sep_symm).trans Iris.BI.sep_assoc.mpr)
    exact hin.trans (((Iris.BI.sep_mono hupd0 .rfl).trans Iris.BIUpdate.frame_right).trans
      (Iris.BIUpdate.mono hout))
  let R0 : Iris.UPred WorldUR := iprop(P ∗ ⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝)
  have hpre :
      iprop(((ownFrag (fragPtsToUninit addr len) ∗ P) ∗
        ⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝) ∗ StateInterpTrace onStop tr s) ⊢
      iprop((StateInterpTrace onStop tr s ∗ ownFrag (fragPtsToUninit addr len)) ∗ R0) := by
    refine (Iris.BI.sep_mono Iris.BI.sep_assoc.mp .rfl).trans ?_
    exact Iris.BI.sep_symm.trans Iris.BI.sep_assoc.mpr
  have hpost :
      iprop((StateInterpTrace onStop tr s ∗ ownFrag (fragPtsTo addr (.own 1) bs)) ∗ R0) ⊢
      iprop(((ownFrag (fragPtsTo addr (.own 1) bs) ∗ P) ∗
        ⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝) ∗ StateInterpTrace onStop tr s) := by
    refine (Iris.BI.sep_assoc.mp.trans Iris.BI.sep_symm).trans ?_
    exact Iris.BI.sep_mono Iris.BI.sep_assoc.mpr .rfl
  refine hpre.trans ?_
  refine ((Iris.BI.sep_mono hupd .rfl).trans Iris.BIUpdate.frame_right).trans ?_
  refine (Iris.BIUpdate.mono (hpost.trans ?_)).trans Iris.BIUpdate.trans
  have hs := h bs hbs_len
  unfold ExecAtRaw at hs
  have hs1 := ((hs.trans (Iris.BI.forall_elim box)).trans
    (Iris.BI.forall_elim tr)).trans (Iris.BI.forall_elim s)
  exact (Iris.BI.sep_mono (Iris.BI.wand_elim hs1) .rfl).trans (Iris.BI.wand_elim .rfl)

/-- Generic single-step transition rule for any instruction `word` decoding to `inst` at 4-byte
    aligned `pc`. -/
theorem step_exec_raw {onExit : ProcessOutcome → Prop} {pc : BitVec 64} {word : BitVec 32}
    {inst : Instr} {P : Iris.UPred WorldUR} {Q : BitVec 64 → Iris.UPred WorldUR}
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (hstep : ∀ s : State, s.status = .Running → s.pc = pc →
      iprop(StateInterp s ∗ ownFrag (fragCodeAt pc (leBytes32 word)) ∗ P) ⊢
        |==> ∃ nextPc : BitVec 64,
          iprop(⌜(Program.pureMem.evalInst inst s).status = .Running ∧
                 (Program.pureMem.evalInst inst s).pc = nextPc⌝ ∗
                StateInterp (Program.pureMem.evalInst inst s) ∗ Q nextPc)) :
    iprop(ownFrag (fragCodeAt pc (leBytes32 word)) ∗ P ∗
      (∀ nextPc : BitVec 64, Q nextPc -∗ ExecAtRaw onExit nextPc)) ⊢
      ExecAtRaw onExit pc := by
  let Cont : Iris.UPred WorldUR :=
    iprop(∀ nextPc : BitVec 64, Q nextPc -∗ ExecAtRaw onExit nextPc)
  change iprop(ownFrag (fragCodeAt pc (leBytes32 word)) ∗ P ∗ Cont) ⊢ ExecAtRaw onExit pc
  unfold ExecAtRaw
  refine Iris.BI.forall_intro fun box => ?_
  refine Iris.BI.forall_intro fun tr => ?_
  refine Iris.BI.forall_intro fun s => ?_
  apply Iris.BI.wand_intro
  apply Iris.BI.wand_intro
  let onStop := box.val
  have hpure :
      iprop(((ownFrag (fragCodeAt pc (leBytes32 word)) ∗ P ∗ Cont) ∗
        ⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝) ∗
        StateInterpTrace onStop tr s) ⊢
      iprop(⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝ ∗
        (((StateInterp s ∗ ownFrag (fragCodeAt pc (leBytes32 word)) ∗ P) ∗
          StopTraceInterp onStop tr) ∗ Cont)) := by
    unfold StateInterpTrace
    have h_in1 :
        iprop(((ownFrag (fragCodeAt pc (leBytes32 word)) ∗ P ∗ Cont) ∗
          ⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝) ∗
          (StateInterp s ∗ StopTraceInterp onStop tr)) ⊢
        iprop(⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝ ∗
          ((ownFrag (fragCodeAt pc (leBytes32 word)) ∗ P ∗ Cont) ∗
            (StateInterp s ∗ StopTraceInterp onStop tr))) :=
      (Iris.BI.sep_mono Iris.BI.sep_symm .rfl).trans Iris.BI.sep_assoc.mp
    refine h_in1.trans (Iris.BI.sep_mono .rfl ?_)
    have h_assoc :
        iprop(ownFrag (fragCodeAt pc (leBytes32 word)) ∗ P ∗ Cont) ⊢
        iprop((ownFrag (fragCodeAt pc (leBytes32 word)) ∗ P) ∗ Cont) :=
      Iris.BI.sep_assoc.mpr
    refine (Iris.BI.sep_mono h_assoc .rfl).trans ?_
    refine Iris.BI.sep_symm.trans ?_
    -- ((StateInterp s ∗ StopTraceInterp onStop tr) ∗ ((code ∗ P) ∗ Cont))
    refine Iris.BI.sep_assoc.mpr.trans (Iris.BI.sep_mono ?_ .rfl)
    -- ((StateInterp s ∗ StopTraceInterp onStop tr) ∗ (code ∗ P))
    refine Iris.BI.sep_assoc.mp.trans ?_
    refine (Iris.BI.sep_mono .rfl Iris.BI.sep_symm).trans ?_
    exact Iris.BI.sep_assoc.mpr
  refine hpure.trans ?_
  refine pure_sep_elim_l fun ⟨hrun, hpc, _⟩ => ?_
  have hfetch_pre :
      iprop(StateInterp s ∗ ownFrag (fragCodeAt pc (leBytes32 word)) ∗ P) ⊢
      iprop(⌜Program.pureMem.fetchMem s.mem s.pc = some inst⌝ ∗
        (StateInterp s ∗ ownFrag (fragCodeAt pc (leBytes32 word)) ∗ P)) := by
    refine assert_pure_l ?_
    refine Iris.BI.sep_assoc.mpr.trans ?_
    refine (Iris.BI.sep_mono (stateInterp_ownFrag_rel s (fragCodeAt pc (leBytes32 word))) .rfl).trans ?_
    refine pure_sep_elim_l fun hrel_code => ?_
    apply Iris.BI.pure_intro
    rw [hpc]
    exact fetchMem_of_fragCodeAt_word (bf := Iris.UCMRA.unit) halign hdec (by
      rw [Iris.CMRA.comm, Iris.UCMRA.unit_left_id]
      exact hrel_code)
  refine (Iris.BI.sep_mono (Iris.BI.sep_mono hfetch_pre .rfl) .rfl).trans ?_
  refine (Iris.BI.sep_mono Iris.BI.sep_assoc.mp .rfl).trans ?_
  refine Iris.BI.sep_assoc.mp.trans ?_
  refine pure_sep_elim_l fun hfetch => ?_
  let s' := Program.pureMem.evalInst inst s
  have hmstep : Step Program.pureMem s s' := Step.exec hrun hfetch
  have hlast' : (tr ++ [s']).getLast? = some s' := getLast?_concat tr s'
  have hboth :
      iprop((StateInterp s ∗ ownFrag (fragCodeAt pc (leBytes32 word)) ∗ P) ∗
        StopTraceInterp onStop tr) ⊢
      iprop(|==> ((∃ nextPc : BitVec 64,
          ⌜s'.status = .Running ∧ s'.pc = nextPc⌝ ∗ StateInterp s' ∗ Q nextPc) ∗
        StopTraceInterp onStop (tr ++ [s']))) := by
    have h1 := Iris.BI.sep_mono (hstep s hrun hpc) (stopTraceInterp_step_update onStop tr s')
    refine h1.trans ?_
    refine Iris.BIUpdate.frame_right.trans ?_
    refine (Iris.BIUpdate.mono ?_).trans Iris.BIUpdate.trans
    exact Iris.BI.sep_symm.trans (Iris.BIUpdate.frame_right.trans (Iris.BIUpdate.mono Iris.BI.sep_symm))
  refine (Iris.BI.sep_mono hboth .rfl).trans ?_
  refine Iris.BIUpdate.frame_right.trans ?_
  refine (Iris.BIUpdate.mono ?_).trans Iris.BIUpdate.trans
  refine (Iris.BI.sep_mono Iris.BI.sep_exists_right.mp .rfl).trans ?_
  refine Iris.BI.sep_exists_right.mp.trans ?_
  refine Iris.BI.exists_elim fun nextPc => ?_
  have hcont :
      iprop(((⌜s'.status = .Running ∧ s'.pc = nextPc⌝ ∗ StateInterp s' ∗ Q nextPc) ∗
        StopTraceInterp onStop (tr ++ [s'])) ∗ Cont) ⊢
      iprop(|==> ⌜SafeRunTrace onExit onStop (tr ++ [s']) s'⌝) := by
    have hc1 : Cont ⊢ iprop(Q nextPc -∗ ExecAtRaw onExit nextPc) :=
      Iris.BI.forall_elim nextPc
    refine (Iris.BI.sep_mono .rfl hc1).trans ?_
    have hp_ext :
        iprop(⌜s'.status = .Running ∧ s'.pc = nextPc⌝) ⊢
        (iprop(⌜s'.status = .Running ∧ s'.pc = nextPc ∧ (tr ++ [s']).getLast? = some s'⌝) :
          Iris.UPred WorldUR) :=
      Iris.BI.pure_mono fun hp => ⟨hp.1, hp.2, hlast'⟩
    refine (Iris.BI.sep_mono
      (Iris.BI.sep_mono (Iris.BI.sep_mono hp_ext .rfl) .rfl)
      .rfl).trans ?_
    let ExecNext := ExecAtRaw onExit nextPc
    change iprop(((⌜s'.status = .Running ∧ s'.pc = nextPc ∧ (tr ++ [s']).getLast? = some s'⌝ ∗
        (StateInterp s' ∗ Q nextPc)) ∗
      StopTraceInterp onStop (tr ++ [s'])) ∗
      (Q nextPc -∗ ExecNext)) ⊢ _
    have hre :
        iprop(((⌜s'.status = .Running ∧ s'.pc = nextPc ∧ (tr ++ [s']).getLast? = some s'⌝ ∗
            (StateInterp s' ∗ Q nextPc)) ∗
          StopTraceInterp onStop (tr ++ [s'])) ∗
          (Q nextPc -∗ ExecNext)) ⊢
        iprop((((Q nextPc ∗ (Q nextPc -∗ ExecNext)) ∗
          ⌜s'.status = .Running ∧ s'.pc = nextPc ∧ (tr ++ [s']).getLast? = some s'⌝) ∗
          (StateInterp s' ∗ StopTraceInterp onStop (tr ++ [s'])))) := by
      have ha1 :
          iprop((⌜s'.status = .Running ∧ s'.pc = nextPc ∧ (tr ++ [s']).getLast? = some s'⌝ ∗
              (StateInterp s' ∗ Q nextPc)) ∗
            StopTraceInterp onStop (tr ++ [s'])) ⊢
          iprop((⌜s'.status = .Running ∧ s'.pc = nextPc ∧ (tr ++ [s']).getLast? = some s'⌝ ∗
              (StateInterp s' ∗ StopTraceInterp onStop (tr ++ [s']))) ∗ Q nextPc) := by
        refine Iris.BI.sep_assoc.mp.trans ?_
        refine (Iris.BI.sep_mono .rfl (Iris.BI.sep_assoc.mp.trans
          ((Iris.BI.sep_mono .rfl Iris.BI.sep_symm).trans Iris.BI.sep_assoc.mpr))).trans ?_
        exact Iris.BI.sep_assoc.mpr
      exact (Iris.BI.sep_mono ha1 .rfl).trans
        (Iris.BI.sep_assoc.mp.trans (Iris.BI.sep_symm.trans Iris.BI.sep_assoc.mpr))
    refine hre.trans ?_
    have hq_elim :
        iprop(Q nextPc ∗ (Q nextPc -∗ ExecNext)) ⊢
        iprop(⌜s'.status = .Running ∧ s'.pc = nextPc ∧ (tr ++ [s']).getLast? = some s'⌝ -∗
          (StateInterp s' ∗ StopTraceInterp onStop (tr ++ [s'])) -∗
          |==> ⌜SafeRunTrace onExit onStop (tr ++ [s']) s'⌝) := by
      dsimp only [ExecNext]
      unfold ExecAtRaw StateInterpTrace
      exact Iris.BI.sep_symm.trans ((((Iris.BI.wand_elim .rfl).trans
        (Iris.BI.forall_elim box)).trans
        (Iris.BI.forall_elim (tr ++ [s']))).trans
        (Iris.BI.forall_elim s'))
    refine (Iris.BI.sep_mono (Iris.BI.sep_mono hq_elim .rfl) .rfl).trans ?_
    exact (Iris.BI.sep_mono (Iris.BI.wand_elim .rfl) .rfl).trans (Iris.BI.wand_elim .rfl)
  refine hcont.trans (Iris.BIUpdate.mono ?_)
  exact Iris.BI.pure_mono fun hnext => SafeRunTrace.step hrun hmstep hnext

private def OracleMono (f : State → State) : Prop :=
  ∀ s, (f s).oracle = s.oracle ∧ s.oracleIdx ≤ (f s).oracleIdx

private theorem oracleMono_id : OracleMono id :=
  fun s => ⟨rfl, Nat.le_refl s.oracleIdx⟩

private theorem oracleMono_ite {c : Prop} [inst : Decidable c] {a b s : State}
    (ha : a.oracle = s.oracle ∧ s.oracleIdx ≤ a.oracleIdx)
    (hb : b.oracle = s.oracle ∧ s.oracleIdx ≤ b.oracleIdx) :
    (if c then a else b).oracle = s.oracle ∧ s.oracleIdx ≤ (if c then a else b).oracleIdx := by
  cases inst
  · exact hb
  · exact ha

private theorem oracleMono_writeReg_adv {a s : State} {w : Width} {r : Reg} {v : BitVec 64}
    (ha : a.oracle = s.oracle ∧ s.oracleIdx ≤ a.oracleIdx) :
    ((a.writeReg w r v).advancePC).oracle = s.oracle ∧
      s.oracleIdx ≤ ((a.writeReg w r v).advancePC).oracleIdx := ha

private theorem oracleMono_writeReg2_adv {a s : State} {w : Width} {r1 r2 : Reg} {u v : BitVec 64}
    (ha : a.oracle = s.oracle ∧ s.oracleIdx ≤ a.oracleIdx) :
    (((a.writeReg w r1 u).writeReg w r2 v).advancePC).oracle = s.oracle ∧
      s.oracleIdx ≤ (((a.writeReg w r1 u).writeReg w r2 v).advancePC).oracleIdx := ha

private theorem applySimdResult_oracleMono (s : State) (rd : BitVec 5)
    (r : Except String (BitVec 128)) :
    (applySimdResult s rd r).oracle = s.oracle ∧
      s.oracleIdx ≤ (applySimdResult s rd r).oracleIdx := by
  cases r <;> exact ⟨rfl, Nat.le_refl _⟩

private theorem applySimdSatResult_oracleMono (s : State) (rd : BitVec 5)
    (r : Except String (BitVec 128)) (f : Option (BitVec 32)) :
    (applySimdSatResult s rd r f).oracle = s.oracle ∧
      s.oracleIdx ≤ (applySimdSatResult s rd r f).oracleIdx := by
  cases r <;> cases f <;> exact ⟨rfl, Nat.le_refl _⟩

private theorem simdLoadRegs_oracle (sz : SimdMemSize) (m : Memory) :
    ∀ (k : Nat) (vt : BitVec 5) (ea : BitVec 64) (s : State),
      (simdLoadRegs sz m k vt ea s).oracle = s.oracle ∧
      (simdLoadRegs sz m k vt ea s).oracleIdx = s.oracleIdx
  | 0, _, _, _ => ⟨rfl, rfl⟩
  | k + 1, vt, ea, _ => simdLoadRegs_oracle sz m k (vt + 1#5) (ea + BitVec.ofNat 64 sz.bytes) _

private theorem applyOpenVerdict_oracleMono (s : State) (v : OpenVerdict) :
    (applyOpenVerdict s v).oracle = s.oracle ∧
      s.oracleIdx ≤ (applyOpenVerdict s v).oracleIdx := by
  cases v with
  | opened _ _ ch => cases ch <;> exact ⟨rfl, Nat.le_refl _⟩
  | errno _ => exact ⟨rfl, Nat.le_refl _⟩
  | trap _ => exact ⟨rfl, Nat.le_refl _⟩

private theorem readIovecs_error_oracleMono (s : State) :
    ∀ (k : Nat) (vec : BitVec 64),
      ∀ e, readIovecs s vec k = .error e → e.oracle = s.oracle ∧ s.oracleIdx ≤ e.oracleIdx
  | 0, _, _, h => nomatch h
  | k + 1, vec, e, h => by
    unfold readIovecs at h
    try dsimp only at h
    cases h1 : !s.mem.allPerm (·.r) vec 16
    · rw [h1] at h; simp only [Bool.false_eq_true, ↓reduceIte] at h
      cases h2 : !s.mem.canRead vec 16
      · rw [h2] at h; simp only [Bool.false_eq_true, ↓reduceIte] at h
        cases h3 : (s.mem.read64 (vec + 8#64)).slt 0#64
        · rw [h3] at h; simp only [Bool.false_eq_true, ↓reduceIte] at h
          cases hr : readIovecs s (vec + 16#64) k with
          | ok _ => rw [hr] at h; cases h
          | error e' =>
            rw [hr] at h; injection h with he; subst he
            exact readIovecs_error_oracleMono s k (vec + 16#64) e' hr
        · rw [h3] at h; simp only [↓reduceIte] at h; injection h with he; subst he
          exact ⟨rfl, Nat.le_refl _⟩
      · rw [h2] at h; simp only [↓reduceIte] at h; injection h with he; subst he
        exact ⟨rfl, Nat.le_refl _⟩
    · rw [h1] at h; simp only [↓reduceIte] at h; injection h with he; subst he
      exact ⟨rfl, Nat.le_refl _⟩

private theorem execIovLoop_oracleMono {step : State → State} (hstep : OracleMono step)
    (s0 : State) :
    ∀ (segs : List (BitVec 64 × BitVec 64)) (s : State) (acc : Nat),
      (execIovLoop step s0 s acc segs).oracle = s.oracle ∧
        s.oracleIdx ≤ (execIovLoop step s0 s acc segs).oracleIdx
  | [], s, _ => ⟨rfl, Nat.le_refl s.oracleIdx⟩
  | (base, len) :: rest, s, acc => by
    unfold execIovLoop
    dsimp only
    let q := (({ s with regs := s0.regs, pc := s0.pc }.writeReg64 Reg.x1 base).writeReg64 Reg.x2 len)
    have hq : (step q).oracle = s.oracle ∧ s.oracleIdx ≤ (step q).oracleIdx := hstep q
    generalize step q = s' at hq ⊢
    cases s'.status
    · dsimp only
      cases (s'.readReg64 Reg.x0).slt 0#64
      · simp only [Bool.false_eq_true, ↓reduceIte]
        refine oracleMono_ite ⟨hq.1, hq.2⟩ ?_
        obtain ⟨hor, hoi⟩ := execIovLoop_oracleMono hstep s0 rest s' _
        exact ⟨hor.trans hq.1, Nat.le_trans hq.2 hoi⟩
      · simp only [↓reduceIte]
        exact oracleMono_ite ⟨hq.1, hq.2⟩ ⟨hq.1, hq.2⟩
    all_goals exact hq

private theorem execInstWithSvc_eq_noSyscalls_of_ne_svc_model (svc : State → State) (inst : Instr)
    (hne : inst ≠ .system false 0#16) (s : State) :
    execInstWithSvc svc inst s = execInstWithSvc noSyscalls inst s := by
  cases inst with
  | system isHalt imm =>
    unfold execInstWithSvc
    cases isHalt
    · by_cases himm : imm == 0#16
      · exfalso; exact hne (congrArg (Instr.system false) (beq_iff_eq.mp himm))
      · simp [himm]
    · rfl
  | _ => rfl

private theorem oracleMono_execInst_noSyscalls (inst : Instr) :
    OracleMono (execInstWithSvc noSyscalls inst) := by
  intro s
  cases inst with
  | addSubImm w op rd rn imm12 shift12 =>
    dsimp only [execInstWithSvc, execAddSubImm]
    cases (evalAddSub w op (s.readReg w rn) _ none).2 <;> exact ⟨rfl, Nat.le_refl _⟩
  | addSubExt w op rd rn rm ext amount =>
    dsimp only [execInstWithSvc, execAddSubExt]
    cases (evalAddSub w op (s.readReg w rn) _ none).2 <;> exact ⟨rfl, Nat.le_refl _⟩
  | addSubShift w op rd rn rm shift amount =>
    dsimp only [execInstWithSvc, execAddSubShift]
    cases (evalAddSub w op (s.readReg w rn) _ none).2 <;> exact ⟨rfl, Nat.le_refl _⟩
  | addSubCarry w op rd rn rm =>
    dsimp only [execInstWithSvc, execAddSubCarry]
    cases (evalAddSub w op (s.readReg w rn) (s.readReg w rm) (some s.pstate.c)).2 <;>
      exact ⟨rfl, Nat.le_refl _⟩
  | logicalImm w op rd rn mask =>
    dsimp only [execInstWithSvc, execLogicalImm]
    cases (evalLogical w op (s.readReg w rn) mask s.pstate).2 <;> exact ⟨rfl, Nat.le_refl _⟩
  | logicalShift w op rd rn rm shift amount =>
    dsimp only [execInstWithSvc, execLogicalShift]
    cases (evalLogical w op (s.readReg w rn) _ s.pstate).2 <;> exact ⟨rfl, Nat.le_refl _⟩
  | condCompareReg w isSub rn rm nzcv cond =>
    dsimp only [execInstWithSvc, execCondCompare]
    refine oracleMono_ite ?_ ⟨rfl, Nat.le_refl _⟩
    cases (evalAddSub w _ (s.readReg w rn) _ none).2 <;> exact ⟨rfl, Nat.le_refl _⟩
  | condCompareImm w isSub rn imm5 nzcv cond =>
    dsimp only [execInstWithSvc, execCondCompare]
    refine oracleMono_ite ?_ ⟨rfl, Nat.le_refl _⟩
    cases (evalAddSub w _ (s.readReg w rn) _ none).2 <;> exact ⟨rfl, Nat.le_refl _⟩
  | ldr w sz signed rt addr =>
    dsimp only [execInstWithSvc, execLdr]
    repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩)
    cases (evalAddrMode s addr).2 with
    | none => exact ⟨rfl, Nat.le_refl _⟩
    | some p => rcases p with ⟨_, _⟩; exact ⟨rfl, Nat.le_refl _⟩
  | str sz rt addr =>
    dsimp only [execInstWithSvc, execStr]
    repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩)
    cases (evalAddrMode s addr).2 with
    | none => exact ⟨rfl, Nat.le_refl _⟩
    | some p => rcases p with ⟨_, _⟩; exact ⟨rfl, Nat.le_refl _⟩
  | ldp w signed rt1 rt2 addr =>
    dsimp only [execInstWithSvc, execLdp]
    repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩)
    cases (evalAddrMode s addr).2 with
    | none => exact ⟨rfl, Nat.le_refl _⟩
    | some p => rcases p with ⟨_, _⟩; exact ⟨rfl, Nat.le_refl _⟩
  | stp w rt1 rt2 addr =>
    dsimp only [execInstWithSvc, execStp]
    repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩)
    cases (evalAddrMode s addr).2 with
    | none => exact ⟨rfl, Nat.le_refl _⟩
    | some p => rcases p with ⟨_, _⟩; exact ⟨rfl, Nat.le_refl _⟩
  | ldnp sz rn rt rt2 offset =>
    dsimp only [execInstWithSvc]
    cases sz <;> (
      try dsimp only [execLdp]
      repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩)
      try (cases (evalAddrMode s (.Offset rn offset)).2 with
      | none => exact ⟨rfl, Nat.le_refl _⟩
      | some p => rcases p with ⟨_, _⟩; exact ⟨rfl, Nat.le_refl _⟩))
  | stnp sz rn rt rt2 offset =>
    dsimp only [execInstWithSvc]
    cases sz <;> (
      try dsimp only [execStp]
      repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩)
      try (cases (evalAddrMode s (.Offset rn offset)).2 with
      | none => exact ⟨rfl, Nat.le_refl _⟩
      | some p => rcases p with ⟨_, _⟩; exact ⟨rfl, Nat.le_refl _⟩))
  | ldpSimd sz vt1 vt2 addr =>
    simp only [execInstWithSvc]
    repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩)
    cases (evalAddrMode s addr).2 with
    | none => exact ⟨rfl, Nat.le_refl _⟩
    | some p => rcases p with ⟨_, _⟩; exact ⟨rfl, Nat.le_refl _⟩
  | stpSimd sz vt1 vt2 addr =>
    simp only [execInstWithSvc]
    repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩)
    cases (evalAddrMode s addr).2 with
    | none => exact ⟨rfl, Nat.le_refl _⟩
    | some p => rcases p with ⟨_, _⟩; exact ⟨rfl, Nat.le_refl _⟩
  | ldrSimd sz vt addr =>
    simp only [execInstWithSvc]
    repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩)
    cases (evalAddrMode s addr).2 with
    | none => exact ⟨rfl, Nat.le_refl _⟩
    | some p => rcases p with ⟨_, _⟩; exact ⟨rfl, Nat.le_refl _⟩
  | strSimd sz vt addr =>
    simp only [execInstWithSvc]
    repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩)
    cases (evalAddrMode s addr).2 with
    | none => exact ⟨rfl, Nat.le_refl _⟩
    | some p => rcases p with ⟨_, _⟩; exact ⟨rfl, Nat.le_refl _⟩
  | cas sz _ _ rs rn rt =>
    simp only [execInstWithSvc]
    repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩)
  | casp sz _ _ rs rs2 rn rt rt2 =>
    simp only [execInstWithSvc]
    repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩)
  | simdLdSt1Multi isLoad q _ nregs rn postIdx rm vt =>
    simp only [execInstWithSvc]
    apply oracleMono_ite; · exact ⟨rfl, Nat.le_refl _⟩
    cases isLoad
    · simp only [Bool.false_eq_true, ↓reduceIte]
      apply oracleMono_ite; · exact ⟨rfl, Nat.le_refl _⟩
      cases postIdx <;> exact ⟨rfl, Nat.le_refl _⟩
    · simp only [↓reduceIte]
      apply oracleMono_ite; · exact ⟨rfl, Nat.le_refl _⟩
      obtain ⟨hor, hoi⟩ := simdLoadRegs_oracle _ s.mem nregs vt (s.readReg64 rn) s
      cases postIdx <;> exact ⟨hor, Nat.le_of_eq hoi.symm⟩
  | simdLdStMulti isLoad q size selem rn postIdx rm vt =>
    simp only [execInstWithSvc]
    apply oracleMono_ite; · exact ⟨rfl, Nat.le_refl _⟩
    apply oracleMono_ite; · exact ⟨rfl, Nat.le_refl _⟩
    cases isLoad
    · simp only [Bool.false_eq_true, ↓reduceIte]
      apply oracleMono_ite; · exact ⟨rfl, Nat.le_refl _⟩
      cases postIdx <;> exact ⟨rfl, Nat.le_refl _⟩
    · simp only [↓reduceIte]
      apply oracleMono_ite; · exact ⟨rfl, Nat.le_refl _⟩
      by_cases h3 : selem >= 3 <;> simp only [h3, ↓reduceIte] <;>
        by_cases h4 : selem >= 4 <;> simp only [h4, ↓reduceIte] <;>
        (cases postIdx <;> exact ⟨rfl, Nat.le_refl _⟩)
  | simdThreeSame q u size rm opcode rn rd =>
    simp only [execInstWithSvc]
    apply oracleMono_ite
    · rcases u with _ | _ <;> rcases size with ⟨⟨_ | _ | _ | _ | _, hlt⟩⟩ <;>
        first | exact ⟨rfl, Nat.le_refl _⟩ | exact applySimdSatResult_oracleMono s rd _ _ | omega
    · repeat (first | apply oracleMono_ite | exact applySimdSatResult_oracleMono s rd _ _ | exact ⟨rfl, Nat.le_refl _⟩)
  | _ =>
    simp only [execInstWithSvc]
    try dsimp only [noSyscalls, execLdrLit, execMoveWide, execBitfield,
      execCondSelect, execDataProc1, execDataProc2, execDataProc3]
    repeat (first
      | apply oracleMono_ite
      | exact applySimdResult_oracleMono s _ _
      | exact applySimdSatResult_oracleMono s _ _ _
      | exact ⟨rfl, Nat.le_refl _⟩)

private theorem oracleMono_execReadCommon (b : Bool) :
    OracleMono (fun s => execReadCommon s b) := by
  intro s; dsimp only [execReadCommon]
  apply oracleMono_ite; · exact ⟨rfl, Nat.le_refl _⟩
  apply oracleMono_ite; · exact ⟨rfl, Nat.le_refl _⟩
  cases s.fs.fds ((s.readReg32 Reg.x0).zeroExtend 64) with
  | none => exact oracleMono_ite ⟨rfl, Nat.le_refl _⟩ ⟨rfl, Nat.le_refl _⟩
  | some _ =>
    try dsimp only
    repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩)

private theorem oracleMono_execWrite : OracleMono execWrite := by
  intro s; dsimp only [execWrite]
  apply oracleMono_ite; · exact ⟨rfl, Nat.le_refl _⟩
  apply oracleMono_ite
  · repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩)
  · cases s.fs.fds ((s.readReg32 Reg.x0).zeroExtend 64) with
    | none => exact oracleMono_ite ⟨rfl, Nat.le_refl _⟩ ⟨rfl, Nat.le_refl _⟩
    | some _ =>
      try dsimp only
      repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩)

private theorem oracleMono_execRwvCommon {step : State → State} (hstep : OracleMono step)
    (isRead : Bool) : OracleMono (execRwvCommon step isRead) := by
  intro s; unfold execRwvCommon; dsimp only
  generalize step ((s.writeReg64 Reg.x1 0#64).writeReg64 Reg.x2 0#64) = probe
  cases probe.status
  · dsimp only
    repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩)
    cases hr : readIovecs s (s.readReg64 Reg.x1) (s.readReg32 Reg.x2).toNat with
    | error e => exact readIovecs_error_oracleMono s _ _ e hr
    | ok segs =>
      dsimp only
      repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩)
      exact execIovLoop_oracleMono hstep s segs s 0
  all_goals exact ⟨rfl, Nat.le_refl _⟩

private theorem oracleMono_execLseek : OracleMono execLseek := by
  intro s; unfold execLseek; dsimp only
  apply oracleMono_ite; · exact ⟨rfl, Nat.le_refl _⟩
  cases s.fs.fds ((s.readReg32 Reg.x0).zeroExtend 64) with
  | none => exact oracleMono_ite ⟨rfl, Nat.le_refl _⟩ ⟨rfl, Nat.le_refl _⟩
  | some desc =>
    dsimp only
    apply oracleMono_ite; · exact ⟨rfl, Nat.le_refl _⟩
    apply oracleMono_ite
    · exact oracleMono_ite ⟨rfl, Nat.le_refl _⟩ ⟨rfl, Nat.le_refl _⟩
    · split <;>
        repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩)

private theorem oracleMono_execFcntl : OracleMono execFcntl := by
  intro s; dsimp only [execFcntl]
  apply oracleMono_ite; · exact ⟨rfl, Nat.le_refl _⟩
  cases s.fs.fds ((s.readReg32 Reg.x0).zeroExtend 64) with
  | none => exact oracleMono_ite ⟨rfl, Nat.le_refl _⟩ ⟨rfl, Nat.le_refl _⟩
  | some _ =>
    try dsimp only
    repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩)

private theorem oracleMono_execIoctl : OracleMono execIoctl := by
  intro s; dsimp only [execIoctl]
  apply oracleMono_ite; · exact ⟨rfl, Nat.le_refl _⟩
  cases s.fs.fds ((s.readReg32 Reg.x0).zeroExtend 64) with
  | none => exact oracleMono_ite ⟨rfl, Nat.le_refl _⟩ ⟨rfl, Nat.le_refl _⟩
  | some desc =>
    try dsimp only
    cases desc.kind <;> repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩)

private theorem oracleMono_execOpenat : OracleMono execOpenat := by
  intro s; unfold execOpenat; dsimp only
  cases checkOpenFlags (s.readReg32 Reg.x2) with
  | some v => exact applyOpenVerdict_oracleMono s v
  | none =>
    cases readCString s.mem (s.readReg64 Reg.x1) with
    | trap _ => exact ⟨rfl, Nat.le_refl _⟩
    | errno _ => cases s.fs.allocFd <;> exact ⟨rfl, Nat.le_refl _⟩
    | ok _ => exact applyOpenVerdict_oracleMono s _

private theorem oracleMono_execClose : OracleMono execClose := by
  intro s; dsimp only [execClose]
  apply oracleMono_ite; · exact ⟨rfl, Nat.le_refl _⟩
  cases s.fs.fds ((s.readReg32 Reg.x0).zeroExtend 64) with
  | none => exact oracleMono_ite ⟨rfl, Nat.le_refl _⟩ ⟨rfl, Nat.le_refl _⟩
  | some desc =>
    try dsimp only
    cases desc.kind <;> exact ⟨rfl, Nat.le_refl _⟩

private theorem execFstat_cases (s : State) :
    (∃ v, execFstat s = (s.writeReg64 Reg.x0 v).advancePC) ∨
    (∃ msg, execFstat s = s.setStatus (.Exception msg)) ∨
    (∃ addr bs, execFstat s =
      ((s.setMem (s.mem.writeBytes addr bs)).writeReg64 Reg.x0 0#64).advancePC) := by
  unfold execFstat
  by_cases h1 : (s.readReg32 Reg.x0).slt 0#32 = true
  · simp only [h1, ↓reduceIte]; exact Or.inl ⟨_, rfl⟩
  · simp only [h1, Bool.false_eq_true, ↓reduceIte]
    cases s.fs.fds ((s.readReg32 Reg.x0).zeroExtend 64) with
    | none =>
      by_cases h2 : (s.readReg32 Reg.x0).zeroExtend 64 < 3#64
      · simp only [h2, ↓reduceIte]; exact Or.inr (Or.inl ⟨_, rfl⟩)
      · simp only [h2, ↓reduceIte]; exact Or.inl ⟨_, rfl⟩
    | some desc =>
      by_cases h3 : (desc.kind != .localFile && desc.kind != .localDir) = true
      · simp only [h3, ↓reduceIte]; exact Or.inr (Or.inl ⟨_, rfl⟩)
      · simp only [h3, Bool.false_eq_true, ↓reduceIte]
        by_cases h4 : (!s.mem.canWrite (s.readReg64 Reg.x1) 128) = true
        · simp only [h4, ↓reduceIte]; exact Or.inl ⟨_, rfl⟩
        · simp only [h4, Bool.false_eq_true, ↓reduceIte]
          exact Or.inr (Or.inr ⟨_, _, rfl⟩)

private theorem oracleMono_execFstat : OracleMono execFstat := by
  intro s
  rcases execFstat_cases s with ⟨_, h⟩ | ⟨_, h⟩ | ⟨_, _, h⟩ <;>
    simp only [h] <;> exact ⟨rfl, Nat.le_refl _⟩

private theorem oracleMono_execPpoll : OracleMono execPpoll := by
  intro s; dsimp only [execPpoll]
  repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩)
  cases evalPpollEntries s.fs s.mem (s.readReg64 Reg.x0) (s.readReg32 Reg.x1).toNat 0 0 with
  | none => exact ⟨rfl, Nat.le_refl _⟩
  | some p =>
    rcases p with ⟨_, _⟩; try dsimp only
    repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩)

private theorem oracleMono_execMmap : OracleMono execMmap := by
  intro s; dsimp only [execMmap]
  repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩)
  cases sanitizeMmapAddr s.mem (s.oracle.mmap s.oracleIdx)
      (Arm64.pageAlignUp (s.readReg64 Reg.x1).toNat) with
  | none => exact ⟨rfl, Nat.le_refl _⟩
  | some _ =>
    try dsimp only
    repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩ | exact ⟨rfl, Nat.le_succ _⟩)

private theorem oracleMono_execMremap : OracleMono execMremap := by
  intro s; dsimp only [execMremap]
  repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩ | exact ⟨rfl, Nat.le_succ _⟩)
  cases sanitizeMmapAddr
      (s.mem.unmapNonFrozen (untaggedAddr (s.readReg64 Reg.x0))
        (Arm64.pageAlignUp (s.readReg64 Reg.x1).toNat))
      (s.oracle.mmap s.oracleIdx)
      (Arm64.pageAlignUp (s.readReg64 Reg.x2).toNat) with
  | none => exact ⟨rfl, Nat.le_succ _⟩
  | some _ =>
    try dsimp only
    repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩ | exact ⟨rfl, Nat.le_succ _⟩)

private theorem oracleMono_dispatch :
    ∀ (table : List (BitVec 64 × (State → State))),
      (∀ p ∈ table, OracleMono p.2) →
      OracleMono (Syscall.dispatch table)
  | [], _ => fun _ => ⟨rfl, Nat.le_refl _⟩
  | (nr, h) :: rest, hall => fun s => by
    unfold Syscall.dispatch List.find?
    cases nr == s.readReg64 Reg.x8
    · exact oracleMono_dispatch rest (fun p hp => hall p (List.mem_cons_of_mem _ hp)) s
    · exact hall (nr, h) (List.Mem.head _) s

private theorem oracleMono_nil :
    ∀ p ∈ ([] : List (BitVec 64 × (State → State))), OracleMono p.2 :=
  fun _ hp => nomatch hp

private theorem oracleMono_cons {nr : BitVec 64} {f : State → State}
    {rest : List (BitVec 64 × (State → State))}
    (hf : OracleMono f) (hrest : ∀ p ∈ rest, OracleMono p.2) :
    ∀ p ∈ (nr, f) :: rest, OracleMono p.2 := by
  intro p hp
  cases hp with
  | head => exact hf
  | tail _ hm => exact hrest p hm

private theorem oracleMono_append {t1 t2 : List (BitVec 64 × (State → State))}
    (h1 : ∀ p ∈ t1, OracleMono p.2) (h2 : ∀ p ∈ t2, OracleMono p.2) :
    ∀ p ∈ t1 ++ t2, OracleMono p.2 := by
  intro p hp
  rcases List.mem_append.mp hp with hp1 | hp2
  · exact h1 p hp1
  · exact h2 p hp2

private theorem oracleMono_stdioTable : ∀ p ∈ Syscall.stdioTable, OracleMono p.2 :=
  oracleMono_cons (oracleMono_execReadCommon false) <|
  oracleMono_cons oracleMono_execWrite <|
  oracleMono_cons (oracleMono_execRwvCommon (oracleMono_execReadCommon false) true) <|
  oracleMono_cons (oracleMono_execRwvCommon oracleMono_execWrite false) <|
  oracleMono_cons (fun _ => ⟨rfl, Nat.le_refl _⟩) <|
  oracleMono_cons (fun _ => ⟨rfl, Nat.le_refl _⟩) oracleMono_nil

private theorem oracleMono_fileIoOnlyTable : ∀ p ∈ Syscall.fileIoOnlyTable, OracleMono p.2 :=
  oracleMono_cons oracleMono_execFcntl <|
  oracleMono_cons oracleMono_execIoctl <|
  oracleMono_cons oracleMono_execOpenat <|
  oracleMono_cons oracleMono_execClose <|
  oracleMono_cons oracleMono_execLseek <|
  oracleMono_cons (oracleMono_execReadCommon true) <|
  oracleMono_cons oracleMono_execFstat oracleMono_nil

private theorem oracleMono_pollTable : ∀ p ∈ Syscall.pollTable, OracleMono p.2 :=
  oracleMono_cons oracleMono_execPpoll oracleMono_nil

private theorem oracleMono_allocTable : ∀ p ∈ Syscall.allocTable, OracleMono p.2 :=
  oracleMono_cons (fun s => by dsimp only [execBrk]; repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩)) <|
  oracleMono_cons (fun s => by dsimp only [execMunmap]; repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩)) <|
  oracleMono_cons oracleMono_execMremap <|
  oracleMono_cons oracleMono_execMmap <|
  oracleMono_cons (fun s => by dsimp only [execMprotect]; repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩)) <|
  oracleMono_cons (fun s => by dsimp only [execMadvise]; repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩))
    oracleMono_nil

private theorem oracleMono_signalsTable : ∀ p ∈ Syscall.signalsTable, OracleMono p.2 :=
  oracleMono_cons (fun s => by dsimp only [execTkill]; repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩)) <|
  oracleMono_cons (fun s => by dsimp only [execTgkill]; repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩)) <|
  oracleMono_cons (fun s => by dsimp only [execSigaltstack]; repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩)) <|
  oracleMono_cons (fun s => by dsimp only [execRtSigaction]; repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩)) <|
  oracleMono_cons (fun s => by dsimp only [execRtSigprocmask]; repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩))
    oracleMono_nil

private theorem oracleMono_timeTable : ∀ p ∈ Syscall.timeTable, OracleMono p.2 :=
  oracleMono_cons (fun s => by
    dsimp only [execClockGettime]
    repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩ | exact ⟨rfl, Nat.le_succ _⟩))
    oracleMono_nil

private theorem oracleMono_randomTable : ∀ p ∈ Syscall.randomTable, OracleMono p.2 :=
  oracleMono_cons (fun s => by
    dsimp only [execGetrandom]
    repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩ | exact ⟨rfl, Nat.le_succ _⟩))
    oracleMono_nil

private theorem oracleMono_miscTable : ∀ p ∈ Syscall.miscTable, OracleMono p.2 :=
  oracleMono_cons (fun _ => ⟨rfl, Nat.le_refl _⟩) <|
  oracleMono_cons (fun s => by dsimp only [execFutex]; repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩)) <|
  oracleMono_cons (fun s => by
    dsimp only [execSchedGetaffinity]
    repeat (first | apply oracleMono_ite | exact ⟨rfl, Nat.le_refl _⟩ | exact ⟨rfl, Nat.le_succ _⟩)) <|
  oracleMono_cons (fun _ => ⟨rfl, Nat.le_refl _⟩) <|
  oracleMono_cons (fun _ => ⟨rfl, Nat.le_refl _⟩) oracleMono_nil

private theorem oracleMono_standard : OracleMono Syscall.standard :=
  oracleMono_dispatch Syscall.standardTable
    (oracleMono_append
      (oracleMono_append
        (oracleMono_append
          (oracleMono_append
            (oracleMono_append
              (oracleMono_append
                (oracleMono_append oracleMono_stdioTable oracleMono_fileIoOnlyTable)
                oracleMono_pollTable)
              oracleMono_allocTable)
            oracleMono_signalsTable)
          oracleMono_timeTable)
        oracleMono_randomTable)
      oracleMono_miscTable)

/-- Every `Program.pureMem` instruction step preserves `State.oracle` and monotonically advances
    (or preserves) `State.oracleIdx`. -/
theorem evalInst_pureMem_oracle (inst : Instr) (s : State) :
    (Program.pureMem.evalInst inst s).oracle = s.oracle ∧
      s.oracleIdx ≤ (Program.pureMem.evalInst inst s).oracleIdx := by
  by_cases h : inst = .system false 0#16
  · subst h
    change (evalSvc Syscall.standard s).oracle = s.oracle ∧
      s.oracleIdx ≤ (evalSvc Syscall.standard s).oracleIdx
    exact oracleMono_standard s
  · rw [show Program.pureMem.evalInst inst s = execInstWithSvc noSyscalls inst s from
      execInstWithSvc_eq_noSyscalls_of_ne_svc_model (evalSvc Syscall.standard) inst h s]
    exact oracleMono_execInst_noSyscalls inst s

private structure VaOk (m : Memory) : Prop where
  ok : UserVaMapped m

private def VaMono (f : State → State) : Prop :=
  ∀ s, VaOk s.mem → VaOk (f s).mem

private theorem vaMono_ite {c : Prop} [inst : Decidable c] {a b : State}
    (ha : VaOk a.mem) (hb : VaOk b.mem) :
    VaOk (if c then a else b).mem := by
  cases inst
  · exact hb
  · exact ha

private theorem perm_write16 (m : Memory) (addr : BitVec 64) (val : BitVec 16) (a : BitVec 64) :
    (m.write16 addr val).perm a = m.perm a := by
  simp [Mem.write16]

private theorem perm_write32 (m : Memory) (addr : BitVec 64) (val : BitVec 32) (a : BitVec 64) :
    (m.write32 addr val).perm a = m.perm a := by
  simp [Mem.write32]

private theorem perm_write64 (m : Memory) (addr : BitVec 64) (val : BitVec 64) (a : BitVec 64) :
    (m.write64 addr val).perm a = m.perm a := by
  simp [Mem.write64]

private theorem perm_write128 (m : Memory) (addr : BitVec 64) (val : BitVec 128) (a : BitVec 64) :
    (m.write128 addr val).perm a = m.perm a := by
  simp [Mem.write128, perm_write64]

private theorem perm_writeSized (m : Memory) (sz : MemWidth) (addr : BitVec 64) (val : BitVec 64)
    (a : BitVec 64) :
    (m.writeSized sz addr val).perm a = m.perm a := by
  cases sz <;> simp [Mem.writeSized, perm_write16, perm_write32, perm_write64]

private theorem perm_writeSimdSized (m : Memory) (sz : SimdMemSize) (addr : BitVec 64)
    (val : BitVec 128) (a : BitVec 64) :
    (m.writeSimdSized sz addr val).perm a = m.perm a := by
  cases sz <;> simp [Mem.writeSimdSized, perm_write16, perm_write32, perm_write64, perm_write128]

private theorem perm_simdStoreRegs (sz : SimdMemSize) (rd : BitVec 5 → BitVec 128) :
    ∀ (k : Nat) (vt : BitVec 5) (ea : BitVec 64) (m : Memory) (a : BitVec 64),
      (simdStoreRegs sz rd k vt ea m).perm a = m.perm a
  | 0, _, _, _, _ => rfl
  | k + 1, vt, ea, m, a => by
    unfold simdStoreRegs
    rw [perm_simdStoreRegs sz rd k, perm_writeSimdSized]

private theorem vaOk_ite_fst {β : Type} {c : Prop} [inst : Decidable c] {a b : Memory × β}
    (ha : VaOk a.1) (hb : VaOk b.1) :
    VaOk (if c then a else b).1 := by
  cases inst
  · exact hb
  · exact ha

private theorem vaOk_write8 {m : Memory} {addr : BitVec 64} {val : BitVec 8}
    (hva : VaOk m) : VaOk (m.write8 addr val) :=
  ⟨fun a hm => hva.ok a (by rwa [perm_write8] at hm)⟩

private theorem vaOk_write16 {m : Memory} {addr : BitVec 64} {val : BitVec 16}
    (hva : VaOk m) : VaOk (m.write16 addr val) :=
  ⟨fun a hm => hva.ok a (by rwa [perm_write16] at hm)⟩

private theorem vaOk_write32 {m : Memory} {addr : BitVec 64} {val : BitVec 32}
    (hva : VaOk m) : VaOk (m.write32 addr val) :=
  ⟨fun a hm => hva.ok a (by rwa [perm_write32] at hm)⟩

private theorem vaOk_write64 {m : Memory} {addr : BitVec 64} {val : BitVec 64}
    (hva : VaOk m) : VaOk (m.write64 addr val) :=
  ⟨fun a hm => hva.ok a (by rwa [perm_write64] at hm)⟩

private theorem vaOk_writeBytes {m : Memory} {base : BitVec 64} {bs : List (BitVec 8)}
    (hva : VaOk m) : VaOk (m.writeBytes base bs) :=
  ⟨fun a hm => hva.ok a (by rwa [perm_writeBytes] at hm)⟩

private theorem vaOk_writeSized {m : Memory} {sz : MemWidth} {addr val : BitVec 64}
    (hva : VaOk m) : VaOk (m.writeSized sz addr val) :=
  ⟨fun a hm => hva.ok a (by rwa [perm_writeSized] at hm)⟩

private theorem vaOk_writeSimdSized {m : Memory} {sz : SimdMemSize} {addr : BitVec 64}
    {val : BitVec 128} (hva : VaOk m) : VaOk (m.writeSimdSized sz addr val) :=
  ⟨fun a hm => hva.ok a (by rwa [perm_writeSimdSized] at hm)⟩

private theorem vaOk_simdStoreRegs {sz : SimdMemSize} {rd : BitVec 5 → BitVec 128}
    {k : Nat} {vt : BitVec 5} {ea : BitVec 64} {m : Memory}
    (hva : VaOk m) : VaOk (simdStoreRegs sz rd k vt ea m) :=
  ⟨fun a hm => hva.ok a (by rwa [perm_simdStoreRegs] at hm)⟩

private theorem vaOk_zeroNonFrozen {m : Memory} {base : BitVec 64} {len : Nat}
    (hva : VaOk m) : VaOk (m.zeroNonFrozen base len) := ⟨by
  intro a hm; apply hva.ok a
  cases h : ((a - base).toNat < len && (m.perm a).mapped && !(m.perm a).frozen)
  · have hcells : (m.zeroNonFrozen base len).cells a = m.cells a := by
      unfold Mem.zeroNonFrozen; simp only [h, Bool.false_eq_true, ↓reduceIte]
    simpa [Mem.perm, hcells] using hm
  · simp only [Bool.and_eq_true] at h; exact h.1.2⟩

private theorem vaOk_madvFreeNonFrozen {m : Memory} {base : BitVec 64} {len : Nat}
    (hva : VaOk m) : VaOk (m.madvFreeNonFrozen base len) := ⟨by
  intro a hm; apply hva.ok a
  cases h : ((a - base).toNat < len && (m.perm a).mapped && !(m.perm a).frozen)
  · have hcells : (m.madvFreeNonFrozen base len).cells a = m.cells a := by
      unfold Mem.madvFreeNonFrozen; simp only [h, Bool.false_eq_true, ↓reduceIte]
    simpa [Mem.perm, hcells] using hm
  · simp only [Bool.and_eq_true] at h; exact h.1.2⟩

private theorem vaOk_setPermNonFrozen {m : Memory} {base : BitVec 64} {len : Nat} {p : Perm}
    (hva : VaOk m) : VaOk (m.setPermNonFrozen base len p) := ⟨by
  intro a hm; apply hva.ok a
  cases h : ((a - base).toNat < len && (m.perm a).mapped && !(m.perm a).frozen)
  · have hcells : (m.setPermNonFrozen base len p).cells a = m.cells a := by
      unfold Mem.setPermNonFrozen; simp only [h, Bool.false_eq_true, ↓reduceIte]
    simpa [Mem.perm, hcells] using hm
  · simp only [Bool.and_eq_true] at h; exact h.1.2⟩

private theorem vaOk_unmapNonFrozen {m : Memory} {base : BitVec 64} {len : Nat}
    (hva : VaOk m) : VaOk (m.unmapNonFrozen base len) := ⟨by
  intro a hm; apply hva.ok a
  cases h : ((a - base).toNat < len && !(m.perm a).frozen)
  · have hcells : (m.unmapNonFrozen base len).cells a = m.cells a := by
      unfold Mem.unmapNonFrozen; simp only [h, Bool.false_eq_true, ↓reduceIte]
    simpa [Mem.perm, hcells] using hm
  · have hcells : (m.unmapNonFrozen base len).cells a = none := by
      unfold Mem.unmapNonFrozen; simp only [h, ↓reduceIte]
    simp [Mem.perm, hcells] at hm⟩

private theorem va_lt_of_sub_lt {a base : BitVec 64} {len : Nat}
    (hlim : base.toNat + len ≤ USER_VA_LIMIT)
    (hsub : (a - base).toNat < len) :
    a.toNat < USER_VA_LIMIT := by
  have ha : base + (a - base) = a := by rw [BitVec.add_comm, BitVec.sub_add_cancel]
  have hlim_u64 : USER_VA_LIMIT < 2 ^ 64 := by decide
  have hsum_lt : base.toNat + (a - base).toNat < 2 ^ 64 := by omega
  have htoNat : (base + (a - base)).toNat = base.toNat + (a - base).toNat := by
    rw [BitVec.toNat_add, Nat.mod_eq_of_lt hsum_lt]
  rw [ha] at htoNat
  omega

private theorem vaOk_mapZero {m : Memory} {base : BitVec 64} {len : Nat}
    (hlim : base.toNat + len ≤ USER_VA_LIMIT)
    (hva : VaOk m) : VaOk (m.mapZero base len) := ⟨by
  intro a hm
  cases h : ((a - base).toNat < len && !(m.perm a).mapped)
  · have hcells : (m.mapZero base len).cells a = m.cells a := by
      unfold Mem.mapZero; simp only [h, Bool.false_eq_true, ↓reduceIte]
    exact hva.ok a (by simpa [Mem.perm, hcells] using hm)
  · simp only [Bool.and_eq_true, decide_eq_true_eq] at h
    exact va_lt_of_sub_lt hlim h.1⟩

private theorem vaOk_remapRw {m : Memory} {oldBase : BitVec 64} {oldSize : Nat}
    {newBase : BitVec 64} {newSize : Nat}
    (hlim : newBase.toNat + newSize ≤ USER_VA_LIMIT)
    (hva : VaOk m) : VaOk (m.remapRw oldBase oldSize newBase newSize) := ⟨by
  intro a hm
  by_cases hf : (m.perm a).frozen = true
  · have hmap : (m.perm a).mapped = true := by
      cases hp : m.perm a with
      | none => rw [hp] at hf; cases hf
      | some _ => rfl
    exact hva.ok a hmap
  · by_cases hnew : (a - newBase).toNat < newSize
    · exact va_lt_of_sub_lt hlim hnew
    · by_cases hold : (a - oldBase).toNat < oldSize
      · have hcells : (m.remapRw oldBase oldSize newBase newSize).cells a = none := by
          unfold Mem.remapRw; simp only [hf, hnew, hold, Bool.false_eq_true, ↓reduceIte]
        simp [Mem.perm, hcells] at hm
      · have hcells : (m.remapRw oldBase oldSize newBase newSize).cells a = m.cells a := by
          unfold Mem.remapRw; simp only [hf, hnew, hold, Bool.false_eq_true, ↓reduceIte]
        exact hva.ok a (by simpa [Mem.perm, hcells] using hm)⟩

private theorem findUnmappedAreaLoop_bound (m : Memory) (size : Nat) :
    ∀ (fuel addr : Nat) {base : BitVec 64},
      findUnmappedAreaLoop m size fuel addr = some base →
      base.toNat + size ≤ USER_VA_LIMIT
  | 0, _, _, h => nomatch h
  | fuel + 1, addr, base, h => by
    unfold findUnmappedAreaLoop at h
    by_cases hfit : addr + size ≤ USER_VA_LIMIT
    · simp only [hfit, decide_true, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at h
      cases hfind : findMappedByte m (BitVec.ofNat 64 addr) 0 size with
      | none =>
        rw [hfind] at h
        injection h with hbase; subst hbase
        have hlim_u64 : USER_VA_LIMIT < 2 ^ 64 := by decide
        rw [BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega)]
        exact hfit
      | some _ =>
        rw [hfind] at h
        exact findUnmappedAreaLoop_bound m size fuel _ h
    · simp [hfit] at h

private theorem sanitizeMmapAddr_bound {m : Memory} {cand : BitVec 64} {size : Nat}
    {base : BitVec 64} (h : sanitizeMmapAddr m cand size = some base) :
    base.toNat + size ≤ USER_VA_LIMIT := by
  unfold sanitizeMmapAddr at h
  split at h
  · nomatch h
  · split at h
    · rename_i _ hcand
      injection h with hbase; subst hbase
      simp only [Bool.and_eq_true, decide_eq_true_eq] at hcand
      omega
    · unfold findUnmappedArea at h
      split at h
      · nomatch h
      · exact findUnmappedAreaLoop_bound m size _ _ h

private theorem applySimdResult_vaMono (s : State) (rd : BitVec 5)
    (r : Except String (BitVec 128)) (hva : VaOk s.mem) :
    VaOk (applySimdResult s rd r).mem := by
  cases r <;> exact hva

private theorem applySimdSatResult_vaMono (s : State) (rd : BitVec 5)
    (r : Except String (BitVec 128)) (f : Option (BitVec 32)) (hva : VaOk s.mem) :
    VaOk (applySimdSatResult s rd r f).mem := by
  cases r <;> cases f <;> exact hva

private theorem simdLoadRegs_vaMono (sz : SimdMemSize) (m : Memory) :
    ∀ (k : Nat) (vt : BitVec 5) (ea : BitVec 64) (s : State),
      VaOk s.mem → VaOk (simdLoadRegs sz m k vt ea s).mem
  | 0, _, _, _, hva => hva
  | k + 1, vt, ea, _, hva => simdLoadRegs_vaMono sz m k (vt + 1#5) (ea + BitVec.ofNat 64 sz.bytes) _ hva

private theorem vaMono_execLdp (w : Width) (signed : Bool) (rt1 rt2 : Reg) (addr : AddrMode) :
    VaMono (execLdp w signed rt1 rt2 addr) := by
  intro s hva; dsimp only [execLdp]
  repeat (first | apply vaMono_ite | exact hva)
  cases (evalAddrMode s addr).2 with
  | none => exact hva
  | some p => rcases p with ⟨_, _⟩; exact hva

private theorem vaMono_execStp (w : Width) (rt1 rt2 : Reg) (addr : AddrMode) :
    VaMono (execStp w rt1 rt2 addr) := by
  intro s hva; dsimp only [execStp]
  repeat (first | apply vaMono_ite | exact hva | apply vaOk_writeSized)
  cases (evalAddrMode s addr).2 with
  | none => exact vaOk_writeSized (vaOk_writeSized hva)
  | some p => rcases p with ⟨_, _⟩; exact vaOk_writeSized (vaOk_writeSized hva)

private theorem vaMono_execInst_noSyscalls (inst : Instr) :
    VaMono (execInstWithSvc noSyscalls inst) := by
  intro s hva
  cases inst with
  | addSubImm w op rd rn imm12 shift12 =>
    dsimp only [execInstWithSvc, execAddSubImm]
    cases (evalAddSub w op (s.readReg w rn) _ none).2 <;> exact hva
  | addSubExt w op rd rn rm ext amount =>
    dsimp only [execInstWithSvc, execAddSubExt]
    cases (evalAddSub w op (s.readReg w rn) _ none).2 <;> exact hva
  | addSubShift w op rd rn rm shift amount =>
    dsimp only [execInstWithSvc, execAddSubShift]
    cases (evalAddSub w op (s.readReg w rn) _ none).2 <;> exact hva
  | addSubCarry w op rd rn rm =>
    dsimp only [execInstWithSvc, execAddSubCarry]
    cases (evalAddSub w op (s.readReg w rn) (s.readReg w rm) (some s.pstate.c)).2 <;> exact hva
  | logicalImm w op rd rn mask =>
    dsimp only [execInstWithSvc, execLogicalImm]
    cases (evalLogical w op (s.readReg w rn) mask s.pstate).2 <;> exact hva
  | logicalShift w op rd rn rm shift amount =>
    dsimp only [execInstWithSvc, execLogicalShift]
    cases (evalLogical w op (s.readReg w rn) _ s.pstate).2 <;> exact hva
  | condCompareReg w isSub rn rm nzcv cond =>
    dsimp only [execInstWithSvc, execCondCompare]
    refine vaMono_ite ?_ hva
    cases (evalAddSub w _ (s.readReg w rn) _ none).2 <;> exact hva
  | condCompareImm w isSub rn imm5 nzcv cond =>
    dsimp only [execInstWithSvc, execCondCompare]
    refine vaMono_ite ?_ hva
    cases (evalAddSub w _ (s.readReg w rn) _ none).2 <;> exact hva
  | ldr w sz signed rt addr =>
    dsimp only [execInstWithSvc, execLdr]
    repeat (first | apply vaMono_ite | exact hva)
    cases (evalAddrMode s addr).2 with
    | none => exact hva
    | some p => rcases p with ⟨_, _⟩; exact hva
  | str sz rt addr =>
    dsimp only [execInstWithSvc, execStr]
    repeat (first | apply vaMono_ite | exact hva | apply vaOk_writeSized)
    cases (evalAddrMode s addr).2 with
    | none => exact vaOk_writeSized hva
    | some p => rcases p with ⟨_, _⟩; exact vaOk_writeSized hva
  | ldp w signed rt1 rt2 addr => exact vaMono_execLdp w signed rt1 rt2 addr s hva
  | stp w rt1 rt2 addr => exact vaMono_execStp w rt1 rt2 addr s hva
  | ldnp sz rn rt rt2 offset => exact vaMono_execLdp _ false rt rt2 (.Offset rn offset) s hva
  | stnp sz rn rt rt2 offset => exact vaMono_execStp _ rt rt2 (.Offset rn offset) s hva
  | ldpSimd sz vt1 vt2 addr =>
    simp only [execInstWithSvc]
    repeat (first | apply vaMono_ite | exact hva)
    cases (evalAddrMode s addr).2 with
    | none => exact hva
    | some p => rcases p with ⟨_, _⟩; exact hva
  | stpSimd sz vt1 vt2 addr =>
    simp only [execInstWithSvc]
    repeat (first | apply vaMono_ite | exact hva | apply vaOk_writeSimdSized)
    cases (evalAddrMode s addr).2 with
    | none => exact vaOk_writeSimdSized (vaOk_writeSimdSized hva)
    | some p => rcases p with ⟨_, _⟩; exact vaOk_writeSimdSized (vaOk_writeSimdSized hva)
  | ldrSimd sz vt addr =>
    simp only [execInstWithSvc]
    repeat (first | apply vaMono_ite | exact hva)
    cases (evalAddrMode s addr).2 with
    | none => exact hva
    | some p => rcases p with ⟨_, _⟩; exact hva
  | strSimd sz vt addr =>
    simp only [execInstWithSvc]
    repeat (first | apply vaMono_ite | exact hva | apply vaOk_writeSimdSized)
    cases (evalAddrMode s addr).2 with
    | none => exact vaOk_writeSimdSized hva
    | some p => rcases p with ⟨_, _⟩; exact vaOk_writeSimdSized hva
  | cas sz _ _ rs rn rt =>
    simp only [execInstWithSvc]
    repeat (first | apply vaMono_ite | exact hva | apply vaOk_writeSized)
  | casp sz _ _ rs rs2 rn rt rt2 =>
    simp only [execInstWithSvc]
    repeat (first | apply vaMono_ite | exact hva | apply vaOk_writeSized)
  | simdLdSt1Multi isLoad q _ nregs rn postIdx rm vt =>
    simp only [execInstWithSvc]
    apply vaMono_ite; · exact hva
    cases isLoad
    · simp only [Bool.false_eq_true, ↓reduceIte]
      apply vaMono_ite; · exact hva
      cases postIdx <;> exact vaOk_simdStoreRegs hva
    · simp only [↓reduceIte]
      apply vaMono_ite; · exact hva
      cases postIdx <;> exact simdLoadRegs_vaMono _ s.mem nregs vt (s.readReg64 rn) s hva
  | simdLdStMulti isLoad q size selem rn postIdx rm vt =>
    simp only [execInstWithSvc]
    apply vaMono_ite; · exact hva
    apply vaMono_ite; · exact hva
    cases isLoad
    · simp only [Bool.false_eq_true, ↓reduceIte]
      apply vaMono_ite; · exact hva
      cases postIdx <;> exact vaOk_simdStoreRegs hva
    · simp only [↓reduceIte]
      apply vaMono_ite; · exact hva
      by_cases h3 : selem >= 3 <;> simp only [h3, ↓reduceIte] <;>
        by_cases h4 : selem >= 4 <;> simp only [h4, ↓reduceIte] <;>
        (cases postIdx <;> exact hva)
  | simdThreeSame q u size rm opcode rn rd =>
    simp only [execInstWithSvc]
    apply vaMono_ite
    · rcases u with _ | _ <;> rcases size with ⟨⟨_ | _ | _ | _ | _, hlt⟩⟩ <;>
        first | exact hva | exact applySimdSatResult_vaMono s rd _ _ hva | omega
    · repeat (first | apply vaMono_ite | exact hva | exact applySimdSatResult_vaMono s rd _ _ hva)
  | _ =>
    simp only [execInstWithSvc]
    try dsimp only [noSyscalls, execLdrLit, execMoveWide, execBitfield,
      execCondSelect, execDataProc1, execDataProc2, execDataProc3]
    repeat (first
      | apply vaMono_ite
      | exact hva
      | apply vaOk_ite_fst
      | apply vaOk_write8
      | apply vaOk_write16
      | apply vaOk_write32
      | apply vaOk_write64
      | apply vaOk_writeSized
      | apply vaOk_writeSimdSized
      | apply vaOk_simdStoreRegs
      | exact applySimdResult_vaMono s _ _ hva
      | exact applySimdSatResult_vaMono s _ _ _ hva)

private theorem applyOpenVerdict_vaMono (s : State) (v : OpenVerdict)
    (hva : VaOk s.mem) : VaOk (applyOpenVerdict s v).mem := by
  cases v with
  | opened _ _ ch => cases ch <;> exact hva
  | errno _ => exact hva
  | trap _ => exact hva

private theorem readIovecs_error_vaMono (s : State) (hva : VaOk s.mem) :
    ∀ (k : Nat) (vec : BitVec 64),
      ∀ e, readIovecs s vec k = .error e → VaOk e.mem
  | 0, _, _, h => nomatch h
  | k + 1, vec, e, h => by
    unfold readIovecs at h
    try dsimp only at h
    cases h1 : !s.mem.allPerm (·.r) vec 16
    · rw [h1] at h; simp only [Bool.false_eq_true, ↓reduceIte] at h
      cases h2 : !s.mem.canRead vec 16
      · rw [h2] at h; simp only [Bool.false_eq_true, ↓reduceIte] at h
        cases h3 : (s.mem.read64 (vec + 8#64)).slt 0#64
        · rw [h3] at h; simp only [Bool.false_eq_true, ↓reduceIte] at h
          cases hr : readIovecs s (vec + 16#64) k with
          | ok _ => rw [hr] at h; cases h
          | error e' =>
            rw [hr] at h; injection h with he; subst he
            exact readIovecs_error_vaMono s hva k (vec + 16#64) e' hr
        · rw [h3] at h; simp only [↓reduceIte] at h; injection h with he; subst he
          exact hva
      · rw [h2] at h; simp only [↓reduceIte] at h; injection h with he; subst he
        exact hva
    · rw [h1] at h; simp only [↓reduceIte] at h; injection h with he; subst he
      exact hva

private theorem execIovLoop_vaMono {step : State → State} (hstep : VaMono step)
    (s0 : State) :
    ∀ (segs : List (BitVec 64 × BitVec 64)) (s : State) (acc : Nat),
      VaOk s.mem → VaOk (execIovLoop step s0 s acc segs).mem
  | [], _, _, hva => hva
  | (base, len) :: rest, s, acc, hva => by
    unfold execIovLoop
    dsimp only
    let q := (({ s with regs := s0.regs, pc := s0.pc }.writeReg64 Reg.x1 base).writeReg64 Reg.x2 len)
    have hq : VaOk (step q).mem := hstep q hva
    generalize step q = s' at hq ⊢
    cases s'.status
    · dsimp only
      cases (s'.readReg64 Reg.x0).slt 0#64
      · simp only [Bool.false_eq_true, ↓reduceIte]
        exact vaMono_ite hq (execIovLoop_vaMono hstep s0 rest s' _ hq)
      · simp only [↓reduceIte]
        exact vaMono_ite hq hq
    all_goals exact hq

private theorem evalPpollEntries_vaOk (fs : FsState) (ufds : BitVec 64) :
    ∀ (rem idx count : Nat) (m m' : Memory) (c' : Nat),
      VaOk m → evalPpollEntries fs m ufds rem idx count = some (m', c') → VaOk m'
  | 0, _, _, _, _, _, hva, h => by injection h with hp; injection hp with hm _; exact hm ▸ hva
  | rem + 1, idx, count, m, m', c', hva, h => by
    unfold evalPpollEntries at h
    dsimp only at h
    split at h
    · cases h
    · cases hfd : fs.fds ((m.read32 (ufds + BitVec.ofNat 64 (idx * 8))).zeroExtend 64) with
      | none =>
        rw [hfd] at h
        exact evalPpollEntries_vaOk fs ufds rem (idx + 1) (count + 1) _ m' c' (vaOk_write16 hva) h
      | some desc =>
        rw [hfd] at h; dsimp only at h
        split at h
        · exact evalPpollEntries_vaOk fs ufds rem (idx + 1) count _ m' c' (vaOk_write16 hva) h
        · cases h

private theorem vaMono_execReadCommon (b : Bool) :
    VaMono (fun s => execReadCommon s b) := by
  intro s hva; dsimp only [execReadCommon]
  apply vaMono_ite; · exact hva
  apply vaMono_ite; · exact hva
  cases s.fs.fds ((s.readReg32 Reg.x0).zeroExtend 64) with
  | none => exact vaMono_ite hva hva
  | some _ =>
    try dsimp only
    repeat (first | apply vaMono_ite | exact hva | apply vaOk_writeBytes)

private theorem vaMono_execWrite : VaMono execWrite := by
  intro s hva; dsimp only [execWrite]
  apply vaMono_ite; · exact hva
  apply vaMono_ite
  · repeat (first | apply vaMono_ite | exact hva)
  · cases s.fs.fds ((s.readReg32 Reg.x0).zeroExtend 64) with
    | none => exact vaMono_ite hva hva
    | some _ =>
      try dsimp only
      repeat (first | apply vaMono_ite | exact hva)

private theorem vaMono_execRwvCommon {step : State → State} (hstep : VaMono step)
    (isRead : Bool) : VaMono (execRwvCommon step isRead) := by
  intro s hva; unfold execRwvCommon; dsimp only
  generalize step ((s.writeReg64 Reg.x1 0#64).writeReg64 Reg.x2 0#64) = probe
  cases probe.status
  · dsimp only
    repeat (first | apply vaMono_ite | exact hva)
    cases hr : readIovecs s (s.readReg64 Reg.x1) (s.readReg32 Reg.x2).toNat with
    | error e => exact readIovecs_error_vaMono s hva _ _ e hr
    | ok segs =>
      dsimp only
      repeat (first | apply vaMono_ite | exact hva)
      exact execIovLoop_vaMono hstep s segs s 0 hva
  all_goals exact hva

private theorem vaMono_execLseek : VaMono execLseek := by
  intro s hva; unfold execLseek; dsimp only
  apply vaMono_ite; · exact hva
  cases s.fs.fds ((s.readReg32 Reg.x0).zeroExtend 64) with
  | none => exact vaMono_ite hva hva
  | some desc =>
    dsimp only
    apply vaMono_ite; · exact hva
    apply vaMono_ite
    · exact vaMono_ite hva hva
    · split <;> repeat (first | apply vaMono_ite | exact hva)

private theorem vaMono_execFcntl : VaMono execFcntl := by
  intro s hva; dsimp only [execFcntl]
  apply vaMono_ite; · exact hva
  cases s.fs.fds ((s.readReg32 Reg.x0).zeroExtend 64) with
  | none => exact vaMono_ite hva hva
  | some _ =>
    try dsimp only
    repeat (first | apply vaMono_ite | exact hva)

private theorem vaMono_execIoctl : VaMono execIoctl := by
  intro s hva; dsimp only [execIoctl]
  apply vaMono_ite; · exact hva
  cases s.fs.fds ((s.readReg32 Reg.x0).zeroExtend 64) with
  | none => exact vaMono_ite hva hva
  | some desc =>
    try dsimp only
    cases desc.kind <;> repeat (first | apply vaMono_ite | exact hva | apply vaOk_writeBytes)

private theorem vaMono_execOpenat : VaMono execOpenat := by
  intro s hva; unfold execOpenat; dsimp only
  cases checkOpenFlags (s.readReg32 Reg.x2) with
  | some v => exact applyOpenVerdict_vaMono s v hva
  | none =>
    cases readCString s.mem (s.readReg64 Reg.x1) with
    | trap _ => exact hva
    | errno _ => cases s.fs.allocFd <;> exact hva
    | ok _ => exact applyOpenVerdict_vaMono s _ hva

private theorem vaMono_execClose : VaMono execClose := by
  intro s hva; dsimp only [execClose]
  apply vaMono_ite; · exact hva
  cases s.fs.fds ((s.readReg32 Reg.x0).zeroExtend 64) with
  | none => exact vaMono_ite hva hva
  | some desc =>
    try dsimp only
    cases desc.kind <;> exact hva

private theorem vaMono_execFstat : VaMono execFstat := by
  intro s hva
  rcases execFstat_cases s with ⟨_, h⟩ | ⟨_, h⟩ | ⟨_, _, h⟩
  · rw [h]; exact hva
  · rw [h]; exact hva
  · rw [h]; exact vaOk_writeBytes hva

private theorem vaMono_execPpoll : VaMono execPpoll := by
  intro s hva; dsimp only [execPpoll]
  repeat (first | apply vaMono_ite | exact hva)
  cases hp : evalPpollEntries s.fs s.mem (s.readReg64 Reg.x0) (s.readReg32 Reg.x1).toNat 0 0 with
  | none => exact hva
  | some p =>
    rcases p with ⟨m', c'⟩; try dsimp only
    have hm' := evalPpollEntries_vaOk s.fs (s.readReg64 Reg.x0)
      (s.readReg32 Reg.x1).toNat 0 0 s.mem m' c' hva hp
    repeat (first | apply vaMono_ite | exact hva | exact hm')

private theorem vaMono_execBrk : VaMono execBrk := by
  intro s hva; unfold execBrk; dsimp only
  apply vaMono_ite; · exact hva
  apply vaMono_ite; · exact hva
  by_cases hlt : Arm64.pageAlignUp (s.readReg64 Reg.x0).toNat < Arm64.pageAlignUp s.brk.toNat
  · simp only [hlt, ↓reduceIte]
    repeat (first | apply vaMono_ite | exact hva | apply vaOk_unmapNonFrozen)
  · simp only [hlt, ↓reduceIte]
    by_cases hlim_nat : Arm64.pageAlignUp (s.readReg64 Reg.x0).toNat + BRK_GUARD_GAP ≤ USER_VA_LIMIT
    · have hlim : (BitVec.ofNat 64 (Arm64.pageAlignUp s.brk.toNat)).toNat +
          (Arm64.pageAlignUp (s.readReg64 Reg.x0).toNat - Arm64.pageAlignUp s.brk.toNat) ≤ USER_VA_LIMIT := by
        have hu64 : USER_VA_LIMIT < 2 ^ 64 := by decide
        have hold_lt : Arm64.pageAlignUp s.brk.toNat < 2 ^ 64 := by omega
        rw [BitVec.toNat_ofNat, Nat.mod_eq_of_lt hold_lt]
        omega
      repeat (first | apply vaMono_ite | exact hva | exact vaOk_mapZero hlim hva)
    · simp only [hlim_nat, decide_false, Bool.not_false, Bool.true_or, ↓reduceIte]
      exact hva

private theorem vaMono_execMmap : VaMono execMmap := by
  intro s hva; unfold execMmap; dsimp only
  apply vaMono_ite; · exact hva
  apply vaMono_ite; · exact hva
  apply vaMono_ite
  · by_cases hlim : (s.readReg64 Reg.x0).toNat + Arm64.pageAlignUp (s.readReg64 Reg.x1).toNat ≤ 2 ^ 48
    · have hlim' : (s.readReg64 Reg.x0).toNat +
          Arm64.pageAlignUp (s.readReg64 Reg.x1).toNat ≤ USER_VA_LIMIT := hlim
      repeat (first
        | apply vaMono_ite
        | exact hva
        | apply vaOk_setPermNonFrozen
        | exact vaOk_mapZero hlim' (vaOk_unmapNonFrozen hva))
    · simp only [hlim, decide_false, Bool.not_false, Bool.or_true, ↓reduceIte]
      exact hva
  · cases hsan : sanitizeMmapAddr s.mem (s.oracle.mmap s.oracleIdx)
        (Arm64.pageAlignUp (s.readReg64 Reg.x1).toNat) with
    | none => exact hva
    | some base =>
      dsimp only
      have hlim := sanitizeMmapAddr_bound hsan
      repeat (first
        | apply vaMono_ite
        | exact hva
        | apply vaOk_setPermNonFrozen
        | exact vaOk_mapZero hlim hva)

private theorem vaMono_execMremap : VaMono execMremap := by
  intro s hva; unfold execMremap; dsimp only
  apply vaMono_ite; · exact hva
  apply vaMono_ite; · exact hva
  apply vaMono_ite; · exact hva
  apply vaMono_ite; · exact hva
  by_cases hold_lim : (untaggedAddr (s.readReg64 Reg.x0)).toNat +
      Arm64.pageAlignUp (s.readReg64 Reg.x1).toNat ≤ USER_VA_LIMIT
  · simp only [hold_lim, decide_true, Bool.not_true, Bool.false_eq_true, ↓reduceIte]
    apply vaMono_ite; · exact hva
    apply vaMono_ite; · exact hva
    apply vaMono_ite; · exact hva
    apply vaMono_ite; · exact hva
    apply vaMono_ite; · exact hva
    apply vaMono_ite
    · by_cases hle : Arm64.pageAlignUp (s.readReg64 Reg.x2).toNat ≤
          Arm64.pageAlignUp (s.readReg64 Reg.x1).toNat
      · simp only [hle, decide_true, ↓reduceIte]
        exact vaOk_remapRw (by omega) hva
      · simp only [hle, decide_false, Bool.false_eq_true, ↓reduceIte]
        by_cases hnew_lim : (untaggedAddr (s.readReg64 Reg.x0)).toNat +
            Arm64.pageAlignUp (s.readReg64 Reg.x2).toNat ≤ USER_VA_LIMIT
        · repeat (first | apply vaMono_ite | exact hva | exact vaOk_remapRw hnew_lim hva)
        · simp only [hnew_lim, decide_false, Bool.not_false, Bool.true_or, ↓reduceIte]
          exact hva
    · cases hsan : sanitizeMmapAddr
          (s.mem.unmapNonFrozen (untaggedAddr (s.readReg64 Reg.x0))
            (Arm64.pageAlignUp (s.readReg64 Reg.x1).toNat))
          (s.oracle.mmap s.oracleIdx)
          (Arm64.pageAlignUp (s.readReg64 Reg.x2).toNat) with
      | none => exact hva
      | some newBase =>
        dsimp only
        have hlim := sanitizeMmapAddr_bound hsan
        repeat (first | apply vaMono_ite | exact hva | exact vaOk_remapRw hlim hva)
  · simp only [hold_lim, decide_false, Bool.not_false, ↓reduceIte]
    repeat (first | apply vaMono_ite | exact hva)

private theorem vaMono_dispatch :
    ∀ (table : List (BitVec 64 × (State → State))),
      (∀ p ∈ table, VaMono p.2) →
      VaMono (Syscall.dispatch table)
  | [], _ => fun _ hva => hva
  | (nr, h) :: rest, hall => fun s hva => by
    unfold Syscall.dispatch List.find?
    cases nr == s.readReg64 Reg.x8
    · exact vaMono_dispatch rest (fun p hp => hall p (List.mem_cons_of_mem _ hp)) s hva
    · exact hall (nr, h) (List.Mem.head _) s hva

private theorem vaMono_standard : VaMono Syscall.standard := by
  apply vaMono_dispatch Syscall.standardTable
  intro p hp
  simp only [Syscall.standardTable, Syscall.stdioTable, Syscall.fileIoOnlyTable,
    Syscall.pollTable, Syscall.allocTable, Syscall.signalsTable, Syscall.timeTable,
    Syscall.randomTable, Syscall.miscTable, List.mem_append, List.mem_cons,
    List.not_mem_nil, or_false] at hp
  rcases hp with (((((((hp | hp) | hp) | hp) | hp) | hp) | hp) | hp)
  · rcases hp with rfl | rfl | rfl | rfl | rfl | rfl
    · exact vaMono_execReadCommon false
    · exact vaMono_execWrite
    · exact vaMono_execRwvCommon (vaMono_execReadCommon false) true
    · exact vaMono_execRwvCommon vaMono_execWrite false
    · exact fun _ hva => hva
    · exact fun _ hva => hva
  · rcases hp with rfl | rfl | rfl | rfl | rfl | rfl | rfl
    · exact vaMono_execFcntl
    · exact vaMono_execIoctl
    · exact vaMono_execOpenat
    · exact vaMono_execClose
    · exact vaMono_execLseek
    · exact vaMono_execReadCommon true
    · exact vaMono_execFstat
  · rcases hp with rfl
    exact vaMono_execPpoll
  · rcases hp with rfl | rfl | rfl | rfl | rfl | rfl
    · exact vaMono_execBrk
    · intro s hva; dsimp only [execMunmap]
      repeat (first | apply vaMono_ite | exact hva | apply vaOk_unmapNonFrozen)
    · exact vaMono_execMremap
    · exact vaMono_execMmap
    · intro s hva; dsimp only [execMprotect]
      repeat (first | apply vaMono_ite | exact hva | apply vaOk_setPermNonFrozen)
    · intro s hva; dsimp only [execMadvise]
      repeat (first | apply vaMono_ite | exact hva | apply vaOk_zeroNonFrozen | apply vaOk_madvFreeNonFrozen)
  · rcases hp with rfl | rfl | rfl | rfl | rfl
    · intro s hva; dsimp only [execTkill]; repeat (first | apply vaMono_ite | exact hva)
    · intro s hva; dsimp only [execTgkill]; repeat (first | apply vaMono_ite | exact hva)
    · intro s hva; dsimp only [execSigaltstack]
      repeat (first | apply vaMono_ite | exact hva | apply vaOk_writeBytes)
    · intro s hva; dsimp only [execRtSigaction]
      repeat (first | apply vaMono_ite | exact hva | apply vaOk_writeBytes)
    · intro s hva; dsimp only [execRtSigprocmask]
      repeat (first | apply vaMono_ite | exact hva | apply vaOk_writeBytes)
  · rcases hp with rfl
    intro s hva; dsimp only [execClockGettime]
    repeat (first | apply vaMono_ite | exact hva | apply vaOk_writeBytes)
  · rcases hp with rfl
    intro s hva; dsimp only [execGetrandom]
    repeat (first | apply vaMono_ite | exact hva | apply vaOk_writeBytes)
  · rcases hp with rfl | rfl | rfl | rfl | rfl
    · exact fun _ hva => hva
    · intro s hva; dsimp only [execFutex]; repeat (first | apply vaMono_ite | exact hva)
    · intro s hva; dsimp only [execSchedGetaffinity]
      repeat (first | apply vaMono_ite | exact hva | apply vaOk_writeBytes)
    · exact fun _ hva => hva
    · exact fun _ hva => hva

private theorem vaMono_evalSvc {svc : State → State} (hsvc : VaMono svc) :
    VaMono (evalSvc svc) := by
  intro s hva
  refine ⟨fun a hm => ?_⟩
  by_cases hf : (s.mem.perm a).frozen = true
  · have hmap : (s.mem.perm a).mapped = true := by
      cases hp : s.mem.perm a with
      | none => rw [hp] at hf; cases hf
      | some _ => rfl
    exact hva.ok a hmap
  · have hcells : ((evalSvc svc s).mem).cells a = ((svc s).mem).cells a := by
      unfold evalSvc; simp only [hf, Bool.false_eq_true, ↓reduceIte]
    exact (hsvc s hva).ok a (by simpa [Mem.perm, hcells] using hm)

/-- Every `Program.pureMem` instruction step preserves `UserVaMapped`. -/
theorem evalInst_pureMem_userVaMapped (inst : Instr) {s : State}
    (hva : UserVaMapped s.mem) :
    UserVaMapped (Program.pureMem.evalInst inst s).mem := by
  by_cases h : inst = .system false 0#16
  · subst h
    change UserVaMapped (evalSvc Syscall.standard s).mem
    exact (vaMono_evalSvc vaMono_standard s ⟨hva⟩).ok
  · rw [show Program.pureMem.evalInst inst s = execInstWithSvc noSyscalls inst s from
      execInstWithSvc_eq_noSyscalls_of_ne_svc_model (evalSvc Syscall.standard) inst h s]
    exact (vaMono_execInst_noSyscalls inst s ⟨hva⟩).ok

private def SigEq (f : State → State) : Prop :=
  ∀ s, (f s).sigMask = s.sigMask ∧ (f s).sigPending = s.sigPending

private theorem sigEq_ite {c : Prop} [inst : Decidable c] {a b s : State}
    (ha : a.sigMask = s.sigMask ∧ a.sigPending = s.sigPending)
    (hb : b.sigMask = s.sigMask ∧ b.sigPending = s.sigPending) :
    (if c then a else b).sigMask = s.sigMask ∧ (if c then a else b).sigPending = s.sigPending := by
  cases inst
  · exact hb
  · exact ha

private theorem applySimdResult_sigEq (s : State) (rd : BitVec 5)
    (r : Except String (BitVec 128)) :
    (applySimdResult s rd r).sigMask = s.sigMask ∧
      (applySimdResult s rd r).sigPending = s.sigPending := by
  cases r <;> exact ⟨rfl, rfl⟩

private theorem applySimdSatResult_sigEq (s : State) (rd : BitVec 5)
    (r : Except String (BitVec 128)) (f : Option (BitVec 32)) :
    (applySimdSatResult s rd r f).sigMask = s.sigMask ∧
      (applySimdSatResult s rd r f).sigPending = s.sigPending := by
  cases r <;> cases f <;> exact ⟨rfl, rfl⟩

private theorem simdLoadRegs_sigEq (sz : SimdMemSize) (m : Memory) :
    ∀ (k : Nat) (vt : BitVec 5) (ea : BitVec 64) (s : State),
      (simdLoadRegs sz m k vt ea s).sigMask = s.sigMask ∧
      (simdLoadRegs sz m k vt ea s).sigPending = s.sigPending
  | 0, _, _, _ => ⟨rfl, rfl⟩
  | k + 1, vt, ea, _ => simdLoadRegs_sigEq sz m k (vt + 1#5) (ea + BitVec.ofNat 64 sz.bytes) _

private theorem applyOpenVerdict_sigEq (s : State) (v : OpenVerdict) :
    (applyOpenVerdict s v).sigMask = s.sigMask ∧
      (applyOpenVerdict s v).sigPending = s.sigPending := by
  cases v with
  | opened _ _ ch => cases ch <;> exact ⟨rfl, rfl⟩
  | errno _ => exact ⟨rfl, rfl⟩
  | trap _ => exact ⟨rfl, rfl⟩

private theorem readIovecs_error_sigEq (s : State) :
    ∀ (k : Nat) (vec : BitVec 64),
      ∀ e, readIovecs s vec k = .error e → e.sigMask = s.sigMask ∧ e.sigPending = s.sigPending
  | 0, _, _, h => nomatch h
  | k + 1, vec, e, h => by
    unfold readIovecs at h
    try dsimp only at h
    cases h1 : !s.mem.allPerm (·.r) vec 16
    · rw [h1] at h; simp only [Bool.false_eq_true, ↓reduceIte] at h
      cases h2 : !s.mem.canRead vec 16
      · rw [h2] at h; simp only [Bool.false_eq_true, ↓reduceIte] at h
        cases h3 : (s.mem.read64 (vec + 8#64)).slt 0#64
        · rw [h3] at h; simp only [Bool.false_eq_true, ↓reduceIte] at h
          cases hr : readIovecs s (vec + 16#64) k with
          | ok _ => rw [hr] at h; cases h
          | error e' =>
            rw [hr] at h; injection h with he; subst he
            exact readIovecs_error_sigEq s k (vec + 16#64) e' hr
        · rw [h3] at h; simp only [↓reduceIte] at h; injection h with he; subst he
          exact ⟨rfl, rfl⟩
      · rw [h2] at h; simp only [↓reduceIte] at h; injection h with he; subst he
        exact ⟨rfl, rfl⟩
    · rw [h1] at h; simp only [↓reduceIte] at h; injection h with he; subst he
      exact ⟨rfl, rfl⟩

private theorem execIovLoop_sigEq {step : State → State} (hstep : SigEq step)
    (s0 : State) :
    ∀ (segs : List (BitVec 64 × BitVec 64)) (s : State) (acc : Nat),
      (execIovLoop step s0 s acc segs).sigMask = s.sigMask ∧
        (execIovLoop step s0 s acc segs).sigPending = s.sigPending
  | [], _, _ => ⟨rfl, rfl⟩
  | (base, len) :: rest, s, acc => by
    unfold execIovLoop
    dsimp only
    let q := (({ s with regs := s0.regs, pc := s0.pc }.writeReg64 Reg.x1 base).writeReg64 Reg.x2 len)
    have hq : (step q).sigMask = s.sigMask ∧ (step q).sigPending = s.sigPending := by
      have hsq : q.sigMask = s.sigMask ∧ q.sigPending = s.sigPending := ⟨rfl, rfl⟩
      obtain ⟨hm, hp⟩ := hstep q
      exact ⟨hm.trans hsq.1, hp.trans hsq.2⟩
    generalize step q = s' at hq ⊢
    cases s'.status
    · dsimp only
      cases (s'.readReg64 Reg.x0).slt 0#64
      · simp only [Bool.false_eq_true, ↓reduceIte]
        refine sigEq_ite ⟨hq.1, hq.2⟩ ?_
        obtain ⟨hm2, hp2⟩ := execIovLoop_sigEq hstep s0 rest s' _
        exact ⟨hm2.trans hq.1, hp2.trans hq.2⟩
      · simp only [↓reduceIte]
        exact sigEq_ite ⟨hq.1, hq.2⟩ ⟨hq.1, hq.2⟩
    all_goals exact hq

private theorem sigEq_execInst_noSyscalls (inst : Instr) :
    SigEq (execInstWithSvc noSyscalls inst) := by
  intro s
  cases inst with
  | addSubImm w op rd rn imm12 shift12 =>
    dsimp only [execInstWithSvc, execAddSubImm]
    cases (evalAddSub w op (s.readReg w rn) _ none).2 <;> exact ⟨rfl, rfl⟩
  | addSubExt w op rd rn rm ext amount =>
    dsimp only [execInstWithSvc, execAddSubExt]
    cases (evalAddSub w op (s.readReg w rn) _ none).2 <;> exact ⟨rfl, rfl⟩
  | addSubShift w op rd rn rm shift amount =>
    dsimp only [execInstWithSvc, execAddSubShift]
    cases (evalAddSub w op (s.readReg w rn) _ none).2 <;> exact ⟨rfl, rfl⟩
  | addSubCarry w op rd rn rm =>
    dsimp only [execInstWithSvc, execAddSubCarry]
    cases (evalAddSub w op (s.readReg w rn) (s.readReg w rm) (some s.pstate.c)).2 <;>
      exact ⟨rfl, rfl⟩
  | logicalImm w op rd rn mask =>
    dsimp only [execInstWithSvc, execLogicalImm]
    cases (evalLogical w op (s.readReg w rn) mask s.pstate).2 <;> exact ⟨rfl, rfl⟩
  | logicalShift w op rd rn rm shift amount =>
    dsimp only [execInstWithSvc, execLogicalShift]
    cases (evalLogical w op (s.readReg w rn) _ s.pstate).2 <;> exact ⟨rfl, rfl⟩
  | condCompareReg w isSub rn rm nzcv cond =>
    dsimp only [execInstWithSvc, execCondCompare]
    refine sigEq_ite ?_ ⟨rfl, rfl⟩
    cases (evalAddSub w _ (s.readReg w rn) _ none).2 <;> exact ⟨rfl, rfl⟩
  | condCompareImm w isSub rn imm5 nzcv cond =>
    dsimp only [execInstWithSvc, execCondCompare]
    refine sigEq_ite ?_ ⟨rfl, rfl⟩
    cases (evalAddSub w _ (s.readReg w rn) _ none).2 <;> exact ⟨rfl, rfl⟩
  | ldr w sz signed rt addr =>
    dsimp only [execInstWithSvc, execLdr]
    repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩)
    cases (evalAddrMode s addr).2 with
    | none => exact ⟨rfl, rfl⟩
    | some p => rcases p with ⟨_, _⟩; exact ⟨rfl, rfl⟩
  | str sz rt addr =>
    dsimp only [execInstWithSvc, execStr]
    repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩)
    cases (evalAddrMode s addr).2 with
    | none => exact ⟨rfl, rfl⟩
    | some p => rcases p with ⟨_, _⟩; exact ⟨rfl, rfl⟩
  | ldp w signed rt1 rt2 addr =>
    dsimp only [execInstWithSvc, execLdp]
    repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩)
    cases (evalAddrMode s addr).2 with
    | none => exact ⟨rfl, rfl⟩
    | some p => rcases p with ⟨_, _⟩; exact ⟨rfl, rfl⟩
  | stp w rt1 rt2 addr =>
    dsimp only [execInstWithSvc, execStp]
    repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩)
    cases (evalAddrMode s addr).2 with
    | none => exact ⟨rfl, rfl⟩
    | some p => rcases p with ⟨_, _⟩; exact ⟨rfl, rfl⟩
  | ldnp sz rn rt rt2 offset =>
    dsimp only [execInstWithSvc]
    cases sz <;> (
      try dsimp only [execLdp]
      repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩)
      try (cases (evalAddrMode s (.Offset rn offset)).2 with
      | none => exact ⟨rfl, rfl⟩
      | some p => rcases p with ⟨_, _⟩; exact ⟨rfl, rfl⟩))
  | stnp sz rn rt rt2 offset =>
    dsimp only [execInstWithSvc]
    cases sz <;> (
      try dsimp only [execStp]
      repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩)
      try (cases (evalAddrMode s (.Offset rn offset)).2 with
      | none => exact ⟨rfl, rfl⟩
      | some p => rcases p with ⟨_, _⟩; exact ⟨rfl, rfl⟩))
  | ldpSimd sz vt1 vt2 addr =>
    simp only [execInstWithSvc]
    repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩)
    cases (evalAddrMode s addr).2 with
    | none => exact ⟨rfl, rfl⟩
    | some p => rcases p with ⟨_, _⟩; exact ⟨rfl, rfl⟩
  | stpSimd sz vt1 vt2 addr =>
    simp only [execInstWithSvc]
    repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩)
    cases (evalAddrMode s addr).2 with
    | none => exact ⟨rfl, rfl⟩
    | some p => rcases p with ⟨_, _⟩; exact ⟨rfl, rfl⟩
  | ldrSimd sz vt addr =>
    simp only [execInstWithSvc]
    repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩)
    cases (evalAddrMode s addr).2 with
    | none => exact ⟨rfl, rfl⟩
    | some p => rcases p with ⟨_, _⟩; exact ⟨rfl, rfl⟩
  | strSimd sz vt addr =>
    simp only [execInstWithSvc]
    repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩)
    cases (evalAddrMode s addr).2 with
    | none => exact ⟨rfl, rfl⟩
    | some p => rcases p with ⟨_, _⟩; exact ⟨rfl, rfl⟩
  | cas sz _ _ rs rn rt =>
    simp only [execInstWithSvc]
    repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩)
  | casp sz _ _ rs rs2 rn rt rt2 =>
    simp only [execInstWithSvc]
    repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩)
  | simdLdSt1Multi isLoad q _ nregs rn postIdx rm vt =>
    simp only [execInstWithSvc]
    apply sigEq_ite; · exact ⟨rfl, rfl⟩
    cases isLoad
    · simp only [Bool.false_eq_true, ↓reduceIte]
      apply sigEq_ite; · exact ⟨rfl, rfl⟩
      cases postIdx <;> exact ⟨rfl, rfl⟩
    · simp only [↓reduceIte]
      apply sigEq_ite; · exact ⟨rfl, rfl⟩
      obtain ⟨hm, hp⟩ := simdLoadRegs_sigEq _ s.mem nregs vt (s.readReg64 rn) s
      cases postIdx <;> exact ⟨hm, hp⟩
  | simdLdStMulti isLoad q size selem rn postIdx rm vt =>
    simp only [execInstWithSvc]
    apply sigEq_ite; · exact ⟨rfl, rfl⟩
    apply sigEq_ite; · exact ⟨rfl, rfl⟩
    cases isLoad
    · simp only [Bool.false_eq_true, ↓reduceIte]
      apply sigEq_ite; · exact ⟨rfl, rfl⟩
      cases postIdx <;> exact ⟨rfl, rfl⟩
    · simp only [↓reduceIte]
      apply sigEq_ite; · exact ⟨rfl, rfl⟩
      by_cases h3 : selem >= 3 <;> simp only [h3, ↓reduceIte] <;>
        by_cases h4 : selem >= 4 <;> simp only [h4, ↓reduceIte] <;>
        (cases postIdx <;> exact ⟨rfl, rfl⟩)
  | simdThreeSame q u size rm opcode rn rd =>
    simp only [execInstWithSvc]
    apply sigEq_ite
    · rcases u with _ | _ <;> rcases size with ⟨⟨_ | _ | _ | _ | _, hlt⟩⟩ <;>
        first | exact ⟨rfl, rfl⟩ | exact applySimdSatResult_sigEq s rd _ _ | omega
    · repeat (first | apply sigEq_ite | exact applySimdSatResult_sigEq s rd _ _ | exact ⟨rfl, rfl⟩)
  | _ =>
    simp only [execInstWithSvc]
    try dsimp only [noSyscalls, execLdrLit, execMoveWide, execBitfield,
      execCondSelect, execDataProc1, execDataProc2, execDataProc3]
    repeat (first
      | apply sigEq_ite
      | exact applySimdResult_sigEq s _ _
      | exact applySimdSatResult_sigEq s _ _ _
      | exact ⟨rfl, rfl⟩)

private theorem sigEq_execReadCommon (b : Bool) : SigEq (fun s => execReadCommon s b) := by
  intro s; dsimp only [execReadCommon]
  apply sigEq_ite; · exact ⟨rfl, rfl⟩
  apply sigEq_ite; · exact ⟨rfl, rfl⟩
  cases s.fs.fds ((s.readReg32 Reg.x0).zeroExtend 64) with
  | none => exact sigEq_ite ⟨rfl, rfl⟩ ⟨rfl, rfl⟩
  | some _ =>
    try dsimp only
    repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩)

private theorem sigEq_execWrite : SigEq execWrite := by
  intro s; dsimp only [execWrite]
  apply sigEq_ite; · exact ⟨rfl, rfl⟩
  apply sigEq_ite
  · repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩)
  · cases s.fs.fds ((s.readReg32 Reg.x0).zeroExtend 64) with
    | none => exact sigEq_ite ⟨rfl, rfl⟩ ⟨rfl, rfl⟩
    | some _ =>
      try dsimp only
      repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩)

private theorem sigEq_execRwvCommon {step : State → State} (hstep : SigEq step)
    (isRead : Bool) : SigEq (execRwvCommon step isRead) := by
  intro s; unfold execRwvCommon; dsimp only
  generalize step ((s.writeReg64 Reg.x1 0#64).writeReg64 Reg.x2 0#64) = probe
  cases probe.status
  · dsimp only
    repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩)
    cases hr : readIovecs s (s.readReg64 Reg.x1) (s.readReg32 Reg.x2).toNat with
    | error e => exact readIovecs_error_sigEq s _ _ e hr
    | ok segs =>
      dsimp only
      repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩)
      exact execIovLoop_sigEq hstep s segs s 0
  all_goals exact ⟨rfl, rfl⟩

private theorem sigEq_execLseek : SigEq execLseek := by
  intro s; unfold execLseek; dsimp only
  apply sigEq_ite; · exact ⟨rfl, rfl⟩
  cases s.fs.fds ((s.readReg32 Reg.x0).zeroExtend 64) with
  | none => exact sigEq_ite ⟨rfl, rfl⟩ ⟨rfl, rfl⟩
  | some _ =>
    dsimp only
    apply sigEq_ite; · exact ⟨rfl, rfl⟩
    apply sigEq_ite
    · exact sigEq_ite ⟨rfl, rfl⟩ ⟨rfl, rfl⟩
    · split <;> repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩)

private theorem sigEq_execFcntl : SigEq execFcntl := by
  intro s; dsimp only [execFcntl]
  apply sigEq_ite; · exact ⟨rfl, rfl⟩
  cases s.fs.fds ((s.readReg32 Reg.x0).zeroExtend 64) with
  | none => exact sigEq_ite ⟨rfl, rfl⟩ ⟨rfl, rfl⟩
  | some _ =>
    try dsimp only
    repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩)

private theorem sigEq_execIoctl : SigEq execIoctl := by
  intro s; dsimp only [execIoctl]
  apply sigEq_ite; · exact ⟨rfl, rfl⟩
  cases s.fs.fds ((s.readReg32 Reg.x0).zeroExtend 64) with
  | none => exact sigEq_ite ⟨rfl, rfl⟩ ⟨rfl, rfl⟩
  | some desc =>
    try dsimp only
    cases desc.kind <;> repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩)

private theorem sigEq_execOpenat : SigEq execOpenat := by
  intro s; unfold execOpenat; dsimp only
  cases checkOpenFlags (s.readReg32 Reg.x2) with
  | some v => exact applyOpenVerdict_sigEq s v
  | none =>
    cases readCString s.mem (s.readReg64 Reg.x1) with
    | trap _ => exact ⟨rfl, rfl⟩
    | errno _ => cases s.fs.allocFd <;> exact ⟨rfl, rfl⟩
    | ok _ => exact applyOpenVerdict_sigEq s _

private theorem sigEq_execClose : SigEq execClose := by
  intro s; dsimp only [execClose]
  apply sigEq_ite; · exact ⟨rfl, rfl⟩
  cases s.fs.fds ((s.readReg32 Reg.x0).zeroExtend 64) with
  | none => exact sigEq_ite ⟨rfl, rfl⟩ ⟨rfl, rfl⟩
  | some desc =>
    try dsimp only
    cases desc.kind <;> exact ⟨rfl, rfl⟩

private theorem sigEq_execFstat : SigEq execFstat := by
  intro s
  rcases execFstat_cases s with ⟨_, h⟩ | ⟨_, h⟩ | ⟨_, _, h⟩ <;>
    simp only [h] <;> exact ⟨rfl, rfl⟩

private theorem sigEq_execPpoll : SigEq execPpoll := by
  intro s; dsimp only [execPpoll]
  repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩)
  cases evalPpollEntries s.fs s.mem (s.readReg64 Reg.x0) (s.readReg32 Reg.x1).toNat 0 0 with
  | none => exact ⟨rfl, rfl⟩
  | some p =>
    rcases p with ⟨_, _⟩; try dsimp only
    repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩)

private theorem sigEq_execMmap : SigEq execMmap := by
  intro s; dsimp only [execMmap]
  repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩)
  cases sanitizeMmapAddr s.mem (s.oracle.mmap s.oracleIdx)
      (Arm64.pageAlignUp (s.readReg64 Reg.x1).toNat) with
  | none => exact ⟨rfl, rfl⟩
  | some _ =>
    try dsimp only
    repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩)

private theorem sigEq_execMremap : SigEq execMremap := by
  intro s; dsimp only [execMremap]
  repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩)
  cases sanitizeMmapAddr
      (s.mem.unmapNonFrozen (untaggedAddr (s.readReg64 Reg.x0))
        (Arm64.pageAlignUp (s.readReg64 Reg.x1).toNat))
      (s.oracle.mmap s.oracleIdx)
      (Arm64.pageAlignUp (s.readReg64 Reg.x2).toNat) with
  | none => exact ⟨rfl, rfl⟩
  | some _ =>
    try dsimp only
    repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩)

private def SigInvMono (f : State → State) : Prop :=
  ∀ s, (f s).status = .Running → SigStateInv s → SigStateInv (f s)

private theorem sigInvMono_of_sigEq {f : State → State} (h : SigEq f) : SigInvMono f := by
  intro s _ hsig
  obtain ⟨hm, hp⟩ := h s
  exact ⟨hm ▸ hp ▸ hsig.1, hp ▸ hsig.2⟩

private theorem sigStateInv_set_sigabrt {pend mask : BitVec 64}
    (hsig : (pend &&& ~~~mask) = 0#64 ∧ (pend &&& ~~~SIGABRT_BIT) = 0#64)
    (hblk : (mask &&& SIGABRT_BIT) ≠ 0#64) :
    ((pend ||| SIGABRT_BIT) &&& ~~~mask) = 0#64 ∧
      ((pend ||| SIGABRT_BIT) &&& ~~~SIGABRT_BIT) = 0#64 := by
  have hm5 : mask[5] = true := by
    apply Classical.byContradiction
    intro hm5_f
    apply hblk
    apply BitVec.eq_of_getElem_eq
    intro i hi
    simp only [BitVec.getElem_and, BitVec.getElem_zero]
    by_cases hi5 : i = 5
    · subst hi5; simp [hm5_f]
    · have habrt : SIGABRT_BIT[i] = false := by revert i hi hi5; decide
      simp [habrt]
  refine ⟨?_, ?_⟩
  · apply BitVec.eq_of_getElem_eq
    intro i hi
    have h1 := congrArg (·[i]) hsig.1
    simp only [BitVec.getElem_and, BitVec.getElem_or, BitVec.getElem_not, BitVec.getElem_zero] at h1 ⊢
    by_cases hi5 : i = 5
    · subst hi5; simp [hm5]
    · have habrt : SIGABRT_BIT[i] = false := by clear h1; revert i hi hi5; decide
      simpa [habrt] using h1
  · apply BitVec.eq_of_getElem_eq
    intro i hi
    have h2 := congrArg (·[i]) hsig.2
    simp only [BitVec.getElem_and, BitVec.getElem_or, BitVec.getElem_not, BitVec.getElem_zero] at h2 ⊢
    by_cases hi5 : i = 5
    · subst hi5; simp [SIGABRT_BIT, SIGABRT_MASK]
    · have habrt : SIGABRT_BIT[i] = false := by clear h2; revert i hi hi5; decide
      simpa [habrt] using h2

private theorem sigStateInv_clear_bit {pend mask clr : BitVec 64}
    (hsig : (pend &&& ~~~mask) = 0#64 ∧ (pend &&& ~~~SIGABRT_BIT) = 0#64) :
    ((pend &&& ~~~clr) &&& ~~~mask) = 0#64 ∧
      ((pend &&& ~~~clr) &&& ~~~SIGABRT_BIT) = 0#64 := by
  refine ⟨?_, ?_⟩
  · calc (pend &&& ~~~clr) &&& ~~~mask
        = (pend &&& ~~~mask) &&& ~~~clr := by
            rw [BitVec.and_assoc, BitVec.and_comm (~~~clr), ← BitVec.and_assoc]
      _ = 0#64 := by rw [hsig.1]; simp
  · calc (pend &&& ~~~clr) &&& ~~~SIGABRT_BIT
        = (pend &&& ~~~SIGABRT_BIT) &&& ~~~clr := by
            rw [BitVec.and_assoc, BitVec.and_comm (~~~clr), ← BitVec.and_assoc]
      _ = 0#64 := by rw [hsig.2]; simp

private theorem sigInvMono_execTkill : SigInvMono execTkill := by
  intro s _ hsig
  unfold execTkill; dsimp only
  generalize (PID_MAX_LIMIT : Nat) = pmax
  split; · exact hsig
  split; · (split <;> exact hsig)
  split; · exact hsig
  split; · exact hsig
  split
  · split
    · exact sigStateInv_set_sigabrt (pend := s.sigPending) (mask := s.sigMask) hsig
        (by rename_i hne; exact bne_iff_ne.mp hne)
    · split
      · exact hsig
      · split <;> exact hsig
  · exact hsig

private theorem sigInvMono_execTgkill : SigInvMono execTgkill := by
  intro s _ hsig
  unfold execTgkill; dsimp only
  generalize (PID_MAX_LIMIT : Nat) = pmax
  split; · exact hsig
  split; · (split <;> exact hsig)
  split; · exact hsig
  split; · exact hsig
  split; · exact hsig
  split
  · split
    · exact sigStateInv_set_sigabrt (pend := s.sigPending) (mask := s.sigMask) hsig
        (by rename_i hne; exact bne_iff_ne.mp hne)
    · split
      · exact hsig
      · split <;> exact hsig
  · exact hsig

private theorem sigInv_ite0 {c : Prop} [inst : Decidable c] {t e : State}
    (ht : SigStateInv t) (he : SigStateInv e) :
    SigStateInv (if c then t else e) := by
  cases inst <;> assumption

private theorem sigInv_ite {c : Prop} [inst : Decidable c] {t e : State}
    (ht : c → t.status = .Running → SigStateInv t)
    (he : ¬c → e.status = .Running → SigStateInv e) :
    (if c then t else e).status = .Running → SigStateInv (if c then t else e) := by
  cases inst with
  | isTrue hc => exact ht hc
  | isFalse hc => exact he hc

private theorem sigInvMono_execRtSigaction : SigInvMono execRtSigaction := by
  intro s _ hsig
  unfold execRtSigaction; dsimp only
  apply sigInv_ite0; · exact hsig
  apply sigInv_ite0; · exact hsig
  apply sigInv_ite0; · exact hsig
  apply sigInv_ite0; · exact hsig
  apply sigInv_ite0; · exact hsig
  apply sigInv_ite0; · exact hsig
  have hs1 : SigStateInv
      (if s.readReg64 Reg.x1 == 0#64 then s else
        let handler := s.mem.read64 (s.readReg64 Reg.x1)
        let sAct := s.setSigAction (s.readReg32 Reg.x0)
          { handler := handler
            flags := s.mem.read64 (s.readReg64 Reg.x1 + 8#64) &&& UAPI_SA_FLAGS
            restorer := s.mem.read64 (s.readReg64 Reg.x1 + 16#64)
            mask := s.mem.read64 (s.readReg64 Reg.x1 + 24#64) &&& ~~~SIG_UNBLOCKABLE_MASK }
        if s.readReg32 Reg.x0 == LINUX_SIGABRT && handler == SIG_IGN then
          sAct.setSigPending (sAct.sigPending &&& ~~~SIGABRT_MASK)
        else sAct) := by
    apply sigInv_ite0; · exact hsig
    dsimp only
    apply sigInv_ite0
    · exact sigStateInv_clear_bit hsig
    · exact hsig
  generalize _ = s1 at hs1 ⊢
  apply sigInv_ite0; · exact hs1
  apply sigInv_ite0 <;> exact hs1

private theorem sigInvMono_execRtSigprocmask : SigInvMono execRtSigprocmask := by
  intro s hrun' hsig
  revert hrun'
  unfold execRtSigprocmask; dsimp only
  apply sigInv_ite; · (intro _ _; exact hsig)
  intro _
  apply sigInv_ite; · (intro _ _; exact hsig)
  intro _
  apply sigInv_ite; · (intro _ _; exact hsig)
  intro _
  apply sigInv_ite; · (intro _ hrun'; nomatch hrun')
  intro _
  apply sigInv_ite; · (intro _ _; exact hsig)
  intro _
  let effMask : BitVec 64 :=
    if s.readReg64 Reg.x1 == 0#64 then s.sigMask
    else
      let m := s.mem.read64 (s.readReg64 Reg.x1)
      (if s.readReg32 Reg.x0 == 0#32 then s.sigMask ||| m
       else if s.readReg32 Reg.x0 == 1#32 then s.sigMask &&& ~~~m
       else m) &&& ~~~SIG_UNBLOCKABLE_MASK
  let s1 : State :=
    if s.readReg64 Reg.x1 == 0#64 then s
    else
      let m := s.mem.read64 (s.readReg64 Reg.x1)
      s.setSigMask ((if s.readReg32 Reg.x0 == 0#32 then s.sigMask ||| m
        else if s.readReg32 Reg.x0 == 1#32 then s.sigMask &&& ~~~m
        else m) &&& ~~~SIG_UNBLOCKABLE_MASK)
  have hs1_eq : s1.sigMask = effMask ∧ s1.sigPending = s.sigPending := by
    dsimp only [s1, effMask]
    cases s.readReg64 Reg.x1 == 0#64 <;> exact ⟨rfl, rfl⟩
  let s2 :=
    if s.readReg64 Reg.x2 == 0#64 then (s1.writeReg64 Reg.x0 0#64).advancePC
    else if !decide ((s.readReg64 Reg.x2).toNat + 8 ≤ 2 ^ 64) ||
        !s1.mem.canWrite (s.readReg64 Reg.x2) 8 then
      (s1.writeReg64 Reg.x0 EFAULT_RET).advancePC
    else
      ((s1.setMem (s1.mem.writeBytes (s.readReg64 Reg.x2) (leBytes64 s.sigMask))).writeReg64
        Reg.x0 0#64).advancePC
  have hs2_eq : s2.sigMask = s1.sigMask ∧ s2.sigPending = s1.sigPending := by
    dsimp only [s2]
    exact sigEq_ite ⟨rfl, rfl⟩ (sigEq_ite ⟨rfl, rfl⟩ ⟨rfl, rfl⟩)
  have hs2_sm : s2.sigMask = effMask := hs2_eq.1.trans hs1_eq.1
  have hs2_sp : s2.sigPending = s.sigPending := hs2_eq.2.trans hs1_eq.2
  let s3 := s2.setSigPending (s2.sigPending &&& ~~~SIGABRT_MASK)
  change (if s2.sigPending &&& ~~~s2.sigMask == 0#64 then s2
    else if s2.sigPending &&& ~~~s2.sigMask == SIGABRT_MASK then
      if (s3.getSigAction LINUX_SIGABRT).handler == SIG_DFL then s3.setStatus (.Signaled 6#7)
      else if (s3.getSigAction LINUX_SIGABRT).handler == SIG_IGN then s3
      else s3.setStatus (.Exception "unmodeled signal handler delivery")
    else s2.setStatus (.Exception "unmodeled pending signal delivery")).status = .Running →
    SigStateInv (if s2.sigPending &&& ~~~s2.sigMask == 0#64 then s2
    else if s2.sigPending &&& ~~~s2.sigMask == SIGABRT_MASK then
      if (s3.getSigAction LINUX_SIGABRT).handler == SIG_DFL then s3.setStatus (.Signaled 6#7)
      else if (s3.getSigAction LINUX_SIGABRT).handler == SIG_IGN then s3
      else s3.setStatus (.Exception "unmodeled signal handler delivery")
    else s2.setStatus (.Exception "unmodeled pending signal delivery"))
  apply sigInv_ite
  · intro hd0 _
    have hd_eq : s2.sigPending &&& ~~~s2.sigMask = 0#64 := beq_iff_eq.mp hd0
    exact ⟨hd_eq, by simpa [hs2_sp] using hsig.2⟩
  · intro _
    apply sigInv_ite
    · intro _
      apply sigInv_ite
      · intro _ hrun'; nomatch hrun'
      · intro _
        apply sigInv_ite
        · intro _ _
          have hsp0 : s.sigPending &&& ~~~SIGABRT_MASK = 0#64 := hsig.2
          have hs3_sp : s3.sigPending = 0#64 := by
            show s2.sigPending &&& ~~~SIGABRT_MASK = 0#64
            rw [hs2_sp, hsp0]
          exact ⟨by simp [hs3_sp], by simp [hs3_sp]⟩
        · intro _ hrun'; nomatch hrun'
    · intro _ hrun'; nomatch hrun'

private theorem sigInvMono_dispatch :
    ∀ (table : List (BitVec 64 × (State → State))),
      (∀ p ∈ table, SigInvMono p.2) →
      SigInvMono (Syscall.dispatch table)
  | [], _ => fun s _ hsig => hsig
  | (nr, h) :: rest, hall => fun s hrun' hsig => by
    unfold Syscall.dispatch List.find? at hrun' ⊢
    cases hnr : nr == s.readReg64 Reg.x8
    · rw [hnr] at hrun'
      exact sigInvMono_dispatch rest (fun p hp => hall p (List.mem_cons_of_mem _ hp)) s hrun' hsig
    · rw [hnr] at hrun'
      exact hall (nr, h) (List.Mem.head _) s hrun' hsig

private theorem sigInvMono_nil :
    ∀ p ∈ ([] : List (BitVec 64 × (State → State))), SigInvMono p.2 :=
  fun _ hp => nomatch hp

private theorem sigInvMono_cons {nr : BitVec 64} {f : State → State}
    {rest : List (BitVec 64 × (State → State))}
    (hf : SigInvMono f) (hrest : ∀ p ∈ rest, SigInvMono p.2) :
    ∀ p ∈ (nr, f) :: rest, SigInvMono p.2 := by
  intro p hp
  cases hp with
  | head => exact hf
  | tail _ hm => exact hrest p hm

private theorem sigInvMono_append {t1 t2 : List (BitVec 64 × (State → State))}
    (h1 : ∀ p ∈ t1, SigInvMono p.2) (h2 : ∀ p ∈ t2, SigInvMono p.2) :
    ∀ p ∈ t1 ++ t2, SigInvMono p.2 := by
  intro p hp
  rcases List.mem_append.mp hp with hp1 | hp2
  · exact h1 p hp1
  · exact h2 p hp2

private theorem sigInvMono_stdioTable : ∀ p ∈ Syscall.stdioTable, SigInvMono p.2 :=
  sigInvMono_cons (sigInvMono_of_sigEq (sigEq_execReadCommon false)) <|
  sigInvMono_cons (sigInvMono_of_sigEq sigEq_execWrite) <|
  sigInvMono_cons (sigInvMono_of_sigEq (sigEq_execRwvCommon (sigEq_execReadCommon false) true)) <|
  sigInvMono_cons (sigInvMono_of_sigEq (sigEq_execRwvCommon sigEq_execWrite false)) <|
  sigInvMono_cons (sigInvMono_of_sigEq fun _ => ⟨rfl, rfl⟩) <|
  sigInvMono_cons (sigInvMono_of_sigEq fun _ => ⟨rfl, rfl⟩) sigInvMono_nil

private theorem sigInvMono_fileIoOnlyTable : ∀ p ∈ Syscall.fileIoOnlyTable, SigInvMono p.2 :=
  sigInvMono_cons (sigInvMono_of_sigEq sigEq_execFcntl) <|
  sigInvMono_cons (sigInvMono_of_sigEq sigEq_execIoctl) <|
  sigInvMono_cons (sigInvMono_of_sigEq sigEq_execOpenat) <|
  sigInvMono_cons (sigInvMono_of_sigEq sigEq_execClose) <|
  sigInvMono_cons (sigInvMono_of_sigEq sigEq_execLseek) <|
  sigInvMono_cons (sigInvMono_of_sigEq (sigEq_execReadCommon true)) <|
  sigInvMono_cons (sigInvMono_of_sigEq sigEq_execFstat) sigInvMono_nil

private theorem sigInvMono_pollTable : ∀ p ∈ Syscall.pollTable, SigInvMono p.2 :=
  sigInvMono_cons (sigInvMono_of_sigEq sigEq_execPpoll) sigInvMono_nil

private theorem sigInvMono_allocTable : ∀ p ∈ Syscall.allocTable, SigInvMono p.2 :=
  sigInvMono_cons (sigInvMono_of_sigEq fun s => by dsimp only [execBrk]; repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩)) <|
  sigInvMono_cons (sigInvMono_of_sigEq fun s => by dsimp only [execMunmap]; repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩)) <|
  sigInvMono_cons (sigInvMono_of_sigEq sigEq_execMremap) <|
  sigInvMono_cons (sigInvMono_of_sigEq sigEq_execMmap) <|
  sigInvMono_cons (sigInvMono_of_sigEq fun s => by dsimp only [execMprotect]; repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩)) <|
  sigInvMono_cons (sigInvMono_of_sigEq fun s => by dsimp only [execMadvise]; repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩))
    sigInvMono_nil

private theorem sigInvMono_signalsTable : ∀ p ∈ Syscall.signalsTable, SigInvMono p.2 :=
  sigInvMono_cons sigInvMono_execTkill <|
  sigInvMono_cons sigInvMono_execTgkill <|
  sigInvMono_cons (sigInvMono_of_sigEq fun s => by dsimp only [execSigaltstack]; repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩)) <|
  sigInvMono_cons sigInvMono_execRtSigaction <|
  sigInvMono_cons sigInvMono_execRtSigprocmask sigInvMono_nil

private theorem sigInvMono_timeTable : ∀ p ∈ Syscall.timeTable, SigInvMono p.2 :=
  sigInvMono_cons (sigInvMono_of_sigEq fun s => by dsimp only [execClockGettime]; repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩))
    sigInvMono_nil

private theorem sigInvMono_randomTable : ∀ p ∈ Syscall.randomTable, SigInvMono p.2 :=
  sigInvMono_cons (sigInvMono_of_sigEq fun s => by dsimp only [execGetrandom]; repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩))
    sigInvMono_nil

private theorem sigInvMono_miscTable : ∀ p ∈ Syscall.miscTable, SigInvMono p.2 :=
  sigInvMono_cons (sigInvMono_of_sigEq fun _ => ⟨rfl, rfl⟩) <|
  sigInvMono_cons (sigInvMono_of_sigEq fun s => by dsimp only [execFutex]; repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩)) <|
  sigInvMono_cons (sigInvMono_of_sigEq fun s => by dsimp only [execSchedGetaffinity]; repeat (first | apply sigEq_ite | exact ⟨rfl, rfl⟩)) <|
  sigInvMono_cons (sigInvMono_of_sigEq fun _ => ⟨rfl, rfl⟩) <|
  sigInvMono_cons (sigInvMono_of_sigEq fun _ => ⟨rfl, rfl⟩) sigInvMono_nil

private theorem sigInvMono_standard : SigInvMono Syscall.standard :=
  sigInvMono_dispatch Syscall.standardTable
    (sigInvMono_append
      (sigInvMono_append
        (sigInvMono_append
          (sigInvMono_append
            (sigInvMono_append
              (sigInvMono_append
                (sigInvMono_append sigInvMono_stdioTable sigInvMono_fileIoOnlyTable)
                sigInvMono_pollTable)
              sigInvMono_allocTable)
            sigInvMono_signalsTable)
          sigInvMono_timeTable)
        sigInvMono_randomTable)
      sigInvMono_miscTable)

/-- Every `.Running`-preserving `Program.pureMem` instruction step preserves `SigStateInv`. -/
theorem evalInst_pureMem_sigStateInv (inst : Instr) {s : State}
    (hrun' : (Program.pureMem.evalInst inst s).status = .Running)
    (hsig : SigStateInv s) :
    SigStateInv (Program.pureMem.evalInst inst s) := by
  by_cases h : inst = .system false 0#16
  · subst h
    have hrun_std : (Syscall.standard s).status = .Running := hrun'
    exact sigInvMono_standard s hrun_std hsig
  · rw [show Program.pureMem.evalInst inst s = execInstWithSvc noSyscalls inst s from
      execInstWithSvc_eq_noSyscalls_of_ne_svc_model (evalSvc Syscall.standard) inst h s] at hrun' ⊢
    exact sigInvMono_of_sigEq (sigEq_execInst_noSyscalls inst) s hrun' hsig

theorem exclOptRel_mono {α : Type} {P Q : α → Prop} (h : ∀ x, P x → Q x)
    {o : Option (Iris.Excl (DiscreteVal α))} (hr : ExclOptRel P o) :
    ExclOptRel Q o := by
  cases o with
  | none => trivial
  | some z =>
    cases z with
    | invalid => exact False.elim hr
    | excl v => exact h v.val hr

/-- Helper updating `fragRegs rb` to `fragRegs rb'` when all non-register state components are
    preserved. -/
theorem machineRelProp_update_regs {s s' : State} {rb rb' : MachineRegs} {bf : MachineFrag}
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
    (hrel : MachineRelProp s (fragRegs rb • bf))
    (horacle : s'.oracle = s.oracle := by rfl)
    (horacleIdx : s.oracleIdx ≤ s'.oracleIdx := by omega)
    (hsm : s'.sigMask = s.sigMask := by rfl)
    (hsp : s'.sigPending = s.sigPending := by rfl) :
    MachineRelProp s' (fragRegs rb' • bf) := by
  rcases hrel with ⟨hr_regs, hr_tpidr, hr_data, hr_code, hr_anon, hr_brk, hr_phys,
                    hr_fds, hr_fdc, hr_stdin, hr_stdout, hr_stderr, hr_fs,
                    hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi, hr_sm, hr_sp⟩
  obtain ⟨hbf_regs, _⟩ := exclOptRel_op_some_frame_none hr_regs
  refine ⟨?_, htpidr ▸ hr_tpidr, hmem ▸ hr_data, hmem ▸ hr_code, hmem ▸ hr_anon,
          ?_, hphys ▸ hr_phys, hfs ▸ hr_fds, hfs ▸ hr_fdc, hfs ▸ hr_stdin,
          htrace ▸ hr_stdout, htrace ▸ hr_stderr, hfs ▸ hr_fs,
          hmem ▸ hr_vas, hsa ▸ hr_sa, hsas ▸ hr_sas, hexcl ▸ hr_excl,
          horacle ▸ hr_or, ?_, hsm ▸ hr_sm, hsp ▸ hr_sp⟩
  · show ExclOptRel (fun r => MachineRegs.ofState s' = r) ((fragRegs rb').regs • bf.regs)
    rw [hbf_regs]
    exact hrb'
  · show ExclOptRel (fun p : BitVec 64 × BitVec 64 => s'.brkStart = p.1 ∧ s'.brk = p.2)
      ((fragRegs rb').brk • bf.brk)
    rw [hbrk.1, hbrk.2]
    exact hr_brk
  · exact exclOptRel_mono (fun _ h => Nat.le_trans h horacleIdx) hr_oi

theorem cont_eq_elim {onExit : ProcessOutcome → Prop} {nextPc : BitVec 64}
    {R : Iris.UPred WorldUR} :
    iprop(R -∗ ExecAtRaw onExit nextPc) ⊢
      iprop(∀ pc' : BitVec 64, (⌜pc' = nextPc⌝ ∗ R) -∗ ExecAtRaw onExit pc') := by
  refine Iris.BI.forall_intro fun pc' => ?_
  apply Iris.BI.wand_intro
  refine Iris.BI.sep_symm.trans ?_
  refine (Iris.BI.sep_assoc (PROP := Iris.UPred WorldUR)).mp.trans ?_
  refine pure_sep_elim_l fun hpc' => ?_
  subst hpc'
  exact Iris.BI.sep_symm.trans (Iris.BI.wand_elim .rfl)

/-- Lift a fixed-`nextPc` `StateInterp` basic-update step to `ExecAtRaw`. -/
theorem execAtRaw_of_bupd_nextPc {onExit : ProcessOutcome → Prop} {pc nextPc : BitVec 64}
    {word : BitVec 32} {inst : Instr} {P Q : Iris.UPred WorldUR}
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (hstep : ∀ s : State, s.status = .Running → s.pc = pc →
      iprop(StateInterp s ∗ ownFrag (fragCodeAt pc (leBytes32 word)) ∗ P) ⊢
        |==> ∃ nextPc' : BitVec 64,
          iprop(⌜(Program.pureMem.evalInst inst s).status = .Running ∧
                 (Program.pureMem.evalInst inst s).pc = nextPc'⌝ ∗
                StateInterp (Program.pureMem.evalInst inst s) ∗ (⌜nextPc' = nextPc⌝ ∗ Q))) :
    iprop(ownFrag (fragCodeAt pc (leBytes32 word)) ∗ P ∗ (Q -∗ ExecAtRaw onExit nextPc)) ⊢
      ExecAtRaw onExit pc := by
  have h := step_exec_raw (onExit := onExit) (pc := pc) (word := word) (inst := inst)
    (P := P) (Q := fun pc' => iprop(⌜pc' = nextPc⌝ ∗ Q)) halign hdec hstep
  exact (Iris.BI.sep_mono .rfl (Iris.BI.sep_mono .rfl cont_eq_elim)).trans h

/-- Pure/branching register-only instruction step (`ADD`, `SUB`, `MOV`, `ADR`, `ADRP`, `CMP`,
    `B`, `B.cond`, `CBZ`, `CBNZ`, `TBZ`, `TBNZ`, `BL`, `BLR`, `BR`, `RET`, SIMD ALU, etc.). -/
theorem step_pure_instr {onExit : ProcessOutcome → Prop} {pc nextPc : BitVec 64}
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (heval : ∀ s : State, s.status = .Running → s.pc = pc → MachineRegs.ofState s = rb →
      let s' := Program.pureMem.evalInst inst s
      s'.status = .Running ∧
      s'.pc = nextPc ∧
      MachineRegs.ofState s' = rb' ∧
      s'.mem = s.mem ∧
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
    iprop(ownFrag (fragCodeAt pc (leBytes32 word)) ∗
      ownFrag (fragRegs rb) ∗
      (ownFrag (fragRegs rb') -∗ ExecAtRaw onExit nextPc)) ⊢
      ExecAtRaw onExit pc := by
  have h := step_exec_raw (onExit := onExit) (pc := pc) (word := word) (inst := inst)
    (P := ownFrag (fragRegs rb))
    (Q := fun pc' => iprop(⌜pc' = nextPc⌝ ∗ ownFrag (fragRegs rb')))
    halign hdec ?_
  · exact (Iris.BI.sep_mono .rfl (Iris.BI.sep_mono .rfl cont_eq_elim)).trans h
  · intro s hrun hpc
    have hdrop :
        iprop(StateInterp s ∗ ownFrag (fragCodeAt pc (leBytes32 word)) ∗ ownFrag (fragRegs rb)) ⊢
        iprop(StateInterp s ∗ ownFrag (fragRegs rb)) :=
      Iris.BI.sep_mono .rfl Iris.BI.sep_elim_right
    refine hdrop.trans ?_
    have hrel_pre :
        iprop(StateInterp s ∗ ownFrag (fragRegs rb)) ⊢
        iprop(⌜MachineRegs.ofState s = rb⌝ ∗ (StateInterp s ∗ ownFrag (fragRegs rb))) := by
      refine assert_pure_l ?_
      refine (stateInterp_ownFrag_rel s (fragRegs rb)).trans ?_
      exact Iris.BI.pure_mono fun hr => hr.1
    refine hrel_pre.trans ?_
    refine pure_sep_elim_l fun hrb => ?_
    obtain ⟨hst', hpc', hrb', hmem', htpidr', hbrks', hbrk', hphys', hfs', htrace', hsa', hsas', hsm', hsp', hexcl'⟩ :=
      heval s hrun hpc hrb
    obtain ⟨hor', hoi'⟩ := evalInst_pureMem_oracle inst s
    refine (stateInterp_ownFrag_bupd_update (fun bf hrel =>
      machineRelProp_update_regs hrb' hmem' htpidr' ⟨hbrks', hbrk'⟩ hphys' hfs' htrace' hsa' hsas' hexcl' hrel hor' hoi' hsm' hsp')
      (fun h => evalInst_pureMem_userVaMapped _ h)
      (evalInst_pureMem_sigStateInv _ hst')).trans ?_
    apply Iris.BIUpdate.mono
    refine Iris.BI.exists_intro_trans nextPc ?_
    refine pure_sep_intro_l ⟨hst', hpc'⟩ ?_
    exact Iris.BI.sep_mono .rfl (pure_sep_intro_l rfl .rfl)

/-- Memory load instruction step (`LDR`, `LDRB`, `LDRH`, `LDRSW`, `LDRSB`, `LDRSH`, `LDP`,
    `LDAR`, `LDXR`, SIMD `LDR`, `LD1`, etc.) over `fragPtsTo ea dq bs` for ANY `dq : Iris.DFrac`
    (including `.discard`). -/
theorem step_mem_read {onExit : ProcessOutcome → Prop} {pc nextPc ea : BitVec 64}
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {dq : Iris.DFrac} {bs : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (heval : ∀ s : State, s.status = .Running → s.pc = pc → MachineRegs.ofState s = rb →
      s.mem.canRead ea bs.length = true →
      s.mem.readBytes ea bs.length = bs →
      (∀ (i : Nat) (hi : i < bs.length), s.mem.read8 (ea + BitVec.ofNat 64 i) = bs[i]'hi) →
      let s' := Program.pureMem.evalInst inst s
      s'.status = .Running ∧
      s'.pc = nextPc ∧
      MachineRegs.ofState s' = rb' ∧
      s'.mem = s.mem ∧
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
    iprop(ownFrag (fragCodeAt pc (leBytes32 word)) ∗
      (ownFrag (fragRegs rb) ∗ ownFrag (fragPtsTo ea dq bs)) ∗
      ((ownFrag (fragRegs rb') ∗ ownFrag (fragPtsTo ea dq bs)) -∗ ExecAtRaw onExit nextPc)) ⊢
      ExecAtRaw onExit pc := by
  have h := step_exec_raw (onExit := onExit) (pc := pc) (word := word) (inst := inst)
    (P := iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragPtsTo ea dq bs)))
    (Q := fun pc' => iprop(⌜pc' = nextPc⌝ ∗ (ownFrag (fragRegs rb') ∗ ownFrag (fragPtsTo ea dq bs))))
    halign hdec ?_
  · exact (Iris.BI.sep_mono .rfl (Iris.BI.sep_mono .rfl cont_eq_elim)).trans h
  · intro s hrun hpc
    have hdrop :
        iprop(StateInterp s ∗ ownFrag (fragCodeAt pc (leBytes32 word)) ∗
          (ownFrag (fragRegs rb) ∗ ownFrag (fragPtsTo ea dq bs))) ⊢
        iprop(StateInterp s ∗ ownFrag (fragRegs rb • fragPtsTo ea dq bs)) := by
      rw [ownFrag_op]
      exact Iris.BI.sep_mono .rfl Iris.BI.sep_elim_right
    refine hdrop.trans ?_
    have hrel_pre :
        iprop(StateInterp s ∗ ownFrag (fragRegs rb • fragPtsTo ea dq bs)) ⊢
        iprop(⌜MachineRelProp s (fragRegs rb • fragPtsTo ea dq bs)⌝ ∗
          (StateInterp s ∗ ownFrag (fragRegs rb • fragPtsTo ea dq bs))) :=
      assert_pure_l (stateInterp_ownFrag_rel s _)
    refine hrel_pre.trans ?_
    refine pure_sep_elim_l fun hrel0 => ?_
    have hrb : MachineRegs.ofState s = rb := (exclOptRel_op_some_frame_none hrel0.1).2
    have hrel_pts : MachineRelProp s (fragPtsTo ea dq bs • fragRegs rb) := by
      rw [Iris.CMRA.comm]; exact hrel0
    obtain ⟨_, hcan, hrbytes, hr8⟩ := canRead_and_readBytes_of_fragPtsTo hrel_pts
    obtain ⟨hst', hpc', hrb', hmem', htpidr', hbrks', hbrk', hphys', hfs', htrace', hsa', hsas', hsm', hsp', hexcl'⟩ :=
      heval s hrun hpc hrb hcan hrbytes hr8
    obtain ⟨hor', hoi'⟩ := evalInst_pureMem_oracle inst s
    refine (stateInterp_ownFrag_bupd_update (b := fragRegs rb • fragPtsTo ea dq bs)
      (b' := fragRegs rb' • fragPtsTo ea dq bs) (fun bf hrel => by
        rw [← Iris.CMRA.assoc] at hrel ⊢
        exact machineRelProp_update_regs hrb' hmem' htpidr' ⟨hbrks', hbrk'⟩ hphys' hfs' htrace' hsa' hsas' hexcl' hrel hor' hoi' hsm' hsp')
      (fun h => evalInst_pureMem_userVaMapped _ h)
      (evalInst_pureMem_sigStateInv _ hst')).trans ?_
    rw [ownFrag_op]
    apply Iris.BIUpdate.mono
    refine Iris.BI.exists_intro_trans nextPc ?_
    refine pure_sep_intro_l ⟨hst', hpc'⟩ ?_
    exact Iris.BI.sep_mono .rfl (pure_sep_intro_l rfl .rfl)

/-- Memory store instruction step onto uninitialized writable bytes `fragPtsToUninit ea newBs.length`,
    initializing them to `fragPtsTo ea (.own 1) newBs`. -/
theorem step_mem_write_uninit {onExit : ProcessOutcome → Prop} {pc nextPc ea : BitVec 64}
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {newBs : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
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
    iprop(ownFrag (fragCodeAt pc (leBytes32 word)) ∗
      (ownFrag (fragRegs rb) ∗ ownFrag (fragPtsToUninit ea newBs.length)) ∗
      ((ownFrag (fragRegs rb') ∗ ownFrag (fragPtsTo ea (.own 1) newBs)) -∗ ExecAtRaw onExit nextPc)) ⊢
      ExecAtRaw onExit pc := by
  have h := step_exec_raw (onExit := onExit) (pc := pc) (word := word) (inst := inst)
    (P := iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragPtsToUninit ea newBs.length)))
    (Q := fun pc' => iprop(⌜pc' = nextPc⌝ ∗ (ownFrag (fragRegs rb') ∗ ownFrag (fragPtsTo ea (.own 1) newBs))))
    halign hdec ?_
  · exact (Iris.BI.sep_mono .rfl (Iris.BI.sep_mono .rfl cont_eq_elim)).trans h
  · intro s hrun hpc
    have hdrop :
        iprop(StateInterp s ∗ ownFrag (fragCodeAt pc (leBytes32 word)) ∗
          (ownFrag (fragRegs rb) ∗ ownFrag (fragPtsToUninit ea newBs.length))) ⊢
        iprop(StateInterp s ∗ ownFrag (fragRegs rb • fragPtsToUninit ea newBs.length)) := by
      rw [ownFrag_op]
      exact Iris.BI.sep_mono .rfl Iris.BI.sep_elim_right
    refine hdrop.trans ?_
    have hrel_pre :
        iprop(StateInterp s ∗ ownFrag (fragRegs rb • fragPtsToUninit ea newBs.length)) ⊢
        iprop(⌜MachineRelProp s (fragRegs rb • fragPtsToUninit ea newBs.length)⌝ ∗
          (StateInterp s ∗ ownFrag (fragRegs rb • fragPtsToUninit ea newBs.length))) :=
      assert_pure_l (stateInterp_ownFrag_rel s _)
    refine hrel_pre.trans ?_
    refine pure_sep_elim_l fun hrel0 => ?_
    have hrb : MachineRegs.ofState s = rb := (exclOptRel_op_some_frame_none hrel0.1).2
    have hrel_uninit : MachineRelProp s (fragPtsToUninit ea newBs.length • fragRegs rb) := by
      rw [Iris.CMRA.comm]; exact hrel0
    obtain ⟨_, hcw⟩ := canWrite_of_fragPtsToUninit hrel_uninit
    obtain ⟨hst', hpc', hrb', hmem', htpidr', hbrks', hbrk', hphys', hfs', htrace', hsa', hsas', hsm', hsp', hexcl'⟩ :=
      heval s hrun hpc hrb hcw
    refine (stateInterp_ownFrag_bupd_update (b := fragRegs rb • fragPtsToUninit ea newBs.length)
      (b' := fragRegs rb' • fragPtsTo ea (.own 1) newBs) (fun bf hrel => by
        have hrel_comm : MachineRelProp s (fragPtsToUninit ea newBs.length • (fragRegs rb • bf)) := by
          have heq : (fragRegs rb • fragPtsToUninit ea newBs.length) • bf =
              fragPtsToUninit ea newBs.length • (fragRegs rb • bf) := by
            rw [Iris.CMRA.comm (x := fragRegs rb) (y := fragPtsToUninit ea newBs.length),
                ← Iris.CMRA.assoc]
          rw [← heq]
          exact hrel
        have hstep1 := machineRelProp_setMem_writeBytes_uninit hrel_comm
        have hstep1' : MachineRelProp (s.setMem (s.mem.writeBytes ea newBs))
            (fragRegs rb • (fragPtsTo ea (.own 1) newBs • bf)) := by
          have heq : fragPtsTo ea (.own 1) newBs • (fragRegs rb • bf) =
              fragRegs rb • (fragPtsTo ea (.own 1) newBs • bf) := by
            rw [Iris.CMRA.assoc,
                Iris.CMRA.comm (x := fragPtsTo ea (.own 1) newBs) (y := fragRegs rb),
                ← Iris.CMRA.assoc]
          rw [← heq]
          exact hstep1
        obtain ⟨hor', hoi'⟩ := evalInst_pureMem_oracle inst s
        have hstep2 := machineRelProp_update_regs (s := s.setMem (s.mem.writeBytes ea newBs))
          (s' := Program.pureMem.evalInst inst s) (rb := rb) (rb' := rb')
          hrb' hmem' htpidr' ⟨hbrks', hbrk'⟩ hphys' hfs' htrace' hsa' hsas' hexcl' hstep1' hor' hoi' hsm' hsp'
        rw [← Iris.CMRA.assoc]
        exact hstep2)
      (fun h => evalInst_pureMem_userVaMapped _ h)
      (evalInst_pureMem_sigStateInv _ hst')).trans ?_
    rw [ownFrag_op]
    apply Iris.BIUpdate.mono
    refine Iris.BI.exists_intro_trans nextPc ?_
    refine pure_sep_intro_l ⟨hst', hpc'⟩ ?_
    exact Iris.BI.sep_mono .rfl (pure_sep_intro_l rfl .rfl)

/-- Memory store instruction step overwriting initialized writable bytes
    `fragPtsTo ea (.own 1) oldBs` (`oldBs.length = newBs.length`). -/
theorem step_mem_write_ptsTo {onExit : ProcessOutcome → Prop} {pc nextPc ea : BitVec 64}
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {oldBs newBs : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (hlen : oldBs.length = newBs.length)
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
    iprop(ownFrag (fragCodeAt pc (leBytes32 word)) ∗
      (ownFrag (fragRegs rb) ∗ ownFrag (fragPtsTo ea (.own 1) oldBs)) ∗
      ((ownFrag (fragRegs rb') ∗ ownFrag (fragPtsTo ea (.own 1) newBs)) -∗ ExecAtRaw onExit nextPc)) ⊢
      ExecAtRaw onExit pc := by
  have huninit :
      ownFrag (fragPtsTo ea (.own 1) oldBs) ⊢ |==> ownFrag (fragPtsToUninit ea newBs.length) := by
    rw [← hlen]
    exact ownFrag_fragPtsTo_uninit_of_full ea oldBs
  have h1 :
      iprop(ownFrag (fragCodeAt pc (leBytes32 word)) ∗
        (ownFrag (fragRegs rb) ∗ ownFrag (fragPtsTo ea (.own 1) oldBs)) ∗
        ((ownFrag (fragRegs rb') ∗ ownFrag (fragPtsTo ea (.own 1) newBs)) -∗ ExecAtRaw onExit nextPc)) ⊢
      iprop(|==> (ownFrag (fragCodeAt pc (leBytes32 word)) ∗
        (ownFrag (fragRegs rb) ∗ ownFrag (fragPtsToUninit ea newBs.length)) ∗
        ((ownFrag (fragRegs rb') ∗ ownFrag (fragPtsTo ea (.own 1) newBs)) -∗ ExecAtRaw onExit nextPc))) := by
    have hinner :
        iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragPtsTo ea (.own 1) oldBs)) ⊢
        iprop(|==> (ownFrag (fragRegs rb) ∗ ownFrag (fragPtsToUninit ea newBs.length))) :=
      (Iris.BI.sep_mono .rfl huninit).trans
        (Iris.BI.sep_symm.trans (Iris.BIUpdate.frame_right.trans (Iris.BIUpdate.mono Iris.BI.sep_symm)))
    have hmid :
        iprop((ownFrag (fragRegs rb) ∗ ownFrag (fragPtsTo ea (.own 1) oldBs)) ∗
          ((ownFrag (fragRegs rb') ∗ ownFrag (fragPtsTo ea (.own 1) newBs)) -∗ ExecAtRaw onExit nextPc)) ⊢
        iprop(|==> ((ownFrag (fragRegs rb) ∗ ownFrag (fragPtsToUninit ea newBs.length)) ∗
          ((ownFrag (fragRegs rb') ∗ ownFrag (fragPtsTo ea (.own 1) newBs)) -∗ ExecAtRaw onExit nextPc))) :=
      (Iris.BI.sep_mono hinner .rfl).trans Iris.BIUpdate.frame_right
    exact (Iris.BI.sep_mono .rfl hmid).trans
      (Iris.BI.sep_symm.trans (Iris.BIUpdate.frame_right.trans (Iris.BIUpdate.mono Iris.BI.sep_symm)))
  exact h1.trans ((Iris.BIUpdate.mono (step_mem_write_uninit halign hdec heval)).trans bupd_execAtRaw)

/-- `MRS Xt, TPIDR_EL0` (`Instr.sysReg true 0x5e82#15 rt`) step for ANY `dq : Iris.DFrac`
    (including `.discard`). -/
theorem step_mrs_tpidr {onExit : ProcessOutcome → Prop} {pc : BitVec 64} {word : BitVec 32}
    {rt : Reg} {rb : MachineRegs} {dq : Iris.DFrac} {tp : BitVec 64}
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some (.sysReg true 0x5e82#15 rt)) :
    iprop(ownFrag (fragCodeAt pc (leBytes32 word)) ∗
      (ownFrag (fragRegs rb) ∗ ownFrag (fragTpidr dq tp)) ∗
      ((ownFrag (fragRegs (rb.writeReg64 rt tp)) ∗ ownFrag (fragTpidr dq tp)) -∗
        ExecAtRaw onExit (pc + 4#64))) ⊢
      ExecAtRaw onExit pc := by
  have h := step_exec_raw (onExit := onExit) (pc := pc) (word := word)
    (inst := .sysReg true 0x5e82#15 rt)
    (P := iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragTpidr dq tp)))
    (Q := fun pc' => iprop(⌜pc' = pc + 4#64⌝ ∗
      (ownFrag (fragRegs (rb.writeReg64 rt tp)) ∗ ownFrag (fragTpidr dq tp))))
    halign hdec ?_
  · exact (Iris.BI.sep_mono .rfl (Iris.BI.sep_mono .rfl cont_eq_elim)).trans h
  · intro s hrun hpc
    have hdrop :
        iprop(StateInterp s ∗ ownFrag (fragCodeAt pc (leBytes32 word)) ∗
          (ownFrag (fragRegs rb) ∗ ownFrag (fragTpidr dq tp))) ⊢
        iprop(StateInterp s ∗ ownFrag (fragRegs rb • fragTpidr dq tp)) := by
      rw [ownFrag_op]
      exact Iris.BI.sep_mono .rfl Iris.BI.sep_elim_right
    refine hdrop.trans ?_
    have hrel_pre :
        iprop(StateInterp s ∗ ownFrag (fragRegs rb • fragTpidr dq tp)) ⊢
        iprop(⌜MachineRelProp s (fragRegs rb • fragTpidr dq tp)⌝ ∗
          (StateInterp s ∗ ownFrag (fragRegs rb • fragTpidr dq tp))) :=
      assert_pure_l (stateInterp_ownFrag_rel s _)
    refine hrel_pre.trans ?_
    refine pure_sep_elim_l fun hrel0 => ?_
    have hrb : MachineRegs.ofState s = rb := (exclOptRel_op_some_frame_none hrel0.1).2
    have htp : s.tpidrEl0 = tp := by
      have hr2 : MachineRelProp s (fragTpidr dq tp) :=
        machineRelProp_mono hrel0 ⟨_, Iris.CMRA.comm⟩
      have heq : (⟨tp⟩ : DiscreteVal (BitVec 64)) = ⟨s.tpidrEl0⟩ :=
        Iris.toAgree.inj (Iris.OFE.Dist.of_eq (n := 0) hr2.2.1.2)
      cases heq; rfl
    have heval_eq : Program.pureMem.evalInst (.sysReg true 0x5e82#15 rt) s =
        (s.writeReg64 rt tp).advancePC := by
      rw [← htp]
      rfl
    refine (stateInterp_ownFrag_bupd_update
      (s' := Program.pureMem.evalInst (.sysReg true 0x5e82#15 rt) s)
      (b := fragRegs rb • fragTpidr dq tp)
      (b' := fragRegs (rb.writeReg64 rt tp) • fragTpidr dq tp) (fun bf hrel => by
        rw [← Iris.CMRA.assoc] at hrel ⊢
        refine machineRelProp_update_regs ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ hrel
          (by rw [heval_eq]; rfl) (by rw [heval_eq]; exact Nat.le_refl _)
          (by rw [heval_eq]; cases rt <;> rfl) (by rw [heval_eq]; cases rt <;> rfl)
        · rw [heval_eq, MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64, hrb]
        · rw [heval_eq]; rfl
        · rw [heval_eq]; rfl
        · rw [heval_eq]; exact ⟨rfl, rfl⟩
        · rw [heval_eq]; rfl
        · rw [heval_eq]; rfl
        · rw [heval_eq]; rfl
        · rw [heval_eq]; cases rt <;> rfl
        · rw [heval_eq]; cases rt <;> rfl
        · rw [heval_eq]; cases rt <;> rfl)
      (fun h => evalInst_pureMem_userVaMapped _ h)
      (fun h => by rw [heval_eq]; cases rt <;> exact h)).trans ?_
    rw [ownFrag_op]
    apply Iris.BIUpdate.mono
    refine Iris.BI.exists_intro_trans (pc + 4#64) ?_
    have hst' : (Program.pureMem.evalInst (.sysReg true 0x5e82#15 rt) s).status = s.status := by
      rw [heval_eq]; cases rt <;> rfl
    have hpc' : (Program.pureMem.evalInst (.sysReg true 0x5e82#15 rt) s).pc = pc + 4#64 := by
      rw [heval_eq]; cases rt <;> simp [CpuState.advancePC, CpuState.writeReg64, hpc]
    refine pure_sep_intro_l ⟨hst'.trans hrun, hpc'⟩ ?_
    exact Iris.BI.sep_mono .rfl (pure_sep_intro_l rfl .rfl)

/-- `MSR TPIDR_EL0, Xt` (`Instr.sysReg false 0x5e82#15 rt`) step over exclusive
    `fragTpidr (.own 1) oldTp`. -/
theorem step_msr_tpidr {onExit : ProcessOutcome → Prop} {pc : BitVec 64} {word : BitVec 32}
    {rt : Reg} {rb : MachineRegs} {oldTp : BitVec 64}
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some (.sysReg false 0x5e82#15 rt)) :
    iprop(ownFrag (fragCodeAt pc (leBytes32 word)) ∗
      (ownFrag (fragRegs rb) ∗ ownFrag (fragTpidr (.own 1) oldTp)) ∗
      ((ownFrag (fragRegs rb) ∗ ownFrag (fragTpidr (.own 1) (rb.readReg64 rt))) -∗
        ExecAtRaw onExit (pc + 4#64))) ⊢
      ExecAtRaw onExit pc := by
  have h := step_exec_raw (onExit := onExit) (pc := pc) (word := word)
    (inst := .sysReg false 0x5e82#15 rt)
    (P := iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragTpidr (.own 1) oldTp)))
    (Q := fun pc' => iprop(⌜pc' = pc + 4#64⌝ ∗
      (ownFrag (fragRegs rb) ∗ ownFrag (fragTpidr (.own 1) (rb.readReg64 rt)))))
    halign hdec ?_
  · exact (Iris.BI.sep_mono .rfl (Iris.BI.sep_mono .rfl cont_eq_elim)).trans h
  · intro s hrun hpc
    have hdrop :
        iprop(StateInterp s ∗ ownFrag (fragCodeAt pc (leBytes32 word)) ∗
          (ownFrag (fragRegs rb) ∗ ownFrag (fragTpidr (.own 1) oldTp))) ⊢
        iprop(StateInterp s ∗ ownFrag (fragRegs rb • fragTpidr (.own 1) oldTp)) := by
      rw [ownFrag_op]
      exact Iris.BI.sep_mono .rfl Iris.BI.sep_elim_right
    refine hdrop.trans ?_
    have hrel_pre :
        iprop(StateInterp s ∗ ownFrag (fragRegs rb • fragTpidr (.own 1) oldTp)) ⊢
        iprop(⌜MachineRelProp s (fragRegs rb • fragTpidr (.own 1) oldTp)⌝ ∗
          (StateInterp s ∗ ownFrag (fragRegs rb • fragTpidr (.own 1) oldTp))) :=
      assert_pure_l (stateInterp_ownFrag_rel s _)
    refine hrel_pre.trans ?_
    refine pure_sep_elim_l fun hrel0 => ?_
    have hrb : MachineRegs.ofState s = rb := (exclOptRel_op_some_frame_none hrel0.1).2
    have hval : s.readReg64 rt = rb.readReg64 rt := by
      rw [← hrb, MachineRegs.readReg64_ofState]
    have heval_eq : Program.pureMem.evalInst (.sysReg false 0x5e82#15 rt) s =
        ({ s with tpidrEl0 := rb.readReg64 rt }).advancePC := by
      rw [← hval]; rfl
    refine (stateInterp_ownFrag_bupd_update
      (s' := Program.pureMem.evalInst (.sysReg false 0x5e82#15 rt) s)
      (b := fragRegs rb • fragTpidr (.own 1) oldTp)
      (b' := fragRegs rb • fragTpidr (.own 1) (rb.readReg64 rt)) (fun bf hrel => by
        rcases hrel with ⟨hr_regs, hr_tpidr, hr_data, hr_code, hr_anon, hr_brk, hr_phys,
                          hr_fds, hr_fdc, hr_stdin, hr_stdout, hr_stderr, hr_fs,
                          hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
        obtain ⟨hbf_regs, _⟩ := exclOptRel_op_some_frame_none
          (show ExclOptRel (fun r => MachineRegs.ofState s = r) ((fragRegs rb).regs • bf.regs) from hr_regs)
        obtain ⟨hbf_tp, _⟩ := dfracAgreeOptRel_op_own_one_frame_none
          (show DfracAgreeOptRel s.tpidrEl0 ((fragTpidr (.own 1) oldTp).tpidr • bf.tpidr) from hr_tpidr)
        rw [heval_eq]
        refine ⟨?_, ?_, hr_data, hr_code, hr_anon, hr_brk, hr_phys,
                hr_fds, hr_fdc, hr_stdin, hr_stdout, hr_stderr, hr_fs,
                hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
        · show ExclOptRel _ ((fragRegs rb).regs • bf.regs)
          rw [hbf_regs]
          show MachineRegs.ofState ({ s with tpidrEl0 := rb.readReg64 rt }.advancePC) = rb
          exact hrb
        · show DfracAgreeOptRel (rb.readReg64 rt)
            ((fragTpidr (.own 1) (rb.readReg64 rt)).tpidr • bf.tpidr)
          rw [hbf_tp]
          exact ⟨Iris.DFrac.valid_own_one, rfl⟩)
      (fun h => evalInst_pureMem_userVaMapped _ h)
      (fun h => by rw [heval_eq]; exact h)).trans ?_
    rw [ownFrag_op]
    apply Iris.BIUpdate.mono
    refine Iris.BI.exists_intro_trans (pc + 4#64) ?_
    have hst' : (Program.pureMem.evalInst (.sysReg false 0x5e82#15 rt) s).status = .Running := by
      rw [heval_eq]; exact hrun
    have hpc' : (Program.pureMem.evalInst (.sysReg false 0x5e82#15 rt) s).pc = pc + 4#64 := by
      rw [heval_eq, CpuState.advancePC, hpc]
    refine pure_sep_intro_l ⟨hst', hpc'⟩ ?_
    exact Iris.BI.sep_mono .rfl (pure_sep_intro_l rfl .rfl)

/-- Executable code `fragCodeAt addr bs` (`Perm.rx`, which is also readable with `!isLazyFree`)
    entails persistent read-only data `fragPtsTo addr .discard bs` via a basic update, supporting
    literal-pool and jump-table loads inside `.text`. -/
theorem ownFrag_fragCodeAt_to_fragPtsTo_discard (addr : BitVec 64) (bs : List (BitVec 8)) :
    ownFrag (fragCodeAt addr bs) ⊢ |==> ownFrag (fragPtsTo addr .discard bs) := by
  have hupd :
      ownFrag (fragCodeAt addr bs) ⊢
        |==> ownFrag (fragCodeAt addr bs • fragPtsTo addr .discard bs) := by
    apply ownFrag_bupd_update
    intro s bf hrel
    have hr_code0 : MachineRelProp s (fragCodeAt addr bs) := machineRelProp_mono hrel ⟨bf, rfl⟩
    by_cases hlen : bs.length ≤ 2 ^ 64
    · rcases hrel with ⟨hr_regs, hr_tpidr, hr_data, hr_code, hr_anon, hr_brk, hr_phys,
                        hr_fds, hr_fdc, hr_stdin, hr_stdout, hr_stderr, hr_fs,
                        hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
      have hcomm : (fragCodeAt addr bs • fragPtsTo addr .discard bs) • bf =
          fragPtsTo addr .discard bs • (fragCodeAt addr bs • bf) := by
        rw [Iris.CMRA.comm (x := fragCodeAt addr bs), ← Iris.CMRA.assoc]
      rw [hcomm]
      refine ⟨hr_regs, hr_tpidr, ?_, hr_code, hr_anon, hr_brk,
              by show 0 + (fragCodeAt addr bs • bf).physBudget.val ≤ s.physMemAvail; omega,
              hr_fds,
              by show 0 + (fragCodeAt addr bs • bf).fdCredit.val ≤ freeDynamicFds s.fs; omega,
              hr_stdin, hr_stdout, hr_stderr, hr_fs,
              by simpa [fragPtsTo, vaAccount_zero_op] using hr_vas,
              hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
      intro a c hc
      change (fragPtsTo addr .discard bs).dataMem a • (fragCodeAt addr bs • bf).dataMem a = some c at hc
      have hcode_data_none : (fragCodeAt addr bs • bf).dataMem a = bf.dataMem a := rfl
      rw [hcode_data_none] at hc
      by_cases hidx : (a - addr).toNat < bs.length
      · let b_at : BitVec 8 := bs[(a - addr).toNat]'hidx
        have hfp : (fragPtsTo addr .discard bs).dataMem a =
            some (.inr (.discard, Iris.toAgree (DiscreteVal.mk b_at))) := by
          simp only [fragPtsTo, hlen, hidx, ↓reduceIte, ↓reduceDIte, b_at]
        have hfc : (fragCodeAt addr bs).codeMem a =
            some (Iris.toAgree (DiscreteVal.mk b_at)) := by
          simp only [fragCodeAt, hlen, hidx, ↓reduceIte, ↓reduceDIte, b_at]
        obtain ⟨b0, hb0, hperm_rx, hnlf, hr8⟩ := hr_code0.2.2.2.1 a _ hfc
        have hbeq : b_at = b0 := by
          have h := Iris.toAgree.inj (Iris.OFE.Dist.of_eq (n := 0) hb0)
          injection h
        subst hbeq
        rw [hfp] at hc
        cases hbfa : bf.dataMem a with
        | none =>
          rw [hbfa] at hc
          injection hc with hc_eq
          subst hc_eq
          refine ⟨Iris.DFrac.valid_discard, b_at, rfl, hnlf, hr8, ?_⟩
          rw [hperm_rx]; rfl
        | some c2 =>
          rw [hbfa] at hc
          have hdc2 : DataCellRel s.mem a c2 := hr_data a c2 (by rw [hcode_data_none]; exact hbfa)
          rcases c2 with (⟨⟨_ | _ | _⟩⟩ | _) | ⟨dq2, ag2⟩ | _
          · have hp2 : s.mem.perm a = some Perm.rw := hdc2.1
            rw [hperm_rx] at hp2; cases hp2
          · have hp2 : s.mem.perm a = some Perm.protNone := hdc2.1
            rw [hperm_rx] at hp2; cases hp2
          · have hp2 : s.mem.perm a = some Perm.rw := hdc2
            rw [hperm_rx] at hp2; cases hp2
          · exact False.elim hdc2
          · obtain ⟨_, b2, hag2, _, hr8_2, hp2⟩ := hdc2
            cases dq2 with
            | own _ | ownDiscard _ =>
              change s.mem.perm a = some Perm.rw at hp2
              rw [hperm_rx] at hp2; cases hp2
            | discard =>
              subst hag2
              have hb2 : b2 = b_at := hr8_2.symm.trans hr8
              subst hb2
              change some (Iris.Csum.inr
                (Iris.DFrac.discard • Iris.DFrac.discard,
                 Iris.CMRA.op (Iris.toAgree (DiscreteVal.mk b_at)) (Iris.toAgree (DiscreteVal.mk b_at))) : DataCellUR) =
                some c at hc
              injection hc with hc_eq
              subst hc_eq
              have hidem : Iris.CMRA.op (Iris.toAgree (DiscreteVal.mk b_at)) (Iris.toAgree (DiscreteVal.mk b_at)) =
                  Iris.toAgree (DiscreteVal.mk b_at) :=
                Iris.Agree.idemp
              refine ⟨Iris.DFrac.valid_discard, b_at, hidem, hnlf, hr8, ?_⟩
              rw [hperm_rx]; rfl
          · exact False.elim hdc2
      · have hfp : (fragPtsTo addr .discard bs).dataMem a = none := by
          simp only [fragPtsTo, hlen, hidx, ↓reduceIte, ↓reduceDIte]
        rw [hfp] at hc
        exact hr_data a c (by rw [hcode_data_none]; exact hc)
    · exfalso
      have hc0 : (fragCodeAt addr bs).codeMem 0#64 = some badAgreeByte := by
        simp [fragCodeAt, hlen]
      obtain ⟨b0, hb0, _⟩ := hr_code0.2.2.2.1 0#64 badAgreeByte hc0
      have hv : ✓ badAgreeByte := by rw [hb0]; exact Iris.Agree.toAgree_valid
      exact badAgreeByte_not_valid hv
  refine hupd.trans (Iris.BIUpdate.mono ?_)
  rw [ownFrag_op]
  exact Iris.BI.sep_elim_right

/-! ## `SVC #0` Linux AArch64 Syscall Step Soundness (`ExecAtRaw`) -/

/-- Canonical 32-bit machine encoding of `SVC #0` (`0xd4000001`). -/
def svc0Word : BitVec 32 := 0xd4000001#32

theorem decode_svc0Word : Arm64.decode svc0Word = some (.system false 0#16) := rfl

private theorem outputStream_beq_self (st : OutputStream) : (st == st) = true := by
  cases st with
  | stdout => rfl
  | stderr => rfl
  | fd k => change (k == k) = true; simp

theorem traceStreamBytes_append (st : OutputStream) (t1 t2 : List TraceEvent) :
    ProcessOutcome.traceStreamBytes st (t1 ++ t2) =
      ProcessOutcome.traceStreamBytes st t1 ++ ProcessOutcome.traceStreamBytes st t2 := by
  simp [ProcessOutcome.traceStreamBytes, List.filterMap_append]

theorem traceStreamBytes_ofBytes_self (st : OutputStream) (bs : List (BitVec 8)) :
    ProcessOutcome.traceStreamBytes st (TraceEvent.ofBytes st bs) = bs := by
  induction bs with
  | nil => rfl
  | cons b rest ih =>
    simp only [TraceEvent.ofBytes, List.map_cons, ProcessOutcome.traceStreamBytes,
      List.filterMap_cons, outputStream_beq_self]
    exact congrArg (b :: ·) ih

theorem traceStreamBytes_ofBytes_ne {st1 st2 : OutputStream} (hne : (st2 == st1) = false)
    (bs : List (BitVec 8)) :
    ProcessOutcome.traceStreamBytes st1 (TraceEvent.ofBytes st2 bs) = [] := by
  induction bs with
  | nil => rfl
  | cons b rest ih =>
    simp only [TraceEvent.ofBytes, List.map_cons, ProcessOutcome.traceStreamBytes,
      List.filterMap_cons, hne]
    exact ih

/-- `SYS_exit` (`93`) and `SYS_exit_group` (`94`) terminate execution immediately with
    `ProcessOutcome.ofState rb.x0 s`. -/
theorem step_sys_exit {onExit : ProcessOutcome → Prop} {pc : BitVec 64} {rb : MachineRegs}
    {outBytes errBytes : List (BitVec 8)} {dq : Iris.DFrac} {entries : FsPath → Option FsEntry}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_EXIT ∨ rb.x8 = SYS_EXIT_GROUP)
    (hexit : ∀ fs : FsState, fs.entries = entries →
      onExit { exitCode := rb.x0, signal := none, stdout := outBytes, stderr := errBytes, fs := fs }) :
    iprop(ownFrag (fragCodeAt pc (leBytes32 svc0Word)) ∗
      ownFrag (fragRegs rb) ∗
      ownFrag (fragStdout outBytes) ∗
      ownFrag (fragStderr errBytes) ∗
      ownFrag (fragFsEntries dq entries)) ⊢
      ExecAtRaw onExit pc := by
  apply execAtRaw_of_safeRun
  refine Iris.BI.forall_intro fun s => ?_
  apply Iris.BI.wand_intro
  apply Iris.BI.wand_intro
  have hcomb :
      iprop(((ownFrag (fragCodeAt pc (leBytes32 svc0Word)) ∗
        ownFrag (fragRegs rb) ∗
        ownFrag (fragStdout outBytes) ∗
        ownFrag (fragStderr errBytes) ∗
        ownFrag (fragFsEntries dq entries)) ∗
        ⌜s.status = .Running ∧ s.pc = pc⌝) ∗ StateInterp s) ⊢
      iprop(⌜s.status = .Running ∧ s.pc = pc⌝ ∗
        (StateInterp s ∗ ownFrag (fragCodeAt pc (leBytes32 svc0Word) •
          (fragRegs rb • (fragStdout outBytes • (fragStderr errBytes • fragFsEntries dq entries)))))) := by
    rw [ownFrag_op, ownFrag_op, ownFrag_op, ownFrag_op]
    refine (Iris.BI.sep_mono Iris.BI.sep_symm .rfl).trans ?_
    refine Iris.BI.sep_assoc.mp.trans ?_
    exact Iris.BI.sep_mono .rfl Iris.BI.sep_symm
  refine hcomb.trans ?_
  refine pure_sep_elim_l fun ⟨hrun, hpc⟩ => ?_
  refine (stateInterp_ownFrag_rel s _).trans ?_
  refine (Iris.BI.pure_mono (PROP := Iris.UPred WorldUR) ?_).trans Iris.BIUpdate.intro
  intro hrel
  -- Extract fetchMem, rb, outBytes, errBytes, entries
  have hr_code : MachineRelProp s (fragCodeAt pc (leBytes32 svc0Word)) :=
    machineRelProp_mono hrel ⟨_, rfl⟩
  have hrest1 : MachineRelProp s (fragRegs rb • (fragStdout outBytes • (fragStderr errBytes • fragFsEntries dq entries))) :=
    machineRelProp_mono hrel ⟨_, Iris.CMRA.comm⟩
  have hrb : MachineRegs.ofState s = rb :=
    (exclOptRel_op_some_frame_none hrest1.1).2
  have hrest2 : MachineRelProp s (fragStdout outBytes • (fragStderr errBytes • fragFsEntries dq entries)) :=
    machineRelProp_mono hrest1 ⟨_, Iris.CMRA.comm⟩
  have hout : ProcessOutcome.traceStreamBytes .stdout s.trace = outBytes :=
    (exclOptRel_op_some_frame_none (fragStdout outBytes • (fragStderr errBytes • fragFsEntries dq entries) |> fun _ => hrest2.2.2.2.2.2.2.2.2.2.2.1)).2
  have hrest3 : MachineRelProp s (fragStderr errBytes • fragFsEntries dq entries) :=
    machineRelProp_mono hrest2 ⟨_, Iris.CMRA.comm⟩
  have herr : ProcessOutcome.traceStreamBytes .stderr s.trace = errBytes :=
    (exclOptRel_op_some_frame_none hrest3.2.2.2.2.2.2.2.2.2.2.2.1).2
  have hrest4 : MachineRelProp s (fragFsEntries dq entries) :=
    machineRelProp_mono hrest3 ⟨_, Iris.CMRA.comm⟩
  have hent : s.fs.entries = entries := by
    rcases hrest4 with ⟨_, _, _, _, _, _, _, _, _, _, _, _, hr_fs4, _, _, _⟩
    have heq : (⟨entries⟩ : DiscreteVal (FsPath → Option FsEntry)) = ⟨s.fs.entries⟩ :=
      Iris.toAgree.inj (Iris.OFE.Dist.of_eq (n := 0) hr_fs4.2)
    cases heq; rfl
  have hfetch : Program.pureMem.fetchMem s.mem s.pc = some (.system false 0#16) := by
    rw [hpc]
    exact fetchMem_of_fragCodeAt_word (bf := Iris.UCMRA.unit) halign decode_svc0Word (by
      rw [Iris.CMRA.comm, Iris.UCMRA.unit_left_id]
      exact hr_code)
  have hx8 : s.readReg64 Reg.x8 = rb.x8 := by rw [← hrb]; rfl
  have hx0 : s.readReg64 Reg.x0 = rb.x0 := by rw [← hrb]; rfl
  have hstd : Syscall.standard s = s.setStatus (.Exited rb.x0) := by
    have hd : Syscall.standard s = execExit s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execExit s
      rcases hnr with h | h <;> (rw [hx8, h]; rfl)
    rw [hd, execExit, hx0]
  have heval : Program.pureMem.evalInst (.system false 0#16) s = s.setStatus (.Exited rb.x0) := by
    change evalSvc Syscall.standard s = s.setStatus (.Exited rb.x0)
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a _; rw [hstd]; rfl
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  have hmstep : Step Program.pureMem s (s.setStatus (.Exited rb.x0)) := by
    rw [← heval]
    exact Step.exec hrun hfetch
  refine SafeRun.step hrun hmstep (SafeRun.exited rfl ?_)
  show onExit (ProcessOutcome.ofState rb.x0 (s.setStatus (.Exited rb.x0)))
  have htr : (s.setStatus (.Exited rb.x0)).trace = s.trace := rfl
  have hfs : (s.setStatus (.Exited rb.x0)).fs = s.fs := rfl
  simp only [ProcessOutcome.ofState, htr, hfs, hout, herr]
  exact hexit s.fs hent

/-- `SYS_tkill` (`130`, `tid = 1, sig = SIGABRT`) or `SYS_tgkill` (`131`, `tgid = 1, tid = 1,
    sig = SIGABRT`) with unblocked `SIGABRT` (`(mask &&& SIGABRT_BIT) = 0#64`) and `SIG_DFL`
    disposition terminates execution immediately with `.Signaled 6#7` (`exitCode = 134#64`,
    `signal = some 6`). -/
theorem step_sys_tkill_sigabrt_deliver {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {rb : MachineRegs} {acts : BitVec 32 → SigAction} {mask : BitVec 64}
    {outBytes errBytes : List (BitVec 8)} {dq : Iris.DFrac} {entries : FsPath → Option FsEntry}
    (halign : pc.toNat % 4 = 0)
    (hnr : (rb.x8 = SYS_TKILL ∧ rb.x0.truncate 32 = 1#32 ∧ rb.x1.truncate 32 = LINUX_SIGABRT) ∨
           (rb.x8 = SYS_TGKILL ∧ rb.x0.truncate 32 = 1#32 ∧ rb.x1.truncate 32 = 1#32 ∧
             rb.x2.truncate 32 = LINUX_SIGABRT))
    (hdfl : (acts LINUX_SIGABRT).handler = SIG_DFL)
    (hunblk : (mask &&& SIGABRT_BIT) = 0#64)
    (hexit : ∀ fs : FsState, fs.entries = entries →
      onExit { exitCode := 134#64, signal := some 6, stdout := outBytes, stderr := errBytes, fs := fs }) :
    iprop(ownFrag (fragCodeAt pc (leBytes32 svc0Word)) ∗
      ownFrag (fragRegs rb) ∗
      ownFrag (fragSigActions acts) ∗
      ownFrag (fragSigMask mask) ∗
      ownFrag (fragStdout outBytes) ∗
      ownFrag (fragStderr errBytes) ∗
      ownFrag (fragFsEntries dq entries)) ⊢
      ExecAtRaw onExit pc := by
  apply execAtRaw_of_safeRun
  refine Iris.BI.forall_intro fun s => ?_
  apply Iris.BI.wand_intro
  apply Iris.BI.wand_intro
  have hcomb :
      iprop(((ownFrag (fragCodeAt pc (leBytes32 svc0Word)) ∗
        ownFrag (fragRegs rb) ∗
        ownFrag (fragSigActions acts) ∗
        ownFrag (fragSigMask mask) ∗
        ownFrag (fragStdout outBytes) ∗
        ownFrag (fragStderr errBytes) ∗
        ownFrag (fragFsEntries dq entries)) ∗
        ⌜s.status = .Running ∧ s.pc = pc⌝) ∗ StateInterp s) ⊢
      iprop(⌜s.status = .Running ∧ s.pc = pc⌝ ∗
        (StateInterp s ∗ ownFrag (fragCodeAt pc (leBytes32 svc0Word) •
          (fragRegs rb • (fragSigActions acts • (fragSigMask mask •
            (fragStdout outBytes • (fragStderr errBytes • fragFsEntries dq entries)))))))) := by
    rw [ownFrag_op, ownFrag_op, ownFrag_op, ownFrag_op, ownFrag_op, ownFrag_op]
    refine (Iris.BI.sep_mono Iris.BI.sep_symm .rfl).trans ?_
    refine Iris.BI.sep_assoc.mp.trans ?_
    exact Iris.BI.sep_mono .rfl Iris.BI.sep_symm
  refine hcomb.trans ?_
  refine pure_sep_elim_l fun ⟨hrun, hpc⟩ => ?_
  refine (stateInterp_ownFrag_rel s _).trans ?_
  refine (Iris.BI.pure_mono (PROP := Iris.UPred WorldUR) ?_).trans Iris.BIUpdate.intro
  intro hrel
  have hr_code : MachineRelProp s (fragCodeAt pc (leBytes32 svc0Word)) :=
    machineRelProp_mono hrel ⟨_, rfl⟩
  have hrest1 := machineRelProp_mono hrel ⟨_, Iris.CMRA.comm⟩
  have hrb : MachineRegs.ofState s = rb := (exclOptRel_op_some_frame_none hrest1.1).2
  have hrest2 := machineRelProp_mono hrest1 ⟨_, Iris.CMRA.comm⟩
  have hr_sa : MachineRelProp s (fragSigActions acts) := machineRelProp_mono hrest2 ⟨_, rfl⟩
  have hacts : s.sigActions = acts := hr_sa.2.2.2.2.2.2.2.2.2.2.2.2.2.2.1
  have hrest3 := machineRelProp_mono hrest2 ⟨_, Iris.CMRA.comm⟩
  have hr_sm : MachineRelProp s (fragSigMask mask) := machineRelProp_mono hrest3 ⟨_, rfl⟩
  have hmask : s.sigMask = mask := by
    obtain ⟨_, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, hsm0, _⟩ := hr_sm
    exact hsm0
  have hrest4 := machineRelProp_mono hrest3 ⟨_, Iris.CMRA.comm⟩
  have hr_so : MachineRelProp s (fragStdout outBytes) := machineRelProp_mono hrest4 ⟨_, rfl⟩
  have hout : ProcessOutcome.traceStreamBytes .stdout s.trace = outBytes :=
    hr_so.2.2.2.2.2.2.2.2.2.2.1
  have hrest5 := machineRelProp_mono hrest4 ⟨_, Iris.CMRA.comm⟩
  have hr_se : MachineRelProp s (fragStderr errBytes) := machineRelProp_mono hrest5 ⟨_, rfl⟩
  have herr : ProcessOutcome.traceStreamBytes .stderr s.trace = errBytes :=
    hr_se.2.2.2.2.2.2.2.2.2.2.2.1
  have hr_fs : MachineRelProp s (fragFsEntries dq entries) := machineRelProp_mono hrest5 ⟨_, Iris.CMRA.comm⟩
  have hent : s.fs.entries = entries := by
    obtain ⟨_, _, _, _, _, _, _, _, _, _, _, _, hr_fs4, _⟩ := hr_fs
    have heq : (⟨entries⟩ : DiscreteVal (FsPath → Option FsEntry)) = ⟨s.fs.entries⟩ :=
      Iris.toAgree.inj (Iris.OFE.Dist.of_eq (n := 0) hr_fs4.2)
    cases heq; rfl
  have hfetch : Program.pureMem.fetchMem s.mem s.pc = some (.system false 0#16) := by
    rw [hpc]
    exact fetchMem_of_fragCodeAt_word (bf := Iris.UCMRA.unit) halign decode_svc0Word (by
      rw [Iris.CMRA.comm, Iris.UCMRA.unit_left_id]
      exact hr_code)
  have hx8 : s.readReg64 Reg.x8 = rb.x8 := by rw [← hrb]; rfl
  have hx0_32 : s.readReg32 Reg.x0 = rb.x0.truncate 32 := by
    have hx0 : s.readReg64 Reg.x0 = rb.x0 := by rw [← hrb]; rfl
    change (s.readReg64 Reg.x0).truncate 32 = _; rw [hx0]
  have hx1_32 : s.readReg32 Reg.x1 = rb.x1.truncate 32 := by
    have hx1 : s.readReg64 Reg.x1 = rb.x1 := by rw [← hrb]; rfl
    change (s.readReg64 Reg.x1).truncate 32 = _; rw [hx1]
  have hx2_32 : s.readReg32 Reg.x2 = rb.x2.truncate 32 := by
    have hx2 : s.readReg64 Reg.x2 = rb.x2 := by rw [← hrb]; rfl
    change (s.readReg64 Reg.x2).truncate 32 = _; rw [hx2]
  have hdisp : (s.getSigAction LINUX_SIGABRT).handler = SIG_DFL := by
    change (s.sigActions LINUX_SIGABRT).handler = SIG_DFL
    rw [hacts, hdfl]
  have hstd : Syscall.standard s = s.setStatus (.Signaled 6#7) := by
    rcases hnr with ⟨hn, htid, hsig⟩ | ⟨hn, htgid, htid, hsig⟩
    · have hd : Syscall.standard s = execTkill s := by
        change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
          | some (_, h) => h s
          | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execTkill s
        rw [hx8, hn]; rfl
      rw [hd]
      unfold execTkill
      rw [hx0_32, hx1_32, htid, hsig, hmask, show SIGABRT_MASK = SIGABRT_BIT from rfl, hunblk, hdisp]
      rfl
    · have hd : Syscall.standard s = execTgkill s := by
        change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
          | some (_, h) => h s
          | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execTgkill s
        rw [hx8, hn]; rfl
      rw [hd]
      unfold execTgkill
      rw [hx0_32, hx1_32, hx2_32, htgid, htid, hsig, hmask, show SIGABRT_MASK = SIGABRT_BIT from rfl, hunblk, hdisp]
      rfl
  have heval : Program.pureMem.evalInst (.system false 0#16) s = s.setStatus (.Signaled 6#7) := by
    change evalSvc Syscall.standard s = s.setStatus (.Signaled 6#7)
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a _; rw [hstd]; rfl
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  have hmstep : Step Program.pureMem s (s.setStatus (.Signaled 6#7)) := by
    rw [← heval]
    exact Step.exec hrun hfetch
  refine SafeRun.step hrun hmstep (SafeRun.signaled rfl ?_)
  show onExit (ProcessOutcome.ofSignal 6#7 (s.setStatus (.Signaled 6#7)))
  have htr : (s.setStatus (.Signaled 6#7)).trace = s.trace := rfl
  have hfs : (s.setStatus (.Signaled 6#7)).fs = s.fs := rfl
  simp only [ProcessOutcome.ofSignal, htr, hfs, hout, herr]
  exact hexit s.fs hent

/-- `SYS_set_tid_address` (`96`), `SYS_getpid` (`172`), and `SYS_gettid` (`178`) return
    `SIM_TID = 1` in `X0` without touching memory, TLS, or file descriptors. -/
theorem step_sys_tid {onExit : ProcessOutcome → Prop} {pc : BitVec 64} {rb : MachineRegs}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_SET_TID_ADDRESS ∨ rb.x8 = SYS_GETPID ∨ rb.x8 = SYS_GETTID) :
    iprop(ownFrag (fragCodeAt pc (leBytes32 svc0Word)) ∗
      ownFrag (fragRegs rb) ∗
      (ownFrag (fragRegs { rb with x0 := SIM_TID }) -∗ ExecAtRaw onExit (pc + 4#64))) ⊢
      ExecAtRaw onExit pc := by
  refine step_pure_instr halign decode_svc0Word ?_
  intro s hrun hpc hrb
  have hx8 : s.readReg64 Reg.x8 = rb.x8 := by rw [← hrb]; rfl
  have hstd : Syscall.standard s = (s.writeReg64 Reg.x0 SIM_TID).advancePC := by
    change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
      | some (_, h) => h s
      | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = _
    rcases hnr with h96 | h172 | h178
    · rw [hx8, h96]; rfl
    · rw [hx8, h172]; rfl
    · rw [hx8, h178]; rfl
  have heval : Program.pureMem.evalInst (.system false 0#16) s =
      (s.writeReg64 Reg.x0 SIM_TID).advancePC := by
    change evalSvc Syscall.standard s = _
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a _; rw [hstd]; rfl
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  dsimp only
  rw [heval]
  refine ⟨hrun, ?_, ?_, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩
  · simp [CpuState.advancePC, CpuState.writeReg64, hpc]
  · rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64, hrb]; rfl

private theorem allPerm_prefix {m : Memory} {p : Option Perm → Bool} {addr : BitVec 64} {k n : Nat}
    (hk : k ≤ n) (h : m.allPerm p addr n = true) :
    m.allPerm p addr k = true := by
  induction k generalizing addr n with
  | zero => rfl
  | succ k' ih =>
    cases n with
    | zero => omega
    | succ n' =>
      simp only [Mem.allPerm, Bool.and_eq_true] at h ⊢
      exact ⟨h.1, ih (by omega) h.2⟩

private theorem allMetaReadable_prefix {m : Memory} {addr : BitVec 64} {k n : Nat}
    (hk : k ≤ n) (h : m.allMetaReadable addr n = true) :
    m.allMetaReadable addr k = true := by
  induction k generalizing addr n with
  | zero => rfl
  | succ k' ih =>
    cases n with
    | zero => omega
    | succ n' =>
      simp only [Mem.allMetaReadable, Bool.and_eq_true] at h ⊢
      exact ⟨h.1, ih (by omega) h.2⟩

private theorem canRead_prefix {m : Memory} {addr : BitVec 64} {k n : Nat}
    (hk : k ≤ n) (hcr : m.canRead addr n = true) :
    m.canRead addr k = true := by
  simp only [Mem.canRead, Bool.and_eq_true] at hcr ⊢
  exact ⟨allPerm_prefix hk hcr.1, allMetaReadable_prefix hk hcr.2⟩

private theorem readBytes_take_of_le (m : Memory) :
    ∀ (addr : BitVec 64) (k m0 : Nat), k ≤ m0 → m.readBytes addr k = (m.readBytes addr m0).take k
  | _, 0, _, _ => rfl
  | _, _ + 1, 0, h => by omega
  | addr, k + 1, m0 + 1, h =>
    congrArg (m.read8 addr :: ·) (readBytes_take_of_le m (addr + 1#64) k m0 (by omega))

/-- `SYS_write` (`64`) on `stdout` (`W0 = 1`), clamped to `MAX_RW_COUNT`. -/
theorem step_sys_write_stdout_clamped {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {rb : MachineRegs} {dq : Iris.DFrac} {bs outBytes : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_WRITE)
    (hfd : rb.x0.truncate 32 = 1#32)
    (hlen : rb.x2.toNat = bs.length)
    (hzero : bs = [] → rb.x1.toNat ≤ USER_VA_LIMIT := by omega) :
    let n := min bs.length MAX_RW_COUNT
    iprop(ownFrag (fragCodeAt pc (leBytes32 svc0Word)) ∗
      (ownFrag (fragRegs rb) ∗ ownFrag (fragPtsTo rb.x1 dq bs) ∗ ownFrag (fragStdout outBytes)) ∗
      ((ownFrag (fragRegs { rb with x0 := BitVec.ofNat 64 n }) ∗
        ownFrag (fragPtsTo rb.x1 dq bs) ∗
        ownFrag (fragStdout (outBytes ++ bs.take n))) -∗ ExecAtRaw onExit (pc + 4#64))) ⊢
      ExecAtRaw onExit pc := by
  intro n
  have h := step_exec_raw (onExit := onExit) (pc := pc) (word := svc0Word)
    (inst := .system false 0#16)
    (P := iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragPtsTo rb.x1 dq bs) ∗ ownFrag (fragStdout outBytes)))
    (Q := fun pc' => iprop(⌜pc' = pc + 4#64⌝ ∗
      (ownFrag (fragRegs { rb with x0 := BitVec.ofNat 64 n }) ∗
       ownFrag (fragPtsTo rb.x1 dq bs) ∗
       ownFrag (fragStdout (outBytes ++ bs.take n)))))
    halign decode_svc0Word ?_
  · exact (Iris.BI.sep_mono .rfl (Iris.BI.sep_mono .rfl cont_eq_elim)).trans h
  · intro s hrun hpc
    have hdrop :
        iprop(StateInterp s ∗ ownFrag (fragCodeAt pc (leBytes32 svc0Word)) ∗
          (ownFrag (fragRegs rb) ∗ ownFrag (fragPtsTo rb.x1 dq bs) ∗ ownFrag (fragStdout outBytes))) ⊢
        iprop(StateInterp s ∗ ownFrag (fragRegs rb • (fragPtsTo rb.x1 dq bs • fragStdout outBytes))) := by
      rw [ownFrag_op, ownFrag_op]
      exact Iris.BI.sep_mono .rfl Iris.BI.sep_elim_right
    refine hdrop.trans ?_
    refine (assert_pure_l (stateInterp_ownFrag_rel_va s _)).trans ?_
    refine pure_sep_elim_l fun ⟨hva, hrel0⟩ => ?_
    have hrb : MachineRegs.ofState s = rb := (exclOptRel_op_some_frame_none hrel0.1).2
    have hr_pts_op : MachineRelProp s (fragPtsTo rb.x1 dq bs • fragStdout outBytes) :=
      machineRelProp_mono hrel0 ⟨_, Iris.CMRA.comm⟩
    obtain ⟨hlen_u64, hcanRead, hreadBytes, _⟩ := canRead_and_readBytes_of_fragPtsTo hr_pts_op
    have hva_le : rb.x1.toNat + rb.x2.toNat ≤ USER_VA_LIMIT := by
      rw [hlen]
      cases bs with
      | nil => have h0 := hzero rfl; simp only [List.length_nil]; omega
      | cons _ _ => exact va_bound_of_canRead hva (by simp) hlen_u64 hcanRead
    have hn_le : n ≤ bs.length := Nat.min_le_left _ _
    have hcr_n : s.mem.canRead rb.x1 n = true := canRead_prefix hn_le hcanRead
    have hrb_n : s.mem.readBytes rb.x1 n = bs.take n := by
      rw [readBytes_take_of_le s.mem rb.x1 n bs.length hn_le, hreadBytes]
    have hx8 : s.readReg64 Reg.x8 = rb.x8 := by rw [← hrb]; rfl
    have hx0_32 : s.readReg32 Reg.x0 = 1#32 := by
      have hx0 : s.readReg64 Reg.x0 = rb.x0 := by rw [← hrb]; rfl
      change (s.readReg64 Reg.x0).truncate 32 = 1#32
      rw [hx0]; exact hfd
    have hx1 : s.readReg64 Reg.x1 = rb.x1 := by rw [← hrb]; rfl
    have hx2 : s.readReg64 Reg.x2 = rb.x2 := by rw [← hrb]; rfl
    let s_post := ((s.appendTrace (TraceEvent.ofBytes .stdout (bs.take n))).writeReg64
      Reg.x0 (BitVec.ofNat 64 n)).advancePC
    have hstd : Syscall.standard s = s_post := by
      have hd : Syscall.standard s = execWrite s := by
        change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
          | some (_, h) => h s
          | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execWrite s
        rw [hx8, hnr]; rfl
      rw [hd]
      unfold execWrite
      rw [hx0_32, hx1, hx2]
      dsimp only
      have hgt : decide (rb.x1.toNat + rb.x2.toNat > USER_VA_LIMIT) = false :=
        decide_eq_false (by omega)
      simp only [show ((1#32 : BitVec 32).slt 0#32) = false from rfl,
        show ((1#32 : BitVec 32).zeroExtend 64 == 1#64) = true from rfl,
        Bool.true_or, hgt, Bool.false_eq_true, ↓reduceIte]
      by_cases hc0 : (rb.x2 == 0#64) = true
      · have hx2_eq : rb.x2 = 0#64 := eq_of_beq hc0
        have hbs0 : bs.length = 0 := by rw [← hlen, hx2_eq]; rfl
        have hn0 : n = 0 := by simp [n, hbs0]
        simp [hc0, s_post, hn0, CpuState.appendTrace, TraceEvent.ofBytes]
      · simp only [hc0, Bool.false_eq_true, ↓reduceIte, hlen, hcr_n, hrb_n, OutputStream.ofFd, s_post, n]
        rfl
    have heval : Program.pureMem.evalInst (.system false 0#16) s = s_post := by
      change evalSvc Syscall.standard s = s_post
      rw [evalSvc_eq_of_preserves_frozen]
      · exact hstd
      · intro a _; rw [hstd]; rfl
      · rw [hstd]; rfl
      · rw [hstd]; rfl
    refine (stateInterp_ownFrag_bupd_update (s' := Program.pureMem.evalInst (.system false 0#16) s)
      (b := fragRegs rb • (fragPtsTo rb.x1 dq bs • fragStdout outBytes))
      (b' := fragRegs { rb with x0 := BitVec.ofNat 64 n } •
        (fragPtsTo rb.x1 dq bs • fragStdout (outBytes ++ bs.take n))) (fun bf hrel => by
        rw [heval]
        rcases hrel with ⟨hr_r, hr_tp, hr_d, hr_c, hr_v, hr_b, hr_p, hr_f, hr_fc, hr_si, hr_so, hr_se, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
        obtain ⟨hbf_r, _⟩ := exclOptRel_op_some_frame_none
          (show ExclOptRel (fun r => MachineRegs.ofState s = r) ((fragRegs rb).regs • bf.regs) from hr_r)
        obtain ⟨hbf_so, hso_eq⟩ := exclOptRel_op_some_frame_none
          (show ExclOptRel (fun b0 => ProcessOutcome.traceStreamBytes .stdout s.trace = b0)
            ((fragStdout outBytes).stdout • bf.stdout) from hr_so)
        refine ⟨?_, hr_tp, hr_d, hr_c, hr_v, hr_b, hr_p, hr_f, hr_fc, hr_si, ?_, ?_, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
        · show ExclOptRel (fun r => MachineRegs.ofState s_post = r)
            ((fragRegs { rb with x0 := BitVec.ofNat 64 n }).regs • bf.regs)
          rw [hbf_r]
          show MachineRegs.ofState s_post = { rb with x0 := BitVec.ofNat 64 n }
          simp only [s_post, MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
          have htr : MachineRegs.ofState (s.appendTrace (TraceEvent.ofBytes .stdout (bs.take n))) =
              MachineRegs.ofState s := rfl
          rw [htr, hrb]; rfl
        · show ExclOptRel (fun b0 => ProcessOutcome.traceStreamBytes .stdout s_post.trace = b0)
            ((fragStdout (outBytes ++ bs.take n)).stdout • bf.stdout)
          rw [hbf_so]
          show ProcessOutcome.traceStreamBytes .stdout (s.trace ++ TraceEvent.ofBytes .stdout (bs.take n)) =
            outBytes ++ bs.take n
          rw [traceStreamBytes_append, hso_eq, traceStreamBytes_ofBytes_self]
        · show ExclOptRel (fun b0 => ProcessOutcome.traceStreamBytes .stderr s_post.trace = b0) bf.stderr
          have htr_err : ProcessOutcome.traceStreamBytes .stderr s_post.trace =
              ProcessOutcome.traceStreamBytes .stderr s.trace := by
            show ProcessOutcome.traceStreamBytes .stderr (s.trace ++ TraceEvent.ofBytes .stdout (bs.take n)) = _
            rw [traceStreamBytes_append, traceStreamBytes_ofBytes_ne rfl, List.append_nil]
          rw [htr_err]
          exact hr_se)
      (fun h => evalInst_pureMem_userVaMapped _ h)
      (fun h => by rw [heval]; exact h)).trans ?_
    rw [ownFrag_op, ownFrag_op]
    apply Iris.BIUpdate.mono
    refine Iris.BI.exists_intro_trans (pc + 4#64) ?_
    rw [heval]
    refine pure_sep_intro_l ⟨hrun, by simp [s_post, CpuState.advancePC, CpuState.writeReg64, CpuState.appendTrace, hpc]⟩ ?_
    exact Iris.BI.sep_mono .rfl (pure_sep_intro_l rfl .rfl)

/-- `SYS_write` (`64`) on `stdout` (`W0 = 1`) reads `fragPtsTo rb.x1 dq bs` (for ANY fraction `dq`,
    including `.discard`) and appends `bs` to `fragStdout`. -/
theorem step_sys_write_stdout {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {rb : MachineRegs} {dq : Iris.DFrac} {bs outBytes : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_WRITE)
    (hfd : rb.x0.truncate 32 = 1#32)
    (hlen : rb.x2.toNat = bs.length)
    (hmax : bs.length ≤ MAX_RW_COUNT := by omega)
    (hzero : bs = [] → rb.x1.toNat ≤ USER_VA_LIMIT := by omega) :
    iprop(ownFrag (fragCodeAt pc (leBytes32 svc0Word)) ∗
      (ownFrag (fragRegs rb) ∗ ownFrag (fragPtsTo rb.x1 dq bs) ∗ ownFrag (fragStdout outBytes)) ∗
      ((ownFrag (fragRegs { rb with x0 := rb.x2 }) ∗
        ownFrag (fragPtsTo rb.x1 dq bs) ∗
        ownFrag (fragStdout (outBytes ++ bs))) -∗ ExecAtRaw onExit (pc + 4#64))) ⊢
      ExecAtRaw onExit pc := by
  have hcl := step_sys_write_stdout_clamped (onExit := onExit) (dq := dq) (outBytes := outBytes)
    halign hnr hfd hlen hzero
  dsimp only at hcl
  have hn : min bs.length MAX_RW_COUNT = bs.length := Nat.min_eq_left hmax
  have htake : bs.take (min bs.length MAX_RW_COUNT) = bs := by rw [hn, List.take_length]
  have hx2 : BitVec.ofNat 64 (min bs.length MAX_RW_COUNT) = rb.x2 := by
    rw [hn, ← hlen, BitVec.ofNat_toNat, BitVec.setWidth_eq]
  rwa [htake, hx2] at hcl

/-- `SYS_write` (`64`) on `stderr` (`W0 = 2`), clamped to `MAX_RW_COUNT`. -/
theorem step_sys_write_stderr_clamped {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {rb : MachineRegs} {dq : Iris.DFrac} {bs errBytes : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_WRITE)
    (hfd : rb.x0.truncate 32 = 2#32)
    (hlen : rb.x2.toNat = bs.length)
    (hzero : bs = [] → rb.x1.toNat ≤ USER_VA_LIMIT := by omega) :
    let n := min bs.length MAX_RW_COUNT
    iprop(ownFrag (fragCodeAt pc (leBytes32 svc0Word)) ∗
      (ownFrag (fragRegs rb) ∗ ownFrag (fragPtsTo rb.x1 dq bs) ∗ ownFrag (fragStderr errBytes)) ∗
      ((ownFrag (fragRegs { rb with x0 := BitVec.ofNat 64 n }) ∗
        ownFrag (fragPtsTo rb.x1 dq bs) ∗
        ownFrag (fragStderr (errBytes ++ bs.take n))) -∗ ExecAtRaw onExit (pc + 4#64))) ⊢
      ExecAtRaw onExit pc := by
  intro n
  have h := step_exec_raw (onExit := onExit) (pc := pc) (word := svc0Word)
    (inst := .system false 0#16)
    (P := iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragPtsTo rb.x1 dq bs) ∗ ownFrag (fragStderr errBytes)))
    (Q := fun pc' => iprop(⌜pc' = pc + 4#64⌝ ∗
      (ownFrag (fragRegs { rb with x0 := BitVec.ofNat 64 n }) ∗
       ownFrag (fragPtsTo rb.x1 dq bs) ∗
       ownFrag (fragStderr (errBytes ++ bs.take n)))))
    halign decode_svc0Word ?_
  · exact (Iris.BI.sep_mono .rfl (Iris.BI.sep_mono .rfl cont_eq_elim)).trans h
  · intro s hrun hpc
    have hdrop :
        iprop(StateInterp s ∗ ownFrag (fragCodeAt pc (leBytes32 svc0Word)) ∗
          (ownFrag (fragRegs rb) ∗ ownFrag (fragPtsTo rb.x1 dq bs) ∗ ownFrag (fragStderr errBytes))) ⊢
        iprop(StateInterp s ∗ ownFrag (fragRegs rb • (fragPtsTo rb.x1 dq bs • fragStderr errBytes))) := by
      rw [ownFrag_op, ownFrag_op]
      exact Iris.BI.sep_mono .rfl Iris.BI.sep_elim_right
    refine hdrop.trans ?_
    refine (assert_pure_l (stateInterp_ownFrag_rel_va s _)).trans ?_
    refine pure_sep_elim_l fun ⟨hva, hrel0⟩ => ?_
    have hrb : MachineRegs.ofState s = rb := (exclOptRel_op_some_frame_none hrel0.1).2
    have hr_pts_op : MachineRelProp s (fragPtsTo rb.x1 dq bs • fragStderr errBytes) :=
      machineRelProp_mono hrel0 ⟨_, Iris.CMRA.comm⟩
    obtain ⟨hlen_u64, hcanRead, hreadBytes, _⟩ := canRead_and_readBytes_of_fragPtsTo hr_pts_op
    have hva_le : rb.x1.toNat + rb.x2.toNat ≤ USER_VA_LIMIT := by
      rw [hlen]
      cases bs with
      | nil => have h0 := hzero rfl; simp only [List.length_nil]; omega
      | cons _ _ => exact va_bound_of_canRead hva (by simp) hlen_u64 hcanRead
    have hn_le : n ≤ bs.length := Nat.min_le_left _ _
    have hcr_n : s.mem.canRead rb.x1 n = true := canRead_prefix hn_le hcanRead
    have hrb_n : s.mem.readBytes rb.x1 n = bs.take n := by
      rw [readBytes_take_of_le s.mem rb.x1 n bs.length hn_le, hreadBytes]
    have hx8 : s.readReg64 Reg.x8 = rb.x8 := by rw [← hrb]; rfl
    have hx0_32 : s.readReg32 Reg.x0 = 2#32 := by
      have hx0 : s.readReg64 Reg.x0 = rb.x0 := by rw [← hrb]; rfl
      change (s.readReg64 Reg.x0).truncate 32 = 2#32
      rw [hx0]; exact hfd
    have hx1 : s.readReg64 Reg.x1 = rb.x1 := by rw [← hrb]; rfl
    have hx2 : s.readReg64 Reg.x2 = rb.x2 := by rw [← hrb]; rfl
    let s_post := ((s.appendTrace (TraceEvent.ofBytes .stderr (bs.take n))).writeReg64
      Reg.x0 (BitVec.ofNat 64 n)).advancePC
    have hstd : Syscall.standard s = s_post := by
      have hd : Syscall.standard s = execWrite s := by
        change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
          | some (_, h) => h s
          | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execWrite s
        rw [hx8, hnr]; rfl
      rw [hd]
      unfold execWrite
      rw [hx0_32, hx1, hx2]
      dsimp only
      have hgt : decide (rb.x1.toNat + rb.x2.toNat > USER_VA_LIMIT) = false :=
        decide_eq_false (by omega)
      simp only [show ((2#32 : BitVec 32).slt 0#32) = false from rfl,
        show ((2#32 : BitVec 32).zeroExtend 64 == 1#64) = false from rfl,
        show ((2#32 : BitVec 32).zeroExtend 64 == 2#64) = true from rfl,
        Bool.false_or, hgt, Bool.false_eq_true, ↓reduceIte]
      by_cases hc0 : (rb.x2 == 0#64) = true
      · have hx2_eq : rb.x2 = 0#64 := eq_of_beq hc0
        have hbs0 : bs.length = 0 := by rw [← hlen, hx2_eq]; rfl
        have hn0 : n = 0 := by simp [n, hbs0]
        simp [hc0, s_post, hn0, CpuState.appendTrace, TraceEvent.ofBytes]
      · simp only [hc0, Bool.false_eq_true, ↓reduceIte, hlen, hcr_n, hrb_n, OutputStream.ofFd, s_post, n]
        rfl
    have heval : Program.pureMem.evalInst (.system false 0#16) s = s_post := by
      change evalSvc Syscall.standard s = s_post
      rw [evalSvc_eq_of_preserves_frozen]
      · exact hstd
      · intro a _; rw [hstd]; rfl
      · rw [hstd]; rfl
      · rw [hstd]; rfl
    refine (stateInterp_ownFrag_bupd_update (s' := Program.pureMem.evalInst (.system false 0#16) s)
      (b := fragRegs rb • (fragPtsTo rb.x1 dq bs • fragStderr errBytes))
      (b' := fragRegs { rb with x0 := BitVec.ofNat 64 n } •
        (fragPtsTo rb.x1 dq bs • fragStderr (errBytes ++ bs.take n))) (fun bf hrel => by
        rw [heval]
        rcases hrel with ⟨hr_r, hr_tp, hr_d, hr_c, hr_v, hr_b, hr_p, hr_f, hr_fc, hr_si, hr_so, hr_se, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
        obtain ⟨hbf_r, _⟩ := exclOptRel_op_some_frame_none
          (show ExclOptRel (fun r => MachineRegs.ofState s = r) ((fragRegs rb).regs • bf.regs) from hr_r)
        obtain ⟨hbf_se, hse_eq⟩ := exclOptRel_op_some_frame_none
          (show ExclOptRel (fun b0 => ProcessOutcome.traceStreamBytes .stderr s.trace = b0)
            ((fragStderr errBytes).stderr • bf.stderr) from hr_se)
        refine ⟨?_, hr_tp, hr_d, hr_c, hr_v, hr_b, hr_p, hr_f, hr_fc, hr_si, ?_, ?_, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
        · show ExclOptRel (fun r => MachineRegs.ofState s_post = r)
            ((fragRegs { rb with x0 := BitVec.ofNat 64 n }).regs • bf.regs)
          rw [hbf_r]
          show MachineRegs.ofState s_post = { rb with x0 := BitVec.ofNat 64 n }
          simp only [s_post, MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
          have htr : MachineRegs.ofState (s.appendTrace (TraceEvent.ofBytes .stderr (bs.take n))) =
              MachineRegs.ofState s := rfl
          rw [htr, hrb]; rfl
        · show ExclOptRel (fun b0 => ProcessOutcome.traceStreamBytes .stdout s_post.trace = b0) bf.stdout
          have htr_out : ProcessOutcome.traceStreamBytes .stdout s_post.trace =
              ProcessOutcome.traceStreamBytes .stdout s.trace := by
            show ProcessOutcome.traceStreamBytes .stdout (s.trace ++ TraceEvent.ofBytes .stderr (bs.take n)) = _
            rw [traceStreamBytes_append, traceStreamBytes_ofBytes_ne rfl, List.append_nil]
          rw [htr_out]
          exact hr_so
        · show ExclOptRel (fun b0 => ProcessOutcome.traceStreamBytes .stderr s_post.trace = b0)
            ((fragStderr (errBytes ++ bs.take n)).stderr • bf.stderr)
          rw [hbf_se]
          show ProcessOutcome.traceStreamBytes .stderr (s.trace ++ TraceEvent.ofBytes .stderr (bs.take n)) =
            errBytes ++ bs.take n
          rw [traceStreamBytes_append, hse_eq, traceStreamBytes_ofBytes_self])
      (fun h => evalInst_pureMem_userVaMapped _ h)
      (fun h => by rw [heval]; exact h)).trans ?_
    rw [ownFrag_op, ownFrag_op]
    apply Iris.BIUpdate.mono
    refine Iris.BI.exists_intro_trans (pc + 4#64) ?_
    rw [heval]
    refine pure_sep_intro_l ⟨hrun, by simp [s_post, CpuState.advancePC, CpuState.writeReg64, CpuState.appendTrace, hpc]⟩ ?_
    exact Iris.BI.sep_mono .rfl (pure_sep_intro_l rfl .rfl)

/-- `SYS_write` (`64`) on `stderr` (`W0 = 2`) reads `fragPtsTo rb.x1 dq bs` (for ANY fraction `dq`,
    including `.discard`) and appends `bs` to `fragStderr`. -/
theorem step_sys_write_stderr {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {rb : MachineRegs} {dq : Iris.DFrac} {bs errBytes : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_WRITE)
    (hfd : rb.x0.truncate 32 = 2#32)
    (hlen : rb.x2.toNat = bs.length)
    (hmax : bs.length ≤ MAX_RW_COUNT := by omega)
    (hzero : bs = [] → rb.x1.toNat ≤ USER_VA_LIMIT := by omega) :
    iprop(ownFrag (fragCodeAt pc (leBytes32 svc0Word)) ∗
      (ownFrag (fragRegs rb) ∗ ownFrag (fragPtsTo rb.x1 dq bs) ∗ ownFrag (fragStderr errBytes)) ∗
      ((ownFrag (fragRegs { rb with x0 := rb.x2 }) ∗
        ownFrag (fragPtsTo rb.x1 dq bs) ∗
        ownFrag (fragStderr (errBytes ++ bs))) -∗ ExecAtRaw onExit (pc + 4#64))) ⊢
      ExecAtRaw onExit pc := by
  have hcl := step_sys_write_stderr_clamped (onExit := onExit) (dq := dq) (errBytes := errBytes)
    halign hnr hfd hlen hzero
  dsimp only at hcl
  have hn : min bs.length MAX_RW_COUNT = bs.length := Nat.min_eq_left hmax
  have htake : bs.take (min bs.length MAX_RW_COUNT) = bs := by rw [hn, List.take_length]
  have hx2 : BitVec.ofNat 64 (min bs.length MAX_RW_COUNT) = rb.x2 := by
    rw [hn, ← hlen, BitVec.ofNat_toNat, BitVec.setWidth_eq]
  rwa [htake, hx2] at hcl

private theorem canWrite_prefix {m : Memory} {addr : BitVec 64} {k n : Nat}
    (hk : k ≤ n) (hcw : m.canWrite addr n = true) :
    m.canWrite addr k = true := by
  induction k generalizing addr n with
  | zero => rfl
  | succ k' ih =>
    cases n with
    | zero => omega
    | succ n' =>
      simp only [Mem.canWrite, Mem.allPerm, Bool.and_eq_true] at hcw ⊢
      exact ⟨hcw.1, ih (by omega) hcw.2⟩

private theorem freeDynamicFds_setFd_zero (fs : FsState) (e : Option FdEntry) :
    freeDynamicFds (fs.setFd 0#64 e) = freeDynamicFds fs := by
  unfold freeDynamicFds
  apply List.countP_congr
  intro i hi
  have hlt : i < FsState.maxOpenFds - 3 := List.mem_range.mp hi
  have hne : BitVec.ofNat 64 (i + 3) ≠ 0#64 := by
    intro heq
    have hval : (BitVec.ofNat 64 (i + 3)).toNat = (0#64).toNat :=
      congrArg BitVec.toNat heq
    simp only [BitVec.toNat_ofNat, FsState.maxOpenFds] at hlt hval
    omega
  simp [FsState.setFd, hne]

private theorem bupd_frame_left_raw {P Q : Iris.UPred WorldUR} :
    iprop(P ∗ |==> Q) ⊢ |==> iprop(P ∗ Q) :=
  Iris.BI.sep_symm.trans (Iris.BIUpdate.frame_right.trans (Iris.BIUpdate.mono Iris.BI.sep_symm))

/-- `SYS_read` (`63`) on `stdin` (`W0 = 0`) clamps the requested count to
    `n := min rb.x2.toNat MAX_RW_COUNT`, reads `chunk := rem.take n` bytes into
    `fragPtsToUninit rb.x1 rb.x2.toNat`, producing initialized `fragPtsTo rb.x1 (.own 1) chunk`,
    preserving the unwritten tail `fragPtsToUninit (rb.x1 + chunk.length) (rb.x2.toNat - chunk.length)`,
    advancing `fragStdin` to `rem.drop n`, and returning `chunk.length` in `X0`. -/
theorem step_sys_read_stdin_clamped {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {rb : MachineRegs} {rem : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_READ)
    (hfd : rb.x0.truncate 32 = 0#32)
    (hzero : rb.x2 = 0#64 → rb.x1.toNat ≤ USER_VA_LIMIT := by omega) :
    let n := min rb.x2.toNat MAX_RW_COUNT
    let chunk := rem.take n
    iprop(ownFrag (fragCodeAt pc (leBytes32 svc0Word)) ∗
      (ownFrag (fragRegs rb) ∗
       ownFrag (fragPtsToUninit rb.x1 rb.x2.toNat) ∗
       ownFrag (fragStdin rem)) ∗
      ((ownFrag (fragRegs { rb with x0 := BitVec.ofNat 64 chunk.length }) ∗
        ownFrag (fragPtsTo rb.x1 (.own 1) chunk) ∗
        ownFrag (fragPtsToUninit (rb.x1 + BitVec.ofNat 64 chunk.length) (rb.x2.toNat - chunk.length)) ∗
        ownFrag (fragStdin (rem.drop n))) -∗ ExecAtRaw onExit (pc + 4#64))) ⊢
      ExecAtRaw onExit pc := by
  intro n chunk
  have h := step_exec_raw (onExit := onExit) (pc := pc) (word := svc0Word)
    (inst := .system false 0#16)
    (P := iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragPtsToUninit rb.x1 rb.x2.toNat) ∗ ownFrag (fragStdin rem)))
    (Q := fun pc' => iprop(⌜pc' = pc + 4#64⌝ ∗
      (ownFrag (fragRegs { rb with x0 := BitVec.ofNat 64 chunk.length }) ∗
       ownFrag (fragPtsTo rb.x1 (.own 1) chunk) ∗
       ownFrag (fragPtsToUninit (rb.x1 + BitVec.ofNat 64 chunk.length) (rb.x2.toNat - chunk.length)) ∗
       ownFrag (fragStdin (rem.drop n)))))
    halign decode_svc0Word ?_
  · exact (Iris.BI.sep_mono .rfl (Iris.BI.sep_mono .rfl cont_eq_elim)).trans h
  · intro s hrun hpc
    have hdrop :
        iprop(StateInterp s ∗ ownFrag (fragCodeAt pc (leBytes32 svc0Word)) ∗
          (ownFrag (fragRegs rb) ∗ ownFrag (fragPtsToUninit rb.x1 rb.x2.toNat) ∗ ownFrag (fragStdin rem))) ⊢
        iprop(StateInterp s ∗ ownFrag (fragRegs rb • (fragPtsToUninit rb.x1 rb.x2.toNat • fragStdin rem))) := by
      rw [ownFrag_op, ownFrag_op]
      exact Iris.BI.sep_mono .rfl Iris.BI.sep_elim_right
    refine hdrop.trans ?_
    refine (assert_pure_l (stateInterp_ownFrag_rel_va s _)).trans ?_
    refine pure_sep_elim_l fun ⟨hva, hrel0⟩ => ?_
    have hrb : MachineRegs.ofState s = rb := (exclOptRel_op_some_frame_none hrel0.1).2
    have hr_uninit_op : MachineRelProp s (fragPtsToUninit rb.x1 rb.x2.toNat • fragStdin rem) :=
      machineRelProp_mono hrel0 ⟨_, Iris.CMRA.comm⟩
    obtain ⟨hlen_u64, hcw_full⟩ := canWrite_of_fragPtsToUninit hr_uninit_op
    have hva_le : rb.x1.toNat + rb.x2.toNat ≤ USER_VA_LIMIT := by
      by_cases hc0 : rb.x2 = 0#64
      · have h0 := hzero hc0; rw [hc0]; simp only [BitVec.toNat_ofNat]; omega
      · have hpos : 0 < rb.x2.toNat := by
          apply Nat.pos_of_ne_zero
          intro hz
          exact hc0 (BitVec.eq_of_toNat_eq hz)
        exact va_bound_of_canWrite hva hpos hlen_u64 hcw_full
    have hr_stdin : MachineRelProp s (fragStdin rem) :=
      machineRelProp_mono hr_uninit_op ⟨_, Iris.CMRA.comm⟩
    obtain ⟨pos, hfd0, hdrop_pos⟩ :
        ∃ pos : Nat, s.fs.fds 0#64 = some (stdioStdinFd pos) ∧ s.fs.stdin.drop pos = rem :=
      hr_stdin.2.2.2.2.2.2.2.2.2.1
    have hchunk_le : chunk.length ≤ rb.x2.toNat := by
      simp only [chunk, n, List.length_take]
      exact Nat.le_trans (Nat.min_le_left _ _) (Nat.min_le_left _ _)
    have hcw_chunk : s.mem.canWrite rb.x1 chunk.length = true :=
      canWrite_prefix hchunk_le hcw_full
    have hx8 : s.readReg64 Reg.x8 = rb.x8 := by rw [← hrb]; rfl
    have hx0_32 : s.readReg32 Reg.x0 = 0#32 := by
      have hx0 : s.readReg64 Reg.x0 = rb.x0 := by rw [← hrb]; rfl
      change (s.readReg64 Reg.x0).truncate 32 = 0#32
      rw [hx0]; exact hfd
    have hx1 : s.readReg64 Reg.x1 = rb.x1 := by rw [← hrb]; rfl
    have hx2 : s.readReg64 Reg.x2 = rb.x2 := by rw [← hrb]; rfl
    let s1 := s.setMem (s.mem.writeBytes rb.x1 chunk)
    let s_post := ((s1.setFs (s1.fs.setFd 0#64 (some (stdioStdinFd (pos + chunk.length))))).writeReg64
      Reg.x0 (BitVec.ofNat 64 chunk.length)).advancePC
    have hstd : Syscall.standard s = s_post := by
      have hd : Syscall.standard s = execRead s := by
        change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
          | some (_, h) => h s
          | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execRead s
        rw [hx8, hnr]; rfl
      rw [hd]
      unfold execRead execReadCommon
      rw [hx0_32, hx1, hx2]
      dsimp only
      have hfd_zero : (0#32 : BitVec 32).zeroExtend 64 = 0#64 := rfl
      have hcond2 : ((0#32 : BitVec 32).slt 0#32) = false := rfl
      rw [hcond2, hfd_zero, hfd0]
      have hdir : (FdKind.stdio == FdKind.localDir) = false := rfl
      have hst : (FdKind.stdio == FdKind.stdio) = true := rfl
      have hlf : (FdKind.stdio == FdKind.localFile) = false := rfl
      have hgt : decide (rb.x1.toNat + rb.x2.toNat > USER_VA_LIMIT) = false :=
        decide_eq_false (by omega)
      simp only [stdioStdinFd, FdAccessMode.canRead, FsState.fdBytes, hdir, hst, hlf, hgt,
        Bool.false_and, Bool.true_and, Bool.or_true, Bool.not_false, Bool.not_true,
        Bool.false_eq_true, ↓reduceIte]
      simp only [hdrop_pos, hcw_chunk, ↓reduceIte, s_post, s1, chunk, n, stdioStdinFd]
    have heval : Program.pureMem.evalInst (.system false 0#16) s = s_post := by
      change evalSvc Syscall.standard s = s_post
      rw [evalSvc_eq_of_preserves_frozen]
      · exact hstd
      · intro a hf
        rw [hstd]
        exact writeBytes_preserves_frozen hcw_chunk a hf
      · rw [hstd]; rfl
      · rw [hstd]; rfl
    have hsplit_uninit :
        fragPtsToUninit rb.x1 rb.x2.toNat =
          fragPtsToUninit rb.x1 chunk.length •
            fragPtsToUninit (rb.x1 + BitVec.ofNat 64 chunk.length) (rb.x2.toNat - chunk.length) := by
      have hsum : chunk.length + (rb.x2.toNat - chunk.length) = rb.x2.toNat :=
        Nat.add_sub_of_le hchunk_le
      rw [← fragPtsToUninit_add (by omega), hsum]
    rw [hsplit_uninit]
    let remUninit := fragPtsToUninit (rb.x1 + BitVec.ofNat 64 chunk.length) (rb.x2.toNat - chunk.length)
    refine (stateInterp_ownFrag_bupd_update (s' := Program.pureMem.evalInst (.system false 0#16) s)
      (b := fragRegs rb • ((fragPtsToUninit rb.x1 chunk.length • remUninit) • fragStdin rem))
      (b' := fragRegs { rb with x0 := BitVec.ofNat 64 chunk.length } •
        (fragPtsTo rb.x1 (.own 1) chunk • (remUninit • fragStdin (rem.drop n)))) (fun bf hrel => by
        rw [heval]
        have hreassoc1 :
            (fragRegs rb • ((fragPtsToUninit rb.x1 chunk.length • remUninit) • fragStdin rem)) • bf =
              fragPtsToUninit rb.x1 chunk.length •
                (fragRegs rb • (remUninit • (fragStdin rem • bf))) := by
          simp only [Iris.CMRA.assoc]
          rw [Iris.CMRA.comm (x := fragRegs rb) (y := fragPtsToUninit rb.x1 chunk.length)]
        rw [hreassoc1] at hrel
        have hmem_upd := machineRelProp_setMem_writeBytes_uninit (s := s) (ea := rb.x1)
          (newBs := chunk) (bf := fragRegs rb • (remUninit • (fragStdin rem • bf))) hrel
        have hreassoc2 :
            (fragRegs { rb with x0 := BitVec.ofNat 64 chunk.length } •
              (fragPtsTo rb.x1 (.own 1) chunk • (remUninit • fragStdin (rem.drop n)))) • bf =
              fragPtsTo rb.x1 (.own 1) chunk •
                (fragRegs { rb with x0 := BitVec.ofNat 64 chunk.length } •
                  (remUninit • (fragStdin (rem.drop n) • bf))) := by
          simp only [Iris.CMRA.assoc]
          rw [Iris.CMRA.comm (x := fragRegs { rb with x0 := BitVec.ofNat 64 chunk.length })
            (y := fragPtsTo rb.x1 (.own 1) chunk)]
        rw [hreassoc2]
        rcases hmem_upd with ⟨hr_r, hr_tp, hr_d, hr_c, hr_v, hr_b, hr_p, hr_f, hr_fc, hr_si, hr_so, hr_se, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
        have hregs_eq :
            (fragPtsTo rb.x1 (.own 1) chunk •
              (fragRegs rb • (remUninit • (fragStdin rem • bf)))).regs =
            (fragRegs rb).regs • bf.regs := rfl
        rw [hregs_eq] at hr_r
        obtain ⟨hbf_r, _⟩ := exclOptRel_op_some_frame_none hr_r
        have hsi_eq :
            (fragPtsTo rb.x1 (.own 1) chunk •
              (fragRegs rb • (remUninit • (fragStdin rem • bf)))).stdin =
            (fragStdin rem).stdin • bf.stdin := rfl
        rw [hsi_eq] at hr_si
        obtain ⟨hbf_si, _⟩ := exclOptRel_op_some_frame_none hr_si
        refine ⟨?_, hr_tp, hr_d, hr_c, hr_v, hr_b, hr_p, ?_, ?_, ?_, hr_so, hr_se, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
        · show ExclOptRel (fun r => MachineRegs.ofState s_post = r)
            ((fragRegs { rb with x0 := BitVec.ofNat 64 chunk.length }).regs • bf.regs)
          rw [hbf_r]
          show MachineRegs.ofState s_post = { rb with x0 := BitVec.ofNat 64 chunk.length }
          simp only [s_post, MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
          have hs1_r : MachineRegs.ofState (s1.setFs (s1.fs.setFd 0#64 (some (stdioStdinFd (pos + chunk.length))))) =
              MachineRegs.ofState s := rfl
          rw [hs1_r, hrb]; rfl
        · intro fd x hfd_x
          obtain ⟨hne0, hdq_x, entry, hag_x, hsfd⟩ := hr_f fd x hfd_x
          refine ⟨hne0, hdq_x, entry, hag_x, ?_⟩
          show (s1.fs.setFd 0#64 (some (stdioStdinFd (pos + chunk.length)))).fds fd = some entry
          have hbeq_f : (fd == 0#64) = false := Bool.eq_false_iff.mpr fun h => hne0 (eq_of_beq h)
          simp only [FsState.setFd, hbeq_f]
          exact hsfd
        · show _ ≤ freeDynamicFds (s1.fs.setFd 0#64 (some (stdioStdinFd (pos + chunk.length))))
          rw [freeDynamicFds_setFd_zero]
          exact hr_fc
        · show ExclOptRel (fun r => ∃ pos0, s_post.fs.fds 0#64 = some (stdioStdinFd pos0) ∧
              s_post.fs.stdin.drop pos0 = r)
            ((fragStdin (rem.drop n)).stdin • bf.stdin)
          rw [hbf_si]
          refine ⟨pos + chunk.length, rfl, ?_⟩
          show s.fs.stdin.drop (pos + chunk.length) = rem.drop n
          rw [← List.drop_drop, hdrop_pos]
          simp only [chunk, List.length_take]
          by_cases hle : n ≤ rem.length
          · rw [Nat.min_eq_left hle]
          · rw [Nat.min_eq_right (by omega), List.drop_length, List.drop_of_length_le (by omega)])
      (fun h => evalInst_pureMem_userVaMapped _ h)
      (fun h => by rw [heval]; exact h)).trans ?_
    rw [ownFrag_op, ownFrag_op, ownFrag_op]
    apply Iris.BIUpdate.mono
    refine Iris.BI.exists_intro_trans (pc + 4#64) ?_
    rw [heval]
    refine pure_sep_intro_l ⟨hrun, by simp [s_post, CpuState.advancePC, CpuState.writeReg64, CpuState.setFs, s1, CpuState.setMem, hpc]⟩ ?_
    exact Iris.BI.sep_mono .rfl (pure_sep_intro_l rfl .rfl)

/-- `SYS_read` (`63`) on `stdin` (`W0 = 0`) reads `chunk := rem.take rb.x2.toNat` bytes into
    `fragPtsToUninit rb.x1 rb.x2.toNat`, producing initialized `fragPtsTo rb.x1 (.own 1) chunk`,
    preserving the unwritten tail `fragPtsToUninit (rb.x1 + chunk.length) (rb.x2.toNat - chunk.length)`,
    advancing `fragStdin` to `rem.drop rb.x2.toNat`, and returning `chunk.length` in `X0`. -/
theorem step_sys_read_stdin {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {rb : MachineRegs} {rem : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_READ)
    (hfd : rb.x0.truncate 32 = 0#32)
    (hmax : rb.x2.toNat ≤ MAX_RW_COUNT := by omega)
    (hzero : rb.x2 = 0#64 → rb.x1.toNat ≤ USER_VA_LIMIT := by omega) :
    let chunk := rem.take rb.x2.toNat
    iprop(ownFrag (fragCodeAt pc (leBytes32 svc0Word)) ∗
      (ownFrag (fragRegs rb) ∗
       ownFrag (fragPtsToUninit rb.x1 rb.x2.toNat) ∗
       ownFrag (fragStdin rem)) ∗
      ((ownFrag (fragRegs { rb with x0 := BitVec.ofNat 64 chunk.length }) ∗
        ownFrag (fragPtsTo rb.x1 (.own 1) chunk) ∗
        ownFrag (fragPtsToUninit (rb.x1 + BitVec.ofNat 64 chunk.length) (rb.x2.toNat - chunk.length)) ∗
        ownFrag (fragStdin (rem.drop rb.x2.toNat))) -∗ ExecAtRaw onExit (pc + 4#64))) ⊢
      ExecAtRaw onExit pc := by
  intro chunk
  have hcl := step_sys_read_stdin_clamped (onExit := onExit) (pc := pc) (rb := rb) (rem := rem)
    halign hnr hfd hzero
  dsimp only at hcl
  rwa [Nat.min_eq_left hmax] at hcl

/-- `SYS_read` (`63`) on `stdin` (`W0 = 0`) over initialized writable buffer
    `fragPtsTo rb.x1 (.own 1) oldBs` (`oldBs.length = rb.x2.toNat`). -/
theorem step_sys_read_stdin_ptsTo {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {rb : MachineRegs} {oldBs rem : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_READ)
    (hfd : rb.x0.truncate 32 = 0#32)
    (hlen : oldBs.length = rb.x2.toNat)
    (hmax : rb.x2.toNat ≤ MAX_RW_COUNT := by omega)
    (hzero : rb.x2 = 0#64 → rb.x1.toNat ≤ USER_VA_LIMIT := by omega) :
    let chunk := rem.take rb.x2.toNat
    iprop(ownFrag (fragCodeAt pc (leBytes32 svc0Word)) ∗
      (ownFrag (fragRegs rb) ∗
       ownFrag (fragPtsTo rb.x1 (.own 1) oldBs) ∗
       ownFrag (fragStdin rem)) ∗
      ((ownFrag (fragRegs { rb with x0 := BitVec.ofNat 64 chunk.length }) ∗
        ownFrag (fragPtsTo rb.x1 (.own 1) chunk) ∗
        ownFrag (fragPtsToUninit (rb.x1 + BitVec.ofNat 64 chunk.length) (rb.x2.toNat - chunk.length)) ∗
        ownFrag (fragStdin (rem.drop rb.x2.toNat))) -∗ ExecAtRaw onExit (pc + 4#64))) ⊢
      ExecAtRaw onExit pc := by
  intro chunk
  have huninit :
      ownFrag (fragPtsTo rb.x1 (.own 1) oldBs) ⊢
        |==> ownFrag (fragPtsToUninit rb.x1 rb.x2.toNat) := by
    rw [← hlen]
    exact ownFrag_fragPtsTo_uninit_of_full rb.x1 oldBs
  have hmid :
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragPtsTo rb.x1 (.own 1) oldBs) ∗ ownFrag (fragStdin rem)) ⊢
      |==> iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragPtsToUninit rb.x1 rb.x2.toNat) ∗ ownFrag (fragStdin rem)) := by
    refine (Iris.BI.sep_mono .rfl ((Iris.BI.sep_mono huninit .rfl).trans Iris.BIUpdate.frame_right)).trans ?_
    exact bupd_frame_left_raw
  refine ((Iris.BI.sep_mono .rfl (Iris.BI.sep_mono hmid .rfl)).trans ?_).trans bupd_execAtRaw
  refine (Iris.BI.sep_mono .rfl Iris.BIUpdate.frame_right).trans ?_
  refine bupd_frame_left_raw.trans ?_
  exact Iris.BIUpdate.mono (step_sys_read_stdin halign hnr hfd hmax hzero)

/-- `SYS_rt_sigprocmask` (`135`) with `set = 0` and `oldset = 0` (`sigsetsize = 8`). -/
theorem step_sys_rt_sigprocmask_null {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {rb : MachineRegs}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_RT_SIGPROCMASK)
    (hset : rb.x1 = 0#64)
    (hold : rb.x2 = 0#64)
    (hsz : rb.x3 = 8#64) :
    iprop(ownFrag (fragCodeAt pc (leBytes32 svc0Word)) ∗
      ownFrag (fragRegs rb) ∗
      (ownFrag (fragRegs { rb with x0 := 0#64 }) -∗ ExecAtRaw onExit (pc + 4#64))) ⊢
      ExecAtRaw onExit pc := by
  have h := step_exec_raw (onExit := onExit) (pc := pc) (word := svc0Word)
    (inst := .system false 0#16)
    (P := ownFrag (fragRegs rb))
    (Q := fun pc' => iprop(⌜pc' = pc + 4#64⌝ ∗ ownFrag (fragRegs { rb with x0 := 0#64 })))
    halign decode_svc0Word ?_
  · exact (Iris.BI.sep_mono .rfl (Iris.BI.sep_mono .rfl cont_eq_elim)).trans h
  · intro s hrun hpc
    have hdrop :
        iprop(StateInterp s ∗ ownFrag (fragCodeAt pc (leBytes32 svc0Word)) ∗ ownFrag (fragRegs rb)) ⊢
        iprop(StateInterp s ∗ ownFrag (fragRegs rb)) :=
      Iris.BI.sep_mono .rfl Iris.BI.sep_elim_right
    refine hdrop.trans ?_
    refine (assert_pure_l (stateInterp_ownFrag_rel_va_sig s _)).trans ?_
    refine pure_sep_elim_l fun ⟨_, hsig, hrel0⟩ => ?_
    have hrb : MachineRegs.ofState s = rb := hrel0.1
    have hx8 : s.readReg64 Reg.x8 = rb.x8 := by rw [← hrb]; rfl
    have hx1 : s.readReg64 Reg.x1 = 0#64 := by rw [← hset, ← hrb]; rfl
    have hx2 : s.readReg64 Reg.x2 = 0#64 := by rw [← hold, ← hrb]; rfl
    have hx3 : s.readReg64 Reg.x3 = 8#64 := by rw [← hsz, ← hrb]; rfl
    let s_post := (s.writeReg64 Reg.x0 0#64).advancePC
    have hstd : Syscall.standard s = s_post := by
      have hd : Syscall.standard s = execRtSigprocmask s := by
        change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
          | some (_, h) => h s
          | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execRtSigprocmask s
        rw [hx8, hnr]; rfl
      rw [hd]
      unfold execRtSigprocmask
      rw [hx1, hx2, hx3]
      have hsp : s_post.sigPending = s.sigPending := rfl
      have hsm : s_post.sigMask = s.sigMask := rfl
      simp [s_post, hsp, hsm, hsig.1]
    have heval : Program.pureMem.evalInst (.system false 0#16) s = s_post := by
      change evalSvc Syscall.standard s = _
      rw [evalSvc_eq_of_preserves_frozen]
      · exact hstd
      · intro a _; rw [hstd]; rfl
      · rw [hstd]; rfl
      · rw [hstd]; rfl
    refine (stateInterp_ownFrag_bupd_update (s' := Program.pureMem.evalInst (.system false 0#16) s)
      (b := fragRegs rb) (b' := fragRegs { rb with x0 := 0#64 }) (fun bf hrel => by
        rw [heval]
        refine machineRelProp_update_regs (s := s) (s' := s_post) ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl hrel rfl (Nat.le_refl _) rfl rfl
        simp only [s_post, MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64, hrb]; rfl)
      (fun h => evalInst_pureMem_userVaMapped _ h)
      (fun h => by rw [heval]; exact h)).trans ?_
    apply Iris.BIUpdate.mono
    refine Iris.BI.exists_intro_trans (pc + 4#64) ?_
    rw [heval]
    refine pure_sep_intro_l ⟨hrun, by simp [s_post, CpuState.advancePC, CpuState.writeReg64, hpc]⟩ ?_
    exact Iris.BI.sep_mono .rfl (pure_sep_intro_l rfl .rfl)

private theorem append32_4x8_eq_sig (hi32 : BitVec 32) (b3 b2 b1 b0 : BitVec 8) :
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

private theorem mem_read64_zero_eq_word64OfBytesLE (m : Memory) (ea : BitVec 64) (bs : List (BitVec 8))
    (hlen : bs.length = 8)
    (hread8 : ∀ (i : Nat) (hi : i < bs.length), m.read8 (ea + BitVec.ofNat 64 i) = bs[i]'hi) :
    m.read64 ea = word64OfBytesLE bs 0 := by
  have hr (i : Nat) (hi : i < 8) : m.read8 (ea + BitVec.ofNat 64 i) = bs.getD i 0#8 := by
    have hi' : i < bs.length := by omega
    rw [hread8 i hi']
    simp [List.getD, hi']
  simp only [Mem.read64, append32_4x8_eq_sig (_ ++ _ ++ _ ++ _), word64OfBytesLE, word32OfBytesLE]
  have h0 : m.read8 (ea + 0#64) = bs.getD 0 0#8 := hr 0 (by omega)
  have h1 : m.read8 (ea + 1#64) = bs.getD 1 0#8 := hr 1 (by omega)
  have h2 : m.read8 (ea + 2#64) = bs.getD 2 0#8 := hr 2 (by omega)
  have h3 : m.read8 (ea + 3#64) = bs.getD 3 0#8 := hr 3 (by omega)
  have h4 : m.read8 (ea + 4#64) = bs.getD 4 0#8 := hr 4 (by omega)
  have h5 : m.read8 (ea + 5#64) = bs.getD 5 0#8 := hr 5 (by omega)
  have h6 : m.read8 (ea + 6#64) = bs.getD 6 0#8 := hr 6 (by omega)
  have h7 : m.read8 (ea + 7#64) = bs.getD 7 0#8 := hr 7 (by omega)
  rw [h0, h1, h2, h3, h4, h5, h6, h7]

/-- `SYS_rt_sigprocmask` (`135`) with `oldset = 0` (`rb.x2 = 0#64`) unblocking a pending `SIGABRT`
    (`(pend &&& ~~~evalRtSigprocmaskUpdate (rb.x0.truncate 32) mask setBs) = SIGABRT_BIT`) under
    `SIG_DFL` terminates execution immediately with `.Signaled 6#7` (`exitCode = 134#64`,
    `signal = some 6`). -/
theorem step_sys_rt_sigprocmask_deliver_sigabrt {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {rb : MachineRegs} {dqSet dqFs : Iris.DFrac} {setBs : List (BitVec 8)}
    {acts : BitVec 32 → SigAction} {mask pend : BitVec 64}
    {outBytes errBytes : List (BitVec 8)} {entries : FsPath → Option FsEntry}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_RT_SIGPROCMASK)
    (hhow : ValidRtSigprocmaskHow (rb.x0.truncate 32))
    (hset_ne : rb.x1 ≠ 0#64)
    (hset_len : setBs.length = 8)
    (hold : rb.x2 = 0#64)
    (hsz : rb.x3 = 8#64)
    (hdeliv : (pend &&& ~~~evalRtSigprocmaskUpdate (rb.x0.truncate 32) mask setBs) = SIGABRT_BIT)
    (hdfl : (acts LINUX_SIGABRT).handler = SIG_DFL)
    (hexit : ∀ fs : FsState, fs.entries = entries →
      onExit { exitCode := 134#64, signal := some 6, stdout := outBytes, stderr := errBytes, fs := fs }) :
    iprop(ownFrag (fragCodeAt pc (leBytes32 svc0Word)) ∗
      ownFrag (fragRegs rb) ∗
      ownFrag (fragPtsTo rb.x1 dqSet setBs) ∗
      ownFrag (fragSigActions acts) ∗
      ownFrag (fragSigMask mask) ∗
      ownFrag (fragSigPending pend) ∗
      ownFrag (fragStdout outBytes) ∗
      ownFrag (fragStderr errBytes) ∗
      ownFrag (fragFsEntries dqFs entries)) ⊢
      ExecAtRaw onExit pc := by
  apply execAtRaw_of_safeRun
  refine Iris.BI.forall_intro fun s => ?_
  apply Iris.BI.wand_intro
  apply Iris.BI.wand_intro
  have hcomb :
      iprop(((ownFrag (fragCodeAt pc (leBytes32 svc0Word)) ∗
        ownFrag (fragRegs rb) ∗
        ownFrag (fragPtsTo rb.x1 dqSet setBs) ∗
        ownFrag (fragSigActions acts) ∗
        ownFrag (fragSigMask mask) ∗
        ownFrag (fragSigPending pend) ∗
        ownFrag (fragStdout outBytes) ∗
        ownFrag (fragStderr errBytes) ∗
        ownFrag (fragFsEntries dqFs entries)) ∗
        ⌜s.status = .Running ∧ s.pc = pc⌝) ∗ StateInterp s) ⊢
      iprop(⌜s.status = .Running ∧ s.pc = pc⌝ ∗
        (StateInterp s ∗ ownFrag (fragCodeAt pc (leBytes32 svc0Word) •
          (fragRegs rb • (fragPtsTo rb.x1 dqSet setBs • (fragSigActions acts •
            (fragSigMask mask • (fragSigPending pend •
              (fragStdout outBytes • (fragStderr errBytes • fragFsEntries dqFs entries)))))))))) := by
    rw [ownFrag_op, ownFrag_op, ownFrag_op, ownFrag_op, ownFrag_op, ownFrag_op, ownFrag_op, ownFrag_op]
    refine (Iris.BI.sep_mono Iris.BI.sep_symm .rfl).trans ?_
    refine Iris.BI.sep_assoc.mp.trans ?_
    exact Iris.BI.sep_mono .rfl Iris.BI.sep_symm
  refine hcomb.trans ?_
  refine pure_sep_elim_l fun ⟨hrun, hpc⟩ => ?_
  refine (stateInterp_ownFrag_rel_va s _).trans ?_
  refine (Iris.BI.pure_mono (PROP := Iris.UPred WorldUR) ?_).trans Iris.BIUpdate.intro
  rintro ⟨hva, hrel⟩
  have hr_code : MachineRelProp s (fragCodeAt pc (leBytes32 svc0Word)) :=
    machineRelProp_mono hrel ⟨_, rfl⟩
  have hrest1 := machineRelProp_mono hrel ⟨_, Iris.CMRA.comm⟩
  have hrb : MachineRegs.ofState s = rb := (exclOptRel_op_some_frame_none hrest1.1).2
  have hrest2 := machineRelProp_mono hrest1 ⟨_, Iris.CMRA.comm⟩
  obtain ⟨_, hcanRead, _, hr8⟩ := canRead_and_readBytes_of_fragPtsTo hrest2
  have hrest3 := machineRelProp_mono hrest2 ⟨_, Iris.CMRA.comm⟩
  have hr_sa : MachineRelProp s (fragSigActions acts) := machineRelProp_mono hrest3 ⟨_, rfl⟩
  have hacts : s.sigActions = acts := hr_sa.2.2.2.2.2.2.2.2.2.2.2.2.2.2.1
  have hrest4 := machineRelProp_mono hrest3 ⟨_, Iris.CMRA.comm⟩
  have hr_sm : MachineRelProp s (fragSigMask mask) := machineRelProp_mono hrest4 ⟨_, rfl⟩
  have hmask : s.sigMask = mask := by
    obtain ⟨_, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, hsm0, _⟩ := hr_sm; exact hsm0
  have hrest5 := machineRelProp_mono hrest4 ⟨_, Iris.CMRA.comm⟩
  have hr_sp : MachineRelProp s (fragSigPending pend) := machineRelProp_mono hrest5 ⟨_, rfl⟩
  have hpend : s.sigPending = pend := by
    obtain ⟨_, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, hsp0⟩ := hr_sp; exact hsp0
  have hrest6 := machineRelProp_mono hrest5 ⟨_, Iris.CMRA.comm⟩
  have hr_so : MachineRelProp s (fragStdout outBytes) := machineRelProp_mono hrest6 ⟨_, rfl⟩
  have hout : ProcessOutcome.traceStreamBytes .stdout s.trace = outBytes :=
    hr_so.2.2.2.2.2.2.2.2.2.2.1
  have hrest7 := machineRelProp_mono hrest6 ⟨_, Iris.CMRA.comm⟩
  have hr_se : MachineRelProp s (fragStderr errBytes) := machineRelProp_mono hrest7 ⟨_, rfl⟩
  have herr : ProcessOutcome.traceStreamBytes .stderr s.trace = errBytes :=
    hr_se.2.2.2.2.2.2.2.2.2.2.2.1
  have hr_fs : MachineRelProp s (fragFsEntries dqFs entries) := machineRelProp_mono hrest7 ⟨_, Iris.CMRA.comm⟩
  have hent : s.fs.entries = entries := by
    obtain ⟨_, _, _, _, _, _, _, _, _, _, _, _, hr_fs4, _⟩ := hr_fs
    have heq : (⟨entries⟩ : DiscreteVal (FsPath → Option FsEntry)) = ⟨s.fs.entries⟩ :=
      Iris.toAgree.inj (Iris.OFE.Dist.of_eq (n := 0) hr_fs4.2)
    cases heq; rfl
  have hfetch : Program.pureMem.fetchMem s.mem s.pc = some (.system false 0#16) := by
    rw [hpc]
    exact fetchMem_of_fragCodeAt_word (bf := Iris.UCMRA.unit) halign decode_svc0Word (by
      rw [Iris.CMRA.comm, Iris.UCMRA.unit_left_id]; exact hr_code)
  have hcr8 : s.mem.canRead rb.x1 8 = true := by rwa [← hset_len]
  have hallR : s.mem.allPerm (·.r) rb.x1 8 = true := (Bool.and_eq_true _ _).mp hcr8 |>.1
  have hva_le : rb.x1.toNat + 8 ≤ USER_VA_LIMIT := va_bound_of_canRead hva (by decide) (by decide) hcr8
  have hlim_u64 : USER_VA_LIMIT ≤ 2 ^ 64 := by decide
  have hbound_dec : decide (rb.x1.toNat + 8 ≤ 2 ^ 64) = true := decide_eq_true (by omega)
  have hr64 : s.mem.read64 rb.x1 = word64OfBytesLE setBs 0 :=
    mem_read64_zero_eq_word64OfBytesLE s.mem rb.x1 setBs hset_len hr8
  have hx8 : s.readReg64 Reg.x8 = rb.x8 := by rw [← hrb]; rfl
  have hx0_32 : s.readReg32 Reg.x0 = rb.x0.truncate 32 := by
    have hx0 : s.readReg64 Reg.x0 = rb.x0 := by rw [← hrb]; rfl
    change (s.readReg64 Reg.x0).truncate 32 = _; rw [hx0]
  have hx1 : s.readReg64 Reg.x1 = rb.x1 := by rw [← hrb]; rfl
  have hx2 : s.readReg64 Reg.x2 = 0#64 := by rw [← hold, ← hrb]; rfl
  have hx3 : s.readReg64 Reg.x3 = 8#64 := by rw [← hsz, ← hrb]; rfl
  let newMask := evalRtSigprocmaskUpdate (rb.x0.truncate 32) mask setBs
  let s2 := ((s.setSigMask newMask).writeReg64 Reg.x0 0#64).advancePC
  let s3 := s2.setSigPending (s2.sigPending &&& ~~~SIGABRT_MASK)
  have hstd : Syscall.standard s = s3.setStatus (.Signaled 6#7) := by
    have hd : Syscall.standard s = execRtSigprocmask s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execRtSigprocmask s
      rw [hx8, hnr]; rfl
    rw [hd]
    unfold execRtSigprocmask
    rw [hx0_32, hx1, hx2, hx3]
    dsimp only
    have hset_bne : (rb.x1 != 0#64) = true := bne_iff_ne.mpr hset_ne
    have hset_beq : (rb.x1 == 0#64) = false := beq_eq_false_iff_ne.mpr hset_ne
    have hhow_guard : (rb.x0.truncate 32 != 0#32 && rb.x0.truncate 32 != 1#32 &&
        rb.x0.truncate 32 != 2#32) = false := by
      rcases hhow with hh | hh | hh <;> simp [hh]
    have hnm_eq : ((if rb.x0.truncate 32 == 0#32 then mask ||| word64OfBytesLE setBs 0
        else if rb.x0.truncate 32 == 1#32 then mask &&& ~~~word64OfBytesLE setBs 0
        else word64OfBytesLE setBs 0) &&& ~~~SIG_UNBLOCKABLE_MASK) = newMask := rfl
    have hdisp : (s3.getSigAction LINUX_SIGABRT).handler = SIG_DFL := by
      change (s3.sigActions LINUX_SIGABRT).handler = SIG_DFL
      have hsa3 : s3.sigActions = s.sigActions := by dsimp only [s3, s2]; cases Reg.x0 <;> rfl
      rw [hsa3, hacts, hdfl]
    have hsp2 : s2.sigPending = pend := hpend
    have hsm2 : s2.sigMask = newMask := rfl
    rw [hbound_dec, hr64, hmask]
    simp only [bne_self_eq_false, Bool.false_eq_true, ↓reduceIte, hset_bne,
      Bool.not_true, Bool.and_false, hallR, hcr8, hhow_guard, hset_beq, hnm_eq,
      beq_self_eq_true]
    change (let deliverable := s2.sigPending &&& ~~~s2.sigMask
      if deliverable == 0#64 then s2
      else if deliverable == SIGABRT_MASK then
        let disp := (s3.getSigAction LINUX_SIGABRT).handler
        if disp == SIG_DFL then s3.setStatus (.Signaled 6#7)
        else if disp == SIG_IGN then s3
        else s3.setStatus (.Exception "unmodeled signal handler delivery")
      else s2.setStatus (.Exception "unmodeled pending signal delivery")) =
      s3.setStatus (.Signaled 6#7)
    dsimp only
    rw [hsp2, hsm2, hdeliv, hdisp]
    rfl
  have heval : Program.pureMem.evalInst (.system false 0#16) s = s3.setStatus (.Signaled 6#7) := by
    change evalSvc Syscall.standard s = s3.setStatus (.Signaled 6#7)
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a _; rw [hstd]; rfl
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  have hmstep : Step Program.pureMem s (s3.setStatus (.Signaled 6#7)) := by
    rw [← heval]; exact Step.exec hrun hfetch
  refine SafeRun.step hrun hmstep (SafeRun.signaled rfl ?_)
  show onExit (ProcessOutcome.ofSignal 6#7 (s3.setStatus (.Signaled 6#7)))
  have htr3 : (s3.setStatus (.Signaled 6#7)).trace = s.trace := rfl
  have hfs3 : (s3.setStatus (.Signaled 6#7)).fs = s.fs := rfl
  simp only [ProcessOutcome.ofSignal, htr3, hfs3, hout, herr]
  exact hexit s.fs hent

/-- `SYS_rt_sigprocmask` (`135`) with non-null writable `oldset` (`rb.x2 ≠ 0#64`,
    `ptsToUninit rb.x2 8`) unblocking a pending `SIGABRT` under `SIG_DFL` writes `leBytes64 mask`
    and terminates immediately with `.Signaled 6#7` (`exitCode = 134#64`, `signal = some 6`). -/
theorem step_sys_rt_sigprocmask_deliver_sigabrt_old {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {rb : MachineRegs} {dqSet dqFs : Iris.DFrac} {setBs : List (BitVec 8)}
    {acts : BitVec 32 → SigAction} {mask pend : BitVec 64}
    {outBytes errBytes : List (BitVec 8)} {entries : FsPath → Option FsEntry}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_RT_SIGPROCMASK)
    (hhow : ValidRtSigprocmaskHow (rb.x0.truncate 32))
    (hset_ne : rb.x1 ≠ 0#64)
    (hset_len : setBs.length = 8)
    (hold_ne : rb.x2 ≠ 0#64)
    (hsz : rb.x3 = 8#64)
    (hdeliv : (pend &&& ~~~evalRtSigprocmaskUpdate (rb.x0.truncate 32) mask setBs) = SIGABRT_BIT)
    (hdfl : (acts LINUX_SIGABRT).handler = SIG_DFL)
    (hexit : ∀ fs : FsState, fs.entries = entries →
      onExit { exitCode := 134#64, signal := some 6, stdout := outBytes, stderr := errBytes, fs := fs }) :
    iprop(ownFrag (fragCodeAt pc (leBytes32 svc0Word)) ∗
      ownFrag (fragRegs rb) ∗
      ownFrag (fragPtsTo rb.x1 dqSet setBs) ∗
      ownFrag (fragPtsToUninit rb.x2 8) ∗
      ownFrag (fragSigActions acts) ∗
      ownFrag (fragSigMask mask) ∗
      ownFrag (fragSigPending pend) ∗
      ownFrag (fragStdout outBytes) ∗
      ownFrag (fragStderr errBytes) ∗
      ownFrag (fragFsEntries dqFs entries)) ⊢
      ExecAtRaw onExit pc := by
  apply execAtRaw_of_safeRun
  refine Iris.BI.forall_intro fun s => ?_
  apply Iris.BI.wand_intro
  apply Iris.BI.wand_intro
  have hcomb :
      iprop(((ownFrag (fragCodeAt pc (leBytes32 svc0Word)) ∗
        ownFrag (fragRegs rb) ∗
        ownFrag (fragPtsTo rb.x1 dqSet setBs) ∗
        ownFrag (fragPtsToUninit rb.x2 8) ∗
        ownFrag (fragSigActions acts) ∗
        ownFrag (fragSigMask mask) ∗
        ownFrag (fragSigPending pend) ∗
        ownFrag (fragStdout outBytes) ∗
        ownFrag (fragStderr errBytes) ∗
        ownFrag (fragFsEntries dqFs entries)) ∗
        ⌜s.status = .Running ∧ s.pc = pc⌝) ∗ StateInterp s) ⊢
      iprop(⌜s.status = .Running ∧ s.pc = pc⌝ ∗
        (StateInterp s ∗ ownFrag (fragCodeAt pc (leBytes32 svc0Word) •
          (fragRegs rb • (fragPtsTo rb.x1 dqSet setBs • (fragPtsToUninit rb.x2 8 •
            (fragSigActions acts • (fragSigMask mask • (fragSigPending pend •
              (fragStdout outBytes • (fragStderr errBytes • fragFsEntries dqFs entries))))))))))) := by
    rw [ownFrag_op, ownFrag_op, ownFrag_op, ownFrag_op, ownFrag_op, ownFrag_op, ownFrag_op, ownFrag_op, ownFrag_op]
    refine (Iris.BI.sep_mono Iris.BI.sep_symm .rfl).trans ?_
    refine Iris.BI.sep_assoc.mp.trans ?_
    exact Iris.BI.sep_mono .rfl Iris.BI.sep_symm
  refine hcomb.trans ?_
  refine pure_sep_elim_l fun ⟨hrun, hpc⟩ => ?_
  refine (stateInterp_ownFrag_rel_va s _).trans ?_
  refine (Iris.BI.pure_mono (PROP := Iris.UPred WorldUR) ?_).trans Iris.BIUpdate.intro
  rintro ⟨hva, hrel⟩
  have hr_code : MachineRelProp s (fragCodeAt pc (leBytes32 svc0Word)) :=
    machineRelProp_mono hrel ⟨_, rfl⟩
  have hrest1 := machineRelProp_mono hrel ⟨_, Iris.CMRA.comm⟩
  have hrb : MachineRegs.ofState s = rb := (exclOptRel_op_some_frame_none hrest1.1).2
  have hrest2 := machineRelProp_mono hrest1 ⟨_, Iris.CMRA.comm⟩
  obtain ⟨_, hcanRead, _, hr8⟩ := canRead_and_readBytes_of_fragPtsTo hrest2
  have hrest2b := machineRelProp_mono hrest2 ⟨_, Iris.CMRA.comm⟩
  obtain ⟨_, hcw8⟩ := canWrite_of_fragPtsToUninit hrest2b
  have hrest3 := machineRelProp_mono hrest2b ⟨_, Iris.CMRA.comm⟩
  have hr_sa : MachineRelProp s (fragSigActions acts) := machineRelProp_mono hrest3 ⟨_, rfl⟩
  have hacts : s.sigActions = acts := hr_sa.2.2.2.2.2.2.2.2.2.2.2.2.2.2.1
  have hrest4 := machineRelProp_mono hrest3 ⟨_, Iris.CMRA.comm⟩
  have hr_sm : MachineRelProp s (fragSigMask mask) := machineRelProp_mono hrest4 ⟨_, rfl⟩
  have hmask : s.sigMask = mask := by
    obtain ⟨_, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, hsm0, _⟩ := hr_sm; exact hsm0
  have hrest5 := machineRelProp_mono hrest4 ⟨_, Iris.CMRA.comm⟩
  have hr_sp : MachineRelProp s (fragSigPending pend) := machineRelProp_mono hrest5 ⟨_, rfl⟩
  have hpend : s.sigPending = pend := by
    obtain ⟨_, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, hsp0⟩ := hr_sp; exact hsp0
  have hrest6 := machineRelProp_mono hrest5 ⟨_, Iris.CMRA.comm⟩
  have hr_so : MachineRelProp s (fragStdout outBytes) := machineRelProp_mono hrest6 ⟨_, rfl⟩
  have hout : ProcessOutcome.traceStreamBytes .stdout s.trace = outBytes :=
    hr_so.2.2.2.2.2.2.2.2.2.2.1
  have hrest7 := machineRelProp_mono hrest6 ⟨_, Iris.CMRA.comm⟩
  have hr_se : MachineRelProp s (fragStderr errBytes) := machineRelProp_mono hrest7 ⟨_, rfl⟩
  have herr : ProcessOutcome.traceStreamBytes .stderr s.trace = errBytes :=
    hr_se.2.2.2.2.2.2.2.2.2.2.2.1
  have hr_fs : MachineRelProp s (fragFsEntries dqFs entries) := machineRelProp_mono hrest7 ⟨_, Iris.CMRA.comm⟩
  have hent : s.fs.entries = entries := by
    obtain ⟨_, _, _, _, _, _, _, _, _, _, _, _, hr_fs4, _⟩ := hr_fs
    have heq : (⟨entries⟩ : DiscreteVal (FsPath → Option FsEntry)) = ⟨s.fs.entries⟩ :=
      Iris.toAgree.inj (Iris.OFE.Dist.of_eq (n := 0) hr_fs4.2)
    cases heq; rfl
  have hfetch : Program.pureMem.fetchMem s.mem s.pc = some (.system false 0#16) := by
    rw [hpc]
    exact fetchMem_of_fragCodeAt_word (bf := Iris.UCMRA.unit) halign decode_svc0Word (by
      rw [Iris.CMRA.comm, Iris.UCMRA.unit_left_id]; exact hr_code)
  have hcr8 : s.mem.canRead rb.x1 8 = true := by rwa [← hset_len]
  have hallR : s.mem.allPerm (·.r) rb.x1 8 = true := (Bool.and_eq_true _ _).mp hcr8 |>.1
  have hva_le1 : rb.x1.toNat + 8 ≤ USER_VA_LIMIT := va_bound_of_canRead hva (by decide) (by decide) hcr8
  have hva_le2 : rb.x2.toNat + 8 ≤ USER_VA_LIMIT := va_bound_of_canWrite hva (by decide) (by decide) hcw8
  have hlim_u64 : USER_VA_LIMIT ≤ 2 ^ 64 := by decide
  have hbound1 : decide (rb.x1.toNat + 8 ≤ 2 ^ 64) = true := decide_eq_true (by omega)
  have hbound2 : decide (rb.x2.toNat + 8 ≤ 2 ^ 64) = true := decide_eq_true (by omega)
  have hr64 : s.mem.read64 rb.x1 = word64OfBytesLE setBs 0 :=
    mem_read64_zero_eq_word64OfBytesLE s.mem rb.x1 setBs hset_len hr8
  have hx8 : s.readReg64 Reg.x8 = rb.x8 := by rw [← hrb]; rfl
  have hx0_32 : s.readReg32 Reg.x0 = rb.x0.truncate 32 := by
    have hx0 : s.readReg64 Reg.x0 = rb.x0 := by rw [← hrb]; rfl
    change (s.readReg64 Reg.x0).truncate 32 = _; rw [hx0]
  have hx1 : s.readReg64 Reg.x1 = rb.x1 := by rw [← hrb]; rfl
  have hx2 : s.readReg64 Reg.x2 = rb.x2 := by rw [← hrb]; rfl
  have hx3 : s.readReg64 Reg.x3 = 8#64 := by rw [← hsz, ← hrb]; rfl
  let newMask := evalRtSigprocmaskUpdate (rb.x0.truncate 32) mask setBs
  let s1 := s.setSigMask newMask
  let s2 := ((s1.setMem (s1.mem.writeBytes rb.x2 (leBytes64 mask))).writeReg64 Reg.x0 0#64).advancePC
  let s3 := s2.setSigPending (s2.sigPending &&& ~~~SIGABRT_MASK)
  have hstd : Syscall.standard s = s3.setStatus (.Signaled 6#7) := by
    have hd : Syscall.standard s = execRtSigprocmask s := by
      change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
        | some (_, h) => h s
        | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execRtSigprocmask s
      rw [hx8, hnr]; rfl
    rw [hd]
    unfold execRtSigprocmask
    rw [hx0_32, hx1, hx2, hx3]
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
    have hdisp : (s3.getSigAction LINUX_SIGABRT).handler = SIG_DFL := by
      change (s3.sigActions LINUX_SIGABRT).handler = SIG_DFL
      have hsa3 : s3.sigActions = s.sigActions := rfl
      rw [hsa3, hacts, hdfl]
    have hmem_s1 : (s.setSigMask newMask).mem = s.mem := rfl
    have hsp2 : s2.sigPending = pend := hpend
    have hsm2 : s2.sigMask = newMask := rfl
    rw [hbound1, hbound2, hr64, hmask]
    simp only [bne_self_eq_false, Bool.false_eq_true, ↓reduceIte, hset_bne,
      Bool.not_true, Bool.and_false, Bool.or_false, hallR, hcr8, hhow_guard, hset_beq,
      hold_beq, hnm_eq, hmem_s1, hcw8]
    change (let deliverable := s2.sigPending &&& ~~~s2.sigMask
      if deliverable == 0#64 then s2
      else if deliverable == SIGABRT_MASK then
        let disp := (s3.getSigAction LINUX_SIGABRT).handler
        if disp == SIG_DFL then s3.setStatus (.Signaled 6#7)
        else if disp == SIG_IGN then s3
        else s3.setStatus (.Exception "unmodeled signal handler delivery")
      else s2.setStatus (.Exception "unmodeled pending signal delivery")) =
      s3.setStatus (.Signaled 6#7)
    dsimp only
    rw [hsp2, hsm2, hdeliv, hdisp]
    rfl
  have heval : Program.pureMem.evalInst (.system false 0#16) s = s3.setStatus (.Signaled 6#7) := by
    change evalSvc Syscall.standard s = s3.setStatus (.Signaled 6#7)
    rw [evalSvc_eq_of_preserves_frozen]
    · exact hstd
    · intro a hf
      rw [hstd]
      exact writeBytes_preserves_frozen (by simp [leBytes64]; exact hcw8) a hf
    · rw [hstd]; rfl
    · rw [hstd]; rfl
  have hmstep : Step Program.pureMem s (s3.setStatus (.Signaled 6#7)) := by
    rw [← heval]; exact Step.exec hrun hfetch
  refine SafeRun.step hrun hmstep (SafeRun.signaled rfl ?_)
  show onExit (ProcessOutcome.ofSignal 6#7 (s3.setStatus (.Signaled 6#7)))
  have htr3 : (s3.setStatus (.Signaled 6#7)).trace = s.trace := rfl
  have hfs3 : (s3.setStatus (.Signaled 6#7)).fs = s.fs := rfl
  simp only [ProcessOutcome.ofSignal, htr3, hfs3, hout, herr]
  exact hexit s.fs hent

/-- `SYS_ioctl` (`29`) on an open `.localFile` descriptor (`fragFdOwn fd dq entry` for ANY `dq`)
    with a terminal-only command (`isTtyOnlyIoctl (rb.x1.truncate 32) = true`)
    returns `-ENOTTY` in `X0` without modifying memory or descriptors. -/
theorem step_sys_ioctl_file {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {rb : MachineRegs} {fd : BitVec 64} {dq : Iris.DFrac} {entry : FdEntry}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_IOCTL)
    (hnonneg : (rb.x0.truncate 32).slt 0#32 = false)
    (hfd : (rb.x0.truncate 32).zeroExtend 64 = fd)
    (hkind : entry.kind = .localFile)
    (hcmd : isTtyOnlyIoctl (rb.x1.truncate 32) = true := by decide) :
    iprop(ownFrag (fragCodeAt pc (leBytes32 svc0Word)) ∗
      (ownFrag (fragRegs rb) ∗ ownFrag (fragFdOwn fd dq entry)) ∗
      ((ownFrag (fragRegs { rb with x0 := -ENOTTY }) ∗ ownFrag (fragFdOwn fd dq entry)) -∗
        ExecAtRaw onExit (pc + 4#64))) ⊢
      ExecAtRaw onExit pc := by
  have h := step_exec_raw (onExit := onExit) (pc := pc) (word := svc0Word)
    (inst := .system false 0#16)
    (P := iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragFdOwn fd dq entry)))
    (Q := fun pc' => iprop(⌜pc' = pc + 4#64⌝ ∗
      (ownFrag (fragRegs { rb with x0 := -ENOTTY }) ∗ ownFrag (fragFdOwn fd dq entry))))
    halign decode_svc0Word ?_
  · exact (Iris.BI.sep_mono .rfl (Iris.BI.sep_mono .rfl cont_eq_elim)).trans h
  · intro s hrun hpc
    have hdrop :
        iprop(StateInterp s ∗ ownFrag (fragCodeAt pc (leBytes32 svc0Word)) ∗
          (ownFrag (fragRegs rb) ∗ ownFrag (fragFdOwn fd dq entry))) ⊢
        iprop(StateInterp s ∗ ownFrag (fragRegs rb • fragFdOwn fd dq entry)) := by
      rw [ownFrag_op]
      exact Iris.BI.sep_mono .rfl Iris.BI.sep_elim_right
    refine hdrop.trans ?_
    refine (assert_pure_l (stateInterp_ownFrag_rel s _)).trans ?_
    refine pure_sep_elim_l fun hrel0 => ?_
    have hrb : MachineRegs.ofState s = rb := (exclOptRel_op_some_frame_none hrel0.1).2
    have hr_fd : MachineRelProp s (fragFdOwn fd dq entry) :=
      machineRelProp_mono hrel0 ⟨_, Iris.CMRA.comm⟩
    have hsfd : s.fs.fds fd = some entry := by
      by_cases h0 : (fd == 0#64) = true
      · exfalso
        have hf0 : (fragFdOwn fd dq entry).fds 0#64 = some (.discard, badAgreeFd) := by
          simp [fragFdOwn, h0]
        exact (hr_fd.2.2.2.2.2.2.2.1 0#64 _ hf0).1 rfl
      · have hf1 : (fragFdOwn fd dq entry).fds fd = some (dq, Iris.toAgree ⟨entry⟩) := by
          simp [fragFdOwn, h0]
        obtain ⟨_, _, e0, he0, hs0⟩ := hr_fd.2.2.2.2.2.2.2.1 fd _ hf1
        have heq : (⟨entry⟩ : DiscreteVal FdEntry) = ⟨e0⟩ :=
          Iris.toAgree.inj (Iris.OFE.Dist.of_eq (n := 0) he0)
        cases heq; exact hs0
    have hx8 : s.readReg64 Reg.x8 = rb.x8 := by rw [← hrb]; rfl
    have hx0_32 : s.readReg32 Reg.x0 = rb.x0.truncate 32 := by
      have hx0 : s.readReg64 Reg.x0 = rb.x0 := by rw [← hrb]; rfl
      change (s.readReg64 Reg.x0).truncate 32 = _; rw [hx0]
    have hx1_32 : s.readReg32 Reg.x1 = rb.x1.truncate 32 := by
      have hx1 : s.readReg64 Reg.x1 = rb.x1 := by rw [← hrb]; rfl
      change (s.readReg64 Reg.x1).truncate 32 = _; rw [hx1]
    have hnot_fioclex : (rb.x1.truncate 32 == FIOCLEX_W32) = false :=
      Bool.eq_false_iff.mpr fun h => by rw [eq_of_beq h] at hcmd; cases hcmd
    have hnot_fionclex : (rb.x1.truncate 32 == FIONCLEX_W32) = false :=
      Bool.eq_false_iff.mpr fun h => by rw [eq_of_beq h] at hcmd; cases hcmd
    have hnot_fionread : (rb.x1.truncate 32 == FIONREAD_W32) = false :=
      Bool.eq_false_iff.mpr fun h => by rw [eq_of_beq h] at hcmd; cases hcmd
    let s_post := (s.writeReg64 Reg.x0 (-ENOTTY)).advancePC
    have hstd : Syscall.standard s = s_post := by
      have hd : Syscall.standard s = execIoctl s := by
        change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
          | some (_, h) => h s
          | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execIoctl s
        rw [hx8, hnr]; rfl
      rw [hd]
      unfold execIoctl
      rw [hx0_32, hx1_32]
      dsimp only
      rw [hnonneg, hfd, hsfd]
      dsimp only
      rw [hkind, hnot_fioclex, hnot_fionclex, hnot_fionread, hcmd]
      rfl
    have heval : Program.pureMem.evalInst (.system false 0#16) s = s_post := by
      change evalSvc Syscall.standard s = _
      rw [evalSvc_eq_of_preserves_frozen]
      · exact hstd
      · intro a _; rw [hstd]; rfl
      · rw [hstd]; rfl
      · rw [hstd]; rfl
    refine (stateInterp_ownFrag_bupd_update (s' := Program.pureMem.evalInst (.system false 0#16) s)
      (b := fragRegs rb • fragFdOwn fd dq entry)
      (b' := fragRegs { rb with x0 := -ENOTTY } • fragFdOwn fd dq entry) (fun bf hrel => by
        rw [heval]
        rw [← Iris.CMRA.assoc] at hrel ⊢
        refine machineRelProp_update_regs (s := s) (s' := s_post) ?_ rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl hrel rfl (Nat.le_refl _) rfl rfl
        simp only [s_post, MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64, hrb]; rfl)
      (fun h => evalInst_pureMem_userVaMapped _ h)
      (fun h => by rw [heval]; exact h)).trans ?_
    rw [ownFrag_op]
    apply Iris.BIUpdate.mono
    refine Iris.BI.exists_intro_trans (pc + 4#64) ?_
    rw [heval]
    refine pure_sep_intro_l ⟨hrun, by simp [s_post, CpuState.advancePC, CpuState.writeReg64, hpc]⟩ ?_
    exact Iris.BI.sep_mono .rfl (pure_sep_intro_l rfl .rfl)

private theorem countP_set_true_of_mem {l : List Nat} (hnd : l.Nodup) {p q : Nat → Bool}
    {i0 : Nat} (hmem : i0 ∈ l) (hp0 : p i0 = false) (hq0 : q i0 = true)
    (heq : ∀ i ∈ l, i ≠ i0 → q i = p i) :
    l.countP q = l.countP p + 1 := by
  induction l with
  | nil => nomatch hmem
  | cons a rest ih =>
    obtain ⟨ha_not_mem, hnd_rest⟩ := List.nodup_cons.mp hnd
    by_cases hai : a = i0
    · subst hai
      have hrest_eq : rest.countP q = rest.countP p :=
        List.countP_congr fun i hi => by
          have hne : i ≠ a := fun h => ha_not_mem (h ▸ hi)
          rw [heq i (List.mem_cons_of_mem _ hi) hne]
      simp [hp0, hq0, hrest_eq]
    · have hmem_rest : i0 ∈ rest := by
        rcases List.mem_cons.mp hmem with rfl | hr
        · exact absurd rfl hai
        · exact hr
      have hqa : q a = p a := heq a (List.mem_cons_self ..) hai
      have hih := ih hnd_rest hmem_rest (fun i hi hne => heq i (List.mem_cons_of_mem _ hi) hne)
      simp only [List.countP_cons, hqa, hih]
      omega

/-- `SYS_close` (`57`) on an exclusive open dynamic descriptor `fragFdOwn fd (.own 1) entry`
    (`3 ≤ fd.toNat ∧ fd.toNat < 1024`, `entry.kind = .localFile ∨ entry.kind = .localDir`)
    closes the descriptor, restores `fragFdCredit 1`, and returns `0` in `X0`. -/
theorem step_sys_close {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {rb : MachineRegs} {fd : BitVec 64} {entry : FdEntry}
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_CLOSE)
    (hnonneg : (rb.x0.truncate 32).slt 0#32 = false)
    (hfd : (rb.x0.truncate 32).zeroExtend 64 = fd)
    (hrange : 3 ≤ fd.toNat ∧ fd.toNat < FsState.maxOpenFds)
    (hkind : entry.kind = .localFile ∨ entry.kind = .localDir) :
    iprop(ownFrag (fragCodeAt pc (leBytes32 svc0Word)) ∗
      (ownFrag (fragRegs rb) ∗ ownFrag (fragFdOwn fd (.own 1) entry)) ∗
      ((ownFrag (fragRegs { rb with x0 := 0#64 }) ∗ ownFrag (fragFdCredit 1)) -∗
        ExecAtRaw onExit (pc + 4#64))) ⊢
      ExecAtRaw onExit pc := by
  have h := step_exec_raw (onExit := onExit) (pc := pc) (word := svc0Word)
    (inst := .system false 0#16)
    (P := iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragFdOwn fd (.own 1) entry)))
    (Q := fun pc' => iprop(⌜pc' = pc + 4#64⌝ ∗
      (ownFrag (fragRegs { rb with x0 := 0#64 }) ∗ ownFrag (fragFdCredit 1))))
    halign decode_svc0Word ?_
  · exact (Iris.BI.sep_mono .rfl (Iris.BI.sep_mono .rfl cont_eq_elim)).trans h
  · intro s hrun hpc
    have hdrop :
        iprop(StateInterp s ∗ ownFrag (fragCodeAt pc (leBytes32 svc0Word)) ∗
          (ownFrag (fragRegs rb) ∗ ownFrag (fragFdOwn fd (.own 1) entry))) ⊢
        iprop(StateInterp s ∗ ownFrag (fragRegs rb • fragFdOwn fd (.own 1) entry)) := by
      rw [ownFrag_op]
      exact Iris.BI.sep_mono .rfl Iris.BI.sep_elim_right
    refine hdrop.trans ?_
    refine (assert_pure_l (stateInterp_ownFrag_rel s _)).trans ?_
    refine pure_sep_elim_l fun hrel0 => ?_
    have hrb : MachineRegs.ofState s = rb := (exclOptRel_op_some_frame_none hrel0.1).2
    have hr_fd : MachineRelProp s (fragFdOwn fd (.own 1) entry) :=
      machineRelProp_mono hrel0 ⟨_, Iris.CMRA.comm⟩
    have hfd_ne0 : (fd == 0#64) = false := by
      apply Bool.eq_false_iff.mpr
      intro heq
      have h0 : fd.toNat = 0 := congrArg BitVec.toNat (eq_of_beq heq)
      omega
    have hfrag_fd : (fragFdOwn fd (.own 1) entry).fds fd =
        some (.own 1, Iris.toAgree ⟨entry⟩) := by
      simp [fragFdOwn, hfd_ne0]
    have hsfd : s.fs.fds fd = some entry := by
      obtain ⟨_, _, e0, he0, hs0⟩ := hr_fd.2.2.2.2.2.2.2.1 fd _ hfrag_fd
      have heq : (⟨entry⟩ : DiscreteVal FdEntry) = ⟨e0⟩ :=
        Iris.toAgree.inj (Iris.OFE.Dist.of_eq (n := 0) he0)
      cases heq; exact hs0
    have hx8 : s.readReg64 Reg.x8 = rb.x8 := by rw [← hrb]; rfl
    have hx0_32 : s.readReg32 Reg.x0 = rb.x0.truncate 32 := by
      have hx0 : s.readReg64 Reg.x0 = rb.x0 := by rw [← hrb]; rfl
      change (s.readReg64 Reg.x0).truncate 32 = _; rw [hx0]
    let s_post := ((s.setFs (s.fs.setFd fd none)).writeReg64 Reg.x0 0#64).advancePC
    have hstd : Syscall.standard s = s_post := by
      have hd : Syscall.standard s = execClose s := by
        change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
          | some (_, h) => h s
          | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = execClose s
        rw [hx8, hnr]; rfl
      rw [hd]
      unfold execClose
      rw [hx0_32]
      dsimp only
      rw [hnonneg, hfd, hsfd]
      dsimp only
      rcases hkind with hk | hk <;> (rw [hk]; rfl)
    have heval : Program.pureMem.evalInst (.system false 0#16) s = s_post := by
      change evalSvc Syscall.standard s = _
      rw [evalSvc_eq_of_preserves_frozen]
      · exact hstd
      · intro a _; rw [hstd]; rfl
      · rw [hstd]; rfl
      · rw [hstd]; rfl
    refine (stateInterp_ownFrag_bupd_update (s' := Program.pureMem.evalInst (.system false 0#16) s)
      (b := fragRegs rb • fragFdOwn fd (.own 1) entry)
      (b' := fragRegs { rb with x0 := 0#64 } • fragFdCredit 1) (fun bf hrel => by
        rw [heval]
        rcases hrel with ⟨hr_r, hr_tp, hr_d, hr_c, hr_v, hr_b, hr_p, hr_f, hr_fc, hr_si, hr_so, hr_se, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
        obtain ⟨hbf_r, _⟩ := exclOptRel_op_some_frame_none
          (show ExclOptRel (fun r => MachineRegs.ofState s = r) ((fragRegs rb).regs • bf.regs) from hr_r)
        -- Frame `bf.fds fd` must be `none` since `.own 1` is exclusive
        have hbf_fd_none : bf.fds fd = none := by
          cases hbff : bf.fds fd with
          | none => rfl
          | some p2 =>
            rcases p2 with ⟨dq2, ag2⟩
            have hl : ((fragRegs rb • fragFdOwn fd (.own 1) entry) • bf).fds fd =
                some (Iris.DFrac.own 1 • dq2, Iris.CMRA.op (Iris.toAgree ⟨entry⟩) ag2) := by
              change (fragFdOwn fd (.own 1) entry).fds fd • bf.fds fd = _
              rw [hfrag_fd, hbff]; rfl
            obtain ⟨_, hdq_op, _⟩ := hr_f fd _ hl
            exact False.elim (Iris.DFrac.own_whole_exclusive.exclusive0_l dq2 hdq_op.validN)
        refine ⟨?_, hr_tp, hr_d, hr_c, hr_v, hr_b, hr_p, ?_, ?_, ?_, hr_so, hr_se, hr_fs, hr_vas, hr_sa, hr_sas, hr_excl, hr_or, hr_oi⟩
        · show ExclOptRel (fun r => MachineRegs.ofState s_post = r)
            ((fragRegs { rb with x0 := 0#64 }).regs • bf.regs)
          rw [hbf_r]
          show MachineRegs.ofState s_post = { rb with x0 := 0#64 }
          simp only [s_post, MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64]
          have hfs_r : MachineRegs.ofState (s.setFs (s.fs.setFd fd none)) = MachineRegs.ofState s := rfl
          rw [hfs_r, hrb]; rfl
        · intro k x hk_x
          have hprev : ((fragRegs rb • fragFdOwn fd (.own 1) entry) • bf).fds k = some x := by
            change bf.fds k = some x at hk_x
            have hne_k : k ≠ fd := fun h => by subst h; rw [hbf_fd_none] at hk_x; cases hk_x
            have hfd_ne0_prop : fd ≠ 0#64 := fun h => by subst h; cases hfd_ne0
            change (fragFdOwn fd (.own 1) entry).fds k • bf.fds k = some x
            have hown_none : (fragFdOwn fd (.own 1) entry).fds k = none := by
              simp [fragFdOwn, hfd_ne0_prop, hne_k]
            rw [hown_none]
            exact hk_x
          obtain ⟨hne0, hdq_x, e0, hag_x, hs0⟩ := hr_f k x hprev
          have hne_k : k ≠ fd := fun h => by
            subst h; change bf.fds k = some x at hk_x; rw [hbf_fd_none] at hk_x; cases hk_x
          refine ⟨hne0, hdq_x, e0, hag_x, ?_⟩
          show (s.fs.setFd fd none).fds k = some e0
          simp [FsState.setFd, hne_k, hs0]
        · show 1 + bf.fdCredit.val ≤ freeDynamicFds (s.fs.setFd fd none)
          have hbf_fc : bf.fdCredit.val ≤ freeDynamicFds s.fs := by
            change 0 + bf.fdCredit.val ≤ freeDynamicFds s.fs at hr_fc
            omega
          have hinc : freeDynamicFds (s.fs.setFd fd none) = freeDynamicFds s.fs + 1 := by
            unfold freeDynamicFds
            refine countP_set_true_of_mem (l := List.range (FsState.maxOpenFds - 3))
              List.nodup_range (i0 := fd.toNat - 3)
              (List.mem_range.mpr (by simp only [FsState.maxOpenFds] at hrange ⊢; omega))
              ?_ ?_ ?_
            · have hi0 : BitVec.ofNat 64 (fd.toNat - 3 + 3) = fd := by
                have hadd : fd.toNat - 3 + 3 = fd.toNat := by omega
                rw [hadd, BitVec.ofNat_toNat, BitVec.setWidth_eq]
              rw [hi0, hsfd]; rfl
            · have hi0 : BitVec.ofNat 64 (fd.toNat - 3 + 3) = fd := by
                have hadd : fd.toNat - 3 + 3 = fd.toNat := by omega
                rw [hadd, BitVec.ofNat_toNat, BitVec.setWidth_eq]
              simp [FsState.setFd, hi0]
            · intro i hi hne
              have hlt : i < FsState.maxOpenFds - 3 := List.mem_range.mp hi
              have hne_bv : BitVec.ofNat 64 (i + 3) ≠ fd := by
                intro heq
                have hval : (BitVec.ofNat 64 (i + 3)).toNat = fd.toNat :=
                  congrArg BitVec.toNat heq
                simp only [BitVec.toNat_ofNat, FsState.maxOpenFds] at hlt hrange hval
                omega
              simp [FsState.setFd, hne_bv]
          omega
        · show ExclOptRel (fun r => ∃ pos0, s_post.fs.fds 0#64 = some (stdioStdinFd pos0) ∧
            s_post.fs.stdin.drop pos0 = r) bf.stdin
          change ExclOptRel (fun r => ∃ pos0, s.fs.fds 0#64 = some (stdioStdinFd pos0) ∧
            s.fs.stdin.drop pos0 = r) bf.stdin at hr_si
          cases hsi : bf.stdin with
          | none => simp [ExclOptRel]
          | some z =>
            rw [hsi] at hr_si
            cases z with
            | invalid => exact hr_si
            | excl v =>
              obtain ⟨pos, h0, hdp⟩ := hr_si
              refine ⟨pos, ?_, hdp⟩
              show (s.fs.setFd fd none).fds 0#64 = some (stdioStdinFd pos)
              have h0_ne : (0#64 : BitVec 64) ≠ fd := by
                intro heq
                have hval : (0#64 : BitVec 64).toNat = fd.toNat :=
                  congrArg BitVec.toNat heq
                simp only [BitVec.toNat_ofNat] at hval
                omega
              simp [FsState.setFd, h0_ne, h0])
      (fun h => evalInst_pureMem_userVaMapped _ h)
      (fun h => by rw [heval]; exact h)).trans ?_
    rw [ownFrag_op]
    apply Iris.BIUpdate.mono
    refine Iris.BI.exists_intro_trans (pc + 4#64) ?_
    rw [heval]
    refine pure_sep_intro_l ⟨hrun, by simp [s_post, CpuState.advancePC, CpuState.writeReg64, CpuState.setFs, hpc]⟩ ?_
    exact Iris.BI.sep_mono .rfl (pure_sep_intro_l rfl .rfl)


/-! ## Initial-World Memory Pool, `MachineViewRel` Initialization, & Process Adequacy -/

/-- Domain-filtered initial memory fragment over `m : Memory`, populating:
    - `codeMem` at executable non-`lazyFree` bytes (`some Perm.rx`),
    - `dataMem` with `.own 1` at non-`lazyFree` `Perm.rw` bytes and persistent `.discard` at
      frozen readable non-`lazyFree` bytes (`Perm.ro` / `Perm.rx`). -/
def memPoolFrag (m : Memory) (dom : BitVec 64 → Bool) : MachineFrag where
  dataMem := fun a =>
    if dom a then
      if m.perm a == some Perm.rw then
        if !m.isLazyFree a then
          some (.inr (.own 1, Iris.toAgree ⟨m.read8 a⟩))
        else
          none
      else if (m.perm a == some Perm.ro || m.perm a == some Perm.rx) && !m.isLazyFree a then
        some (.inr (.discard, Iris.toAgree ⟨m.read8 a⟩))
      else
        none
    else
      none
  codeMem := fun a =>
    if dom a && m.perm a == some Perm.rx && !m.isLazyFree a then
      some (Iris.toAgree ⟨m.read8 a⟩)
    else
      none
  os := {}

/-- Half-open virtual-address range predicate `[addr, addr + len)` modulo `2 ^ 64`. -/
def rangeDom (addr : BitVec 64) (len : Nat) : BitVec 64 → Bool :=
  fun a => decide ((a - addr).toNat < len)

theorem memPoolFrag_false (m : Memory) :
    memPoolFrag m (fun _ => false) = Iris.UCMRA.unit :=
  MachineFrag.ext rfl rfl (funext fun _ => rfl) (funext fun _ => rfl) (funext fun _ => rfl)
    rfl rfl (funext fun _ => rfl) rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl

private theorem opt_none_op {α : Type} [Iris.CMRA α] (x : Option α) :
    (none : Option α) • x = x := by
  cases x <;> rfl

private theorem opt_op_none {α : Type} [Iris.CMRA α] (x : Option α) :
    x • (none : Option α) = x := by
  cases x <;> rfl

private theorem dfun_none_op {γ : Type} [Iris.CMRA γ]
    (g : BitVec 64 → Option γ) :
    (fun _ : BitVec 64 => (none : Option γ)) • g = g :=
  funext fun a => opt_none_op (g a)

private theorem dfun_op_none {γ : Type} [Iris.CMRA γ]
    (f : BitVec 64 → Option γ) :
    f • (fun _ : BitVec 64 => (none : Option γ)) = f :=
  funext fun a => opt_op_none (f a)

private theorem natAdd_zero_op (x : NatAdd) : (⟨0⟩ : NatAdd) • x = x := by
  rcases x with ⟨n⟩
  change NatAdd.mk (0 + n) = NatAdd.mk n
  rw [Nat.zero_add]

private theorem natAdd_op_zero (x : NatAdd) : x • (⟨0⟩ : NatAdd) = x := by
  rcases x with ⟨n⟩
  change NatAdd.mk (n + 0) = NatAdd.mk n
  rw [Nat.add_zero]

private theorem exclBound_none_op (x : ExclBound) : (⟨none⟩ : ExclBound) • x = x := by
  rcases x with ⟨b⟩; cases b <;> rfl

private theorem exclBound_op_none (x : ExclBound) : x • (⟨none⟩ : ExclBound) = x := by
  rcases x with ⟨b⟩; cases b <;> rfl

theorem memPoolFrag_disjoint (m : Memory) {dom1 dom2 : BitVec 64 → Bool}
    (hdisj : ∀ a, !(dom1 a && dom2 a) = true) :
    memPoolFrag m (fun a => dom1 a || dom2 a) = memPoolFrag m dom1 • memPoolFrag m dom2 := by
  refine MachineFrag.ext rfl rfl (funext fun a => ?_) (funext fun a => ?_) (funext fun _ => rfl)
    rfl rfl (funext fun _ => rfl) rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
  · have hd := hdisj a
    change (memPoolFrag m (fun x => dom1 x || dom2 x)).dataMem a =
      (memPoolFrag m dom1).dataMem a • (memPoolFrag m dom2).dataMem a
    cases hd1 : dom1 a <;> cases hd2 : dom2 a
    · simp only [memPoolFrag, hd1, hd2, Bool.false_or, Bool.false_eq_true, ↓reduceIte]; rfl
    · simp only [memPoolFrag, hd1, hd2, Bool.false_or, Bool.false_eq_true, ↓reduceIte]; rfl
    · have hr : (memPoolFrag m dom2).dataMem a = none := by
        simp only [memPoolFrag, hd2, Bool.false_eq_true, ↓reduceIte]
      rw [hr, opt_op_none]
      simp only [memPoolFrag, hd1, hd2, Bool.true_or, ↓reduceIte]
    · rw [hd1, hd2] at hd; cases hd
  · have hd := hdisj a
    change (memPoolFrag m (fun x => dom1 x || dom2 x)).codeMem a =
      (memPoolFrag m dom1).codeMem a • (memPoolFrag m dom2).codeMem a
    cases hd1 : dom1 a <;> cases hd2 : dom2 a
    · simp only [memPoolFrag, hd1, hd2, Bool.false_or, Bool.false_and, Bool.false_eq_true, ↓reduceIte]; rfl
    · simp only [memPoolFrag, hd1, hd2, Bool.false_or, Bool.false_and, Bool.false_eq_true, ↓reduceIte]; rfl
    · have hr : (memPoolFrag m dom2).codeMem a = none := by
        simp only [memPoolFrag, hd2, Bool.false_and, Bool.false_eq_true, ↓reduceIte]
      rw [hr, opt_op_none]
      simp only [memPoolFrag, hd1, hd2, Bool.true_or]
    · rw [hd1, hd2] at hd; cases hd

theorem memPoolFrag_carve (m : Memory) {dom sub : BitVec 64 → Bool}
    (hsub : ∀ a, sub a = true → dom a = true) :
    memPoolFrag m dom = memPoolFrag m sub • memPoolFrag m (fun a => dom a && !sub a) := by
  have hdom : dom = fun a => sub a || (dom a && !sub a) := by
    funext a
    cases hs : sub a
    · simp
    · simp [hsub a hs]
  conv => lhs; rw [hdom]
  exact memPoolFrag_disjoint m fun a => by cases sub a <;> simp

private theorem perm_rx_ne_rw : (some Perm.rx == some Perm.rw) = false := rfl
private theorem perm_rx_ne_none : (some Perm.rx == (none : Option Perm)) = false := rfl
private theorem perm_ro_ne_rw : (some Perm.ro == some Perm.rw) = false := rfl
private theorem perm_ro_ne_rx : (some Perm.ro == some Perm.rx) = false := rfl
private theorem perm_ro_ne_none : (some Perm.ro == (none : Option Perm)) = false := rfl
private theorem perm_rw_ne_rx : (some Perm.rw == some Perm.rx) = false := rfl
private theorem perm_rw_ne_none : (some Perm.rw == (none : Option Perm)) = false := rfl
private theorem perm_none_ne_rw : ((none : Option Perm) == some Perm.rw) = false := rfl
private theorem perm_none_ne_ro : ((none : Option Perm) == some Perm.ro) = false := rfl
private theorem perm_none_ne_rx : ((none : Option Perm) == some Perm.rx) = false := rfl

theorem memPoolFrag_range_rx (m : Memory) (addr : BitVec 64) (bs : List (BitVec 8))
    (hlen : bs.length ≤ 2 ^ 64)
    (hrx : ∀ i (hi : i < bs.length),
      m.perm (addr + BitVec.ofNat 64 i) = some Perm.rx ∧
      m.isLazyFree (addr + BitVec.ofNat 64 i) = false ∧
      m.read8 (addr + BitVec.ofNat 64 i) = bs[i]'hi) :
    memPoolFrag m (rangeDom addr bs.length) =
      fragCodeAt addr bs • fragPtsTo addr .discard bs := by
  refine MachineFrag.ext rfl rfl (funext fun a => ?_) (funext fun a => ?_) (funext fun _ => rfl)
    rfl rfl (funext fun _ => rfl) rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
  · change (memPoolFrag m (rangeDom addr bs.length)).dataMem a =
      (none : Option DataCellUR) • (fragPtsTo addr .discard bs).dataMem a
    by_cases hidx : (a - addr).toNat < bs.length
    · have ha : addr + BitVec.ofNat 64 (a - addr).toNat = a := by
        rw [BitVec.ofNat_toNat, BitVec.setWidth_eq, BitVec.add_comm, BitVec.sub_add_cancel]
      obtain ⟨hp, hlf, hr8⟩ := hrx (a - addr).toNat hidx
      rw [ha] at hp hlf hr8
      simp only [memPoolFrag, rangeDom, fragPtsTo, hlen, hidx, decide_true, hp, hlf, hr8,
        perm_rx_ne_rw, beq_self_eq_true, Bool.or_true, Bool.not_false, Bool.and_self,
        Bool.false_eq_true, ↓reduceIte, ↓reduceDIte]
      rfl
    · simp only [memPoolFrag, rangeDom, fragPtsTo, hlen, hidx, decide_false,
        Bool.false_eq_true, ↓reduceIte, ↓reduceDIte]
      rfl
  · change (memPoolFrag m (rangeDom addr bs.length)).codeMem a =
      (fragCodeAt addr bs).codeMem a • (none : Option CodeCellUR)
    rw [opt_op_none]
    by_cases hidx : (a - addr).toNat < bs.length
    · have ha : addr + BitVec.ofNat 64 (a - addr).toNat = a := by
        rw [BitVec.ofNat_toNat, BitVec.setWidth_eq, BitVec.add_comm, BitVec.sub_add_cancel]
      obtain ⟨hp, hlf, hr8⟩ := hrx (a - addr).toNat hidx
      rw [ha] at hp hlf hr8
      simp only [memPoolFrag, rangeDom, fragCodeAt, hlen, hidx, decide_true, hp, hlf, hr8,
        beq_self_eq_true, Bool.not_false, Bool.and_self, ↓reduceIte, ↓reduceDIte]
    · simp only [memPoolFrag, rangeDom, fragCodeAt, hlen, hidx, decide_false, Bool.false_and,
        Bool.false_eq_true, ↓reduceIte, ↓reduceDIte]

theorem memPoolFrag_range_ro (m : Memory) (addr : BitVec 64) (bs : List (BitVec 8))
    (hlen : bs.length ≤ 2 ^ 64)
    (hro : ∀ i (hi : i < bs.length),
      m.perm (addr + BitVec.ofNat 64 i) = some Perm.ro ∧
      m.isLazyFree (addr + BitVec.ofNat 64 i) = false ∧
      m.read8 (addr + BitVec.ofNat 64 i) = bs[i]'hi) :
    memPoolFrag m (rangeDom addr bs.length) = fragPtsTo addr .discard bs := by
  refine MachineFrag.ext rfl rfl (funext fun a => ?_) (funext fun a => ?_) (funext fun _ => rfl)
    rfl rfl (funext fun _ => rfl) rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
  · by_cases hidx : (a - addr).toNat < bs.length
    · have ha : addr + BitVec.ofNat 64 (a - addr).toNat = a := by
        rw [BitVec.ofNat_toNat, BitVec.setWidth_eq, BitVec.add_comm, BitVec.sub_add_cancel]
      obtain ⟨hp, hlf, hr8⟩ := hro (a - addr).toNat hidx
      rw [ha] at hp hlf hr8
      simp only [memPoolFrag, rangeDom, fragPtsTo, hlen, hidx, decide_true, hp, hlf, hr8,
        perm_ro_ne_rw, beq_self_eq_true, Bool.true_or, Bool.not_false, Bool.and_self,
        Bool.false_eq_true, ↓reduceIte, ↓reduceDIte]
    · simp only [memPoolFrag, rangeDom, fragPtsTo, hlen, hidx, decide_false,
        Bool.false_eq_true, ↓reduceIte, ↓reduceDIte]
  · change (memPoolFrag m (rangeDom addr bs.length)).codeMem a = none
    by_cases hidx : (a - addr).toNat < bs.length
    · have ha : addr + BitVec.ofNat 64 (a - addr).toNat = a := by
        rw [BitVec.ofNat_toNat, BitVec.setWidth_eq, BitVec.add_comm, BitVec.sub_add_cancel]
      obtain ⟨hp, _, _⟩ := hro (a - addr).toNat hidx
      rw [ha] at hp
      simp only [memPoolFrag, rangeDom, hidx, decide_true, hp, perm_ro_ne_rx, Bool.and_false,
        Bool.false_and, Bool.false_eq_true, ↓reduceIte]
    · simp only [memPoolFrag, rangeDom, hidx, decide_false, Bool.false_and,
        Bool.false_eq_true, ↓reduceIte]

theorem memPoolFrag_range_rw (m : Memory) (addr : BitVec 64) (bs : List (BitVec 8))
    (hlen : bs.length ≤ 2 ^ 64)
    (hrw : ∀ i (hi : i < bs.length),
      m.perm (addr + BitVec.ofNat 64 i) = some Perm.rw ∧
      m.isLazyFree (addr + BitVec.ofNat 64 i) = false ∧
      m.read8 (addr + BitVec.ofNat 64 i) = bs[i]'hi) :
    memPoolFrag m (rangeDom addr bs.length) = fragPtsTo addr (.own 1) bs := by
  refine MachineFrag.ext rfl rfl (funext fun a => ?_) (funext fun a => ?_) (funext fun _ => rfl)
    rfl rfl (funext fun _ => rfl) rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
  · by_cases hidx : (a - addr).toNat < bs.length
    · have ha : addr + BitVec.ofNat 64 (a - addr).toNat = a := by
        rw [BitVec.ofNat_toNat, BitVec.setWidth_eq, BitVec.add_comm, BitVec.sub_add_cancel]
      obtain ⟨hp, hlf, hr8⟩ := hrw (a - addr).toNat hidx
      rw [ha] at hp hlf hr8
      simp only [memPoolFrag, rangeDom, fragPtsTo, hlen, hidx, decide_true, hp, hlf, hr8,
        beq_self_eq_true, Bool.not_false, ↓reduceIte, ↓reduceDIte]
    · simp only [memPoolFrag, rangeDom, fragPtsTo, hlen, hidx, decide_false,
        Bool.false_eq_true, ↓reduceIte, ↓reduceDIte]
  · change (memPoolFrag m (rangeDom addr bs.length)).codeMem a = none
    by_cases hidx : (a - addr).toNat < bs.length
    · have ha : addr + BitVec.ofNat 64 (a - addr).toNat = a := by
        rw [BitVec.ofNat_toNat, BitVec.setWidth_eq, BitVec.add_comm, BitVec.sub_add_cancel]
      obtain ⟨hp, _, _⟩ := hrw (a - addr).toNat hidx
      rw [ha] at hp
      simp only [memPoolFrag, rangeDom, hidx, decide_true, hp, perm_rw_ne_rx, Bool.and_false,
        Bool.false_and, Bool.false_eq_true, ↓reduceIte]
    · simp only [memPoolFrag, rangeDom, hidx, decide_false, Bool.false_and,
        Bool.false_eq_true, ↓reduceIte]

/-- Core adequacy theorem with excused stop (`SafeRunOr onExit onStop s0`): if `s0.mem` satisfies
    `UserVaMapped`, `f0` satisfies `MachineRelProp s0 f0`, and
    `ownFrag f0 ∗ ownStopAllowed onStop ⊢ ExecAtRaw onExit entryPc` at a running initial state `s0`
    with `s0.pc = entryPc`, then `SafeRunOr onExit onStop s0` holds in the ground logic. -/
theorem adequacy_safeRunOr_raw {onExit : ProcessOutcome → Prop} {onStop : State → Prop}
    {s0 : State} {entryPc : BitVec 64} {f0 : MachineFrag}
    (hrun : s0.status = .Running)
    (hpc : s0.pc = entryPc)
    (hva : UserVaMapped s0.mem)
    (hrel : MachineRelProp s0 f0)
    (hexec : iprop(ownFrag f0 ∗ ownStopAllowed onStop) ⊢ ExecAtRaw onExit entryPc)
    (hsig : SigStateInv s0 := by decide) :
    SafeRunOr onExit onStop s0 := by
  let onStopFull : StopPred := fun _ st => onStop st
  have h1 : iprop(ownFrag f0 ∗ ownStopAllowed onStop) ⊢
      iprop(⌜s0.status = .Running ∧ s0.pc = entryPc ∧ ([s0] : List State).getLast? = some s0⌝ -∗
        StateInterpTrace onStopFull [s0] s0 -∗
        |==> ⌜SafeRunTrace onExit onStopFull [s0] s0⌝) := by
    unfold ExecAtRaw at hexec
    exact (((hexec.trans (Iris.BI.forall_elim (DiscreteVal.mk onStopFull))).trans
      (Iris.BI.forall_elim [s0])).trans (Iris.BI.forall_elim s0))
  have h2 :
      iprop(StateInterpTrace onStopFull [s0] s0 ∗ (ownFrag f0 ∗ ownStopAllowed onStop)) ⊢
        |==> (⌜SafeRunTrace onExit onStopFull [s0] s0⌝ : Iris.UPred WorldUR) := by
    have h1' : iprop(ownFrag f0 ∗ ownStopAllowed onStop) ⊢
        iprop(StateInterpTrace onStopFull [s0] s0 -∗
          |==> ⌜SafeRunTrace onExit onStopFull [s0] s0⌝) :=
      (pure_sep_intro_l ⟨hrun, hpc, rfl⟩ h1).trans
        (Iris.BI.sep_symm.trans (Iris.BI.wand_elim .rfl))
    exact Iris.BI.sep_symm.trans ((Iris.BI.sep_mono h1' .rfl).trans (Iris.BI.wand_elim .rfl))
  have h3 :
      iprop(StateInterpTrace onStopFull [s0] s0 ∗ (ownFrag f0 ∗ ownStopAllowed onStop)) ⊢
        (⌜SafeRunTrace onExit onStopFull [s0] s0⌝ : Iris.UPred WorldUR) :=
    h2.trans bupd_pure_elim
  let x0 : WorldUR :=
    (Iris.CMRA.op (authState s0) (◯V f0),
      (Iris.CMRA.op (authStopTrace onStopFull [s0]) (fragStopAllowed onStop),
        (Iris.UCMRA.unit : GhostUR)))
  have hv0 : ✓{0} x0 := by
    refine ⟨?_, ⟨?_, Iris.UCMRA.unit_valid.validN⟩⟩
    · exact (View.auth_one_op_frag_validN_iff (R := MachineViewRel) (n := 0)).mpr ⟨hva, hsig, hrel⟩
    · refine (View.auth_one_op_frag_validN_iff (R := StopTraceViewRel) (n := 0)).mpr ⟨?_, ?_⟩
      · intro ag hag
        injection hag with heq
        subst heq
        exact .rfl
      · intro _ _ h
        exact nomatch h
  have hop_eq :
      iprop(StateInterpTrace onStopFull [s0] s0 ∗ (ownFrag f0 ∗ ownStopAllowed onStop)) =
        UPred.ownM x0 := by
    have hsi :
        StateInterpTrace onStopFull [s0] s0 =
          UPred.ownM (authState s0, (authStopTrace onStopFull [s0], (Iris.UCMRA.unit : GhostUR))) := by
      unfold StateInterpTrace StateInterp StopTraceInterp stopTraceWorld
      rw [← (UPred.ownM_op _ _).to_eq]
      exact congrArg UPred.ownM
        (Prod.ext
          (by
            change Iris.CMRA.op (authState s0) Iris.UCMRA.unit = authState s0
            rw [Iris.CMRA.comm, Iris.UCMRA.unit_left_id])
          (Prod.ext Iris.UCMRA.unit_left_id Iris.UCMRA.unit_left_id))
    have hfr :
        iprop(ownFrag f0 ∗ ownStopAllowed onStop) =
          UPred.ownM (◯V f0, (fragStopAllowed onStop, (Iris.UCMRA.unit : GhostUR))) := by
      unfold ownFrag ownStopAllowed ownStopTrace fragStopAllowed machineFragWorld stopTraceWorld
      rw [← (UPred.ownM_op _ _).to_eq]
      exact congrArg UPred.ownM
        (Prod.ext
          (by
            change Iris.CMRA.op (◯V f0) Iris.UCMRA.unit = ◯V f0
            rw [Iris.CMRA.comm, Iris.UCMRA.unit_left_id])
          (Prod.ext Iris.UCMRA.unit_left_id Iris.UCMRA.unit_left_id))
    rw [hsi, hfr, ← (UPred.ownM_op _ _).to_eq]
    exact congrArg UPred.ownM (Prod.ext rfl (Prod.ext rfl Iris.UCMRA.unit_left_id))
  rw [hop_eq] at h3
  have hown0 : (UPred.ownM x0) 0 ⟨x0, hv0⟩ :=
    ⟨Iris.UCMRA.unit, Iris.OFE.Dist.of_eq (by rw [Iris.CMRA.comm, Iris.UCMRA.unit_left_id])⟩
  exact SafeRunTrace.to_safeRunOr (h3 0 ⟨x0, hv0⟩ hown0)

/-- Core adequacy theorem for `ExecAtRaw`: if `s0.mem` satisfies `UserVaMapped`, `f0` satisfies
    `MachineRelProp s0 f0`, and `ownFrag f0 ⊢ ExecAtRaw onExit entryPc` at a running initial state
    `s0` with `s0.pc = entryPc`, then `SafeRun onExit s0` holds in the ground logic. -/
theorem adequacy_safeRun_raw {onExit : ProcessOutcome → Prop} {s0 : State} {entryPc : BitVec 64}
    {f0 : MachineFrag}
    (hrun : s0.status = .Running)
    (hpc : s0.pc = entryPc)
    (hva : UserVaMapped s0.mem)
    (hrel : MachineRelProp s0 f0)
    (hexec : ownFrag f0 ⊢ ExecAtRaw onExit entryPc)
    (hsig : SigStateInv s0 := by decide) :
    SafeRun onExit s0 :=
  SafeRunOr.iff_safeRun.mp
    (adequacy_safeRunOr_raw hrun hpc hva hrel (sep_elim_l.trans hexec) hsig)

theorem processRunsTo_mono_oom {prog : Program} {s0 : State} {post : ProcessOutcome → Prop}
    {oom : State → Prop}
    (h : ProcessRunsTo prog s0 post (fun _ => False)) :
    ProcessRunsTo prog s0 post oom := by
  refine ⟨?_, ?_⟩
  · rcases h.1 with ⟨out, hex, hp⟩ | ⟨sf, _, _, hf⟩
    · exact .inl ⟨out, hex, hp⟩
    · exact False.elim hf
  · intro s' hsteps
    rcases h.2 s' hsteps with hterm | ⟨_, hf⟩ | hstep
    · exact .inl hterm
    · exact False.elim hf
    · exact .inr (.inr hstep)

/-- Process-level adequacy corollary with excused stop
    (`ProcessRunsTo Program.pureMem s0 onExit oom ∨ ∃ u, ...`). -/
theorem adequacy_processRunsTo_or_stop_raw {onExit : ProcessOutcome → Prop}
    {onStop : State → Prop} {oom : State → Prop} {s0 : State} {entryPc : BitVec 64}
    {f0 : MachineFrag}
    (hrun : s0.status = .Running)
    (hpc : s0.pc = entryPc)
    (hva : UserVaMapped s0.mem)
    (hrel : MachineRelProp s0 f0)
    (hexec : iprop(ownFrag f0 ∗ ownStopAllowed onStop) ⊢ ExecAtRaw onExit entryPc)
    (hsig : SigStateInv s0 := by decide) :
    ProcessRunsTo Program.pureMem s0 onExit oom ∨
      (∃ u, Steps Program.pureMem s0 u ∧ u.status = .Running ∧ onStop u) := by
  rcases (adequacy_safeRunOr_raw hrun hpc hva hrel hexec hsig).to_processRunsTo_or_stop with
    hruns | hstop
  · exact .inl (processRunsTo_mono_oom hruns)
  · exact .inr hstop

/-- Process-level partial-correctness adequacy corollary (`ProcessPartialRunsTo Program.pureMem`)
    when excused stops preserve `ProcessPartialRunsTo`. -/
theorem adequacy_processPartialRunsTo_or_stop_raw {onExit : ProcessOutcome → Prop}
    {onStop : State → Prop} {oom : State → Prop} {s0 : State} {entryPc : BitVec 64}
    {f0 : MachineFrag}
    (hrun : s0.status = .Running)
    (hpc : s0.pc = entryPc)
    (hva : UserVaMapped s0.mem)
    (hrel : MachineRelProp s0 f0)
    (hexec : iprop(ownFrag f0 ∗ ownStopAllowed onStop) ⊢ ExecAtRaw onExit entryPc)
    (hstop_part : ∀ u, u.status = .Running → onStop u →
      ProcessPartialRunsTo Program.pureMem u onExit oom)
    (hsig : SigStateInv s0 := by decide) :
    ProcessPartialRunsTo Program.pureMem s0 onExit oom :=
  (adequacy_safeRunOr_raw hrun hpc hva hrel hexec hsig).to_processPartialRunsTo hstop_part

/-- Process-level adequacy corollary (`ProcessRunsTo Program.pureMem s0 onExit oom`). -/
theorem adequacy_processRunsTo_raw {onExit : ProcessOutcome → Prop}
    {oom : State → Prop} {s0 : State} {entryPc : BitVec 64} {f0 : MachineFrag}
    (hrun : s0.status = .Running)
    (hpc : s0.pc = entryPc)
    (hva : UserVaMapped s0.mem)
    (hrel : MachineRelProp s0 f0)
    (hexec : ownFrag f0 ⊢ ExecAtRaw onExit entryPc)
    (hsig : SigStateInv s0 := by decide) :
    ProcessRunsTo Program.pureMem s0 onExit oom :=
  processRunsTo_mono_oom
    (SafeRun.to_processRunsTo (adequacy_safeRun_raw hrun hpc hva hrel hexec hsig))

theorem memPoolFrag_dataCellRel (m : Memory) (a : BitVec 64) (c : DataCellUR)
    (hc : (memPoolFrag m (fun _ => true)).dataMem a = some c) :
    DataCellRel m a c := by
  simp only [memPoolFrag, ↓reduceIte] at hc
  by_cases hrw : m.perm a = some Perm.rw
  · simp only [hrw, beq_self_eq_true, ↓reduceIte] at hc
    cases hlf : m.isLazyFree a
    · simp only [hlf, Bool.not_false, ↓reduceIte] at hc
      injection hc with hceq; subst hceq
      exact ⟨Iris.DFrac.valid_own_one, m.read8 a, rfl, hlf, rfl, hrw⟩
    · simp [hlf] at hc
  · have hrw_f : (m.perm a == some Perm.rw) = false :=
      Bool.eq_false_iff.mpr fun h => hrw (eq_of_beq h)
    simp only [hrw_f, Bool.false_eq_true, ↓reduceIte] at hc
    cases hlf : m.isLazyFree a
    · by_cases hro : m.perm a = some Perm.ro
      · simp only [hro, hlf, beq_self_eq_true, Bool.true_or, Bool.not_false, Bool.and_self,
          ↓reduceIte] at hc
        injection hc with hceq; subst hceq
        refine ⟨trivial, m.read8 a, rfl, hlf, rfl, ?_⟩
        rw [hro]; rfl
      · have hro_f : (m.perm a == some Perm.ro) = false :=
          Bool.eq_false_iff.mpr fun h => hro (eq_of_beq h)
        by_cases hrx : m.perm a = some Perm.rx
        · simp only [hrx, hlf, beq_self_eq_true, Bool.or_true, Bool.not_false, ↓reduceIte] at hc
          injection hc with hceq; subst hceq
          refine ⟨trivial, m.read8 a, rfl, hlf, rfl, ?_⟩
          rw [hrx]; rfl
        · have hrx_f : (m.perm a == some Perm.rx) = false :=
            Bool.eq_false_iff.mpr fun h => hrx (eq_of_beq h)
          simp [hro_f, hrx_f] at hc
    · simp [hlf] at hc

theorem memPoolFrag_codeMem_rel (m : Memory) (a : BitVec 64) (ag : CodeCellUR)
    (hc : (memPoolFrag m (fun _ => true)).codeMem a = some ag) :
    ∃ b : BitVec 8, ag = Iris.toAgree ⟨b⟩ ∧ m.perm a = some Perm.rx ∧
      m.isLazyFree a = false ∧ m.read8 a = b := by
  simp only [memPoolFrag, Bool.true_and] at hc
  by_cases hlf : m.isLazyFree a = false
  · by_cases hrx : m.perm a = some Perm.rx
    · simp only [hrx, hlf, beq_self_eq_true, Bool.not_false, Bool.and_self, ↓reduceIte] at hc
      injection hc with heq; subst heq
      exact ⟨m.read8 a, rfl, hrx, hlf, rfl⟩
    · have hrx_f : (m.perm a == some Perm.rx) = false :=
        Bool.eq_false_iff.mpr fun h => hrx (eq_of_beq h)
      simp [hrx_f] at hc
  · have hlf_t : m.isLazyFree a = true := by cases h : m.isLazyFree a <;> simp_all
    simp [hlf_t] at hc

/-- Direct struct representation of the unconditional base `MachineFrag` of `s : State` at
    VA-slot granularity `g`. -/
noncomputable def stateBaseFragStructAt (g : VaGranularity) (s : State) : MachineFrag where
  regs      := some (.excl ⟨MachineRegs.ofState s⟩)
  tpidr     := some (.own 1, Iris.toAgree ⟨s.tpidrEl0⟩)
  dataMem   := (memPoolFrag s.mem (fun _ => true)).dataMem
  codeMem   := (memPoolFrag s.mem (fun _ => true)).codeMem
  exclBound := ⟨none⟩
  os :=
    { anonMem     := fun _ => none
      brk         := some (.excl ⟨(s.brkStart, s.brk)⟩)
      physBudget  := ⟨s.physMemAvail⟩
      fds         := fun _ => none
      fdCredit    := ⟨freeDynamicFds s.fs⟩
      stdin       := none
      stdout      := some (.excl ⟨ProcessOutcome.traceStreamBytes .stdout s.trace⟩)
      stderr      := some (.excl ⟨ProcessOutcome.traceStreamBytes .stderr s.trace⟩)
      fsEntries   := some (.own 1, Iris.toAgree ⟨s.fs.entries⟩)
      vaSlots     := VaAccount.ofPool g { val := freeVaSlotsAt g s.mem }
      sigActions  := some (.excl ⟨s.sigActions⟩)
      sigAltStack := some (.excl ⟨s.sigAltStack⟩)
      oracle      := some (.own 1, Iris.toAgree ⟨s.oracle⟩)
      oracleIdx   := some (.excl ⟨s.oracleIdx⟩)
      sigMask     := some (.excl ⟨s.sigMask⟩)
      sigPending  := some (.excl ⟨s.sigPending⟩) }

noncomputable abbrev stateBaseFragStruct (s : State) : MachineFrag :=
  stateBaseFragStructAt .gib64 s

local infixr:65 " ⊙ " => Iris.CMRA.op

/-- Unconditional initial `MachineFrag` for any `s : State` (excluding `fds 0/1/2`) at VA-slot
    granularity `g`. -/
noncomputable def stateBaseFragAt (g : VaGranularity) (s : State) : MachineFrag :=
  fragRegs (MachineRegs.ofState s) ⊙
  fragTpidr (.own 1) s.tpidrEl0 ⊙
  fragBrk s.brkStart s.brk ⊙
  fragPhysMem s.physMemAvail ⊙
  fragFdCredit (freeDynamicFds s.fs) ⊙
  fragVaSlotsAt g (freeVaSlotsAt g s.mem) ⊙
  fragSigActions s.sigActions ⊙
  fragSigAltStack s.sigAltStack ⊙
  fragSigMask s.sigMask ⊙
  fragSigPending s.sigPending ⊙
  fragOracle (.own 1) s.oracle ⊙
  fragOracleIdx s.oracleIdx ⊙
  fragStdout (ProcessOutcome.traceStreamBytes .stdout s.trace) ⊙
  fragStderr (ProcessOutcome.traceStreamBytes .stderr s.trace) ⊙
  fragFsEntries (.own 1) s.fs.entries ⊙
  memPoolFrag s.mem (fun _ => true)

noncomputable abbrev stateBaseFrag (s : State) : MachineFrag :=
  stateBaseFragAt .gib64 s

theorem stateBaseFragAt_eq_struct (g : VaGranularity) (s : State) :
    stateBaseFragAt g s = stateBaseFragStructAt g s := by
  refine MachineFrag.ext ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_
  · simp only [stateBaseFragAt, stateBaseFragStructAt, MachineFrag.op_regs, fragRegs, fragTpidr,
      fragBrk, fragPhysMem, fragFdCredit, fragVaSlotsAt, fragSigActions, fragSigAltStack,
      fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, opt_op_none]
  · simp only [stateBaseFragAt, stateBaseFragStructAt, MachineFrag.op_tpidr, fragRegs, fragTpidr,
      fragBrk, fragPhysMem, fragFdCredit, fragVaSlotsAt, fragSigActions, fragSigAltStack,
      fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, opt_none_op, opt_op_none]
  · simp only [stateBaseFragAt, stateBaseFragStructAt, MachineFrag.op_dataMem, fragRegs, fragTpidr,
      fragBrk, fragPhysMem, fragFdCredit, fragVaSlotsAt, fragSigActions, fragSigAltStack,
      fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, dfun_none_op]
  · simp only [stateBaseFragAt, stateBaseFragStructAt, MachineFrag.op_codeMem, fragRegs, fragTpidr,
      fragBrk, fragPhysMem, fragFdCredit, fragVaSlotsAt, fragSigActions, fragSigAltStack,
      fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, dfun_none_op]
  · simp only [stateBaseFragAt, stateBaseFragStructAt, MachineFrag.op_anonMem, MachineFragFor.anonMem, fragRegs, fragTpidr,
      fragBrk, fragPhysMem, fragFdCredit, fragVaSlotsAt, fragSigActions, fragSigAltStack,
      fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, dfun_none_op]
  · simp only [stateBaseFragAt, stateBaseFragStructAt, MachineFrag.op_brk, MachineFragFor.brk, fragRegs, fragTpidr,
      fragBrk, fragPhysMem, fragFdCredit, fragVaSlotsAt, fragSigActions, fragSigAltStack,
      fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, opt_none_op, opt_op_none]
  · simp only [stateBaseFragAt, stateBaseFragStructAt, MachineFrag.op_physBudget, MachineFragFor.physBudget, fragRegs, fragTpidr,
      fragBrk, fragPhysMem, fragFdCredit, fragVaSlotsAt, fragSigActions, fragSigAltStack,
      fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, natAdd_zero_op, natAdd_op_zero]
  · simp only [stateBaseFragAt, stateBaseFragStructAt, MachineFrag.op_fds, MachineFragFor.fds, fragRegs, fragTpidr,
      fragBrk, fragPhysMem, fragFdCredit, fragVaSlotsAt, fragSigActions, fragSigAltStack,
      fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, dfun_none_op]
  · simp only [stateBaseFragAt, stateBaseFragStructAt, MachineFrag.op_fdCredit, MachineFragFor.fdCredit, fragRegs, fragTpidr,
      fragBrk, fragPhysMem, fragFdCredit, fragVaSlotsAt, fragSigActions, fragSigAltStack,
      fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, natAdd_zero_op, natAdd_op_zero]
  · simp only [stateBaseFragAt, stateBaseFragStructAt, MachineFrag.op_stdin, MachineFragFor.stdin, fragRegs, fragTpidr,
      fragBrk, fragPhysMem, fragFdCredit, fragVaSlotsAt, fragSigActions, fragSigAltStack,
      fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, opt_none_op]
  · simp only [stateBaseFragAt, stateBaseFragStructAt, MachineFrag.op_stdout, MachineFragFor.stdout, fragRegs, fragTpidr,
      fragBrk, fragPhysMem, fragFdCredit, fragVaSlotsAt, fragSigActions, fragSigAltStack,
      fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, opt_none_op, opt_op_none]
  · simp only [stateBaseFragAt, stateBaseFragStructAt, MachineFrag.op_stderr, MachineFragFor.stderr, fragRegs, fragTpidr,
      fragBrk, fragPhysMem, fragFdCredit, fragVaSlotsAt, fragSigActions, fragSigAltStack,
      fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, opt_none_op, opt_op_none]
  · simp only [stateBaseFragAt, stateBaseFragStructAt, MachineFrag.op_fsEntries, MachineFragFor.fsEntries, fragRegs, fragTpidr,
      fragBrk, fragPhysMem, fragFdCredit, fragVaSlotsAt, fragSigActions, fragSigAltStack,
      fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, opt_none_op, opt_op_none]
  · simp only [stateBaseFragAt, stateBaseFragStructAt, MachineFrag.op_vaSlots, MachineFragFor.vaSlots, fragRegs, fragTpidr,
      fragBrk, fragPhysMem, fragFdCredit, fragVaSlotsAt, fragSigActions, fragSigAltStack,
      fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, vaAccount_zero_op, vaAccount_op_zero]
  · simp only [stateBaseFragAt, stateBaseFragStructAt, MachineFrag.op_sigActions, MachineFragFor.sigActions, fragRegs, fragTpidr,
      fragBrk, fragPhysMem, fragFdCredit, fragVaSlotsAt, fragSigActions, fragSigAltStack,
      fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, opt_none_op, opt_op_none]
  · simp only [stateBaseFragAt, stateBaseFragStructAt, MachineFrag.op_sigAltStack, MachineFragFor.sigAltStack, fragRegs, fragTpidr,
      fragBrk, fragPhysMem, fragFdCredit, fragVaSlotsAt, fragSigActions, fragSigAltStack,
      fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, opt_none_op, opt_op_none]
  · simp only [stateBaseFragAt, stateBaseFragStructAt, MachineFrag.op_exclBound, fragRegs, fragTpidr,
      fragBrk, fragPhysMem, fragFdCredit, fragVaSlotsAt, fragSigActions, fragSigAltStack,
      fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, exclBound_none_op]
  · simp only [stateBaseFragAt, stateBaseFragStructAt, MachineFrag.op_oracle, MachineFragFor.oracle, fragRegs, fragTpidr,
      fragBrk, fragPhysMem, fragFdCredit, fragVaSlotsAt, fragSigActions, fragSigAltStack,
      fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, opt_none_op, opt_op_none]
  · simp only [stateBaseFragAt, stateBaseFragStructAt, MachineFrag.op_oracleIdx, MachineFragFor.oracleIdx, fragRegs, fragTpidr,
      fragBrk, fragPhysMem, fragFdCredit, fragVaSlotsAt, fragSigActions, fragSigAltStack,
      fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, opt_none_op, opt_op_none]
  · simp only [stateBaseFragAt, stateBaseFragStructAt, MachineFrag.op_sigMask, MachineFragFor.sigMask, fragRegs, fragTpidr,
      fragBrk, fragPhysMem, fragFdCredit, fragVaSlotsAt, fragSigActions, fragSigAltStack,
      fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, opt_none_op, opt_op_none]
  · simp only [stateBaseFragAt, stateBaseFragStructAt, MachineFrag.op_sigPending, MachineFragFor.sigPending, fragRegs, fragTpidr,
      fragBrk, fragPhysMem, fragFdCredit, fragVaSlotsAt, fragSigActions, fragSigAltStack,
      fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, opt_none_op, opt_op_none]

theorem stateBaseFrag_eq_struct (s : State) :
    stateBaseFrag s = stateBaseFragStruct s :=
  stateBaseFragAt_eq_struct .gib64 s

theorem machineRelProp_stateBaseFragAt (g : VaGranularity) (s : State) :
    MachineRelProp s (stateBaseFragAt g s) := by
  rw [stateBaseFragAt_eq_struct]
  dsimp only [MachineRelProp, stateBaseFragStructAt]
  generalize freeDynamicFds s.fs = nfd
  refine ⟨rfl, ⟨Iris.DFrac.valid_own_one, rfl⟩, memPoolFrag_dataCellRel s.mem,
    memPoolFrag_codeMem_rel s.mem, (fun _ _ h => nomatch h), ⟨rfl, rfl⟩,
    Nat.le_refl s.physMemAvail, (fun _ _ h => nomatch h), Nat.le_refl nfd, trivial, rfl, rfl,
    ⟨Iris.DFrac.valid_own_one, rfl⟩, vaSlotsRel_freeVaSlots_at g s.mem, rfl, rfl,
    (fun _ h => nomatch h), ⟨Iris.DFrac.valid_own_one, rfl⟩, Nat.le_refl s.oracleIdx, rfl, rfl⟩

theorem machineRelProp_stateBaseFrag (s : State) :
    MachineRelProp s (stateBaseFrag s) :=
  machineRelProp_stateBaseFragAt .gib64 s

private theorem foldl_preserves_fds {α : Type} (f : FsState → α → FsState)
    (hf : ∀ fs x, (f fs x).fds = fs.fds) (l : List α) (fs0 : FsState) :
    (l.foldl f fs0).fds = fs0.fds := by
  induction l generalizing fs0 with
  | nil => rfl
  | cons x xs ih => rw [List.foldl_cons, ih, hf]

theorem initFsState_fds (inputs : ProcessInputs) (k : BitVec 64) :
    (initFsState inputs).fds k =
      if k == 2#64 then some stdioOutFd
      else if k == 1#64 then some stdioOutFd
      else if k == 0#64 then some (stdioStdinFd 0)
      else none := by
  unfold initFsState
  dsimp only [FsState.setFd]
  have h0_entry : ∀ (acc : FsState) (pref : FsPath),
      (acc.setEntry pref (some .dir)).fds = acc.fds := fun _ _ => rfl
  have h1 : ∀ (fs : FsState) (d : String),
      ((FsPath.nonEmptyPrefixes (normalizePath d)).foldl
        (fun acc pref => acc.setEntry pref (some .dir)) fs).fds = fs.fds :=
    fun fs d => foldl_preserves_fds (fun acc pref => acc.setEntry pref (some .dir)) h0_entry _ fs
  have hdirs : (inputs.dirs.foldl
      (fun fs d => (FsPath.nonEmptyPrefixes (normalizePath d)).foldl
        (fun acc pref => acc.setEntry pref (some .dir)) fs) ({} : FsState)).fds = (fun _ => none) :=
    foldl_preserves_fds _ h1 inputs.dirs ({} : FsState)
  have h2 : ∀ (fs : FsState) (x : String × List (BitVec 8)),
      (let withAnc := ((FsPath.nonEmptyPrefixes (normalizePath x.1)).dropLast).foldl
          (fun acc pref => acc.setEntry pref (some .dir)) fs
       withAnc.setFile x.1 (some (.file x.2))).fds = fs.fds := by
    intro fs ⟨p, bs⟩
    change (((FsPath.nonEmptyPrefixes (normalizePath p)).dropLast).foldl
      (fun acc pref => acc.setEntry pref (some .dir)) fs).fds = fs.fds
    exact foldl_preserves_fds (fun acc pref => acc.setEntry pref (some .dir)) h0_entry _ fs
  have hfiles : (inputs.files.foldl
      (fun fs (p, bs) =>
        let withAnc := ((FsPath.nonEmptyPrefixes (normalizePath p)).dropLast).foldl
          (fun acc pref => acc.setEntry pref (some .dir)) fs
        withAnc.setFile p (some (.file bs)))
      (inputs.dirs.foldl
        (fun fs d => (FsPath.nonEmptyPrefixes (normalizePath d)).foldl
          (fun acc pref => acc.setEntry pref (some .dir)) fs) ({} : FsState))).fds = (fun _ => none) :=
    (foldl_preserves_fds _ h2 inputs.files _).trans hdirs
  rw [hfiles]
  rfl

theorem freeDynamicFds_initFsState (inputs : ProcessInputs) :
    freeDynamicFds (initFsState inputs) = FsState.maxOpenFds - 3 := by
  unfold freeDynamicFds
  have hall : ∀ i ∈ List.range (FsState.maxOpenFds - 3),
      ((initFsState inputs).fds (BitVec.ofNat 64 (i + 3)) == none) = true := by
    intro i hi
    have hlt : i < FsState.maxOpenFds - 3 := List.mem_range.mp hi
    rw [initFsState_fds]
    have hne2 : BitVec.ofNat 64 (i + 3) ≠ 2#64 := fun h => by
      have hv := congrArg BitVec.toNat h; simp [FsState.maxOpenFds] at hlt hv; omega
    have hne1 : BitVec.ofNat 64 (i + 3) ≠ 1#64 := fun h => by
      have hv := congrArg BitVec.toNat h; simp [FsState.maxOpenFds] at hlt hv; omega
    have hne0 : BitVec.ofNat 64 (i + 3) ≠ 0#64 := fun h => by
      have hv := congrArg BitVec.toNat h; simp [FsState.maxOpenFds] at hlt hv; omega
    simp [hne2, hne1, hne0]
  rw [List.countP_eq_length_filter, List.filter_eq_self.mpr hall, List.length_range]

/-- Direct struct representation of `fullStateFragAt g s`. -/
noncomputable def fullStateFragStructAt (g : VaGranularity) (s : State) : MachineFrag :=
  { stateBaseFragStructAt g s with
    os := { (stateBaseFragStructAt g s).os with
      stdin := some (.excl ⟨s.fs.stdin⟩)
      fds   := fun k =>
        if k == 1#64 || k == 2#64 then some (.own 1, Iris.toAgree ⟨stdioOutFd⟩) else none } }

noncomputable abbrev fullStateFragStruct (s : State) : MachineFrag :=
  fullStateFragStructAt .gib64 s

/-- Full initial `MachineFrag` for a freshly loaded process state (`stdin` + `fds 1/2` +
    `stateBaseFragAt g s`). -/
noncomputable def fullStateFragAt (g : VaGranularity) (s : State) : MachineFrag :=
  fragStdin s.fs.stdin ⊙
  fragFdOwn 1#64 (.own 1) stdioOutFd ⊙
  fragFdOwn 2#64 (.own 1) stdioOutFd ⊙
  stateBaseFragAt g s

noncomputable abbrev fullStateFrag (s : State) : MachineFrag :=
  fullStateFragAt .gib64 s

theorem fullStateFragAt_eq_struct (g : VaGranularity) (s : State) :
    fullStateFragAt g s = fullStateFragStructAt g s := by
  unfold fullStateFragAt
  rw [stateBaseFragAt_eq_struct]
  refine MachineFrag.ext ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_
  · simp only [fullStateFragStructAt, stateBaseFragStructAt, MachineFrag.op_regs, fragStdin,
      fragFdOwn, opt_none_op]
  · simp only [fullStateFragStructAt, stateBaseFragStructAt, MachineFrag.op_tpidr, fragStdin,
      fragFdOwn, opt_none_op]
  · simp only [fullStateFragStructAt, stateBaseFragStructAt, MachineFrag.op_dataMem, fragStdin,
      fragFdOwn, dfun_none_op]
  · simp only [fullStateFragStructAt, stateBaseFragStructAt, MachineFrag.op_codeMem, fragStdin,
      fragFdOwn, dfun_none_op]
  · simp only [fullStateFragStructAt, stateBaseFragStructAt, MachineFrag.op_anonMem, MachineFragFor.anonMem, fragStdin,
      fragFdOwn, dfun_none_op]
  · simp only [fullStateFragStructAt, stateBaseFragStructAt, MachineFrag.op_brk, MachineFragFor.brk, fragStdin,
      fragFdOwn, opt_none_op]
  · simp only [fullStateFragStructAt, stateBaseFragStructAt, MachineFrag.op_physBudget, MachineFragFor.physBudget, fragStdin,
      fragFdOwn, natAdd_zero_op]
  · simp only [fullStateFragStructAt, stateBaseFragStructAt, MachineFrag.op_fds, MachineFragFor.fds, fragStdin,
      dfun_none_op, dfun_op_none]
    funext k
    by_cases h1 : k = 1#64
    · subst h1; rfl
    · by_cases h2 : k = 2#64
      · subst h2; rfl
      · have hb1 : (k == 1#64) = false := Bool.eq_false_iff.mpr fun h => h1 (eq_of_beq h)
        have hb2 : (k == 2#64) = false := Bool.eq_false_iff.mpr fun h => h2 (eq_of_beq h)
        have hf1 : (fragFdOwn 1#64 (.own 1) stdioOutFd).fds k = none := by
          simp [fragFdOwn, h1]
        have hf2 : (fragFdOwn 2#64 (.own 1) stdioOutFd).fds k = none := by
          simp [fragFdOwn, h2]
        change ((fragFdOwn 1#64 (.own 1) stdioOutFd).fds k •
          (fragFdOwn 2#64 (.own 1) stdioOutFd).fds k) =
          (if (k == 1#64 || k == 2#64) = true then some (.own 1, Iris.toAgree ⟨stdioOutFd⟩) else none)
        rw [hf1, hf2, hb1, hb2]; rfl
  · simp only [fullStateFragStructAt, stateBaseFragStructAt, MachineFrag.op_fdCredit, MachineFragFor.fdCredit, fragStdin,
      fragFdOwn, natAdd_zero_op]
  · simp only [fullStateFragStructAt, stateBaseFragStructAt, MachineFrag.op_stdin, MachineFragFor.stdin, fragStdin,
      fragFdOwn, opt_op_none]
  · simp only [fullStateFragStructAt, stateBaseFragStructAt, MachineFrag.op_stdout, MachineFragFor.stdout, fragStdin,
      fragFdOwn, opt_none_op]
  · simp only [fullStateFragStructAt, stateBaseFragStructAt, MachineFrag.op_stderr, MachineFragFor.stderr, fragStdin,
      fragFdOwn, opt_none_op]
  · simp only [fullStateFragStructAt, stateBaseFragStructAt, MachineFrag.op_fsEntries, MachineFragFor.fsEntries, fragStdin,
      fragFdOwn, opt_none_op]
  · simp only [fullStateFragStructAt, stateBaseFragStructAt, MachineFrag.op_vaSlots, MachineFragFor.vaSlots, fragStdin,
      fragFdOwn, vaAccount_zero_op]
  · simp only [fullStateFragStructAt, stateBaseFragStructAt, MachineFrag.op_sigActions, MachineFragFor.sigActions, fragStdin,
      fragFdOwn, opt_none_op]
  · simp only [fullStateFragStructAt, stateBaseFragStructAt, MachineFrag.op_sigAltStack, MachineFragFor.sigAltStack, fragStdin,
      fragFdOwn, opt_none_op]
  · simp only [fullStateFragStructAt, stateBaseFragStructAt, MachineFrag.op_exclBound, fragStdin,
      fragFdOwn, exclBound_none_op]
  · simp only [fullStateFragStructAt, stateBaseFragStructAt, MachineFrag.op_oracle, MachineFragFor.oracle, fragStdin,
      fragFdOwn, opt_none_op]
  · simp only [fullStateFragStructAt, stateBaseFragStructAt, MachineFrag.op_oracleIdx, MachineFragFor.oracleIdx, fragStdin,
      fragFdOwn, opt_none_op]
  · simp only [fullStateFragStructAt, stateBaseFragStructAt, MachineFrag.op_sigMask, MachineFragFor.sigMask, fragStdin,
      fragFdOwn, opt_none_op]
  · simp only [fullStateFragStructAt, stateBaseFragStructAt, MachineFrag.op_sigPending, MachineFragFor.sigPending, fragStdin,
      fragFdOwn, opt_none_op]

theorem fullStateFrag_eq_struct (s : State) :
    fullStateFrag s = fullStateFragStruct s :=
  fullStateFragAt_eq_struct .gib64 s

theorem machineRelProp_fullStateFragAt (g : VaGranularity) {s : State}
    (hfd0 : s.fs.fds 0#64 = some (stdioStdinFd 0))
    (hfd1 : s.fs.fds 1#64 = some stdioOutFd)
    (hfd2 : s.fs.fds 2#64 = some stdioOutFd) :
    MachineRelProp s (fullStateFragAt g s) := by
  rw [fullStateFragAt_eq_struct]
  dsimp only [MachineRelProp, fullStateFragStructAt, stateBaseFragStructAt,
    MachineFragFor.fds, MachineFragFor.vaSlots]
  generalize freeDynamicFds s.fs = nfd
  refine ⟨rfl, ⟨Iris.DFrac.valid_own_one, rfl⟩, memPoolFrag_dataCellRel s.mem,
    memPoolFrag_codeMem_rel s.mem, (fun _ _ h => nomatch h), ⟨rfl, rfl⟩,
    Nat.le_refl s.physMemAvail, ?_, Nat.le_refl nfd, ⟨0, hfd0, rfl⟩, rfl, rfl,
    ⟨Iris.DFrac.valid_own_one, rfl⟩, vaSlotsRel_freeVaSlots_at g s.mem, rfl, rfl,
    (fun _ h => nomatch h), ⟨Iris.DFrac.valid_own_one, rfl⟩, Nat.le_refl s.oracleIdx, rfl, rfl⟩
  intro fd x hfd
  by_cases h1 : fd = 1#64
  · subst h1
    simp only [beq_self_eq_true, Bool.true_or, ↓reduceIte] at hfd
    injection hfd with hx; subst hx
    exact ⟨by decide, Iris.DFrac.valid_own_one, stdioOutFd, rfl, hfd1⟩
  · by_cases h2 : fd = 2#64
    · subst h2
      have hb1 : ((2#64 : BitVec 64) == 1#64) = false := rfl
      simp only [hb1, beq_self_eq_true, Bool.false_or, ↓reduceIte] at hfd
      injection hfd with hx; subst hx
      exact ⟨by decide, Iris.DFrac.valid_own_one, stdioOutFd, rfl, hfd2⟩
    · have hb1 : (fd == 1#64) = false := Bool.eq_false_iff.mpr fun h => h1 (eq_of_beq h)
      have hb2 : (fd == 2#64) = false := Bool.eq_false_iff.mpr fun h => h2 (eq_of_beq h)
      simp [hb1, hb2] at hfd

theorem machineRelProp_fullStateFrag {s : State}
    (hfd0 : s.fs.fds 0#64 = some (stdioStdinFd 0))
    (hfd1 : s.fs.fds 1#64 = some stdioOutFd)
    (hfd2 : s.fs.fds 2#64 = some stdioOutFd) :
    MachineRelProp s (fullStateFrag s) :=
  machineRelProp_fullStateFragAt .gib64 hfd0 hfd1 hfd2

theorem loadState_status_and_fs {img : ElfImage} {inputs : ProcessInputs} {s0 : State}
    (hload : img.loadState inputs = .ok s0) :
    s0.status = .Running ∧
    s0.pc = img.entry ∧
    s0.fs = initFsState inputs ∧
    s0.trace = [] := by
  unfold ElfImage.loadState at hload
  simp only [Bind.bind, Pure.pure, Except.bind, Except.pure] at hload
  by_cases hwf : (!img.WellFormed) = true
  · simp [hwf] at hload
  · simp only [hwf, Bool.false_eq_true, ↓reduceIte] at hload
    by_cases hdirs : (inputs.dirs.any (fun d => hasLeadingSlash d || hasDotDot d)) = true
    · simp [hdirs] at hload
    · simp only [hdirs, Bool.false_eq_true, ↓reduceIte] at hload
      by_cases hfiles : (inputs.files.any (fun (p, bs) =>
          hasLeadingSlash p || hasDotDot p || !decide (bs.length ≤ MAX_LFS_FILESIZE))) = true
      · simp [hfiles] at hload
      · simp only [hfiles, Bool.false_eq_true, ↓reduceIte] at hload
        cases hb : buildInitialStack img inputs with
        | error _ => rw [hb] at hload; cases hload
        | ok pair =>
          rcases pair with ⟨sp, stackReg⟩
          rw [hb] at hload
          injection hload with hs0
          subst hs0
          exact ⟨rfl, rfl, rfl, rfl⟩

theorem loadState_oracle_and_idx {img : ElfImage} {inputs : ProcessInputs} {s0 : State}
    (hload : img.loadState inputs = .ok s0) :
    s0.oracle = inputs.init.oracle ∧ s0.oracleIdx = 0 := by
  unfold ElfImage.loadState at hload
  simp only [Bind.bind, Pure.pure, Except.bind, Except.pure] at hload
  by_cases hwf : (!img.WellFormed) = true
  · simp [hwf] at hload
  · simp only [hwf, Bool.false_eq_true, ↓reduceIte] at hload
    by_cases hdirs : (inputs.dirs.any (fun d => hasLeadingSlash d || hasDotDot d)) = true
    · simp [hdirs] at hload
    · simp only [hdirs, Bool.false_eq_true, ↓reduceIte] at hload
      by_cases hfiles : (inputs.files.any (fun (p, bs) =>
          hasLeadingSlash p || hasDotDot p || !decide (bs.length ≤ MAX_LFS_FILESIZE))) = true
      · simp [hfiles] at hload
      · simp only [hfiles, Bool.false_eq_true, ↓reduceIte] at hload
        cases hb : buildInitialStack img inputs with
        | error _ => rw [hb] at hload; cases hload
        | ok pair =>
          rcases pair with ⟨sp, stackReg⟩
          rw [hb] at hload
          injection hload with hs0
          subst hs0
          exact ⟨rfl, rfl⟩

theorem loadState_sigMask_and_sigPending {img : ElfImage} {inputs : ProcessInputs} {s0 : State}
    (hload : img.loadState inputs = .ok s0) :
    s0.sigMask = 0#64 ∧ s0.sigPending = 0#64 := by
  unfold ElfImage.loadState at hload
  simp only [Bind.bind, Pure.pure, Except.bind, Except.pure] at hload
  by_cases hwf : (!img.WellFormed) = true
  · simp [hwf] at hload
  · simp only [hwf, Bool.false_eq_true, ↓reduceIte] at hload
    by_cases hdirs : (inputs.dirs.any (fun d => hasLeadingSlash d || hasDotDot d)) = true
    · simp [hdirs] at hload
    · simp only [hdirs, Bool.false_eq_true, ↓reduceIte] at hload
      by_cases hfiles : (inputs.files.any (fun (p, bs) =>
          hasLeadingSlash p || hasDotDot p || !decide (bs.length ≤ MAX_LFS_FILESIZE))) = true
      · simp [hfiles] at hload
      · simp only [hfiles, Bool.false_eq_true, ↓reduceIte] at hload
        cases hb : buildInitialStack img inputs with
        | error _ => rw [hb] at hload; cases hload
        | ok pair =>
          rcases pair with ⟨sp, stackReg⟩
          rw [hb] at hload
          injection hload with hs0
          subst hs0
          exact ⟨rfl, rfl⟩

theorem loadState_sigStateInv {img : ElfImage} {inputs : ProcessInputs} {s0 : State}
    (hload : img.loadState inputs = .ok s0) :
    SigStateInv s0 := by
  obtain ⟨hm, hp⟩ := loadState_sigMask_and_sigPending hload
  exact ⟨by rw [hm, hp]; rfl, by rw [hp]; rfl⟩

private theorem packCStringList_bytes_len (baseAddr : BitVec 64) (strs : List (List (BitVec 8))) :
    (packCStringList baseAddr strs).2.1.length =
      strs.foldl (fun n s => n + s.length + 1) 0 := by
  unfold packCStringList
  suffices ∀ (off : Nat) (accB : List (BitVec 8)) (accA : List (BitVec 64)) (n0 : Nat),
      accB.length = n0 →
      (strs.foldl (fun (off, accBytes, accAddrs) s =>
        let entry := s ++ [0#8]
        let addr := baseAddr + BitVec.ofNat 64 off
        (off + entry.length, accBytes ++ entry, accAddrs ++ [addr])) (off, accB, accA)).2.1.length =
      strs.foldl (fun n s => n + s.length + 1) n0 from
    this 0 [] [] 0 rfl
  induction strs with
  | nil => intro _ _ _ _ h; exact h
  | cons s rest ih =>
    intro off accB accA n0 h
    simp only [List.foldl_cons]
    apply ih
    simp [List.length_append, h, Nat.add_assoc]

private theorem except_ite_err {ε α : Type} {c : Prop} [inst : Decidable c] {e : ε}
    {k : Except ε α} {v : α} (h : (if c then Except.error e else k) = Except.ok v) :
    ¬ c ∧ k = Except.ok v := by
  cases inst with
  | isTrue hc => simp [hc] at h
  | isFalse hc => simp [hc] at h; exact ⟨hc, h⟩

private theorem except_bind_ite_err {ε α : Type} {c : Prop} [inst : Decidable c] {e : ε}
    {k : PUnit → Except ε α} {v : α}
    (h : Except.bind (if c then Except.error e else Except.ok PUnit.unit) k = Except.ok v) :
    ¬ c ∧ k PUnit.unit = Except.ok v := by
  cases inst with
  | isTrue hc => simp [hc, Except.bind] at h
  | isFalse hc => simp [hc, Except.bind] at h; exact ⟨hc, h⟩

private theorem loadCellAt_vaOk {rs : List Snapshot.Region}
    (hrs : ∀ r ∈ rs, r.start.toNat + r.bytes.length ≤ USER_VA_LIMIT) :
    VaOk ⟨Snapshot.loadCellAt rs⟩ := ⟨by
  intro a hm
  unfold Mem.perm Option.mapped Snapshot.loadCellAt at hm
  induction rs with
  | nil => simp at hm
  | cons r rest ih =>
    simp only [List.findSome?_cons] at hm
    by_cases hlt : (a - r.start).toNat < r.bytes.length
    · exact va_lt_of_sub_lt (hrs r (List.mem_cons_self ..)) hlt
    · simp only [hlt, ↓reduceDIte] at hm
      exact ih (fun r' hr' => hrs r' (List.mem_cons_of_mem _ hr')) hm⟩

private theorem buildInitialStack_bounds {img : ElfImage} {inputs : ProcessInputs}
    {sp : BitVec 64} {stackRegion : Snapshot.Region}
    (htop : inputs.init.stackTop.toNat ≤ USER_VA_LIMIT)
    (hb : buildInitialStack img inputs = .ok (sp, stackRegion)) :
    inputs.init.stackSize ≤ inputs.init.stackTop.toNat ∧
    img.brkStart.toNat ≤ inputs.init.stackTop.toNat - inputs.init.stackSize ∧
    stackRegion.start.toNat + stackRegion.bytes.length ≤ USER_VA_LIMIT := by
  unfold buildInitialStack at hb
  dsimp only [Bind.bind, Pure.pure, Except.pure] at hb
  obtain ⟨hrnd_ne, hb⟩ := by first | exact except_ite_err hb | exact except_bind_ite_err hb
  obtain ⟨_, hb⟩ := by first | exact except_ite_err hb | exact except_bind_ite_err hb
  obtain ⟨_, hb⟩ := by first | exact except_ite_err hb | exact except_bind_ite_err hb
  obtain ⟨_, hb⟩ := by first | exact except_ite_err hb | exact except_bind_ite_err hb
  obtain ⟨_, hb⟩ := by first | exact except_ite_err hb | exact except_bind_ite_err hb
  obtain ⟨hsz_gt, hb⟩ := by first | exact except_ite_err hb | exact except_bind_ite_err hb
  obtain ⟨hbrk_gt, hb⟩ := by first | exact except_ite_err hb | exact except_bind_ite_err hb
  obtain ⟨hinfo_gt, hb⟩ := by first | exact except_ite_err hb | exact except_bind_ite_err hb
  obtain ⟨htbl_gt, hb⟩ := by first | exact except_ite_err hb | exact except_bind_ite_err hb
  have hrnd : inputs.init.auxv.randomBytes.length = 16 := by simp at hrnd_ne; exact hrnd_ne
  have hsz_le : inputs.init.stackSize ≤ inputs.init.stackTop.toNat := by omega
  have hbrk_le : img.brkStart.toNat ≤ inputs.init.stackTop.toNat - inputs.init.stackSize := by omega
  refine ⟨hsz_le, hbrk_le, ?_⟩
  injection hb with hpair
  have hsr := congrArg Prod.snd hpair
  subst hsr
  dsimp only
  have hlim_u64 : USER_VA_LIMIT < 2 ^ 64 := by decide
  unfold alignUp16 at hinfo_gt htbl_gt ⊢
  simp only [List.length_append, List.length_replicate, List.length_cons, List.length_nil,
    hrnd, packCStringList_bytes_len] at hinfo_gt htbl_gt ⊢
  rw [BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega)]
  omega

/-- Every initial state produced by `ElfImage.loadState` with `stackTop ≤ USER_VA_LIMIT`
    satisfies `UserVaMapped`. -/
theorem loadState_userVaMapped {img : ElfImage} {inputs : ProcessInputs} {s0 : State}
    (htop : inputs.init.stackTop.toNat ≤ USER_VA_LIMIT)
    (hload : img.loadState inputs = .ok s0) :
    UserVaMapped s0.mem := by
  unfold ElfImage.loadState at hload
  simp only [Bind.bind, Pure.pure, Except.bind, Except.pure] at hload
  by_cases hwf_neg : (!img.WellFormed) = true
  · simp [hwf_neg] at hload
  · simp only [hwf_neg, Bool.false_eq_true, ↓reduceIte] at hload
    have hwf : img.WellFormed = true := by cases h : img.WellFormed <;> simp_all
    by_cases hdirs : (inputs.dirs.any (fun d => hasLeadingSlash d || hasDotDot d)) = true
    · simp [hdirs] at hload
    · simp only [hdirs, Bool.false_eq_true, ↓reduceIte] at hload
      by_cases hfiles : (inputs.files.any (fun (p, bs) =>
          hasLeadingSlash p || hasDotDot p || !decide (bs.length ≤ MAX_LFS_FILESIZE))) = true
      · simp [hfiles] at hload
      · simp only [hfiles, Bool.false_eq_true, ↓reduceIte] at hload
        cases hb : buildInitialStack img inputs with
        | error _ => rw [hb] at hload; cases hload
        | ok pair =>
          rcases pair with ⟨sp, stackRegion⟩
          rw [hb] at hload
          injection hload with hs0
          subst hs0
          obtain ⟨hsz_le, hbrk_le, hsr_lim⟩ := buildInitialStack_bounds htop hb
          have hseg_all : img.segments.all
              (fun r => decide (r.start.toNat + r.bytes.length ≤ img.brkStart.toNat)) = true := by
            unfold ElfImage.WellFormed at hwf
            exact ((Bool.and_eq_true _ _).mp hwf).2
          have hrs : ∀ r ∈ img.segments ++ [stackRegion],
              r.start.toNat + r.bytes.length ≤ USER_VA_LIMIT := by
            intro r hr
            rcases List.mem_append.mp hr with hseg | hst
            · have hle : r.start.toNat + r.bytes.length ≤ img.brkStart.toNat :=
                of_decide_eq_true (List.all_eq_true.mp hseg_all r hseg)
              omega
            · rcases List.mem_singleton.mp hst with rfl
              exact hsr_lim
          have hlim_u64 : USER_VA_LIMIT < 2 ^ 64 := by decide
          have hstack_lim :
              (BitVec.ofNat 64 (inputs.init.stackTop.toNat - inputs.init.stackSize)).toNat +
                inputs.init.stackSize ≤ USER_VA_LIMIT := by
            rw [BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega)]
            omega
          exact (vaOk_mapZero hstack_lim (loadCellAt_vaOk hrs)).ok

/-- End-to-end `ElfImage.loadState` adequacy corollary (`ProcessRunsTo Program.pureMem s0`) at
    VA-slot granularity `g`. -/
theorem elf_loadState_adequacy_raw_at (g : VaGranularity) {img : ElfImage}
    {inputs : ProcessInputs} {s0 : State} {onExit : ProcessOutcome → Prop} {oom : State → Prop}
    (htop : inputs.init.stackTop.toNat ≤ USER_VA_LIMIT)
    (hload : img.loadState inputs = .ok s0)
    (hexec : ownFrag (fullStateFragAt g s0) ⊢ ExecAtRaw onExit img.entry) :
    ProcessRunsTo Program.pureMem s0 onExit oom := by
  obtain ⟨hrun, hpc, hfs, _⟩ := loadState_status_and_fs hload
  refine adequacy_processRunsTo_raw hrun hpc (loadState_userVaMapped htop hload) ?_ hexec
    (loadState_sigStateInv hload)
  apply machineRelProp_fullStateFragAt g
  · rw [hfs, initFsState_fds]; rfl
  · rw [hfs, initFsState_fds]; rfl
  · rw [hfs, initFsState_fds]; rfl

/-- End-to-end `ElfImage.loadState` adequacy corollary (`ProcessRunsTo Program.pureMem s0`). -/
theorem elf_loadState_adequacy_raw {img : ElfImage} {inputs : ProcessInputs} {s0 : State}
    {onExit : ProcessOutcome → Prop} {oom : State → Prop}
    (htop : inputs.init.stackTop.toNat ≤ USER_VA_LIMIT)
    (hload : img.loadState inputs = .ok s0)
    (hexec : ownFrag (fullStateFrag s0) ⊢ ExecAtRaw onExit img.entry) :
    ProcessRunsTo Program.pureMem s0 onExit oom :=
  elf_loadState_adequacy_raw_at .gib64 htop hload hexec

/-- Direct struct representation of `stateBaseFragBrk lo hi s`. -/
noncomputable def stateBaseFragBrkStruct (lo hi : Nat) (s : State) : MachineFrag :=
  { stateBaseFragStruct s with
    os := { (stateBaseFragStruct s).os with
      vaSlots := { brkWin := some (.excl ⟨(lo, hi)⟩) } } }

/-- Initial `MachineFrag` for `s : State` (excluding `fds 0/1/2`) seeded with an exclusive
    unmapped `SYS_brk` window `fragBrkUnmapped lo hi` instead of `fragVaSlots`. -/
noncomputable def stateBaseFragBrk (lo hi : Nat) (s : State) : MachineFrag :=
  fragRegs (MachineRegs.ofState s) ⊙
  fragTpidr (.own 1) s.tpidrEl0 ⊙
  fragBrk s.brkStart s.brk ⊙
  fragPhysMem s.physMemAvail ⊙
  fragFdCredit (freeDynamicFds s.fs) ⊙
  fragBrkUnmapped lo hi ⊙
  fragSigActions s.sigActions ⊙
  fragSigAltStack s.sigAltStack ⊙
  fragSigMask s.sigMask ⊙
  fragSigPending s.sigPending ⊙
  fragOracle (.own 1) s.oracle ⊙
  fragOracleIdx s.oracleIdx ⊙
  fragStdout (ProcessOutcome.traceStreamBytes .stdout s.trace) ⊙
  fragStderr (ProcessOutcome.traceStreamBytes .stderr s.trace) ⊙
  fragFsEntries (.own 1) s.fs.entries ⊙
  memPoolFrag s.mem (fun _ => true)

theorem stateBaseFragBrk_eq_struct (lo hi : Nat) (s : State) :
    stateBaseFragBrk lo hi s = stateBaseFragBrkStruct lo hi s := by
  refine MachineFrag.ext ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_
  · simp only [stateBaseFragBrk, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_regs, fragRegs, fragTpidr, fragBrk, fragPhysMem, fragFdCredit, fragBrkUnmapped,
      fragSigActions, fragSigAltStack, fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, opt_op_none]
  · simp only [stateBaseFragBrk, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_tpidr, fragRegs, fragTpidr, fragBrk, fragPhysMem, fragFdCredit, fragBrkUnmapped,
      fragSigActions, fragSigAltStack, fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, opt_none_op, opt_op_none]
  · simp only [stateBaseFragBrk, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_dataMem, fragRegs, fragTpidr, fragBrk, fragPhysMem, fragFdCredit, fragBrkUnmapped,
      fragSigActions, fragSigAltStack, fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, dfun_none_op]
  · simp only [stateBaseFragBrk, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_codeMem, fragRegs, fragTpidr, fragBrk, fragPhysMem, fragFdCredit, fragBrkUnmapped,
      fragSigActions, fragSigAltStack, fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, dfun_none_op]
  · simp only [stateBaseFragBrk, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_anonMem, MachineFragFor.anonMem, fragRegs, fragTpidr, fragBrk, fragPhysMem, fragFdCredit, fragBrkUnmapped,
      fragSigActions, fragSigAltStack, fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, dfun_none_op]
  · simp only [stateBaseFragBrk, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_brk, MachineFragFor.brk, fragRegs, fragTpidr, fragBrk, fragPhysMem, fragFdCredit, fragBrkUnmapped,
      fragSigActions, fragSigAltStack, fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, opt_none_op, opt_op_none]
  · simp only [stateBaseFragBrk, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_physBudget, MachineFragFor.physBudget, fragRegs, fragTpidr, fragBrk, fragPhysMem, fragFdCredit, fragBrkUnmapped,
      fragSigActions, fragSigAltStack, fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, natAdd_zero_op, natAdd_op_zero]
  · simp only [stateBaseFragBrk, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_fds, MachineFragFor.fds, fragRegs, fragTpidr, fragBrk, fragPhysMem, fragFdCredit, fragBrkUnmapped,
      fragSigActions, fragSigAltStack, fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, dfun_none_op]
  · simp only [stateBaseFragBrk, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_fdCredit, MachineFragFor.fdCredit, fragRegs, fragTpidr, fragBrk, fragPhysMem, fragFdCredit, fragBrkUnmapped,
      fragSigActions, fragSigAltStack, fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, natAdd_zero_op, natAdd_op_zero]
  · simp only [stateBaseFragBrk, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_stdin, MachineFragFor.stdin, fragRegs, fragTpidr, fragBrk, fragPhysMem, fragFdCredit, fragBrkUnmapped,
      fragSigActions, fragSigAltStack, fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, opt_none_op]
  · simp only [stateBaseFragBrk, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_stdout, MachineFragFor.stdout, fragRegs, fragTpidr, fragBrk, fragPhysMem, fragFdCredit, fragBrkUnmapped,
      fragSigActions, fragSigAltStack, fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, opt_none_op, opt_op_none]
  · simp only [stateBaseFragBrk, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_stderr, MachineFragFor.stderr, fragRegs, fragTpidr, fragBrk, fragPhysMem, fragFdCredit, fragBrkUnmapped,
      fragSigActions, fragSigAltStack, fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, opt_none_op, opt_op_none]
  · simp only [stateBaseFragBrk, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_fsEntries, MachineFragFor.fsEntries, fragRegs, fragTpidr, fragBrk, fragPhysMem, fragFdCredit, fragBrkUnmapped,
      fragSigActions, fragSigAltStack, fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, opt_none_op, opt_op_none]
  · simp only [stateBaseFragBrk, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_vaSlots, MachineFragFor.vaSlots, fragRegs, fragTpidr, fragBrk, fragPhysMem, fragFdCredit, fragBrkUnmapped,
      fragSigActions, fragSigAltStack, fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, vaAccount_zero_op, vaAccount_op_zero]
  · simp only [stateBaseFragBrk, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_sigActions, MachineFragFor.sigActions, fragRegs, fragTpidr, fragBrk, fragPhysMem, fragFdCredit, fragBrkUnmapped,
      fragSigActions, fragSigAltStack, fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, opt_none_op, opt_op_none]
  · simp only [stateBaseFragBrk, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_sigAltStack, MachineFragFor.sigAltStack, fragRegs, fragTpidr, fragBrk, fragPhysMem, fragFdCredit, fragBrkUnmapped,
      fragSigActions, fragSigAltStack, fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, opt_none_op, opt_op_none]
  · simp only [stateBaseFragBrk, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_exclBound, fragRegs, fragTpidr, fragBrk, fragPhysMem, fragFdCredit, fragBrkUnmapped,
      fragSigActions, fragSigAltStack, fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, exclBound_none_op]
  · simp only [stateBaseFragBrk, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_oracle, MachineFragFor.oracle, fragRegs, fragTpidr, fragBrk, fragPhysMem, fragFdCredit, fragBrkUnmapped,
      fragSigActions, fragSigAltStack, fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, opt_none_op, opt_op_none]
  · simp only [stateBaseFragBrk, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_oracleIdx, MachineFragFor.oracleIdx, fragRegs, fragTpidr, fragBrk, fragPhysMem, fragFdCredit, fragBrkUnmapped,
      fragSigActions, fragSigAltStack, fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, opt_none_op, opt_op_none]
  · simp only [stateBaseFragBrk, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_sigMask, MachineFragFor.sigMask, fragRegs, fragTpidr, fragBrk, fragPhysMem, fragFdCredit, fragBrkUnmapped,
      fragSigActions, fragSigAltStack, fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, opt_none_op, opt_op_none]
  · simp only [stateBaseFragBrk, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_sigPending, MachineFragFor.sigPending, fragRegs, fragTpidr, fragBrk, fragPhysMem, fragFdCredit, fragBrkUnmapped,
      fragSigActions, fragSigAltStack, fragSigMask, fragSigPending, fragOracle, fragOracleIdx, fragStdout, fragStderr, fragFsEntries, memPoolFrag, opt_none_op, opt_op_none]

theorem machineRelProp_stateBaseFragBrk {lo hi : Nat} {s : State}
    (hlo : lo ≤ hi) (hhi : hi ≤ USER_VA_LIMIT)
    (hun : ∀ a : BitVec 64, lo ≤ a.toNat → a.toNat < hi → s.mem.perm a = none) :
    MachineRelProp s (stateBaseFragBrk lo hi s) := by
  rw [stateBaseFragBrk_eq_struct]
  dsimp only [MachineRelProp, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
    MachineFragFor.vaSlots]
  generalize freeDynamicFds s.fs = nfd
  refine ⟨rfl, ⟨Iris.DFrac.valid_own_one, rfl⟩, memPoolFrag_dataCellRel s.mem,
    memPoolFrag_codeMem_rel s.mem, (fun _ _ h => nomatch h), ⟨rfl, rfl⟩,
    Nat.le_refl s.physMemAvail, (fun _ _ h => nomatch h), Nat.le_refl nfd, trivial, rfl, rfl,
    ⟨Iris.DFrac.valid_own_one, rfl⟩,
    ⟨fun g => by cases g <;> exact VaPool.empty_unit, hlo, hhi, hun⟩,
    rfl, rfl, (fun _ h => nomatch h), ⟨Iris.DFrac.valid_own_one, rfl⟩, Nat.le_refl s.oracleIdx,
    rfl, rfl⟩

noncomputable def fullStateFragBrkStruct (lo hi : Nat) (s : State) : MachineFrag :=
  { stateBaseFragBrkStruct lo hi s with
    os := { (stateBaseFragBrkStruct lo hi s).os with
      stdin := some (.excl ⟨s.fs.stdin⟩)
      fds   := fun fd =>
        if fd == 1#64 || fd == 2#64 then
          some (.own 1, Iris.toAgree ⟨stdioOutFd⟩)
        else
          none } }

/-- Complete initial `MachineFrag` for a freshly loaded `s : State` seeded with an exclusive
    unmapped `SYS_brk` window `fragBrkUnmapped lo hi`. -/
noncomputable def fullStateFragBrk (lo hi : Nat) (s : State) : MachineFrag :=
  fragStdin s.fs.stdin ⊙
  fragFdOwn 1#64 (.own 1) stdioOutFd ⊙
  fragFdOwn 2#64 (.own 1) stdioOutFd ⊙
  stateBaseFragBrk lo hi s

theorem fullStateFragBrk_eq_struct (lo hi : Nat) (s : State) :
    fullStateFragBrk lo hi s = fullStateFragBrkStruct lo hi s := by
  unfold fullStateFragBrk
  rw [stateBaseFragBrk_eq_struct]
  refine MachineFrag.ext ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_ ?_
  · simp only [fullStateFragBrkStruct, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_regs, fragStdin, fragFdOwn, opt_none_op]
  · simp only [fullStateFragBrkStruct, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_tpidr, fragStdin, fragFdOwn, opt_none_op]
  · simp only [fullStateFragBrkStruct, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_dataMem, fragStdin, fragFdOwn, dfun_none_op]
  · simp only [fullStateFragBrkStruct, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_codeMem, fragStdin, fragFdOwn, dfun_none_op]
  · simp only [fullStateFragBrkStruct, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_anonMem, MachineFragFor.anonMem, fragStdin, fragFdOwn, dfun_none_op]
  · simp only [fullStateFragBrkStruct, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_brk, MachineFragFor.brk, fragStdin, fragFdOwn, opt_none_op]
  · simp only [fullStateFragBrkStruct, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_physBudget, MachineFragFor.physBudget, fragStdin, fragFdOwn, natAdd_zero_op]
  · simp only [fullStateFragBrkStruct, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_fds, MachineFragFor.fds, fragStdin, dfun_none_op, dfun_op_none]
    funext k
    by_cases h1 : k = 1#64
    · subst h1; rfl
    · by_cases h2 : k = 2#64
      · subst h2; rfl
      · have hb1 : (k == 1#64) = false := Bool.eq_false_iff.mpr fun h => h1 (eq_of_beq h)
        have hb2 : (k == 2#64) = false := Bool.eq_false_iff.mpr fun h => h2 (eq_of_beq h)
        have hf1 : (fragFdOwn 1#64 (.own 1) stdioOutFd).fds k = none := by simp [fragFdOwn, h1]
        have hf2 : (fragFdOwn 2#64 (.own 1) stdioOutFd).fds k = none := by simp [fragFdOwn, h2]
        change ((fragFdOwn 1#64 (.own 1) stdioOutFd).fds k •
          (fragFdOwn 2#64 (.own 1) stdioOutFd).fds k) =
          (if (k == 1#64 || k == 2#64) = true then some (.own 1, Iris.toAgree ⟨stdioOutFd⟩) else none)
        rw [hf1, hf2, hb1, hb2]; rfl
  · simp only [fullStateFragBrkStruct, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_fdCredit, MachineFragFor.fdCredit, fragStdin, fragFdOwn, natAdd_zero_op]
  · simp only [fullStateFragBrkStruct, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_stdin, MachineFragFor.stdin, fragStdin, fragFdOwn, opt_op_none]
  · simp only [fullStateFragBrkStruct, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_stdout, MachineFragFor.stdout, fragStdin, fragFdOwn, opt_none_op]
  · simp only [fullStateFragBrkStruct, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_stderr, MachineFragFor.stderr, fragStdin, fragFdOwn, opt_none_op]
  · simp only [fullStateFragBrkStruct, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_fsEntries, MachineFragFor.fsEntries, fragStdin, fragFdOwn, opt_none_op]
  · simp only [fullStateFragBrkStruct, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_vaSlots, MachineFragFor.vaSlots, fragStdin, fragFdOwn, vaAccount_zero_op]
  · simp only [fullStateFragBrkStruct, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_sigActions, MachineFragFor.sigActions, fragStdin, fragFdOwn, opt_none_op]
  · simp only [fullStateFragBrkStruct, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_sigAltStack, MachineFragFor.sigAltStack, fragStdin, fragFdOwn, opt_none_op]
  · simp only [fullStateFragBrkStruct, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_exclBound, fragStdin, fragFdOwn, exclBound_none_op]
  · simp only [fullStateFragBrkStruct, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_oracle, MachineFragFor.oracle, fragStdin, fragFdOwn, opt_none_op]
  · simp only [fullStateFragBrkStruct, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_oracleIdx, MachineFragFor.oracleIdx, fragStdin, fragFdOwn, opt_none_op]
  · simp only [fullStateFragBrkStruct, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_sigMask, MachineFragFor.sigMask, fragStdin, fragFdOwn, opt_none_op]
  · simp only [fullStateFragBrkStruct, stateBaseFragBrkStruct, stateBaseFragStruct, stateBaseFragStructAt,
      MachineFrag.op_sigPending, MachineFragFor.sigPending, fragStdin, fragFdOwn, opt_none_op]

theorem machineRelProp_fullStateFragBrk {lo hi : Nat} {s : State}
    (hlo : lo ≤ hi) (hhi : hi ≤ USER_VA_LIMIT)
    (hun : ∀ a : BitVec 64, lo ≤ a.toNat → a.toNat < hi → s.mem.perm a = none)
    (hfd0 : s.fs.fds 0#64 = some (stdioStdinFd 0))
    (hfd1 : s.fs.fds 1#64 = some stdioOutFd)
    (hfd2 : s.fs.fds 2#64 = some stdioOutFd) :
    MachineRelProp s (fullStateFragBrk lo hi s) := by
  rw [fullStateFragBrk_eq_struct]
  dsimp only [MachineRelProp, fullStateFragBrkStruct, stateBaseFragBrkStruct,
    stateBaseFragStruct, stateBaseFragStructAt, MachineFragFor.fds, MachineFragFor.vaSlots]
  generalize freeDynamicFds s.fs = nfd
  refine ⟨rfl, ⟨Iris.DFrac.valid_own_one, rfl⟩, memPoolFrag_dataCellRel s.mem,
    memPoolFrag_codeMem_rel s.mem, (fun _ _ h => nomatch h), ⟨rfl, rfl⟩,
    Nat.le_refl s.physMemAvail, ?_, Nat.le_refl nfd, ⟨0, hfd0, rfl⟩, rfl, rfl,
    ⟨Iris.DFrac.valid_own_one, rfl⟩,
    ⟨fun g => by cases g <;> exact VaPool.empty_unit, hlo, hhi, hun⟩,
    rfl, rfl, (fun _ h => nomatch h), ⟨Iris.DFrac.valid_own_one, rfl⟩, Nat.le_refl s.oracleIdx,
    rfl, rfl⟩
  intro fd x hfd
  by_cases h1 : fd = 1#64
  · subst h1
    simp only [beq_self_eq_true, Bool.true_or, ↓reduceIte] at hfd
    injection hfd with hx; subst hx
    exact ⟨by decide, Iris.DFrac.valid_own_one, stdioOutFd, rfl, hfd1⟩
  · by_cases h2 : fd = 2#64
    · subst h2
      have hb1 : ((2#64 : BitVec 64) == 1#64) = false := rfl
      simp only [hb1, beq_self_eq_true, Bool.false_or, ↓reduceIte] at hfd
      injection hfd with hx; subst hx
      exact ⟨by decide, Iris.DFrac.valid_own_one, stdioOutFd, rfl, hfd2⟩
    · have hb1 : (fd == 1#64) = false := Bool.eq_false_iff.mpr fun h => h1 (eq_of_beq h)
      have hb2 : (fd == 2#64) = false := Bool.eq_false_iff.mpr fun h => h2 (eq_of_beq h)
      simp [hb1, hb2] at hfd

/-- End-to-end `ElfImage.loadState` adequacy corollary (`ProcessRunsTo Program.pureMem s0`) for a
    process world seeded with an exclusive unmapped `SYS_brk` window `[lo, hi)`. -/
theorem elf_loadState_adequacy_raw_brk {lo hi : Nat} {img : ElfImage}
    {inputs : ProcessInputs} {s0 : State} {onExit : ProcessOutcome → Prop} {oom : State → Prop}
    (htop : inputs.init.stackTop.toNat ≤ USER_VA_LIMIT)
    (hload : img.loadState inputs = .ok s0)
    (hlo : lo ≤ hi) (hhi : hi ≤ USER_VA_LIMIT)
    (hun : ∀ a : BitVec 64, lo ≤ a.toNat → a.toNat < hi → s0.mem.perm a = none)
    (hexec : ownFrag (fullStateFragBrk lo hi s0) ⊢ ExecAtRaw onExit img.entry) :
    ProcessRunsTo Program.pureMem s0 onExit oom := by
  obtain ⟨hrun, hpc, hfs, _⟩ := loadState_status_and_fs hload
  refine adequacy_processRunsTo_raw hrun hpc (loadState_userVaMapped htop hload) ?_ hexec
    (loadState_sigStateInv hload)
  apply machineRelProp_fullStateFragBrk hlo hhi hun
  · rw [hfs, initFsState_fds]; rfl
  · rw [hfs, initFsState_fds]; rfl
  · rw [hfs, initFsState_fds]; rfl

/-! ## Excused-Stop Rules, Non-Terminating Loop Divergence, & Stop Adequacy (`ExecAtRaw`) -/

/-- End-to-end `ElfImage.loadState` adequacy with excused stop (`onStop`) at VA-slot
    granularity `g`. -/
theorem elf_loadState_adequacy_or_stop_raw_at (g : VaGranularity) {img : ElfImage}
    {inputs : ProcessInputs} {s0 : State} {onExit : ProcessOutcome → Prop}
    {onStop : State → Prop} {oom : State → Prop}
    (htop : inputs.init.stackTop.toNat ≤ USER_VA_LIMIT)
    (hload : img.loadState inputs = .ok s0)
    (hexec : iprop(ownFrag (fullStateFragAt g s0) ∗ ownStopAllowed onStop) ⊢
      ExecAtRaw onExit img.entry) :
    ProcessRunsTo Program.pureMem s0 onExit oom ∨
      (∃ u, Steps Program.pureMem s0 u ∧ u.status = .Running ∧ onStop u) := by
  obtain ⟨hrun, hpc, hfs, _⟩ := loadState_status_and_fs hload
  refine adequacy_processRunsTo_or_stop_raw hrun hpc (loadState_userVaMapped htop hload) ?_ hexec
    (loadState_sigStateInv hload)
  apply machineRelProp_fullStateFragAt g
  · rw [hfs, initFsState_fds]; rfl
  · rw [hfs, initFsState_fds]; rfl
  · rw [hfs, initFsState_fds]; rfl

/-- End-to-end `ElfImage.loadState` adequacy with excused stop (`onStop`). -/
theorem elf_loadState_adequacy_or_stop_raw {img : ElfImage}
    {inputs : ProcessInputs} {s0 : State} {onExit : ProcessOutcome → Prop}
    {onStop : State → Prop} {oom : State → Prop}
    (htop : inputs.init.stackTop.toNat ≤ USER_VA_LIMIT)
    (hload : img.loadState inputs = .ok s0)
    (hexec : iprop(ownFrag (fullStateFrag s0) ∗ ownStopAllowed onStop) ⊢
      ExecAtRaw onExit img.entry) :
    ProcessRunsTo Program.pureMem s0 onExit oom ∨
      (∃ u, Steps Program.pureMem s0 u ∧ u.status = .Running ∧ onStop u) :=
  elf_loadState_adequacy_or_stop_raw_at .gib64 htop hload hexec

/-- Stop execution immediately at `pc` using `ownStopAllowed onStop` and a pure observation
    extracted from `StateInterp s ∗ P`. -/
theorem execAtRaw_stop_of_obs {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {onStop : State → Prop} {P : Iris.UPred WorldUR}
    (hobs : ∀ s : State, s.status = .Running → s.pc = pc →
      iprop(StateInterp s ∗ P) ⊢ ⌜onStop s⌝) :
    iprop(ownStopAllowed onStop ∗ P) ⊢ ExecAtRaw onExit pc := by
  unfold ExecAtRaw StateInterpTrace ownStopAllowed
  refine Iris.BI.forall_intro fun box => ?_
  refine Iris.BI.forall_intro fun tr => ?_
  refine Iris.BI.forall_intro fun s => ?_
  apply Iris.BI.wand_intro
  apply Iris.BI.wand_intro
  let onStop' := box.val
  have hre :
      iprop(((ownStopTrace (fun _ st => onStop st) ∗ P) ∗
        ⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝) ∗
        (StateInterp s ∗ StopTraceInterp onStop' tr)) ⊢
      iprop(⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝ ∗
        ((StopTraceInterp onStop' tr ∗ ownStopTrace (fun _ st => onStop st)) ∗
          (StateInterp s ∗ P))) := by
    have h1 :
        iprop(((ownStopTrace (fun _ st => onStop st) ∗ P) ∗
          ⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝) ∗
          (StateInterp s ∗ StopTraceInterp onStop' tr)) ⊢
        iprop(⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝ ∗
          ((ownStopTrace (fun _ st => onStop st) ∗ P) ∗
            (StateInterp s ∗ StopTraceInterp onStop' tr))) :=
      (Iris.BI.sep_mono Iris.BI.sep_symm .rfl).trans Iris.BI.sep_assoc.mp
    refine h1.trans (Iris.BI.sep_mono .rfl ?_)
    -- ((S ∗ P) ∗ (SI ∗ ST)) ⊢ (S ∗ SI) ∗ (ST ∗ P) -> use sep4_rot after swapping!
    -- Specifically, sep4_rot on ((P ∗ S) ∗ (SI ∗ ST)) gives ((S ∗ SI) ∗ (ST ∗ P));
    -- we want ((ST ∗ S) ∗ (SI ∗ P)) = sep_symm on sep4_rot of ((S ∗ P) ∗ (SI ∗ ST))?
    -- Check sep4_rot (A := P) (B := ST)? Even simpler: sep4_rot (A := P) (B := S) (C := SI) (D := ST):
    -- ((P ∗ S) ∗ (SI ∗ ST)) ⊢ ((S ∗ SI) ∗ (ST ∗ P)); instead:
    -- sep4_rot (A := P) (B := S) (C := ST) (D := SI):
    -- ((P ∗ S) ∗ (ST ∗ SI)) ⊢ ((S ∗ ST) ∗ (SI ∗ P))!
    refine (Iris.BI.sep_mono Iris.BI.sep_symm Iris.BI.sep_symm).trans ?_
    exact sep4_rot.trans (Iris.BI.sep_mono Iris.BI.sep_symm .rfl)
  refine hre.trans ?_
  refine pure_sep_elim_l fun ⟨hrun, hpc, _⟩ => ?_
  refine (Iris.BI.sep_mono
    (stopTraceInterp_ownStopTrace_agree onStop' (fun _ st => onStop st) tr)
    (hobs s hrun hpc)).trans ?_
  refine pure_sep_elim_l fun heq => ?_
  refine (Iris.BI.pure_mono (PROP := Iris.UPred WorldUR) ?_).trans Iris.BIUpdate.intro
  intro hs
  refine SafeRunTrace.stop hrun ?_
  show onStop' tr s
  rw [heq]
  exact hs

/-- Stop execution immediately at `pc` using `ownStopAllowed onStop`. -/
theorem execAtRaw_stop_here {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {onStop : State → Prop}
    (hstop : ∀ u : State, u.status = .Running → u.pc = pc → onStop u) :
    ownStopAllowed onStop ⊢ ExecAtRaw onExit pc :=
  Iris.BI.sep_emp.mpr.trans
    (execAtRaw_stop_of_obs fun s hrun hpc => Iris.BI.pure_intro (hstop s hrun hpc))

/-- Stop execution immediately at `pc` using `ownStopAllowed onStop` and `fragRegs rb`. -/
theorem execAtRaw_stop_regs {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {onStop : State → Prop} {rb : MachineRegs}
    (hstop : ∀ u : State, u.status = .Running → u.pc = pc →
      MachineRegs.ofState u = rb → onStop u) :
    iprop(ownStopAllowed onStop ∗ ownFrag (fragRegs rb)) ⊢ ExecAtRaw onExit pc :=
  execAtRaw_stop_of_obs fun s hrun hpc =>
    (stateInterp_ownFrag_rel s (fragRegs rb)).trans
      (Iris.BI.pure_mono fun hrel => hstop s hrun hpc hrel.1)

/-- Extract `MachineRegs.ofState s = rb ∧ s.mem.readBytes ptr bs.length = bs` from
    `StateInterp s ∗ ownFrag (fragRegs rb) ∗ ownFrag (fragPtsTo ptr dq bs)`. -/
theorem stateInterp_regs_ptsTo_obs (s : State) (rb : MachineRegs)
    (ptr : BitVec 64) (dq : Iris.DFrac) (bs : List (BitVec 8)) :
    iprop(StateInterp s ∗ ownFrag (fragRegs rb) ∗ ownFrag (fragPtsTo ptr dq bs)) ⊢
      ⌜MachineRegs.ofState s = rb ∧ s.mem.readBytes ptr bs.length = bs⌝ := by
  rw [← ownFrag_op]
  refine (stateInterp_ownFrag_rel s _).trans (Iris.BI.pure_mono fun hrel => ?_)
  have hrb : MachineRegs.ofState s = rb := (exclOptRel_op_some_frame_none hrel.1).2
  have hrest : MachineRelProp s (fragPtsTo ptr dq bs • Iris.UCMRA.unit) := by
    have hr2 : MachineRelProp s (fragPtsTo ptr dq bs) :=
      machineRelProp_mono hrel ⟨_, Iris.CMRA.comm⟩
    rwa [Iris.CMRA.comm, Iris.UCMRA.unit_left_id]
  exact ⟨hrb, (canRead_and_readBytes_of_fragPtsTo hrest).2.2.1⟩

/-- Extract `MachineRegs.ofState s = rb` and two `Memory.readBytes` equalities from
    `StateInterp s ∗ ownFrag (fragRegs rb) ∗ ownFrag (fragPtsTo ...) ∗ ownFrag (fragPtsTo ...)`. -/
theorem stateInterp_regs_ptsTo2_obs (s : State) (rb : MachineRegs)
    (ptr1 : BitVec 64) (dq1 : Iris.DFrac) (bs1 : List (BitVec 8))
    (ptr2 : BitVec 64) (dq2 : Iris.DFrac) (bs2 : List (BitVec 8)) :
    iprop(StateInterp s ∗ ownFrag (fragRegs rb) ∗
      ownFrag (fragPtsTo ptr1 dq1 bs1) ∗ ownFrag (fragPtsTo ptr2 dq2 bs2)) ⊢
      ⌜MachineRegs.ofState s = rb ∧
        s.mem.readBytes ptr1 bs1.length = bs1 ∧
        s.mem.readBytes ptr2 bs2.length = bs2⌝ := by
  rw [← ownFrag_op, ← ownFrag_op]
  refine (stateInterp_ownFrag_rel s _).trans (Iris.BI.pure_mono fun hrel => ?_)
  have hrb : MachineRegs.ofState s = rb := (exclOptRel_op_some_frame_none hrel.1).2
  have hrest1 : MachineRelProp s (fragPtsTo ptr1 dq1 bs1 • fragPtsTo ptr2 dq2 bs2) :=
    machineRelProp_mono hrel ⟨_, Iris.CMRA.comm⟩
  have hbs1 : s.mem.readBytes ptr1 bs1.length = bs1 :=
    (canRead_and_readBytes_of_fragPtsTo hrest1).2.2.1
  have hrest2 : MachineRelProp s (fragPtsTo ptr2 dq2 bs2 • Iris.UCMRA.unit) := by
    have hr2 : MachineRelProp s (fragPtsTo ptr2 dq2 bs2) :=
      machineRelProp_mono hrest1 ⟨_, Iris.CMRA.comm⟩
    rwa [Iris.CMRA.comm, Iris.UCMRA.unit_left_id]
  exact ⟨hrb, hbs1, (canRead_and_readBytes_of_fragPtsTo hrest2).2.2.1⟩

/-- Stop execution immediately at `pc` observing `fragRegs rb` and one `fragPtsTo` slice. -/
theorem execAtRaw_stop_ptsTo {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {onStop : State → Prop} {rb : MachineRegs}
    {ptr : BitVec 64} {dq : Iris.DFrac} {bs : List (BitVec 8)}
    (hstop : ∀ u : State, u.status = .Running → u.pc = pc →
      MachineRegs.ofState u = rb → u.mem.readBytes ptr bs.length = bs → onStop u) :
    iprop(ownStopAllowed onStop ∗ ownFrag (fragRegs rb) ∗ ownFrag (fragPtsTo ptr dq bs)) ⊢
      ExecAtRaw onExit pc :=
  execAtRaw_stop_of_obs fun s hrun hpc =>
    (stateInterp_regs_ptsTo_obs s rb ptr dq bs).trans
      (Iris.BI.pure_mono fun ⟨hrb, hbs⟩ => hstop s hrun hpc hrb hbs)

/-- Stop execution immediately at `pc` observing `fragRegs rb` and two `fragPtsTo` slices. -/
theorem execAtRaw_stop_ptsTo2 {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {onStop : State → Prop} {rb : MachineRegs}
    {ptr1 : BitVec 64} {dq1 : Iris.DFrac} {bs1 : List (BitVec 8)}
    {ptr2 : BitVec 64} {dq2 : Iris.DFrac} {bs2 : List (BitVec 8)}
    (hstop : ∀ u : State, u.status = .Running → u.pc = pc →
      MachineRegs.ofState u = rb →
      u.mem.readBytes ptr1 bs1.length = bs1 →
      u.mem.readBytes ptr2 bs2.length = bs2 → onStop u) :
    iprop(ownStopAllowed onStop ∗ ownFrag (fragRegs rb) ∗
      ownFrag (fragPtsTo ptr1 dq1 bs1) ∗ ownFrag (fragPtsTo ptr2 dq2 bs2)) ⊢
      ExecAtRaw onExit pc :=
  execAtRaw_stop_of_obs fun s hrun hpc =>
    (stateInterp_regs_ptsTo2_obs s rb ptr1 dq1 bs1 ptr2 dq2 bs2).trans
      (Iris.BI.pure_mono fun ⟨hrb, hbs1, hbs2⟩ => hstop s hrun hpc hrb hbs1 hbs2)

/-- Raw CPS Hoare judgment over `UPred WorldUR`, matching `Carbon.Reaches`. -/
def ReachesRaw (onExit : ProcessOutcome → Prop) (pc : BitVec 64)
    (P : Iris.UPred WorldUR) (post : BitVec 64 → Iris.UPred WorldUR) : Prop :=
  iprop(P ∗ (∀ pc' : BitVec 64, post pc' -∗ ExecAtRaw onExit pc')) ⊢
    ExecAtRaw onExit pc

private theorem reachesRaw_frame_bind_at {onExit : ProcessOutcome → Prop}
    {pc pc_target : BitVec 64} {R P Q : Iris.UPred WorldUR}
    (hreach : ReachesRaw onExit pc P (fun pc' => iprop(⌜pc' = pc_target⌝ ∗ Q)))
    (hcont : iprop(R ∗ Q) ⊢ ExecAtRaw onExit pc_target) :
    iprop(R ∗ P) ⊢ ExecAtRaw onExit pc := by
  refine Iris.BI.sep_symm.trans ?_
  refine (Iris.BI.sep_mono .rfl ?_).trans hreach
  refine Iris.BI.forall_intro fun pc' => ?_
  apply Iris.BI.wand_intro
  have hre :
      iprop(R ∗ (⌜pc' = pc_target⌝ ∗ Q)) ⊢ iprop(⌜pc' = pc_target⌝ ∗ (R ∗ Q)) :=
    Iris.BI.sep_assoc.mpr.trans
      ((Iris.BI.sep_mono Iris.BI.sep_symm .rfl).trans Iris.BI.sep_assoc.mp)
  refine hre.trans ?_
  refine pure_sep_elim_l fun hpc' => ?_
  subst hpc'
  exact hcont

/-- Materialize `ownTraceAt idx st` at the current end of `tr` (`st.pc = pc`). -/
private theorem execAtRaw_intro_traceAt {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {P : Iris.UPred WorldUR}
    (h : ∀ (idx : Nat) (st : State), st.status = .Running → st.pc = pc →
      iprop(ownTraceAt idx st ∗ P) ⊢ ExecAtRaw onExit pc) :
    P ⊢ ExecAtRaw onExit pc := by
  unfold ExecAtRaw StateInterpTrace
  refine Iris.BI.forall_intro fun box => ?_
  refine Iris.BI.forall_intro fun tr => ?_
  refine Iris.BI.forall_intro fun s => ?_
  apply Iris.BI.wand_intro
  apply Iris.BI.wand_intro
  let onStop := box.val
  have hpure :
      iprop((P ∗ ⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝) ∗
        (StateInterp s ∗ StopTraceInterp onStop tr)) ⊢
      iprop(⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝ ∗
        (StopTraceInterp onStop tr ∗ (P ∗ StateInterp s))) := by
    have h1 :
        iprop((P ∗ ⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝) ∗
          (StateInterp s ∗ StopTraceInterp onStop tr)) ⊢
        iprop(⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝ ∗
          (P ∗ (StateInterp s ∗ StopTraceInterp onStop tr))) :=
      (Iris.BI.sep_mono Iris.BI.sep_symm .rfl).trans Iris.BI.sep_assoc.mp
    refine h1.trans (Iris.BI.sep_mono .rfl ?_)
    exact (Iris.BI.sep_mono .rfl Iris.BI.sep_symm).trans
      (Iris.BI.sep_assoc.mpr.trans
        ((Iris.BI.sep_mono Iris.BI.sep_symm .rfl).trans Iris.BI.sep_assoc.mp))
  refine hpure.trans ?_
  refine pure_sep_elim_l fun ⟨hrun, hpc, hlast⟩ => ?_
  let idx := tr.length - 1
  have hget : tr[idx]? = some s := getLast?_to_getElem? hlast
  refine (Iris.BI.sep_mono (stopTraceInterp_alloc_traceAt hget) .rfl).trans ?_
  refine Iris.BIUpdate.frame_right.trans ?_
  refine (Iris.BIUpdate.mono ?_).trans Iris.BIUpdate.trans
  have hre :
      iprop((StopTraceInterp onStop tr ∗ ownTraceAt idx s) ∗ (P ∗ StateInterp s)) ⊢
      iprop(((ownTraceAt idx s ∗ P) ∗
        ⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝) ∗
        (StateInterp s ∗ StopTraceInterp onStop tr)) :=
    sep4_rot.trans
      (Iris.BI.sep_mono ((pure_sep_intro_l ⟨hrun, hpc, hlast⟩ .rfl).trans Iris.BI.sep_symm) .rfl)
  refine hre.trans ?_
  have hs := h idx s hrun hpc
  unfold ExecAtRaw StateInterpTrace at hs
  have hs1 := ((hs.trans (Iris.BI.forall_elim box)).trans
    (Iris.BI.forall_elim tr)).trans (Iris.BI.forall_elim s)
  exact (Iris.BI.sep_mono (Iris.BI.wand_elim hs1) .rfl).trans (Iris.BI.wand_elim .rfl)

/-- Advance `ownTraceAt idx0 st0` to the current trace end `(idx1, st1)` with `idx0 < idx1`
    whenever `st0.pc ≠ pc`. -/
private theorem execAtRaw_advance_traceAt {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {idx0 : Nat} {st0 : State} {P : Iris.UPred WorldUR}
    (hne : st0.pc ≠ pc)
    (h : ∀ (idx1 : Nat) (st1 : State),
      idx0 < idx1 → st1.status = .Running → st1.pc = pc →
      iprop(ownTraceAt idx1 st1 ∗ P) ⊢ ExecAtRaw onExit pc) :
    iprop(ownTraceAt idx0 st0 ∗ P) ⊢ ExecAtRaw onExit pc := by
  unfold ExecAtRaw StateInterpTrace
  refine Iris.BI.forall_intro fun box => ?_
  refine Iris.BI.forall_intro fun tr => ?_
  refine Iris.BI.forall_intro fun s => ?_
  apply Iris.BI.wand_intro
  apply Iris.BI.wand_intro
  let onStop := box.val
  have hpure :
      iprop(((ownTraceAt idx0 st0 ∗ P) ∗
        ⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝) ∗
        (StateInterp s ∗ StopTraceInterp onStop tr)) ⊢
      iprop(⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝ ∗
        ((StopTraceInterp onStop tr ∗ ownTraceAt idx0 st0) ∗ (P ∗ StateInterp s))) := by
    have h1 :
        iprop(((ownTraceAt idx0 st0 ∗ P) ∗
          ⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝) ∗
          (StateInterp s ∗ StopTraceInterp onStop tr)) ⊢
        iprop(⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝ ∗
          ((ownTraceAt idx0 st0 ∗ P) ∗ (StateInterp s ∗ StopTraceInterp onStop tr))) :=
      (Iris.BI.sep_mono Iris.BI.sep_symm .rfl).trans Iris.BI.sep_assoc.mp
    refine h1.trans (Iris.BI.sep_mono .rfl ?_)
    -- ((T ∗ P) ∗ (SI ∗ ST)) ⊢ ((ST ∗ T) ∗ (P ∗ SI))
    -- sep4_rot on ((P ∗ T) ∗ (ST ∗ SI)) gives ((T ∗ ST) ∗ (SI ∗ P)), then swap both pairs!
    refine (Iris.BI.sep_mono Iris.BI.sep_symm Iris.BI.sep_symm).trans ?_
    exact sep4_rot.trans (Iris.BI.sep_mono Iris.BI.sep_symm Iris.BI.sep_symm)
  refine hpure.trans ?_
  refine pure_sep_elim_l fun ⟨hrun, hpc, hlast⟩ => ?_
  have hlook :
      iprop(StopTraceInterp onStop tr ∗ ownTraceAt idx0 st0) ⊢
      iprop(⌜tr[idx0]? = some st0⌝ ∗ StopTraceInterp onStop tr) := by
    refine (assert_pure_l (stopTraceInterp_ownTraceAt_lookup onStop tr idx0 st0)).trans ?_
    exact Iris.BI.sep_mono .rfl sep_elim_l
  refine (Iris.BI.sep_mono hlook .rfl).trans ?_
  refine Iris.BI.sep_assoc.mp.trans ?_
  refine pure_sep_elim_l fun hget0 => ?_
  let idx1 := tr.length - 1
  have hget1 : tr[idx1]? = some s := getLast?_to_getElem? hlast
  have hlt0_len : idx0 < tr.length := (List.getElem?_eq_some_iff.mp hget0).1
  have hne_idx : idx0 ≠ idx1 := by
    intro heq
    rw [heq, hget1] at hget0
    injection hget0 with hst_eq
    subst hst_eq
    exact hne hpc
  have hidx_lt : idx0 < idx1 := by omega
  refine (Iris.BI.sep_mono (stopTraceInterp_alloc_traceAt hget1) .rfl).trans ?_
  refine Iris.BIUpdate.frame_right.trans ?_
  refine (Iris.BIUpdate.mono ?_).trans Iris.BIUpdate.trans
  have hre :
      iprop((StopTraceInterp onStop tr ∗ ownTraceAt idx1 s) ∗ (P ∗ StateInterp s)) ⊢
      iprop(((ownTraceAt idx1 s ∗ P) ∗
        ⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝) ∗
        (StateInterp s ∗ StopTraceInterp onStop tr)) :=
    sep4_rot.trans
      (Iris.BI.sep_mono ((pure_sep_intro_l ⟨hrun, hpc, hlast⟩ .rfl).trans Iris.BI.sep_symm) .rfl)
  refine hre.trans ?_
  have hs := h idx1 s hidx_lt hrun hpc
  unfold ExecAtRaw StateInterpTrace at hs
  have hs1 := ((hs.trans (Iris.BI.forall_elim box)).trans
    (Iris.BI.forall_elim tr)).trans (Iris.BI.forall_elim s)
  exact (Iris.BI.sep_mono (Iris.BI.wand_elim hs1) .rfl).trans (Iris.BI.wand_elim .rfl)

/-- Stop at trace length `≥ N + 1` once `ownTraceAt idx st` witnesses `N ≤ idx < tr.length`. -/
private theorem execAtRaw_stop_traceAt_len {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {N idx : Nat} {st : State} {P : Iris.UPred WorldUR}
    (hle : N ≤ idx) :
    iprop((ownStopTrace (fun tr _ => N + 1 ≤ tr.length) ∗ ownTraceAt idx st) ∗ P) ⊢
      ExecAtRaw onExit pc := by
  unfold ExecAtRaw StateInterpTrace
  refine Iris.BI.forall_intro fun box => ?_
  refine Iris.BI.forall_intro fun tr => ?_
  refine Iris.BI.forall_intro fun s => ?_
  apply Iris.BI.wand_intro
  apply Iris.BI.wand_intro
  let onStop := box.val
  have hdrop :
      iprop((((ownStopTrace (fun tr' _ => N + 1 ≤ tr'.length) ∗ ownTraceAt idx st) ∗ P) ∗
        ⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝) ∗
        (StateInterp s ∗ StopTraceInterp onStop tr)) ⊢
      iprop(⌜s.status = .Running ∧ s.pc = pc ∧ tr.getLast? = some s⌝ ∗
        (StopTraceInterp onStop tr ∗
          (ownStopTrace (fun tr' _ => N + 1 ≤ tr'.length) ∗ ownTraceAt idx st))) := by
    refine (Iris.BI.sep_mono (Iris.BI.sep_mono sep_elim_l .rfl) sep_elim_r).trans ?_
    refine (Iris.BI.sep_mono Iris.BI.sep_symm .rfl).trans ?_
    exact Iris.BI.sep_assoc.mp.trans (Iris.BI.sep_mono .rfl Iris.BI.sep_symm)
  refine hdrop.trans ?_
  refine pure_sep_elim_l fun ⟨hrun, _, _⟩ => ?_
  have hag :
      iprop(StopTraceInterp onStop tr ∗ ownStopTrace (fun tr' _ => N + 1 ≤ tr'.length)) ⊢
      iprop(⌜onStop = (fun tr' _ => N + 1 ≤ tr'.length)⌝ ∗ StopTraceInterp onStop tr) := by
    refine (assert_pure_l (stopTraceInterp_ownStopTrace_agree onStop _ tr)).trans ?_
    exact Iris.BI.sep_mono .rfl sep_elim_l
  refine (Iris.BI.sep_assoc.mpr.trans (Iris.BI.sep_mono hag .rfl)).trans ?_
  refine Iris.BI.sep_assoc.mp.trans ?_
  refine pure_sep_elim_l fun heq => ?_
  refine (stopTraceInterp_ownTraceAt_lookup onStop tr idx st).trans ?_
  refine (Iris.BI.pure_mono (PROP := Iris.UPred WorldUR) ?_).trans Iris.BIUpdate.intro
  intro hget
  have hlt : idx < tr.length := (List.getElem?_eq_some_iff.mp hget).1
  refine SafeRunTrace.stop hrun ?_
  show onStop tr s
  rw [heq]
  omega

private theorem diverge_loop_unroll_iter {pc_hdr : BitVec 64} {pc_mid : Nat → BitVec 64}
    {Inv Mid : Nat → Iris.UPred WorldUR}
    (hMid : ∀ r, ReachesRaw (fun _ => False) pc_hdr (Inv r)
      (fun pc => iprop(⌜pc = pc_mid r⌝ ∗ Mid r)))
    (hBack : ∀ r, ReachesRaw (fun _ => False) (pc_mid r) (Mid r)
      (fun pc => iprop(⌜pc = pc_hdr⌝ ∗ Inv (r + 1))))
    (hne : ∀ r, pc_mid r ≠ pc_hdr)
    (rem : Nat) :
    ∀ (r idx : Nat) (st : State),
      r ≤ idx → st.pc = pc_hdr →
      iprop((ownStopTrace (fun tr _ => (r + rem) + 1 ≤ tr.length) ∗ ownTraceAt idx st) ∗ Inv r) ⊢
        ExecAtRaw (fun _ => False) pc_hdr := by
  induction rem with
  | zero =>
    intro r idx st hle _
    simpa only [Nat.add_zero] using execAtRaw_stop_traceAt_len hle
  | succ rem' ih =>
    intro r idx st hle hst_pc
    have hadd : r + (rem' + 1) = (r + 1) + rem' := by omega
    rw [hadd]
    let S := ownStopTrace (fun tr _ => ((r + 1) + rem') + 1 ≤ tr.length)
    refine reachesRaw_frame_bind_at (hMid r) ?_
    have hre1 : iprop((S ∗ ownTraceAt idx st) ∗ Mid r) ⊢
        iprop(ownTraceAt idx st ∗ (S ∗ Mid r)) :=
      (Iris.BI.sep_mono Iris.BI.sep_symm .rfl).trans Iris.BI.sep_assoc.mp
    refine hre1.trans ?_
    have hne_mid : st.pc ≠ pc_mid r := by rw [hst_pc]; exact (hne r).symm
    refine execAtRaw_advance_traceAt hne_mid fun idx_mid st_mid hlt_mid _ hpc_mid => ?_
    have hre2 : iprop(ownTraceAt idx_mid st_mid ∗ (S ∗ Mid r)) ⊢
        iprop((S ∗ ownTraceAt idx_mid st_mid) ∗ Mid r) :=
      Iris.BI.sep_assoc.mpr.trans (Iris.BI.sep_mono Iris.BI.sep_symm .rfl)
    refine hre2.trans ?_
    refine reachesRaw_frame_bind_at (hBack r) ?_
    have hre3 : iprop((S ∗ ownTraceAt idx_mid st_mid) ∗ Inv (r + 1)) ⊢
        iprop(ownTraceAt idx_mid st_mid ∗ (S ∗ Inv (r + 1))) :=
      (Iris.BI.sep_mono Iris.BI.sep_symm .rfl).trans Iris.BI.sep_assoc.mp
    refine hre3.trans ?_
    have hne_hdr : st_mid.pc ≠ pc_hdr := by rw [hpc_mid]; exact hne r
    refine execAtRaw_advance_traceAt hne_hdr fun idx_next st_next hlt_next _ hpc_next => ?_
    have hre4 : iprop(ownTraceAt idx_next st_next ∗ (S ∗ Inv (r + 1))) ⊢
        iprop((S ∗ ownTraceAt idx_next st_next) ∗ Inv (r + 1)) :=
      Iris.BI.sep_assoc.mpr.trans (Iris.BI.sep_mono Iris.BI.sep_symm .rfl)
    exact hre4.trans (ih (r + 1) idx_next st_next (by omega) hpc_next)

/-- Pure extraction of infinite-loop step-productive divergence
    (`∀ sf, Steps Program.pureMem u sf → sf.status = .Running ∧ ∃ sf', Step Program.pureMem sf sf'`)
    from an oscillating `pc_hdr ↔ pc_mid r` (`pc_mid r ≠ pc_hdr`) `ReachesRaw (fun _ => False)` cycle. -/
theorem diverge_loop_step_raw {pc_entry pc_hdr : BitVec 64} {pc_mid : Nat → BitVec 64}
    {P_entry : Iris.UPred WorldUR} {Inv Mid : Nat → Iris.UPred WorldUR}
    (hnoStop : NoStopUPred P_entry)
    (hEntry : ReachesRaw (fun _ => False) pc_entry P_entry
      (fun pc => iprop(⌜pc = pc_hdr⌝ ∗ Inv 0)))
    (hMid : ∀ r, ReachesRaw (fun _ => False) pc_hdr (Inv r)
      (fun pc => iprop(⌜pc = pc_mid r⌝ ∗ Mid r)))
    (hBack : ∀ r, ReachesRaw (fun _ => False) (pc_mid r) (Mid r)
      (fun pc => iprop(⌜pc = pc_hdr⌝ ∗ Inv (r + 1))))
    (hne : ∀ r, pc_mid r ≠ pc_hdr)
    (u : State) :
    iprop(StateInterp u ∗ P_entry) ⊢
      ⌜u.status = .Running → u.pc = pc_entry →
        ∀ sf, Steps Program.pureMem u sf →
          sf.status = .Running ∧ ∃ sf', Step Program.pureMem sf sf'⌝ := by
  have hunroll : ∀ K : Nat,
      iprop(ownStopTrace (fun tr _ => K + 1 ≤ tr.length) ∗ P_entry) ⊢
        ExecAtRaw (fun _ => False) pc_entry := by
    intro K
    refine reachesRaw_frame_bind_at hEntry ?_
    refine execAtRaw_intro_traceAt fun idx0 st0 _ hpc0 => ?_
    have hre :
        iprop(ownTraceAt idx0 st0 ∗ (ownStopTrace (fun tr _ => K + 1 ≤ tr.length) ∗ Inv 0)) ⊢
        iprop((ownStopTrace (fun tr _ => (0 + K) + 1 ≤ tr.length) ∗ ownTraceAt idx0 st0) ∗ Inv 0) := by
      rw [Nat.zero_add]
      exact Iris.BI.sep_assoc.mpr.trans (Iris.BI.sep_mono Iris.BI.sep_symm .rfl)
    exact hre.trans (diverge_loop_unroll_iter hMid hBack hne K 0 idx0 st0 (Nat.zero_le idx0) hpc0)
  intro n w hsiP hurun hupc sf hsteps
  obtain ⟨K, hstepsK⟩ := steps_to_stepsN hsteps
  let onStopK : StopPred := fun tr _ => (K + 1) + 1 ≤ tr.length
  have hclean_n : iprop(StateInterp u ∗ P_entry) n ⟨stripStop w.val, stripStop_validN w.property⟩ :=
    noStopUPred_sep (noStopUPred_stateInterp u) hnoStop n w.val w.property hsiP
  let w0 : WorldUR := stripStop w.val
  have hv0 : ✓{0} w0 :=
    Iris.CMRA.validN_of_le (Nat.zero_le n) (stripStop_validN w.property)
  have hinc0 : w0 ≼{0} w0 :=
    ⟨Iris.UCMRA.unit, Iris.OFE.Dist.of_eq (by rw [Iris.CMRA.comm, Iris.UCMRA.unit_left_id])⟩
  have hclean0 : iprop(StateInterp u ∗ P_entry) 0 ⟨w0, hv0⟩ :=
    Iris.UPred.mono iprop(StateInterp u ∗ P_entry) hclean_n hinc0 (Nat.zero_le n)
  let stElem : StopTraceUR :=
    Iris.CMRA.op (authStopTrace onStopK [u]) (fragStopTrace onStopK)
  let w_ext : WorldUR := stopTraceWorld stElem • w0
  have hv_st : ✓{0} stElem := by
    refine (View.auth_one_op_frag_validN_iff (R := StopTraceViewRel) (n := 0)).mpr ⟨?_, ?_⟩
    · intro ag hag
      injection hag with heq
      subst heq
      exact .rfl
    · intro _ _ h
      exact nomatch h
  have hw_ext_eq : w_ext = (w0.1, (stElem, w0.2.2)) := by
    refine Prod.ext Iris.UCMRA.unit_left_id (Prod.ext ?_ Iris.UCMRA.unit_left_id)
    show stElem • (Iris.UCMRA.unit : StopTraceUR) = stElem
    rw [Iris.CMRA.comm, Iris.UCMRA.unit_left_id]
  have hv_ext : ✓{0} w_ext := by
    rw [hw_ext_eq]
    exact ⟨hv0.1, ⟨hv_st, hv0.2.2⟩⟩
  have hst_own :
      iprop(StopTraceInterp onStopK [u] ∗ ownStopTrace onStopK) 0
        ⟨stopTraceWorld stElem, ⟨Iris.UCMRA.unit_valid.validN, ⟨hv_st, Iris.UCMRA.unit_valid.validN⟩⟩⟩ := by
    have hop_eq :
        iprop(StopTraceInterp onStopK [u] ∗ ownStopTrace onStopK) =
          UPred.ownM (stopTraceWorld stElem) := by
      unfold StopTraceInterp ownStopTrace stElem
      rw [← (UPred.ownM_op _ _).to_eq, ← stopTraceWorld_op]
    rw [hop_eq]
    exact ⟨Iris.UCMRA.unit, Iris.OFE.Dist.of_eq (by rw [Iris.CMRA.comm, Iris.UCMRA.unit_left_id])⟩
  have hcomb0 :
      iprop((StopTraceInterp onStopK [u] ∗ ownStopTrace onStopK) ∗ (StateInterp u ∗ P_entry)) 0
        ⟨w_ext, hv_ext⟩ :=
    ⟨stopTraceWorld stElem, w0, .rfl, hst_own, hclean0⟩
  have hgoal :
      iprop((StopTraceInterp onStopK [u] ∗ ownStopTrace onStopK) ∗ (StateInterp u ∗ P_entry)) ⊢
        (⌜SafeRunTrace (fun _ => False) onStopK [u] u⌝ : Iris.UPred WorldUR) := by
    have h1 := hunroll (K + 1)
    unfold ExecAtRaw StateInterpTrace at h1
    have h2 := (((h1.trans (Iris.BI.forall_elim (DiscreteVal.mk onStopK))).trans
      (Iris.BI.forall_elim [u])).trans (Iris.BI.forall_elim u))
    have h3 : iprop(ownStopTrace onStopK ∗ P_entry) ⊢
        iprop((StateInterp u ∗ StopTraceInterp onStopK [u]) -∗
          |==> ⌜SafeRunTrace (fun _ => False) onStopK [u] u⌝) :=
      (pure_sep_intro_l ⟨hurun, hupc, rfl⟩ h2).trans
        (Iris.BI.sep_symm.trans (Iris.BI.wand_elim .rfl))
    have hre :
        iprop((StopTraceInterp onStopK [u] ∗ ownStopTrace onStopK) ∗ (StateInterp u ∗ P_entry)) ⊢
        iprop((ownStopTrace onStopK ∗ P_entry) ∗ (StateInterp u ∗ StopTraceInterp onStopK [u])) :=
      (Iris.BI.sep_mono .rfl Iris.BI.sep_symm).trans sep4_rot
    exact (hre.trans ((Iris.BI.sep_mono h3 .rfl).trans (Iris.BI.wand_elim .rfl))).trans
      bupd_pure_elim
  have hsafe : SafeRunTrace (fun _ => False) onStopK [u] u :=
    hgoal 0 ⟨w_ext, hv_ext⟩ hcomb0
  exact safeRunTrace_stepsN_running_step hsafe hstepsK (by show 1 + K < (K + 1) + 1; omega)

/-- Pure extraction of infinite-loop divergence (`∀ sf, Steps Program.pureMem u sf → sf.status = .Running`)
    from an oscillating `pc_hdr ↔ pc_mid r` (`pc_mid r ≠ pc_hdr`) `ReachesRaw (fun _ => False)` cycle. -/
theorem diverge_loop_raw {pc_entry pc_hdr : BitVec 64} {pc_mid : Nat → BitVec 64}
    {P_entry : Iris.UPred WorldUR} {Inv Mid : Nat → Iris.UPred WorldUR}
    (hnoStop : NoStopUPred P_entry)
    (hEntry : ReachesRaw (fun _ => False) pc_entry P_entry
      (fun pc => iprop(⌜pc = pc_hdr⌝ ∗ Inv 0)))
    (hMid : ∀ r, ReachesRaw (fun _ => False) pc_hdr (Inv r)
      (fun pc => iprop(⌜pc = pc_mid r⌝ ∗ Mid r)))
    (hBack : ∀ r, ReachesRaw (fun _ => False) (pc_mid r) (Mid r)
      (fun pc => iprop(⌜pc = pc_hdr⌝ ∗ Inv (r + 1))))
    (hne : ∀ r, pc_mid r ≠ pc_hdr)
    (u : State) :
    iprop(StateInterp u ∗ P_entry) ⊢
      ⌜u.status = .Running → u.pc = pc_entry →
        ∀ sf, Steps Program.pureMem u sf → sf.status = .Running⌝ :=
  (diverge_loop_step_raw hnoStop hEntry hMid hBack hne u).trans
    (Iris.BI.pure_mono fun h hrun hpc sf hsteps => (h hrun hpc sf hsteps).1)

/-- Turnkey excused-stop + step-productive infinite-loop divergence rule with observation `hobs`. -/
theorem execAtRaw_stop_diverge_loop_step_of_obs {onExit : ProcessOutcome → Prop}
    {onStop onStopCore : State → Prop}
    {pc_entry pc_hdr : BitVec 64} {pc_mid : Nat → BitVec 64}
    {P_entry : Iris.UPred WorldUR} {Inv Mid : Nat → Iris.UPred WorldUR}
    (hnoStop : NoStopUPred P_entry)
    (hobs : ∀ u : State, u.status = .Running → u.pc = pc_entry →
      iprop(StateInterp u ∗ P_entry) ⊢ ⌜onStopCore u⌝)
    (hEntry : ReachesRaw (fun _ => False) pc_entry P_entry
      (fun pc => iprop(⌜pc = pc_hdr⌝ ∗ Inv 0)))
    (hMid : ∀ r, ReachesRaw (fun _ => False) pc_hdr (Inv r)
      (fun pc => iprop(⌜pc = pc_mid r⌝ ∗ Mid r)))
    (hBack : ∀ r, ReachesRaw (fun _ => False) (pc_mid r) (Mid r)
      (fun pc => iprop(⌜pc = pc_hdr⌝ ∗ Inv (r + 1))))
    (hne : ∀ r, pc_mid r ≠ pc_hdr)
    (hstop : ∀ u : State,
      u.status = .Running → u.pc = pc_entry → onStopCore u →
      (∀ sf, Steps Program.pureMem u sf →
        sf.status = .Running ∧ ∃ sf', Step Program.pureMem sf sf') → onStop u) :
    iprop(ownStopAllowed onStop ∗ P_entry) ⊢ ExecAtRaw onExit pc_entry := by
  refine execAtRaw_stop_of_obs fun s hrun hpc => ?_
  have hdiv := diverge_loop_step_raw hnoStop hEntry hMid hBack hne s
  have hboth := Iris.BI.and_intro (hobs s hrun hpc) hdiv
  intro n w hw
  obtain ⟨hcore, hdiv'⟩ := hboth n w hw
  exact hstop s hrun hpc hcore (hdiv' hrun hpc)

/-- Turnkey excused-stop + infinite-loop divergence rule with general observation `hobs`. -/
theorem execAtRaw_stop_diverge_loop_of_obs {onExit : ProcessOutcome → Prop}
    {onStop onStopCore : State → Prop}
    {pc_entry pc_hdr : BitVec 64} {pc_mid : Nat → BitVec 64}
    {P_entry : Iris.UPred WorldUR} {Inv Mid : Nat → Iris.UPred WorldUR}
    (hnoStop : NoStopUPred P_entry)
    (hobs : ∀ u : State, u.status = .Running → u.pc = pc_entry →
      iprop(StateInterp u ∗ P_entry) ⊢ ⌜onStopCore u⌝)
    (hEntry : ReachesRaw (fun _ => False) pc_entry P_entry
      (fun pc => iprop(⌜pc = pc_hdr⌝ ∗ Inv 0)))
    (hMid : ∀ r, ReachesRaw (fun _ => False) pc_hdr (Inv r)
      (fun pc => iprop(⌜pc = pc_mid r⌝ ∗ Mid r)))
    (hBack : ∀ r, ReachesRaw (fun _ => False) (pc_mid r) (Mid r)
      (fun pc => iprop(⌜pc = pc_hdr⌝ ∗ Inv (r + 1))))
    (hne : ∀ r, pc_mid r ≠ pc_hdr)
    (hstop : ∀ u : State,
      u.status = .Running → u.pc = pc_entry → onStopCore u →
      (∀ sf, Steps Program.pureMem u sf → sf.status = .Running) → onStop u) :
    iprop(ownStopAllowed onStop ∗ P_entry) ⊢ ExecAtRaw onExit pc_entry :=
  execAtRaw_stop_diverge_loop_step_of_obs hnoStop hobs hEntry hMid hBack hne fun u hrun hpc hc hd =>
    hstop u hrun hpc hc fun sf hsf => (hd sf hsf).1

/-- End-to-end `ElfImage.loadState` partial-correctness adequacy (`ProcessPartialRunsTo`) at
    VA-slot granularity `g` when excused stops satisfy `ProcessPartialRunsTo`. -/
theorem elf_loadState_partial_adequacy_raw_at (g : VaGranularity) {img : ElfImage}
    {inputs : ProcessInputs} {s0 : State} {onExit : ProcessOutcome → Prop}
    {onStop : State → Prop} {oom : State → Prop}
    (htop : inputs.init.stackTop.toNat ≤ USER_VA_LIMIT)
    (hload : img.loadState inputs = .ok s0)
    (hexec : iprop(ownFrag (fullStateFragAt g s0) ∗ ownStopAllowed onStop) ⊢
      ExecAtRaw onExit img.entry)
    (hstop_part : ∀ u, u.status = .Running → onStop u →
      ProcessPartialRunsTo Program.pureMem u onExit oom) :
    ProcessPartialRunsTo Program.pureMem s0 onExit oom := by
  obtain ⟨hrun, hpc, hfs, _⟩ := loadState_status_and_fs hload
  refine adequacy_processPartialRunsTo_or_stop_raw hrun hpc (loadState_userVaMapped htop hload) ?_
    hexec hstop_part (loadState_sigStateInv hload)
  apply machineRelProp_fullStateFragAt g
  · rw [hfs, initFsState_fds]; rfl
  · rw [hfs, initFsState_fds]; rfl
  · rw [hfs, initFsState_fds]; rfl

end Carbon
