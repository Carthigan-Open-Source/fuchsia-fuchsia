# BT LE Device Information Service

This example demonstrates how to publish the GATT Device Information Service (DIS). When run, it
adds the service to the local GATT database and responds to peers reading its characteristics.

The example implements the server side of the
[Device Information Service v1.1](https://www.bluetooth.com/specifications/specs/device-information-service-1-1/)
(service UUID `0x180A`) for its six string characteristics:

| Characteristic           | UUID     | Configuration capability                            |
| ------------------------ | -------- | --------------------------------------------------- |
| Manufacturer Name String | `0x2A29` | `fuchsia.bluetooth.le.deviceinfo.ManufacturerName`  |
| Model Number String      | `0x2A24` | `fuchsia.bluetooth.le.deviceinfo.ModelNumber`       |
| Serial Number String     | `0x2A25` | `fuchsia.bluetooth.le.deviceinfo.SerialNumber`      |
| Hardware Revision String | `0x2A27` | `fuchsia.bluetooth.le.deviceinfo.HardwareRevision`  |
| Firmware Revision String | `0x2A26` | `fuchsia.bluetooth.le.deviceinfo.FirmwareRevision`  |
| Software Revision String | `0x2A28` | `fuchsia.bluetooth.le.deviceinfo.SoftwareRevision`  |

The System ID, IEEE 11073-20601 Regulatory Certification Data List, and PnP ID characteristics are
not implemented.

## Build

`bt-le-device-info-service` relies on the `fuchsia.bluetooth.gatt2.Server` capability to publish a
GATT service.

To add it to the build:

- Include the package
  `//src/connectivity/bluetooth/examples/bt-le-device-info-service:bt-le-device-info-service` in
  base packages (the component starts eagerly, so it must resolve at boot). Cache packages also work
  if `core-env` uses the full resolver.
- Include the example [core shard](meta/bt-le-device-info-service.core_shard.cml) in the core
  realm.
- Add `visibility` as needed in [BUILD.bazel](BUILD.bazel).

The Device Information Service permits only one instance of the service on a device. Do not include
this example if another component already publishes the service.

## Component configuration

The component is configured with
[configuration capabilities](https://fuchsia.dev/fuchsia-src/concepts/components/v2/capabilities/configuration)
used in [meta/bt-le-device-info-service.cml](meta/bt-le-device-info-service.cml).

Each characteristic value is a `string` (`max_size: 128` UTF-8 bytes, default `""`) published as
UTF-8. Empty values are omitted, so by default the service publishes no characteristics and logs a
warning.

The Serial Number String identifies a particular device. If configured, any peer allowed to read
the service can use it to recognize the device.

`fuchsia.bluetooth.le.deviceinfo.Security` (`string`, `max_size: 4`, default `"none"`, options:
`["none", "enc", "auth"]`) sets the security a peer needs to read the characteristics. Unrecognized
values cause the component to exit with an error on startup. DIS itself does not require security.

The example core shard offers each capability from `void`, selecting the default value. To override
a value, declare the capability in the parent, offer it to the component, and remove it from the
core shard's `void` offer (a component can receive each configuration capability from only one
offer). For example:

```json5
capabilities: [
    {
        config: "fuchsia.bluetooth.le.deviceinfo.ManufacturerName",
        type: "string",
        max_size: 128,
        value: "Example Manufacturer",
    },
],
offer: [
    {
        config: "fuchsia.bluetooth.le.deviceinfo.ManufacturerName",
        from: "self",
        to: [ "#bt-le-device-info-service" ],
    },
],
```

## Component startup

`bt-le-device-info-service` is a Component Framework v2 component that starts eagerly at boot. To
start the service, reboot the device.

The component does not advertise or accept connections. Another component must make the device
connectable over LE; a peer can then read the service over an LE connection that meets the
configured security.

The component exits if the Bluetooth stack closes the published service. Reboot the device to
publish the service again.

## Testing

To run the unit tests:

```sh
fx test bt-le-device-info-service-tests
```
