// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/board/lib/acpi/device-builder.h"

#include <lib/async-loop/cpp/loop.h>

#include <cstring>
#include <optional>
#include <string_view>
#include <unordered_set>
#include <vector>

#include <bind/fuchsia/acpi/cpp/bind.h>
#include <bind/fuchsia/cpp/bind.h>
#include <zxtest/zxtest.h>

#include "src/devices/board/lib/acpi/manager.h"
#include "src/devices/board/lib/acpi/test/mock-acpi.h"
#include "src/devices/board/lib/acpi/test/null-iommu-manager.h"
#include "src/devices/testing/mock-ddk/mock-device.h"
#include "zircon/system/public/zircon/assert.h"

namespace {

ACPI_RESOURCE MakeI2cResource(const char* bus_path, uint16_t address) {
  return ACPI_RESOURCE{
      .Type = ACPI_RESOURCE_TYPE_SERIAL_BUS,
      .Data = {
          .I2cSerialBus = {
              .Type = ACPI_RESOURCE_SERIAL_TYPE_I2C,
              .SlaveMode = ACPI_CONTROLLER_INITIATED,
              .ResourceSource = {
                  .Index = 0,
                  .StringLength = static_cast<uint16_t>(strlen(bus_path)),
                  .StringPtr = const_cast<char*>(bus_path),
              },
              .AccessMode = ACPI_I2C_7BIT_MODE,
              .SlaveAddress = address,
          },
      },
  };
}

ACPI_RESOURCE MakeSpiResource(const char* bus_path, uint16_t cs) {
  return ACPI_RESOURCE{
      .Type = ACPI_RESOURCE_TYPE_SERIAL_BUS,
      .Data = {
          .SpiSerialBus = {
              .Type = ACPI_RESOURCE_SERIAL_TYPE_SPI,
              .SlaveMode = ACPI_CONTROLLER_INITIATED,
              .ResourceSource = {
                  .Index = 0,
                  .StringLength = static_cast<uint16_t>(strlen(bus_path)),
                  .StringPtr = const_cast<char*>(bus_path),
              },
              .DevicePolarity = ACPI_SPI_ACTIVE_LOW,
              .DataBitLength = 8,
              .ClockPhase = ACPI_SPI_FIRST_PHASE,
              .ClockPolarity = ACPI_SPI_START_HIGH,
              .DeviceSelection = cs,
          },
      },
  };
}

MockDevice* FindDescendantByName(MockDevice* root, std::string_view name) {
  std::vector<MockDevice*> stack = {root};
  while (!stack.empty()) {
    MockDevice* node = stack.back();
    stack.pop_back();
    for (const auto& child : node->children()) {
      if (child->name() == name) {
        return child.get();
      }
      stack.push_back(child.get());
    }
  }
  return nullptr;
}

void ExpectUniqueStrPropKeys(cpp20::span<const zx_device_str_prop_t> props) {
  std::unordered_set<std::string_view> seen;
  for (const auto& prop : props) {
    ASSERT_NE(prop.key, nullptr);
    EXPECT_TRUE(seen.emplace(prop.key).second, "Duplicate node string property key '%s'", prop.key);
  }
}

void ExpectUniqueOwnedStrPropKeys(const std::vector<acpi::OwnedStringProp>& props) {
  std::unordered_set<std::string_view> seen;
  for (const auto& prop : props) {
    ASSERT_NE(prop.key, nullptr);
    EXPECT_TRUE(seen.emplace(prop.key).second, "Duplicate str_props_ key '%s'", prop.key);
  }
}

void ExpectUniqueSelfBindRulesAndProperties(acpi::DeviceBuilder& builder) {
  auto [bind_rules, properties] = builder.GetFragmentBindRulesAndPropertiesForSelf();

  std::unordered_set<std::string_view> seen_rule_keys;
  for (const auto& rule : bind_rules) {
    ASSERT_EQ(rule.get().key.key_type, DEVICE_BIND_PROPERTY_KEY_STRING);
    ASSERT_NE(rule.get().key.data.str_key, nullptr);
    EXPECT_TRUE(seen_rule_keys.emplace(rule.get().key.data.str_key).second,
                "Duplicate self bind rule key '%s'", rule.get().key.data.str_key);
  }

  std::unordered_set<std::string_view> seen_prop_keys;
  for (const auto& prop : properties) {
    ASSERT_EQ(prop.key.key_type, DEVICE_BIND_PROPERTY_KEY_STRING);
    ASSERT_NE(prop.key.data.str_key, nullptr);
    EXPECT_TRUE(seen_prop_keys.emplace(prop.key.data.str_key).second,
                "Duplicate self property key '%s'", prop.key.data.str_key);
  }

  EXPECT_TRUE(seen_rule_keys.contains(bind_fuchsia::SERVICE));
  EXPECT_TRUE(seen_prop_keys.contains(bind_fuchsia::SERVICE));
}

std::optional<std::string_view> FindStrProp(cpp20::span<const zx_device_str_prop_t> props,
                                            std::string_view key) {
  for (const auto& prop : props) {
    if (prop.key == key && prop.property_value.data_type == ZX_DEVICE_PROPERTY_VALUE_STRING) {
      return std::string_view(prop.property_value.data.str_val);
    }
  }
  return std::nullopt;
}

std::optional<uint32_t> FindIntProp(cpp20::span<const zx_device_str_prop_t> props,
                                    std::string_view key) {
  for (const auto& prop : props) {
    if (prop.key == key && prop.property_value.data_type == ZX_DEVICE_PROPERTY_VALUE_INT) {
      return prop.property_value.data.int_val;
    }
  }
  return std::nullopt;
}

std::optional<uint32_t> FindBindPropInt(const std::vector<device_bind_prop_t>& props,
                                        std::string_view key) {
  for (const auto& prop : props) {
    if (prop.key.key_type == DEVICE_BIND_PROPERTY_KEY_STRING && prop.key.data.str_key == key &&
        prop.value.data_type == ZX_DEVICE_PROPERTY_VALUE_INT) {
      return prop.value.data.int_value;
    }
  }
  return std::nullopt;
}

std::optional<std::string_view> FindBindPropStr(const std::vector<device_bind_prop_t>& props,
                                                std::string_view key) {
  for (const auto& prop : props) {
    if (prop.key.key_type == DEVICE_BIND_PROPERTY_KEY_STRING && prop.key.data.str_key == key &&
        prop.value.data_type == ZX_DEVICE_PROPERTY_VALUE_STRING) {
      return std::string_view(prop.value.data.str_value);
    }
  }
  return std::nullopt;
}

}  // namespace

class DeviceBuilderTest : public zxtest::Test {
 public:
  void SetUp() override {
    acpi_.SetDeviceRoot(std::make_unique<acpi::test::Device>("\\"));
    acpi::status acpi_handle = acpi_.GetHandle(nullptr, "\\");
    ASSERT_OK(acpi_handle.status_value());
    acpi_handle_ = acpi_handle.value();
    root_device_builder_.emplace(acpi::DeviceBuilder::MakeRootDevice(acpi_handle_, root_.get()));
    manager_.emplace(&acpi_, &iommu_, root_.get());
  }

 protected:
  async::Loop& device_loop() { return device_loop_; }

  acpi::DeviceBuilder& root_device_builder() {
    ZX_ASSERT(root_device_builder_.has_value());
    return root_device_builder_.value();
  }

  acpi::Manager& manager() {
    ZX_ASSERT(manager_.has_value());
    return manager_.value();
  }

  acpi::test::MockAcpi& acpi() { return acpi_; }

  ACPI_HANDLE acpi_handle() { return acpi_handle_; }

  MockDevice& root() {
    ZX_ASSERT(root_);
    return *root_;
  }

  void InsertDeviceBelow(std::string_view path, std::unique_ptr<acpi::test::Device> device) {
    acpi::test::Device* parent = acpi_.GetDeviceRoot()->FindByPath(path);
    ASSERT_NE(parent, nullptr);
    parent->AddChild(std::move(device));
  }

  void DiscoverConfigurePublish() {
    ASSERT_TRUE(manager().DiscoverDevices().is_ok());
    ASSERT_TRUE(manager().ConfigureDiscoveredDevices().is_ok());
    ASSERT_TRUE(manager().PublishDevices(root_.get(), device_loop_.dispatcher()).is_ok());
  }

 private:
  async::Loop device_loop_{&kAsyncLoopConfigNeverAttachToThread};
  std::shared_ptr<MockDevice> root_ = MockDevice::FakeRootParent();
  acpi::test::MockAcpi acpi_;
  ACPI_HANDLE acpi_handle_;
  std::optional<acpi::DeviceBuilder> root_device_builder_;
  std::optional<acpi::Manager> manager_;
  NullIommuManager iommu_;
};

extern "C" {
// MockDevice does not cover adding composite devices within a driver.
__EXPORT zx_status_t device_add_composite_spec(zx_device_t* dev, const char* name,
                                               const composite_node_spec_t* spec) {
  return ZX_OK;
}
}

// Build an ACPI device and verify that a drive framework device was created.
TEST_F(DeviceBuilderTest, TestDeviceCreated) {
  const char* kDeviceName = "test-name";
  const uint64_t kDeviceId = 123;

  acpi::DeviceBuilder device_builder{kDeviceName, acpi_handle(), &root_device_builder(), false,
                                     kDeviceId};
  zx::result device = device_builder.Build(&manager(), device_loop().dispatcher());
  ASSERT_OK(device.status_value());

  // Only the non-composite device gets created in tests because MockDdk does not support creating
  // legacy composites or composite node specs.
  ASSERT_EQ(root().child_count(), 1);
  auto non_composite = root().GetLatestChild();
  ASSERT_TRUE(non_composite->GetStringProperties().empty());
  ASSERT_STREQ(non_composite->name(), kDeviceName);
}

namespace {

TEST_F(DeviceBuilderTest, SingleI2cDevicePropertiesUnchanged) {
  ASSERT_NO_FATAL_FAILURE(InsertDeviceBelow("\\", std::make_unique<acpi::test::Device>("_SB_")));
  ASSERT_NO_FATAL_FAILURE(
      InsertDeviceBelow("\\_SB_", std::make_unique<acpi::test::Device>("I2C0")));
  auto dev = std::make_unique<acpi::test::Device>("DEV0");
  dev->AddResource(MakeI2cResource("\\_SB_.I2C0", 0x42));
  ASSERT_NO_FATAL_FAILURE(InsertDeviceBelow("\\_SB_.I2C0", std::move(dev)));

  ASSERT_NO_FATAL_FAILURE(DiscoverConfigurePublish());

  acpi::test::Device* acpi_dev = acpi().GetDeviceRoot()->FindByPath("\\_SB_.I2C0.DEV0");
  ASSERT_NE(acpi_dev, nullptr);
  acpi::DeviceBuilder* builder = manager().LookupDevice(acpi_dev);
  ASSERT_NE(builder, nullptr);

  ASSERT_NO_FATAL_FAILURE(ExpectUniqueOwnedStrPropKeys(builder->GetStrProps()));
  ASSERT_NO_FATAL_FAILURE(ExpectUniqueSelfBindRulesAndProperties(*builder));

  MockDevice* mock_dev = FindDescendantByName(&root(), "DEV0");
  ASSERT_NE(mock_dev, nullptr);
  MockDevice* pt = FindDescendantByName(mock_dev, "pt");
  ASSERT_NE(pt, nullptr);
  auto pt_props = pt->GetStringProperties();
  ASSERT_NO_FATAL_FAILURE(ExpectUniqueStrPropKeys(pt_props));
  EXPECT_EQ(FindIntProp(pt_props, acpi::kAcpiDeviceIdProp), builder->device_id());
  EXPECT_EQ(FindStrProp(pt_props, bind_fuchsia::NAME), "i2c");
  EXPECT_EQ(FindIntProp(pt_props, bind_fuchsia::ID), 0u);
  EXPECT_EQ(FindIntProp(pt_props, bind_fuchsia_acpi::BUS_TYPE),
            static_cast<uint32_t>(acpi::BusType::kI2c));

  acpi::DeviceBuilder* i2c0 =
      manager().LookupDevice(acpi().GetDeviceRoot()->FindByPath("\\_SB_.I2C0"));
  ASSERT_NE(i2c0, nullptr);
  ASSERT_EQ(builder->GetBuses().size(), 1u);
  EXPECT_EQ(builder->GetBuses()[0].first, i2c0);
  EXPECT_EQ(builder->GetBuses()[0].second, 0u);
}

TEST_F(DeviceBuilderTest, SingleSpiDevicePropertiesUnchanged) {
  ASSERT_NO_FATAL_FAILURE(InsertDeviceBelow("\\", std::make_unique<acpi::test::Device>("_SB_")));
  ASSERT_NO_FATAL_FAILURE(
      InsertDeviceBelow("\\_SB_", std::make_unique<acpi::test::Device>("SPI0")));
  auto dev = std::make_unique<acpi::test::Device>("DEV0");
  dev->AddResource(MakeSpiResource("\\_SB_.SPI0", 2));
  ASSERT_NO_FATAL_FAILURE(InsertDeviceBelow("\\_SB_.SPI0", std::move(dev)));

  ASSERT_NO_FATAL_FAILURE(DiscoverConfigurePublish());

  acpi::test::Device* acpi_dev = acpi().GetDeviceRoot()->FindByPath("\\_SB_.SPI0.DEV0");
  ASSERT_NE(acpi_dev, nullptr);
  acpi::DeviceBuilder* builder = manager().LookupDevice(acpi_dev);
  ASSERT_NE(builder, nullptr);

  ASSERT_NO_FATAL_FAILURE(ExpectUniqueOwnedStrPropKeys(builder->GetStrProps()));
  ASSERT_NO_FATAL_FAILURE(ExpectUniqueSelfBindRulesAndProperties(*builder));

  MockDevice* mock_dev = FindDescendantByName(&root(), "DEV0");
  ASSERT_NE(mock_dev, nullptr);
  MockDevice* pt = FindDescendantByName(mock_dev, "pt");
  ASSERT_NE(pt, nullptr);
  auto pt_props = pt->GetStringProperties();
  ASSERT_NO_FATAL_FAILURE(ExpectUniqueStrPropKeys(pt_props));
  EXPECT_EQ(FindIntProp(pt_props, acpi::kAcpiDeviceIdProp), builder->device_id());
  EXPECT_EQ(FindStrProp(pt_props, bind_fuchsia::NAME), "spi");
  EXPECT_EQ(FindIntProp(pt_props, bind_fuchsia::ID), 0u);
  EXPECT_EQ(FindIntProp(pt_props, bind_fuchsia_acpi::BUS_TYPE),
            static_cast<uint32_t>(acpi::BusType::kSpi));

  acpi::DeviceBuilder* spi0 =
      manager().LookupDevice(acpi().GetDeviceRoot()->FindByPath("\\_SB_.SPI0"));
  ASSERT_NE(spi0, nullptr);
  ASSERT_EQ(builder->GetBuses().size(), 1u);
  EXPECT_EQ(builder->GetBuses()[0].first, spi0);
  EXPECT_EQ(builder->GetBuses()[0].second, 0u);
}

TEST_F(DeviceBuilderTest, MultipleI2cResourcesDeduplicatesProperties) {
  ASSERT_NO_FATAL_FAILURE(InsertDeviceBelow("\\", std::make_unique<acpi::test::Device>("_SB_")));
  ASSERT_NO_FATAL_FAILURE(
      InsertDeviceBelow("\\_SB_", std::make_unique<acpi::test::Device>("I2C0")));
  ASSERT_NO_FATAL_FAILURE(
      InsertDeviceBelow("\\_SB_", std::make_unique<acpi::test::Device>("I2C1")));

  auto dev = std::make_unique<acpi::test::Device>("DEV0");
  dev->AddResource(MakeI2cResource("\\_SB_.I2C0", 0x20));
  dev->AddResource(MakeI2cResource("\\_SB_.I2C0", 0x21));
  dev->AddResource(MakeI2cResource("\\_SB_.I2C1", 0x30));
  ASSERT_NO_FATAL_FAILURE(InsertDeviceBelow("\\_SB_.I2C0", std::move(dev)));

  ASSERT_NO_FATAL_FAILURE(DiscoverConfigurePublish());

  acpi::test::Device* acpi_dev = acpi().GetDeviceRoot()->FindByPath("\\_SB_.I2C0.DEV0");
  ASSERT_NE(acpi_dev, nullptr);
  acpi::DeviceBuilder* builder = manager().LookupDevice(acpi_dev);
  ASSERT_NE(builder, nullptr);

  ASSERT_NO_FATAL_FAILURE(ExpectUniqueOwnedStrPropKeys(builder->GetStrProps()));
  ASSERT_NO_FATAL_FAILURE(ExpectUniqueSelfBindRulesAndProperties(*builder));

  MockDevice* mock_dev = FindDescendantByName(&root(), "DEV0");
  ASSERT_NE(mock_dev, nullptr);
  MockDevice* pt = FindDescendantByName(mock_dev, "pt");
  ASSERT_NE(pt, nullptr);
  auto pt_props = pt->GetStringProperties();
  ASSERT_NO_FATAL_FAILURE(ExpectUniqueStrPropKeys(pt_props));
  EXPECT_EQ(FindStrProp(pt_props, bind_fuchsia::NAME), "i2c");
  EXPECT_EQ(FindIntProp(pt_props, bind_fuchsia::ID), 0u);

  acpi::DeviceBuilder* i2c0 =
      manager().LookupDevice(acpi().GetDeviceRoot()->FindByPath("\\_SB_.I2C0"));
  acpi::DeviceBuilder* i2c1 =
      manager().LookupDevice(acpi().GetDeviceRoot()->FindByPath("\\_SB_.I2C1"));
  ASSERT_NE(i2c0, nullptr);
  ASSERT_NE(i2c1, nullptr);

  ASSERT_EQ(builder->GetBuses().size(), 3u);
  EXPECT_EQ(builder->GetBuses()[0], std::make_pair(i2c0, size_t{0}));
  EXPECT_EQ(builder->GetBuses()[1], std::make_pair(i2c0, size_t{1}));
  EXPECT_EQ(builder->GetBuses()[2], std::make_pair(i2c1, size_t{0}));

  auto [rules0, props0] = i2c0->GetFragmentBindRulesAndPropertiesForChild(0);
  auto [rules1, props1] = i2c0->GetFragmentBindRulesAndPropertiesForChild(1);
  auto [rules2, props2] = i2c1->GetFragmentBindRulesAndPropertiesForChild(0);
  EXPECT_EQ(FindBindPropStr(props0, bind_fuchsia::NAME), "i2c");
  EXPECT_EQ(FindBindPropStr(props1, bind_fuchsia::NAME), "i2c");
  EXPECT_EQ(FindBindPropStr(props2, bind_fuchsia::NAME), "i2c");
  EXPECT_EQ(FindBindPropInt(props0, bind_fuchsia::ID), 0u);
  EXPECT_EQ(FindBindPropInt(props1, bind_fuchsia::ID), 1u);
  EXPECT_EQ(FindBindPropInt(props2, bind_fuchsia::ID), 2u);
}

TEST_F(DeviceBuilderTest, MultipleSpiResourcesDeduplicatesProperties) {
  ASSERT_NO_FATAL_FAILURE(InsertDeviceBelow("\\", std::make_unique<acpi::test::Device>("_SB_")));
  ASSERT_NO_FATAL_FAILURE(
      InsertDeviceBelow("\\_SB_", std::make_unique<acpi::test::Device>("SPI0")));
  ASSERT_NO_FATAL_FAILURE(
      InsertDeviceBelow("\\_SB_", std::make_unique<acpi::test::Device>("SPI1")));

  auto dev = std::make_unique<acpi::test::Device>("DEV0");
  dev->AddResource(MakeSpiResource("\\_SB_.SPI0", 0));
  dev->AddResource(MakeSpiResource("\\_SB_.SPI1", 1));
  ASSERT_NO_FATAL_FAILURE(InsertDeviceBelow("\\_SB_.SPI0", std::move(dev)));

  ASSERT_NO_FATAL_FAILURE(DiscoverConfigurePublish());

  acpi::test::Device* acpi_dev = acpi().GetDeviceRoot()->FindByPath("\\_SB_.SPI0.DEV0");
  ASSERT_NE(acpi_dev, nullptr);
  acpi::DeviceBuilder* builder = manager().LookupDevice(acpi_dev);
  ASSERT_NE(builder, nullptr);

  ASSERT_NO_FATAL_FAILURE(ExpectUniqueOwnedStrPropKeys(builder->GetStrProps()));
  ASSERT_NO_FATAL_FAILURE(ExpectUniqueSelfBindRulesAndProperties(*builder));

  MockDevice* mock_dev = FindDescendantByName(&root(), "DEV0");
  ASSERT_NE(mock_dev, nullptr);
  MockDevice* pt = FindDescendantByName(mock_dev, "pt");
  ASSERT_NE(pt, nullptr);
  auto pt_props = pt->GetStringProperties();
  ASSERT_NO_FATAL_FAILURE(ExpectUniqueStrPropKeys(pt_props));
  EXPECT_EQ(FindStrProp(pt_props, bind_fuchsia::NAME), "spi");
  EXPECT_EQ(FindIntProp(pt_props, bind_fuchsia::ID), 0u);

  acpi::DeviceBuilder* spi0 =
      manager().LookupDevice(acpi().GetDeviceRoot()->FindByPath("\\_SB_.SPI0"));
  acpi::DeviceBuilder* spi1 =
      manager().LookupDevice(acpi().GetDeviceRoot()->FindByPath("\\_SB_.SPI1"));
  ASSERT_NE(spi0, nullptr);
  ASSERT_NE(spi1, nullptr);

  ASSERT_EQ(builder->GetBuses().size(), 2u);
  EXPECT_EQ(builder->GetBuses()[0], std::make_pair(spi0, size_t{0}));
  EXPECT_EQ(builder->GetBuses()[1], std::make_pair(spi1, size_t{0}));

  auto [rules0, props0] = spi0->GetFragmentBindRulesAndPropertiesForChild(0);
  auto [rules1, props1] = spi1->GetFragmentBindRulesAndPropertiesForChild(0);
  EXPECT_EQ(FindBindPropStr(props0, bind_fuchsia::NAME), "spi");
  EXPECT_EQ(FindBindPropStr(props1, bind_fuchsia::NAME), "spi");
  EXPECT_EQ(FindBindPropInt(props0, bind_fuchsia::ID), 0u);
  EXPECT_EQ(FindBindPropInt(props1, bind_fuchsia::ID), 1u);
}

TEST_F(DeviceBuilderTest, MixedI2cAndSpiResourcesDeduplicatesProperties) {
  ASSERT_NO_FATAL_FAILURE(InsertDeviceBelow("\\", std::make_unique<acpi::test::Device>("_SB_")));
  ASSERT_NO_FATAL_FAILURE(
      InsertDeviceBelow("\\_SB_", std::make_unique<acpi::test::Device>("I2C0")));
  ASSERT_NO_FATAL_FAILURE(
      InsertDeviceBelow("\\_SB_", std::make_unique<acpi::test::Device>("SPI0")));

  auto dev = std::make_unique<acpi::test::Device>("DEV0");
  dev->AddResource(MakeI2cResource("\\_SB_.I2C0", 0x40));
  dev->AddResource(MakeSpiResource("\\_SB_.SPI0", 3));
  ASSERT_NO_FATAL_FAILURE(InsertDeviceBelow("\\_SB_", std::move(dev)));

  ASSERT_NO_FATAL_FAILURE(DiscoverConfigurePublish());

  acpi::test::Device* acpi_dev = acpi().GetDeviceRoot()->FindByPath("\\_SB_.DEV0");
  ASSERT_NE(acpi_dev, nullptr);
  acpi::DeviceBuilder* builder = manager().LookupDevice(acpi_dev);
  ASSERT_NE(builder, nullptr);

  ASSERT_NO_FATAL_FAILURE(ExpectUniqueOwnedStrPropKeys(builder->GetStrProps()));
  ASSERT_NO_FATAL_FAILURE(ExpectUniqueSelfBindRulesAndProperties(*builder));

  MockDevice* mock_dev = FindDescendantByName(&root(), "DEV0");
  ASSERT_NE(mock_dev, nullptr);
  MockDevice* pt = FindDescendantByName(mock_dev, "pt");
  ASSERT_NE(pt, nullptr);
  auto pt_props = pt->GetStringProperties();
  ASSERT_NO_FATAL_FAILURE(ExpectUniqueStrPropKeys(pt_props));
  EXPECT_EQ(FindStrProp(pt_props, bind_fuchsia::NAME), "i2c");
  EXPECT_EQ(FindIntProp(pt_props, bind_fuchsia::ID), 0u);

  acpi::DeviceBuilder* i2c0 =
      manager().LookupDevice(acpi().GetDeviceRoot()->FindByPath("\\_SB_.I2C0"));
  acpi::DeviceBuilder* spi0 =
      manager().LookupDevice(acpi().GetDeviceRoot()->FindByPath("\\_SB_.SPI0"));
  ASSERT_NE(i2c0, nullptr);
  ASSERT_NE(spi0, nullptr);

  ASSERT_EQ(builder->GetBuses().size(), 2u);
  EXPECT_EQ(builder->GetBuses()[0], std::make_pair(i2c0, size_t{0}));
  EXPECT_EQ(builder->GetBuses()[1], std::make_pair(spi0, size_t{0}));

  auto [i2c_rules, i2c_props] = i2c0->GetFragmentBindRulesAndPropertiesForChild(0);
  auto [spi_rules, spi_props] = spi0->GetFragmentBindRulesAndPropertiesForChild(0);
  EXPECT_EQ(FindBindPropStr(i2c_props, bind_fuchsia::NAME), "i2c");
  EXPECT_EQ(FindBindPropStr(i2c_props, bind_fuchsia::SERVICE), "fuchsia.hardware.i2c.Service");
  EXPECT_EQ(FindBindPropInt(i2c_props, bind_fuchsia::ID), 0u);
  EXPECT_EQ(FindBindPropStr(spi_props, bind_fuchsia::NAME), "spi");
  EXPECT_EQ(FindBindPropStr(spi_props, bind_fuchsia::SERVICE), "fuchsia.hardware.spi.Service");
  EXPECT_EQ(FindBindPropInt(spi_props, bind_fuchsia::ID), 0u);
}

}  // namespace
