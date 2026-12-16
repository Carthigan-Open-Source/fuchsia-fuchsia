# USB agent guide

When modifying code in this directory:

- Follow [usb-guidelines](/src/devices/usb/.agents/skills/usb-guidelines/SKILL.md)
  for USB driver, DMA, teardown, spec/databook/reference-implementation parity,
  power, and testing invariants.
- Run the affected USB end-to-end tests (and ADB tests for shared peripheral
  paths such as `usb-peripheral`, `dwc2`, `dwc3`, or USB PHY) before sending a
  change for review using
  [usb-change-verification](/src/devices/usb/.agents/skills/usb-change-verification/SKILL.md).
- For conceptual USB driver architecture docs, see
  [`docs/development/drivers/driver_guides/usb/`](/docs/development/drivers/driver_guides/usb/concepts/overview.md).
