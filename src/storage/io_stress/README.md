# Fxfs Dynamic I/O Stress Benchmarks

This directory contains dynamic storage stress benchmarks designed to evaluate
filesystem responsiveness, dirty-page backpressure, and page reclamation
behavior under realistic CPU and Memory load.

Unlike the microbenchmarks in
[src/storage/benchmarks](/src/storage/benchmarks)
which test isolated operations, these benchmarks run concurrent, multi-threaded
workloads to simulate real-world multitasking environments and reveal
pathological storage edge cases.

## Core Workload Design & Client Mapping

The benchmarks run a mix of concurrent subcommands designed to emulate typical
consumer client device storage profiles (e.g., desktop or multimedia patterns):
* **Sequential Write/Read (Throttled)**: Emulates bulk streaming operations.
  * *15 MiB/s Write (No Mid-Stream Fsync)*: Emulates a web browser downloading
    a large file or software update. Chunks are buffered in memory and rely on
    OS background dirty page writeback, issuing a single `fsync` on final close.
  * *15 MiB/s Write (Periodic 64 MiB Fsync)*: Emulates continuous video recording
    or multimedia capture, where file buffers and container headers are flushed
    periodically to guarantee crash recoverability.
* **Transfer (Dual-File Read + Write)**: Emulates file copy (`Copy`) and
  in-memory transform/compression (`Compress`) operations reading from a source
  file and writing to a destination file (throttled to 10 MiB/s in Fairness
  runs, unthrottled in Correctness runs).
* **Random Write/Read**: Emulates SQLite WAL database transactions (such as web
  browser history commits or application state persistence) and unthrottled app
  launches.
  * *1 MiB/s (4 KB blocks, Fsync Every 16 Ops)* (`Database`): Emulates active
    foreground transaction commits and background sync checks competing for
    controller IOPS.
  * *Unthrottled (4 KB blocks, 50% Read, No Fsync)* (`AppLaunch`): Emulates
    bursty random application reads and writes.

This concurrency evaluates the "choking" effect where heavy sequential writes
saturating the device pipeline starve critical, latency-sensitive database I/O.

## Evaluation Tracks & Disaggregated Catapult Metrics

To clearly expose I/O starvation and tail latency degradation on Chromeperf
dashboards, metrics are emitted using a disaggregated taxonomy
(`<track_name>/<Persona>/<metric>` with `snake_case` track/metric names, such as
`fairness_light/Database/p95_op_latency`), capturing `p95` and `p99` tail
latencies alongside throughput across worker personas (`AppLaunch`, `Database`,
`Media`, `Download`, `Compress`, `Copy`), plus run-level `total_throughput` and
`max_memory_pressure_score`.

The suite evaluates 3 core tracks across Light and Heavy concurrency mixes:

1. **Track 1: Fairness** - Evaluates background client starvation on an unloaded system.
   * **Run 1.1: Fairness (Light)** (`fairness_light`) - Throttled `Database`
     workers (random R/W) while a `Download` streams in the background.
   * **Run 1.2: Fairness (Heavy)** (`fairness_heavy`) - Throttled `Database`
     workers running concurrent with `Download`, `Media` (periodic 64 MiB
     flushes), `Compress`, and `Copy` workloads.
2. **Track 2: Correctness** - Tests whether the system maintains stability under
   unconstrained pathological throughput.
   * **Run 2.1: Correctness (Light)** (`correctness_light`) - Unthrottled
     `AppLaunch` and `Copy` alongside throttled `Database` workers. Evaluates
     raw physical bandwidth arbitration.
   * **Run 2.2: Correctness (Heavy)** (`correctness_heavy`) - Heavier
     unthrottled `AppLaunch`, `Copy`, and `Compress` alongside throttled
     `Database` workers. Checks if the system survives dirty page cache
     exhaustion without kernel OOM panics.
3. **Track 3: Stress** - Evaluates the fairness mixes under extreme contention.
   * **Run 3.1: Stress (Light)** (`stress_light`) - Emulates Fairness (Light)
     under heavy CPU scheduling contention (simulating background trace
     profiling overhead).
   * **Run 3.2: Stress (Heavy)** (`stress_heavy`) - Emulates Fairness (Heavy)
     under combined CPU load and simulated memory pressure (`Warning` level).

### Opt-In Tracks (Excluded from `--track all`)

Additional tracks are opt-in so CI performance metric expectations and
small-board storage budgets remain unchanged:

* **Track 4: Streaming** (`--track streaming`) - Sustained sequential write
  workloads (`streaming_max`, `streaming_contended`, `streaming_paced`).
* **Track 5: Fsync & Cold-Read Contention** (`--track fsync`) - Evaluates
  synchronous write coalescing and cold-cache read latency under flush load.
  Prints per-persona throughput and `p50`/`p95`/`p99` op and fsync latencies
  (and emits the corresponding `p50`/`p95`/`p99` metrics to `--output-fuchsiaperf`):
  * **Run 5.1: `fsync_burst`** - Two unthrottled 4 KiB random writers that
    `fsync` every write (`SyncWriter`) plus one 10 MiB/s 4 KiB random reader
    (`Reader`).
  * **Run 5.2: `sync_cold_read`** - Two 2 MiB/s 4 KiB random writers that
    `fsync` every write (`SyncWriter`) plus one 2 MiB/s 4 KiB cold-cache random
    reader (`ColdReader`) over a prefilled 1 GiB file. Before timing starts, the
    reader file is populated with non-zero bytes, synced, hard-linked from a
    temporary name, and unlinked so Fxfs drops the cached VMO, and reads visit
    shuffled disjoint 128 KiB chunks to avoid read-ahead hits.
  * **Run 5.3: `sync_cold_read_heavy`** - `sync_cold_read` plus one 128 KiB
    sequential writer (`Download`) at 300 MiB/s over a 4 GiB file with no
    mid-stream `fsync`.
  * **Run 5.4: `sync_cold_read_heavy_n4`** - Same as `sync_cold_read_heavy`,
    with `SyncWriter` issuing `fsync` every 4 writes instead of every write to
    increase dirty write volume per cache flush.

---

## Experimental Findings & Shortcomings

### 1. Kernel Clean Page Reclamation Delays
* **Observation**: Zircon's virtual memory scanner does not immediately
  reclaim clean, written-back pages from memory. A fast sequential writer can
  generate dirty pages faster than they are reclaimed, leading to Out of Memory
  (OOM) reboots even when the written data has already been flushed to disk.
* **Mitigation**: While sending `DONT_NEED` signals from user space forces
  reclamation, this is not a clean architectural solution for the filesystem.
  The future implementation of **Writeback V2** aims to natively address this
  by coordinating page eviction directly with writeback completion.

### 2. "Stop the World" Flushes on Critical Pressure
* **Observation**: When `Fxfs` receives a `Critical` memory pressure signal,
  it currently performs a global, synchronous flush ("stop the world"). This
  leads to severe, multi-second (or even multi-minute) stalls for client
  threads, directly impacting responsiveness.
* **Next Steps**: We are exploring more graceful degradation policies, such
  as:
  * Avoiding full synchronous halts.
  * Partially flushing only enough dirty pages to unblock the memory subsystem.

### 3. Dirty Page Backpressure (Soft/Hard Limits)
* **Observation**: Introducing soft and hard dirty page limits to throttle
  fast writers significantly reduces worst-case write and `fsync` latencies.
  Under certain conditions, enforcing these backpressure limits actually
  *increases* overall throughput by reducing queue thrashing and optimizing
  disk scheduling.

---

## Usage

To run the orchestrated test suite across all evaluation tracks (note the GN
package name is `io-stress-test-gn`, while Bazel uses `io-stress-test`):
```bash
fx test io_stress_suite
```

To run a specific evaluation track (e.g. `fairness`, `correctness`, `stress`,
`streaming`, or `fsync`):
```bash
fx test io_stress_suite -- --track fairness
```

To run the fsync and cold-read contention track or an individual workload from
it (each defaults to 10 s and prints per-persona throughput and `p50`/`p95`/`p99`
op and fsync latencies):
```bash
fx test io_stress_suite -- --track fsync
fx test io_stress_suite -- --track fsync_burst
fx test io_stress_suite -- --track sync_cold_read
fx test io_stress_suite -- --track sync_cold_read_heavy
fx test io_stress_suite -- --track sync_cold_read_heavy_n4
```

For manual one-off experimentation with specific workload combinations, you can invoke the standalone `io_stress` component directly:
```bash
ffx test run --realm /core/testing/system-tests fuchsia-pkg://fuchsia.com/io-stress-test-gn#meta/io_stress.cm -- random --rate-mibs 1 + sequential
```
