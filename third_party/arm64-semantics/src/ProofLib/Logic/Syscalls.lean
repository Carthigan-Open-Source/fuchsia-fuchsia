/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Logic.Hoare

/-!
# Persistent-Code-Context Linux AArch64 Syscall Rules (`ProofLib.Logic.Syscalls`)

- **Layer / Role**: Untrusted proof infrastructure (`ProofLib:Proof`, zero `Iris` imports).
- **Purpose**: Ergonomic `*_in_ctx` continuation combinators for all Wave 0 Linux AArch64
  syscalls (`SYS_ppoll`, `SYS_rt_sigaction`, `SYS_sigaltstack`, `SYS_brk`, anonymous and
  `MAP_FIXED` `SYS_mmap`, `SYS_mprotect`, composable `MunmapRegion` `SYS_munmap`, and
  `MREMAP_MAYMOVE` `SYS_mremap`), unpacking existential placements, pure postcondition bounds,
  and disjunctive success/fallback outcomes directly into caller continuations.
-/

set_option autoImplicit false

public section

namespace Carbon

open Arm64
open Arm64.Process

namespace Reaches

/-! ## Generic Disjunctive & Persistent-Code-Context Combinators -/

/-- Eliminate a separating disjunction `P1 ∨ₛ P2` on the left of `Reaches`. -/
theorem or_left {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {P1 P2 : SepProp} {post : BitVec 64 → SepProp}
    (h1 : Reaches onExit pc P1 post)
    (h2 : Reaches onExit pc P2 post) :
    Reaches onExit pc (P1 ∨ₛ P2) post := by
  rw [iff_execAt] at h1 h2 ⊢
  exact Entails.trans (Entails.of_eq (sepOr_sepConj_left P1 P2 _)) (sepOr_elim h1 h2)

/-- Eliminate a separating disjunction inside a framed context `ctx ∗ (P1 ∨ₛ P2) ∗ R`. -/
theorem or_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx P1 P2 R : SepProp} {post : BitVec 64 → SepProp}
    (h1 : Reaches onExit pc (ctx ∗ P1 ∗ R) post)
    (h2 : Reaches onExit pc (ctx ∗ P2 ∗ R) post) :
    Reaches onExit pc (ctx ∗ (P1 ∨ₛ P2) ∗ R) post := by
  have heq : (ctx ∗ (P1 ∨ₛ P2) ∗ R) = (((P1 ∨ₛ P2) ∗ (ctx ∗ R))) := by ac_rfl
  rw [heq, sepOr_sepConj_left]
  refine or_left ?_ ?_
  · rw [show (P1 ∗ (ctx ∗ R)) = (ctx ∗ P1 ∗ R) by ac_rfl]; exact h1
  · rw [show (P2 ∗ (ctx ∗ R)) = (ctx ∗ P2 ∗ R) by ac_rfl]; exact h2

/-- Eliminate a separating existential inside `ctx ∗ (∃ₛ x, Φ x) ∗ R`. -/
theorem exists_in_ctx {α : Sort _} {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} {Φ : α → SepProp} {post : BitVec 64 → SepProp}
    (h : ∀ x : α, Reaches onExit pc (ctx ∗ Φ x ∗ R) post) :
    Reaches onExit pc (ctx ∗ (∃ₛ x, Φ x) ∗ R) post := by
  have heq : (ctx ∗ (∃ₛ x, Φ x) ∗ R) = ((∃ₛ x, Φ x) ∗ (ctx ∗ R)) := by ac_rfl
  rw [heq, sepExists_sepConj_left]
  refine exists_left fun x => ?_
  rw [show (Φ x ∗ (ctx ∗ R)) = (ctx ∗ Φ x ∗ R) by ac_rfl]
  exact h x

/-- Eliminate a pure assertion inside `ctx ∗ (⌜φ⌝ ∗ P) ∗ R`. -/
theorem pure_in_ctx {φ : Prop} {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx P R : SepProp} {post : BitVec 64 → SepProp}
    (h : φ → Reaches onExit pc (ctx ∗ P ∗ R) post) :
    Reaches onExit pc (ctx ∗ (⌜φ⌝ ∗ P) ∗ R) post := by
  have heq : (ctx ∗ (⌜φ⌝ ∗ P) ∗ R) = (⌜φ⌝ ∗ (ctx ∗ P ∗ R)) := by ac_rfl
  rw [heq]
  exact pure_left h

/-- Generic persistent-code-context sequencing combinator for any single-exit `Reaches` step. -/
theorem step_code_in_ctx {onExit : ProcessOutcome → Prop} {pc nextPc : BitVec 64}
    {ctx P Q R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (hstep : Reaches onExit pc (codeAt pc (leBytes32 word) ∗ P) (fun pc' => ⌜pc' = nextPc⌝ ∗ Q))
    (hcont : Reaches onExit nextPc (ctx ∗ Q ∗ R) post) :
    Reaches onExit pc (ctx ∗ P ∗ R) post := by
  have hpre : (ctx ∗ P ∗ R) = ((codeAt pc (leBytes32 word) ∗ P) ∗ (ctx ∗ R)) := by
    conv => lhs; rw [extract_pers_eq hcode]
    ac_rfl
  rw [hpre]
  refine trans (frame (ctx ∗ R) hstep) fun pc' => ?_
  have hpost : ((⌜pc' = nextPc⌝ ∗ Q) ∗ (ctx ∗ R)) = (⌜pc' = nextPc⌝ ∗ (ctx ∗ Q ∗ R)) := by ac_rfl
  rw [hpost]
  exact pure_left fun heq => heq ▸ hcont

/-! ## 1. `SYS_ppoll` (`73`) -/

theorem step_sys_ppoll_zero_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {dqTsp : Dfrac} {tspBs : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_PPOLL)
    (hnfds0 : (rb.x1.truncate 32).toNat = 0)
    (htsp_ne : rb.x2 ≠ 0#64)
    (htsp_nowrap : rb.x2.toNat + 16 ≤ 2 ^ 64)
    (htsp_len : tspBs.length = 16)
    (htsp_sec : word64OfBytesLE tspBs 0 = 0#64)
    (htsp_nsec : word64OfBytesLE tspBs 8 = 0#64)
    (hsigmask : rb.x3 = 0#64)
    (hufds_va : rb.x0.toNat ≤ USER_VA_LIMIT := by omega)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ ptsTo rb.x2 dqTsp tspBs ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsTo rb.x2 dqTsp tspBs ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ ptsTo rb.x2 dqTsp tspBs ∗ R) =
      (ctx ∗ (regsOwn rb ∗ ptsTo rb.x2 dqTsp tspBs) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_ppoll_zero halign hnr hnfds0 htsp_ne htsp_nowrap htsp_len htsp_sec htsp_nsec hsigmask hufds_va) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗ ptsTo rb.x2 dqTsp tspBs) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ ptsTo rb.x2 dqTsp tspBs ∗ R) by ac_rfl]
  exact hcont

theorem step_sys_ppoll_stdio_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {ufdsBs tspBs rem : List (BitVec 8)}
    {dqTsp dq1 dq2 : Dfrac} {e1 e2 : FdEntry}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_PPOLL)
    (hnfds_pos : 0 < (rb.x1.truncate 32).toNat)
    (hnfds_max : (rb.x1.truncate 32).toNat ≤ FsState.maxOpenFds)
    (hufds_nowrap : rb.x0.toNat + (rb.x1.truncate 32).toNat * 8 ≤ 2 ^ 64)
    (hufds_valid : ValidPpollStdioBuf (rb.x1.truncate 32).toNat ufdsBs)
    (htsp_ne : rb.x2 ≠ 0#64)
    (htsp_nowrap : rb.x2.toNat + 16 ≤ 2 ^ 64)
    (htsp_len : tspBs.length = 16)
    (htsp_sec : word64OfBytesLE tspBs 0 = 0#64)
    (htsp_nsec : word64OfBytesLE tspBs 8 = 0#64)
    (hsigmask : rb.x3 = 0#64)
    (he1 : e1.kind = .stdio ∨ e1.kind = .localFile)
    (he2 : e2.kind = .stdio ∨ e2.kind = .localFile)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ ptsTo rb.x0 .full (ppollClearRevents ufdsBs) ∗
       ptsTo rb.x2 dqTsp tspBs ∗ stdinStream rem ∗ fdOwn 1#64 dq1 e1 ∗ fdOwn 2#64 dq2 e2 ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ ptsTo rb.x0 .full ufdsBs ∗ ptsTo rb.x2 dqTsp tspBs ∗
       stdinStream rem ∗ fdOwn 1#64 dq1 e1 ∗ fdOwn 2#64 dq2 e2 ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ ptsTo rb.x0 .full ufdsBs ∗ ptsTo rb.x2 dqTsp tspBs ∗
        stdinStream rem ∗ fdOwn 1#64 dq1 e1 ∗ fdOwn 2#64 dq2 e2 ∗ R) =
      (ctx ∗ (regsOwn rb ∗ ptsTo rb.x0 .full ufdsBs ∗ ptsTo rb.x2 dqTsp tspBs ∗
        stdinStream rem ∗ fdOwn 1#64 dq1 e1 ∗ fdOwn 2#64 dq2 e2) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_ppoll_stdio halign hnr hnfds_pos hnfds_max hufds_nowrap hufds_valid
      htsp_ne htsp_nowrap htsp_len htsp_sec htsp_nsec hsigmask he1 he2) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗ ptsTo rb.x0 .full (ppollClearRevents ufdsBs) ∗
        ptsTo rb.x2 dqTsp tspBs ∗ stdinStream rem ∗ fdOwn 1#64 dq1 e1 ∗ fdOwn 2#64 dq2 e2) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ ptsTo rb.x0 .full (ppollClearRevents ufdsBs) ∗
        ptsTo rb.x2 dqTsp tspBs ∗ stdinStream rem ∗ fdOwn 1#64 dq1 e1 ∗ fdOwn 2#64 dq2 e2 ∗ R) by ac_rfl]
  exact hcont

/-! ## 2. `SYS_rt_sigaction` (`134`) -/

theorem step_sys_rt_sigaction_query_null_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_RT_SIGACTION)
    (hsig_pos : (rb.x0.truncate 32).sle 0#32 = false)
    (hsig_le : (rb.x0.truncate 32).toNat ≤ 64)
    (hact : rb.x1 = 0#64)
    (hold : rb.x2 = 0#64)
    (hsz : rb.x3 = 8#64)
    (hcont : Reaches onExit (pc + 4#64) (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ R) post :=
  step_code_in_ctx hcode
    (step_sys_rt_sigaction_query_null halign hnr hsig_pos hsig_le hact hold hsz) hcont

theorem step_sys_rt_sigaction_set_null_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {acts : BitVec 32 → SigAction} {dq : Dfrac} {actBs : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_RT_SIGACTION)
    (hact_ne : rb.x1 ≠ 0#64)
    (hact_nowrap : rb.x1.toNat + 32 ≤ 2 ^ 64)
    (hvalid : ValidRtSigactionSet (rb.x0.truncate 32) actBs)
    (hold : rb.x2 = 0#64)
    (hsz : rb.x3 = 8#64)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
       sigActionsOwn (updateSigActions acts (rb.x0.truncate 32) (evalRtSigactionUpdate actBs)) ∗
       ptsTo rb.x1 dq actBs ∗ R) post)
    (hnoflush : rb.x0.truncate 32 ≠ LINUX_SIGABRT ∨ word64OfBytesLE actBs 0 ≠ SIG_IGN := by
      first | (dsimp only; exact Or.inl (by decide)) | (dsimp only; exact Or.inr (by decide)) | assumption) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ sigActionsOwn acts ∗ ptsTo rb.x1 dq actBs ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ sigActionsOwn acts ∗ ptsTo rb.x1 dq actBs ∗ R) =
      (ctx ∗ (regsOwn rb ∗ sigActionsOwn acts ∗ ptsTo rb.x1 dq actBs) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_rt_sigaction_set_null halign hnr hact_ne hact_nowrap hvalid hold hsz hnoflush) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗
        sigActionsOwn (updateSigActions acts (rb.x0.truncate 32) (evalRtSigactionUpdate actBs)) ∗
        ptsTo rb.x1 dq actBs) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
        sigActionsOwn (updateSigActions acts (rb.x0.truncate 32) (evalRtSigactionUpdate actBs)) ∗
        ptsTo rb.x1 dq actBs ∗ R) by ac_rfl]
  exact hcont

theorem step_sys_rt_sigaction_set_old_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {acts : BitVec 32 → SigAction} {dq : Dfrac} {actBs : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_RT_SIGACTION)
    (hact_ne : rb.x1 ≠ 0#64)
    (hact_nowrap : rb.x1.toNat + 32 ≤ 2 ^ 64)
    (hvalid : ValidRtSigactionSet (rb.x0.truncate 32) actBs)
    (hold_ne : rb.x2 ≠ 0#64)
    (hold_nowrap : rb.x2.toNat + 32 ≤ 2 ^ 64)
    (hsz : rb.x3 = 8#64)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
       sigActionsOwn (updateSigActions acts (rb.x0.truncate 32) (evalRtSigactionUpdate actBs)) ∗
       ptsTo rb.x1 dq actBs ∗
       ptsTo rb.x2 .full (SigAction.toBytes (acts (rb.x0.truncate 32))) ∗ R) post)
    (hnoflush : rb.x0.truncate 32 ≠ LINUX_SIGABRT ∨ word64OfBytesLE actBs 0 ≠ SIG_IGN := by
      first | (dsimp only; exact Or.inl (by decide)) | (dsimp only; exact Or.inr (by decide)) | assumption) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ sigActionsOwn acts ∗ ptsTo rb.x1 dq actBs ∗ ptsToUninit rb.x2 32 ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ sigActionsOwn acts ∗ ptsTo rb.x1 dq actBs ∗ ptsToUninit rb.x2 32 ∗ R) =
      (ctx ∗ (regsOwn rb ∗ sigActionsOwn acts ∗ ptsTo rb.x1 dq actBs ∗ ptsToUninit rb.x2 32) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_rt_sigaction_set_old halign hnr hact_ne hact_nowrap hvalid hold_ne hold_nowrap hsz hnoflush) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗
        sigActionsOwn (updateSigActions acts (rb.x0.truncate 32) (evalRtSigactionUpdate actBs)) ∗
        ptsTo rb.x1 dq actBs ∗
        ptsTo rb.x2 .full (SigAction.toBytes (acts (rb.x0.truncate 32)))) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
        sigActionsOwn (updateSigActions acts (rb.x0.truncate 32) (evalRtSigactionUpdate actBs)) ∗
        ptsTo rb.x1 dq actBs ∗
        ptsTo rb.x2 .full (SigAction.toBytes (acts (rb.x0.truncate 32))) ∗ R) by ac_rfl]
  exact hcont

theorem step_sys_rt_sigaction_query_old_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_RT_SIGACTION)
    (hsig_pos : (rb.x0.truncate 32).sle 0#32 = false)
    (hsig_le : (rb.x0.truncate 32).toNat ≤ 64)
    (hact : rb.x1 = 0#64)
    (hold_ne : rb.x2 ≠ 0#64)
    (hold_nowrap : rb.x2.toNat + 32 ≤ 2 ^ 64)
    (hsz : rb.x3 = 8#64)
    (hcont : ∀ oldSa : SigAction,
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
         ptsTo rb.x2 .full (SigAction.toBytes oldSa) ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsToUninit rb.x2 32 ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ ptsToUninit rb.x2 32 ∗ R) =
      (ctx ∗ (regsOwn rb ∗ ptsToUninit rb.x2 32) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_rt_sigaction_query_old halign hnr hsig_pos hsig_le hact hold_ne hold_nowrap hsz) ?_
  refine exists_in_ctx fun oldSa => ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗ ptsTo rb.x2 .full (SigAction.toBytes oldSa)) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ ptsTo rb.x2 .full (SigAction.toBytes oldSa) ∗ R) by ac_rfl]
  exact hcont oldSa

theorem step_sys_rt_sigaction_query_old_own_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {acts : BitVec 32 → SigAction} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_RT_SIGACTION)
    (hsig_pos : (rb.x0.truncate 32).sle 0#32 = false)
    (hsig_le : (rb.x0.truncate 32).toNat ≤ 64)
    (hact : rb.x1 = 0#64)
    (hold_ne : rb.x2 ≠ 0#64)
    (hold_nowrap : rb.x2.toNat + 32 ≤ 2 ^ 64)
    (hsz : rb.x3 = 8#64)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ sigActionsOwn acts ∗
       ptsTo rb.x2 .full (SigAction.toBytes (acts (rb.x0.truncate 32))) ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ sigActionsOwn acts ∗ ptsToUninit rb.x2 32 ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ sigActionsOwn acts ∗ ptsToUninit rb.x2 32 ∗ R) =
      (ctx ∗ (regsOwn rb ∗ sigActionsOwn acts ∗ ptsToUninit rb.x2 32) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_rt_sigaction_query_old_own halign hnr hsig_pos hsig_le hact hold_ne hold_nowrap hsz) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗ sigActionsOwn acts ∗
        ptsTo rb.x2 .full (SigAction.toBytes (acts (rb.x0.truncate 32)))) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ sigActionsOwn acts ∗
        ptsTo rb.x2 .full (SigAction.toBytes (acts (rb.x0.truncate 32))) ∗ R) by ac_rfl]
  exact hcont

/-! ## 3. `SYS_sigaltstack` (`132`) -/

theorem step_sys_sigaltstack_query_null_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {sas : SigAltStack} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_SIGALTSTACK)
    (huss : rb.x0 = 0#64)
    (huoss : rb.x1 = 0#64)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ sigAltStackOwn sas ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ sigAltStackOwn sas ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ sigAltStackOwn sas ∗ R) =
      (ctx ∗ (regsOwn rb ∗ sigAltStackOwn sas) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode (step_sys_sigaltstack_query_null halign hnr huss huoss) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗ sigAltStackOwn sas) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ sigAltStackOwn sas ∗ R) by ac_rfl]
  exact hcont

theorem step_sys_sigaltstack_query_uoss_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {sas : SigAltStack} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_SIGALTSTACK)
    (huss : rb.x0 = 0#64)
    (huoss_ne : rb.x1 ≠ 0#64)
    (huoss_nowrap : rb.x1.toNat + 24 ≤ 2 ^ 64)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ sigAltStackOwn sas ∗
       ptsTo rb.x1 .full (sas.toBytes rb.sp) ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ sigAltStackOwn sas ∗ ptsToUninit rb.x1 24 ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ sigAltStackOwn sas ∗ ptsToUninit rb.x1 24 ∗ R) =
      (ctx ∗ (regsOwn rb ∗ sigAltStackOwn sas ∗ ptsToUninit rb.x1 24) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_sigaltstack_query_uoss halign hnr huss huoss_ne huoss_nowrap) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗ sigAltStackOwn sas ∗
        ptsTo rb.x1 .full (sas.toBytes rb.sp)) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ sigAltStackOwn sas ∗
        ptsTo rb.x1 .full (sas.toBytes rb.sp) ∗ R) by ac_rfl]
  exact hcont

theorem step_sys_sigaltstack_set_null_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {sas : SigAltStack} {dq : Dfrac} {ussBs : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_SIGALTSTACK)
    (huss_ne : rb.x0 ≠ 0#64)
    (huss_nowrap : rb.x0.toNat + 24 ≤ 2 ^ 64)
    (hvalid : ValidSigAltStackSet sas rb.sp ussBs)
    (huoss : rb.x1 = 0#64)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
       sigAltStackOwn (evalSigAltStackUpdate ussBs) ∗ ptsTo rb.x0 dq ussBs ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ sigAltStackOwn sas ∗ ptsTo rb.x0 dq ussBs ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ sigAltStackOwn sas ∗ ptsTo rb.x0 dq ussBs ∗ R) =
      (ctx ∗ (regsOwn rb ∗ sigAltStackOwn sas ∗ ptsTo rb.x0 dq ussBs) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_sigaltstack_set_null halign hnr huss_ne huss_nowrap hvalid huoss) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗
        sigAltStackOwn (evalSigAltStackUpdate ussBs) ∗ ptsTo rb.x0 dq ussBs) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
        sigAltStackOwn (evalSigAltStackUpdate ussBs) ∗ ptsTo rb.x0 dq ussBs ∗ R) by ac_rfl]
  exact hcont

theorem step_sys_sigaltstack_set_uoss_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {sas : SigAltStack} {dq : Dfrac} {ussBs : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_SIGALTSTACK)
    (huss_ne : rb.x0 ≠ 0#64)
    (huss_nowrap : rb.x0.toNat + 24 ≤ 2 ^ 64)
    (hvalid : ValidSigAltStackSet sas rb.sp ussBs)
    (huoss_ne : rb.x1 ≠ 0#64)
    (huoss_nowrap : rb.x1.toNat + 24 ≤ 2 ^ 64)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
       sigAltStackOwn (evalSigAltStackUpdate ussBs) ∗
       ptsTo rb.x0 dq ussBs ∗ ptsTo rb.x1 .full (sas.toBytes rb.sp) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ sigAltStackOwn sas ∗ ptsTo rb.x0 dq ussBs ∗ ptsToUninit rb.x1 24 ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ sigAltStackOwn sas ∗ ptsTo rb.x0 dq ussBs ∗ ptsToUninit rb.x1 24 ∗ R) =
      (ctx ∗ (regsOwn rb ∗ sigAltStackOwn sas ∗ ptsTo rb.x0 dq ussBs ∗ ptsToUninit rb.x1 24) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_sigaltstack_set_uoss halign hnr huss_ne huss_nowrap hvalid huoss_ne huoss_nowrap) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗
        sigAltStackOwn (evalSigAltStackUpdate ussBs) ∗
        ptsTo rb.x0 dq ussBs ∗ ptsTo rb.x1 .full (sas.toBytes rb.sp)) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
        sigAltStackOwn (evalSigAltStackUpdate ussBs) ∗
        ptsTo rb.x0 dq ussBs ∗ ptsTo rb.x1 .full (sas.toBytes rb.sp) ∗ R) by ac_rfl]
  exact hcont

/-! ## 4. `SYS_brk` (`214`) -/

theorem step_sys_brk_query_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {brkStart curBrk : BitVec 64} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_BRK)
    (hq : rb.x0 = 0#64 ∨ rb.x0.ult brkStart = true)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := curBrk } ∗ brkOwn brkStart curBrk ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ brkOwn brkStart curBrk ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ brkOwn brkStart curBrk ∗ R) =
      (ctx ∗ (regsOwn rb ∗ brkOwn brkStart curBrk) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode (step_sys_brk_query halign hnr hq) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := curBrk } ∗ brkOwn brkStart curBrk) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := curBrk } ∗ brkOwn brkStart curBrk ∗ R) by ac_rfl]
  exact hcont

theorem step_sys_brk_at_in_ctx (g : VaGranularity) {onExit : ProcessOutcome → Prop}
    {pc : BitVec 64} {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {brkStart curBrk : BitVec 64} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_BRK)
    (hne0 : rb.x0 ≠ 0#64)
    (hge_start : rb.x0.ult brkStart = false)
    (hnosh : Arm64.pageAlignUp curBrk.toNat ≤ Arm64.pageAlignUp rb.x0.toNat)
    (hgrow_slot : Arm64.pageAlignUp rb.x0.toNat - Arm64.pageAlignUp curBrk.toNat ≤ g.slotBytes)
    (hcont_ok :
      let oldPage := Arm64.pageAlignUp curBrk.toNat
      let growBytes := Arm64.pageAlignUp rb.x0.toNat - oldPage
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := rb.x0 } ∗ brkOwn brkStart rb.x0 ∗
         ptsToUninit (BitVec.ofNat 64 oldPage) growBytes ∗
         anonRange (BitVec.ofNat 64 oldPage) growBytes ∗ R) post)
    (hcont_fail :
      let growBytes := Arm64.pageAlignUp rb.x0.toNat - Arm64.pageAlignUp curBrk.toNat
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := curBrk } ∗ brkOwn brkStart curBrk ∗
         physMem growBytes ∗ vaSlotsAt g 2 ∗ R) post) :
    let growBytes := Arm64.pageAlignUp rb.x0.toNat - Arm64.pageAlignUp curBrk.toNat
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ brkOwn brkStart curBrk ∗ physMem growBytes ∗ vaSlotsAt g 2 ∗ R) post := by
  intro growBytes
  rw [show (ctx ∗ regsOwn rb ∗ brkOwn brkStart curBrk ∗ physMem growBytes ∗ vaSlotsAt g 2 ∗ R) =
      (ctx ∗ (regsOwn rb ∗ brkOwn brkStart curBrk ∗ physMem growBytes ∗ vaSlotsAt g 2) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode (step_sys_brk_at g halign hnr hne0 hge_start hnosh hgrow_slot) ?_
  refine or_in_ctx ?_ ?_
  · dsimp only at hcont_ok
    rw [show (ctx ∗ (regsOwn { rb with x0 := rb.x0 } ∗ brkOwn brkStart rb.x0 ∗
          ptsToUninit (BitVec.ofNat 64 (Arm64.pageAlignUp curBrk.toNat)) growBytes ∗
          anonRange (BitVec.ofNat 64 (Arm64.pageAlignUp curBrk.toNat)) growBytes) ∗ R) =
        (ctx ∗ regsOwn { rb with x0 := rb.x0 } ∗ brkOwn brkStart rb.x0 ∗
          ptsToUninit (BitVec.ofNat 64 (Arm64.pageAlignUp curBrk.toNat)) growBytes ∗
          anonRange (BitVec.ofNat 64 (Arm64.pageAlignUp curBrk.toNat)) growBytes ∗ R) by ac_rfl]
    exact hcont_ok
  · dsimp only at hcont_fail
    rw [show (ctx ∗ (regsOwn { rb with x0 := curBrk } ∗ brkOwn brkStart curBrk ∗
          physMem growBytes ∗ vaSlotsAt g 2) ∗ R) =
        (ctx ∗ regsOwn { rb with x0 := curBrk } ∗ brkOwn brkStart curBrk ∗
          physMem growBytes ∗ vaSlotsAt g 2 ∗ R) by ac_rfl]
    exact hcont_fail

theorem step_sys_brk_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {brkStart curBrk : BitVec 64} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_BRK)
    (hne0 : rb.x0 ≠ 0#64)
    (hge_start : rb.x0.ult brkStart = false)
    (hnosh : Arm64.pageAlignUp curBrk.toNat ≤ Arm64.pageAlignUp rb.x0.toNat)
    (hgrow36 : Arm64.pageAlignUp rb.x0.toNat - Arm64.pageAlignUp curBrk.toNat ≤ 2 ^ 36)
    (hcont_ok :
      let oldPage := Arm64.pageAlignUp curBrk.toNat
      let growBytes := Arm64.pageAlignUp rb.x0.toNat - oldPage
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := rb.x0 } ∗ brkOwn brkStart rb.x0 ∗
         ptsToUninit (BitVec.ofNat 64 oldPage) growBytes ∗
         anonRange (BitVec.ofNat 64 oldPage) growBytes ∗ R) post)
    (hcont_fail :
      let growBytes := Arm64.pageAlignUp rb.x0.toNat - Arm64.pageAlignUp curBrk.toNat
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := curBrk } ∗ brkOwn brkStart curBrk ∗
         physMem growBytes ∗ vaSlots 2 ∗ R) post) :
    let growBytes := Arm64.pageAlignUp rb.x0.toNat - Arm64.pageAlignUp curBrk.toNat
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ brkOwn brkStart curBrk ∗ physMem growBytes ∗ vaSlots 2 ∗ R) post := by
  intro growBytes
  rw [← vaSlotsAt_gib64]
  exact step_sys_brk_at_in_ctx .gib64 hcode halign hnr hne0 hge_start hnosh hgrow36 hcont_ok
    (by simpa only [vaSlotsAt_gib64] using hcont_fail)

/-! ## 5. Anonymous & `MAP_FIXED` `SYS_mmap` (`222`) -/

theorem step_sys_mmap_anon_protNone_at_in_ctx (g : VaGranularity) {onExit : ProcessOutcome → Prop}
    {pc : BitVec 64} {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hlen_pos : 0 < rb.x1.toNat)
    (hsize_slot : Arm64.pageAlignUp rb.x1.toNat ≤ g.slotBytes)
    (hprot : rb.x2 = MMAP_PROT_NONE)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON ∨ rb.x3 = MMAP_FLAGS_PRIVATE_ANON_STACK)
    (hoff0 : rb.x5 = 0#64)
    (hcont : ∀ base : BitVec 64,
      MMAP_MIN_ADDR ≤ base.toNat →
      base.toNat % PAGE_SIZE = 0 →
      base.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := base } ∗
         protNoneRange base (Arm64.pageAlignUp rb.x1.toNat) ∗
         anonRange base (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ vaSlotsAt g 2 ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ vaSlotsAt g 2 ∗ R) = (ctx ∗ (regsOwn rb ∗ vaSlotsAt g 2) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_mmap_anon_protNone_at g halign hnr hlen_pos hsize_slot hprot hflags hoff0) ?_
  refine exists_in_ctx fun base => ?_
  refine pure_in_ctx fun ⟨hmin, hpg, hlim⟩ => ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := base } ∗
        protNoneRange base (Arm64.pageAlignUp rb.x1.toNat) ∗
        anonRange base (Arm64.pageAlignUp rb.x1.toNat)) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := base } ∗
        protNoneRange base (Arm64.pageAlignUp rb.x1.toNat) ∗
        anonRange base (Arm64.pageAlignUp rb.x1.toNat) ∗ R) by ac_rfl]
  exact hcont base hmin hpg hlim

theorem step_sys_mmap_anon_protNone_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hlen_pos : 0 < rb.x1.toNat)
    (hsize36 : Arm64.pageAlignUp rb.x1.toNat ≤ 2 ^ 36)
    (hprot : rb.x2 = MMAP_PROT_NONE)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON ∨ rb.x3 = MMAP_FLAGS_PRIVATE_ANON_STACK)
    (hoff0 : rb.x5 = 0#64)
    (hcont : ∀ base : BitVec 64,
      MMAP_MIN_ADDR ≤ base.toNat →
      base.toNat % PAGE_SIZE = 0 →
      base.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := base } ∗
         protNoneRange base (Arm64.pageAlignUp rb.x1.toNat) ∗
         anonRange base (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ vaSlots 2 ∗ R) post := by
  simpa only [vaSlotsAt_gib64] using
    step_sys_mmap_anon_protNone_at_in_ctx .gib64 hcode halign hnr hlen_pos hsize36 hprot hflags hoff0 hcont

theorem step_sys_mmap_anon_rw_at_in_ctx (g : VaGranularity) {onExit : ProcessOutcome → Prop}
    {pc : BitVec 64} {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hlen_pos : 0 < rb.x1.toNat)
    (hsize_slot : Arm64.pageAlignUp rb.x1.toNat ≤ g.slotBytes)
    (hprot : rb.x2 = MMAP_PROT_RW)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON ∨ rb.x3 = MMAP_FLAGS_PRIVATE_ANON_STACK)
    (hoff0 : rb.x5 = 0#64)
    (hcont : ∀ base : BitVec 64,
      MMAP_MIN_ADDR ≤ base.toNat →
      base.toNat % PAGE_SIZE = 0 →
      base.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := base } ∗
         ptsToUninit base (Arm64.pageAlignUp rb.x1.toNat) ∗
         anonRange base (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ physMem (Arm64.pageAlignUp rb.x1.toNat) ∗ vaSlotsAt g 2 ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ physMem (Arm64.pageAlignUp rb.x1.toNat) ∗ vaSlotsAt g 2 ∗ R) =
      (ctx ∗ (regsOwn rb ∗ physMem (Arm64.pageAlignUp rb.x1.toNat) ∗ vaSlotsAt g 2) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_mmap_anon_rw_at g halign hnr hlen_pos hsize_slot hprot hflags hoff0) ?_
  refine exists_in_ctx fun base => ?_
  refine pure_in_ctx fun ⟨hmin, hpg, hlim⟩ => ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := base } ∗
        ptsToUninit base (Arm64.pageAlignUp rb.x1.toNat) ∗
        anonRange base (Arm64.pageAlignUp rb.x1.toNat)) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := base } ∗
        ptsToUninit base (Arm64.pageAlignUp rb.x1.toNat) ∗
        anonRange base (Arm64.pageAlignUp rb.x1.toNat) ∗ R) by ac_rfl]
  exact hcont base hmin hpg hlim

theorem step_sys_mmap_anon_rw_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hlen_pos : 0 < rb.x1.toNat)
    (hsize36 : Arm64.pageAlignUp rb.x1.toNat ≤ 2 ^ 36)
    (hprot : rb.x2 = MMAP_PROT_RW)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON ∨ rb.x3 = MMAP_FLAGS_PRIVATE_ANON_STACK)
    (hoff0 : rb.x5 = 0#64)
    (hcont : ∀ base : BitVec 64,
      MMAP_MIN_ADDR ≤ base.toNat →
      base.toNat % PAGE_SIZE = 0 →
      base.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := base } ∗
         ptsToUninit base (Arm64.pageAlignUp rb.x1.toNat) ∗
         anonRange base (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ physMem (Arm64.pageAlignUp rb.x1.toNat) ∗ vaSlots 2 ∗ R) post := by
  simpa only [vaSlotsAt_gib64] using
    step_sys_mmap_anon_rw_at_in_ctx .gib64 hcode halign hnr hlen_pos hsize36 hprot hflags hoff0 hcont

theorem step_sys_mmap_anon_rw_zero_at_in_ctx (g : VaGranularity) {onExit : ProcessOutcome → Prop}
    {pc : BitVec 64} {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hlen_pos : 0 < rb.x1.toNat)
    (hsize_slot : Arm64.pageAlignUp rb.x1.toNat ≤ g.slotBytes)
    (hprot : rb.x2 = MMAP_PROT_RW)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON ∨ rb.x3 = MMAP_FLAGS_PRIVATE_ANON_STACK)
    (hoff0 : rb.x5 = 0#64)
    (hcont : ∀ base : BitVec 64,
      MMAP_MIN_ADDR ≤ base.toNat →
      base.toNat % PAGE_SIZE = 0 →
      base.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := base } ∗
         ptsTo base .full (List.replicate (Arm64.pageAlignUp rb.x1.toNat) 0#8) ∗
         anonRange base (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ physMem (Arm64.pageAlignUp rb.x1.toNat) ∗ vaSlotsAt g 2 ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ physMem (Arm64.pageAlignUp rb.x1.toNat) ∗ vaSlotsAt g 2 ∗ R) =
      (ctx ∗ (regsOwn rb ∗ physMem (Arm64.pageAlignUp rb.x1.toNat) ∗ vaSlotsAt g 2) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_mmap_anon_rw_zero_at g halign hnr hlen_pos hsize_slot hprot hflags hoff0) ?_
  refine exists_in_ctx fun base => ?_
  refine pure_in_ctx fun ⟨hmin, hpg, hlim⟩ => ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := base } ∗
        ptsTo base .full (List.replicate (Arm64.pageAlignUp rb.x1.toNat) 0#8) ∗
        anonRange base (Arm64.pageAlignUp rb.x1.toNat)) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := base } ∗
        ptsTo base .full (List.replicate (Arm64.pageAlignUp rb.x1.toNat) 0#8) ∗
        anonRange base (Arm64.pageAlignUp rb.x1.toNat) ∗ R) by ac_rfl]
  exact hcont base hmin hpg hlim

theorem step_sys_mmap_anon_rw_zero_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hlen_pos : 0 < rb.x1.toNat)
    (hsize36 : Arm64.pageAlignUp rb.x1.toNat ≤ 2 ^ 36)
    (hprot : rb.x2 = MMAP_PROT_RW)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON ∨ rb.x3 = MMAP_FLAGS_PRIVATE_ANON_STACK)
    (hoff0 : rb.x5 = 0#64)
    (hcont : ∀ base : BitVec 64,
      MMAP_MIN_ADDR ≤ base.toNat →
      base.toNat % PAGE_SIZE = 0 →
      base.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := base } ∗
         ptsTo base .full (List.replicate (Arm64.pageAlignUp rb.x1.toNat) 0#8) ∗
         anonRange base (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ physMem (Arm64.pageAlignUp rb.x1.toNat) ∗ vaSlots 2 ∗ R) post := by
  simpa only [vaSlotsAt_gib64] using
    step_sys_mmap_anon_rw_zero_at_in_ctx .gib64 hcode halign hnr hlen_pos hsize36 hprot hflags hoff0 hcont

theorem step_sys_mmap_anon_rw_gib2_triple_in_ctx {onExit : ProcessOutcome → Prop}
    {pc : BitVec 64} {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {k : Nat} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hlen_pos : 0 < rb.x1.toNat)
    (hsize : Arm64.pageAlignUp rb.x1.toNat ≤ 3 * VaGranularity.gib2.slotBytes)
    (hprot : rb.x2 = MMAP_PROT_RW)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON ∨ rb.x3 = MMAP_FLAGS_PRIVATE_ANON_STACK)
    (hoff0 : rb.x5 = 0#64)
    (hcont : ∀ base : BitVec 64,
      MMAP_MIN_ADDR ≤ base.toNat →
      base.toNat % PAGE_SIZE = 0 →
      base.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := base } ∗
         ptsToUninit base (Arm64.pageAlignUp rb.x1.toNat) ∗
         anonRange base (Arm64.pageAlignUp rb.x1.toNat) ∗
         vaSlotsAt .gib2 k ∗ R) post)
    (hk : 87380 ≤ k + 4 := by omega) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ physMem (Arm64.pageAlignUp rb.x1.toNat) ∗
       vaSlotsAt .gib2 (k + 4) ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ physMem (Arm64.pageAlignUp rb.x1.toNat) ∗
        vaSlotsAt .gib2 (k + 4) ∗ R) =
      (ctx ∗ (regsOwn rb ∗ physMem (Arm64.pageAlignUp rb.x1.toNat) ∗
        vaSlotsAt .gib2 (k + 4)) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_mmap_anon_rw_gib2_triple halign hnr hlen_pos hsize hprot hflags hoff0 hk) ?_
  refine exists_in_ctx fun base => ?_
  refine pure_in_ctx fun ⟨hmin, hpg, hlim⟩ => ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := base } ∗
        ptsToUninit base (Arm64.pageAlignUp rb.x1.toNat) ∗
        anonRange base (Arm64.pageAlignUp rb.x1.toNat) ∗
        vaSlotsAt .gib2 k) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := base } ∗
        ptsToUninit base (Arm64.pageAlignUp rb.x1.toNat) ∗
        anonRange base (Arm64.pageAlignUp rb.x1.toNat) ∗
        vaSlotsAt .gib2 k ∗ R) by ac_rfl]
  exact hcont base hmin hpg hlim

theorem step_sys_mmap_anon_rw_zero_gib2_triple_in_ctx {onExit : ProcessOutcome → Prop}
    {pc : BitVec 64} {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {k : Nat} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hlen_pos : 0 < rb.x1.toNat)
    (hsize : Arm64.pageAlignUp rb.x1.toNat ≤ 3 * VaGranularity.gib2.slotBytes)
    (hprot : rb.x2 = MMAP_PROT_RW)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON ∨ rb.x3 = MMAP_FLAGS_PRIVATE_ANON_STACK)
    (hoff0 : rb.x5 = 0#64)
    (hcont : ∀ base : BitVec 64,
      MMAP_MIN_ADDR ≤ base.toNat →
      base.toNat % PAGE_SIZE = 0 →
      base.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := base } ∗
         ptsTo base .full (List.replicate (Arm64.pageAlignUp rb.x1.toNat) 0#8) ∗
         anonRange base (Arm64.pageAlignUp rb.x1.toNat) ∗
         vaSlotsAt .gib2 k ∗ R) post)
    (hk : 87380 ≤ k + 4 := by omega) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ physMem (Arm64.pageAlignUp rb.x1.toNat) ∗
       vaSlotsAt .gib2 (k + 4) ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ physMem (Arm64.pageAlignUp rb.x1.toNat) ∗
        vaSlotsAt .gib2 (k + 4) ∗ R) =
      (ctx ∗ (regsOwn rb ∗ physMem (Arm64.pageAlignUp rb.x1.toNat) ∗
        vaSlotsAt .gib2 (k + 4)) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_mmap_anon_rw_zero_gib2_triple halign hnr hlen_pos hsize hprot hflags hoff0 hk) ?_
  refine exists_in_ctx fun base => ?_
  refine pure_in_ctx fun ⟨hmin, hpg, hlim⟩ => ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := base } ∗
        ptsTo base .full (List.replicate (Arm64.pageAlignUp rb.x1.toNat) 0#8) ∗
        anonRange base (Arm64.pageAlignUp rb.x1.toNat) ∗
        vaSlotsAt .gib2 k) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := base } ∗
        ptsTo base .full (List.replicate (Arm64.pageAlignUp rb.x1.toNat) 0#8) ∗
        anonRange base (Arm64.pageAlignUp rb.x1.toNat) ∗
        vaSlotsAt .gib2 k ∗ R) by ac_rfl]
  exact hcont base hmin hpg hlim

theorem step_sys_mmap_anon_rw_vma_max_at_in_ctx (g : VaGranularity) {onExit : ProcessOutcome → Prop}
    {pc : BitVec 64} {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hlen_pos : 0 < rb.x1.toNat)
    (hsize_max : Arm64.pageAlignUp rb.x1.toNat ≤ g.maxVmaBytes)
    (hprot : rb.x2 = MMAP_PROT_RW)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON ∨ rb.x3 = MMAP_FLAGS_PRIVATE_ANON_STACK)
    (hoff0 : rb.x5 = 0#64)
    (hcont : ∀ base : BitVec 64,
      MMAP_MIN_ADDR ≤ base.toNat →
      base.toNat % PAGE_SIZE = 0 →
      base.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := base } ∗
         ptsToUninit base (Arm64.pageAlignUp rb.x1.toNat) ∗
         anonRange base (Arm64.pageAlignUp rb.x1.toNat) ∗
         vmaTokenAt g base (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ physMem (Arm64.pageAlignUp rb.x1.toNat) ∗ vaSlotsAt g 2 ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ physMem (Arm64.pageAlignUp rb.x1.toNat) ∗ vaSlotsAt g 2 ∗ R) =
      (ctx ∗ (regsOwn rb ∗ physMem (Arm64.pageAlignUp rb.x1.toNat) ∗ vaSlotsAt g 2) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_mmap_anon_rw_vma_max_at g halign hnr hlen_pos hsize_max hprot hflags hoff0) ?_
  refine exists_in_ctx fun base => ?_
  refine pure_in_ctx fun ⟨hmin, hpg, hlim⟩ => ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := base } ∗
        ptsToUninit base (Arm64.pageAlignUp rb.x1.toNat) ∗
        anonRange base (Arm64.pageAlignUp rb.x1.toNat) ∗
        vmaTokenAt g base (Arm64.pageAlignUp rb.x1.toNat)) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := base } ∗
        ptsToUninit base (Arm64.pageAlignUp rb.x1.toNat) ∗
        anonRange base (Arm64.pageAlignUp rb.x1.toNat) ∗
        vmaTokenAt g base (Arm64.pageAlignUp rb.x1.toNat) ∗ R) by ac_rfl]
  exact hcont base hmin hpg hlim

theorem step_sys_mmap_anon_rw_vma_at_in_ctx (g : VaGranularity) {onExit : ProcessOutcome → Prop}
    {pc : BitVec 64} {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hlen_pos : 0 < rb.x1.toNat)
    (hsize_slot : Arm64.pageAlignUp rb.x1.toNat ≤ g.slotBytes)
    (hprot : rb.x2 = MMAP_PROT_RW)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON ∨ rb.x3 = MMAP_FLAGS_PRIVATE_ANON_STACK)
    (hoff0 : rb.x5 = 0#64)
    (hcont : ∀ base : BitVec 64,
      MMAP_MIN_ADDR ≤ base.toNat →
      base.toNat % PAGE_SIZE = 0 →
      base.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := base } ∗
         ptsToUninit base (Arm64.pageAlignUp rb.x1.toNat) ∗
         anonRange base (Arm64.pageAlignUp rb.x1.toNat) ∗
         vmaTokenAt g base (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ physMem (Arm64.pageAlignUp rb.x1.toNat) ∗ vaSlotsAt g 2 ∗ R) post :=
  step_sys_mmap_anon_rw_vma_max_at_in_ctx g hcode halign hnr hlen_pos
    (Nat.le_trans hsize_slot g.slotBytes_le_maxVmaBytes) hprot hflags hoff0 hcont

theorem step_sys_mmap_anon_rw_vma_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hlen_pos : 0 < rb.x1.toNat)
    (hsize36 : Arm64.pageAlignUp rb.x1.toNat ≤ 2 ^ 36)
    (hprot : rb.x2 = MMAP_PROT_RW)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON ∨ rb.x3 = MMAP_FLAGS_PRIVATE_ANON_STACK)
    (hoff0 : rb.x5 = 0#64)
    (hcont : ∀ base : BitVec 64,
      MMAP_MIN_ADDR ≤ base.toNat →
      base.toNat % PAGE_SIZE = 0 →
      base.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := base } ∗
         ptsToUninit base (Arm64.pageAlignUp rb.x1.toNat) ∗
         anonRange base (Arm64.pageAlignUp rb.x1.toNat) ∗
         vmaToken base (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ physMem (Arm64.pageAlignUp rb.x1.toNat) ∗ vaSlots 2 ∗ R) post := by
  rw [← vaSlotsAt_gib64]
  exact step_sys_mmap_anon_rw_vma_at_in_ctx .gib64 hcode halign hnr hlen_pos hsize36 hprot hflags hoff0
    fun base hmin hpg hlim => by simpa only [vmaTokenAt_gib64] using hcont base hmin hpg hlim

theorem step_sys_mmap_anon_rw_zero_vma_max_at_in_ctx (g : VaGranularity) {onExit : ProcessOutcome → Prop}
    {pc : BitVec 64} {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hlen_pos : 0 < rb.x1.toNat)
    (hsize_max : Arm64.pageAlignUp rb.x1.toNat ≤ g.maxVmaBytes)
    (hprot : rb.x2 = MMAP_PROT_RW)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON ∨ rb.x3 = MMAP_FLAGS_PRIVATE_ANON_STACK)
    (hoff0 : rb.x5 = 0#64)
    (hcont : ∀ base : BitVec 64,
      MMAP_MIN_ADDR ≤ base.toNat →
      base.toNat % PAGE_SIZE = 0 →
      base.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := base } ∗
         ptsTo base .full (List.replicate (Arm64.pageAlignUp rb.x1.toNat) 0#8) ∗
         anonRange base (Arm64.pageAlignUp rb.x1.toNat) ∗
         vmaTokenAt g base (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ physMem (Arm64.pageAlignUp rb.x1.toNat) ∗ vaSlotsAt g 2 ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ physMem (Arm64.pageAlignUp rb.x1.toNat) ∗ vaSlotsAt g 2 ∗ R) =
      (ctx ∗ (regsOwn rb ∗ physMem (Arm64.pageAlignUp rb.x1.toNat) ∗ vaSlotsAt g 2) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_mmap_anon_rw_zero_vma_max_at g halign hnr hlen_pos hsize_max hprot hflags hoff0) ?_
  refine exists_in_ctx fun base => ?_
  refine pure_in_ctx fun ⟨hmin, hpg, hlim⟩ => ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := base } ∗
        ptsTo base .full (List.replicate (Arm64.pageAlignUp rb.x1.toNat) 0#8) ∗
        anonRange base (Arm64.pageAlignUp rb.x1.toNat) ∗
        vmaTokenAt g base (Arm64.pageAlignUp rb.x1.toNat)) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := base } ∗
        ptsTo base .full (List.replicate (Arm64.pageAlignUp rb.x1.toNat) 0#8) ∗
        anonRange base (Arm64.pageAlignUp rb.x1.toNat) ∗
        vmaTokenAt g base (Arm64.pageAlignUp rb.x1.toNat) ∗ R) by ac_rfl]
  exact hcont base hmin hpg hlim

theorem step_sys_mmap_anon_rw_zero_vma_at_in_ctx (g : VaGranularity) {onExit : ProcessOutcome → Prop}
    {pc : BitVec 64} {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hlen_pos : 0 < rb.x1.toNat)
    (hsize_slot : Arm64.pageAlignUp rb.x1.toNat ≤ g.slotBytes)
    (hprot : rb.x2 = MMAP_PROT_RW)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON ∨ rb.x3 = MMAP_FLAGS_PRIVATE_ANON_STACK)
    (hoff0 : rb.x5 = 0#64)
    (hcont : ∀ base : BitVec 64,
      MMAP_MIN_ADDR ≤ base.toNat →
      base.toNat % PAGE_SIZE = 0 →
      base.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := base } ∗
         ptsTo base .full (List.replicate (Arm64.pageAlignUp rb.x1.toNat) 0#8) ∗
         anonRange base (Arm64.pageAlignUp rb.x1.toNat) ∗
         vmaTokenAt g base (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ physMem (Arm64.pageAlignUp rb.x1.toNat) ∗ vaSlotsAt g 2 ∗ R) post :=
  step_sys_mmap_anon_rw_zero_vma_max_at_in_ctx g hcode halign hnr hlen_pos
    (Nat.le_trans hsize_slot g.slotBytes_le_maxVmaBytes) hprot hflags hoff0 hcont

theorem step_sys_mmap_anon_rw_zero_vma_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hlen_pos : 0 < rb.x1.toNat)
    (hsize36 : Arm64.pageAlignUp rb.x1.toNat ≤ 2 ^ 36)
    (hprot : rb.x2 = MMAP_PROT_RW)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON ∨ rb.x3 = MMAP_FLAGS_PRIVATE_ANON_STACK)
    (hoff0 : rb.x5 = 0#64)
    (hcont : ∀ base : BitVec 64,
      MMAP_MIN_ADDR ≤ base.toNat →
      base.toNat % PAGE_SIZE = 0 →
      base.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := base } ∗
         ptsTo base .full (List.replicate (Arm64.pageAlignUp rb.x1.toNat) 0#8) ∗
         anonRange base (Arm64.pageAlignUp rb.x1.toNat) ∗
         vmaToken base (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ physMem (Arm64.pageAlignUp rb.x1.toNat) ∗ vaSlots 2 ∗ R) post := by
  rw [← vaSlotsAt_gib64]
  exact step_sys_mmap_anon_rw_zero_vma_at_in_ctx .gib64 hcode halign hnr hlen_pos hsize36 hprot hflags hoff0
    fun base hmin hpg hlim => by simpa only [vmaTokenAt_gib64] using hcont base hmin hpg hlim

theorem step_sys_mmap_fixed_protNone_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx P R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {refund : Nat} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hprot : rb.x2 = MMAP_PROT_NONE)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON_FIXED)
    (hoff0 : rb.x5 = 0#64)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hmin : MMAP_MIN_ADDR ≤ rb.x0.toNat)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hreg : MunmapRegion P rb.x0 (Arm64.pageAlignUp rb.x1.toNat) refund)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := rb.x0 } ∗
       protNoneRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
       anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ physMem refund ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ P ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ P ∗ R) = (ctx ∗ (regsOwn rb ∗ P) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_mmap_fixed_protNone halign hnr hprot hflags hoff0 hpg hmin hlen_pos hlim hreg) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := rb.x0 } ∗
        protNoneRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
        anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ physMem refund) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := rb.x0 } ∗
        protNoneRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
        anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ physMem refund ∗ R) by ac_rfl]
  exact hcont

theorem step_sys_mmap_fixed_rw_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx P R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {refund : Nat} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hprot : rb.x2 = MMAP_PROT_RW)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON_FIXED)
    (hoff0 : rb.x5 = 0#64)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hmin : MMAP_MIN_ADDR ≤ rb.x0.toNat)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hreg : MunmapRegion P rb.x0 (Arm64.pageAlignUp rb.x1.toNat) refund)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := rb.x0 } ∗
       ptsToUninit rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
       anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ P ∗ physMem (Arm64.pageAlignUp rb.x1.toNat - refund) ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ P ∗ physMem (Arm64.pageAlignUp rb.x1.toNat - refund) ∗ R) =
      (ctx ∗ (regsOwn rb ∗ P ∗ physMem (Arm64.pageAlignUp rb.x1.toNat - refund)) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_mmap_fixed_rw halign hnr hprot hflags hoff0 hpg hmin hlen_pos hlim hreg) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := rb.x0 } ∗
        ptsToUninit rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
        anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat)) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := rb.x0 } ∗
        ptsToUninit rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
        anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) by ac_rfl]
  exact hcont

/-! ## 6. `SYS_mprotect` (`226`) -/

theorem step_sys_mprotect_zero_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MPROTECT)
    (hprot : rb.x2 = MMAP_PROT_NONE ∨ rb.x2 = MMAP_PROT_RW)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen0 : rb.x1 = 0#64)
    (hlim : rb.x0.toNat ≤ USER_VA_LIMIT)
    (hcont : Reaches onExit (pc + 4#64) (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ R) post :=
  step_code_in_ctx hcode (step_sys_mprotect_zero halign hnr hprot hpg hlen0 hlim) hcont

theorem step_sys_mprotect_uninit_to_protNone_in_ctx {onExit : ProcessOutcome → Prop}
    {pc : BitVec 64} {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MPROTECT)
    (hprot : rb.x2 = MMAP_PROT_NONE)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
       protNoneRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ ptsToUninit rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ ptsToUninit rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) =
      (ctx ∗ (regsOwn rb ∗ ptsToUninit rb.x0 (Arm64.pageAlignUp rb.x1.toNat)) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_mprotect_uninit_to_protNone halign hnr hprot hpg hlen_pos hlim) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗
        protNoneRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat)) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
        protNoneRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) by ac_rfl]
  exact hcont

theorem step_sys_mprotect_ptsTo_to_protNone_in_ctx {onExit : ProcessOutcome → Prop}
    {pc : BitVec 64} {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {bs : List (BitVec 8)} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MPROTECT)
    (hprot : rb.x2 = MMAP_PROT_NONE)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hbs_len : bs.length = Arm64.pageAlignUp rb.x1.toNat)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
       protNoneRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsTo rb.x0 .full bs ∗ R) post := by
  refine bupd_left ?_
    (step_sys_mprotect_uninit_to_protNone_in_ctx hcode halign hnr hprot hpg hlen_pos hlim hcont)
  rw [← hbs_len]
  have h1 : (ptsTo rb.x0 .full bs ∗ R) ⊢ |==> (ptsToUninit rb.x0 bs.length ∗ R) :=
    Entails.trans (sepConj_mono_left R (ptsTo_uninit_of_full rb.x0 bs))
      (bupd_frame_r (ptsToUninit rb.x0 bs.length) R)
  have h2 : (regsOwn rb ∗ ptsTo rb.x0 .full bs ∗ R) ⊢
      |==> (regsOwn rb ∗ ptsToUninit rb.x0 bs.length ∗ R) :=
    Entails.trans (sepConj_mono_right (regsOwn rb) h1) (bupd_frame_l (regsOwn rb) _)
  exact Entails.trans (sepConj_mono_right ctx h2) (bupd_frame_l ctx _)

theorem step_sys_mprotect_protNone_to_uninit_in_ctx {onExit : ProcessOutcome → Prop}
    {pc : BitVec 64} {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MPROTECT)
    (hprot : rb.x2 = MMAP_PROT_RW)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
       ptsToUninit rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ protNoneRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
       physMem (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ protNoneRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
        physMem (Arm64.pageAlignUp rb.x1.toNat) ∗ R) =
      (ctx ∗ (regsOwn rb ∗ protNoneRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
        physMem (Arm64.pageAlignUp rb.x1.toNat)) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_mprotect_protNone_to_uninit halign hnr hprot hpg hlen_pos hlim) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗
        ptsToUninit rb.x0 (Arm64.pageAlignUp rb.x1.toNat)) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
        ptsToUninit rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) by ac_rfl]
  exact hcont

theorem step_sys_mprotect_uninit_to_uninit_in_ctx {onExit : ProcessOutcome → Prop}
    {pc : BitVec 64} {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MPROTECT)
    (hprot : rb.x2 = MMAP_PROT_RW)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
       ptsToUninit rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ ptsToUninit rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ ptsToUninit rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) =
      (ctx ∗ (regsOwn rb ∗ ptsToUninit rb.x0 (Arm64.pageAlignUp rb.x1.toNat)) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_mprotect_uninit_to_uninit halign hnr hprot hpg hlen_pos hlim) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗
        ptsToUninit rb.x0 (Arm64.pageAlignUp rb.x1.toNat)) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
        ptsToUninit rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) by ac_rfl]
  exact hcont

/-- `SYS_mprotect` (`226`) with `PROT_READ | PROT_EXEC` (`0x5`) on a persistent `codeAt rb.x0 bs`
    range (`bs.length = Arm64.pageAlignUp rb.x1.toNat`) inside `ctx`: returns `0` without modifying
    memory or consuming `physMem` (handles both `rb.x1 = 0` and `0 < rb.x1.toNat`). -/
theorem step_sys_mprotect_rx_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {bs : List (BitVec 8)} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (hrx : ctx ⊢ codeAt rb.x0 bs)
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MPROTECT)
    (hprot : rb.x2 = MMAP_PROT_RX)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hbs_len : bs.length = Arm64.pageAlignUp rb.x1.toNat)
    (hcont : Reaches onExit (pc + 4#64) (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ R) post := by
  have hpre : (ctx ∗ regsOwn rb ∗ R) =
      (ctx ∗ (regsOwn rb ∗ codeAt rb.x0 bs) ∗ R) := by
    conv => lhs; rw [extract_pers_eq hrx]
    ac_rfl
  rw [hpre]
  refine step_code_in_ctx hcode
    (step_sys_mprotect_rx halign hnr hprot hpg hlim hbs_len) ?_
  have hpost : (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗ codeAt rb.x0 bs) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ R) := by
    conv => rhs; rw [extract_pers_eq hrx]
    ac_rfl
  rw [hpost]
  exact hcont

/-! ## 7. `SYS_munmap` (`215`) -/

theorem step_sys_munmap_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx P R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {refund : Nat} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MUNMAP)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hreg : MunmapRegion P rb.x0 (Arm64.pageAlignUp rb.x1.toNat) refund)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ physMem refund ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ P ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ P ∗ R) = (ctx ∗ (regsOwn rb ∗ P) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode (step_sys_munmap halign hnr hpg hlen_pos hlim hreg) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗ physMem refund) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ physMem refund ∗ R) by ac_rfl]
  exact hcont

theorem step_sys_munmap_vma_at_in_ctx (g : VaGranularity) {onExit : ProcessOutcome → Prop}
    {pc : BitVec 64} {ctx P R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {refund : Nat} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MUNMAP)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hreg : MunmapRegion P rb.x0 (Arm64.pageAlignUp rb.x1.toNat) refund)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ physMem refund ∗ vaSlotsAt g 2 ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ P ∗ vmaTokenAt g rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ P ∗ vmaTokenAt g rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) =
      (ctx ∗ (regsOwn rb ∗ P ∗ vmaTokenAt g rb.x0 (Arm64.pageAlignUp rb.x1.toNat)) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode (step_sys_munmap_vma_at g halign hnr hpg hlen_pos hlim hreg) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗ physMem refund ∗ vaSlotsAt g 2) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ physMem refund ∗ vaSlotsAt g 2 ∗ R) by ac_rfl]
  exact hcont

theorem step_sys_munmap_vma_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx P R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {refund : Nat} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MUNMAP)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hreg : MunmapRegion P rb.x0 (Arm64.pageAlignUp rb.x1.toNat) refund)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ physMem refund ∗ vaSlots 2 ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ P ∗ vmaToken rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post := by
  rw [← vmaTokenAt_gib64]
  exact step_sys_munmap_vma_at_in_ctx .gib64 hcode halign hnr hpg hlen_pos hlim hreg
    (by simpa only [vaSlotsAt_gib64] using hcont)

/-! ## 8. `SYS_mremap` (`216`, `MREMAP_MAYMOVE`) -/

theorem step_sys_mremap_maymove_at_in_ctx (g : VaGranularity) {onExit : ProcessOutcome → Prop}
    {pc : BitVec 64} {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {bs : List (BitVec 8)} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MREMAP)
    (hflags : rb.x3 = MREMAP_MAYMOVE)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hold_pos : 0 < rb.x1.toNat)
    (hnew_pos : 0 < rb.x2.toNat)
    (hgrow : Arm64.pageAlignUp rb.x1.toNat ≤ Arm64.pageAlignUp rb.x2.toNat)
    (hnew_slot : Arm64.pageAlignUp rb.x2.toNat ≤ g.slotBytes)
    (hold_lim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hbs_le : bs.length ≤ Arm64.pageAlignUp rb.x1.toNat)
    (hcont_ok : ∀ newBase : BitVec 64,
      MMAP_MIN_ADDR ≤ newBase.toNat →
      newBase.toNat % PAGE_SIZE = 0 →
      newBase.toNat + Arm64.pageAlignUp rb.x2.toNat ≤ USER_VA_LIMIT →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := newBase } ∗
         ptsTo newBase .full bs ∗
         ptsToUninit (newBase + BitVec.ofNat 64 bs.length) (Arm64.pageAlignUp rb.x2.toNat - bs.length) ∗
         anonRange newBase (Arm64.pageAlignUp rb.x2.toNat) ∗ R) post)
    (hcont_fail : ∀ errRet : BitVec 64,
      errRet = -ENOMEM ∨ errRet = EFAULT_RET →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := errRet } ∗
         ptsTo rb.x0 .full bs ∗
         ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (Arm64.pageAlignUp rb.x1.toNat - bs.length) ∗
         anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
         physMem (Arm64.pageAlignUp rb.x2.toNat - Arm64.pageAlignUp rb.x1.toNat) ∗
         vaSlotsAt g 2 ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ ptsTo rb.x0 .full bs ∗
       ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (Arm64.pageAlignUp rb.x1.toNat - bs.length) ∗
       anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
       physMem (Arm64.pageAlignUp rb.x2.toNat - Arm64.pageAlignUp rb.x1.toNat) ∗
       vaSlotsAt g 2 ∗ R) post := by
  let oldAligned := Arm64.pageAlignUp rb.x1.toNat
  let newAligned := Arm64.pageAlignUp rb.x2.toNat
  change Reaches onExit pc
    (ctx ∗ regsOwn rb ∗ ptsTo rb.x0 .full bs ∗
     ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ∗
     anonRange rb.x0 oldAligned ∗ physMem (newAligned - oldAligned) ∗ vaSlotsAt g 2 ∗ R) post
  rw [show (ctx ∗ regsOwn rb ∗ ptsTo rb.x0 .full bs ∗
        ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ∗
        anonRange rb.x0 oldAligned ∗ physMem (newAligned - oldAligned) ∗ vaSlotsAt g 2 ∗ R) =
      (ctx ∗ (regsOwn rb ∗ ptsTo rb.x0 .full bs ∗
        ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ∗
        anonRange rb.x0 oldAligned ∗ physMem (newAligned - oldAligned) ∗ vaSlotsAt g 2) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_mremap_maymove_at g halign hnr hflags hpg hold_pos hnew_pos hgrow hnew_slot hold_lim hbs_le) ?_
  refine or_in_ctx ?_ ?_
  · refine exists_in_ctx fun newBase => ?_
    refine pure_in_ctx fun ⟨hmin, hpg_new, hlim_new⟩ => ?_
    rw [show (ctx ∗ (regsOwn { rb with x0 := newBase } ∗ ptsTo newBase .full bs ∗
          ptsToUninit (newBase + BitVec.ofNat 64 bs.length) (newAligned - bs.length) ∗
          anonRange newBase newAligned) ∗ R) =
        (ctx ∗ regsOwn { rb with x0 := newBase } ∗ ptsTo newBase .full bs ∗
          ptsToUninit (newBase + BitVec.ofNat 64 bs.length) (newAligned - bs.length) ∗
          anonRange newBase newAligned ∗ R) by ac_rfl]
    exact hcont_ok newBase hmin hpg_new hlim_new
  · refine exists_in_ctx fun errRet => ?_
    refine pure_in_ctx fun herr => ?_
    rw [show (ctx ∗ (regsOwn { rb with x0 := errRet } ∗ ptsTo rb.x0 .full bs ∗
          ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ∗
          anonRange rb.x0 oldAligned ∗ physMem (newAligned - oldAligned) ∗ vaSlotsAt g 2) ∗ R) =
        (ctx ∗ regsOwn { rb with x0 := errRet } ∗ ptsTo rb.x0 .full bs ∗
          ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ∗
          anonRange rb.x0 oldAligned ∗ physMem (newAligned - oldAligned) ∗ vaSlotsAt g 2 ∗ R) by ac_rfl]
    exact hcont_fail errRet herr

theorem step_sys_mremap_maymove_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {bs : List (BitVec 8)} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MREMAP)
    (hflags : rb.x3 = MREMAP_MAYMOVE)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hold_pos : 0 < rb.x1.toNat)
    (hnew_pos : 0 < rb.x2.toNat)
    (hgrow : Arm64.pageAlignUp rb.x1.toNat ≤ Arm64.pageAlignUp rb.x2.toNat)
    (hnew36 : Arm64.pageAlignUp rb.x2.toNat ≤ 2 ^ 36)
    (hold_lim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hbs_le : bs.length ≤ Arm64.pageAlignUp rb.x1.toNat)
    (hcont_ok : ∀ newBase : BitVec 64,
      MMAP_MIN_ADDR ≤ newBase.toNat →
      newBase.toNat % PAGE_SIZE = 0 →
      newBase.toNat + Arm64.pageAlignUp rb.x2.toNat ≤ USER_VA_LIMIT →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := newBase } ∗
         ptsTo newBase .full bs ∗
         ptsToUninit (newBase + BitVec.ofNat 64 bs.length) (Arm64.pageAlignUp rb.x2.toNat - bs.length) ∗
         anonRange newBase (Arm64.pageAlignUp rb.x2.toNat) ∗ R) post)
    (hcont_fail : ∀ errRet : BitVec 64,
      errRet = -ENOMEM ∨ errRet = EFAULT_RET →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := errRet } ∗
         ptsTo rb.x0 .full bs ∗
         ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (Arm64.pageAlignUp rb.x1.toNat - bs.length) ∗
         anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
         physMem (Arm64.pageAlignUp rb.x2.toNat - Arm64.pageAlignUp rb.x1.toNat) ∗
         vaSlots 2 ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ ptsTo rb.x0 .full bs ∗
       ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (Arm64.pageAlignUp rb.x1.toNat - bs.length) ∗
       anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
       physMem (Arm64.pageAlignUp rb.x2.toNat - Arm64.pageAlignUp rb.x1.toNat) ∗
       vaSlots 2 ∗ R) post := by
  rw [← vaSlotsAt_gib64]
  exact step_sys_mremap_maymove_at_in_ctx .gib64 hcode halign hnr hflags hpg hold_pos hnew_pos hgrow
    hnew36 hold_lim hbs_le hcont_ok
    (fun errRet herr => by simpa only [vaSlotsAt_gib64] using hcont_fail errRet herr)

theorem step_sys_mremap_maymove_vma_max_at_in_ctx (g : VaGranularity) {onExit : ProcessOutcome → Prop}
    {pc : BitVec 64} {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {bs : List (BitVec 8)} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MREMAP)
    (hflags : rb.x3 = MREMAP_MAYMOVE)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hold_pos : 0 < rb.x1.toNat)
    (hnew_pos : 0 < rb.x2.toNat)
    (hgrow : Arm64.pageAlignUp rb.x1.toNat ≤ Arm64.pageAlignUp rb.x2.toNat)
    (hnew_max : Arm64.pageAlignUp rb.x2.toNat ≤ g.maxVmaBytes)
    (hold_lim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hbs_le : bs.length ≤ Arm64.pageAlignUp rb.x1.toNat)
    (hcont_ok : ∀ newBase : BitVec 64,
      MMAP_MIN_ADDR ≤ newBase.toNat →
      newBase.toNat % PAGE_SIZE = 0 →
      newBase.toNat + Arm64.pageAlignUp rb.x2.toNat ≤ USER_VA_LIMIT →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := newBase } ∗
         ptsTo newBase .full bs ∗
         ptsToUninit (newBase + BitVec.ofNat 64 bs.length) (Arm64.pageAlignUp rb.x2.toNat - bs.length) ∗
         anonRange newBase (Arm64.pageAlignUp rb.x2.toNat) ∗
         vmaTokenAt g newBase (Arm64.pageAlignUp rb.x2.toNat) ∗
         vaSlotsAt g 2 ∗ R) post)
    (hcont_fail : ∀ errRet : BitVec 64,
      errRet = -ENOMEM ∨ errRet = EFAULT_RET →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := errRet } ∗
         ptsTo rb.x0 .full bs ∗
         ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (Arm64.pageAlignUp rb.x1.toNat - bs.length) ∗
         anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
         vmaTokenAt g rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
         physMem (Arm64.pageAlignUp rb.x2.toNat - Arm64.pageAlignUp rb.x1.toNat) ∗
         vaSlotsAt g 2 ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ ptsTo rb.x0 .full bs ∗
       ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (Arm64.pageAlignUp rb.x1.toNat - bs.length) ∗
       anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
       vmaTokenAt g rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
       physMem (Arm64.pageAlignUp rb.x2.toNat - Arm64.pageAlignUp rb.x1.toNat) ∗
       vaSlotsAt g 2 ∗ R) post := by
  let oldAligned := Arm64.pageAlignUp rb.x1.toNat
  let newAligned := Arm64.pageAlignUp rb.x2.toNat
  change Reaches onExit pc
    (ctx ∗ regsOwn rb ∗ ptsTo rb.x0 .full bs ∗
     ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ∗
     anonRange rb.x0 oldAligned ∗ vmaTokenAt g rb.x0 oldAligned ∗
     physMem (newAligned - oldAligned) ∗ vaSlotsAt g 2 ∗ R) post
  rw [show (ctx ∗ regsOwn rb ∗ ptsTo rb.x0 .full bs ∗
        ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ∗
        anonRange rb.x0 oldAligned ∗ vmaTokenAt g rb.x0 oldAligned ∗
        physMem (newAligned - oldAligned) ∗ vaSlotsAt g 2 ∗ R) =
      (ctx ∗ (regsOwn rb ∗ ptsTo rb.x0 .full bs ∗
        ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ∗
        anonRange rb.x0 oldAligned ∗ vmaTokenAt g rb.x0 oldAligned ∗
        physMem (newAligned - oldAligned) ∗ vaSlotsAt g 2) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_mremap_maymove_vma_max_at g halign hnr hflags hpg hold_pos hnew_pos hgrow hnew_max hold_lim hbs_le) ?_
  refine or_in_ctx ?_ ?_
  · refine exists_in_ctx fun newBase => ?_
    refine pure_in_ctx fun ⟨hmin, hpg_new, hlim_new⟩ => ?_
    rw [show (ctx ∗ (regsOwn { rb with x0 := newBase } ∗ ptsTo newBase .full bs ∗
          ptsToUninit (newBase + BitVec.ofNat 64 bs.length) (newAligned - bs.length) ∗
          anonRange newBase newAligned ∗ vmaTokenAt g newBase newAligned ∗ vaSlotsAt g 2) ∗ R) =
        (ctx ∗ regsOwn { rb with x0 := newBase } ∗ ptsTo newBase .full bs ∗
          ptsToUninit (newBase + BitVec.ofNat 64 bs.length) (newAligned - bs.length) ∗
          anonRange newBase newAligned ∗ vmaTokenAt g newBase newAligned ∗ vaSlotsAt g 2 ∗ R) by ac_rfl]
    exact hcont_ok newBase hmin hpg_new hlim_new
  · refine exists_in_ctx fun errRet => ?_
    refine pure_in_ctx fun herr => ?_
    rw [show (ctx ∗ (regsOwn { rb with x0 := errRet } ∗ ptsTo rb.x0 .full bs ∗
          ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ∗
          anonRange rb.x0 oldAligned ∗ vmaTokenAt g rb.x0 oldAligned ∗
          physMem (newAligned - oldAligned) ∗ vaSlotsAt g 2) ∗ R) =
        (ctx ∗ regsOwn { rb with x0 := errRet } ∗ ptsTo rb.x0 .full bs ∗
          ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ∗
          anonRange rb.x0 oldAligned ∗ vmaTokenAt g rb.x0 oldAligned ∗
          physMem (newAligned - oldAligned) ∗ vaSlotsAt g 2 ∗ R) by ac_rfl]
    exact hcont_fail errRet herr

theorem step_sys_mremap_maymove_vma_at_in_ctx (g : VaGranularity) {onExit : ProcessOutcome → Prop}
    {pc : BitVec 64} {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {bs : List (BitVec 8)} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MREMAP)
    (hflags : rb.x3 = MREMAP_MAYMOVE)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hold_pos : 0 < rb.x1.toNat)
    (hnew_pos : 0 < rb.x2.toNat)
    (hgrow : Arm64.pageAlignUp rb.x1.toNat ≤ Arm64.pageAlignUp rb.x2.toNat)
    (hnew_slot : Arm64.pageAlignUp rb.x2.toNat ≤ g.slotBytes)
    (hold_lim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hbs_le : bs.length ≤ Arm64.pageAlignUp rb.x1.toNat)
    (hcont_ok : ∀ newBase : BitVec 64,
      MMAP_MIN_ADDR ≤ newBase.toNat →
      newBase.toNat % PAGE_SIZE = 0 →
      newBase.toNat + Arm64.pageAlignUp rb.x2.toNat ≤ USER_VA_LIMIT →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := newBase } ∗
         ptsTo newBase .full bs ∗
         ptsToUninit (newBase + BitVec.ofNat 64 bs.length) (Arm64.pageAlignUp rb.x2.toNat - bs.length) ∗
         anonRange newBase (Arm64.pageAlignUp rb.x2.toNat) ∗
         vmaTokenAt g newBase (Arm64.pageAlignUp rb.x2.toNat) ∗
         vaSlotsAt g 2 ∗ R) post)
    (hcont_fail : ∀ errRet : BitVec 64,
      errRet = -ENOMEM ∨ errRet = EFAULT_RET →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := errRet } ∗
         ptsTo rb.x0 .full bs ∗
         ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (Arm64.pageAlignUp rb.x1.toNat - bs.length) ∗
         anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
         vmaTokenAt g rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
         physMem (Arm64.pageAlignUp rb.x2.toNat - Arm64.pageAlignUp rb.x1.toNat) ∗
         vaSlotsAt g 2 ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ ptsTo rb.x0 .full bs ∗
       ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (Arm64.pageAlignUp rb.x1.toNat - bs.length) ∗
       anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
       vmaTokenAt g rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
       physMem (Arm64.pageAlignUp rb.x2.toNat - Arm64.pageAlignUp rb.x1.toNat) ∗
       vaSlotsAt g 2 ∗ R) post :=
  step_sys_mremap_maymove_vma_max_at_in_ctx g hcode halign hnr hflags hpg hold_pos hnew_pos hgrow
    (Nat.le_trans hnew_slot g.slotBytes_le_maxVmaBytes) hold_lim hbs_le hcont_ok hcont_fail

theorem step_sys_mremap_maymove_vma_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {bs : List (BitVec 8)} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MREMAP)
    (hflags : rb.x3 = MREMAP_MAYMOVE)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hold_pos : 0 < rb.x1.toNat)
    (hnew_pos : 0 < rb.x2.toNat)
    (hgrow : Arm64.pageAlignUp rb.x1.toNat ≤ Arm64.pageAlignUp rb.x2.toNat)
    (hnew36 : Arm64.pageAlignUp rb.x2.toNat ≤ 2 ^ 36)
    (hold_lim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hbs_le : bs.length ≤ Arm64.pageAlignUp rb.x1.toNat)
    (hcont_ok : ∀ newBase : BitVec 64,
      MMAP_MIN_ADDR ≤ newBase.toNat →
      newBase.toNat % PAGE_SIZE = 0 →
      newBase.toNat + Arm64.pageAlignUp rb.x2.toNat ≤ USER_VA_LIMIT →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := newBase } ∗
         ptsTo newBase .full bs ∗
         ptsToUninit (newBase + BitVec.ofNat 64 bs.length) (Arm64.pageAlignUp rb.x2.toNat - bs.length) ∗
         anonRange newBase (Arm64.pageAlignUp rb.x2.toNat) ∗
         vmaToken newBase (Arm64.pageAlignUp rb.x2.toNat) ∗
         vaSlots 2 ∗ R) post)
    (hcont_fail : ∀ errRet : BitVec 64,
      errRet = -ENOMEM ∨ errRet = EFAULT_RET →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := errRet } ∗
         ptsTo rb.x0 .full bs ∗
         ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (Arm64.pageAlignUp rb.x1.toNat - bs.length) ∗
         anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
         vmaToken rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
         physMem (Arm64.pageAlignUp rb.x2.toNat - Arm64.pageAlignUp rb.x1.toNat) ∗
         vaSlots 2 ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ ptsTo rb.x0 .full bs ∗
       ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (Arm64.pageAlignUp rb.x1.toNat - bs.length) ∗
       anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
       vmaToken rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
       physMem (Arm64.pageAlignUp rb.x2.toNat - Arm64.pageAlignUp rb.x1.toNat) ∗
       vaSlots 2 ∗ R) post := by
  rw [← vmaTokenAt_gib64, ← vaSlotsAt_gib64]
  exact step_sys_mremap_maymove_vma_at_in_ctx .gib64 hcode halign hnr hflags hpg hold_pos hnew_pos hgrow
    hnew36 hold_lim hbs_le
    (fun newBase hmin hpg_new hlim_new => by
      simpa only [vmaTokenAt_gib64, vaSlotsAt_gib64] using hcont_ok newBase hmin hpg_new hlim_new)
    (fun errRet herr => by
      simpa only [vmaTokenAt_gib64, vaSlotsAt_gib64] using hcont_fail errRet herr)

theorem step_sys_mremap_maymove_shrink_vma_at_in_ctx (g : VaGranularity)
    {onExit : ProcessOutcome → Prop} {pc : BitVec 64} {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {bs : List (BitVec 8)} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MREMAP)
    (hflags : rb.x3 = MREMAP_MAYMOVE)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hold_pos : 0 < rb.x1.toNat)
    (hnew_pos : 0 < rb.x2.toNat)
    (hshrink : Arm64.pageAlignUp rb.x2.toNat ≤ Arm64.pageAlignUp rb.x1.toNat)
    (hnew_slot : Arm64.pageAlignUp rb.x2.toNat ≤ g.slotBytes)
    (hold_lim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hbs_le : bs.length ≤ Arm64.pageAlignUp rb.x1.toNat)
    (hcont_ok : ∀ newBase : BitVec 64,
      MMAP_MIN_ADDR ≤ newBase.toNat →
      newBase.toNat % PAGE_SIZE = 0 →
      newBase.toNat + Arm64.pageAlignUp rb.x2.toNat ≤ USER_VA_LIMIT →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := newBase } ∗
         ptsTo newBase .full (bs.take (Arm64.pageAlignUp rb.x2.toNat)) ∗
         ptsToUninit
           (newBase + BitVec.ofNat 64 (bs.take (Arm64.pageAlignUp rb.x2.toNat)).length)
           (Arm64.pageAlignUp rb.x2.toNat - (bs.take (Arm64.pageAlignUp rb.x2.toNat)).length) ∗
         anonRange newBase (Arm64.pageAlignUp rb.x2.toNat) ∗
         vmaTokenAt g newBase (Arm64.pageAlignUp rb.x2.toNat) ∗
         physMem (Arm64.pageAlignUp rb.x1.toNat - Arm64.pageAlignUp rb.x2.toNat) ∗
         vaSlotsAt g 2 ∗ R) post)
    (hcont_fail : ∀ errRet : BitVec 64,
      errRet = -ENOMEM ∨ errRet = EFAULT_RET →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := errRet } ∗
         ptsTo rb.x0 .full bs ∗
         ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (Arm64.pageAlignUp rb.x1.toNat - bs.length) ∗
         anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
         vmaTokenAt g rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
         vaSlotsAt g 2 ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ ptsTo rb.x0 .full bs ∗
       ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (Arm64.pageAlignUp rb.x1.toNat - bs.length) ∗
       anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
       vmaTokenAt g rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
       vaSlotsAt g 2 ∗ R) post := by
  let oldAligned := Arm64.pageAlignUp rb.x1.toNat
  let newAligned := Arm64.pageAlignUp rb.x2.toNat
  change Reaches onExit pc
    (ctx ∗ regsOwn rb ∗ ptsTo rb.x0 .full bs ∗
     ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ∗
     anonRange rb.x0 oldAligned ∗ vmaTokenAt g rb.x0 oldAligned ∗ vaSlotsAt g 2 ∗ R) post
  rw [show (ctx ∗ regsOwn rb ∗ ptsTo rb.x0 .full bs ∗
        ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ∗
        anonRange rb.x0 oldAligned ∗ vmaTokenAt g rb.x0 oldAligned ∗ vaSlotsAt g 2 ∗ R) =
      (ctx ∗ (regsOwn rb ∗ ptsTo rb.x0 .full bs ∗
        ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ∗
        anonRange rb.x0 oldAligned ∗ vmaTokenAt g rb.x0 oldAligned ∗ vaSlotsAt g 2) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_mremap_maymove_shrink_vma_at g halign hnr hflags hpg hold_pos hnew_pos hshrink
      hnew_slot hold_lim hbs_le) ?_
  refine or_in_ctx ?_ ?_
  · refine exists_in_ctx fun newBase => ?_
    refine pure_in_ctx fun ⟨hmin, hpg_new, hlim_new⟩ => ?_
    rw [show (ctx ∗ (regsOwn { rb with x0 := newBase } ∗
          ptsTo newBase .full (bs.take newAligned) ∗
          ptsToUninit (newBase + BitVec.ofNat 64 (bs.take newAligned).length)
            (newAligned - (bs.take newAligned).length) ∗
          anonRange newBase newAligned ∗ vmaTokenAt g newBase newAligned ∗
          physMem (oldAligned - newAligned) ∗ vaSlotsAt g 2) ∗ R) =
        (ctx ∗ regsOwn { rb with x0 := newBase } ∗
          ptsTo newBase .full (bs.take newAligned) ∗
          ptsToUninit (newBase + BitVec.ofNat 64 (bs.take newAligned).length)
            (newAligned - (bs.take newAligned).length) ∗
          anonRange newBase newAligned ∗ vmaTokenAt g newBase newAligned ∗
          physMem (oldAligned - newAligned) ∗ vaSlotsAt g 2 ∗ R) by ac_rfl]
    exact hcont_ok newBase hmin hpg_new hlim_new
  · refine exists_in_ctx fun errRet => ?_
    refine pure_in_ctx fun herr => ?_
    rw [show (ctx ∗ (regsOwn { rb with x0 := errRet } ∗ ptsTo rb.x0 .full bs ∗
          ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ∗
          anonRange rb.x0 oldAligned ∗ vmaTokenAt g rb.x0 oldAligned ∗ vaSlotsAt g 2) ∗ R) =
        (ctx ∗ regsOwn { rb with x0 := errRet } ∗ ptsTo rb.x0 .full bs ∗
          ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ∗
          anonRange rb.x0 oldAligned ∗ vmaTokenAt g rb.x0 oldAligned ∗ vaSlotsAt g 2 ∗ R) by ac_rfl]
    exact hcont_fail errRet herr

theorem step_sys_mremap_maymove_shrink_vma_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {bs : List (BitVec 8)} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MREMAP)
    (hflags : rb.x3 = MREMAP_MAYMOVE)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hold_pos : 0 < rb.x1.toNat)
    (hnew_pos : 0 < rb.x2.toNat)
    (hshrink : Arm64.pageAlignUp rb.x2.toNat ≤ Arm64.pageAlignUp rb.x1.toNat)
    (hnew36 : Arm64.pageAlignUp rb.x2.toNat ≤ 2 ^ 36)
    (hold_lim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hbs_le : bs.length ≤ Arm64.pageAlignUp rb.x1.toNat)
    (hcont_ok : ∀ newBase : BitVec 64,
      MMAP_MIN_ADDR ≤ newBase.toNat →
      newBase.toNat % PAGE_SIZE = 0 →
      newBase.toNat + Arm64.pageAlignUp rb.x2.toNat ≤ USER_VA_LIMIT →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := newBase } ∗
         ptsTo newBase .full (bs.take (Arm64.pageAlignUp rb.x2.toNat)) ∗
         ptsToUninit
           (newBase + BitVec.ofNat 64 (bs.take (Arm64.pageAlignUp rb.x2.toNat)).length)
           (Arm64.pageAlignUp rb.x2.toNat - (bs.take (Arm64.pageAlignUp rb.x2.toNat)).length) ∗
         anonRange newBase (Arm64.pageAlignUp rb.x2.toNat) ∗
         vmaToken newBase (Arm64.pageAlignUp rb.x2.toNat) ∗
         physMem (Arm64.pageAlignUp rb.x1.toNat - Arm64.pageAlignUp rb.x2.toNat) ∗
         vaSlots 2 ∗ R) post)
    (hcont_fail : ∀ errRet : BitVec 64,
      errRet = -ENOMEM ∨ errRet = EFAULT_RET →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := errRet } ∗
         ptsTo rb.x0 .full bs ∗
         ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (Arm64.pageAlignUp rb.x1.toNat - bs.length) ∗
         anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
         vmaToken rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
         vaSlots 2 ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ ptsTo rb.x0 .full bs ∗
       ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (Arm64.pageAlignUp rb.x1.toNat - bs.length) ∗
       anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
       vmaToken rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
       vaSlots 2 ∗ R) post := by
  rw [← vmaTokenAt_gib64, ← vaSlotsAt_gib64]
  exact step_sys_mremap_maymove_shrink_vma_at_in_ctx .gib64 hcode halign hnr hflags hpg hold_pos
    hnew_pos hshrink hnew36 hold_lim hbs_le
    (fun newBase hmin hpg_new hlim_new => by
      simpa only [vmaTokenAt_gib64, vaSlotsAt_gib64] using hcont_ok newBase hmin hpg_new hlim_new)
    (fun errRet herr => by
      simpa only [vmaTokenAt_gib64, vaSlotsAt_gib64] using hcont_fail errRet herr)

/-- `SYS_mremap` (`216`, `flags = 0`) shrinking `[rb.x0, rb.x0 + oldAligned)` in-place
    (`newAligned ≤ oldAligned`, `bs.length ≤ oldAligned`) in persistent code context `ctx`:
    branches into `hcont_ok` (with `bs.take newAligned`, `anonRange rb.x0 newAligned`, and refunded
    `physMem (oldAligned - newAligned)`, requiring `0` `vaSlots` / `vmaToken`) and `hcont_fail`
    (`-ENOMEM` or `EFAULT_RET` with the full original mapping intact). -/
theorem step_sys_mremap_shrink_zero_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {bs : List (BitVec 8)} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MREMAP)
    (hflags : rb.x3 = 0#64)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hold_pos : 0 < rb.x1.toNat)
    (hnew_pos : 0 < rb.x2.toNat)
    (hshrink : Arm64.pageAlignUp rb.x2.toNat ≤ Arm64.pageAlignUp rb.x1.toNat)
    (hold_lim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hbs_le : bs.length ≤ Arm64.pageAlignUp rb.x1.toNat)
    (hcont_ok : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := rb.x0 } ∗
       ptsTo rb.x0 .full (bs.take (Arm64.pageAlignUp rb.x2.toNat)) ∗
       ptsToUninit
         (rb.x0 + BitVec.ofNat 64 (bs.take (Arm64.pageAlignUp rb.x2.toNat)).length)
         (Arm64.pageAlignUp rb.x2.toNat - (bs.take (Arm64.pageAlignUp rb.x2.toNat)).length) ∗
       anonRange rb.x0 (Arm64.pageAlignUp rb.x2.toNat) ∗
       physMem (Arm64.pageAlignUp rb.x1.toNat - Arm64.pageAlignUp rb.x2.toNat) ∗ R) post)
    (hcont_fail : ∀ errRet : BitVec 64,
      errRet = -ENOMEM ∨ errRet = EFAULT_RET →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := errRet } ∗
         ptsTo rb.x0 .full bs ∗
         ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (Arm64.pageAlignUp rb.x1.toNat - bs.length) ∗
         anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ ptsTo rb.x0 .full bs ∗
       ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (Arm64.pageAlignUp rb.x1.toNat - bs.length) ∗
       anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post := by
  let oldAligned := Arm64.pageAlignUp rb.x1.toNat
  let newAligned := Arm64.pageAlignUp rb.x2.toNat
  change Reaches onExit pc
    (ctx ∗ regsOwn rb ∗ ptsTo rb.x0 .full bs ∗
     ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ∗
     anonRange rb.x0 oldAligned ∗ R) post
  rw [show (ctx ∗ regsOwn rb ∗ ptsTo rb.x0 .full bs ∗
        ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ∗
        anonRange rb.x0 oldAligned ∗ R) =
      (ctx ∗ (regsOwn rb ∗ ptsTo rb.x0 .full bs ∗
        ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ∗
        anonRange rb.x0 oldAligned) ∗ R) by simp only [sepConj_assoc]]
  refine step_code_in_ctx hcode
    (step_sys_mremap_shrink_zero halign hnr hflags hpg hold_pos hnew_pos hshrink hold_lim hbs_le) ?_
  refine or_in_ctx ?_ ?_
  · rw [show (ctx ∗ (regsOwn { rb with x0 := rb.x0 } ∗
          ptsTo rb.x0 .full (bs.take newAligned) ∗
          ptsToUninit (rb.x0 + BitVec.ofNat 64 (bs.take newAligned).length)
            (newAligned - (bs.take newAligned).length) ∗
          anonRange rb.x0 newAligned ∗
          physMem (oldAligned - newAligned)) ∗ R) =
        (ctx ∗ regsOwn { rb with x0 := rb.x0 } ∗
          ptsTo rb.x0 .full (bs.take newAligned) ∗
          ptsToUninit (rb.x0 + BitVec.ofNat 64 (bs.take newAligned).length)
            (newAligned - (bs.take newAligned).length) ∗
          anonRange rb.x0 newAligned ∗
          physMem (oldAligned - newAligned) ∗ R) by simp only [sepConj_assoc]]
    exact hcont_ok
  · refine exists_in_ctx fun errRet => ?_
    refine pure_in_ctx fun herr => ?_
    rw [show (ctx ∗ (regsOwn { rb with x0 := errRet } ∗ ptsTo rb.x0 .full bs ∗
          ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ∗
          anonRange rb.x0 oldAligned) ∗ R) =
        (ctx ∗ regsOwn { rb with x0 := errRet } ∗ ptsTo rb.x0 .full bs ∗
          ptsToUninit (rb.x0 + BitVec.ofNat 64 bs.length) (oldAligned - bs.length) ∗
          anonRange rb.x0 oldAligned ∗ R) by simp only [sepConj_assoc]]
    exact hcont_fail errRet herr

/-! ## 9. `SYS_rt_sigprocmask` (`135`), Pending Flush, & `SYS_tkill` / `SYS_tgkill` -/

theorem step_sys_rt_sigaction_set_null_pending_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {acts : BitVec 32 → SigAction} {pend : BitVec 64}
    {dq : Dfrac} {actBs : List (BitVec 8)} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_RT_SIGACTION)
    (hact_ne : rb.x1 ≠ 0#64)
    (hact_nowrap : rb.x1.toNat + 32 ≤ 2 ^ 64)
    (hvalid : ValidRtSigactionSet (rb.x0.truncate 32) actBs)
    (hold : rb.x2 = 0#64)
    (hsz : rb.x3 = 8#64)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
       sigActionsOwn (updateSigActions acts (rb.x0.truncate 32) (evalRtSigactionUpdate actBs)) ∗
       sigPendingOwn (evalRtSigactionPending (rb.x0.truncate 32) pend actBs) ∗
       ptsTo rb.x1 dq actBs ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ sigActionsOwn acts ∗ sigPendingOwn pend ∗
       ptsTo rb.x1 dq actBs ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ sigActionsOwn acts ∗ sigPendingOwn pend ∗ ptsTo rb.x1 dq actBs ∗ R) =
      (ctx ∗ (regsOwn rb ∗ sigActionsOwn acts ∗ sigPendingOwn pend ∗ ptsTo rb.x1 dq actBs) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_rt_sigaction_set_null_pending halign hnr hact_ne hact_nowrap hvalid hold hsz) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗
        sigActionsOwn (updateSigActions acts (rb.x0.truncate 32) (evalRtSigactionUpdate actBs)) ∗
        sigPendingOwn (evalRtSigactionPending (rb.x0.truncate 32) pend actBs) ∗
        ptsTo rb.x1 dq actBs) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
        sigActionsOwn (updateSigActions acts (rb.x0.truncate 32) (evalRtSigactionUpdate actBs)) ∗
        sigPendingOwn (evalRtSigactionPending (rb.x0.truncate 32) pend actBs) ∗
        ptsTo rb.x1 dq actBs ∗ R) by ac_rfl]
  exact hcont

theorem step_sys_rt_sigaction_set_old_pending_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {acts : BitVec 32 → SigAction} {pend : BitVec 64}
    {dq : Dfrac} {actBs : List (BitVec 8)} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_RT_SIGACTION)
    (hact_ne : rb.x1 ≠ 0#64)
    (hact_nowrap : rb.x1.toNat + 32 ≤ 2 ^ 64)
    (hvalid : ValidRtSigactionSet (rb.x0.truncate 32) actBs)
    (hold_ne : rb.x2 ≠ 0#64)
    (hold_nowrap : rb.x2.toNat + 32 ≤ 2 ^ 64)
    (hsz : rb.x3 = 8#64)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
       sigActionsOwn (updateSigActions acts (rb.x0.truncate 32) (evalRtSigactionUpdate actBs)) ∗
       sigPendingOwn (evalRtSigactionPending (rb.x0.truncate 32) pend actBs) ∗
       ptsTo rb.x1 dq actBs ∗
       ptsTo rb.x2 .full (SigAction.toBytes (acts (rb.x0.truncate 32))) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ sigActionsOwn acts ∗ sigPendingOwn pend ∗
       ptsTo rb.x1 dq actBs ∗ ptsToUninit rb.x2 32 ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ sigActionsOwn acts ∗ sigPendingOwn pend ∗
        ptsTo rb.x1 dq actBs ∗ ptsToUninit rb.x2 32 ∗ R) =
      (ctx ∗ (regsOwn rb ∗ sigActionsOwn acts ∗ sigPendingOwn pend ∗
        ptsTo rb.x1 dq actBs ∗ ptsToUninit rb.x2 32) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_rt_sigaction_set_old_pending halign hnr hact_ne hact_nowrap hvalid hold_ne hold_nowrap hsz) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗
        sigActionsOwn (updateSigActions acts (rb.x0.truncate 32) (evalRtSigactionUpdate actBs)) ∗
        sigPendingOwn (evalRtSigactionPending (rb.x0.truncate 32) pend actBs) ∗
        ptsTo rb.x1 dq actBs ∗
        ptsTo rb.x2 .full (SigAction.toBytes (acts (rb.x0.truncate 32)))) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
        sigActionsOwn (updateSigActions acts (rb.x0.truncate 32) (evalRtSigactionUpdate actBs)) ∗
        sigPendingOwn (evalRtSigactionPending (rb.x0.truncate 32) pend actBs) ∗
        ptsTo rb.x1 dq actBs ∗
        ptsTo rb.x2 .full (SigAction.toBytes (acts (rb.x0.truncate 32))) ∗ R) by ac_rfl]
  exact hcont

theorem step_sys_rt_sigprocmask_null_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_RT_SIGPROCMASK)
    (hset : rb.x1 = 0#64)
    (hold : rb.x2 = 0#64)
    (hsz : rb.x3 = 8#64)
    (hcont : Reaches onExit (pc + 4#64) (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ R) post :=
  step_code_in_ctx hcode (step_sys_rt_sigprocmask_null halign hnr hset hold hsz) hcont

theorem step_sys_rt_sigprocmask_query_old_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_RT_SIGPROCMASK)
    (hset : rb.x1 = 0#64)
    (hold_ne : rb.x2 ≠ 0#64)
    (hsz : rb.x3 = 8#64)
    (hcont : ∀ mask : BitVec 64,
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ ptsTo rb.x2 .full (leBytes64 mask) ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsToUninit rb.x2 8 ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ ptsToUninit rb.x2 8 ∗ R) =
      (ctx ∗ (regsOwn rb ∗ ptsToUninit rb.x2 8) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_rt_sigprocmask_query_old halign hnr hset hold_ne hsz) ?_
  refine exists_in_ctx fun mask => ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗ ptsTo rb.x2 .full (leBytes64 mask)) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ ptsTo rb.x2 .full (leBytes64 mask) ∗ R) by ac_rfl]
  exact hcont mask

theorem step_sys_rt_sigprocmask_query_old_own_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {mask : BitVec 64} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_RT_SIGPROCMASK)
    (hset : rb.x1 = 0#64)
    (hold_ne : rb.x2 ≠ 0#64)
    (hsz : rb.x3 = 8#64)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ sigMaskOwn mask ∗
       ptsTo rb.x2 .full (leBytes64 mask) ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ sigMaskOwn mask ∗ ptsToUninit rb.x2 8 ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ sigMaskOwn mask ∗ ptsToUninit rb.x2 8 ∗ R) =
      (ctx ∗ (regsOwn rb ∗ sigMaskOwn mask ∗ ptsToUninit rb.x2 8) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_rt_sigprocmask_query_old_own halign hnr hset hold_ne hsz) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗ sigMaskOwn mask ∗
        ptsTo rb.x2 .full (leBytes64 mask)) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ sigMaskOwn mask ∗
        ptsTo rb.x2 .full (leBytes64 mask) ∗ R) by ac_rfl]
  exact hcont

theorem step_sys_rt_sigprocmask_set_mask_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {mask pend : BitVec 64} {dq : Dfrac} {setBs : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_RT_SIGPROCMASK)
    (hhow : ValidRtSigprocmaskHow (rb.x0.truncate 32))
    (hset_ne : rb.x1 ≠ 0#64)
    (hset_len : setBs.length = 8)
    (hold : rb.x2 = 0#64)
    (hsz : rb.x3 = 8#64)
    (hnodeliv : (pend &&& ~~~evalRtSigprocmaskUpdate (rb.x0.truncate 32) mask setBs) = 0#64)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
       sigMaskOwn (evalRtSigprocmaskUpdate (rb.x0.truncate 32) mask setBs) ∗
       sigPendingOwn pend ∗ ptsTo rb.x1 dq setBs ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ sigMaskOwn mask ∗ sigPendingOwn pend ∗ ptsTo rb.x1 dq setBs ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ sigMaskOwn mask ∗ sigPendingOwn pend ∗ ptsTo rb.x1 dq setBs ∗ R) =
      (ctx ∗ (regsOwn rb ∗ sigMaskOwn mask ∗ sigPendingOwn pend ∗ ptsTo rb.x1 dq setBs) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_rt_sigprocmask_set_mask halign hnr hhow hset_ne hset_len hold hsz hnodeliv) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗
        sigMaskOwn (evalRtSigprocmaskUpdate (rb.x0.truncate 32) mask setBs) ∗
        sigPendingOwn pend ∗ ptsTo rb.x1 dq setBs) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
        sigMaskOwn (evalRtSigprocmaskUpdate (rb.x0.truncate 32) mask setBs) ∗
        sigPendingOwn pend ∗ ptsTo rb.x1 dq setBs ∗ R) by ac_rfl]
  exact hcont

theorem step_sys_rt_sigprocmask_set_mask_zero_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {mask : BitVec 64} {dq : Dfrac} {setBs : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_RT_SIGPROCMASK)
    (hhow : ValidRtSigprocmaskHow (rb.x0.truncate 32))
    (hset_ne : rb.x1 ≠ 0#64)
    (hset_len : setBs.length = 8)
    (hold : rb.x2 = 0#64)
    (hsz : rb.x3 = 8#64)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
       sigMaskOwn (evalRtSigprocmaskUpdate (rb.x0.truncate 32) mask setBs) ∗
       sigPendingOwn 0#64 ∗ ptsTo rb.x1 dq setBs ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ sigMaskOwn mask ∗ sigPendingOwn 0#64 ∗ ptsTo rb.x1 dq setBs ∗ R) post :=
  step_sys_rt_sigprocmask_set_mask_in_ctx hcode halign hnr hhow hset_ne hset_len hold hsz (by simp) hcont

theorem step_sys_rt_sigprocmask_set_mask_old_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {mask pend : BitVec 64} {dq : Dfrac} {setBs : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_RT_SIGPROCMASK)
    (hhow : ValidRtSigprocmaskHow (rb.x0.truncate 32))
    (hset_ne : rb.x1 ≠ 0#64)
    (hset_len : setBs.length = 8)
    (hold_ne : rb.x2 ≠ 0#64)
    (hsz : rb.x3 = 8#64)
    (hnodeliv : (pend &&& ~~~evalRtSigprocmaskUpdate (rb.x0.truncate 32) mask setBs) = 0#64)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
       sigMaskOwn (evalRtSigprocmaskUpdate (rb.x0.truncate 32) mask setBs) ∗
       sigPendingOwn pend ∗ ptsTo rb.x1 dq setBs ∗
       ptsTo rb.x2 .full (leBytes64 mask) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ sigMaskOwn mask ∗ sigPendingOwn pend ∗
       ptsTo rb.x1 dq setBs ∗ ptsToUninit rb.x2 8 ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ sigMaskOwn mask ∗ sigPendingOwn pend ∗
        ptsTo rb.x1 dq setBs ∗ ptsToUninit rb.x2 8 ∗ R) =
      (ctx ∗ (regsOwn rb ∗ sigMaskOwn mask ∗ sigPendingOwn pend ∗
        ptsTo rb.x1 dq setBs ∗ ptsToUninit rb.x2 8) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_rt_sigprocmask_set_mask_old halign hnr hhow hset_ne hset_len hold_ne hsz hnodeliv) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗
        sigMaskOwn (evalRtSigprocmaskUpdate (rb.x0.truncate 32) mask setBs) ∗
        sigPendingOwn pend ∗ ptsTo rb.x1 dq setBs ∗
        ptsTo rb.x2 .full (leBytes64 mask)) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
        sigMaskOwn (evalRtSigprocmaskUpdate (rb.x0.truncate 32) mask setBs) ∗
        sigPendingOwn pend ∗ ptsTo rb.x1 dq setBs ∗
        ptsTo rb.x2 .full (leBytes64 mask) ∗ R) by ac_rfl]
  exact hcont

theorem step_sys_rt_sigprocmask_set_mask_old_zero_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {mask : BitVec 64} {dq : Dfrac} {setBs : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_RT_SIGPROCMASK)
    (hhow : ValidRtSigprocmaskHow (rb.x0.truncate 32))
    (hset_ne : rb.x1 ≠ 0#64)
    (hset_len : setBs.length = 8)
    (hold_ne : rb.x2 ≠ 0#64)
    (hsz : rb.x3 = 8#64)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
       sigMaskOwn (evalRtSigprocmaskUpdate (rb.x0.truncate 32) mask setBs) ∗
       sigPendingOwn 0#64 ∗ ptsTo rb.x1 dq setBs ∗
       ptsTo rb.x2 .full (leBytes64 mask) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ sigMaskOwn mask ∗ sigPendingOwn 0#64 ∗
       ptsTo rb.x1 dq setBs ∗ ptsToUninit rb.x2 8 ∗ R) post :=
  step_sys_rt_sigprocmask_set_mask_old_in_ctx hcode halign hnr hhow hset_ne hset_len hold_ne hsz (by simp) hcont

theorem step_sys_rt_sigprocmask_unblock_nonabrt_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {mask : BitVec 64} {dq : Dfrac} {setBs : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_RT_SIGPROCMASK)
    (hhow : rb.x0.truncate 32 = 1#32)
    (hset_ne : rb.x1 ≠ 0#64)
    (hset_len : setBs.length = 8)
    (hold : rb.x2 = 0#64)
    (hsz : rb.x3 = 8#64)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
       sigMaskOwn ((mask &&& ~~~word64OfBytesLE setBs 0) &&& ~~~SIG_UNBLOCKABLE_MASK) ∗
       ptsTo rb.x1 dq setBs ∗ R) post)
    (hnoabrt : (word64OfBytesLE setBs 0 &&& SIGABRT_BIT) = 0#64 := by decide) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ sigMaskOwn mask ∗ ptsTo rb.x1 dq setBs ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ sigMaskOwn mask ∗ ptsTo rb.x1 dq setBs ∗ R) =
      (ctx ∗ (regsOwn rb ∗ sigMaskOwn mask ∗ ptsTo rb.x1 dq setBs) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_rt_sigprocmask_unblock_nonabrt halign hnr hhow hset_ne hset_len hold hsz hnoabrt) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗
        sigMaskOwn ((mask &&& ~~~word64OfBytesLE setBs 0) &&& ~~~SIG_UNBLOCKABLE_MASK) ∗
        ptsTo rb.x1 dq setBs) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
        sigMaskOwn ((mask &&& ~~~word64OfBytesLE setBs 0) &&& ~~~SIG_UNBLOCKABLE_MASK) ∗
        ptsTo rb.x1 dq setBs ∗ R) by ac_rfl]
  exact hcont

theorem step_sys_tkill_sigabrt_blocked_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {acts : BitVec 32 → SigAction} {mask pend : BitVec 64}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_TKILL)
    (htid : rb.x0.truncate 32 = 1#32)
    (hsig : rb.x1.truncate 32 = LINUX_SIGABRT)
    (hdfl : (acts LINUX_SIGABRT).handler = SIG_DFL)
    (hblk : (mask &&& SIGABRT_BIT) ≠ 0#64)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ sigActionsOwn acts ∗
       sigMaskOwn mask ∗ sigPendingOwn (pend ||| SIGABRT_BIT) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ sigActionsOwn acts ∗ sigMaskOwn mask ∗ sigPendingOwn pend ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ sigActionsOwn acts ∗ sigMaskOwn mask ∗ sigPendingOwn pend ∗ R) =
      (ctx ∗ (regsOwn rb ∗ sigActionsOwn acts ∗ sigMaskOwn mask ∗ sigPendingOwn pend) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_tkill_sigabrt_blocked halign hnr htid hsig hdfl hblk) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗ sigActionsOwn acts ∗
        sigMaskOwn mask ∗ sigPendingOwn (pend ||| SIGABRT_BIT)) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ sigActionsOwn acts ∗
        sigMaskOwn mask ∗ sigPendingOwn (pend ||| SIGABRT_BIT) ∗ R) by ac_rfl]
  exact hcont

theorem step_sys_tgkill_sigabrt_blocked_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {acts : BitVec 32 → SigAction} {mask pend : BitVec 64}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_TGKILL)
    (htgid : rb.x0.truncate 32 = 1#32)
    (htid : rb.x1.truncate 32 = 1#32)
    (hsig : rb.x2.truncate 32 = LINUX_SIGABRT)
    (hdfl : (acts LINUX_SIGABRT).handler = SIG_DFL)
    (hblk : (mask &&& SIGABRT_BIT) ≠ 0#64)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ sigActionsOwn acts ∗
       sigMaskOwn mask ∗ sigPendingOwn (pend ||| SIGABRT_BIT) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ sigActionsOwn acts ∗ sigMaskOwn mask ∗ sigPendingOwn pend ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ sigActionsOwn acts ∗ sigMaskOwn mask ∗ sigPendingOwn pend ∗ R) =
      (ctx ∗ (regsOwn rb ∗ sigActionsOwn acts ∗ sigMaskOwn mask ∗ sigPendingOwn pend) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_tgkill_sigabrt_blocked halign hnr htgid htid hsig hdfl hblk) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗ sigActionsOwn acts ∗
        sigMaskOwn mask ∗ sigPendingOwn (pend ||| SIGABRT_BIT)) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ sigActionsOwn acts ∗
        sigMaskOwn mask ∗ sigPendingOwn (pend ||| SIGABRT_BIT) ∗ R) by ac_rfl]
  exact hcont

theorem step_sys_tkill_sigabrt_deliver_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {acts : BitVec 32 → SigAction} {mask : BitVec 64}
    {outBytes errBytes : List (BitVec 8)} {dq : Dfrac} {entries : FsPath → Option FsEntry}
    (post : BitVec 64 → SepProp)
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_TKILL)
    (htid : rb.x0.truncate 32 = 1#32)
    (hsig : rb.x1.truncate 32 = LINUX_SIGABRT)
    (hdfl : (acts LINUX_SIGABRT).handler = SIG_DFL)
    (hunblk : (mask &&& SIGABRT_BIT) = 0#64)
    (hexit : ∀ fs : FsState, fs.entries = entries →
      onExit { exitCode := 134#64, signal := some 6, stdout := outBytes, stderr := errBytes, fs := fs }) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ sigActionsOwn acts ∗ sigMaskOwn mask ∗
       stdoutStream outBytes ∗ stderrStream errBytes ∗ fsEntries dq entries ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ sigActionsOwn acts ∗ sigMaskOwn mask ∗
        stdoutStream outBytes ∗ stderrStream errBytes ∗ fsEntries dq entries ∗ R) =
      ((ctx ∗ (regsOwn rb ∗ sigActionsOwn acts ∗ sigMaskOwn mask ∗
        stdoutStream outBytes ∗ stderrStream errBytes ∗ fsEntries dq entries)) ∗ R) by ac_rfl]
  refine mono_pre (Entails.trans (sepConj_elim_left _ R) (sepConj_mono_left _ hcode)) ?_
  exact step_sys_tkill_sigabrt_deliver post halign hnr htid hsig hdfl hunblk hexit

theorem step_sys_rt_sigprocmask_deliver_sigabrt_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {dqSet dqFs : Dfrac} {setBs : List (BitVec 8)}
    {acts : BitVec 32 → SigAction} {mask pend : BitVec 64}
    {outBytes errBytes : List (BitVec 8)} {entries : FsPath → Option FsEntry}
    (post : BitVec 64 → SepProp)
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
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
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ ptsTo rb.x1 dqSet setBs ∗ sigActionsOwn acts ∗
       sigMaskOwn mask ∗ sigPendingOwn pend ∗
       stdoutStream outBytes ∗ stderrStream errBytes ∗ fsEntries dqFs entries ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ ptsTo rb.x1 dqSet setBs ∗ sigActionsOwn acts ∗
        sigMaskOwn mask ∗ sigPendingOwn pend ∗
        stdoutStream outBytes ∗ stderrStream errBytes ∗ fsEntries dqFs entries ∗ R) =
      ((ctx ∗ (regsOwn rb ∗ ptsTo rb.x1 dqSet setBs ∗ sigActionsOwn acts ∗
        sigMaskOwn mask ∗ sigPendingOwn pend ∗
        stdoutStream outBytes ∗ stderrStream errBytes ∗ fsEntries dqFs entries)) ∗ R) by ac_rfl]
  refine mono_pre (Entails.trans (sepConj_elim_left _ R) (sepConj_mono_left _ hcode)) ?_
  exact step_sys_rt_sigprocmask_deliver_sigabrt post
    halign hnr hhow hset_ne hset_len hold hsz hdeliv hdfl hexit

theorem step_sys_rt_sigprocmask_deliver_sigabrt_old_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {dqSet dqFs : Dfrac} {setBs : List (BitVec 8)}
    {acts : BitVec 32 → SigAction} {mask pend : BitVec 64}
    {outBytes errBytes : List (BitVec 8)} {entries : FsPath → Option FsEntry}
    (post : BitVec 64 → SepProp)
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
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
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ ptsTo rb.x1 dqSet setBs ∗ ptsToUninit rb.x2 8 ∗
       sigActionsOwn acts ∗ sigMaskOwn mask ∗ sigPendingOwn pend ∗
       stdoutStream outBytes ∗ stderrStream errBytes ∗ fsEntries dqFs entries ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ ptsTo rb.x1 dqSet setBs ∗ ptsToUninit rb.x2 8 ∗
        sigActionsOwn acts ∗ sigMaskOwn mask ∗ sigPendingOwn pend ∗
        stdoutStream outBytes ∗ stderrStream errBytes ∗ fsEntries dqFs entries ∗ R) =
      ((ctx ∗ (regsOwn rb ∗ ptsTo rb.x1 dqSet setBs ∗ ptsToUninit rb.x2 8 ∗
        sigActionsOwn acts ∗ sigMaskOwn mask ∗ sigPendingOwn pend ∗
        stdoutStream outBytes ∗ stderrStream errBytes ∗ fsEntries dqFs entries)) ∗ R) by ac_rfl]
  refine mono_pre (Entails.trans (sepConj_elim_left _ R) (sepConj_mono_left _ hcode)) ?_
  exact step_sys_rt_sigprocmask_deliver_sigabrt_old post
    halign hnr hhow hset_ne hset_len hold_ne hsz hdeliv hdfl hexit

end Reaches

end Carbon
