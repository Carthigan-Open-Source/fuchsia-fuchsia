// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/aml-usb-phy/aml-usb-phy.h"

#include <fidl/fuchsia.driver.metadata/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.connector/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.policy/cpp/fidl.h>
#include <lib/async_patterns/testing/cpp/dispatcher_bound.h>
#include <lib/driver/fake-mmio-reg/cpp/fake-mmio-reg.h>
#include <lib/driver/fake-platform-device/cpp/fake-pdev.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/fake-registers/fake-registers.h>
#include <lib/fit/defer.h>
#include <lib/zx/clock.h>
#include <lib/zx/interrupt.h>

#include <string>

#include <bind/fuchsia/cpp/bind.h>
#include <gtest/gtest.h>
#include <soc/aml-common/aml-registers.h>

#include "src/devices/registers/testing/mock-registers/mock-registers.h"
#include "src/devices/usb/drivers/aml-usb-phy/aml-usb-phy-device.h"
#include "src/devices/usb/drivers/aml-usb-phy/power-regs.h"
#include "src/devices/usb/drivers/aml-usb-phy/usb-phy-regs.h"
#include "src/devices/usb/drivers/aml-usb-phy/usb-phy3-regs.h"
#include "src/lib/testing/predicates/status.h"

namespace aml_usb_phy {

constexpr auto kRegisterBanks = 4;
constexpr auto kRegisterCount = 2048;

class FakeMmio {
 public:
  FakeMmio() : region_(sizeof(uint32_t), kRegisterCount) {
    for (size_t c = 0; c < kRegisterCount; c++) {
      region_[c * sizeof(uint32_t)].SetReadCallback([this, c]() { return reg_values_[c]; });
      region_[c * sizeof(uint32_t)].SetWriteCallback([this, c](uint64_t value) {
        reg_values_[c] = value;
        // Automatically acknowledge CR bus access for PHY3.
        if (c * sizeof(uint32_t) == PHY3_R4_OFFSET) {
          if (value & (1 << 19 /* cap_addr */ | 1 << 18 /* cap_data */ | 1 << 1 /* read */ |
                       1 << 0 /* write */)) {
            reg_values_[PHY3_R5_OFFSET >> 2] |= (1 << 16 /* cr_ack */);
          } else {
            reg_values_[PHY3_R5_OFFSET >> 2] &= ~(1 << 16 /* cr_ack */);
          }
        }
        // Automatically set PHY ready for USB 2.0 PHYs (U2P_R1).
        if (c * sizeof(uint32_t) == U2P_R1_OFFSET ||
            c * sizeof(uint32_t) == (U2P_R1_OFFSET + U2P_REGISTER_OFFSET)) {
          reg_values_[c] |= (1 << 0 /* phy_rdy */);
        }
      });
    }
  }

  fdf::MmioBuffer mmio() { return region_.GetMmioBuffer(); }

  uint64_t reg_values_[kRegisterCount] = {0};

 private:
  fake_mmio::FakeMmioRegRegion region_;
};

class TestAmlUsbPhyDevice : public AmlUsbPhyDevice {
 public:
  TestAmlUsbPhyDevice() = default;

  static DriverRegistration GetDriverRegistration() {
    return FUCHSIA_DRIVER_REGISTRATION_V1(
        fdf_internal::DriverServer2<TestAmlUsbPhyDevice>::initialize,
        fdf_internal::DriverServer2<TestAmlUsbPhyDevice>::destroy);
  }

  bool dwc2_connected() { return device()->dwc2_connected(); }
  FakeMmio& usbctrl_mmio() { return mmio_[0]; }

 private:
  zx::result<fdf::MmioBuffer> MapMmio(fdf::PDev& pdev, uint32_t idx) override {
    if (idx >= kRegisterBanks) {
      return zx::error(ZX_ERR_OUT_OF_RANGE);
    }
    return zx::ok(mmio_[idx].mmio());
  }

  FakeMmio mmio_[kRegisterBanks];
};

class AmlUsbPhyTestEnvironment : public fdf_testing::Environment {
 public:
  // If `dml_metadata` is true, provides the metadata that DML boards generate instead of the
  // legacy FIDL table. Non-Nelson boards omit `register-power` and `register-ao-rti`.
  void Init(const zx::interrupt& interrupt, bool dml_metadata = false,
            std::optional<std::string_view> board_name = "nelson",
            std::optional<std::string> host_port_id = std::nullopt,
            std::optional<std::string> otg_port_id = std::nullopt) {
    is_nelson_ = board_name == "nelson";
    zx::interrupt duplicate;
    ASSERT_OK(interrupt.duplicate(ZX_RIGHT_SAME_RIGHTS, &duplicate));
    std::map<uint32_t, zx::interrupt> irqs;
    irqs[0] = std::move(duplicate);
    fdf_fake::FakePDev::Config pdev_config{
        .irqs = std::move(irqs),
    };
    if (board_name.has_value()) {
      pdev_config.board_info = {{.board_name = std::string(*board_name)}};
    }
    pdev_.SetConfig(std::move(pdev_config));

    static constexpr fuchsia_hardware_usb_phy::AmlogicPhyType kPhyType =
        fuchsia_hardware_usb_phy::AmlogicPhyType::kG12A;
    static const std::vector<fuchsia_hardware_usb_phy::UsbPhyMode> kPhyModes = {
        {{.protocol = fuchsia_hardware_usb_phy::ProtocolVersion::kUsb20,
          .dr_mode = fuchsia_hardware_usb_phy::Mode::kHost,
          .is_otg_capable = false}},
        {{.protocol = fuchsia_hardware_usb_phy::ProtocolVersion::kUsb20,
          .dr_mode = fuchsia_hardware_usb_phy::Mode::kOtg,
          .is_otg_capable = true}},
        {{.protocol = fuchsia_hardware_usb_phy::ProtocolVersion::kUsb30,
          .dr_mode = fuchsia_hardware_usb_phy::Mode::kHost,
          .is_otg_capable = false}},
    };
    static const fuchsia_hardware_usb_phy::Metadata kMetadata{{
        .usb_phy_modes = kPhyModes,
        .phy_type = kPhyType,
    }};

    if (dml_metadata) {
      AddDmlMetadata(host_port_id, otg_port_id);
    } else {
      ASSERT_OK(
          pdev_.AddFidlMetadata(fuchsia_hardware_usb_phy::Metadata::kSerializableName, kMetadata));
    }

    if (is_nelson_) {
      // Reset writes issued by PowerOn().
      registers_.ExpectWrite<uint32_t>(RESET1_LEVEL_OFFSET,
                                       aml_registers::USB_RESET1_REGISTER_UNKNOWN_1_MASK, 0);
      registers_.ExpectWrite<uint32_t>(RESET1_LEVEL_OFFSET,
                                       aml_registers::USB_RESET1_REGISTER_UNKNOWN_1_MASK,
                                       aml_registers::USB_RESET1_REGISTER_UNKNOWN_1_MASK);
      registers_.ExpectWrite<uint32_t>(RESET1_LEVEL_OFFSET,
                                       aml_registers::USB_RESET1_LEVEL_UNKNOWN_MASK, 0);
    }
    registers_.ExpectWrite<uint32_t>(RESET1_LEVEL_OFFSET, aml_registers::USB_RESET1_LEVEL_MASK,
                                     aml_registers::USB_RESET1_LEVEL_MASK);
    registers_.ExpectWrite<uint32_t>(RESET1_REGISTER_OFFSET,
                                     aml_registers::USB_RESET1_REGISTER_UNKNOWN_1_MASK,
                                     aml_registers::USB_RESET1_REGISTER_UNKNOWN_1_MASK);
    registers_.ExpectWrite<uint32_t>(RESET1_LEVEL_OFFSET, aml_registers::USB_RESET1_LEVEL_MASK,
                                     ~aml_registers::USB_RESET1_LEVEL_MASK);
    registers_.ExpectWrite<uint32_t>(RESET1_LEVEL_OFFSET, aml_registers::USB_RESET1_LEVEL_MASK,
                                     aml_registers::USB_RESET1_LEVEL_MASK);

    power_registers_.SetMask<uint32_t>(aml_registers::HHI_MEM_PD_REG0_OFFSET,
                                       aml_registers::USB_PHY_POWER_MEM_PD_MASK);
    power_registers_.SetRegister<uint32_t>(aml_registers::HHI_MEM_PD_REG0_OFFSET, 0xffff'ffff);

    ao_rti_registers_.SetMask<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET,
                                        aml_registers::USB_PHY_AO_RTI_POWER_MASK);
    ao_rti_registers_.SetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET,
                                            0xffff'ffff);
    ao_rti_registers_.SetMask<uint32_t>(aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET,
                                        aml_registers::USB_PHY_AO_RTI_POWER_MASK);
    ao_rti_registers_.SetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET, 0xffff'ffff);
  }

  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override {
    {
      zx::result result = to_driver_vfs.AddService<fuchsia_hardware_platform_device::Service>(
          pdev_.GetInstanceHandler(fdf::Dispatcher::GetCurrent()->async_dispatcher()), "pdev");
      if (result.is_error()) {
        return result.take_error();
      }
    }

    {
      zx::result result = to_driver_vfs.AddService<fuchsia_hardware_registers::Service>(
          std::move(registers_.GetInstanceHandler()), "register-reset");
      if (result.is_error()) {
        return result.take_error();
      }
    }

    if (is_nelson_) {
      {
        zx::result result = to_driver_vfs.AddService<fuchsia_hardware_registers::Service>(
            power_registers_.GetInstanceHandler(), "register-power");
        if (result.is_error()) {
          return result.take_error();
        }
      }
      {
        zx::result result = to_driver_vfs.AddService<fuchsia_hardware_registers::Service>(
            ao_rti_registers_.GetInstanceHandler(), "register-ao-rti");
        if (result.is_error()) {
          return result.take_error();
        }
      }
    }

    return zx::ok();
  }

  mock_registers::MockRegisters& registers() { return registers_; }
  fake_registers::FakeRegisters& power_registers() { return power_registers_; }
  fake_registers::FakeRegisters& ao_rti_registers() { return ao_rti_registers_; }

  static constexpr uint32_t kXhciGlobalId = 0x12345678;
  static constexpr uint32_t kDwc2GlobalId = 0x9abcdef0;

 private:
  void AddDmlMetadata(const std::optional<std::string>& host_port_id,
                      const std::optional<std::string>& otg_port_id) {
    using fuchsia_driver_metadata::DictionaryValue;
    std::vector<fuchsia_driver_metadata::DictionaryEntry> config;
    config.emplace_back("phy_type", DictionaryValue::WithStr("G12_A"));
    config.emplace_back("usb_phy_modes._count", DictionaryValue::WithInt64(3));
    config.emplace_back("usb_phy_modes.0.protocol", DictionaryValue::WithStr("USB_2_0"));
    config.emplace_back("usb_phy_modes.0.dr_mode", DictionaryValue::WithStr("HOST"));
    config.emplace_back("usb_phy_modes.0.is_otg_capable", DictionaryValue::WithBoolean(false));
    if (host_port_id.has_value()) {
      config.emplace_back("usb_phy_modes.0.port_id", DictionaryValue::WithStr(*host_port_id));
    }
    config.emplace_back("usb_phy_modes.1.protocol", DictionaryValue::WithStr("USB_2_0"));
    config.emplace_back("usb_phy_modes.1.dr_mode", DictionaryValue::WithStr("OTG"));
    config.emplace_back("usb_phy_modes.1.is_otg_capable", DictionaryValue::WithBoolean(true));
    if (otg_port_id.has_value()) {
      config.emplace_back("usb_phy_modes.1.port_id", DictionaryValue::WithStr(*otg_port_id));
    }
    config.emplace_back("usb_phy_modes.2.protocol", DictionaryValue::WithStr("USB_3_0"));
    config.emplace_back("usb_phy_modes.2.dr_mode", DictionaryValue::WithStr("HOST"));
    config.emplace_back("usb_phy_modes.2.is_otg_capable", DictionaryValue::WithBoolean(false));
    if (host_port_id.has_value()) {
      config.emplace_back("usb_phy_modes.2.port_id", DictionaryValue::WithStr(*host_port_id));
    }
    ASSERT_OK(
        pdev_.AddFidlMetadata("fuchsia.hardware.usb.phy.AmlUsbPhyConfig",
                              fuchsia_driver_metadata::Dictionary{{.entries = std::move(config)}}));

    std::vector<fuchsia_driver_metadata::DictionaryEntry> ids;
    ids.emplace_back("phys._count", DictionaryValue::WithInt64(2));
    ids.emplace_back("phys.0.id", DictionaryValue::WithInt64(kDwc2GlobalId));
    ids.emplace_back("phys.0.name", DictionaryValue::WithStr("dwc2-phy"));
    ids.emplace_back("phys.1.id", DictionaryValue::WithInt64(kXhciGlobalId));
    ids.emplace_back("phys.1.name", DictionaryValue::WithStr("xhci"));
    ASSERT_OK(
        pdev_.AddFidlMetadata("fuchsia.hardware.usb.phy.Metadata",
                              fuchsia_driver_metadata::Dictionary{{.entries = std::move(ids)}}));
  }

  fdf_fake::FakePDev pdev_;
  bool is_nelson_ = true;
  mock_registers::MockRegisters registers_{fdf::Dispatcher::GetCurrent()->async_dispatcher()};
  fake_registers::FakeRegisters power_registers_{fdf::Dispatcher::GetCurrent()->async_dispatcher()};
  fake_registers::FakeRegisters ao_rti_registers_{
      fdf::Dispatcher::GetCurrent()->async_dispatcher()};
};

class AmlUsbPhyTestConfig {
 public:
  using DriverType = TestAmlUsbPhyDevice;
  using EnvironmentType = AmlUsbPhyTestEnvironment;
};

class AmlUsbPhyTest : public testing::Test {
 public:
  void SetUp() override {
    ASSERT_OK(zx::interrupt::create(zx::resource(), 0, ZX_INTERRUPT_VIRTUAL, &interrupt_));
    driver_test_.RunInEnvironmentTypeContext(
        [&](auto& env) { env.Init(interrupt_, UseDmlMetadata()); });
    ASSERT_OK(driver_test_.StartDriver());

    // Wait for Init() to publish initial children.
    // Init() includes an OTG stabilization delay of 1s plus Mode 0 (Host) publication.
    // In this test environment, xhci is added as a sibling of the driver node under the root.
    driver_test_.runtime().RunUntil([this]() {
      return driver_test_.RunInNodeContext<bool>(
          [](auto& node) { return node.children().size() == 1; });
    });
  }

  // Whether the test provides DML board metadata instead of the legacy FIDL table.
  virtual bool UseDmlMetadata() const { return false; }

  void TearDown() override {
    ASSERT_OK(driver_test_.StopDriver());
    driver_test_.RunInEnvironmentTypeContext(
        [](AmlUsbPhyTestEnvironment& env) { EXPECT_OK(env.registers().VerifyAll()); });
    ASSERT_NO_FATAL_FAILURE();
  }

  // This method fires the irq and then waits for the side effects of SetMode to have taken place.
  void TriggerInterruptAndCheckMode(fuchsia_hardware_usb_phy::Mode mode) {
    // Switch to appropriate mode. This will be read by the irq thread.
    driver_test_.RunInDriverContext([&](auto& driver) {
      driver.usbctrl_mmio().reg_values_[USB_R5_OFFSET >> 2] =
          (mode == fuchsia_hardware_usb_phy::Mode::kPeripheral) << 6;
    });

    // Trigger interrupt and wait for it to be acknowledged.
    interrupt_.trigger(0, zx::clock::get_boot());
    ASSERT_OK(interrupt_.wait_one(ZX_VIRTUAL_INTERRUPT_UNTRIGGERED, zx::time::infinite(), nullptr));

    driver_test_.RunInDriverContext([&](auto& driver) {
      // Check that mode is as expected.
      auto& phy = driver.device();
      EXPECT_EQ(phy->usbphy(fuchsia_hardware_usb_phy::ProtocolVersion::kUsb20, 0)->phy_mode(),
                fuchsia_hardware_usb_phy::Mode::kHost);
      EXPECT_EQ(phy->usbphy(fuchsia_hardware_usb_phy::ProtocolVersion::kUsb20, 1)->phy_mode(),
                mode);
      EXPECT_EQ(phy->usbphy(fuchsia_hardware_usb_phy::ProtocolVersion::kUsb30, 0)->phy_mode(),
                fuchsia_hardware_usb_phy::Mode::kHost);
    });
  }

  void CheckDevices(std::span<const std::string> devices) {
    driver_test_.RunInNodeContext([&](auto& node) {
      auto& children = node.children();

      // We expect the driver node itself to be present.
      ASSERT_TRUE(children.contains(std::string(AmlUsbPhyDevice::kDeviceName)));
      auto& aml_usb_phy_device_node_children =
          children.at(std::string(AmlUsbPhyDevice::kDeviceName)).children();

      for (const auto& device : devices) {
        EXPECT_TRUE(aml_usb_phy_device_node_children.contains(device));
      }
      // Verify no extra devices are present beyond the driver and the requested devices.
      ASSERT_EQ(aml_usb_phy_device_node_children.size(), devices.size());
    });
  }

 protected:
  fdf_testing::BackgroundDriverTest<AmlUsbPhyTestConfig>& driver_test() { return driver_test_; }

 private:
  fdf_testing::BackgroundDriverTest<AmlUsbPhyTestConfig> driver_test_;
  zx::interrupt interrupt_;
};

TEST_F(AmlUsbPhyTest, SetMode) {
  CheckDevices(std::vector<std::string>{"xhci"});

  // Trigger interrupt configuring initial Host mode.
  TriggerInterruptAndCheckMode(fuchsia_hardware_usb_phy::Mode::kHost);
  // Nothing should've changed.
  CheckDevices(std::vector<std::string>{"xhci"});

  // Trigger interrupt, and switch to Peripheral mode.
  TriggerInterruptAndCheckMode(fuchsia_hardware_usb_phy::Mode::kPeripheral);
  // PHY 0 and 2 are still in Host mode (xhci), while PHY 1 is now in Peripheral mode (dwc2).
  CheckDevices(std::vector<std::string>{"xhci", "dwc2-phy"});

  // Trigger interrupt, and switch (back) to Host mode.
  TriggerInterruptAndCheckMode(fuchsia_hardware_usb_phy::Mode::kHost);
  // The dwc2 device should be removed, leaving only xhci.
  CheckDevices(std::vector<std::string>{"xhci"});
}

TEST_F(AmlUsbPhyTest, ConnectStatusChanged) {
  CheckDevices(std::vector<std::string>{"xhci"});

  zx::result xhci_phy = driver_test().Connect<fuchsia_hardware_usb_phy::Service::Device>("xhci");
  ASSERT_OK(xhci_phy);

  auto call_connect_status = [this](fidl::UnownedClientEnd<fuchsia_hardware_usb_phy::UsbPhy> phy,
                                    bool connected) -> zx::result<> {
    return driver_test().runtime().PerformBlockingWork([phy, connected]() -> zx::result<> {
      auto wire_result = fidl::WireCall(phy)->ConnectStatusChanged(connected, {});
      if (!wire_result.ok()) {
        return zx::error(wire_result.status());
      }
      if (wire_result.value().is_error()) {
        return zx::error(wire_result.value().error_value());
      }
      return zx::ok();
    });
  };

  ASSERT_OK(call_connect_status(xhci_phy->borrow(), true));
  driver_test().RunInDriverContext([](auto& driver) { EXPECT_FALSE(driver.dwc2_connected()); });

  TriggerInterruptAndCheckMode(fuchsia_hardware_usb_phy::Mode::kPeripheral);
  CheckDevices(std::vector<std::string>{"xhci", "dwc2-phy"});

  zx::result dwc2_phy =
      driver_test().Connect<fuchsia_hardware_usb_phy::Service::Device>("dwc2-phy");
  ASSERT_OK(dwc2_phy);

  ASSERT_OK(call_connect_status(dwc2_phy->borrow(), true));
  driver_test().RunInDriverContext([](auto& driver) { EXPECT_TRUE(driver.dwc2_connected()); });

  // Host-role "xhci" calls must not overwrite peripheral-role dwc2_connected_.
  ASSERT_OK(call_connect_status(xhci_phy->borrow(), false));
  driver_test().RunInDriverContext([](auto& driver) { EXPECT_TRUE(driver.dwc2_connected()); });

  ASSERT_OK(call_connect_status(dwc2_phy->borrow(), false));
  driver_test().RunInDriverContext([](auto& driver) { EXPECT_FALSE(driver.dwc2_connected()); });

  ASSERT_OK(call_connect_status(xhci_phy->borrow(), true));
  driver_test().RunInDriverContext([](auto& driver) { EXPECT_FALSE(driver.dwc2_connected()); });
}

// Returns the value of the `fuchsia.ID` property of `node`, if any.
std::optional<uint32_t> GetIdProperty(const fdf_testing::TestNode& node) {
  std::optional<uint32_t> id;
  for (const fuchsia_driver_framework::NodeProperty2& property : node.GetProperties()) {
    if (property.key() == bind_fuchsia::ID) {
      EXPECT_FALSE(id.has_value()) << "Duplicate fuchsia.ID property";
      if (!property.value().int_value().has_value()) {
        ADD_FAILURE() << "fuchsia.ID property isn't an integer";
        continue;
      }
      id = property.value().int_value().value();
    }
  }
  return id;
}

TEST_F(AmlUsbPhyTest, NoGlobalId) {
  driver_test().RunInNodeContext([](fdf_testing::TestNode& node) {
    auto& children = node.children().at(std::string(AmlUsbPhyDevice::kDeviceName)).children();
    EXPECT_FALSE(GetIdProperty(children.at("xhci")).has_value());
  });
}

class AmlUsbPhyDmlTest : public AmlUsbPhyTest {
 public:
  bool UseDmlMetadata() const override { return true; }
};

// The global IDs from the DML board's PHY metadata are published as `fuchsia.ID`, including when
// a child is re-published after a mode switch.
TEST_F(AmlUsbPhyDmlTest, GlobalId) {
  CheckDevices(std::vector<std::string>{"xhci"});
  driver_test().RunInNodeContext([](fdf_testing::TestNode& node) {
    auto& children = node.children().at(std::string(AmlUsbPhyDevice::kDeviceName)).children();
    EXPECT_EQ(GetIdProperty(children.at("xhci")), AmlUsbPhyTestEnvironment::kXhciGlobalId);
  });

  TriggerInterruptAndCheckMode(fuchsia_hardware_usb_phy::Mode::kPeripheral);
  CheckDevices(std::vector<std::string>{"xhci", "dwc2-phy"});
  driver_test().RunInNodeContext([](fdf_testing::TestNode& node) {
    auto& children = node.children().at(std::string(AmlUsbPhyDevice::kDeviceName)).children();
    EXPECT_EQ(GetIdProperty(children.at("xhci")), AmlUsbPhyTestEnvironment::kXhciGlobalId);
    EXPECT_EQ(GetIdProperty(children.at("dwc2-phy")), AmlUsbPhyTestEnvironment::kDwc2GlobalId);
  });
}

TEST_F(AmlUsbPhyTest, PowerOnSequencesMemPd) {
  driver_test().RunInEnvironmentTypeContext([](AmlUsbPhyTestEnvironment& env) {
    const auto writes = env.power_registers().writes();
    ASSERT_EQ(writes.size(), 3u);

    EXPECT_EQ(writes[0].offset, HHI_MEM_PD_REG0::Get().addr());
    EXPECT_EQ(writes[0].mask, aml_registers::USB_PHY_POWER_MEM_PD_MASK);
    EXPECT_EQ(writes[0].value,
              HHI_MEM_PD_REG0::Get().FromValue(0).set_usb_comb_pd(0).set_ge2d_pd(0xff).reg_value());

    EXPECT_EQ(writes[1].offset, HHI_MEM_PD_REG0::Get().addr());
    EXPECT_EQ(writes[1].mask, aml_registers::USB_PHY_POWER_MEM_PD_MASK);
    EXPECT_EQ(writes[1].value,
              HHI_MEM_PD_REG0::Get().FromValue(0).set_usb_comb_pd(0).set_ge2d_pd(0).reg_value());

    EXPECT_EQ(writes[2].offset, HHI_MEM_PD_REG0::Get().addr());
    EXPECT_EQ(writes[2].mask, aml_registers::USB_PHY_POWER_MEM_PD_MASK);
    EXPECT_EQ(writes[2].value,
              HHI_MEM_PD_REG0::Get().FromValue(0).set_usb_comb_pd(0).set_ge2d_pd(0xff).reg_value());

    auto final_mem_pd = HHI_MEM_PD_REG0::Get().FromValue(
        env.power_registers().GetRegister<uint32_t>(HHI_MEM_PD_REG0::Get().addr()));
    EXPECT_EQ(final_mem_pd.usb_comb_pd(), 0u);
    EXPECT_EQ(final_mem_pd.ge2d_pd(), 0xffu);
    EXPECT_EQ(final_mem_pd.reg_value(),
              HHI_MEM_PD_REG0::Get().FromValue(0xffff'ffff).set_usb_comb_pd(0).reg_value());
  });
}

TEST_F(AmlUsbPhyTest, PowerOnSequencesAoRti) {
  driver_test().RunInEnvironmentTypeContext([](AmlUsbPhyTestEnvironment& env) {
    const auto writes = env.ao_rti_registers().writes();
    ASSERT_EQ(writes.size(), 8u);

    auto expect_sleep_write = [](const auto& write, uint32_t usb, uint32_t pci, uint32_t ge2d) {
      EXPECT_EQ(write.offset, aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET);
      EXPECT_EQ(write.mask, aml_registers::USB_PHY_AO_RTI_POWER_MASK);
      EXPECT_EQ(write.value, AO_RTI_GEN_PWR_SLEEP0::Get()
                                 .FromValue(0)
                                 .set_usb_comb_power_off(usb)
                                 .set_pci_comb_power_off(pci)
                                 .set_ge2d_power_off(ge2d)
                                 .reg_value());
    };
    auto expect_iso_write = [](const auto& write, uint32_t usb, uint32_t pci, uint32_t ge2d) {
      EXPECT_EQ(write.offset, aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET);
      EXPECT_EQ(write.mask, aml_registers::USB_PHY_AO_RTI_POWER_MASK);
      EXPECT_EQ(write.value, AO_RTI_GEN_PWR_ISO0::Get()
                                 .FromValue(0)
                                 .set_usb_comb_isolation_enable(usb)
                                 .set_pci_comb_isolation_enable(pci)
                                 .set_ge2d_isolation_enable(ge2d)
                                 .reg_value());
    };

    expect_sleep_write(writes[0], 0, 1, 1);
    expect_iso_write(writes[1], 0, 1, 1);
    expect_sleep_write(writes[2], 0, 0, 1);
    expect_iso_write(writes[3], 0, 0, 1);
    expect_sleep_write(writes[4], 0, 0, 0);
    expect_iso_write(writes[5], 0, 0, 0);
    expect_iso_write(writes[6], 0, 0, 1);
    expect_sleep_write(writes[7], 0, 0, 1);

    constexpr uint32_t kNonUsbBits = ~aml_registers::USB_PHY_AO_RTI_POWER_MASK;
    const uint32_t final_sleep_val =
        env.ao_rti_registers().GetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET);
    EXPECT_EQ(
        final_sleep_val,
        kNonUsbBits | AO_RTI_GEN_PWR_SLEEP0::Get().FromValue(0).set_ge2d_power_off(1).reg_value());

    const uint32_t final_iso_val =
        env.ao_rti_registers().GetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET);
    EXPECT_EQ(final_iso_val,
              kNonUsbBits |
                  AO_RTI_GEN_PWR_ISO0::Get().FromValue(0).set_ge2d_isolation_enable(1).reg_value());
  });
}

TEST(AmlUsbPhyPowerFailureTest, RegisterErrorFailsStart) {
  struct TestCase {
    const char* name;
    void (*inject)(AmlUsbPhyTestEnvironment&, zx_status_t);
    zx_status_t status;
    size_t expected_power_writes;
    size_t expected_ao_rti_writes;
  };
  constexpr TestCase kCases[] = {
      {
          .name = "power_registers_get_masks",
          .inject = [](AmlUsbPhyTestEnvironment& env, zx_status_t status) {
            env.power_registers().InjectGetMasksError(status);
          },
          .status = ZX_ERR_INTERNAL,
          .expected_power_writes = 0,
          .expected_ao_rti_writes = 0,
      },
      {
          .name = "ao_rti_registers_get_masks",
          .inject = [](AmlUsbPhyTestEnvironment& env, zx_status_t status) {
            env.ao_rti_registers().InjectGetMasksError(status);
          },
          .status = ZX_ERR_INTERNAL,
          .expected_power_writes = 0,
          .expected_ao_rti_writes = 0,
      },
      {
          .name = "power_registers_write",
          .inject = [](AmlUsbPhyTestEnvironment& env, zx_status_t status) {
            env.power_registers().InjectNextWriteError(status);
          },
          .status = ZX_ERR_IO,
          .expected_power_writes = 1,
          .expected_ao_rti_writes = 1,
      },
      {
          .name = "ao_rti_registers_write",
          .inject = [](AmlUsbPhyTestEnvironment& env, zx_status_t status) {
            env.ao_rti_registers().InjectNextWriteError(status);
          },
          .status = ZX_ERR_IO,
          .expected_power_writes = 0,
          .expected_ao_rti_writes = 1,
      },
  };

  for (const TestCase& tc : kCases) {
    SCOPED_TRACE(tc.name);
    fdf_testing::BackgroundDriverTest<AmlUsbPhyTestConfig> driver_test;
    zx::interrupt interrupt;
    ASSERT_OK(zx::interrupt::create(zx::resource(), 0, ZX_INTERRUPT_VIRTUAL, &interrupt));
    driver_test.RunInEnvironmentTypeContext([&](AmlUsbPhyTestEnvironment& env) {
      env.Init(interrupt);
      tc.inject(env, tc.status);
    });
    EXPECT_STATUS(driver_test.StartDriver(), tc.status);
    driver_test.RunInEnvironmentTypeContext([&](AmlUsbPhyTestEnvironment& env) {
      EXPECT_EQ(env.power_registers().writes().size(), tc.expected_power_writes);
      EXPECT_EQ(env.ao_rti_registers().writes().size(), tc.expected_ao_rti_writes);
    });
  }
}

TEST(AmlUsbPhyPowerFailureTest, GetBoardInfoErrorFailsStart) {
  fdf_testing::BackgroundDriverTest<AmlUsbPhyTestConfig> driver_test;
  zx::interrupt interrupt;
  ASSERT_OK(zx::interrupt::create(zx::resource(), 0, ZX_INTERRUPT_VIRTUAL, &interrupt));
  driver_test.RunInEnvironmentTypeContext([&](AmlUsbPhyTestEnvironment& env) {
    env.Init(interrupt, /*dml_metadata=*/false, std::nullopt);
  });
  EXPECT_STATUS(driver_test.StartDriver(), ZX_ERR_NOT_SUPPORTED);
}

TEST(AmlUsbPhyNonNelsonTest, StartsWithoutPowerOrAoRtiRegisters) {
  for (std::string_view board_name : {"astro", "sherlock", "vim3"}) {
    SCOPED_TRACE(board_name);
    fdf_testing::BackgroundDriverTest<AmlUsbPhyTestConfig> driver_test;
    zx::interrupt interrupt;
    ASSERT_OK(zx::interrupt::create(zx::resource(), 0, ZX_INTERRUPT_VIRTUAL, &interrupt));
    driver_test.RunInEnvironmentTypeContext([&](AmlUsbPhyTestEnvironment& env) {
      env.Init(interrupt, /*dml_metadata=*/false, board_name);
    });
    ASSERT_OK(driver_test.StartDriver());

    driver_test.runtime().RunUntil([&]() {
      return driver_test.RunInNodeContext<bool>(
          [](auto& node) { return node.children().size() == 1; });
    });

    ASSERT_OK(driver_test.StopDriver());
    driver_test.RunInEnvironmentTypeContext([](AmlUsbPhyTestEnvironment& env) {
      EXPECT_OK(env.registers().VerifyAll());
      EXPECT_TRUE(env.power_registers().writes().empty());
      EXPECT_TRUE(env.ao_rti_registers().writes().empty());
    });
  }
}

TEST_F(AmlUsbPhyTest, RoleServiceDefaultPortIdsAndTransitions) {
  // Wait for Init()'s 1s OTG stabilization task so the OTG PHY settles deterministically
  // (iddig_curr == 0 -> Mode::kHost in FakeMmio) before querying WatchRole().
  driver_test().runtime().RunUntil([&]() {
    return driver_test().RunInDriverContext<bool>([](auto& drv) {
      return drv.device()
                 ->usbphy(fuchsia_hardware_usb_phy::ProtocolVersion::kUsb20, 1)
                 ->phy_mode() != fuchsia_hardware_usb_phy::Mode::kUnknown;
    });
  });

  zx::result host_client_end =
      driver_test().Connect<fuchsia_hardware_usb_policy::RoleService::Watcher>("host");
  ASSERT_OK(host_client_end);
  zx::result otg_client_end =
      driver_test().Connect<fuchsia_hardware_usb_policy::RoleService::Watcher>("otg");
  ASSERT_OK(otg_client_end);

  // Host port reports DataRole::kHost immediately.
  auto host_update = fidl::Call(*host_client_end)->WatchRole();
  ASSERT_TRUE(host_update.is_ok()) << host_update.error_value().FormatDescription();
  EXPECT_EQ(host_update->data_role(), fuchsia_hardware_usb_connector::DataRole::kHost);
  EXPECT_EQ(host_update->port_id(), "host");
  EXPECT_EQ(host_update->fixed_role(), true);

  // OTG port settles to kHost from Init() (iddig_curr == 0 in FakeMmio).
  auto otg_initial = fidl::Call(*otg_client_end)->WatchRole();
  ASSERT_TRUE(otg_initial.is_ok()) << otg_initial.error_value().FormatDescription();
  EXPECT_EQ(otg_initial->data_role(), fuchsia_hardware_usb_connector::DataRole::kHost);
  EXPECT_EQ(otg_initial->port_id(), "otg");
  EXPECT_EQ(otg_initial->fixed_role(), false);

  // Switch OTG to peripheral (not yet connected -> kNone) and connect dwc2-phy.
  TriggerInterruptAndCheckMode(fuchsia_hardware_usb_phy::Mode::kPeripheral);
  CheckDevices(std::vector<std::string>{"xhci", "dwc2-phy"});

  auto otg_peripheral = fidl::Call(*otg_client_end)->WatchRole();
  ASSERT_TRUE(otg_peripheral.is_ok()) << otg_peripheral.error_value().FormatDescription();
  EXPECT_EQ(otg_peripheral->data_role(), fuchsia_hardware_usb_connector::DataRole::kNone);
  EXPECT_EQ(otg_peripheral->port_id(), "otg");
  EXPECT_EQ(otg_peripheral->fixed_role(), false);

  zx::result dwc2_phy =
      driver_test().Connect<fuchsia_hardware_usb_phy::Service::Device>("dwc2-phy");
  ASSERT_OK(dwc2_phy);

  auto wait_otg_pending = [&]() {
    driver_test().runtime().RunUntil([&]() {
      return driver_test().RunInDriverContext<bool>(
          [](auto& drv) { return drv.role_pending_watcher_count("otg") == 1; });
    });
  };

  // Park WatchRole on otg, then signal ConnectStatusChanged(true).
  fidl::Client<fuchsia_hardware_usb_policy::RoleWatcher> otg_client(
      std::move(*otg_client_end), fdf::Dispatcher::GetCurrent()->async_dispatcher());
  bool device_seen = false;
  std::optional<fuchsia_hardware_usb_connector::DataRole> observed_role;
  std::string observed_port_id;
  otg_client->WatchRole().Then(
      [&](fidl::Result<fuchsia_hardware_usb_policy::RoleWatcher::WatchRole>& res) {
        auto signal = fit::defer([&] { device_seen = true; });
        ASSERT_TRUE(res.is_ok()) << res.error_value().FormatDescription();
        observed_role = res->data_role();
        observed_port_id = res->port_id().value_or("");
        EXPECT_EQ(res->fixed_role(), false);
      });
  wait_otg_pending();

  {
    auto res = fidl::WireCall(*dwc2_phy)->ConnectStatusChanged(true, {});
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_ok());
  }
  driver_test().runtime().RunUntil([&]() { return device_seen; });
  EXPECT_EQ(observed_role, fuchsia_hardware_usb_connector::DataRole::kDevice);
  EXPECT_EQ(observed_port_id, "otg");

  // Direct kDevice -> kHost switch (without an explicit ConnectStatusChanged(false)) must clear
  // dwc2_connected_, transition through kNone during dwc2 teardown, and settle at kHost.
  bool none_during_teardown_seen = false;
  std::optional<fuchsia_hardware_usb_connector::DataRole> teardown_role;
  otg_client->WatchRole().Then(
      [&](fidl::Result<fuchsia_hardware_usb_policy::RoleWatcher::WatchRole>& res) {
        auto signal = fit::defer([&] { none_during_teardown_seen = true; });
        ASSERT_TRUE(res.is_ok()) << res.error_value().FormatDescription();
        teardown_role = res->data_role();
        EXPECT_EQ(res->fixed_role(), false);
      });
  wait_otg_pending();
  TriggerInterruptAndCheckMode(fuchsia_hardware_usb_phy::Mode::kHost);
  driver_test().runtime().RunUntil([&]() { return none_during_teardown_seen; });
  EXPECT_EQ(teardown_role, fuchsia_hardware_usb_connector::DataRole::kNone);

  // Follow-up WatchRole observes settled kHost.
  bool host_seen = false;
  otg_client->WatchRole().Then(
      [&](fidl::Result<fuchsia_hardware_usb_policy::RoleWatcher::WatchRole>& res) {
        auto signal = fit::defer([&] { host_seen = true; });
        ASSERT_TRUE(res.is_ok()) << res.error_value().FormatDescription();
        observed_role = res->data_role();
        EXPECT_EQ(res->fixed_role(), false);
      });
  driver_test().runtime().RunUntil([&]() { return host_seen; });
  EXPECT_EQ(observed_role, fuchsia_hardware_usb_connector::DataRole::kHost);

  // A stale ConnectStatusChanged(true) arriving on the old dwc2-phy handle while in Host mode
  // must be ignored and must not poison a subsequent switch back to Peripheral mode.
  {
    auto res = fidl::WireCall(*dwc2_phy)->ConnectStatusChanged(true, {});
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_ok());
  }
  bool back_to_none_seen = false;
  otg_client->WatchRole().Then(
      [&](fidl::Result<fuchsia_hardware_usb_policy::RoleWatcher::WatchRole>& res) {
        auto signal = fit::defer([&] { back_to_none_seen = true; });
        ASSERT_TRUE(res.is_ok()) << res.error_value().FormatDescription();
        observed_role = res->data_role();
        EXPECT_EQ(res->fixed_role(), false);
      });
  wait_otg_pending();
  TriggerInterruptAndCheckMode(fuchsia_hardware_usb_phy::Mode::kPeripheral);
  driver_test().runtime().RunUntil([&]() { return back_to_none_seen; });
  EXPECT_EQ(observed_role, fuchsia_hardware_usb_connector::DataRole::kNone);
}

TEST_F(AmlUsbPhyTest, RoleServiceBadStateAndClientCap) {
  zx::result client_end =
      driver_test().Connect<fuchsia_hardware_usb_policy::RoleService::Watcher>("host");
  ASSERT_OK(client_end);
  fidl::Client<fuchsia_hardware_usb_policy::RoleWatcher> client(
      std::move(*client_end), fdf::Dispatcher::GetCurrent()->async_dispatcher());

  // Consume initial reply.
  bool initial_done = false;
  client->WatchRole().Then(
      [&](fidl::Result<fuchsia_hardware_usb_policy::RoleWatcher::WatchRole>& res) {
        auto signal = fit::defer([&] { initial_done = true; });
        ASSERT_TRUE(res.is_ok());
      });
  driver_test().runtime().RunUntil([&]() { return initial_done; });

  // Park one call and issue a second concurrent WatchRole -> ZX_ERR_BAD_STATE.
  client->WatchRole().Then([](auto&) {});
  bool bad_state_seen = false;
  zx_status_t err_status = ZX_OK;
  client->WatchRole().Then(
      [&](fidl::Result<fuchsia_hardware_usb_policy::RoleWatcher::WatchRole>& res) {
        auto signal = fit::defer([&] { bad_state_seen = true; });
        ASSERT_TRUE(res.is_error());
        ASSERT_TRUE(res.error_value().is_domain_error());
        err_status = res.error_value().domain_error();
      });
  driver_test().runtime().RunUntil([&]() { return bad_state_seen; });
  EXPECT_STATUS(err_status, ZX_ERR_BAD_STATE);

  // Fill up to kMaxRoleWatchers (1 already connected -> connect 15 more).
  std::vector<fidl::ClientEnd<fuchsia_hardware_usb_policy::RoleWatcher>> extra_clients;
  for (size_t i = 1; i < AmlUsbPhyDevice::kMaxRoleWatchers; ++i) {
    zx::result c = driver_test().Connect<fuchsia_hardware_usb_policy::RoleService::Watcher>("host");
    ASSERT_OK(c);
    extra_clients.push_back(std::move(*c));
  }
  driver_test().runtime().RunUntil([&]() {
    return driver_test().RunInDriverContext<bool>([](auto& drv) {
      return drv.role_watcher_count("host") == AmlUsbPhyDevice::kMaxRoleWatchers;
    });
  });

  // 17th client is rejected with ZX_ERR_NO_RESOURCES epitaph.
  class EpitaphHandler : public fidl::AsyncEventHandler<fuchsia_hardware_usb_policy::RoleWatcher> {
   public:
    void on_fidl_error(fidl::UnbindInfo error) override {
      status = error.status();
      done = true;
    }
    void handle_unknown_event(
        fidl::UnknownEventMetadata<fuchsia_hardware_usb_policy::RoleWatcher> metadata) override {}
    zx_status_t status = ZX_OK;
    bool done = false;
  };
  zx::result excess =
      driver_test().Connect<fuchsia_hardware_usb_policy::RoleService::Watcher>("host");
  ASSERT_OK(excess);
  EpitaphHandler epitaph_handler;
  fidl::Client<fuchsia_hardware_usb_policy::RoleWatcher> excess_client(
      std::move(*excess), fdf::Dispatcher::GetCurrent()->async_dispatcher(), &epitaph_handler);
  driver_test().runtime().RunUntil([&]() { return epitaph_handler.done; });
  EXPECT_STATUS(epitaph_handler.status, ZX_ERR_NO_RESOURCES);

  // Closing one client frees a slot.
  extra_clients.pop_back();
  driver_test().runtime().RunUntil([&]() {
    return driver_test().RunInDriverContext<bool>([](auto& drv) {
      return drv.role_watcher_count("host") == AmlUsbPhyDevice::kMaxRoleWatchers - 1;
    });
  });
  zx::result replacement =
      driver_test().Connect<fuchsia_hardware_usb_policy::RoleService::Watcher>("host");
  ASSERT_OK(replacement);
  auto replacement_res = fidl::Call(*replacement)->WatchRole();
  ASSERT_TRUE(replacement_res.is_ok()) << replacement_res.error_value().FormatDescription();
}

TEST(AmlUsbPhyDmlPortIdTest, CustomBoardPortIdsFromDml) {
  fdf_testing::BackgroundDriverTest<AmlUsbPhyTestConfig> driver_test;
  zx::interrupt interrupt;
  ASSERT_OK(zx::interrupt::create(zx::resource(), 0, ZX_INTERRUPT_VIRTUAL, &interrupt));
  driver_test.RunInEnvironmentTypeContext([&](AmlUsbPhyTestEnvironment& env) {
    env.Init(interrupt, /*dml_metadata=*/true, /*board_name=*/"nelson",
             /*host_port_id=*/"usb-a", /*otg_port_id=*/"usb-c");
  });
  ASSERT_OK(driver_test.StartDriver());
  driver_test.runtime().RunUntil([&]() {
    return driver_test.RunInNodeContext<bool>([](auto& node) {
      return node.children().size() == 1;
    }) && driver_test.RunInDriverContext<bool>([](auto& drv) {
      return drv.device()
                 ->usbphy(fuchsia_hardware_usb_phy::ProtocolVersion::kUsb20, 1)
                 ->phy_mode() != fuchsia_hardware_usb_phy::Mode::kUnknown;
    });
  });

  zx::result usba = driver_test.Connect<fuchsia_hardware_usb_policy::RoleService::Watcher>("usb-a");
  ASSERT_OK(usba);
  auto usba_res = fidl::Call(*usba)->WatchRole();
  ASSERT_TRUE(usba_res.is_ok()) << usba_res.error_value().FormatDescription();
  EXPECT_EQ(usba_res->data_role(), fuchsia_hardware_usb_connector::DataRole::kHost);
  EXPECT_EQ(usba_res->port_id(), "usb-a");
  EXPECT_EQ(usba_res->fixed_role(), true);

  zx::result usbc = driver_test.Connect<fuchsia_hardware_usb_policy::RoleService::Watcher>("usb-c");
  ASSERT_OK(usbc);
  auto usbc_res = fidl::Call(*usbc)->WatchRole();
  ASSERT_TRUE(usbc_res.is_ok()) << usbc_res.error_value().FormatDescription();
  EXPECT_EQ(usbc_res->data_role(), fuchsia_hardware_usb_connector::DataRole::kHost);
  EXPECT_EQ(usbc_res->port_id(), "usb-c");
  EXPECT_EQ(usbc_res->fixed_role(), false);

  ASSERT_OK(driver_test.StopDriver());
  driver_test.RunInEnvironmentTypeContext(
      [](AmlUsbPhyTestEnvironment& env) { EXPECT_OK(env.registers().VerifyAll()); });
}

TEST(AmlUsbPhyDmlPortIdTest, DuplicateHostAndOtgPortIdFailsStart) {
  fdf_testing::BackgroundDriverTest<AmlUsbPhyTestConfig> driver_test;
  zx::interrupt interrupt;
  ASSERT_OK(zx::interrupt::create(zx::resource(), 0, ZX_INTERRUPT_VIRTUAL, &interrupt));
  driver_test.RunInEnvironmentTypeContext([&](AmlUsbPhyTestEnvironment& env) {
    env.Init(interrupt, /*dml_metadata=*/true, /*board_name=*/"nelson",
             /*host_port_id=*/"same-port", /*otg_port_id=*/"same-port");
  });
  EXPECT_STATUS(driver_test.StartDriver(), ZX_ERR_INVALID_ARGS);
}

TEST(AmlUsbPhyDmlPortIdTest, InvalidPortIdWithSlashFailsStart) {
  fdf_testing::BackgroundDriverTest<AmlUsbPhyTestConfig> driver_test;
  zx::interrupt interrupt;
  ASSERT_OK(zx::interrupt::create(zx::resource(), 0, ZX_INTERRUPT_VIRTUAL, &interrupt));
  driver_test.RunInEnvironmentTypeContext([&](AmlUsbPhyTestEnvironment& env) {
    env.Init(interrupt, /*dml_metadata=*/true, /*board_name=*/"nelson",
             /*host_port_id=*/"usb-a", /*otg_port_id=*/"usb/c");
  });
  EXPECT_STATUS(driver_test.StartDriver(), ZX_ERR_INVALID_ARGS);
}

}  // namespace aml_usb_phy
