# ADB agent guide

When modifying code in this directory:

- Follow [adb-guidelines](/src/developer/adb/.agents/skills/adb-guidelines/SKILL.md)
  for ADB framing, composite-device blast radius, bulk throughput, wake accounting,
  and host transport invariants (and
  [usb-guidelines](/src/devices/usb/.agents/skills/usb-guidelines/SKILL.md)
  when editing `drivers/usb-adb-function/`).
- Run the affected ADB end-to-end tests (and USB tests for `usb-adb-function`)
  before sending a change for review using
  [adb-change-verification](/src/developer/adb/.agents/skills/adb-change-verification/SKILL.md).
