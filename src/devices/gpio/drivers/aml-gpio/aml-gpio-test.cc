// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "aml-gpio.h"

#include <fidl/fuchsia.driver.metadata/cpp/fidl.h>
#include <fidl/fuchsia.hardware.platform.device/cpp/wire_test_base.h>
#include <lib/ddk/platform-defs.h>
#include <lib/driver/testing/cpp/driver_test.h>

#include <gtest/gtest.h>
#include <mock-mmio-reg/mock-mmio-reg.h>
#include <soc/aml-s905d2/s905d2-gpio.h>
#include <soc/aml-s905d2/s905d2-hw.h>

#include "src/devices/gpio/drivers/aml-gpio/aml_gpio_config.h"
#include "src/lib/testing/predicates/status.h"

namespace {

constexpr size_t kGpioRegSize = 0x100;
constexpr size_t kInterruptRegSize = 0x30;
constexpr size_t kInterruptRegOffset = 0x3c00;

std::atomic<uint32_t> g_options = ZX_INTERRUPT_VIRTUAL;

}  // namespace

extern "C" {
zx_status_t zx_object_get_info(zx_handle_t handle, uint32_t topic, void* buffer, size_t buffer_size,
                               size_t* actual_count, size_t* avail_count) {
  if (topic == ZX_INFO_INTERRUPT) {
    zx_info_interrupt_t info = {
        .options = g_options.load(),
    };
    ZX_ASSERT(buffer_size >= sizeof(info));
    memcpy(buffer, &info, sizeof(info));
    return ZX_OK;
  }
  return _zx_object_get_info(handle, topic, buffer, buffer_size, actual_count, avail_count);
}
}

namespace gpio {

// TODO(531774305): Switch to fake-platform-device and remove this.
template <uint32_t kPid>
class FakePlatformDevice final
    : public fidl::testing::WireTestBase<fuchsia_hardware_platform_device::Device> {
 public:
  FakePlatformDevice(fdf::MmioBuffer mmio, fdf::MmioBuffer ao_mmio,
                     fdf::MmioBuffer interrupt_mmio) {
    mmios_.insert({0, std::move(mmio)});
    mmios_.insert({1, std::move(ao_mmio)});
    mmios_.insert({2, std::move(interrupt_mmio)});
    SetMetadata(fuchsia_hardware_pinimpl::Metadata{});
  }

  fuchsia_hardware_platform_device::Service::InstanceHandler GetInstanceHandler() {
    return fuchsia_hardware_platform_device::Service::InstanceHandler({
        .device = bindings_.CreateHandler(this, fdf::Dispatcher::GetCurrent()->async_dispatcher(),
                                          fidl::kIgnoreBindingClosure),
    });
  }

  void SetExpectedInterruptFlags(uint32_t flags) { expected_interrupt_flags_ = flags; }
  void SetInterruptCount(uint32_t interrupt_count) { interrupt_count_ = interrupt_count; }
  void SetMetadata(const fuchsia_hardware_pinimpl::Metadata& metadata) {
    fit::result result = fidl::Persist(metadata);
    ZX_ASSERT(result.is_ok());
    persisted_metadata_ = std::move(*result);
  }
  void SetMetadata(const fuchsia_driver_metadata::Dictionary& metadata) {
    fit::result result = fidl::Persist(metadata);
    ZX_ASSERT(result.is_ok());
    persisted_metadata_ = std::move(*result);
  }
  const std::vector<uint32_t>& requested_interrupt_indices() const {
    return requested_interrupt_indices_;
  }

  void GetMmioById(GetMmioByIdRequestView request, GetMmioByIdCompleter::Sync& completer) override {
    auto mmio = mmios_.find(request->index);
    ASSERT_NE(mmio, mmios_.end());
    auto& mmio_buffer = mmio->second;
    fidl::Arena arena;
    auto buffer = fuchsia_hardware_platform_device::wire::Mmio::Builder(arena)
                      .offset(reinterpret_cast<size_t>(&mmio_buffer))
                      .Build();
    completer.ReplySuccess(buffer);
  }

  void GetInterruptById(GetInterruptByIdRequestView request,
                        GetInterruptByIdCompleter::Sync& completer) override {
    if (request->index >= interrupt_count_) {
      completer.ReplyError(ZX_ERR_OUT_OF_RANGE);
      return;
    }

    requested_interrupt_indices_.push_back(request->index);
    EXPECT_EQ(request->flags, expected_interrupt_flags_);
    zx::interrupt irq;
    if (zx_status_t status = zx::interrupt::create(zx::resource(), 0, ZX_INTERRUPT_VIRTUAL, &irq);
        status != ZX_OK) {
      completer.ReplyError(status);
      return;
    }
    // Trigger the interrupt so that the test can wait on it.
    irq.trigger(0, zx::time_boot());
    completer.ReplySuccess(std::move(irq));
  }

  void GetNodeDeviceInfo(GetNodeDeviceInfoCompleter::Sync& completer) override {
    fidl::Arena arena;
    auto info = fuchsia_hardware_platform_device::wire::NodeDeviceInfo::Builder(arena);
    completer.ReplySuccess(
        info.vid(PDEV_VID_AMLOGIC).pid(kPid).irq_count(interrupt_count_).Build());
  }

  void GetMetadata(fuchsia_hardware_platform_device::wire::DeviceGetMetadataRequest* request,
                   GetMetadataCompleter::Sync& completer) override {
    if (request->id.get() != fuchsia_hardware_pinimpl::Metadata::kSerializableName) {
      completer.ReplyError(ZX_ERR_NOT_FOUND);
      return;
    }

    completer.ReplySuccess(fidl::VectorView<uint8_t>::FromExternal(persisted_metadata_.data(),
                                                                   persisted_metadata_.size()));
  }

  void NotImplemented_(const std::string& name, ::fidl::CompleterBase& completer) override {
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

 private:
  fidl::ServerBindingGroup<fuchsia_hardware_platform_device::Device> bindings_;
  uint32_t expected_interrupt_flags_ = ZX_INTERRUPT_MODE_EDGE_HIGH;
  std::unordered_map<uint32_t, fdf::MmioBuffer> mmios_;
  uint32_t interrupt_count_ = 0;
  std::vector<uint8_t> persisted_metadata_;
  std::vector<uint32_t> requested_interrupt_indices_;
};

class TestAmlGpioDriver : public AmlGpioDriver {
 public:
  explicit TestAmlGpioDriver() : AmlGpioDriver() {}

  static DriverRegistration GetDriverRegistration() {
    // Use a custom DriverRegistration to create the DUT. Without this, the non-test implementation
    // will be used by default.
    return FUCHSIA_DRIVER_REGISTRATION_V1(
        fdf_internal::DriverServer2<TestAmlGpioDriver>::initialize,
        fdf_internal::DriverServer2<TestAmlGpioDriver>::destroy);
  }

 protected:
  fpromise::promise<fdf::MmioBuffer, zx_status_t> MapMmio(
      fidl::WireClient<fuchsia_hardware_platform_device::Device>& pdev, uint32_t mmio_id) override {
    fpromise::bridge<fdf::MmioBuffer, zx_status_t> bridge;

    pdev->GetMmioById(mmio_id).Then(
        [completer = std::move(bridge.completer)](
            fidl::WireUnownedResult<fuchsia_hardware_platform_device::Device::GetMmioById>&
                result) mutable {
          EXPECT_TRUE(result.ok());
          EXPECT_FALSE(result->is_error());

          auto& mmio = *result->value();
          EXPECT_TRUE(mmio.has_offset());
          auto* mmio_buffer = reinterpret_cast<fdf::MmioBuffer*>(mmio.offset());
          completer.complete_ok(std::move(*mmio_buffer));
        });

    return bridge.consumer.promise_or(fpromise::error(ZX_ERR_BAD_STATE));
  }
};

template <uint32_t kPid>
class FakeAmlGpioTestEnvironment : public fdf_testing::Environment {
 public:
  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override {
    {
      zx::result result = to_driver_vfs.AddService<fuchsia_hardware_platform_device::Service>(
          pdev_.GetInstanceHandler());
      if (result.is_error()) {
        return result.take_error();
      }
    }

    return zx::ok();
  }

  ddk_mock::MockMmioRegRegion& mmio() { return mmio_gpio_; }
  ddk_mock::MockMmioRegRegion& ao_mmio() { return mmio_gpio_ao_; }
  ddk_mock::MockMmioRegRegion& interrupt_mmio() { return mmio_interrupt_; }
  FakePlatformDevice<kPid>& pdev() { return pdev_; }

 private:
  ddk_mock::MockMmioRegRegion mmio_gpio_{sizeof(uint32_t), kGpioRegSize};
  ddk_mock::MockMmioRegRegion mmio_gpio_ao_{sizeof(uint32_t), kGpioRegSize};
  ddk_mock::MockMmioRegRegion mmio_interrupt_{sizeof(uint32_t), kInterruptRegSize,
                                              kInterruptRegOffset};
  FakePlatformDevice<kPid> pdev_{mmio_gpio_.GetMmioBuffer(), mmio_gpio_ao_.GetMmioBuffer(),
                                 mmio_interrupt_.GetMmioBuffer()};
};

template <uint32_t kPid>
class FixtureConfig final {
 public:
  using DriverType = TestAmlGpioDriver;
  using EnvironmentType = FakeAmlGpioTestEnvironment<kPid>;
};

template <uint32_t kPid>
class AmlGpioTestBase : public testing::Test {
 public:
  void SetUp() override {}
  void TearDown() override {}

 protected:
  void CheckA113GetInterrupt(uint32_t expected_kernel_interrupt_flags,
                             uint32_t expected_register_polarity_values) {
    driver_test_.RunInEnvironmentTypeContext([&](auto& env) {
      env.pdev().SetExpectedInterruptFlags(expected_kernel_interrupt_flags);
      auto& interrupt_mmio = env.interrupt_mmio();
      interrupt_mmio[0x3c20 * sizeof(uint32_t)].ExpectRead(expected_register_polarity_values);

      // Modify IRQ index for IRQ pin.
      interrupt_mmio[0x3c21 * sizeof(uint32_t)].ExpectRead(0x00000000).ExpectWrite(0x00000048);
      // Interrupt select filter.
      interrupt_mmio[0x3c23 * sizeof(uint32_t)].ExpectRead(0x00000000).ExpectWrite(0x00000007);
    });

    fdf::Arena arena('GPIO');

    fdf::WireUnownedResult result = client().buffer(arena)->GetInterrupt(0x0B, {});
    ASSERT_TRUE(result.ok());
    EXPECT_TRUE(result->is_ok());
  }

  void WithMmio(fit::callback<void(ddk_mock::MockMmioRegRegion&)> callback) {
    driver_test_.RunInEnvironmentTypeContext(
        [callback = std::move(callback)](auto& env) mutable { callback(env.mmio()); });
  }

  void WithAoMmio(fit::callback<void(ddk_mock::MockMmioRegRegion&)> callback) {
    driver_test_.RunInEnvironmentTypeContext(
        [callback = std::move(callback)](auto& env) mutable { callback(env.ao_mmio()); });
  }

  void WithInterruptMmio(fit::callback<void(ddk_mock::MockMmioRegRegion&)> callback) {
    driver_test_.RunInEnvironmentTypeContext(
        [callback = std::move(callback)](auto& env) mutable { callback(env.interrupt_mmio()); });
  }

  void WithPDev(fit::callback<void(FakePlatformDevice<kPid>&)> callback) {
    driver_test_.RunInEnvironmentTypeContext(
        [callback = std::move(callback)](auto& env) mutable { callback(env.pdev()); });
  }

  fdf_testing::BackgroundDriverTest<FixtureConfig<kPid>>& driver_test() { return driver_test_; }
  fdf::WireSyncClient<fuchsia_hardware_pinimpl::PinImpl>& client() { return client_; }

 private:
  static void ExpectReadThenWrite(ddk_mock::MockMmioReg& mmio_reg, uint64_t read_value,
                                  uint64_t expected_write_value) {
    mmio_reg.ExpectRead(read_value).ExpectWrite(expected_write_value);
  }

  fdf_testing::BackgroundDriverTest<FixtureConfig<kPid>> driver_test_;
  fdf::WireSyncClient<fuchsia_hardware_pinimpl::PinImpl> client_;
};

template <uint32_t kPid, bool kSuspendEnabled = false>
class AmlGpioTest : public AmlGpioTestBase<kPid> {
 public:
  void SetUp() override {
    fuchsia_hardware_pin::Configuration pin_config{{.wake_vector = std::optional<bool>(true)}};
    fuchsia_hardware_pinimpl::Metadata metadata{{
        .init_steps =
            std::vector<fuchsia_hardware_pinimpl::InitStep>{
                fuchsia_hardware_pinimpl::InitStep::WithCall({{
                    .pin = 0x0C,
                    .call =
                        fuchsia_hardware_pinimpl::InitCall::WithPinConfig(std::move(pin_config)),
                }}),
            },
    }};

    AmlGpioTestBase<kPid>::WithPDev([&](auto& pdev) {
      pdev.SetInterruptCount(8);
      pdev.SetMetadata(metadata);
    });

    aml_gpio_config::Config fake_config{{.suspend_enabled = kSuspendEnabled}};
    ASSERT_OK(AmlGpioTestBase<kPid>::driver_test().StartDriverWithCustomStartArgs(
        [&](fdf::DriverStartArgs& start_args) { start_args.config(fake_config.ToVmo()); }));

    // Wait for initialization to complete in background.
    AmlGpioTestBase<kPid>::driver_test().runtime().RunUntil([&]() {
      return AmlGpioTestBase<kPid>::driver_test().RunInNodeContext(
          fit::callback<bool(fdf_testing::TestNode&)>(
              [&](fdf_testing::TestNode& node) { return node.children().contains("aml-gpio"); }));
    });

    zx::result client = AmlGpioTestBase<kPid>::driver_test()
                            .template Connect<fuchsia_hardware_pinimpl::Service::Device>();
    ASSERT_OK(client);
    AmlGpioTestBase<kPid>::client().Bind(std::move(client.value()));
  }

  void TearDown() override {
    ASSERT_OK(AmlGpioTestBase<kPid>::driver_test().StopDriver());

    AmlGpioTestBase<kPid>::driver_test().RunInEnvironmentTypeContext([](auto& env) {
      env.mmio().VerifyAll();
      env.ao_mmio().VerifyAll();
      env.interrupt_mmio().VerifyAll();
    });
  }
};

using A113AmlGpioTest = AmlGpioTest<PDEV_PID_AMLOGIC_A113>;
using S905d2AmlGpioTest = AmlGpioTest<PDEV_PID_AMLOGIC_S905D2>;
using WakeableAmlGpioTest = AmlGpioTest<PDEV_PID_AMLOGIC_S905D2, /*kSuspendEnabled=*/true>;

// PinImplSetAltFunction Tests
TEST_F(A113AmlGpioTest, A113AltMode1) {
  WithMmio([](auto& mmio_region) {
    mmio_region[0x24 * sizeof(uint32_t)].ExpectRead(0x00000000).ExpectWrite(0x00000001);
  });

  fdf::Arena arena('GPIO');
  auto config = fuchsia_hardware_pin::wire::Configuration::Builder(arena).function(1).Build();
  fdf::WireUnownedResult result = client().buffer(arena)->Configure(0x00, config);
  ASSERT_TRUE(result.ok());
  EXPECT_TRUE(result->is_ok());
}

TEST_F(A113AmlGpioTest, A113AltMode2) {
  WithMmio([](auto& mmio_region) {
    mmio_region[0x26 * sizeof(uint32_t)].ExpectRead(0x00000009 << 8).ExpectWrite(0x00000005 << 8);
  });

  fdf::Arena arena('GPIO');
  auto config = fuchsia_hardware_pin::wire::Configuration::Builder(arena).function(5).Build();
  fdf::WireUnownedResult result = client().buffer(arena)->Configure(0x12, config);
  ASSERT_TRUE(result.ok());
  EXPECT_TRUE(result->is_ok());
}

TEST_F(A113AmlGpioTest, A113AltMode3) {
  WithAoMmio([](auto& ao_mmio) {
    ao_mmio[0x05 * sizeof(uint32_t)].ExpectRead(0x00000000).ExpectWrite(0x00000005 << 16);
  });

  fdf::Arena arena('GPIO');
  auto config = fuchsia_hardware_pin::wire::Configuration::Builder(arena).function(5).Build();
  fdf::WireUnownedResult result = client().buffer(arena)->Configure(0x56, config);
  ASSERT_TRUE(result.ok());
  EXPECT_TRUE(result->is_ok());
}

TEST_F(S905d2AmlGpioTest, S905d2AltMode) {
  WithMmio([](auto& mmio) {
    mmio[0xb6 * sizeof(uint32_t)].ExpectRead(0x00000000).ExpectWrite(0x00000001);
  });

  fdf::Arena arena('GPIO');
  auto config = fuchsia_hardware_pin::wire::Configuration::Builder(arena).function(1).Build();
  fdf::WireUnownedResult result = client().buffer(arena)->Configure(0x00, config);
  ASSERT_TRUE(result.ok());
  EXPECT_TRUE(result->is_ok());
}

TEST_F(S905d2AmlGpioTest, S905d2SdioClkAltMode) {
  WithMmio([](auto& mmio) {
    mmio[S905D2_PREG_PAD_GPIO5_O * sizeof(uint32_t)].ExpectRead(0x00000000).ExpectWrite(0x00020000);
    mmio[S905D2_PERIPHS_PIN_MUX_3 * sizeof(uint32_t)]
        .ExpectRead(0x00000000)
        .ExpectWrite(0x00000000);
    // Verification read for GetPull
    mmio[S905D2_PAD_PULL_UP_EN_REG2 * sizeof(uint32_t)].ExpectRead(0x00000000);
    // Verification read for GetFunction
    mmio[S905D2_PREG_PAD_GPIO5_O * sizeof(uint32_t)].ExpectRead(0x00020000);
  });

  fdf::Arena arena('GPIO');
  auto config = fuchsia_hardware_pin::wire::Configuration::Builder(arena).function(1).Build();
  fdf::WireUnownedResult result = client().buffer(arena)->Configure(S905D2_WIFI_SDIO_CLK, config);
  ASSERT_TRUE(result.ok());
  EXPECT_TRUE(result->is_ok());
  EXPECT_EQ(result.value()->new_config.function(), 1u);
}

TEST_F(S905d2AmlGpioTest, S905d2SdioDataCmdAltMode) {
  WithMmio([](auto& mmio) {
    mmio[S905D2_PERIPHS_PIN_MUX_2 * sizeof(uint32_t)]
        .ExpectRead(0x00000000)
        .ExpectWrite(0x01000000);
    mmio[S905D2_PERIPHS_PIN_MUX_3 * sizeof(uint32_t)]
        .ExpectRead(0x00000000)
        .ExpectWrite(0x00000000);
    // Verification read for GetPull
    mmio[S905D2_PAD_PULL_UP_EN_REG2 * sizeof(uint32_t)].ExpectRead(0x00000000);
    // Verification read for GetFunction
    mmio[S905D2_PERIPHS_PIN_MUX_2 * sizeof(uint32_t)].ExpectRead(0x01000000);
  });

  fdf::Arena arena('GPIO');
  auto config = fuchsia_hardware_pin::wire::Configuration::Builder(arena).function(1).Build();
  fdf::WireUnownedResult result = client().buffer(arena)->Configure(S905D2_WIFI_SDIO_D0, config);
  ASSERT_TRUE(result.ok());
  EXPECT_TRUE(result->is_ok());
  EXPECT_EQ(result.value()->new_config.function(), 1u);
}

TEST_F(A113AmlGpioTest, AltModeFail1) {
  fdf::Arena arena('GPIO');
  auto config = fuchsia_hardware_pin::wire::Configuration::Builder(arena).function(16).Build();
  fdf::WireUnownedResult result = client().buffer(arena)->Configure(0x00, config);
  ASSERT_TRUE(result.ok());
  EXPECT_FALSE(result->is_ok());
}

TEST_F(A113AmlGpioTest, AltModeFail2) {
  fdf::Arena arena('GPIO');
  auto config = fuchsia_hardware_pin::wire::Configuration::Builder(arena).function(1).Build();
  fdf::WireUnownedResult result = client().buffer(arena)->Configure(0xFFFF, config);
  ASSERT_TRUE(result.ok());
  EXPECT_FALSE(result->is_ok());
}

// PinImplConfigIn Tests
TEST_F(A113AmlGpioTest, A113NoPull0) {
  WithMmio([](auto& mmio) {
    mmio[0x12 * sizeof(uint32_t)].ExpectRead(0xFFFFFFFF).ExpectWrite(0xFFFFFFFF);  // oen
    mmio[0x3c * sizeof(uint32_t)].ExpectRead(0xFFFFFFFF).ExpectWrite(0xFFFFFFFF);  // pull
    mmio[0x4a * sizeof(uint32_t)].ExpectRead(0xFFFFFFFF).ExpectWrite(0xFFFFFFFE);  // pull_en
  });

  fdf::Arena arena('GPIO');
  auto config = fuchsia_hardware_pin::wire::Configuration::Builder(arena)
                    .pull(fuchsia_hardware_pin::Pull::kNone)
                    .Build();

  {
    fdf::WireUnownedResult result = client().buffer(arena)->Configure(0, config);
    ASSERT_TRUE(result.ok());
    EXPECT_TRUE(result->is_ok());
  }

  {
    fdf::WireUnownedResult result =
        client().buffer(arena)->SetBufferMode(0, fuchsia_hardware_gpio::BufferMode::kInput);
    ASSERT_TRUE(result.ok());
    EXPECT_TRUE(result->is_ok());
  }
}

TEST_F(A113AmlGpioTest, A113NoPullMid) {
  WithMmio([](auto& mmio) {
    mmio[0x12 * sizeof(uint32_t)].ExpectRead(0xFFFFFFFF).ExpectWrite(0xFFFFFFFF);  // oen
    mmio[0x3c * sizeof(uint32_t)].ExpectRead(0xFFFFFFFF).ExpectWrite(0xFFFFFFFF);  // pull
    mmio[0x4a * sizeof(uint32_t)].ExpectRead(0xFFFFFFFF).ExpectWrite(0xFFFBFFFF);  // pull_en
  });

  fdf::Arena arena('GPIO');
  auto config = fuchsia_hardware_pin::wire::Configuration::Builder(arena)
                    .pull(fuchsia_hardware_pin::Pull::kNone)
                    .Build();

  {
    fdf::WireUnownedResult result = client().buffer(arena)->Configure(0x12, config);
    ASSERT_TRUE(result.ok());
    EXPECT_TRUE(result->is_ok());
  }

  {
    fdf::WireUnownedResult result =
        client().buffer(arena)->SetBufferMode(0x12, fuchsia_hardware_gpio::BufferMode::kInput);
    ASSERT_TRUE(result.ok());
    EXPECT_TRUE(result->is_ok());
  }
}

TEST_F(A113AmlGpioTest, A113NoPullHigh) {
  WithAoMmio([](auto& ao_mmio) {
    ao_mmio[0x08 * sizeof(uint32_t)].ExpectRead(0xFFFFFFFF).ExpectWrite(0xFFFFFFFF);  // oen
    ao_mmio[0x0b * sizeof(uint32_t)].ExpectRead(0xFFFFFFFF).ExpectWrite(0xFFFFFFFF);  // pull
    ao_mmio[0x0b * sizeof(uint32_t)].ExpectRead(0xFFFFFFFF).ExpectWrite(0xFFFEFFFF);  // pull_en
  });

  fdf::Arena arena('GPIO');
  auto config = fuchsia_hardware_pin::wire::Configuration::Builder(arena)
                    .pull(fuchsia_hardware_pin::Pull::kNone)
                    .Build();

  {
    fdf::WireUnownedResult result = client().buffer(arena)->Configure(0x56, config);
    ASSERT_TRUE(result.ok());
    EXPECT_TRUE(result->is_ok());
  }

  {
    fdf::WireUnownedResult result =
        client().buffer(arena)->SetBufferMode(0x56, fuchsia_hardware_gpio::BufferMode::kInput);
    ASSERT_TRUE(result.ok());
    EXPECT_TRUE(result->is_ok());
  }
}

TEST_F(S905d2AmlGpioTest, S905d2NoPull0) {
  WithMmio([](auto& mmio) {
    mmio[0x1c * sizeof(uint32_t)].ExpectRead(0xFFFFFFFF).ExpectWrite(0xFFFFFFFF);  // oen
    mmio[0x3e * sizeof(uint32_t)].ExpectRead(0xFFFFFFFF).ExpectWrite(0xFFFFFFFF);  // pull
    mmio[0x4c * sizeof(uint32_t)].ExpectRead(0xFFFFFFFF).ExpectWrite(0xFFFFFFFE);  // pull_en
  });

  fdf::Arena arena('GPIO');
  auto config = fuchsia_hardware_pin::wire::Configuration::Builder(arena)
                    .pull(fuchsia_hardware_pin::Pull::kNone)
                    .Build();

  {
    fdf::WireUnownedResult result = client().buffer(arena)->Configure(0x0, config);
    ASSERT_TRUE(result.ok());
    EXPECT_TRUE(result->is_ok());
  }

  {
    fdf::WireUnownedResult result =
        client().buffer(arena)->SetBufferMode(0x0, fuchsia_hardware_gpio::BufferMode::kInput);
    ASSERT_TRUE(result.ok());
    EXPECT_TRUE(result->is_ok());
  }
}

TEST_F(S905d2AmlGpioTest, S905d2PullUp) {
  WithMmio([](auto& mmio) {
    mmio[0x10 * sizeof(uint32_t)].ExpectRead(0xFFFFFFFF).ExpectWrite(0xFFFFFFFF);  // oen
    mmio[0x3a * sizeof(uint32_t)].ExpectRead(0xFFFFFFFF).ExpectWrite(0xFFFFFFFF);  // pull
    mmio[0x48 * sizeof(uint32_t)].ExpectRead(0xFFFFFFFF).ExpectWrite(0xFFFFFFFF);  // pull_en
  });

  fdf::Arena arena('GPIO');
  auto config = fuchsia_hardware_pin::wire::Configuration::Builder(arena)
                    .pull(fuchsia_hardware_pin::Pull::kUp)
                    .Build();

  {
    fdf::WireUnownedResult result = client().buffer(arena)->Configure(0x21, config);
    ASSERT_TRUE(result.ok());
    EXPECT_TRUE(result->is_ok());
  }

  {
    fdf::WireUnownedResult result =
        client().buffer(arena)->SetBufferMode(0x21, fuchsia_hardware_gpio::BufferMode::kInput);
    ASSERT_TRUE(result.ok());
    EXPECT_TRUE(result->is_ok());
  }
}

TEST_F(S905d2AmlGpioTest, S905d2PullDown) {
  WithMmio([](auto& mmio) {
    mmio[0x10 * sizeof(uint32_t)].ExpectRead(0xFFFFFFFF).ExpectWrite(0xFFFFFFFF);  // oen
    mmio[0x3a * sizeof(uint32_t)].ExpectRead(0xFFFFFFFF).ExpectWrite(0xFFFFFFFE);  // pull
    mmio[0x48 * sizeof(uint32_t)].ExpectRead(0xFFFFFFFF).ExpectWrite(0xFFFFFFFF);  // pull_en
  });

  fdf::Arena arena('GPIO');
  auto config = fuchsia_hardware_pin::wire::Configuration::Builder(arena)
                    .pull(fuchsia_hardware_pin::Pull::kDown)
                    .Build();

  {
    fdf::WireUnownedResult result = client().buffer(arena)->Configure(0x20, config);
    ASSERT_TRUE(result.ok());
    EXPECT_TRUE(result->is_ok());
  }

  {
    fdf::WireUnownedResult result =
        client().buffer(arena)->SetBufferMode(0x20, fuchsia_hardware_gpio::BufferMode::kInput);
    ASSERT_TRUE(result.ok());
    EXPECT_TRUE(result->is_ok());
  }
}

TEST_F(A113AmlGpioTest, A113NoPullFail) {
  fdf::Arena arena('GPIO');
  auto config = fuchsia_hardware_pin::wire::Configuration::Builder(arena)
                    .pull(fuchsia_hardware_pin::Pull::kNone)
                    .Build();
  fdf::WireUnownedResult result = client().buffer(arena)->Configure(0xFFFF, config);
  ASSERT_TRUE(result.ok());
  EXPECT_FALSE(result->is_ok());
}

// PinImplConfigOut Tests
TEST_F(A113AmlGpioTest, A113Out) {
  WithMmio([](auto& mmio) {
    mmio[0x0d * sizeof(uint32_t)].ExpectRead(0xFFFFFFFF).ExpectWrite(0xFFFFFFFF);  // output
    mmio[0x0c * sizeof(uint32_t)].ExpectRead(0xFFFFFFFF).ExpectWrite(0xFFFFFFFB);  // oen
  });

  fdf::Arena arena('GPIO');
  fdf::WireUnownedResult result =
      client().buffer(arena)->SetBufferMode(0x19, fuchsia_hardware_gpio::BufferMode::kOutputHigh);

  ASSERT_TRUE(result.ok());
  EXPECT_TRUE(result->is_ok());
}

// PinImplRead Tests
TEST_F(A113AmlGpioTest, A113Read) {
  WithMmio([](auto& mmio) {
    mmio[0x12 * sizeof(uint32_t)].ExpectRead(0xFFFFFFFF).ExpectWrite(0xFFFFFFFF);  // oen
    mmio[0x3c * sizeof(uint32_t)].ExpectRead(0xFFFFFFFF).ExpectWrite(0xFFFFFFFF);  // pull
    mmio[0x4a * sizeof(uint32_t)].ExpectRead(0xFFFFFFFF).ExpectWrite(0xFFFFFFDF);  // pull_en

    mmio[0x14 * sizeof(uint32_t)].ExpectRead(0x00000020);  // read 0x01.
    mmio[0x14 * sizeof(uint32_t)].ExpectRead(0x00000000);  // read 0x00.
    mmio[0x14 * sizeof(uint32_t)].ExpectRead(0x00000020);  // read 0x01.
  });

  fdf::Arena arena('GPIO');

  auto config = fuchsia_hardware_pin::wire::Configuration::Builder(arena)
                    .pull(fuchsia_hardware_pin::Pull::kNone)
                    .Build();

  {
    fdf::WireUnownedResult result = client().buffer(arena)->Configure(5, config);
    ASSERT_TRUE(result.ok());
    EXPECT_TRUE(result->is_ok());
  }

  {
    fdf::WireUnownedResult result =
        client().buffer(arena)->SetBufferMode(5, fuchsia_hardware_gpio::BufferMode::kInput);
    ASSERT_TRUE(result.ok());
    EXPECT_TRUE(result->is_ok());
  }

  {
    fdf::WireUnownedResult result = client().buffer(arena)->Read(5);
    ASSERT_TRUE(result.ok());
    ASSERT_TRUE(result->is_ok());
    EXPECT_EQ(result->value()->value, 0x01);
  }

  {
    fdf::WireUnownedResult result = client().buffer(arena)->Read(5);
    ASSERT_TRUE(result.ok());
    ASSERT_TRUE(result->is_ok());
    EXPECT_EQ(result->value()->value, 0x00);
  }

  {
    fdf::WireUnownedResult result = client().buffer(arena)->Read(5);
    ASSERT_TRUE(result.ok());
    ASSERT_TRUE(result->is_ok());
    EXPECT_EQ(result->value()->value, 0x01);
  }
}

// PinImplGetInterrupt Tests
TEST_F(A113AmlGpioTest, A113GetInterruptFail) {
  fdf::Arena arena('GPIO');
  fdf::WireUnownedResult result = client().buffer(arena)->GetInterrupt(0xFFFF, {});
  ASSERT_TRUE(result.ok());
  EXPECT_FALSE(result->is_ok());
}

TEST_F(A113AmlGpioTest, A113GetInterruptEdgeLow) {
  // Request edge low polarity. Expect the kernel polarity to be converted to edge high.
  CheckA113GetInterrupt(ZX_INTERRUPT_MODE_EDGE_HIGH, 0x0001'0001);
}

TEST_F(A113AmlGpioTest, A113GetInterruptEdgeHigh) {
  // Request edge high polarity. Expect the kernel polarity to stay as edge high.
  CheckA113GetInterrupt(ZX_INTERRUPT_MODE_EDGE_HIGH, 0x0000'0001);
}

TEST_F(A113AmlGpioTest, A113GetInterruptLevelLow) {
  // Request level low polarity. Expect the kernel polarity to be converted to level high.
  CheckA113GetInterrupt(ZX_INTERRUPT_MODE_LEVEL_HIGH, 0x0001'0000);
}

TEST_F(A113AmlGpioTest, A113GetInterruptLevelHigh) {
  // Request level high polarity. Expect the kernel polarity to stay as level high.
  CheckA113GetInterrupt(ZX_INTERRUPT_MODE_LEVEL_HIGH, 0x0000'0000);
}

// PinImplReleaseInterrupt Tests
TEST_F(A113AmlGpioTest, A113ReleaseInterruptFail) {
  fdf::Arena arena('GPIO');
  fdf::WireUnownedResult result = client().buffer(arena)->ReleaseInterrupt(0x66);
  ASSERT_TRUE(result.ok());
  EXPECT_FALSE(result->is_ok());
}

TEST_F(A113AmlGpioTest, A113ReleaseInterrupt) {
  WithInterruptMmio([](auto& interrupt_mmio) {
    interrupt_mmio[0x3c21 * sizeof(uint32_t)]
        .ExpectRead(0x00000000)
        .ExpectWrite(0x00000048);  // modify
    interrupt_mmio[0x3c20 * sizeof(uint32_t)].ExpectRead(0x00010001);
    interrupt_mmio[0x3c23 * sizeof(uint32_t)].ExpectRead(0x00000000).ExpectWrite(0x00000007);
  });

  fdf::Arena arena('GPIO');

  {
    fdf::WireUnownedResult result = client().buffer(arena)->GetInterrupt(0x0B, {});
    ASSERT_TRUE(result.ok());
    EXPECT_TRUE(result->is_ok());
  }

  {
    fdf::WireUnownedResult result = client().buffer(arena)->ReleaseInterrupt(0x0B);
    ASSERT_TRUE(result.ok());
    EXPECT_TRUE(result->is_ok());
  }
}

// PinImplConfigureInterrupt Tests
TEST_F(A113AmlGpioTest, A113ConfigureInterrupt) {
  WithInterruptMmio([](auto& interrupt_mmio) {
    interrupt_mmio[0x3c21 * sizeof(uint32_t)]
        .ExpectRead(0x00000000)
        .ExpectWrite(0x00000048);  // modify
    interrupt_mmio[0x3c20 * sizeof(uint32_t)].ExpectRead(0x00010001);
    interrupt_mmio[0x3c23 * sizeof(uint32_t)].ExpectRead(0x00000000).ExpectWrite(0x00000007);
    interrupt_mmio[0x3c20 * sizeof(uint32_t)]
        .ExpectRead(0x00010001)
        .ExpectWrite(0x00000001)  // polarity + for any edge.
        .ExpectRead(0x00000001)
        .ExpectWrite(0x00000000)
        .ExpectRead(0x00000000)
        .ExpectWrite(0x00010000)
        .ExpectRead(0x00010000)
        .ExpectWrite(0x00010001);
  });

  fdf::Arena arena('GPIO');

  {
    fdf::WireUnownedResult result = client().buffer(arena)->GetInterrupt(0x0B, {});
    ASSERT_TRUE(result.ok());
    EXPECT_TRUE(result->is_ok());
  }

  auto edge_high = fuchsia_hardware_gpio::wire::InterruptConfiguration::Builder(arena)
                       .mode(fuchsia_hardware_gpio::InterruptMode::kEdgeHigh)
                       .Build();

  {
    fdf::WireUnownedResult result = client().buffer(arena)->ConfigureInterrupt(0x0B, edge_high);
    ASSERT_TRUE(result.ok());
    EXPECT_TRUE(result->is_ok());
  }

  auto level_high = fuchsia_hardware_gpio::wire::InterruptConfiguration::Builder(arena)
                        .mode(fuchsia_hardware_gpio::InterruptMode::kLevelHigh)
                        .Build();

  {
    fdf::WireUnownedResult result = client().buffer(arena)->ConfigureInterrupt(0x0B, level_high);
    ASSERT_TRUE(result.ok());
    EXPECT_TRUE(result->is_ok());
  }

  auto level_low = fuchsia_hardware_gpio::wire::InterruptConfiguration::Builder(arena)
                       .mode(fuchsia_hardware_gpio::InterruptMode::kLevelLow)
                       .Build();

  {
    fdf::WireUnownedResult result = client().buffer(arena)->ConfigureInterrupt(0x0B, level_low);
    ASSERT_TRUE(result.ok());
    EXPECT_TRUE(result->is_ok());
  }

  auto edge_low = fuchsia_hardware_gpio::wire::InterruptConfiguration::Builder(arena)
                      .mode(fuchsia_hardware_gpio::InterruptMode::kEdgeLow)
                      .Build();

  {
    fdf::WireUnownedResult result = client().buffer(arena)->ConfigureInterrupt(0x0B, edge_low);
    ASSERT_TRUE(result.ok());
    EXPECT_TRUE(result->is_ok());
  }
}

TEST_F(A113AmlGpioTest, A113ConfigureThenGetInterrupt) {
  fdf::Arena arena('GPIO');

  // Configuring the interrupt first should not result in any MMIO accesses.

  auto edge_high = fuchsia_hardware_gpio::wire::InterruptConfiguration::Builder(arena)
                       .mode(fuchsia_hardware_gpio::InterruptMode::kEdgeHigh)
                       .Build();

  {
    fdf::WireUnownedResult result = client().buffer(arena)->ConfigureInterrupt(0x0B, edge_high);
    ASSERT_TRUE(result.ok());
    EXPECT_TRUE(result->is_ok());
  }

  WithInterruptMmio([](auto& interrupt_mmio) {
    interrupt_mmio[0x3c20 * sizeof(uint32_t)].ExpectRead(0x00000000).ExpectWrite(0x00000001);
    interrupt_mmio[0x3c21 * sizeof(uint32_t)].ExpectRead(0x00000000).ExpectWrite(0x00000048);
    interrupt_mmio[0x3c23 * sizeof(uint32_t)].ExpectRead(0x00000000).ExpectWrite(0x00000007);
  });

  {
    fdf::WireUnownedResult result = client().buffer(arena)->GetInterrupt(0x0B, {});
    ASSERT_TRUE(result.ok());
    EXPECT_TRUE(result->is_ok());
  }
}

// PinImplSetDriveStrength Tests
TEST_F(A113AmlGpioTest, A113SetDriveStrength) {
  fdf::Arena arena('GPIO');
  auto config =
      fuchsia_hardware_pin::wire::Configuration::Builder(arena).drive_strength_ua(2).Build();
  fdf::WireUnownedResult result = client().buffer(arena)->Configure(0x87, config);
  ASSERT_TRUE(result.ok());
  EXPECT_FALSE(result->is_ok());
}

TEST_F(S905d2AmlGpioTest, S905d2SetDriveStrength) {
  WithAoMmio([](auto& ao_mmio) {
    ao_mmio[0x08 * sizeof(uint32_t)].ExpectRead(0xFFFFFFFF).ExpectWrite(0xFFFFFFFB);
  });

  fdf::Arena arena('GPIO');
  auto config =
      fuchsia_hardware_pin::wire::Configuration::Builder(arena).drive_strength_ua(3000).Build();
  fdf::WireUnownedResult result = client().buffer(arena)->Configure(0x62, config);
  ASSERT_TRUE(result.ok());
  ASSERT_TRUE(result->is_ok());
  ASSERT_TRUE(result->value()->new_config.has_drive_strength_ua());
  EXPECT_EQ(result->value()->new_config.drive_strength_ua(), 3000);
}

TEST_F(S905d2AmlGpioTest, S905d2GetDriveStrength) {
  WithAoMmio(
      [](auto& mmio_region) { mmio_region[0x08 * sizeof(uint32_t)].ExpectRead(0xFFFFFFFB); });

  fdf::Arena arena('GPIO');
  auto config = fuchsia_hardware_pin::wire::Configuration::Builder(arena).Build();
  fdf::WireUnownedResult result = client().buffer(arena)->Configure(0x62, config);
  ASSERT_TRUE(result.ok());
  ASSERT_TRUE(result->is_ok());
  ASSERT_TRUE(result->value()->new_config.has_drive_strength_ua());
  EXPECT_EQ(result->value()->new_config.drive_strength_ua(), 3000);
}

TEST_F(S905d2AmlGpioTest, TimestampMonoInterruptOption) {
  WithPDev([](auto& pdev) {
    pdev.SetExpectedInterruptFlags(ZX_INTERRUPT_MODE_EDGE_HIGH | ZX_INTERRUPT_TIMESTAMP_MONO);
  });
  WithInterruptMmio([](auto& interrupt_mmio) {
    interrupt_mmio[0x3c20 * sizeof(uint32_t)].ExpectRead(0x0001'0001);

    // Modify IRQ index for IRQ pin.
    interrupt_mmio[0x3c21 * sizeof(uint32_t)].ExpectRead(0x00000000).ExpectWrite(0x00000017);
    // Interrupt select filter.
    interrupt_mmio[0x3c23 * sizeof(uint32_t)].ExpectRead(0x00000000).ExpectWrite(0x00000007);
  });

  constexpr auto kOptions = fuchsia_hardware_gpio::InterruptOptions::kTimestampMono;

  fdf::Arena arena('GPIO');
  fdf::WireUnownedResult result = client().buffer(arena)->GetInterrupt(0x0B, kOptions);
  ASSERT_TRUE(result.ok());
  EXPECT_TRUE(result->is_ok());
}

TEST_F(WakeableAmlGpioTest, WakeableInterruptOption) {
  WithPDev([](auto& pdev) { pdev.SetExpectedInterruptFlags(0); });
  WithInterruptMmio([](auto& interrupt_mmio) {
    interrupt_mmio[0x3c20 * sizeof(uint32_t)].ExpectRead(0x0001'0001);

    // Modify IRQ index for IRQ pin.
    interrupt_mmio[0x3c21 * sizeof(uint32_t)].ExpectRead(0x00000000).ExpectWrite(0x00000018);
    // Interrupt select filter.
    interrupt_mmio[0x3c23 * sizeof(uint32_t)].ExpectRead(0x00000000).ExpectWrite(0x00000007);
  });
  g_options = ZX_INTERRUPT_VIRTUAL | 0x20;

  fdf::Arena arena('GPIO');
  {
    auto config =
        fuchsia_hardware_pin::wire::Configuration::Builder(arena).wake_vector(true).Build();
    fdf::WireUnownedResult result = client().buffer(arena)->Configure(0x0C, config);
  }
  WithPDev([](auto& pdev) { pdev.SetExpectedInterruptFlags(ZX_INTERRUPT_MODE_EDGE_HIGH); });
  fdf::WireUnownedResult result = client().buffer(arena)->GetInterrupt(0x0C, {});
  ASSERT_TRUE(result.ok());
  EXPECT_TRUE(result->is_ok());
}

TEST_F(A113AmlGpioTest, DestroyInterruptOnRelease) {
  WithInterruptMmio([](auto& interrupt_mmio) {
    interrupt_mmio[0x3c21 * sizeof(uint32_t)]
        .ExpectRead(0x00000000)
        .ExpectWrite(0x00000048);  // modify
    interrupt_mmio[0x3c20 * sizeof(uint32_t)].ExpectRead(0x00010001);
    interrupt_mmio[0x3c23 * sizeof(uint32_t)].ExpectRead(0x00000000).ExpectWrite(0x00000007);
  });

  fdf::Arena arena('GPIO');

  zx::interrupt interrupt{};
  {
    fdf::WireUnownedResult result = client().buffer(arena)->GetInterrupt(0x0B, {});
    ASSERT_TRUE(result.ok());
    ASSERT_TRUE(result->is_ok());
    interrupt = std::move(result->value()->interrupt);
  }

  // FakePlatformDevice triggered the interrupt -- wait on it to make sure we have a working handle.
  EXPECT_EQ(interrupt.wait(nullptr), ZX_OK);

  {
    fdf::WireUnownedResult result = client().buffer(arena)->ReleaseInterrupt(0x0B);
    ASSERT_TRUE(result.ok());
    EXPECT_TRUE(result->is_ok());
  }

  // AmlGpio should have called zx_interrupt_destroy in the interrupt for this pin.
  EXPECT_EQ(interrupt.wait(nullptr), ZX_ERR_CANCELED);
}

TEST_F(A113AmlGpioTest, ExceedProvidedInterrupts) {
  fdf::Arena arena('GPIO');

  WithPDev([](auto& pdev) { pdev.SetExpectedInterruptFlags(ZX_INTERRUPT_MODE_LEVEL_HIGH); });

  {
    fdf::WireUnownedResult result = client().buffer(arena)->GetInterrupt(1, {});
    ASSERT_TRUE(result.ok());
    ASSERT_OK(result.value());
  }

  {
    fdf::WireUnownedResult result = client().buffer(arena)->GetInterrupt(2, {});
    ASSERT_TRUE(result.ok());
    ASSERT_OK(result.value());
  }

  {
    fdf::WireUnownedResult result = client().buffer(arena)->GetInterrupt(3, {});
    ASSERT_TRUE(result.ok());
    ASSERT_OK(result.value());
  }

  {
    fdf::WireUnownedResult result = client().buffer(arena)->GetInterrupt(4, {});
    ASSERT_TRUE(result.ok());
    ASSERT_OK(result.value());
  }

  {
    fdf::WireUnownedResult result = client().buffer(arena)->GetInterrupt(5, {});
    ASSERT_TRUE(result.ok());
    ASSERT_OK(result.value());
  }

  {
    fdf::WireUnownedResult result = client().buffer(arena)->GetInterrupt(6, {});
    ASSERT_TRUE(result.ok());
    ASSERT_OK(result.value());
  }

  {
    fdf::WireUnownedResult result = client().buffer(arena)->GetInterrupt(7, {});
    ASSERT_TRUE(result.ok());
    ASSERT_OK(result.value());
  }

  {
    fdf::WireUnownedResult result = client().buffer(arena)->GetInterrupt(8, {});
    ASSERT_TRUE(result.ok());
    ASSERT_OK(result.value());
  }

  {
    // Eight interrupts were provided, so this should fail.
    fdf::WireUnownedResult result = client().buffer(arena)->GetInterrupt(9, {});
    ASSERT_TRUE(result.ok());
    ASSERT_TRUE(result->is_error());
    EXPECT_EQ(result->error_value(), ZX_ERR_NO_RESOURCES);
  }
}

using A113AmlGpioStartTest = AmlGpioTestBase<PDEV_PID_AMLOGIC_A113>;
TEST_F(A113AmlGpioStartTest, TooManyProvidedInterrupts) {
  WithPDev([](auto& pdev) { pdev.SetInterruptCount(9); });

  aml_gpio_config::Config fake_config{{.suspend_enabled = false}};
  EXPECT_EQ(driver_test()
                .StartDriverWithCustomStartArgs([&](fdf::DriverStartArgs& start_args) {
                  start_args.config(fake_config.ToVmo());
                })
                .status_value(),
            ZX_ERR_INVALID_ARGS);
}

TEST_F(A113AmlGpioStartTest, TooManyWakeableInterrupts) {
  fuchsia_hardware_pin::Configuration pin_1_config{{.wake_vector = std::optional<bool>(true)}};
  fuchsia_hardware_pin::Configuration pin_2_config{{.wake_vector = std::optional<bool>(true)}};

  fuchsia_hardware_pinimpl::Metadata metadata{{
      .init_steps =
          std::vector<fuchsia_hardware_pinimpl::InitStep>{
              fuchsia_hardware_pinimpl::InitStep::WithCall({{
                  .pin = 1,
                  .call =
                      fuchsia_hardware_pinimpl::InitCall::WithPinConfig(std::move(pin_1_config)),
              }}),
              fuchsia_hardware_pinimpl::InitStep::WithCall({{
                  .pin = 2,
                  .call =
                      fuchsia_hardware_pinimpl::InitCall::WithPinConfig(std::move(pin_2_config)),
              }}),
          },
  }};

  WithPDev([&](auto& pdev) {
    // Only one interrupt is provided, so two wakeable interrupt pins should fail the Start() hook.
    pdev.SetInterruptCount(1);
    pdev.SetMetadata(metadata);
  });

  aml_gpio_config::Config fake_config{{.suspend_enabled = true}};
  EXPECT_EQ(driver_test()
                .StartDriverWithCustomStartArgs([&](fdf::DriverStartArgs& start_args) {
                  start_args.config(fake_config.ToVmo());
                })
                .status_value(),
            ZX_ERR_INVALID_ARGS);
}

using S905d2AmlGpioStartTest = AmlGpioTestBase<PDEV_PID_AMLOGIC_S905D2>;

constexpr uint32_t kVirtualInterruptOption = ZX_INTERRUPT_VIRTUAL;
constexpr uint32_t kWakeVectorOption = 0x20;

TEST_F(S905d2AmlGpioStartTest, WakeableInterruptFromGenericMetadataDevicePinStates) {
  using Value = fuchsia_driver_metadata::DictionaryValue;
  std::vector<fuchsia_driver_metadata::DictionaryEntry> entries = {
      {"pins._count", Value::WithInt64(2)},
      {"pins.0.pin", Value::WithInt64(0x0B)},
      {"pins.0.name", Value::WithStr("non-wake")},
      {"pins.1.pin", Value::WithInt64(0x0C)},
      {"pins.1.name", Value::WithStr("power")},

      {"device_pin_states._count", Value::WithInt64(1)},
      {"device_pin_states.0.name", Value::WithStr("gpio-buttons")},
      {"device_pin_states.0.states._count", Value::WithInt64(1)},
      {"device_pin_states.0.states.0.name", Value::WithStr("default")},
      {"device_pin_states.0.states.0.pins._count", Value::WithInt64(1)},
      {"device_pin_states.0.states.0.pins.0.pin", Value::WithInt64(0x0C)},
      {
          "device_pin_states.0.states.0.pins.0.call.pin_config.wake_vector",
          Value::WithBoolean(true),
      },
  };

  WithPDev([&](auto& pdev) {
    pdev.SetInterruptCount(8);
    pdev.SetExpectedInterruptFlags(ZX_INTERRUPT_MODE_LEVEL_HIGH);
    pdev.SetMetadata(fuchsia_driver_metadata::Dictionary{{.entries = std::move(entries)}});
  });

  aml_gpio_config::Config fake_config{{.suspend_enabled = true}};
  ASSERT_OK(driver_test().StartDriverWithCustomStartArgs(
      [&](fdf::DriverStartArgs& start_args) { start_args.config(fake_config.ToVmo()); }));

  zx::result pinimpl = driver_test().Connect<fuchsia_hardware_pinimpl::Service::Device>();
  ASSERT_OK(pinimpl);
  client().Bind(std::move(*pinimpl));

  fdf::Arena arena('GPIO');
  // Request a non-wakeable pin first; it must skip index 0, which is reserved for pin 0x0C.
  {
    g_options = kVirtualInterruptOption;
    fdf::WireUnownedResult result = client().buffer(arena)->GetInterrupt(0x0B, {});
    ASSERT_TRUE(result.ok());
    ASSERT_OK(result.value());
  }
  // Request the wakeable pin from device_pin_states; it must receive wakeable index 0.
  {
    g_options = kVirtualInterruptOption | kWakeVectorOption;
    fdf::WireUnownedResult result = client().buffer(arena)->GetInterrupt(0x0C, {});
    g_options = kVirtualInterruptOption;
    ASSERT_TRUE(result.ok());
    ASSERT_OK(result.value());
  }

  WithPDev([](auto& pdev) {
    EXPECT_EQ(pdev.requested_interrupt_indices(), (std::vector<uint32_t>{1, 0}));
  });

  ASSERT_OK(driver_test().StopDriver());
}

TEST_F(S905d2AmlGpioStartTest, WakeableInterruptFromGenericMetadataPins) {
  using Value = fuchsia_driver_metadata::DictionaryValue;
  std::vector<fuchsia_driver_metadata::DictionaryEntry> entries = {
      {"pins._count", Value::WithInt64(1)},
      {"pins.0.pin", Value::WithInt64(0x0C)},
      {"pins.0.name", Value::WithStr("power")},
      {"pins.0.wake_vector", Value::WithBoolean(true)},
  };

  WithPDev([&](auto& pdev) {
    pdev.SetInterruptCount(8);
    pdev.SetExpectedInterruptFlags(ZX_INTERRUPT_MODE_LEVEL_HIGH);
    pdev.SetMetadata(fuchsia_driver_metadata::Dictionary{{.entries = std::move(entries)}});
  });

  aml_gpio_config::Config fake_config{{.suspend_enabled = true}};
  ASSERT_OK(driver_test().StartDriverWithCustomStartArgs(
      [&](fdf::DriverStartArgs& start_args) { start_args.config(fake_config.ToVmo()); }));

  zx::result pinimpl = driver_test().Connect<fuchsia_hardware_pinimpl::Service::Device>();
  ASSERT_OK(pinimpl);
  client().Bind(std::move(*pinimpl));

  fdf::Arena arena('GPIO');
  {
    g_options = kVirtualInterruptOption;
    fdf::WireUnownedResult result = client().buffer(arena)->GetInterrupt(0x0B, {});
    ASSERT_TRUE(result.ok());
    ASSERT_OK(result.value());
  }
  {
    g_options = kVirtualInterruptOption | kWakeVectorOption;
    fdf::WireUnownedResult result = client().buffer(arena)->GetInterrupt(0x0C, {});
    g_options = kVirtualInterruptOption;
    ASSERT_TRUE(result.ok());
    ASSERT_OK(result.value());
  }

  WithPDev([](auto& pdev) {
    EXPECT_EQ(pdev.requested_interrupt_indices(), (std::vector<uint32_t>{1, 0}));
  });

  ASSERT_OK(driver_test().StopDriver());
}

TEST_F(S905d2AmlGpioStartTest, WakeableInterruptFromLegacyDevicePinStates) {
  fuchsia_hardware_pin::Configuration pin_config{{.wake_vector = true}};
  std::vector<fuchsia_hardware_pinimpl::PinConfiguration> pins;
  pins.push_back(fuchsia_hardware_pinimpl::PinConfiguration{{
      .pin = 0x0C,
      .call = fuchsia_hardware_pinimpl::InitCall::WithPinConfig(std::move(pin_config)),
  }});
  fuchsia_hardware_pinimpl::PinState default_state{{
      .name = "default",
      .pins = std::move(pins),
  }};
  fuchsia_hardware_pinimpl::DevicePinStates dev_states{{
      .name = "gpio-buttons",
      .states = {{std::move(default_state)}},
      .id = 1,
  }};
  fuchsia_hardware_pinimpl::Metadata metadata{{
      .device_pin_states = {{std::move(dev_states)}},
  }};

  WithPDev([&](auto& pdev) {
    pdev.SetInterruptCount(8);
    pdev.SetExpectedInterruptFlags(ZX_INTERRUPT_MODE_LEVEL_HIGH);
    pdev.SetMetadata(metadata);
  });

  aml_gpio_config::Config fake_config{{.suspend_enabled = true}};
  ASSERT_OK(driver_test().StartDriverWithCustomStartArgs(
      [&](fdf::DriverStartArgs& start_args) { start_args.config(fake_config.ToVmo()); }));

  zx::result pinimpl = driver_test().Connect<fuchsia_hardware_pinimpl::Service::Device>();
  ASSERT_OK(pinimpl);
  client().Bind(std::move(*pinimpl));

  fdf::Arena arena('GPIO');
  {
    g_options = kVirtualInterruptOption;
    fdf::WireUnownedResult result = client().buffer(arena)->GetInterrupt(0x0B, {});
    ASSERT_TRUE(result.ok());
    ASSERT_OK(result.value());
  }
  {
    g_options = kVirtualInterruptOption | kWakeVectorOption;
    fdf::WireUnownedResult result = client().buffer(arena)->GetInterrupt(0x0C, {});
    g_options = kVirtualInterruptOption;
    ASSERT_TRUE(result.ok());
    ASSERT_OK(result.value());
  }

  WithPDev([](auto& pdev) {
    EXPECT_EQ(pdev.requested_interrupt_indices(), (std::vector<uint32_t>{1, 0}));
  });

  ASSERT_OK(driver_test().StopDriver());
}

TEST_F(A113AmlGpioStartTest, TooManyWakeableInterruptsGenericMetadata) {
  using Value = fuchsia_driver_metadata::DictionaryValue;
  std::vector<fuchsia_driver_metadata::DictionaryEntry> entries = {
      {"pins._count", Value::WithInt64(1)},
      {"pins.0.pin", Value::WithInt64(1)},
      {"pins.0.wake_vector", Value::WithBoolean(true)},

      {"device_pin_states._count", Value::WithInt64(1)},
      {"device_pin_states.0.name", Value::WithStr("dev")},
      {"device_pin_states.0.states._count", Value::WithInt64(1)},
      {"device_pin_states.0.states.0.name", Value::WithStr("default")},
      {"device_pin_states.0.states.0.pins._count", Value::WithInt64(1)},
      {"device_pin_states.0.states.0.pins.0.pin", Value::WithInt64(2)},
      {
          "device_pin_states.0.states.0.pins.0.call.pin_config.wake_vector",
          Value::WithBoolean(true),
      },
  };

  WithPDev([&](auto& pdev) {
    pdev.SetInterruptCount(1);
    pdev.SetMetadata(fuchsia_driver_metadata::Dictionary{{.entries = std::move(entries)}});
  });

  aml_gpio_config::Config fake_config{{.suspend_enabled = true}};
  EXPECT_EQ(driver_test()
                .StartDriverWithCustomStartArgs([&](fdf::DriverStartArgs& start_args) {
                  start_args.config(fake_config.ToVmo());
                })
                .status_value(),
            ZX_ERR_INVALID_ARGS);
}

TEST_F(A113AmlGpioStartTest, InvalidGenericMetadataFailsStart) {
  using Value = fuchsia_driver_metadata::DictionaryValue;
  // Missing required pins._count field.
  std::vector<fuchsia_driver_metadata::DictionaryEntry> entries = {
      {"device_pin_states._count", Value::WithInt64(0)},
  };

  WithPDev([&](auto& pdev) {
    pdev.SetInterruptCount(1);
    pdev.SetMetadata(fuchsia_driver_metadata::Dictionary{{.entries = std::move(entries)}});
  });

  aml_gpio_config::Config fake_config{{.suspend_enabled = true}};
  EXPECT_EQ(driver_test()
                .StartDriverWithCustomStartArgs([&](fdf::DriverStartArgs& start_args) {
                  start_args.config(fake_config.ToVmo());
                })
                .status_value(),
            ZX_ERR_INVALID_ARGS);
}

}  // namespace gpio
