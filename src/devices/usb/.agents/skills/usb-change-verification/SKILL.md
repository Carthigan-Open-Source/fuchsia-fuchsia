---
name: usb-change-verification
description: >
  Verifies changes to the Fuchsia USB stack, USB-VSOCK, FFX-over-USB, or USB
  end-to-end tests by running peripheral-mode hardware E2E suites at desk or
  on infra, or host-mode driver tests, before landing. Use when verifying CLs
  under src/devices/usb, USB function or class drivers, USB-VSOCK or FFX USB
  transports, Honeydew USB/fastboot/power-hub code, vendor USB drivers, or
  non-ADB tests in src/tests/end_to_end/usb. Do NOT use for ADB-only changes
  (use adb-change-verification), code reviews (use /review), or pure
  docs/OWNERS edits.
---

# USB change verification

Not all USB end-to-end tests, ASan/HWASan builds, or hardware builders run in
default CQ, and some regressions fail only a small fraction of runs. Run the
affected hardware E2E tests before sending a USB CL for review.

## Pick tests by changed path

| Changed path | Mode | Verification |
| :--- | :--- | :--- |
| Shared peripheral path: [`usb-peripheral`](/src/devices/usb/drivers/usb-peripheral/), [`dwc2`](/src/devices/usb/drivers/dwc2/), [`dwc3`](/src/devices/usb/drivers/dwc3/), USB PHY, and Type-C or TCPC drivers (such as `fusb302`) | Peripheral | USB **and** ADB E2E |
| Peripheral function drivers: `usb-fastboot-function`, `usb-cdc-function`, `usb-ncm-function`, `rndis-function`, `ums-function`, `usb-zero-function`, `usb-hid/function` | Peripheral | USB E2E |
| USB-VSOCK and FFX-over-USB (`src/developer/remote-control/usb/`, `src/developer/lib/usb_vsock/`, `src/developer/ffx/` USB/VSOCK paths, `src/lib/usb_rs/`, USB changes in `honeydew/transports/ffx/`) | Peripheral | USB **and** FFX/VSOCK E2E |
| Honeydew USB/fastboot (`affordances/usb/`, `transports/fastboot/`, `auxiliary_devices/usb_power_hub/`) | Peripheral | USB E2E |
| [`src/tests/end_to_end/usb/`](/src/tests/end_to_end/usb/) (non-ADB tests and libs) | Peripheral | USB E2E |
| Host stack and class drivers: `xhci`, `usb-bus`, `usb-hub`, `usb-composite`, `usb-mass-storage`, `usb-hid`, `usb-audio`, `usb_video`, `usb-cdc-ecm`, `usb-cdc-acm`, `rndis-host` | Host | [Host-mode verification](#verify-host-mode-changes) |
| Vendor USB, PHY, and TCPC drivers | Either | Same as matching row above |

The shared peripheral path also requires ADB tests because the ADB function
shares the peripheral controller and PHY with CDC Ethernet, VSOCK, and other
functions. See
[adb-change-verification](/src/developer/adb/.agents/skills/adb-change-verification/SKILL.md).
For USB-VSOCK and FFX-over-USB changes, when no dedicated FFX/VSOCK E2E target
is enabled for the changed component, run `--usb` (including
`usb_config_switch_test`) and record what FFX/VSOCK unit or manual verification
ran on `Test:`.

Pure documentation, comment, `OWNERS`, or unit-test-only changes need no
on-device run.

## Run tests on infra or at desk

#### **If** no device is attached at desk:

`--test-remote` wraps `fx test-remote`, which is not present in every checkout;
confirm it with `fx test-remote --help`, and otherwise run at desk or add
hardware builders through Gerrit **Choose Tryjobs**. Find a builder with `fx
test-remote --list-builders`, then run
[`run_all_usb_tests_at_desk.sh`](/src/tests/end_to_end/usb/run_all_usb_tests_at_desk.sh)
with `--test-remote` (which builds local changes across `fuchsia.git` and vendor
repos, filters preset suites to tests available on that builder, and prints the
LUCI build URL):

```posix-terminal
./src/tests/end_to_end/usb/run_all_usb_tests_at_desk.sh --test-remote -b <builder> --usb -m 5
# Shared peripheral path:
./src/tests/end_to_end/usb/run_all_usb_tests_at_desk.sh --test-remote -b <builder> --usb --adb -m 5
# USB-VSOCK / FFX-over-USB (add --test <ffx-vsock-target> when a dedicated E2E target is enabled):
./src/tests/end_to_end/usb/run_all_usb_tests_at_desk.sh --test-remote -b <builder> --usb --test <ffx-vsock-target> -m 5
```

Pass `-y` (`--yes`) in non-interactive shells to forward `--auto-confirm` to `fx
test-remote`, or set `FUCHSIA_USB_REMOTE_BUILDER` to omit `-b`. For core
controller, bus, or lifecycle refactors that can affect sanitizer or hardware
builders outside default CQ, also include those builders via Gerrit **Choose
Tryjobs** or `Cq-Include-Trybots:` (see [Commit message
options](/docs/development/source_code/commit_message_options.md#cq-include-trybots)).
`--test-remote` exits after scheduling the LUCI build; check the printed
Buildbucket URL (or `bb get <build_id>`) to confirm the tests pass. Use `-m 5`
or more for reset, disconnect, re-enumeration, suspend, or role-switch changes,
and 10 or more when adding or updating E2E tests.

#### **Otherwise** (a device is attached at desk):

```posix-terminal
./src/tests/end_to_end/usb/run_all_usb_tests_at_desk.sh -t <device> --usb
# Shared peripheral path:
./src/tests/end_to_end/usb/run_all_usb_tests_at_desk.sh -t <device> --usb --adb
fx -t <device> test --e2e \
  //src/testing/end_to_end/honeydew/honeydew/transports/adb/tests/functional_tests:adb_test
```

For Honeydew USB, fastboot, or power-hub changes, also run the matching target
with `fx -t <device> test --e2e`:
`//src/testing/end_to_end/honeydew/honeydew/affordances/usb/tests/functional_tests:usb_test`,
`//src/testing/end_to_end/honeydew/honeydew/transports/fastboot/tests/functional_tests:fastboot_test`,
or
`//src/testing/end_to_end/honeydew/honeydew/auxiliary_devices/usb_power_hub/tests/functional_tests:test_usb_power_hub_using_dmc`.

## Verify host-mode changes

The suites in `//src/tests/end_to_end/usb` run the device in peripheral mode
only, so they do not exercise host controllers, hubs, or host class drivers. For
host-mode changes:

- Run the `tests` group of each changed driver, which holds its unit tests and,
  for class drivers, its `usb-virtual-bus` integration tests (for example `fx
  test usb-hid-test-package ums-integration-test usb-cdc-ecm-integration-test`).
- For `xhci`, `usb-bus`, `usb-hub`, or `usb-composite` changes, also add a
  hardware builder that has a USB host controller through Gerrit **Choose
  Tryjobs** or `Cq-Include-Trybots:` so the change runs against a physical
  controller.
- When a device with a host port is at desk, attach a real USB device and
  confirm that it enumerates (`lsusb`) and that its class driver binds.

Record which of these ran on the `Test:` line.

## Record verification evidence

For on-device runs, `--test-remote` runs, and tryjobs, inspect device syslog and
serial logs against baseline for **any changes** in `WARN`/`ERROR` behavior (not
just pass/fail and not only newly introduced log lines), checking whether
existing warnings/errors fire more often, shift signatures or severity, cause
noisy retry bursts, or accidentally drop a fault log that should remain visible.
Record the command, log comparison, and outcome on the `Test:` line of the
commit message (for `--test-remote`, confirm the LUCI build succeeded first and
include the Buildbucket URL):

```text
# Infra (--test-remote):
Test: run_all_usb_tests_at_desk.sh --test-remote -b <builder> --usb -m 5, all passed (no WARN/ERROR regressions in syslog/serial):
  https://ci.chromium.org/b/<build-id>

# At desk:
Test: run_all_usb_tests_at_desk.sh -t <device> --usb (all passed; no WARN/ERROR regressions in syslog/serial)

# Host-mode:
Test: fx test usb-hid-test-package (all passed); verified lsusb enumeration at desk
```

## Common pitfalls

- `fx test-remote --test` matches normalized substrings against both test names
  and labels; qualify Honeydew targets with `functional_tests/` (for example,
  `functional_tests/usb_test.sh`) so unit tests are not pulled in.
- `fx test-remote` switches the active build directory to `out/test_remote`
  while it runs. Restore the previous directory with `fx use <dir>` if
  interrupted.
- Infra splits tests across builder tiers (stable, postsubmit, staging). Preset
  flags (`--usb`, `--adb`, `-p`) automatically filter to tests present in the
  selected builder's `tests.json` and print skipped tests from other tiers. To
  run a skipped test, select the builder tier that includes it, or edit
  `out/test_remote/args.gn`, run `fx --dir out/test_remote gen`, and rerun with
  `--skip-set` (note that `//src/tests/end_to_end/usb:tests` does not include
  Honeydew functional tests).
- Physical disconnect tests (`usb_disconnect_test`, `usb_mdns_hotplug_test`)
  require a controllable USB power hub at desk, whereas
  `usb_virtual_disconnect_test` and `usb_reset_test` emulate disconnect/reset
  over Linux sysfs `authorized` or `USBDEVFS_RESET` via host `udev` rules
  (configured by `run_all_usb_tests_at_desk.sh`). All of them run without extra
  setup on infra.

## Further reading

- [usb-guidelines](/src/devices/usb/.agents/skills/usb-guidelines/SKILL.md)
- [usb-review-test-evidence](/src/devices/usb/.agents/skills/usb-review-test-evidence/SKILL.md)
- [adb-change-verification](/src/developer/adb/.agents/skills/adb-change-verification/SKILL.md)
- [fx-test-remote](/.agents/skills/fx-test-remote/SKILL.md)
- [Commit message
  options](/docs/development/source_code/commit_message_options.md)
