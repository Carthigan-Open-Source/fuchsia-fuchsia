---
min_risk: high
---

# Risk Classification for `spec/` (Formal Specifications & Assumptions)

This directory defines the Trusted Computing Base (TCB) for the formal
verification of `sysmem_region_bookkeeper_core`:

- `Assumptions.lean` defines capacity bounds and helper definitions.
- `Spec.lean` defines the region-set, disjointness, coalescing, and best-fit
  allocation specification for `RegionBookkeeper`.
- `Contract.lean` states the top-level theorems linking extracted Rust functions
  to `Spec.lean` and audits `#print axioms`.

All changes to `spec/` are **High risk** (`min_risk: high`) and require careful
human review alongside [`../REVIEW.md`](../REVIEW.md).
