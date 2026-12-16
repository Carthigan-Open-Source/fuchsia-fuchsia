# `pipeline/` - Pipeline Contracts & Orchestrator Guide

`go.fuchsia.dev/fuchsia/tools/check-licenses/pipeline` (target
`//tools/check-licenses:pipeline`) defines the shared interfaces, domain data
structures, and sequential-plus-streaming `Orchestrator` connecting all six
compliance stages.

## Package Structure & Dependencies

Depends only on `//tools/check-licenses/metrics`,
`//tools/readme_fuchsia:readme_fuchsia_lib`, and the Go standard library.

-   **`interfaces.go`**: Type aliases (`Readme`, `UnknownField` from
    `readme_fuchsia`), shared pipeline data structs (`ReadmeSegment`,
    `ReadmeFile`, `RawPath`, `FileInfo`, `Project`, `FilteredProject`,
    `LicenseMatch`, `ClassifiedFile`, `ComplianceError`), stage interfaces
    (`Discoverer`, `Grouper`, `Pruner`, `Classifier`, `Validator`, `Renderer`),
    and helpers (`MultiRenderer`, `RenderFunc`).
-   **`orchestrator.go`**: `Orchestrator` struct and `Run(ctx, rootDirs)`
    wiring all six stages together with buffered channels and a tee goroutine.
-   **`orchestrator_test.go`**: Unit tests for orchestrator execution, error
    propagation, and `MultiRenderer`.
-   **`golden_tree_test.go`**: End-to-end tests exercising the full pipeline
    against synthetic repository trees.

## Component Internals & Concerns

-   **All six stages must be non-nil**: `Orchestrator.Run` connects:
    1.  `Discoverer` -> `chan RawPath` (cap 1000).
    2.  `Grouper` -> `chan Project` (cap 100), fully materialized into
        `allProjects` and `projectsByRoot` before Stage 3 begins.
    3.  `Pruner` -> `chan FilteredProject` (cap 100).
    4.  `Classifier` -> `chan ClassifiedFile` (cap 100).
    5.  Tee goroutine copies every `ClassifiedFile` into
        `projectsByRoot[f.ProjectRoot].ClassifiedFiles` while forwarding to
        `Validator` -> `chan ComplianceError` (cap 100), drained into
        `allErrors`.
    6.  `Renderer` executes synchronously with `(allProjects, allErrors)` after
        Stage 5 completes.
-   **`MultiRenderer` error semantics**: Executes every renderer in sequence
    even after a failure, returning the **first** non-nil error encountered.
-   **`ReadmeSegment` immutability convention**: Holds separate `Original` and
    `Updated` `*Readme` pointers so dry-run comparisons and renderers can diff
    proposed changes against parsed disk state without re-reading files.
-   **`LicenseMatch` classification helpers**: `IsLicense()` returns true when
    `MatchType != "Copyright"` and does not start with `"_"`; `IsCopyright()`
    identifies copyright matches.

## Which Concerns Live Here vs. Elsewhere

-   **Stage contracts, core data transfer structs, and execution order live
    here**.
-   **Concrete stage behavior lives in `stages/*`**; config loading lives in
    `config/`; CLI wiring lives in `cmd/`.

## Testing

```bash
fx bazel test --config=host //tools/check-licenses:pipeline_test
```
