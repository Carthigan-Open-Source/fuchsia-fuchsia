# Code Review Guidance for `//src/sysmem/server/rust/protected_ranges/verification`

This directory contains the Lean 4 formal specification (`spec/`) and
correctness proofs (`proof/`) for `//src/sysmem/server/rust/protected_ranges/core`.

## 1. Reviewing Changes to `spec/` (High Risk - Security-Critical TCB)

Files under `spec/` (`Assumptions.lean`, `Spec.lean`, `Contract.lean`) define the
range alignment/subtraction, continuous-protection step planner, TEE zeroing
precondition, unprotected-gap complement, `build_goal_ranges` global optimality,
finite-step linear convergence, intra-op HW sequencing (`emit_op_*`), coalescing,
`fixup_add` / `fixup_delete`, and pool byte-accounting guarantees for sysmem's
hardware-protected memory range planner. See [`spec/RISK.md`](spec/RISK.md).

- Every `structure`, `inductive`, `class`, `def`, `abbrev`, `theorem`, and
  `lemma` in `spec/*.lean` must be preceded by a `/-- ... -/` docstring with a
  `**Informal**:` section matching the formal statement line-by-line.
- Reject any `sorry`, `admit`, `axiom`, `opaque`, `partial`, `unsafe`,
  `implemented_by`, `native_decide`, or `extern` in `spec/*.lean`.
- Enforce strict import layering: `Assumptions` <- `Spec` <- `Contract` (with
  only `Contract` importing `Proof`).
- Every theorem in `spec/Contract.lean` must be paired with `#print axioms`.

## 2. Reviewing Changes to `proof/` (Low Risk - Machine-Checked Proofs)

Files under `proof/` (`Proof.lean` and the 6 submodules under `proof/Proof/*.lean`:
`BaseLemmas.lean`, `GoalOptimality.lean`, `StepProgress.lean`,
`LinearTermination.lean`, `HwOps.lean`, `CoalesceAndFixup.lean`) discharge the
exact theorem signatures in `spec/Contract.lean` and are mechanically checked by
Lean 4 and `leanchecker --fresh`. See [`proof/RISK.md`](proof/RISK.md).
