# `build/licenses` Design Documents

This directory holds sequential design documents (`NNNN_<slug>.md`) for
non-trivial changes to `//build/licenses/`.

## Authoring Rules

-   **Explain *what* and *why* only**: Cover problem context, explicit goals and
    non-goals, conceptual model updates (aligned with
    [`docs/ontology.md`](../ontology.md)), invariants, consumer impact (GN
    builds, `//build/bazel/licenses`, Bazel SDK rules, `//tools/check-licenses`),
    and key trade-offs.
-   **Omit implementation details**: Do not include Python/GN code snippets,
    dataclass definitions, JSON wire dumps, or file-by-file CL rollout plans.
-   **No Markdown tables**: Use nested or bold lead-in bullet lists so diffs
    stay clean and reviewable. Use plain ASCII punctuation only.
-   **Keep the index synchronized**: Add each new design document under
    **Design Documents (`docs/designs/`)** in [`AGENTS.md`](../../AGENTS.md)
    and to `docs_contract_test_data` in [`python/BUILD.gn`](../../python/BUILD.gn).
