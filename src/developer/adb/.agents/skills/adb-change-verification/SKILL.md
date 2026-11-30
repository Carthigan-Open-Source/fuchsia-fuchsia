---
name: adb-change-verification
description: >
  Verifies changes to Fuchsia ADB, FunctionFS, adb_proxy, Honeydew ADB
  transport, or Honeydew AndroidDevice by running ADB end-to-end tests at desk
  or on infra before landing. Use when verifying CLs under src/developer/adb,
  src/starnix/modules/functionfs, src/starnix/tools/adb_proxy, Honeydew ADB
  transport or android_device.py, or ADB tests in src/tests/end_to_end/usb. Do
  NOT use for USB-only changes (use usb-change-verification), code reviews
  (use /review), or pure docs/OWNERS edits.
---

# ADB change verification

Not all ADB end-to-end tests run in default CQ, and regressions in reboot,
root/unroot, or `adbd` restart paths often fail only a small fraction of runs.
Run the affected hardware E2E tests before sending an ADB CL for review.

## Pick tests by changed path

| Changed path | Tests to run |
| :--- | :--- |
| [`src/developer/adb/`](/src/developer/adb/), except `usb-adb-function` | ADB |
| [`usb-adb-function`](/src/developer/adb/drivers/usb-adb-function/) | ADB **and** USB |
| [`src/starnix/modules/functionfs/`](/src/starnix/modules/functionfs/), [`src/starnix/tools/adb_proxy/`](/src/starnix/tools/adb_proxy/) | ADB |
| [Honeydew ADB transport](/src/testing/end_to_end/honeydew/honeydew/transports/adb/) | ADB |
| [`android_device.py`](/src/testing/end_to_end/honeydew/honeydew/device_classes/android_device.py) | ADB |
| `*adb*` tests and libs in [`src/tests/end_to_end/usb/`](/src/tests/end_to_end/usb/) | ADB |
| Vendor hermetic or E2E ADB tests | ADB |

`usb-adb-function` also requires USB tests because the ADB function shares the
USB composite device with CDC Ethernet, USB-VSOCK, and other functions.
Resetting or deconfiguring the composite device during ADB recovery can drop
sibling transports, which only the USB tests catch. See
[usb-change-verification](/src/devices/usb/.agents/skills/usb-change-verification/SKILL.md).

Pure documentation, comment, `OWNERS`, or unit-test-only changes need no
on-device run.

## Run tests on infra or at desk

#### **If** no device is attached at desk:

`--test-remote` wraps `fx test-remote`, which is not present in every checkout;
confirm it with `fx test-remote --help`, and otherwise run at desk. Find a
builder with `fx test-remote --list-builders`, then run
[`run_all_usb_tests_at_desk.sh`](/src/tests/end_to_end/usb/run_all_usb_tests_at_desk.sh)
with `--test-remote` (which builds local changes across `fuchsia.git` and vendor
repos, filters preset suites to tests available on that builder, and prints the
LUCI build URL):

```posix-terminal
./src/tests/end_to_end/usb/run_all_usb_tests_at_desk.sh --test-remote -b <builder> --adb -m 5
# usb-adb-function driver:
./src/tests/end_to_end/usb/run_all_usb_tests_at_desk.sh --test-remote -b <builder> --adb --usb -m 5
# ADB throughput changes: add -p (selects adb_throughput_test / adb_throughput_large_test)
```

Pass `-y` (`--yes`) in non-interactive shells to forward `--auto-confirm` to `fx
test-remote`, or set `FUCHSIA_USB_REMOTE_BUILDER` to omit `-b`. `--test-remote`
exits after scheduling the LUCI build; check the printed Buildbucket URL (or `bb
get <build_id>`) to confirm the tests pass. Use `-m 5` or more for reboot,
root/unroot, `adbd` restart, or health-check changes, and 10 or more when adding
or updating E2E tests.

#### **Otherwise** (a device is attached at desk):

```posix-terminal
fx -t <device> test --e2e \
  //src/testing/end_to_end/honeydew/honeydew/transports/adb/tests/functional_tests:adb_test
./src/tests/end_to_end/usb/run_all_usb_tests_at_desk.sh -t <device> --adb
# usb-adb-function driver:
./src/tests/end_to_end/usb/run_all_usb_tests_at_desk.sh -t <device> --adb --usb
```

When editing `android_device.py`, also run
`//src/testing/end_to_end/honeydew/honeydew/device_classes/tests/functional_tests:android_device_test`.
Add `-p` (`--adb -p`) for ADB throughput changes (`--adb` runs all ADB stress
and restart stress suites; `-s` omits the two restart stress tests and also runs
unrelated USB stress suites).

## Record verification evidence

Record the command and outcome on the `Test:` line of the commit message (for
`--test-remote`, confirm the LUCI build succeeded first and include the
Buildbucket URL):

```text
# Infra (--test-remote):
Test: run_all_usb_tests_at_desk.sh --test-remote -b <builder> --adb -m 5, all passed:
  https://ci.chromium.org/b/<build-id>

# At desk:
Test: fx -t <device> test --e2e //src/testing/end_to_end/honeydew/honeydew/transports/adb/tests/functional_tests:adb_test
  and run_all_usb_tests_at_desk.sh -t <device> --adb (all passed)
```

## Common pitfalls

- In `--test-remote` mode, bare `--test adb_test` matches both unit tests and
  `adb_test_no_root_unroot`; use `functional_tests/adb_test.sh` (or the full GN
  target label with `fx test`) to target the E2E suite.
- For shared `--test-remote` and `fx test-remote` caveats (builder tier
  filtering, `out/test_remote` restore, and `--skip-set`), see
  [usb-change-verification](/src/devices/usb/.agents/skills/usb-change-verification/SKILL.md#common-pitfalls).

## Further reading

- [usb-change-verification](/src/devices/usb/.agents/skills/usb-change-verification/SKILL.md)
- [fx-test-remote](/.agents/skills/fx-test-remote/SKILL.md)
- [Commit message
  options](/docs/development/source_code/commit_message_options.md)
