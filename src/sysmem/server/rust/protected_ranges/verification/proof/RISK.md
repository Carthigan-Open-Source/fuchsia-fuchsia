# Risk Classification for `proof/` (Machine-Checked Proofs)

This directory contains the Lean 4 proof definitions, inductive invariants, and
helper lemmas (`Proof.lean`) that discharge the formal specifications declared
in [`../spec/Contract.lean`](../spec/Contract.lean).

Because `../spec/` never imports `proof/` and the Lean 4 kernel +
`leanchecker --fresh` mechanically verify every theorem against unchanged
`spec/` signatures, proof-only changes under `proof/` are **Low risk**.
