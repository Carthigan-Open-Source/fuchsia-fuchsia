# In-Tree WLAN E2E & Lacewing Tests

This directory contains host-driven WLAN end-to-end (E2E) tests. See [`README.md`](./README.md) for product bundles and local execution commands, and `//src/connectivity/wlan/AGENTS.md` for stack-wide guidance.

## Test Cancelation & Infra Rules
- **No runtime skips or `setup_class` class aborts:** Never call `asserts.skip` / `asserts.skip_if` for missing lab hardware (enforce testbed splits via GN test groups and environments instead), and raise `signals.TestError` (never `TestAbortClass`) in `setup_class`.
- **CI tiers:** Stage new or substantially rewritten E2E suites in `*_fyi` in `test_lists.gni` until proven stable.
