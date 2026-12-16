# USB and ADB end-to-end tests

## Before landing a USB, USB-VSOCK, or ADB change

Run the affected end-to-end tests before landing, either at desk or on infra:

```sh
# With a device on your desk:
./src/tests/end_to_end/usb/run_all_usb_tests_at_desk.sh -t <device-name>

# Without a device, on infra (prints the LUCI build URL):
./src/tests/end_to_end/usb/run_all_usb_tests_at_desk.sh --test-remote -b <builder> --usb -m 5
./src/tests/end_to_end/usb/run_all_usb_tests_at_desk.sh --test-remote -b <builder> --adb -m 5
```

Record the result on the `Test:` line of the commit message. See
[usb-change-verification](/src/devices/usb/.agents/skills/usb-change-verification/SKILL.md)
and
[adb-change-verification](/src/developer/adb/.agents/skills/adb-change-verification/SKILL.md)
for which suite to run, overlap paths that need both sets, and when to repeat
runs with `-m` (`--multiply`).

## Running `usb_virtual_disconnect_test` and `usb_reset_test` at desk

The runner script verifies that a Fuchsia USB device is attached, configures
one-time host `udev` rules, adds
`//src/tests/end_to_end/usb:usb_virtual_disconnect_test` to the build graph if
missing, and executes `fx test`:

```sh
./src/tests/end_to_end/usb/lib/disconnect/run_usb_virtual_disconnect_test_at_desk.sh
```

To target a specific device or pass extra flags through to `fx test` (for
example, `--test-filter` to run a single iteration instead of all 10):

```sh
./src/tests/end_to_end/usb/lib/disconnect/run_usb_virtual_disconnect_test_at_desk.sh \
  -t <device-name> -- --test-filter test_usb_disconnect_1
```

To reset the device's USB port with the `USBDEVFS_RESET` ioctl instead of
toggling its USB `authorized` attribute, run `usb_reset_test` with
`--mode reset`:

```sh
./src/tests/end_to_end/usb/lib/disconnect/run_usb_virtual_disconnect_test_at_desk.sh \
  --mode reset
```

Both tests also run as part of the stress suite in
`./src/tests/end_to_end/usb/run_all_usb_tests_at_desk.sh` (`-s` or the
default selection), which configures the same `udev` rules before running
them.
