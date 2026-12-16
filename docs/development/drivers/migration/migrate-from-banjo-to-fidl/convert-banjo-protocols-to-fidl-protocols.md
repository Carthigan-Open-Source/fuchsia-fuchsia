# Convert Banjo protocols to FIDL protocols

This page provides instructions, best practices, and examples for converting
Banjo protocols to FIDL protocols.

## Update the driver from Banjo to FIDL {:#update-the-driver-from-banjo-to-fidl}

Note: Fuchsia drivers use two types of FIDL transport protocols: Driver
transport and Zircon transport. Driver transport is used to communicate with
other drivers co-located in the same driver host, and **all Banjo protocols are
expected to migrate to Driver transport, not Zircon transport.**

Updating a driver's `.fidl` file is a good starting point for migration because
everything originates from the `.fidl` file. Banjo and FIDL generate code from
the same IDL (FIDL), so you often need only targeted changes to the existing
`.fidl` file.

For an example of a Driver-transport FIDL definition, see
[`//sdk/fidl/fuchsia.hardware.i2cimpl/i2cimpl.fidl`][i2cimpl-fidl].

To update your driver from Banjo to FIDL, make the following changes (mostly in
the `.fidl` file):

1. [Update attributes before protocol definitions](#update-attributes-before-protocol-definitions).
2. [Update function definitions to use FIDL error syntax](#update-function-definitions-to-use-fidl-error-syntax).
3. [Update FIDL targets in BUILD.gn](#update-fidl-targets-in-buildgn).
4. [Move the FIDL file to the SDK/FIDL directory](#move-the-fidl-file-to-the-sdkfidl-directory).

### 1. Update attributes before protocol definitions {:#update-attributes-before-protocol-definitions}

Banjo requires `@transport("Banjo")` and `@banjo_layout("ddk-protocol")` in a
`.fidl` file. Replace these attributes with `@discoverable` and, for co-located
driver-to-driver protocols, `@transport("Driver")`:

- From using Banjo:

  ```fidl {:.devsite-disable-click-to-copy}
  @transport("Banjo")
  @banjo_layout("ddk-protocol")
  protocol MyExampleProtocol {
    ...
  };
  ```

- To using FIDL:

  ```fidl {:.devsite-disable-click-to-copy}
  @discoverable
  @transport("Driver")
  open protocol MyExampleProtocol {
    ...
  };
  ```

  In the example above, the [`@discoverable`][discoverable] attribute is
  **required** for all FIDL protocols so clients can discover the protocol by
  its generated name.

  The `@transport("Driver")` attribute marks a Driver transport protocol for
  drivers using the [driver runtime FIDL](#update-the-driver-to-use-the-driver-runtime).
  Driver transport is only needed if your driver communicates with other
  drivers co-located in the same driver host.

  Note: To determine whether driver runtime transport is needed, see
  "How do I know if my driver talks to other drivers co-located in the same
  process?" in the [Frequently asked questions][faq] page.

  For complete Driver transport examples, see
  [`//examples/drivers/transport/driver/v2/`][driver-transport-example].

### 2. Update function definitions to use FIDL error syntax {:#update-function-definitions-to-use-fidl-error-syntax}

If method definitions return a status field inside a response struct, update
them to use FIDL error syntax instead:

- From using a status field in the response struct:

  ```fidl {:.devsite-disable-click-to-copy}
  protocol MyExampleProtocol {
      MyExampleFunction() -> (struct {
          status zx.Status;
      });
  };
  ```

- To returning FIDL error syntax:

  ```fidl {:.devsite-disable-click-to-copy}
  open protocol MyExampleProtocol {
      flexible MyExampleFunction() -> () error zx.Status;
  };
  ```

Using FIDL error syntax has the following benefits:

- The response payload focuses solely on data returned on success.
- Error handling is cleaner because checking the status does not require
  reading a field inside the response struct.

### 3. Update FIDL targets in BUILD.gn {:#update-fidl-targets-in-buildgn}

Edit the `BUILD.gn` (or `BUILD.bazel`) target for the `.fidl` library to set
`contains_drivers = true`:

```gn {:.devsite-disable-click-to-copy}
fidl("fuchsia.hardware.i2cimpl") {
  sources = [ "i2cimpl.fidl" ]
  sdk_area = "Drivers"
  sdk_category = "partner"
  {{ '<strong>' }}contains_drivers = true{{ '</strong>' }}
  public_deps = [
    "//sdk/fidl/fuchsia.hardware.i2c",
    "//zircon/vdso/zx",
  ]
}
```

(Source: [`BUILD.gn`][i2cimpl-build-gn])

Without `contains_drivers = true`, protocols annotated with
`@transport("Driver")` are not generated into driver-transport FIDL libraries.

### 4. Move the FIDL file to the SDK/FIDL directory {:#move-the-fidl-file-to-the-sdkfidl-directory}

Move the updated `.fidl` file from `sdk/banjo` to `sdk/fidl`.

The `sdk/fidl` directory is the standard location for libraries that generate
FIDL bindings. If legacy Banjo bindings are still required temporarily by
remaining callers during a phased migration, keep the Banjo library in
`sdk/banjo` until all callers migrate.

Note: You can validate `.fidl` syntax and generated bindings with
[fidlbolt][fidlbolt]{:.external}.

## (Optional) Update the driver to use the driver runtime {:#update-the-driver-to-use-the-driver-runtime}

Important: Driver runtime transport is required **only if** your driver talks
to other drivers co-located in the same driver host. See the
[Frequently asked questions][faq] page to check whether your driver is
co-located.

This section assumes your `.fidl` library from the
[previous section](#update-the-driver-from-banjo-to-fidl) builds cleanly and
generates Driver-transport FIDL bindings.

To update a driver to use the driver runtime FIDL:

1. [Update dependencies for the driver runtime](#update-dependencies-for-the-driver-runtime).
2. [Set up client and server objects for the driver runtime FIDL](#set-up-client-and-server-objects-for-the-driver-runtime-fidl).
3. [Update the driver to use the driver runtime FIDL](#update-the-driver-to-use-the-driver-runtime-fidl).
4. [Make FIDL requests](#make-fidl-requests).

### 1. Update dependencies for the driver runtime {:#update-dependencies-for-the-driver-runtime}

Add the generated Driver-transport FIDL C++ target to your driver's build
dependencies (`//sdk/fidl/<YOUR_FIDL_LIB>:<YOUR_FIDL_LIB>_cpp` in GN or the
corresponding Bazel `fidl` C++ target), and include the driver-transport wire
header in your source files:

```cpp
#include <fidl/<YOUR_FIDL_LIB>/cpp/driver/wire.h>
#include <lib/driver/component/cpp/driver_base2.h>
#include <lib/fdf/cpp/arena.h>
#include <lib/fdf/cpp/dispatcher.h>
```

### 2. Set up client and server objects for the driver runtime FIDL {:#set-up-client-and-server-objects-for-the-driver-runtime-fidl}

**In the `.fidl` file**, define a [driver service][driver-service-protocol]
exposing the protocol:

```fidl {:.devsite-disable-click-to-copy}
service Service {
    device client_end:Device;
};
```

(Source: [`i2cimpl.fidl`][i2cimpl-fidl])

**On the client end**, declare a Driver-transport FIDL client
(`fdf::WireClient<Protocol>`, `fdf::WireSharedClient<Protocol>`, or
`fdf::WireSyncClient<Protocol>`) on your `fdf::DriverBase2` subclass:

```cpp {:.devsite-disable-click-to-copy}
class ChildTransportDriver : public fdf::DriverBase2 {
 public:
  ChildTransportDriver() : DriverBase2("driver-transport-child") {}

  zx::result<> Start(fdf::DriverContext context) override;
  ...
 private:
  fdf::WireClient<fuchsia_hardware_i2cimpl::Device> i2c_impl_client_;
};
```

(Source: [`child-driver.h`][transport-child-h])

Note: Synchronous calls with `fdf::WireSyncClient` do not require binding a
dispatcher, while asynchronous calls with `fdf::WireClient` or
`fdf::WireSharedClient` bind to `driver_dispatcher()->get()` (the driver's
default dispatcher) or a non-default dispatcher (see
[Update the driver to use non-default dispatchers](#update-the-driver-to-use-non-default-dispatchers)).

**On the server end**, inherit from `fdf::WireServer<Protocol>` and hold a
`fdf::ServerBindingGroup<Protocol>` on your `fdf::DriverBase2` subclass:

```cpp {:.devsite-disable-click-to-copy}
class ParentTransportDriver : public fdf::DriverBase2,
                              public fdf::WireServer<fuchsia_hardware_i2cimpl::Device> {
 public:
  ParentTransportDriver() : DriverBase2("transport-parent") {}

  zx::result<> Start(fdf::DriverContext context) override;
  ...
 private:
  fdf::ServerBindingGroup<fuchsia_hardware_i2cimpl::Device> server_bindings_;
};
```

(Source: [`parent-driver.h`][transport-parent-h])

### 3. Update the driver to use the driver runtime FIDL {:#update-the-driver-to-use-the-driver-runtime-fidl}

**On the client end**, connect to the parent driver's service from the incoming
namespace in `Start()` and bind the client:

```cpp {:.devsite-disable-click-to-copy}
zx::result<> ChildTransportDriver::Start(fdf::DriverContext context) {
  auto connect_result = context.incoming().Connect<fuchsia_hardware_i2cimpl::Service::Device>();
  if (connect_result.is_error()) {
    fdf::error("Failed to connect fuchsia.hardware.i2cimpl device protocol: {}", connect_result);
    return connect_result.take_error();
  }

  i2c_impl_client_.Bind(std::move(connect_result.value()), driver_dispatcher()->get());
  ...
  return zx::ok();
}
```

(Source: [`child-driver.cc`][transport-child-cc])

Also declare `use: [{ service: "fuchsia.hardware.i2cimpl.Service" }]` in the
child driver's component manifest (`.cml`).

**On the server end**, add the service to the driver's outgoing directory and
offer it when adding the child node:

```cpp {:.devsite-disable-click-to-copy}
zx::result<> ParentTransportDriver::Start(fdf::DriverContext context) {
  fuchsia_hardware_i2cimpl::Service::InstanceHandler handler({
      .device = server_bindings_.CreateHandler(this, fdf::Dispatcher::GetCurrent()->get(),
                                               fidl::kIgnoreBindingClosure),
  });
  zx::result result = outgoing()->AddService<fuchsia_hardware_i2cimpl::Service>(std::move(handler));
  if (result.is_error()) {
    fdf::error("Failed to add service: {}", result);
    return result.take_error();
  }

  std::vector<fuchsia_driver_framework::NodeProperty2> properties = {};
  zx::result child_result =
      AddChild("driver_transport_child", properties,
               std::array{fdf::MakeOffer2<fuchsia_hardware_i2cimpl::Service>()});
  if (child_result.is_error()) {
    return child_result.take_error();
  }

  controller_.Bind(std::move(child_result.value()), dispatcher());
  return zx::ok();
}
```

(Source: [`parent-driver.cc`][transport-parent-cc])

Also declare the service in `capabilities` and `expose` in the parent driver's
component manifest (`.cml`).

### 4. Make FIDL requests {:#make-fidl-requests}

Create an `fdf::Arena` and call methods through the client's `.buffer(arena)`
accessor:

- Asynchronous FIDL call:

  ```cpp
  fdf::Arena arena('I2CI');
  i2c_impl_client_.buffer(arena)->SetBitrate(bitrate).Then(
      [bitrate](fdf::WireUnownedResult<fuchsia_hardware_i2cimpl::Device::SetBitrate>& result) {
        if (!result.ok()) {
          fdf::error("Failed to set the bitrate: {}", result.error());
        }
        if (result->is_error()) {
          fdf::error("Bitrate request returned an error: {}", result->error_value());
        }
      });
  ```

  (Source: [`child-driver.cc`][transport-child-cc])

- Synchronous FIDL call:

  ```cpp
  fdf::Arena arena('I2CI');
  auto result = i2c_impl_client_.sync().buffer(arena)->GetMaxTransferSize();
  if (!result.ok()) {
    return zx::error(result.status());
  }
  if (result->is_error()) {
    return result->take_error();
  }
  ```

  (Source: [`child-driver.cc`][transport-child-cc])

Best practices when making Driver-transport FIDL calls:

- With [FIDL error syntax](#update-function-definitions-to-use-fidl-error-syntax),
  check `result.ok()` for transport errors first, then `result->is_error()` and
  `result->error_value()` for domain errors.
- For asynchronous two-way calls, use `.Then(callback)` or
  `.ThenExactlyOnce(callback)` to control pending callback cancellation
  semantics.
- On the server end, implementing `fdf::WireServer<Protocol>` generates virtual
  handler methods that receive the request view, `fdf::Arena&`, and completer:

  ```cpp
  void SetBitrate(SetBitrateRequestView request, fdf::Arena& arena,
                  SetBitrateCompleter::Sync& completer) override {
    bitrate_ = request->bitrate;
    completer.buffer(arena).ReplySuccess();
  }
  ```

  (Source: [`parent-driver.cc`][transport-parent-cc])

  - `RequestView` contains the decoded request parameters.
  - `fdf::Arena&` provides the message buffer; pass it to
    `completer.buffer(arena)` when replying or reuse it for downstream calls.
  - `Completer::Sync&` sends the response (`ReplySuccess()` / `ReplyError()`
    for methods with error syntax, or `Reply()` otherwise).

- FIDL closes the channel on validation errors (such as passing an invalid
  strict enum value or an invalid handle where a valid handle is required).
  **This behavior differs from Banjo.** See
  [Strict vs. Flexible][strict-vs-flexible].

## (Optional) Update the driver to use non-default dispatchers {:#update-the-driver-to-use-non-default-dispatchers}

Important: This section applies only if your driver uses the
[driver runtime](#update-the-driver-to-use-the-driver-runtime) and needs a
dedicated dispatcher beyond the default dispatcher.

Your driver's default dispatcher (`driver_dispatcher()` or
`fdf::Dispatcher::GetCurrent()`) is sufficient for most drivers. If you need a
separate dispatcher (for example, to isolate blocking or high-priority work),
create it using `fdf::SynchronizedDispatcher::Create` inside a driver framework
lifecycle method such as `Start()`:

```cpp {:.devsite-disable-click-to-copy}
zx::result result = fdf::SynchronizedDispatcher::Create(
    {}, "my-driver-dispatcher", [](fdf_dispatcher_t*) {});
if (result.is_error()) {
  fdf::error("Failed to create SynchronizedDispatcher: {}", result);
  return result.take_error();
}
fidl_dispatcher_ = std::move(*result);
```

The driver framework automatically shuts down dispatchers created by the driver
when the driver stops, so you do not need to manually shut down dispatchers
during teardown. For details on dispatcher options and threading, see
[Driver dispatcher and threads][driver-dispatcher].

## (Optional) Update the driver to use two-way communication {:#update-the-driver-to-use-two-way-communication}

Often only the client driver initiates requests to the server driver, but some
protocols require both ends to send messages proactively.

Important: Banjo and FIDL cannot be used simultaneously between a pair of
drivers. Two-way communication between drivers must use FIDL.

You have three options for two-way FIDL communication:

- **Option 1** – Define events in the FIDL protocol
  (see [Implement a C++ FIDL server][implement-fidl-server]).
- **Option 2** – Define a second FIDL protocol in the opposite direction so
  both drivers act as both client and server.
- **Option 3** – Use the [hanging get][hanging-get] pattern (a
  [flow control][flow-control] design pattern recommended by the FIDL API
  Rubric).

Reasons to use events (**Option 1**):

- Simplicity: a single protocol is simpler than two.
- Serialization: events and replies are serialized on the same channel.

Reasons not to use events (**Option 1**):

- You need the receiver to reply to server-initiated messages.
- You need explicit flow control over message delivery.

For an example of **Option 2** (two protocols in opposite directions), see
`WlanSoftmac` and `WlanSoftmacIfc` in [`softmac.fidl`][softmac-fidl].

In most cases, a hanging get (**Option 3**) is preferred over events because it
provides built-in flow control by letting the client signal readiness. If you
use events and need flow control, see
[Throttle events using acknowledgements][throttle-events].

## Update the driver's unit tests to use FIDL {:#update-the-drivers-unit-tests-to-use-fidl}

If you have unit tests that mock Banjo interfaces, update them to serve a fake
FIDL server (or connect a FIDL client) using the DFv2 driver testing library
([`//sdk/lib/driver/testing/cpp`][driver-testing-cpp]).

Define an `fdf_testing::Environment` subclass that registers your fake FIDL
server in `to_driver_vfs`, and wrap your driver under test with
`fdf_testing::ForegroundDriverTest` or `fdf_testing::BackgroundDriverTest`:

```cpp {:.devsite-disable-click-to-copy}
class DriverTransportTestEnvironment : public fdf_testing::Environment {
 public:
  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override {
    fuchsia_hardware_i2cimpl::Service::InstanceHandler handler({
        .device = server_bindings_.CreateHandler(&server_, fdf::Dispatcher::GetCurrent()->get(),
                                                 fidl::kIgnoreBindingClosure),
    });

    auto result = to_driver_vfs.AddService<fuchsia_hardware_i2cimpl::Service>(std::move(handler));
    EXPECT_EQ(ZX_OK, result.status_value());
    return zx::ok();
  }

 private:
  TestI2cImplServer server_;
  fdf::ServerBindingGroup<fuchsia_hardware_i2cimpl::Device> server_bindings_;
};
```

(Source: [`child-driver-test.cc`][transport-child-test-cc])

You can also use the following testing libraries when mocking common platform
protocols:

- [`//sdk/lib/driver/fake-platform-device/cpp/fake-pdev.h`][fake-pdev-h] –
  Implements a fake `fuchsia.hardware.platform.device` FIDL server for driver
  unit tests.
- [`//sdk/lib/driver/testing/cpp`][driver-testing-cpp] – Core driver testing
  fixtures (`ForegroundDriverTest` and `BackgroundDriverTest`).

## Additional resources {:#additional-resources}

Source code examples referenced in this guide:

- [`//sdk/fidl/fuchsia.hardware.i2cimpl/i2cimpl.fidl`][i2cimpl-fidl]
- [`//sdk/fidl/fuchsia.hardware.i2cimpl/BUILD.gn`][i2cimpl-build-gn]
- [`//sdk/fidl/fuchsia.wlan.softmac/softmac.fidl`][softmac-fidl]
- [`//examples/drivers/transport/driver/v2/`][driver-transport-example]
- [`//sdk/lib/driver/testing/cpp`][driver-testing-cpp]
- [`//sdk/lib/driver/component/cpp/tests/driver_base_test.cc`][driver-base-test-cc]

Documentation pages referenced in this guide:

- [FIDL][fidl]
- [RFC-0126: Driver Runtime][driver-runtime-rfc]
- [C++ bindings tutorials][cpp-tutorial]
- [Driver dispatcher and threads][driver-dispatcher]
- [FIDL attributes][fidl-attributes]
- [Implement a C++ FIDL server][implement-fidl-server]
- [Define a driver service protocol][driver-service-protocol]
  (from _Expose the driver capabilities_)
- [Strict vs. Flexible][strict-vs-flexible]
  (from _FIDL language specification_)
- [Throttle events using acknowledgements][throttle-events]
  (from _FIDL API Rubric_)
- [Delay responses using hanging gets][hanging-get]
  (from _FIDL API Rubric_)

<!-- Reference links -->

[faq]: faq.md
[fidlbolt]: https://fidlbolt-6jq5tlqt6q-uc.a.run.app/
[fidl]: /docs/concepts/fidl/overview.md
[driver-runtime-rfc]: /docs/contribute/governance/rfcs/0126_driver_runtime.md
[cpp-tutorial]: /docs/development/languages/fidl/tutorials/cpp/README.md
[driver-dispatcher]: /docs/concepts/drivers/driver-dispatcher-and-threads.md
[discoverable]: /docs/reference/fidl/language/attributes.md#discoverable
[i2cimpl-fidl]: /sdk/fidl/fuchsia.hardware.i2cimpl/i2cimpl.fidl
[i2cimpl-build-gn]: /sdk/fidl/fuchsia.hardware.i2cimpl/BUILD.gn
[transport-parent-h]: /examples/drivers/transport/driver/v2/parent-driver.h
[transport-parent-cc]: /examples/drivers/transport/driver/v2/parent-driver.cc
[transport-child-h]: /examples/drivers/transport/driver/v2/child-driver.h
[transport-child-cc]: /examples/drivers/transport/driver/v2/child-driver.cc
[transport-child-test-cc]: /examples/drivers/transport/driver/v2/tests/child-driver-test.cc
[driver-service-protocol]: /docs/development/drivers/tutorials/sdk_build_driver/driver-service.md#define-a-device-service
[strict-vs-flexible]: /docs/reference/fidl/language/language.md#strict-vs-flexible
[implement-fidl-server]: /docs/development/languages/fidl/tutorials/cpp/basics/server.md
[hanging-get]: /docs/development/api/fidl.md#hanging-get
[flow-control]: /docs/development/api/fidl.md#flow-control
[throttle-events]: /docs/development/api/fidl.md#throttle-events-using-acknowledgements
[softmac-fidl]: /sdk/fidl/fuchsia.wlan.softmac/softmac.fidl
[fake-pdev-h]: /sdk/lib/driver/fake-platform-device/cpp/fake-pdev.h
[driver-testing-cpp]: /sdk/lib/driver/testing/cpp/
[driver-base-test-cc]: /sdk/lib/driver/component/cpp/tests/driver_base_test.cc
[fidl-attributes]: /docs/reference/fidl/language/attributes.md
[driver-transport-example]: /examples/drivers/transport/driver/v2/
