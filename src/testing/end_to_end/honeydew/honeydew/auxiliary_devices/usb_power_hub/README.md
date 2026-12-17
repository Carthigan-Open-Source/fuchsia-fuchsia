# USB Power Hub Implementations

`UsbPowerHub` (`usb_power_hub.py`) provides a common interface to cut and
restore USB power/data connectivity (`power_off()` and `power_on()`).

## DMC (`UsbPowerHubUsingDmc`)

`UsbPowerHubUsingDmc` delegates `power_off()`, `power_on()`, and
`set_usb_role()` to the Fuchsia Infra lab `dmc` CLI (located via `DMC_PATH`).
It is intended for infra labs rather than local desk setups.

In infra, `InfraDriver` automatically populates the `UsbPowerHub.from_config()`
entry (`hardware` kwargs + `implementation` `module`/`class`) when `DMC_PATH`
is set:

```json
{
  "auxiliary_devices": {
    "usb_power_hub": {
      "hardware": {
        "device_name": "fuchsia-device-name"
      },
      "implementation": {
        "module": "honeydew.auxiliary_devices.usb_power_hub.usb_power_hub_using_dmc",
        "class": "UsbPowerHubUsingDmc"
      }
    }
  }
}
```

Any external `UsbPowerHub` implementation (for example, downstream local hubs)
follows this same `hardware` / `implementation` schema resolved by
`UsbPowerHub.from_config()`.

## Cable-Breaker (`UsbPowerHubUsingCableBreaker`)

`UsbPowerHubUsingCableBreaker` uses the device-side `usb-cli cable-breaker`
command (which opens/closes USB Type-C CC1/CC2 lines via `core/usb-policy`)
instead of an external USB power hub like Cambrionix or DMC.

### Configuration

Enable cable-breaker in `honeydew_config` (for example in `BUILD.gn` or via
`honeydew.create_device(..., config=...)`):

```json
{
  "auxiliary_devices": {
    "usb_power_hub": {
      "use_cable_breaker": true,
      "reconnect_duration_sec": 10
    }
  }
}
```

Or in a Mobly testbed YAML file under `Controllers.FuchsiaDevice` (forwarded
into `honeydew_config["auxiliary_devices"]` by
`mobly_controller/fuchsia_device.py`):

```yaml
TestBeds:
  - Name: MyTestbed
    Controllers:
      FuchsiaDevice:
        - name: "fuchsia-device-name"
          auxiliary_devices:
            usb_power_hub:
              use_cable_breaker: true
              reconnect_duration_sec: 10
```

> **Note:** `reconnect_duration_sec` is required when calling `power_off()`
> without serial; if serial is configured, or if callers only use
> `power_off_for(duration)`, `reconnect_duration_sec` can be omitted.

### Transport Selection (Serial vs. FFX Fallback)

* **Serial available (`serial_socket` configured):**
  * `power_off()` runs `usb-cli cable-breaker` over serial and keeps USB
    disconnected indefinitely until `power_on()` runs.
  * `power_on()` runs `usb-cli cable-breaker --reconnect` over serial.
  * `power_off_for(duration)` runs
    `usb-cli cable-breaker --duration <duration> --wait` over serial so the
    device sleeps and restores USB before returning.
  * `reconnect_duration_sec` is optional and ignored when serial is present.
* **Serial unavailable (FFX-only fallback):**
  * Because breaking USB also severs USB-backed FFX connections (both
    FFX-over-CDC Ethernet and FFX-over-VSOCK), `--reconnect` cannot be sent
    over FFX while disconnected.
  * `power_off()` runs
    `ffx target shell usb-cli cable-breaker --duration <reconnect_duration_sec>s`
    so the device schedules an automatic wake-alarm reconnect.
  * `reconnect_duration_sec` (a positive integer) is **required** for
    `power_off()` when serial is not available (optional if only calling
    `power_off_for(duration)`) and must exceed the duration the test expects USB
    to stay disconnected. On IP / CDC-Ether targets, `reconnect_duration_sec`
    must be at least `8` seconds (`10` recommended) so FFX half-open socket
    handling (`~3-4s`) and `wait_for_offline()` (`~2s`) finish before the wake
    alarm reconnects USB; USB-CID (`usb:cid`) targets drop immediately and are
    not subject to this minimum.
  * `power_on()` waits until the scheduled `reconnect_duration_sec` deadline
    from `power_off()` has elapsed before returning.
  * `power_off_for(duration)` triggers `--duration <duration>` over FFX and
    sleeps any remaining time until `duration` elapses before returning. Because
    it only returns after USB is restored (callers cannot run
    `wait_for_offline()` in between), it requires at least `4` seconds on IP /
    CDC-Ether targets (`USB-CID` targets have no extra minimum).

### Functional Testing

`UsbPowerHub` functional tests live in
`honeydew/auxiliary_devices/usb_power_hub/tests/functional_tests/`
(`usb_power_hub_test` and `usb_power_hub_test_using_cable_breaker`), covering
`power_off()`/`power_on()`, `power_off_for()`, and `power_off_on()` across DMC,
cable-breaker over serial, and cable-breaker FFX fallback. USB affordance
interactions are tested separately in
`honeydew/affordances/usb/tests/functional_tests/` (`usb_test` and
`usb_test_using_cable_breaker`).
