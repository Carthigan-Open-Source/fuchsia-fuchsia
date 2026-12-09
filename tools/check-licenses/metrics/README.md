# `metrics/` - Dimensional Observability Guide

`go.fuchsia.dev/fuchsia/tools/check-licenses/metrics` (target
`//tools/check-licenses/metrics`) provides thread-safe, zero-dependency
dimensional counters, timers, artifact storage, and JSON snapshot export for
`check-licenses`.

## Package Structure & Dependencies

Depends **only** on the Go standard library (`sync`, `time`, `encoding/json`,
`fmt`, `os`, `strings`).

-   **`counter.go`**: `RegisterCounter(name, desc, labelKeys...) *Counter`,
    `(*Counter).Inc(labelValues...) error`, and
    `(*Counter).GetCount(labelValues...) (int64, error)`.
-   **`timer.go`**: `RegisterTimer(name, desc) *Timer`,
    `(*Timer).Track() func()`, and `(*Timer).GetTotalDuration() time.Duration`.
-   **`registry.go`**: Global `registry` holding `Counters`, `Timers`, and
    in-memory `Artifacts map[string][]byte` (`AddArtifact`, `GetArtifacts`),
    plus `Export(filepath)` writing indented JSON (`RegistrySnapshot`,
    `CounterSnapshot`, `TimerSnapshot`, durations in nanoseconds `int64`).
-   **`definitions.go`**: Central registry of exported counter and timer vars
    (includes unused legacy v1 vars alongside the metrics actively used by the
    current pipeline).
-   **Tests**: `counter_test.go`, `registry_test.go`, `timer_test.go`.

## Component Internals & Concerns

-   **Error-returning label checks (no panic)**: `Counter.Inc` and
    `Counter.GetCount` return a non-nil `error` when the number of label values
    does not match `LabelKeys` (they do **not** panic). Always inspect or match
    label arity when adding call sites.
-   **Concurrency**: The global registry uses a `sync.RWMutex` for registration
    and snapshots, while each `Counter` and `Timer` maintains its own
    `sync.RWMutex` to reduce lock contention across parallel classifier workers.
    Label values are joined with `","`.
-   **In-flight timer duration**: `Timer.Track()` returns a closure recording
    `TotalDuration`, `CallCount`, and `MaxDuration` while tracking overlapping
    active spans (`activeCount`/`activeStart`). `GetTotalDuration()` includes
    elapsed time of currently active spans.
-   **Snapshot export**: `Export(filepath)` is invoked by
    `report.MetricsRenderer.Run` when `OutDir` is set (for example,
    `validate -log_level=2` writes `<out_dir>/metrics.json`).
-   **Known caveats**:
    -   `LicenseDetected` currently records placeholder `"unrecognized"` values
        for `policy_category` and `ecosystem`.
    -   `AddArtifact` / `GetArtifacts` are currently unused by the pipeline.

## Which Concerns Live Here vs. Elsewhere

-   **Generic counters, timers, definitions, and JSON export live here**.
-   **Human formatting and `metrics.json` orchestration live in
    `stages/report/metrics_printer.go`**.

## Testing

```bash
fx bazel test --config=host //tools/check-licenses/metrics:metrics_test
```
