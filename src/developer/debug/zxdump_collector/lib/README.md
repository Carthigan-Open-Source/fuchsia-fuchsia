<!--* freshness: { reviewed: '2026-12-09' } *-->

# Zxdump Collector Library (`//src/developer/debug/zxdump_collector/lib`)

`zxdump_collector` is a standalone Zircon library for collecting zstd-compressed
process cores and job archives. It reuses
`//src/developer/debug/debug_agent:zircon_utils` without depending on
`debug_agent:lib`, `debug/shared`, or Crashpad.

## Interface

Public headers expose these functions and types in `namespace zxdump_collector`:

- `StreamZxdump` (`zxdump_collector.h`): Collects a Zircon process core or job
  archive in a single pass and streams level-1 zstd compressed bytes into a
  `zx::socket`.
- `ClassifyAspaces`, `IsSharedChildMapping`, `ExtractRestrictedStateAddrs`,
  `GetStackPointer`, `IsRelroMapping`, `HasMatchingLoadMappings`,
  `ShouldDumpWritableMapping`, `FindSharedOwner` (`zxdump_collector.h`): Pure
  helpers that classify shared address spaces and filter memory segments.
- `ZxdumpSuspender` (`zxdump_suspender.h`): Suspends a single process or all
  direct processes of a job using raw `zx::suspend_token` handles, waits for
  threads to become quiescent, and releases tokens in priority order
  (`starnix_kernel` first) on destruction.

## Invariants

- **No `debug_agent:lib` dependency**: `//src/developer/debug/zxdump_collector/lib`
  depends only on `//src/developer/debug/debug_agent:zircon_utils` plus Zircon,
  `zxdump`, `zstd`, and `syslog` libraries.
- **Dual Bazel/GN build definitions**: Never hand-edit `BUILD.gn` below the
  `BAZEL2GN SENTINEL` marker. Update `BUILD.bazel` and run
  `fx bazel2gn -d src/developer/debug/zxdump_collector/lib`.

## Side Effects

- Suspends and resumes threads of target processes via `zx::suspend_token` and
  reads target thread registers, restricted-state VMOs, and virtual memory.
- Writes compressed zstd frames synchronously to the caller's `zx::socket`.

## Verification

Run these commands to build and test `zxdump_collector`:

- Build: `fx build //src/developer/debug/zxdump_collector/lib //src/developer/debug/zxdump_collector/lib:tests`
- Test: `fx test //src/developer/debug/zxdump_collector/lib:tests`
