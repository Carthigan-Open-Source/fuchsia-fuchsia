# USB and ADB end-to-end tests agent guide

This directory holds both USB and ADB end-to-end tests. Before sending a change
for review, run the affected suite:

- USB tests and libraries:
  [usb-change-verification](/src/devices/usb/.agents/skills/usb-change-verification/SKILL.md).
- ADB tests and libraries (`*adb*`):
  [adb-change-verification](/src/developer/adb/.agents/skills/adb-change-verification/SKILL.md).

Both use `./src/tests/end_to_end/usb/run_all_usb_tests_at_desk.sh --test-remote`
(`--usb`, `--adb`) on infra, or
`./src/tests/end_to_end/usb/run_all_usb_tests_at_desk.sh` with a device at desk.
