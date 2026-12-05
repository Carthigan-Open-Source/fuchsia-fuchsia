# Registers overview

The [registers driver][registers-driver] should be used for registers that
may be accessed by multiple drivers.

## Concepts

Drivers often communicate with hardware via register-based interfaces.
Conceptually, registers are groups of 8/16/32/64 bits that can be read or
written via an address space. MMIO registers are accessed via the CPU's
memory address space, while I2C registers are accessed via an I2C bus.

Most hardware only supports atomic register writes. So, drivers that want
to change a few bits in a register must do so via read/modify/write
operations. For example, for a 32-bit register, if you were to change the
0-1st bits both to `0`, you would need to read all 32 bits of that register,
say `0xFFFFFFFF`, then write back to that register `0xFFFFFFFC`.

### Synchronization

Read/modify/write operations introduce the potential for data races. The
classic transaction example "withdraw $10 from a bank account" is
effectively a read/modify/write operation. See [Data race](#data-race) in
the [Examples](#examples) section for a concrete illustration.

When a register is "exclusively owned" by a driver, the driver is expected
to synchronize its accesses to the register to avoid data races. (The
potential for races still exists, but it's outside the scope of the
register driver).

When a register is "shared" (may be accessed) by multiple drivers, we need
a global coordinator to avoid races. The register driver can act as this
global coordinator, when each driver only needs to access a non-overlapping
subset of the register's bits. The global coordinator will provide the needed
synchronization between reads/writes of a register.

### Isolation

The registers driver not only prevents races by providing synchronization,
but also provides isolation of bit fields. The registers driver splits
a register up into multiple resources and ensures that each driver only
has access to those bits. A driver may not accidentally read or write into
bits that it does not own.

### Theory of operation

In the [board driver][board-driver], a register
which is accessed by multiple drivers declares the different bit fields
that it wants to expose. The registers driver creates devices for each
of the bit fields. A driver that wants to access those bit fields needs
to bind to the corresponding device.

Within the registers driver, a lock for each register is used to ensure
that only one read/write can access the register at once. The interface of
the registers driver is defined by [register-util.fidl][register-util.fidl].

## How to use

On Amlogic platforms, shared [reset registers](#reset-registers) and
[Host Interface Unit (HIU) registers](#hiu-registers) route through the
registers driver. The steps below walk through configuring a shared register in
the board driver, connecting to it from a client driver with
[`Registers` and `RegistersIo`][registers-io], and testing it with
[`FakeRegisters`][fake-registers].

1. Board configuration

   Metadata format is declared in [metadata.fidl][metadata.fidl].

   In a C++ board driver (such as [nelson-registers][nelson-registers]), declare
   the shared MMIO regions and per-client bitmasks:

   a. MMIO

      Ensure that the registers driver has access to the MMIO. If not,
      add MMIO and corresponding MMIO index:

      ```c++ {:.devsite-disable-click-to-copy}
      enum MmioMetadataIdx {
        RESET_MMIO,
        HIU_MMIO,

        MMIO_COUNT,
      };

      static const std::vector<fpbus::Mmio> registers_mmios{
          {
            {
              .base = S905D3_RESET_BASE,
              .length = S905D3_RESET_LENGTH,
            },
          },
          {
            {
              .base = S905D3_HIU_BASE,
              .length = S905D3_HIU_LENGTH,
            },
          },
      };
      ```

      Note that each `MmioMetadataIdx` enumerator must match its MMIO's index in
      `registers_mmios`.

   b. Declare bitfields

      The [`RegistersMetadataToFidl`][fidl_metadata::registers] helper
      function converts a table of `Register` entries into `Metadata`:

      ```c++ {:.devsite-disable-click-to-copy}
      {% verbatim %}
      zx::result metadata = fidl_metadata::registers::RegistersMetadataToFidl(kRegisters);
      if (!metadata.is_ok()) {
        zxlogf(ERROR, "Failed to convert registers to metadata %s", metadata.status_string());
        return metadata.error_value();
      }

      fit::result persisted_metadata = fidl::Persist(metadata.value());
      if (!persisted_metadata.is_ok()) {
        zxlogf(ERROR, "Failed to persist registers metadata: %s",
              persisted_metadata.error_value().FormatDescription().c_str());
        return persisted_metadata.error_value().status();
      }

      std::vector<fpbus::Metadata> registers_metadata{
          {{
              .id = fuchsia_hardware_registers::Metadata::kSerializableName,
              .data = std::move(persisted_metadata.value()),
          }},
      };
      {% endverbatim %}
      ```

      where the bitfields are defined in `kRegisters`:

      ```c++ {:.devsite-disable-click-to-copy}
      static const fidl_metadata::registers::Register<uint32_t> kRegisters[]{
          {
              .name = aml_registers::REGISTER_NNA_RESET_LEVEL2,
              .mmio_id = RESET_MMIO,
              .masks =
                  {
                      {
                          .value = aml_registers::NNA_RESET2_LEVEL_MASK,
                          .mmio_offset = S905D3_RESET2_LEVEL,
                      },
                  },
          },
          ...
      };
      ```

      * `name`: The unique name for each bitfield definition that is
        used to identify it during binding.
      * `mmio_id`: The ID corresponding to the MMIO that this bitfield
        is in reference to.
      * `masks`: A list of masks describing the specific bitfields that
        should be accessible through this register device.
        * `value`: The bitmask that is available to access, with `1`
          meaning accessible and `0` inaccessible. For example for a
          32-bit register, a bitmask may be `0xFFFF0000`, which means
          the higher 16 bits of the register are accessible through this
          register device and the lower 16 are not.
        * `mmio_offset`: The starting offset from the start of the MMIO
          identified by `mmio_id` that these bitfields define.
        * `count`: The number of consecutive register addresses following
          `mmio_offset` that share this bitfield mask. Defaults to `1`.
        * `overlap_check_on`: If `true`, the registers driver will
          verify that these bitfields do not overlap with any other
          defined bitfields. Otherwise, the check is skipped. Defaults
          to `true`.

      On DML boards (such as [vim3-dml registers][vim3-registers-dml] and
      [vim3-dml gpu][vim3-gpu-dml]), the board shard declares a `registers`
      child with its MMIO constraint and offers
      `fuchsia.hardware.registers.Service` to each consumer with `mmio_id` and
      `masks` constraints directly in DML.

   For each entry, the registers driver publishes a child node offering
   `fuchsia.hardware.registers.Service` (serving
   [register-util.fidl][register-util.fidl]) with bind properties:

   ```none {:.devsite-disable-click-to-copy}
   fuchsia.Service == "fuchsia.hardware.registers.Service"
   fuchsia.NAME == name
   ```

   (plus `fuchsia.ID` when mapped on DML boards).

1. Binding and connecting in the client driver

   Add the `fuchsia.hardware.registers.Service` parent to the client driver's
   bind rules (or `.dml` file) and `use` declaration in its `.cml` manifest,
   then connect to `fuchsia_hardware_registers::Service::Device` in
   `Start(fdf::DriverContext context)`:

   ```c++ {:.devsite-disable-click-to-copy}
   zx::result client_end =
       context.incoming().Connect<fuchsia_hardware_registers::Service::Device>("register-reset");
   if (client_end.is_error()) {
     fdf::error("Failed to connect to reset register: {}", client_end);
     return client_end.take_error();
   }
   ```

1. Reading and writing registers

   **Using `Registers` and `RegistersIo` with `hwreg`**

   Drivers that model register bitfields with `hwreg` can depend on
   `//src/devices/registers/lib/registers-io`
   (`#include <lib/registers/registers-io.h>`) instead of repeating board masks
   and FIDL boilerplate at each call site. `registers::Registers::Create` calls
   `GetMasks()` once to cache the client's granted bitmasks and checks that
   every read and write stays within those grants.

   Because each register operation (as well as `GetMasks()` in `Create`)
   performs a synchronous FIDL call, `Registers` and `RegistersIo` are intended
   for slow-path initialization, reset, and power configuration on a dispatcher
   that allows synchronous calls, and must not be used in interrupt or data
   paths.

   Store `registers::Registers` on the driver during initialization:

   ```c++ {:.devsite-disable-click-to-copy}
   zx::result reset_registers = registers::Registers::Create(std::move(*client_end));
   if (reset_registers.is_error()) {
     fdf::error("Failed to initialize reset registers: {}", reset_registers);
     return reset_registers.take_error();
   }
   reset_registers_ = std::move(*reset_registers);
   ```

   For each register sequence, construct a stack-scoped `registers::RegistersIo`
   and check `status()` before it goes out of scope:

   ```c++ {:.devsite-disable-click-to-copy}
   registers::RegistersIo reset_regs(*reset_registers_);
   Reset2LevelReg::Get()
       .ReadFrom(&reset_regs)
       .set_nna(1)
       .WriteTo(&reset_regs);
   if (zx::result status = reset_regs.status(); status.is_error()) {
     fdf::error("Failed to update reset register: {}", status);
     return status.take_error();
   }
   ```

   Keep three rules in mind when using `Registers` and `RegistersIo`:

   * **Error latching:** `hwreg`'s `ReadFrom` and `WriteTo` can't return a
     status, so `RegistersIo` latches the first failed read or write, skips
     remaining accesses on that instance, and asserts in debug builds if
     destroyed with an unchecked access.
   * **Avoiding extra reads on full-grant writes:** When a write sets every bit
     granted at that offset (for example, pulsing a single-bit reset grant),
     start from `FromValue(0)` instead of `ReadFrom(&io)` to save a synchronous
     `ReadRegister*` round-trip. The `registers` driver still preserves
     ungranted bits in hardware, while `Registers::WriteRegister` rejects values
     that set bits outside the grant.
   * **Thread safety:** `Registers::ReadRegister` and `Registers::WriteRegister`
     hold no per-call state, so separate threads can construct their own stack
     `RegistersIo` instances and access different registers concurrently.
     Callers performing read-modify-write sequences on the same register must
     synchronize externally.

   **Calling the FIDL protocol directly**

   Drivers that don't use `hwreg` for a register can bind a
   `fidl::WireSyncClient<fuchsia_hardware_registers::Device>` and call the
   width-specific methods in [register-util.fidl][register-util.fidl] directly:

   ```c++ {:.devsite-disable-click-to-copy}
   fidl::WireResult result =
       reset_register_->WriteRegister32(RESET1_LEVEL_OFFSET, aml_registers::USB_RESET1_LEVEL_MASK,
                                        aml_registers::USB_RESET1_LEVEL_MASK);
   if (!result.ok()) {
     fdf::error("Write failed: {}", result.FormatDescription());
     return zx::error(result.status());
   }
   if (result->is_error()) {
     fdf::error("Write failed: {}", zx_status_get_string(result->error_value()));
     return result->take_error();
   }
   ```

1. Unit testing

   Drivers using `Registers` and `RegistersIo` can test against
   [`fake_registers::FakeRegisters`][fake-registers]
   (`//src/devices/registers/testing/fake-registers`,
   `#include <lib/fake-registers/fake-registers.h>`), which implements
   `GetMasks()` and stateful masked read-modify-write matching the production
   `registers` driver:

   ```c++ {:.devsite-disable-click-to-copy}
   // Seed the granted mask (and any initial or hardware read-only bits).
   fake_regs.SetMask<uint32_t>(kResetLevel2Offset, kNnaResetMask);
   fake_regs.SetRegister<uint32_t>(kResetLevel2Offset, 0);

   // Serve fuchsia_hardware_registers::Service in the test environment, or
   // obtain a direct client channel via fake_regs.Connect().
   EXPECT_EQ(fake_regs.GetRegister<uint32_t>(kResetLevel2Offset), kNnaResetMask);
   ```

   `FakeRegisters` also provides `SetReadOnlyMask` for hardware status bits
   (such as PLL lock bits) and `InjectNextReadError`, `InjectNextWriteError`,
   and `InjectGetMasksError` for testing error paths, plus `reads()` and
   `writes()` logs. Tests that prefer per-register `ExpectRead` and
   `ExpectWrite` queues can use
   [`mock_registers::MockRegisters`][mock-registers]
   (`//src/devices/registers/testing/mock-registers`).

## Examples {:#examples}

### Data race {:#data-race}

Say we have a register that is accessed by both driver A and driver B.
Now driver A wants to write `b01` to bits 0-1 of the register and driver
B wants to write `b001` to bits 8-10 of the register. Depending on timing
driver A may read the original value of the register, say `0xFFFFFFFF` and
driver B may also read that same value. Driver A then writes to bits 0-1
and puts into memory `0xFFFFFFFD`. Driver B then writes to memory
`0xFFFFF9FF`. In this sequence of events, the register now holds the value
of `0xFFFFF9FF`, which driver B had written last. However, the next time
driver A comes to read bits 0-1 of this register, it will not get the
value it expects as it was previously written.

### AMLogic SoCs

On Amlogic SoCs, shared writable registers must go through a single owner such
as the registers driver for synchronization, while shared read-only registers
only need the registers driver when resource isolation is desired.

#### Reset registers {:#reset-registers}

AMLogic SoCs have the reset functionality for various hardware units
concentrated in a few 32-bit registers. This is exemplified by
`RESET1_REGISTER` in [S905D3][S905D3] Table 6-186. For example, USB reset is
controlled by bit 2 and SD_EMMC by bits 12-14. The hardware design forces
us to share `RESET1_REGISTER` among multiple drivers including the EMMC
driver and the USB driver.

See [nelson-registers][nelson-registers] for the board file changes made for
reset registers, [aml-nna][aml-nna] (`AmlNnaDriver::Reset`) for a client using
`RegistersIo`, and [nelson-usb][nelson-usb] and [aml-usb-phy][aml-usb-phy]
(`AmlUsbPhy::InitPhy2`) for a client calling `WriteRegister32` directly.

#### HIU registers {:#hiu-registers}

The Amlogic Host Interface Unit (HIU, at `0xff63c000` on G12A/G12B/SM1)
places peripheral clock gates, muxes, video/display PLLs, and SRAM memory
power-down bits (`HHI_MEM_PD_REG0`, `HHI_NANOQ_MEM_PD_REG0/1`) in the same
register block as the system PLLs managed by the clock driver. On Astro,
Sherlock, Nelson, and VIM3, peripheral drivers (`aml-usb-phy`, `aml-nna`,
`aml-gpu`, `amlogic_decoder`, and `amlogic-display`) receive only their granted
HIU bitmasks from the registers driver and access them with `RegistersIo` (see
[nelson-registers][nelson-registers] and
[vim3-dml registers][vim3-registers-dml]).

#### Power registers

Similar to the reset and HIU registers above, `AO_RTI_GEN_PWR_SLEEP0`
([S905D3][S905D3] Table 6-17) and `AO_RTI_GEN_PWR_ISO0` ([S905D3][S905D3] Table
6-18) pack power-domain sleep and isolation bits for display, USB, video, and
NNA into shared writable registers that require coordination across domains.

On the other hand, although `AO_RTI_GEN_PWR_ACK0` ([S905D3][S905D3] Table 6-19)
is shared by multiple drivers, it is read-only. Concurrent reads cannot race on
register updates, so using the registers driver is only necessary if resource
isolation is desired.

<!-- Reference links -->

[aml-nna]: /src/devices/ml/drivers/aml-nna/aml-nna.cc
[aml-usb-phy]: /src/devices/usb/drivers/aml-usb-phy/aml-usb-phy.cc
[board-driver]: /docs/glossary/README.md#board-driver
[fake-registers]: /src/devices/registers/testing/fake-registers/include/lib/fake-registers/fake-registers.h
[fidl_metadata::registers]: /src/devices/lib/fidl-metadata/registers.h
[metadata.fidl]: /sdk/fidl/fuchsia.hardware.registers/metadata.fidl
[mock-registers]: /src/devices/registers/testing/mock-registers/mock-registers.h
[nelson-registers]: /src/devices/board/drivers/nelson/nelson-registers.cc
[nelson-usb]: /src/devices/board/drivers/nelson/nelson-usb.cc
[register-util.fidl]: /sdk/fidl/fuchsia.hardware.registers/register-util.fidl
[registers-driver]: /src/devices/registers/drivers/registers
[registers-io]: /src/devices/registers/lib/registers-io/include/lib/registers/registers-io.h
[S905D3]: https://dl.khadas.com/products/vim3l/datasheet/s905d3_datasheet_0.2_wesion.pdf
[vim3-gpu-dml]: /src/devices/board/drivers/vim3-dml/meta/gpu.shard.dml
[vim3-registers-dml]: /src/devices/board/drivers/vim3-dml/meta/registers.shard.dml
