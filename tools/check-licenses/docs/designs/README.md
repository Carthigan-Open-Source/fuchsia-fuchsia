# `check-licenses` Design Documents

This directory holds sequential design documents (`NNNN_<slug>.md`) for
non-trivial changes to `//tools/check-licenses/`.

## Authoring Rules

-   **Explain *what* and *why* only**: Cover problem context, explicit goals and
    non-goals, conceptual model updates (aligned with
    [`docs/ontology.md`](../ontology.md)), invariants, consumer impact (SHAC,
    `fx check-licenses`, vendor overlays, `//build/licenses`), and key
    trade-offs.
-   **Omit implementation details**: Do not include Go code snippets, struct
    definitions, JSON wire dumps, or file-by-file CL rollout plans.
-   **No Markdown tables**: Use nested or bold lead-in bullet lists so diffs
    stay clean and reviewable. Use plain ASCII punctuation only.
-   **Keep the index synchronized**: Add each new design document under
    **Design Documents (`docs/designs/`)** in [`AGENTS.md`](../../AGENTS.md)
    and to `docs_contract_test_data` in [`BUILD.bazel`](../../BUILD.bazel).
