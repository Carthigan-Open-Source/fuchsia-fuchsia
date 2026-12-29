# Handle interrupts in a driver

## Overview

This document covers how to write and test a Fuchsia driver that can listen to
[interrupts](/reference/kernel_objects/interrupts.md) in an efficient manner.
Interrupts are a common tool for letting a driver know when a certain hardware
(or virtual) event has occurred without spending time polling for it. In C++,
interrupts are represented by the
[`zx::interrupt` class](/zircon/system/ulib/zx/include/lib/zx/interrupt.h). In
Rust, they are represented by the
[`zx::Interrupt` type](/sdk/rust/zx/src/interrupt.rs). You may see the words
"interrupt" and "irq" used interchangeably. In this context, they both represent
an interrupt.

### No kernel-level code required

You may be familiar with other operating systems which use Interrupt
Service Routines (**ISR**). These are kernel-level handlers that run in
privileged mode and interface with the interrupt controller hardware.

In Fuchsia, the kernel deals with the privileged part of interrupt handling and
provides userspace interrupt objects for driver use. A principal advantage is
that if a driver crashes while handling an interrupt, it takes out only the
driver, whereas a failing ISR can take out the entire operating system.

## Acquiring an interrupt

How the driver acquires an interrupt object is context-dependent. A common
approach is to request an interrupt from a FIDL service instance. For example,
if a driver wanted an interrupt object that represented GPIO events related to a
specific GPIO pin then the driver can request one by sending a
[`fuchsia.hardware.gpio.Gpio:GetInterrupt()` FIDL request](/sdk/fidl/fuchsia.hardware.gpio/gpio.fidl)
to the
[`fuchsia.hardware.gpio.Service` FIDL service](/sdk/fidl/fuchsia.hardware.gpio/gpio.fidl)
instance within the driver's incoming namespace. Similarly, many interrupts are
provided by the
[Platform Bus](/docs/development/drivers/concepts/device_driver_model/platform-bus.md)
from board configurations in [DML](/docs/development/drivers/dml_reference.md)
or [devicetree](/docs/development/boards/devicetree-overview.md). For those
devices, drivers request an interrupt from
[`fuchsia.hardware.platform.device.Service`](/sdk/fidl/fuchsia.hardware.platform.device/platform-device.fidl)
using `GetInterruptById()` or `GetInterruptByName()` (or
`fdf::PDev::GetInterrupt()` in C++).

Some interrupts can be acquired with a single FIDL request, while others require
additional configuration through the parent service before you can acquire them.
PCI is a common example that always requires configuring an interrupt mode
before mapping an interrupt handle. See [PCI interrupts](#pci-interrupts) below
for PCI setup; for other interrupt sources, you can skip to
[Listening to an interrupt](#listening-to-an-interrupt).

### PCI interrupts {:#pci-interrupts}

The PCI bus supports two interrupt types: legacy and Message Signaled Interrupts
(**MSI**). To acquire an interrupt on PCI:

1.  Determine which type your device supports (legacy or MSI).
2.  Set the interrupt mode to match.
3.  Get a handle to your device's interrupt vector (usually one, or multiple).

In C++, use the `fdf::Pci` helper from `<lib/driver/pci/cpp/pci.h>`
(`//sdk/lib/driver/pci/cpp`). Steps 1 and 2 are handled by
`fdf::Pci::ConfigureInterruptMode()`:

```cpp {:.devsite-disable-click-to-copy}
// Configure interrupt mode.
uint32_t irq_cnt = 1;
fuchsia_hardware_pci::InterruptMode mode;
zx_status_t status = pci.ConfigureInterruptMode(irq_cnt, &mode);
if (status != ZX_OK) {
  // handle error
}
```

`fdf::Pci::ConfigureInterruptMode()` takes two arguments:

```cpp {:.devsite-disable-click-to-copy}
#include <lib/driver/pci/cpp/pci.h>

zx_status_t fdf::Pci::ConfigureInterruptMode(
    uint32_t requested_irq_count,
    fuchsia_hardware_pci::InterruptMode* out_mode = nullptr) const;
```

The first argument, `requested_irq_count`, is the number of interrupts you would
like. The second argument is an optional out parameter that receives the
interrupt mode selected and configured for the device.

Having configured interrupt support, call `fdf::Pci::MapInterrupt()` to create a
handle to the selected interrupt:

```cpp {:.devsite-disable-click-to-copy}
#include <lib/driver/pci/cpp/pci.h>

zx_status_t fdf::Pci::MapInterrupt(uint32_t which_irq,
                                   zx::interrupt* out_interrupt) const;
```

The first argument, `which_irq`, indicates the device-relative interrupt number
you want, and the second argument is a pointer to the created interrupt object.

Note: The vast majority of devices have just one interrupt, so simply passing
`0` for `which_irq` is normal. If your device has more than one interrupt, call
`fdf::Pci::MapInterrupt()` in a `for` loop to obtain a handle for each
interrupt.

## Listening to an interrupt {:#listening-to-an-interrupt}

Listening to an interrupt means executing code when the interrupt is triggered.
In drivers, it is common for interrupts to be triggered more than once over the
course of the interrupt's lifetime. The driver should be able to handle
interrupts as quickly as possible and not cause data races with other driver
code.

### C++

Based on these requirements, it is recommended to use the
[`async::IrqMethod` class](/sdk/lib/async/include/lib/async/cpp/irq.h) to listen
to an interrupt.

`IrqMethod` accepts a class instance method (i.e. a callback) that will be
executed every time the corresponding interrupt is triggered. It also accepts a
dispatcher used to execute the callback. It is recommended to use the driver's
dispatcher `DriverBase2::dispatcher()`. If the driver's dispatcher is
synchronized (driver dispatchers are synchronized by default) then the execution
of the callback will wait until the dispatcher is not currently executing other
code. Keep in mind that this means the interrupt handler's callback execution
will block the dispatcher from executing other code until it completes. This is
opposed to executing code in a separate thread when an interrupt trigger occurs.
In that scenario, the driver might be executing other code in the first thread
for other reasons and data races may occur between the two threads. This
approach is not recommended as it requires synchronization methods that increase
the driver's complexity, reduce its readability/maintainability, and introduce
synchronization bugs which are difficult to debug.

Here's an example of how a driver can listen to an interrupt using
`async::IrqMethod`:

```cpp {:.devsite-disable-click-to-copy}
#include <lib/async/cpp/irq.h>

class MyDriver : public fdf::DriverBase2 {
 public:
  zx::result<> Start(fdf::DriverContext context) override {
    // Get the interrupt for a GPIO FIDL service.
    zx::result<fidl::ClientEnd<fuchsia_hardware_gpio::Gpio>> gpio =
      context.incoming().Connect<fuchsia_hardware_gpio::Service::Device>(kIrqGpioParentName);
    if (gpio.is_error()) {
      fdf::error("Failed to connect to irq gpio: {}", gpio);
      return gpio.take_error();
    }
    fidl::WireResult interrupt = fidl::WireCall(gpio.value())->GetInterrupt({});
    if (!interrupt.ok()) {
      fdf::error("Failed to send GetInterrupt request: {}", interrupt.status_string());
      return zx::error(interrupt.status());
    }
    if (interrupt->is_error()) {
      fdf::error("Failed to get interrupt: {}", zx_status_get_string(interrupt->error_value()));
      return interrupt->take_error();
    }
    interrupt_ = std::move(interrupt->value()->interrupt);

    // Start listening to `interrupt_`. `interrupt_handler_` will execute its
    // associated callback on dispatcher `dispatcher()` when `interrupt_` is
    // triggered.
    interrupt_handler_.set_object(interrupt_.get());
    zx_status_t status = interrupt_handler_.Begin(dispatcher());
    if (status != ZX_OK) {
      fdf::error("Failed to listen to interrupt: {}",
        zx_status_get_string(status));
      return zx::error(status);
    }

    return zx::ok();
  }

 private:
  // Called by `interrupt_handler_` when `interrupt_` is triggered.
  void HandleInterrupt(
    // Dispatcher that `HandleInterrupt()` was executed on.
    async_dispatcher_t* dispatcher,

    // Object that executed `HandleInterrupt()`.
    async::IrqBase* irq,

    // Status of handling the interrupt.
    zx_status_t status,

    // Information related to the interrupt.
    const zx_packet_interrupt_t* interrupt_packet) {

    if (status != ZX_OK) {
      if (status == ZX_ERR_CANCELED) {
        // Expected behavior as this occurs when `interrupt_handler_` is
        // destructed.
        fdf::debug("Interrupt handler cancelled");
      } else {
        fdf::error("Failed to handle interrupt: {}",
          zx_status_get_string(status));
      }

      // An error status means that the interrupt was not triggered so don't
      // handle it.
      return;
    }

    // Wrap the interrupt ack in a defer to ensure that the interrupt is
    // acknowledged even in the case that an error occurs while trying to
    // handle the interrupt.
    auto ack_interrupt = fit::defer([this] {
      // Acknowledge the interrupt. This "re-arms" the interrupt. If the
      // interrupt is not acknowledged then `interrupt_` cannot be triggered
      // again and `HandleInterrupt()` will not get called again.
      interrupt_.ack();
    });

    // Perform work in response to triggered interrupt.
  }

  // Interrupt to listen to.
  zx::interrupt interrupt_;

  // Calls `this->HandleInterrupt()` every time `interrupt_` is triggered.
  // Destructing `interrupt_handler_` means to no longer listen to `interrupt_`.
  async::IrqMethod<MyDriver, &MyDriver::HandleInterrupt> interrupt_handler_{this};
};
```

`async::IrqMethod` belongs to the `async-cpp` library so don't forget to add it
as a dependency to the driver:

   * {GN} {:.devsite-disable-click-to-copy}

     ```gn
     source_set("my-driver") {
       deps = [
         "//sdk/lib/async:async-cpp",
       ]
     }
     ```

   * {Bazel} {:.devsite-disable-click-to-copy}

     ```bazel
     cc_library(
         name = "my-driver",
         deps = [
             "@fuchsia_sdk//pkg/async-cpp",
         ],
     )
     ```

### Rust

In Rust, interrupts are typically handled by creating a
[`fuchsia_async::OnInterrupt` struct](/src/lib/fuchsia-async/src/handle/zircon/on_interrupt.rs)
from an interrupt handle and processing it in a spawned task. `OnInterrupt`
implements
[`futures::Stream`](https://docs.rs/futures/latest/futures/stream/trait.Stream.html)
which can be listened to asynchronously.

Here is an example of how a Rust driver can listen to an interrupt:

```rust {:.devsite-disable-click-to-copy}
use fdf_component::{Driver, DriverContext};
use fuchsia_async::{OnInterrupt, Task};
use futures::StreamExt;
use zx::{Interrupt, RealInterruptKind};

pub struct MyDriver {
  /// Task that handles interrupts. Hold onto it so that when the driver is
  /// dropped the task is cancelled.
  interrupt_handler: Task<()>,
}

impl Driver for MyDriver {
    async fn start(context: DriverContext) -> Result<Self, Status> {
        let interrupt: Interrupt<RealInterruptKind> = todo!();
        let interrupt_stream = OnInterrupt::new(interrupt);
        let interrupt_handler = Task::spawn(async move {
          while let Some(Ok(_time)) = interrupt_stream.next().await {
            // Perform work in response to triggered interrupt.
            if let Err(e) = Self::handle_interrupt() {
                log::error!("Failed to handle interrupt: {e:?}");
                // Don't return early as we still want to ack the interrupt.
            }

            // Acknowledge the interrupt. This "re-arms" the interrupt. If the
            // interrupt is not acknowledged then it cannot be triggered again.
            if let Err(e) = interrupt_stream.ack() {
                log::error!("Failed to ack interrupt: {e:?}");
            }
          }
        });

        Ok(Self { interrupt_handler })
    }

    async fn handle_interrupt() -> Result<(), Status> {
        todo!();
    }
}
```

`OnInterrupt` belongs to the `fuchsia_async` library so don't forget to add it
as a dependency to the driver:

   * {GN}

     ```gn
     fuchsia_component("my-driver") {
       deps = [
         "//src/lib/fuchsia-async",
         "//third_party/rust_crates:futures",
       ]
     }
     ```

## Edge vs. level interrupt mode

The interrupt hardware can operate in one of two modes: "edge" or "level".

In edge mode, the interrupt is armed on the active-going edge (when the hardware
signal goes from inactive to active), and works as a one-shot. That is, the
signal must go back to inactive before it can be recognized again.

In level mode, the interrupt is active when the hardware signal is in the active
state.

Edge mode is typically used for a dedicated, single-source interrupt. Level mode
is commonly used when multiple interrupt conditions share a single IRQ, whether
across multiple devices on a shared line or within a single device with multiple
interrupt sources. This way, the signal stays active until all conditions are
cleared, avoiding missed edges.

The Zircon kernel manages interrupt masking automatically. For asynchronous
(port-bound) interrupts, no new notification is delivered after an interrupt
triggers until you acknowledge it with
[`zx_interrupt_ack()`](/reference/syscalls/interrupt_ack.md)
(`zx::interrupt::ack()` in C++ or `zx::Interrupt::ack()` in Rust). If a
level-triggered interrupt is still asserted when acknowledged, or an
edge-triggered interrupt was asserted again since the last trigger, it triggers
again immediately. For level-triggered interrupts, clear the interrupt condition
in hardware before acknowledging the interrupt so it does not immediately
re-trigger.

## Testing an interrupt

The driver's unit tests should test the driver's ability to respond to
interrupts. This requires that the test can trigger interrupts without waiting
for a real hardware event and can verify that the driver is acknowledging
interrupts.

### Providing an interrupt

The test should create a virtual interrupt to provide to the driver. Virtual
interrupts are interrupts that can be triggered "virtually" (i.e. the test's
code can explicitly trigger the interrupt without waiting for an actual hardware
event).

*   {C++}

    ```cpp
    zx::interrupt interrupt;
    ASSERT_EQ(
      zx::interrupt::create(zx::resource(),0, ZX_INTERRUPT_VIRTUAL, &interrupt),
      ZX_OK);
    ```

*   {Rust}

    ```rust
    let interrupt = zx::VirtualInterrupt::create_virtual()?;
    ```

The test should duplicate this interrupt and send the duplicate to the driver.
How the test sends the duplicate to the driver is context-dependent. It
is recommended to simulate how the driver really acquires an interrupt. For
example, if a driver acquires a GPIO interrupt from a
`fuchsia.hardware.gpio.Service` FIDL service instance then the test should fake
that FIDL service instance. Here is how to duplicate an interrupt:

*   {C++}

    ```cpp
    zx::interrupt duplicate;
    ASSERT_EQ(interrupt.duplicate(ZX_RIGHT_SAME_RIGHTS, &duplicate), ZX_OK);
    ```

*   {Rust}

    ```rust
    // Duplicate the virtual interrupt.
    let interrupt: zx::VirtualInterrupt =
      self.interrupt.duplicate_handle(Rights::SAME_RIGHTS)?;

    // Convert the duplicated virtual interrupt into a real interrupt as the
    // driver expects a real interrupt.
    let interrupt = Interrupt::from(interrupt.into_handle());
    ```

### Triggering an interrupt

The test can trigger a virtual interrupt like so:

*   {C++}

    ```cpp
    ASSERT_EQ(
      interrupt.trigger(
        // Options.
        0,

        // Timestamp of when the interrupt was triggered.
        zx::clock::get_boot()),
      ZX_OK);
    ```

*   {Rust}

    ```rust
    interrupt.trigger(
      // Timestamp of when the interrupt was triggered.
      zx::Instant::from_nanos(0)
    )?;
    ```

This will signal to the driver that the interrupt was triggered.

### Verifying an interrupt was acknowledged

The next step is verifying that the driver acknowledged the interrupt. When a
driver acknowledges an interrupt trigger, the interrupt returns to an
"untriggered" state. The interrupt will also send a signal about this state
change. The test will listen for this signal to know when the interrupt has been
acknowledged. This signal is also sent when a virtual interrupt is first
created.

#### C++

It is recommended to use
[`async::WaitMethod` class](/sdk/lib/async/include/lib/async/cpp/wait.h) in
order to wait for the interrupt's signals. Similar to `async::IrqMethod`, it will
call its callback when the corresponding interrupt sends a specific signal. One
important difference is that `async::WaitMethod` will need to be "re-armed"
after its callback is called, otherwise, it will not call its callback when it
receives multiple signals.

Here's an example of how to listen to an interrupt acknowledgement:

```cpp {:.devsite-disable-click-to-copy}
#include <lib/async/cpp/wait.h>

class MyDriverEnvironment : public fdf_testing::Environment {
 public:
  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override {
    // Create a virtual interrupt to be listened to by the driver.
    EXPECT_EQ(
      zx::interrupt::create(zx::resource(), 0, ZX_INTERRUPT_VIRTUAL, &interrupt_),
      ZX_OK);


    zx::interrupt duplicate;
    EXPECT_EQ(interrupt_.duplicate(ZX_RIGHT_SAME_RIGHTS, &duplicate), ZX_OK);
    // Send duplicate interrupt to driver.

    // Dispatcher used to execute `HandleInterruptAck()`. In a driver unit test,
    // it is recommended to use the environment dispatcher so that
    // `HandleInterruptAck()` doesn't block the driver's code execution.
    async_dispatcher_t* dispatcher = fdf::Dispatcher::GetCurrent()->async_dispatcher();

    // Listen for when `interrupt_` is acknowledged.
    interrupt_ack_handler_.set_object(interrupt_.get());
    EXPECT_EQ(interrupt_ack_handler_.Begin(dispatcher), ZX_OK);

    return zx::ok();
  }

 private:
  // Called when `interrupt_` receives an acknowledgement.
  void HandleInterruptAck(
    // Dispatcher that `HandleInterruptAck()` was called on.
    async_dispatcher_t* dispatcher,

    // Object responsible for calling `HandleInterruptAck()`.
    async::WaitBase* wait,

    // Status of waiting for the acknowledgement.
    zx_status_t status,

    // Information related to the acknowledgement.
    const zx_packet_signal_t* signal) {

    if (status != ZX_OK) {
        FAIL() << "Failed to wait for interrupt ack" << zx_status_get_string(status);
    }

    // Do something in response to the acknowledgement.

    // "Re-arm" the listener. Wait for the next time `interrupt_` is
    // acknowledged.
    status = wait->Begin(dispatcher);
    if (status != ZX_OK) {
        fdf::error("Failed to re-arm interrupt ack handler: {}", zx_status_get_string(status));
    }
  }

  // Virtual interrupt that the driver is listening to.
  zx::interrupt interrupt_;

  // Calls `HandleInterruptAck()` whenever `interrupt_` receives an
  // acknowledgement.
  async::WaitMethod<InterruptController, &InterruptController::HandleInterruptAck>
    interrupt_ack_handler_{
      // Class instance to call `HandleInterruptAck()` on.
      this,

      // The object that the signals belong to. The test will provide the
      // interrupt object to `interrupt_ack_handler_` after the interrupt is
      // constructed.
      ZX_HANDLE_INVALID,

      // Call the callback when `interrupt_` is in the "untriggered" state.
      ZX_VIRTUAL_INTERRUPT_UNTRIGGERED,

      // Only call `HandleInterruptAck()` if the
      // ZX_VIRTUAL_INTERRUPT_UNTRIGGERED signal was received after
      // `interrupt_ack_handler_.Begin()` was called. If `interrupt_` is already
      // in the "untriggered" state before `interrupt_ack_handler_.Begin()` is
      // called then don't call `HandleInterruptAck()`.
      ZX_WAIT_ASYNC_EDGE
  };
};

class MyDriverTestConfiguration final {
 public:
  using DriverType = MyDriver;
  using EnvironmentType = MyDriverEnvironment;
};

class MyDriverTest : public testing::Test {
 public:
  void SetUp() override {
    ASSERT_EQ(driver_test_.StartDriver().status_value(), ZX_OK);
  }

 private:
  fdf_testing::BackgroundDriverTest<MyDriverTestConfiguration> driver_test_;
};
```

`async::WaitMethod` belongs to the `async-cpp` library so don't forget to add it
as a dependency to the driver's tests:

   * {GN}

     ```gn
     test("my-driver-test-bin") {
       deps = [
         "//sdk/lib/async:async-cpp",
       ]
     }
     ```

   * {Bazel}

     ```bazel
     fuchsia_cc_test(
         name = "my-driver-test",
         deps = [
             "@fuchsia_sdk//pkg/async-cpp",
         ],
     )
     ```

#### Rust

In Rust, you can wait for the `VIRTUAL_INTERRUPT_UNTRIGGERED` signal
asynchronously using `fuchsia_async::OnSignals`: `OnSignals` implements `Future`
and so it can be awaited.

```rust
use fuchsia_async::OnSignals;
use zx::Signals;

// Wait for the interrupt to be acknowledged.
OnSignals::new(&interrupt, Signals::VIRTUAL_INTERRUPT_UNTRIGGERED).await?;
```

To use this in a Rust driver test, you will need to add the `fuchsia-async`
dependency to your `BUILD.gn` or `BUILD.bazel` file:

   * {GN}

     ```gn
     fuchsia_unittest("my-driver-test") {
       deps = [
         "//src/lib/fuchsia-async",
       ]
     }
     ```

   * {Bazel}

     ```bazel
     fuchsia_component(
         name = "my-driver-test",
         deps = [
             "@fuchsia_sdk//pkg/fuchsia-async",
         ],
     )
     ```

## See also

Other interrupt-related syscalls:

*   [`zx_interrupt_ack()`](/reference/syscalls/interrupt_ack.md)
*   [`zx_interrupt_bind()`](/reference/syscalls/interrupt_bind.md)
*   [`zx_interrupt_create()`](/reference/syscalls/interrupt_create.md)
*   [`zx_interrupt_trigger()`](/reference/syscalls/interrupt_trigger.md)
