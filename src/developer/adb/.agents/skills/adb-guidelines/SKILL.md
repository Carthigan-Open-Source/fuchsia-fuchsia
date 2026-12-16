---
name: adb-guidelines
description: >
  Authors and reviews Fuchsia ADB, usb-adb-function, Starnix FunctionFS and
  adb_proxy, Honeydew ADB transport, AndroidDevice, and ADB end-to-end changes
  for protocol framing, composite-device blast radius, bulk throughput, wake
  accounting, and host transport resilience. Use when editing or reviewing ADB
  code or ADB E2E tests across fuchsia.git and vendor/google. Do NOT use as a
  standalone review orchestrator (use /review instead), for general USB
  controller or PHY rules (use usb-guidelines), or for general C++, Rust,
  Python, or Starnix style covered by dedicated language skills.
---

# Fuchsia ADB guidelines

Apply these rules when authoring or reviewing Fuchsia ADB components
(`src/developer/adb/`), `sdk/fidl/fuchsia.hardware.adb/`, Starnix FunctionFS and
`adb_proxy`, Honeydew ADB transport and `AndroidDevice`, and ADB end-to-end
tests.

Defer general C++, Rust, Python, Starnix kernel core, Lacewing, and USB
controller/DMA rules to their dedicated skills (see
[usb-guidelines](/src/devices/usb/.agents/skills/usb-guidelines/SKILL.md) when
touching `usb-adb-function`).

## Protocol framing and packet boundaries

- **Validate before allocating:** Validate ADB wire message headers before
  allocating or resizing payload buffers, and check all byte-offset pointer
  arithmetic using byte-typed pointers (`uint8_t*`) rather than struct-pointer
  arithmetic.
- **Handle split and concatenated transfers:** Preserve packet boundaries across
  USB bulk transfers that split a header or payload across multiple packets or
  pack a trailing ADB header into the remainder of the previous transfer.
- **MPS-multiple and ZLP bulk reads:** Size host-side bulk IN continuation reads
  cleanly for the remaining expected payload length so transfers aligned to the
  endpoint maximum packet size do not stall waiting for a zero-length packet
  that the peer does not send.

## Composite-device blast radius

- **Protect sibling USB functions:** `usb-adb-function` shares the composite USB
  device with CDC Ethernet, USB-VSOCK, and other functions. Avoid resetting or
  deconfiguring the entire composite USB gadget during routine or idle ADB
  session recovery (such as a new `A_CNXN` handshake), or issuing redundant
  unguarded `Deconfigure()` calls outside the serialized teardown path; prefer
  in-place session reset unless endpoints are genuinely wedged.
- **Trace neighbor recovery:** When changing `adbd`, `usb-adb-function`, or
  FunctionFS teardown, verify that restarting `adbd` or reconnecting host ADB
  re-synchronizes state cleanly without leaking stale-session packets onto the
  next session.

## Bulk throughput

- **Measure before and after:** Changes on bulk TX or RX paths (`adb`,
  `usb-adb-function`, or FunctionFS) must avoid throughput regressions; follow
  the `--adb -p` before/after comparison and `Test:` recording procedure in
  [adb-change-verification](/src/developer/adb/.agents/skills/adb-change-verification/SKILL.md#record-verification-evidence)
  (checked during review by
  [usb-review-test-evidence](/src/devices/usb/.agents/skills/usb-review-test-evidence/SKILL.md)).

## Wake-event accounting

- **Keep wake counters balanced 1:1:** Ensure wake-event increments and
  decrements match 1:1 across inbound events, successful replies, transport
  errors, and disconnect/teardown paths so counters never underflow or leak
  wakeup sources. Avoid introducing arbitrary idle-timer wake workarounds where
  connection-scoped state tracks activity accurately.

## Host-side ADB transport resilience

- **Avoid disruptive global server kills:** Do not call `adb kill-server`
  unconditionally in automated test or recovery loops; abrupt bulk endpoint
  teardown on shared host controllers can leave devices unprobed for tens of
  seconds.
- **Prevent orphaned servers and unbounded waits:** Ensure test-managed ADB
  server subprocesses are reliably cleaned up on failure or crash so orphaned
  processes do not hold USB interfaces (`EBUSY`), and bind `adb wait-for-device`
  calls with explicit timeouts rather than waiting indefinitely.
- **Pre-filter discovery and bound bulk I/O:** Pre-filter host USB devices via
  sysfs where applicable to avoid cross-port USB device-lock stalls on multi-DUT
  hosts, drain unread bulk IN packets when resetting, and keep bulk write
  timeouts bounded.

## Do not flag

- Intentional USB reset recovery paths in `usb-adb-function` that trigger only
  when active RX or TX endpoints are genuinely wedged.
- Dedicated server-restart stress tests whose explicit purpose is testing an
  isolated ADB server restart.
- Pre-existing wake-timeout logic in untouched lines of FunctionFS.
- General C++, Rust, Python, Starnix, or Lacewing style already owned by other
  review skills.

## Further reading

- [adb-change-verification](/src/developer/adb/.agents/skills/adb-change-verification/SKILL.md)
- [usb-guidelines](/src/devices/usb/.agents/skills/usb-guidelines/SKILL.md)
- [usb-review-test-evidence](/src/devices/usb/.agents/skills/usb-review-test-evidence/SKILL.md)
