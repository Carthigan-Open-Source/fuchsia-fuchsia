---
min_risk: high
---

# Risk Classification for `spec/` (Formal Specifications & Assumptions)

This directory defines the Trusted Computing Base (TCB) for the formal
verification of `sysmem_protected_ranges_core`:

- `Assumptions.lean` defines capacity bounds for output `Vec` growth.
- `Spec.lean` defines byte-set coverage, disjointness, and range-list invariants.
- `Contract.lean` states the top-level security theorems for range alignment,
  subtraction, continuous-protection step planners (delete/shorten/split/merge),
  TEE zeroing preconditions, and unprotected-gap computation, and audits
  `#print axioms`.

All changes to `spec/` are **High risk** (`min_risk: high`) and require careful
human review alongside [`../REVIEW.md`](../REVIEW.md).
