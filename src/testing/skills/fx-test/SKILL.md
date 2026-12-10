---
name: fx-test
description: >
  Instructions for adding, building, and running Fuchsia device, pure host,
  and host-driven E2E tests locally using fx test, saving logs and artifacts,
  and filtering structured outputs with jq. Use when running local Fuchsia
  tests, analyzing test failures, or adding device, host, or E2E test targets
  to the build. Don't use for remote infra test runs (use fx-test-remote).
---

# Fuchsia local testing skill (`fx test`)

This skill provides the ability to run Fuchsia local tests directly using the
`fx test` command, saving structured test logs and artifacts to a known
temporary location, and using `jq` and `ffx debug symbolize` to efficiently
extract and analyze failures.

## Test categories

Before adding, building, or running a test, identify its category:

- **Device tests**: Run on a Fuchsia target or emulator. Added with `fx
  add-test`, built with `fx build`, require `fx -t <target>`, and work best with
  `fx serve --background`.
- **Pure host tests** (C++/Rust/Go host tests, `python_host_test`, Bazel host
  tests): Run on the host without a Fuchsia device. Added with `fx
  add-host-test`, built with `fx build --host <target>`, and do **not** need `-t
  <target>`, an emulator, or `fx serve`.
- **Host-driven E2E tests** (`python_mobly_test`, Lacewing): Run on the host
  against a Fuchsia device. Added with `fx add-host-test` (with any separate
  target-side packages added via `fx add-test`), host pieces built with `fx
  build --host <target>`, require `fx -t <target>` and `--e2e` (or
  `--only-e2e`), and work best with `fx serve --background`.

`fx search-tests` (for GN targets and configured `tests.json` entries), `fx test
--dry`, `--no-preflight`, `--simple`, `--outdir`, `--logpath`, and the
`log.json` `jq` queries in Step 4 work across all three categories.

## Workflow

### 1. Discover, select, and add tests to the build
To find and configure tests in the build system:

#### A. Discover tests with `fx search-tests`
Use `fx search-tests` to perform heuristic searches for test names. The output
will display matches and provide the exact command to add them to your build:

```bash
fx search-tests <query>
```

#### B. Dry-run selections with `fx test --dry`
To see which test suites match your current selection without executing them:

```bash
fx test <selection> --dry
```

#### C. List individual test cases with `fx test --list`
To list all individual test cases within matching suites and see the exact `fx`
command needed to run each one individually:

```bash
fx -t <target> test <selection> --no-preflight --list
```

> [!NOTE]
> `--list` works across device tests, pure host tests (Rust, Go, C++
> GTest/`zxtest`/`gunit`, Python `unittest.main`), and Mobly E2E tests. Pass
> `-t <target>` for device tests and Mobly E2E tests (with `--e2e`); pure host
> tests enumerate directly on the host without `-t <target>`
> (`fx test --host <selection> --no-preflight --list`).

#### D. Add a test to your build
If a test is not currently in your build configuration, add it using the command
that matches its category:

- **Device tests** (and any separate target-side packages used by an E2E test):

  ```bash
  fx add-test //path/to/test:target_name
  ```

  This adds the GN label to `target_labels` in `args.gn`.

- **Pure host tests and host-driven E2E tests**:

  ```bash
  fx add-host-test //path/to/test:target_name
  ```

  This adds the GN label to `host_labels` in `args.gn` (requires a GN `//...`
  label, not `@//...`). Adding a host or E2E test with `fx add-test` builds it
  for the Fuchsia target toolchain instead of the host toolchain and will fail.
  Bazel `host_test()` and `fx_test()` targets do not need `fx add-host-test` or
  a `bazel_test_suite` wrapper: `fx test` discovers and runs them directly by
  `@//...` or `//...` label.

#### E. Build host-side targets explicitly (optional)
`fx test` runs `fx build` automatically unless `--no-build` is passed. When
building host targets explicitly beforehand, place `--host` **before** a target
label (`//...` for GN `--toolchain=host`, `@//...` for Bazel `--config=host`):

```bash
fx build --host //path/to/test:target_name
fx build --host @//path/to/bazel_test:target_name
```

### 2. Run the test and save outputs
Follow these guidelines based on the test category:

- **Always pass `--no-preflight` and `--simple`**: Applies to all tests to skip
  verbose preflight checks and minimize console verbosity.
- **Device tests and host-driven E2E tests**:
  - **Specify the target device (`fx -t <target>`)**: Always start your own
    emulator or pass an existing device name to `fx -t <target>` to skip
    searching for available devices.
  - **Run `fx serve --background`**: Keeps the package server running in the
    background and avoids per-run startup overhead.
  - **Pass `--e2e` (or `--only-e2e`) for host-driven E2E tests** (without
    `--host`): E2E tests are skipped unless `--e2e` or `--only-e2e` is passed.
- **Pure host tests**:
  - **Do NOT pass `-t <target>` or start an emulator/QEMU**: Pure host tests run
    directly on the host.
  - Pass `--host` when you want to restrict selection to host tests.

Define a unique temporary directory for logs and artifacts:

```bash
TEST_RUN_DIR="out/tmp_test_runs/run_$(date +%s)"
mkdir -p "$TEST_RUN_DIR"
```

Run device tests or host-driven E2E tests (adding `--e2e` for E2E):

```bash
fx -t <target> test <test_name_or_selector> --no-preflight --simple --no-timestamp-artifacts --outdir "$TEST_RUN_DIR" --logpath "$TEST_RUN_DIR/log.json.gz" [extra_flags]
```

Run pure host tests without `-t <target>`:

```bash
fx test --host <test_name_or_selector> --no-preflight --simple --no-timestamp-artifacts --outdir "$TEST_RUN_DIR" --logpath "$TEST_RUN_DIR/log.json.gz" [extra_flags]
```

#### Common extra flags

- `--no-preflight`: Always pass this flag to skip verbose preflight device and
  emulator checks for faster execution.
- `--no-build`: Skip the incremental build phase if you are positive the binary
  is already up-to-date.
- `--host`: Only run pure host tests (opposite of `--device`; cannot be combined
  with `--e2e` or `--only-e2e`).
- `--e2e`: Run selected host-driven end-to-end tests (required for E2E tests).
- `--only-e2e`: Only run end-to-end tests (implies `--e2e`).
- `--test-filter <pattern>`: Filter test cases across device tests, pure host
  tests (Rust, Go, C++ GTest/`zxtest`/`gunit`, Python `unittest.main`), and
  Mobly E2E tests (supports `*`/`?` globs, substrings on host/E2E tests, and
  `--test-filter=-<pattern>` exclusions, for example `--test-filter
  "hello_tests::my_test"`). Only custom host executables that do not support
  `--test-filter` need runner-specific flags after `--`.
- `--count <number>`: Execute each test case multiple times (ideal for
  reproducing flaky test behaviors).
- `-f` or `--fail`: Stop executing immediately after the first failed test
  suite.
- `--min-severity-logs <level>`: Modify minimum log severity level emitted by
  components during the test (for example, `--min-severity-logs DEBUG`).

### 3. Decompress the event log
The structured event log file generated by `--logpath` is compressed with gzip.
Decompress it for analysis:

```bash
gzip -cd "$TEST_RUN_DIR/log.json.gz" > "$TEST_RUN_DIR/log.json"
```

### 4. Process and analyze test results
Use the following `jq` recipes to inspect the test run events in `log.json`:

#### A. List all executed suites and their statuses

```bash
jq -s 'group_by(.id)[] | {name: (map(.payload.test_suite_started.name) | map(select(. != null)) | .[0]), status: (map(.payload.test_suite_ended.status) | map(select(. != null)) | .[0])} | select(.name != null)' "$TEST_RUN_DIR/log.json"
```

#### B. Find only failed test suites

```bash
jq -s 'group_by(.id)[] | {name: (map(.payload.test_suite_started.name) | map(select(. != null)) | .[0]), status: (map(.payload.test_suite_ended.status) | map(select(. != null)) | .[0])} | select(.name != null and .status == "FAILED")' "$TEST_RUN_DIR/log.json"
```

#### C. Extract and symbolize output (stdout/stderr) of failed suites
This query locates the child execution tasks of any failed suites and retrieves
their stdout/stderr stream, piping it to `fx ffx debug symbolize` to resolve any
backtraces automatically:

```bash
jq -r -s '
  (map(select(.payload.test_suite_started != null)) | map({key: (.id|tostring), value: .payload.test_suite_started.name}) | from_entries) as $suite_names |
  (map(select(.payload.test_suite_ended.status == "FAILED")) | map({key: (.id|tostring), value: true}) | from_entries) as $failed_suites |
  (map(select(.payload.program_execution != null and ($failed_suites[.parent|tostring] == true))) | map({key: (.id|tostring), value: .parent}) | from_entries) as $exec_parents |
  (map(select(.payload.program_output != null and ($exec_parents[.id|tostring] != null)))) as $outputs |
  ($outputs | group_by(.id))[] |
  (.[0].id | tostring) as $exec_id |
  ($exec_parents[$exec_id] | tostring) as $suite_id |
  $suite_names[$suite_id] as $suite_name |
  "#### Suite: \($suite_name)\n\n```\n" + (map(.payload.program_output.data) | join("")) + "\n```\n"
' "$TEST_RUN_DIR/log.json" | fx ffx debug symbolize
```

#### D. Read per-case `output_summary.json` (when available)
Tests executed via `test-pilot` (including on-device component tests, with
rollout to additional test types underway) write an `output_summary.json` file
in `TestResult` format inside a numbered subdirectory of `--outdir` (for
example, `$TEST_RUN_DIR/0/output_summary.json`). Not all host or E2E tests
produce `output_summary.json` yet; use the `log.json` queries in 4.A-C when it
is absent. When present, extract per-case results with:

```bash
for summary in "$TEST_RUN_DIR"/*/output_summary.json; do
  [ -f "$summary" ] || continue
  echo "=== $summary ==="
  jq -r 'if (.cases // []) == [] then "  (no cases; exit_code=\(.exit_code), failure=\(.failure_reason.errors[0].message // .failure_reason // "none"))" else (.cases[] | "  - \(if (.display_name // "") != "" then .display_name else .case_name end) (\(.status))") end' "$summary"
done
```

### 5. Clean up temporary files
After completing your analysis and extracting any needed information, remove the
temporary directory to keep the workspace clean:

```bash
rm -rf "$TEST_RUN_DIR"
```
