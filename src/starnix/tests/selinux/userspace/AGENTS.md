# SEStarnix Userspace Tests Agent Guide

See [`README.md`](README.md) for build setup, kernel, and runner options.

## Managing Audit Expectations

Both `sestarnix_userspace_tests` and `sestarnix_userspace_tests_on_linux` check
audit logs against `expectations/audit_success.json` (Linux behavior); track
known Starnix-only divergences in `expectations/audit_failure.json5` instead of
hand-editing `audit_success.json`.

When adding or changing tests:

1. Run the affected tests on Linux (see [`README.md`](README.md)).
2. If audit checks fail, refresh `expectations/audit_success.json` with
   `run_on_linux.py --update-audit-expectations` (pass `--no-kvm` without KVM
   and `-k <pattern>` to scope to modified tests; invoke with
   `FUCHSIA_DIR="$PWD" ./scripts/fuchsia-vendored-python` from the checkout root
   if `fx-env.sh` is not sourced).
3. Re-run both Linux and Starnix suites without `--update-audit-expectations`.
