# Driver utilities

Driver utilities are Fuchsia applications that communicate with devices for
diagnostics using FIDL interfaces exported by drivers. For example,
Inter-Integrated Circuit (I2C) devices can be scanned and accessed through the
[i2cutil](/src/devices/i2c/bin) command-line utility:

```
i2cutil ping
/dev/class/i2c/000: OK
[00164.657] 04506:05266> i2c: error on bus
Error -1
/dev/class/i2c/001: ERROR
/dev/class/i2c/002: OK
/dev/class/i2c/003: OK
/dev/class/i2c/004: OK
```

## API

The communication mechanism between drivers and applications is
[FIDL](/docs/development/languages/fidl/README.md), so the FIDL API exported by
a driver defines what diagnostics can be performed on it. For example, in
[i2c.fidl](/sdk/fidl/fuchsia.hardware.i2c/i2c.fidl), the `Transfer()` FIDL
method performs writes and reads on I2C devices.

Note: Banjo should not be used for application-to-driver diagnostic
communication.

TODO(https://fxbug.dev/42122211): Add inspect usage description.

## Discovery

Drivers advertise FIDL services that can be routed to non-driver components.
When a service capability is routed to a non-driver component, that component
sees an aggregated list of all instances of that service (see
[Driver Communication][driver-communication]). You can inspect advertised
services and where they are routed using `ffx component` commands.

## Creating new driver utilities

### Discovery

Drivers make their diagnostic FIDL services discoverable by adding a service
instance to their outgoing directory with `outgoing()->AddService<Service>()`
and declaring and exposing the service capability in their component manifest
(`.cml`) (see [Driver Communication][driver-communication]). Legacy utilities
that still discover devices through `devfs` connect via a
`driver_devfs::Connector` exposed when the driver adds a child node.

### API

Existing utilities like `spiutil` use existing FIDL APIs. To extend the
functionality exported by a driver, evolve its FIDL API following the
[FIDL ABI and API compatibility guide][abi-api-compat]. If no FIDL API exists
yet, add new `.fidl` files in a subdirectory under [/sdk/fidl](/sdk/fidl).

To expose a FIDL protocol from a C++ driver that does not already serve one:

1. Implement the generated FIDL server interface (such as
   `fidl::WireServer<Protocol>` or `fidl::Server<Protocol>`).
2. Add the protocol's FIDL service to the driver's outgoing directory by
   passing a `Service::InstanceHandler` (for example, created via
   `fidl::ServerBindingGroup`, or a helper such as
   `dev->CreateInstanceHandler()` in the SPI example below) to
   `outgoing()->AddService<Service>()`, and declare the service in the
   `capabilities` stanza of the driver's `.cml` manifest before exposing it in
   `expose`.

For example, in the [SPI driver](/src/devices/spi/drivers/spi/spi-child.h):

```cpp
class SpiChild : public fidl::WireServer<fuchsia_hardware_spi::Device>,
                 public fidl::WireServer<fuchsia_hardware_spi::Controller> {
  ...
  void Transmit(TransmitRequestView request, TransmitCompleter::Sync& completer) override;
  ...
};
```

And in [`spi.cc`](/src/devices/spi/drivers/spi/spi.cc), the driver registers
the service in its outgoing directory:

```cpp
auto serve_result =
    outgoing()->AddService<fuchsia_hardware_spi::Service>(dev->CreateInstanceHandler(), name);
```

### Utility

To implement the Fuchsia application that communicates with the device, call
into the FIDL API using the FIDL bindings for your language (for C++, see
[C++ bindings](/docs/reference/fidl/bindings/cpp-bindings.md)).

For example, in [i2cutil](/src/devices/i2c/bin/i2cutil.cc):

```cpp
fidl::WireSyncClient<fuchsia_hardware_i2c::Device> client(std::move(client_end.value()));
auto read = client->Transfer(transactions);
```

This calls the `Transfer()` method to write to and read from an I2C device.

<!-- xrefs -->
[abi-api-compat]: /docs/development/languages/fidl/guides/compatibility/README.md
[driver-communication]: /docs/concepts/drivers/driver_communication.md
