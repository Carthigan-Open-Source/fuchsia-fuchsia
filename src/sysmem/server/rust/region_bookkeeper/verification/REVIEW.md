# Code Review Guidance for `//src/sysmem/server/rust/region_bookkeeper/verification`

This directory contains the Lean 4 formal specification (`spec/`) and
correctness proofs (`proof/`) for `//src/sysmem/server/rust/region_bookkeeper/core`.

## 1. Reviewing Changes to `spec/` (High Risk - Security-Critical TCB)

Files under `spec/` (`Assumptions.lean`, `Spec.lean`, `Contract.lean`) define the
structural invariants, best-fit allocation policy, coalescing guarantees, and
panic-freedom contracts for sysmem's contiguous region allocator. See
[`spec/RISK.md`](spec/RISK.md).

- Every `structure`, `inductive`, `class`, `def`, `abbrev`, `theorem`, and
  `lemma` in `spec/*.lean` must be preceded by a `/-- ... -/` docstring with a
  `**Informal**:` section matching the formal statement line-by-line.
- Reject any `sorry`, `admit`, `axiom`, `opaque`, `partial`, `unsafe`,
  `implemented_by`, `native_decide`, or `extern` in `spec/*.lean`.
- Enforce strict import layering: `Assumptions` <- `Spec` <- `Contract` (with
  only `Contract` importing `Proof`).
- Every theorem in `spec/Contract.lean` must be paired with `#print axioms`.

## 2. Reviewing Changes to `proof/` (Low Risk - Machine-Checked Proofs)

Files under `proof/` (`Proof.lean`) discharge the exact theorem signatures in
`spec/Contract.lean` and are mechanically checked by Lean 4 and
`leanchecker --fresh`. See [`proof/RISK.md`](proof/RISK.md).
