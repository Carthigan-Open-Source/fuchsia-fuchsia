---
min_risk: high
---

# Risk Classification for `spec/` (Formal Specifications & Assumptions)

This directory defines the Trusted Computing Base (TCB) for the formal
verification of `sysmem_protected_ranges_core`:

- `Assumptions.lean` defines capacity bounds for output `Vec` growth.
- `Spec.lean` defines byte-set coverage, disjointness, and range-list invariants.
- `Contract.lean` states the 22 top-level security theorems covering range
  alignment, subtraction, continuous-protection step planners
  (delete/shorten/split/merge), TEE zeroing preconditions, unprotected-gap
  complement, global optimality of `build_goal_ranges`, finite-step linear
  convergence (`<= 3 * ranges.len + goal.len`), intra-op HW sequencing and TEE
  disruption safety (`emit_op_*`), coalescing of required ranges, `fixup_add`
  (totality and OOM rollback), `fixup_delete`, and pool byte-accounting
  underflow freedom, and audits every theorem with `#print axioms`.

All changes to `spec/` are **High risk** (`min_risk: high`) and require careful
human review alongside [`../REVIEW.md`](../REVIEW.md).
