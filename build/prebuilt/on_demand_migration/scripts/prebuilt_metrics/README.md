# Prebuilt Pin Probe (`prebuilt_metrics.py`)

`prebuilt_metrics.py` audits declared CIPD pin inputs and runs non-destructive
local cache invalidation probes for `cipd_prebuilt_file()`,
`cipd_prebuilt_directory()`, and GN `cipd_prebuilt()` targets
(`https://fxbug.dev/598685864`, `https://fxbug.dev/597862866`).

## What It Measures

* **Static pin audit**: Inspects `CipdPrebuiltFetch` inputs via `aquery` using
  the build directory's generated Bazel launcher (read from
  `build/bazel/config/bazel_top_dir`, avoiding `fx bazel` workspace
  regeneration) and GN target inputs via `fx ninja -t query`. Run `fx gen`
  beforehand so the launcher exists.
* **Warm steady state**: Warms the selected Bazel targets once and confirms
  cache hits on a repeat build. When running the invalidation probe, also builds
  matching GN outputs via `fx ninja` before editing the snapshot.
* **Unrelated snapshot change**: Temporarily appends an XML comment to
  `.jiri_root/update_history/latest`, refreshes generated pins if both
  `cipd_prebuilt_pins.py` and `regenerator_outputs/cipd_prebuilt_pins` exist,
  measures Bazel re-executions and critical-path time, and runs
  `fx ninja -n -d explain`. Writes and restores files via atomic temporary-file
  replacement in a `finally` block (with a `SIGTERM` handler on the main thread)
  so bytes, mode bits, timestamps, and hardlinked snapshot archives are
  preserved.
* **Target package roll**: When a per-package `.pin` file is present,
  temporarily appends a comment line to one observed `.pin` file and confirms
  targeted Bazel invalidation before restoring bytes and timestamps.

## Usage

```bash
./scripts/fuchsia-vendored-python \
  build/prebuilt/on_demand_migration/scripts/prebuilt_metrics/prebuilt_metrics.py \
  --output /tmp/prebuilt_probe.json
```

Pass `--skip-invalidation-probe` to run only the static audit and warm build
without touching `.jiri_root/update_history/latest` or `.pin` files.

## Running Unit Tests

```bash
fx test //build/prebuilt/on_demand_migration/scripts/prebuilt_metrics
```

Or run `unittest` directly without a GN build:

```bash
./scripts/fuchsia-vendored-python -m unittest discover \
  -s build/prebuilt/on_demand_migration/scripts/prebuilt_metrics \
  -p '*_test.py' -v
```
