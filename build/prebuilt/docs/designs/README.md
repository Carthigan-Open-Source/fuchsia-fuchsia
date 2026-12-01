# `//build/prebuilt` Design Documents

This directory holds sequential design documents (`NNNN-<slug>.md`) for
non-trivial changes to `//build/prebuilt/` and Fuchsia's on-demand CIPD
prebuilt architecture.

## Authoring Rules

-   **Explain *what* and *why* only**: Cover problem context, explicit goals and
    non-goals, conceptual model updates (aligned with
    [`docs/ontology.md`](../ontology.md)), invariants, consumer impact (GN,
    Bazel, `fx` host tools, scripts, SHAC), and key trade-offs.
-   **Omit implementation details**: Do not include Starlark/GN/Python code
    snippets, file-by-file CL rollout plans, or internal-only URLs and vendor
    subpaths.
-   **No Markdown tables**: Use nested or bold lead-in bullet lists so diffs
    stay clean and reviewable, and use plain ASCII punctuation.
-   **Keep the index synchronized**: Add each new design document under
    **Design Documents (`docs/designs/`)** in [`AGENTS.md`](../../AGENTS.md).
