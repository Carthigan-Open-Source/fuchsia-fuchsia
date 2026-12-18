// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.hardware.pci.root/cpp/fidl.h>
#include <fidl/fuchsia.hardware.pci/cpp/fidl.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/driver/metadata/cpp/metadata_server.h>
#include <lib/driver/mmio/cpp/mmio.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/fake-resource/resource.h>
#include <lib/fit/defer.h>
#include <lib/pci/hw.h>
#include <lib/zx/bti.h>
#include <lib/zx/clock.h>
#include <lib/zx/result.h>
#include <lib/zx/time.h>
#include <threads.h>
#include <zircon/errors.h>
#include <zircon/limits.h>
#include <zircon/syscalls/object.h>
#include <zircon/syscalls/port.h>

#include <algorithm>
#include <cstddef>
#include <limits>
#include <memory>
#include <optional>
#include <utility>
#include <vector>

#include <bind/fuchsia/cpp/bind.h>
#include <bind/fuchsia/pci/cpp/bind.h>
#include <fbl/auto_lock.h>
#include <fbl/ref_ptr.h>
#include <gtest/gtest.h>

#include "src/devices/pci/drivers/pci/bridge.h"
#include "src/devices/pci/drivers/pci/bus.h"
#include "src/devices/pci/drivers/pci/capabilities/msix.h"
#include "src/devices/pci/drivers/pci/composite.h"
#include "src/devices/pci/drivers/pci/test/fakes/fake_allocator.h"
#include "src/devices/pci/drivers/pci/test/fakes/fake_root_service.h"
#include "src/devices/pci/drivers/pci/test/fakes/test_device.h"
#include "src/lib/testing/predicates/status.h"

namespace pci {
namespace {

class FakeCompositeNodeManager
    : public fidl::Server<fuchsia_driver_framework::CompositeNodeManager> {
 public:
  void AddSpec(AddSpecRequest& request, AddSpecCompleter::Sync& completer) override {
    if (epitaph_.has_value()) {
      completer.Close(*epitaph_);
      return;
    }
    if (status_.has_value()) {
      completer.Reply(fit::error(*status_));
      return;
    }
    specs_.push_back(std::move(request));
    completer.Reply(fit::ok());
  }
  void handle_unknown_method(
      fidl::UnknownMethodMetadata<fuchsia_driver_framework::CompositeNodeManager> metadata,
      fidl::UnknownMethodCompleter::Sync& completer) override {}

  const std::vector<fuchsia_driver_framework::CompositeNodeSpec>& specs() const { return specs_; }
  void set_status(std::optional<fuchsia_driver_framework::CompositeNodeSpecError> status) {
    status_ = status;
  }
  void set_epitaph(std::optional<zx_status_t> epitaph) { epitaph_ = epitaph; }

 private:
  std::vector<fuchsia_driver_framework::CompositeNodeSpec> specs_;
  std::optional<fuchsia_driver_framework::CompositeNodeSpecError> status_;
  std::optional<zx_status_t> epitaph_;
};

class PciBusTestEnvironment : public fdf_testing::Environment {
 public:
  PciBusTestEnvironment() {
    root_server_.set_platform_info_fn([this] { return MakePlatformInfo(); });
  }

  FakeEcam& ecam() { return *ecam_; }
  std::shared_ptr<FakeEcam> shared_ecam() { return ecam_; }
  FakeRootServer& root_server() { return root_server_; }
  FakeConfigServer& config_server() { return config_server_; }

  void SetExtended(bool is_extended) {
    ecam_ = std::make_shared<FakeEcam>(0, 2, is_extended);
    root_server_.set_ecam(ecam_.get());
    config_server_.set_ecam(*ecam_);
  }

  void SetEcams(std::vector<std::shared_ptr<FakeEcam>> ecams) {
    ecams_ = std::move(ecams);
    std::vector<FakeEcam*> raw_ecams;
    raw_ecams.reserve(ecams_.size());
    for (const auto& ecam : ecams_) {
      raw_ecams.push_back(ecam.get());
    }
    root_server_.set_ecams(std::move(raw_ecams));
  }

  void set_bus_range(uint8_t start_bus, uint8_t end_bus) {
    start_bus_num_ = start_bus;
    end_bus_num_ = end_bus;
  }

  void SetMetadata(fuchsia_hardware_pci::BoardConfiguration metadata) {
    metadata_ = std::move(metadata);
  }

  void set_serve_root_service(bool serve) { serve_root_service_ = serve; }
  FakeCompositeNodeManager& composite_manager() { return composite_manager_; }

  std::vector<fuchsia_hardware_pci_root::IrqRoutingEntry>& routing_entries() {
    return routing_entries_;
  }
  std::vector<fuchsia_hardware_pci::Bdf>& acpi_devices() { return acpi_devices_; }
  std::vector<fuchsia_hardware_pci::Bdf>& devicetree_devices() { return devicetree_devices_; }

  fuchsia_hardware_pci_root::PlatformInfo MakePlatformInfo() const {
    std::unique_ptr<fuchsia_hardware_pci_root::ParentBdfs> parent_bdfs;
    if (!acpi_devices_.empty()) {
      parent_bdfs = std::make_unique<fuchsia_hardware_pci_root::ParentBdfs>(
          fuchsia_hardware_pci_root::ParentBdfs::WithAcpi(acpi_devices_));
    } else if (!devicetree_devices_.empty()) {
      parent_bdfs = std::make_unique<fuchsia_hardware_pci_root::ParentBdfs>(
          fuchsia_hardware_pci_root::ParentBdfs::WithDevicetree(devicetree_devices_));
    }
    return fuchsia_hardware_pci_root::PlatformInfo{{
        .name = "fakeroot",
        .start_bus_num = start_bus_num_,
        .end_bus_num = end_bus_num_,
        .segment_group = 0,
        .irq_routing = routing_entries_,
        .parent_bdfs = std::move(parent_bdfs),
    }};
  }

  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override {
    async_dispatcher_t* dispatcher = fdf::Dispatcher::GetCurrent()->async_dispatcher();

    if (serve_root_service_) {
      fuchsia_hardware_pci_root::RootService::InstanceHandler root_handler({
          .root =
              root_bindings_.CreateHandler(&root_server_, dispatcher, fidl::kIgnoreBindingClosure),
      });
      if (zx::result result = to_driver_vfs.AddService<fuchsia_hardware_pci_root::RootService>(
              std::move(root_handler));
          result.is_error()) {
        return result.take_error();
      }
    }

    fuchsia_hardware_pci_root::ConfigService::InstanceHandler config_handler({
        .config = config_bindings_.CreateHandler(
            &config_server_, fdf::Dispatcher::GetCurrent()->get(), fidl::kIgnoreBindingClosure),
    });
    if (zx::result result = to_driver_vfs.AddService<fuchsia_hardware_pci_root::ConfigService>(
            std::move(config_handler));
        result.is_error()) {
      return result.take_error();
    }

    if (metadata_.has_value()) {
      if (zx::result result = metadata_server_.Serve(to_driver_vfs, dispatcher, *metadata_);
          result.is_error()) {
        return result.take_error();
      }
    }

    if (zx::result result =
            to_driver_vfs.component()
                .AddUnmanagedProtocol<fuchsia_driver_framework::CompositeNodeManager>(
                    composite_manager_bindings_.CreateHandler(&composite_manager_, dispatcher,
                                                              fidl::kIgnoreBindingClosure));
        result.is_error()) {
      return result.take_error();
    }

    return zx::ok();
  }

 private:
  uint8_t start_bus_num_ = 0;
  uint8_t end_bus_num_ = 2;
  std::shared_ptr<FakeEcam> ecam_ = std::make_shared<FakeEcam>(0, 2, /*is_extended=*/true);
  std::vector<std::shared_ptr<FakeEcam>> ecams_;
  FakeRootServer root_server_{ecam_.get()};
  FakeConfigServer config_server_{*ecam_};
  FakeCompositeNodeManager composite_manager_;
  fidl::ServerBindingGroup<fuchsia_hardware_pci_root::Root> root_bindings_;
  fdf::ServerBindingGroup<fuchsia_hardware_pci_root::Config> config_bindings_;
  fidl::ServerBindingGroup<fuchsia_driver_framework::CompositeNodeManager>
      composite_manager_bindings_;
  fdf_metadata::MetadataServer<fuchsia_hardware_pci::BoardConfiguration> metadata_server_;
  std::optional<fuchsia_hardware_pci::BoardConfiguration> metadata_;
  std::vector<fuchsia_hardware_pci_root::IrqRoutingEntry> routing_entries_;
  std::vector<fuchsia_hardware_pci::Bdf> acpi_devices_;
  std::vector<fuchsia_hardware_pci::Bdf> devicetree_devices_;
  bool serve_root_service_ = true;
};

class TestBus : public pci::Bus {
 public:
  TestBus() = default;

  static DriverRegistration GetDriverRegistration() {
    return FUCHSIA_DRIVER_REGISTRATION_V1(fdf_internal::DriverServer2<TestBus>::initialize,
                                          fdf_internal::DriverServer2<TestBus>::destroy);
  }

  using pci::Bus::board_config;
  using pci::Bus::devices;
  using pci::Bus::devices_lock;
  using pci::Bus::HandleDeviceLegacyIrqUntriggered;
  using pci::Bus::HandleLegacyIrq;
  using pci::Bus::shared_irqs;

  pci::DeviceTree& Devices() { return devices(); }
  const fuchsia_hardware_pci::BoardConfiguration& GetBoardConfiguration() { return board_config(); }

  size_t GetDeviceCount() {
    fbl::AutoLock _(devices_lock());
    return devices().size();
  }

  pci::Device* GetDevice(fuchsia_hardware_pci::wire::Bdf bdf) {
    fbl::AutoLock _(devices_lock());
    auto it = devices().find(bdf);
    return it != devices().end() ? it->second.get() : nullptr;
  }

  size_t GetSharedIrqCount() {
    fbl::AutoLock _(devices_lock());
    return shared_irqs().size();
  }
};

struct FixtureConfig final {
  using DriverType = TestBus;
  using EnvironmentType = PciBusTestEnvironment;
};

class PciBusTests : public ::testing::Test {
 protected:
  void TearDown() override {
    if (driver_started_) {
      if (!driver_stopped_) {
        EXPECT_OK(driver_test_.StopDriver());
      }
      driver_test_.ShutdownAndDestroyDriver();
      driver_started_ = false;
      driver_stopped_ = false;
    }
  }

  zx::result<> StartDriver() {
    zx::result result = driver_test_.StartDriver();
    if (result.is_ok()) {
      driver_started_ = true;
      driver_stopped_ = false;
    }
    return result;
  }

  zx::result<> StopDriver() {
    zx::result result = driver_test_.StopDriver();
    if (result.is_ok()) {
      driver_stopped_ = true;
    }
    return result;
  }

  TestBus* bus() { return driver_test_.driver(); }
  fdf_testing::ForegroundDriverTest<FixtureConfig>& driver_test() { return driver_test_; }

  FakeEcam& ecam() {
    if (!ecam_) {
      ecam_ = driver_test_.RunInEnvironmentTypeContext<std::shared_ptr<FakeEcam>>(
          [](PciBusTestEnvironment& env) { return env.shared_ecam(); });
    }
    return *ecam_;
  }

  std::vector<fuchsia_hardware_pci::DeviceSnapshot> FetchDeviceSnapshots() {
    zx::result debug_client_end = driver_test_.Connect<fuchsia_hardware_pci::DebugService::Debug>();
    EXPECT_OK(debug_client_end);
    if (debug_client_end.is_error()) {
      return {};
    }

    std::vector<fuchsia_hardware_pci::DeviceSnapshot> devices;
    EXPECT_OK(driver_test_.RunOnBackgroundDispatcherSync([&] {
      fidl::WireSyncClient client(std::move(*debug_client_end));
      auto [iter_client, iter_server] =
          fidl::Endpoints<fuchsia_hardware_pci::DeviceIterator>::Create();
      ASSERT_OK(client->GetDevices(std::move(iter_server)).status());
      fidl::WireSyncClient iter(std::move(iter_client));

      auto batch = iter->GetNext();
      ASSERT_OK(batch.status());
      auto natural_devices = fidl::ToNatural(batch->devices);
      ASSERT_TRUE(natural_devices.has_value());
      devices = std::move(*natural_devices);
    }));
    return devices;
  }

  zx_info_bti_t GetRootBtiInfo() {
    return driver_test_.RunInEnvironmentTypeContext<zx_info_bti_t>([](PciBusTestEnvironment& env) {
      zx_info_bti_t info{};
      ZX_ASSERT(env.root_server().bti().get_info(ZX_INFO_BTI, &info, sizeof(info), nullptr,
                                                 nullptr) == ZX_OK);
      return info;
    });
  }

  static bool IsLegacyIrqDisabled(pci::Device* dev) {
    fbl::AutoLock _(dev->dev_lock());
    return dev->irqs().legacy_disabled;
  }

  static bool IsCommandIntDisabled(FakeEcam& ecam, fuchsia_hardware_pci::wire::Bdf bdf) {
    return ecam.get_device(bdf)->interrupt_disable();
  }
  bool IsCommandIntDisabled(fuchsia_hardware_pci::wire::Bdf bdf) {
    return IsCommandIntDisabled(ecam(), bdf);
  }

  void SetLegacyIrq(uint32_t vector, zx::interrupt interrupt) {
    driver_test_.RunInEnvironmentTypeContext(
        [vector, interrupt = std::move(interrupt)](PciBusTestEnvironment& env) mutable {
          env.root_server().legacy_irqs()[vector] = std::move(interrupt);
        });
  }

  void AddDevicetreeDevice(fuchsia_hardware_pci::Bdf bdf) {
    driver_test_.RunInEnvironmentTypeContext(
        [bdf = std::move(bdf)](PciBusTestEnvironment& env) mutable {
          env.devicetree_devices().push_back(std::move(bdf));
        });
  }

  void AddAcpiDevice(fuchsia_hardware_pci::Bdf bdf) {
    driver_test_.RunInEnvironmentTypeContext(
        [bdf = std::move(bdf)](PciBusTestEnvironment& env) mutable {
          env.acpi_devices().push_back(std::move(bdf));
        });
  }

  std::vector<fuchsia_driver_framework::CompositeNodeSpec> GetCompositeSpecs() {
    return driver_test_
        .RunInEnvironmentTypeContext<std::vector<fuchsia_driver_framework::CompositeNodeSpec>>(
            [](PciBusTestEnvironment& env) { return env.composite_manager().specs(); });
  }

  uint32_t SetupTopology() {
    return driver_test_.RunInEnvironmentTypeContext<uint32_t>([](PciBusTestEnvironment& env) {
      uint8_t idx = 1;
      auto& ecam = env.ecam();
      ecam.get_device({.bus_id = 0, .device_id = 0, .function_id = 0})
          ->set_vendor_id(0x8086)
          .set_device_id(idx++)
          .set_header_type(config::HeaderType.FromValue(0).set_multi_function(1).reg_value());
      ecam.get_device({.bus_id = 0, .device_id = 0, .function_id = 1})
          ->set_vendor_id(0x8086)
          .set_device_id(idx++);
      ecam.get_bridge({.bus_id = 0, .device_id = 1, .function_id = 0})
          ->set_vendor_id(0x8086)
          .set_device_id(idx++)
          .set_header_type(kHeaderTypePciBridge)
          .set_io_base(0x10)
          .set_io_limit(0x0FFF)
          .set_memory_base(0x1000)
          .set_memory_limit(0xFFFFFFFF)
          .set_secondary_bus_number(1);
      ecam.get_device({.bus_id = 1, .device_id = 0, .function_id = 0})
          ->set_vendor_id(0x8086)
          .set_device_id(idx++)
          .set_header_type(config::HeaderType.FromValue(0).set_multi_function(1).reg_value());
      ecam.get_device({.bus_id = 1, .device_id = 0, .function_id = 1})
          ->set_vendor_id(0x8086)
          .set_device_id(idx);
      return idx;
    });
  }

  uint32_t SetupMultifunctionTopology() {
    return driver_test_.RunInEnvironmentTypeContext<uint32_t>([](PciBusTestEnvironment& env) {
      uint8_t idx = 1;
      auto& ecam = env.ecam();
      ecam.get_device({.bus_id = 0, .device_id = 0, .function_id = 0})
          ->set_vendor_id(0x8086)
          .set_device_id(idx++)
          .set_header_type(config::HeaderType.FromValue(0).set_multi_function(1).reg_value());
      ecam.get_bridge({.bus_id = 0, .device_id = 0, .function_id = 1})
          ->set_vendor_id(0x8086)
          .set_device_id(idx++)
          .set_header_type(config::HeaderType.FromValue(0)
                               .set_type(kHeaderTypePciBridge)
                               .set_multi_function(1)
                               .reg_value())
          .set_io_base(0x10)
          .set_io_limit(0x0FFF)
          .set_memory_base(0x1000)
          .set_memory_limit(0xFFFFFFFF)
          .set_secondary_bus_number(1);
      ecam.get_device({.bus_id = 0, .device_id = 0, .function_id = 2})
          ->set_vendor_id(0x8086)
          .set_device_id(idx++);
      ecam.get_device({.bus_id = 1, .device_id = 0, .function_id = 0})
          ->set_vendor_id(0x8086)
          .set_device_id(idx++);
      ecam.get_device({.bus_id = 1, .device_id = 1, .function_id = 0})
          ->set_vendor_id(0x8086)
          .set_device_id(idx);
      return idx;
    });
  }

  zx::interrupt AddLegacyIrqToBus(uint8_t vector) {
    zx::interrupt interrupt;
    ZX_ASSERT(zx::interrupt::create(*zx::unowned_resource(ZX_HANDLE_INVALID), vector,
                                    ZX_INTERRUPT_VIRTUAL, &interrupt) == ZX_OK);
    zx::interrupt bus_interrupt;
    ZX_ASSERT(interrupt.duplicate(ZX_RIGHT_SAME_RIGHTS, &bus_interrupt) == ZX_OK);
    driver_test_.RunInEnvironmentTypeContext(
        [vector, bus_interrupt = std::move(bus_interrupt)](PciBusTestEnvironment& env) mutable {
          env.root_server().legacy_irqs()[vector] = std::move(bus_interrupt);
        });
    return interrupt;
  }

  void AddRoutingEntryToBus(std::optional<uint8_t> p_dev, std::optional<uint8_t> p_func,
                            uint8_t dev_id, uint8_t a, uint8_t b, uint8_t c, uint8_t d) {
    driver_test_.RunInEnvironmentTypeContext([=](PciBusTestEnvironment& env) {
      env.routing_entries().push_back(fuchsia_hardware_pci_root::IrqRoutingEntry{{
          .port_device_id =
              p_dev ? *p_dev : static_cast<uint8_t>(fuchsia_hardware_pci_root::kIrqRoutingNoParent),
          .port_function_id =
              p_func ? *p_func
                     : static_cast<uint8_t>(fuchsia_hardware_pci_root::kIrqRoutingNoParent),
          .device_id = dev_id,
          .pins = {{a, b, c, d}},
      }});
    });
  }

  void StopAndDestroyDriver() {
    if (!driver_stopped_) {
      ASSERT_OK(driver_test_.StopDriver());
      driver_stopped_ = true;
    }
    driver_test_.ShutdownAndDestroyDriver();
    driver_started_ = false;
    driver_stopped_ = false;
  }

 private:
  fdf_testing::ForegroundDriverTest<FixtureConfig> driver_test_;
  std::shared_ptr<FakeEcam> ecam_;
  bool driver_started_ = false;
  bool driver_stopped_ = false;
};

// Tests that the bus driver starts successfully, enumerates downstream devices,
// and creates child nodes.
TEST_F(PciBusTests, StartBus) {
  SetupTopology();
  ASSERT_OK(StartDriver());
  EXPECT_EQ(bus()->GetDeviceCount(), 5u);
  driver_test().RunInNodeContext([](fdf_testing::TestNode& node) {
    ASSERT_EQ(node.children().count("bus"), 1u);
    EXPECT_EQ(node.children().at("bus").children().size(), 5u);
  });
}

// Tests that downstream device child nodes are published with the expected NodeProperty2
// properties.
TEST_F(PciBusTests, ChildNodeProperties) {
  SetupTopology();
  ASSERT_OK(StartDriver());

  driver_test().RunInNodeContext([](fdf_testing::TestNode& node) {
    ASSERT_EQ(node.children().count("bus"), 1u);
    auto& bus_node = node.children().at("bus");
    ASSERT_EQ(bus_node.children().count("00_00_0"), 1u);
    const auto& child = bus_node.children().at("00_00_0");
    auto properties = child.GetProperties();

    auto assert_int_property = [&](std::string_view key, uint32_t expected_value) {
      auto prop = std::ranges::find_if(properties, [&](const auto& p) { return p.key() == key; });
      ASSERT_NE(prop, properties.end());
      ASSERT_EQ(prop->value().Which(), fuchsia_driver_framework::NodePropertyValue::Tag::kIntValue);
      EXPECT_EQ(prop->value().int_value().value(), expected_value);
    };

    assert_int_property(bind_fuchsia_pci::VID, 0x8086u);
    assert_int_property(bind_fuchsia_pci::DID, 1u);
    assert_int_property(bind_fuchsia_pci::CLASS, 0u);
    assert_int_property(bind_fuchsia_pci::TOPO, PackPciBindTopo(0, 0, 0));
    assert_int_property(bind_fuchsia_pci::SEGMENT, 0u);
  });
}

// Tests that child nodes are removed from the topology when the bus driver stops.
TEST_F(PciBusTests, StopRemovesChildNodes) {
  SetupTopology();
  ASSERT_OK(StartDriver());
  EXPECT_EQ(bus()->GetDeviceCount(), 5u);

  size_t child_count = driver_test().RunInNodeContext<size_t>(
      [](fdf_testing::TestNode& node) { return node.children().at("bus").children().size(); });
  EXPECT_EQ(child_count, 5u);

  ASSERT_OK(StopDriver());

  driver_test().runtime().RunUntil([&]() {
    return driver_test().RunInNodeContext<size_t>(
               [](fdf_testing::TestNode& node) { return node.children().size(); }) == 0u;
  });
}

// Tests connecting to exposed device and debug services through the driver's outgoing directory.
TEST_F(PciBusTests, OutgoingServices) {
  SetupTopology();
  ASSERT_OK(StartDriver());

  zx::result device_client_end =
      driver_test().Connect<fuchsia_hardware_pci::Service::Device>("00_00_0");
  ASSERT_OK(device_client_end);

  zx::result debug_client_end = driver_test().Connect<fuchsia_hardware_pci::DebugService::Debug>();
  ASSERT_OK(debug_client_end);

  zx::result run_result = driver_test().RunOnBackgroundDispatcherSync([&]() {
    fidl::SyncClient device_client(std::move(*device_client_end));
    auto device_info = device_client->GetDeviceInfo();
    ASSERT_TRUE(device_info.is_ok());
    EXPECT_EQ(device_info->info().vendor_id(), static_cast<uint16_t>(0x8086));
    EXPECT_EQ(device_info->info().device_id(), static_cast<uint16_t>(1));

    fidl::SyncClient debug_client(std::move(*debug_client_end));
    auto root_info = debug_client->GetRootInfo();
    ASSERT_TRUE(root_info.is_ok());
    EXPECT_EQ(root_info->info().name(), "fakeroot");
    EXPECT_EQ(root_info->info().start_bus_number(), static_cast<uint8_t>(0));
    EXPECT_EQ(root_info->info().end_bus_number(), static_cast<uint8_t>(2));
  });
  ASSERT_OK(run_result);
}

TEST_F(PciBusTests, BindProxyConfig) {
  driver_test().RunInEnvironmentTypeContext([](PciBusTestEnvironment& env) {
    env.SetExtended(false);
    env.root_server().set_enable_cam(false);
  });
  uint32_t dev_cnt = SetupTopology();
  ASSERT_OK(StartDriver());
  EXPECT_EQ(bus()->GetDeviceCount(), dev_cnt);
}

TEST_F(PciBusTests, StartFailsWhenNoRootService) {
  driver_test().RunInEnvironmentTypeContext(
      [](PciBusTestEnvironment& env) { env.set_serve_root_service(false); });
  EXPECT_TRUE(StartDriver().is_error());
}

TEST_F(PciBusTests, StartFailsWhenGetCamFails) {
  driver_test().RunInEnvironmentTypeContext(
      [](PciBusTestEnvironment& env) { env.root_server().set_cam_status(ZX_ERR_INTERNAL); });
  EXPECT_TRUE(StartDriver().is_error());
}

TEST_F(PciBusTests, BdiGetBti) {
  ecam()
      .get_device({.bus_id = 0, .device_id = 0, .function_id = 0})
      ->set_vendor_id(8086)
      .set_device_id(8086);
  ASSERT_OK(StartDriver());
  auto* bus = this->bus();
  ASSERT_EQ(bus->GetDeviceCount(), 1u);

  zx::bti bti = {};
  ASSERT_EQ(bus->GetBti(nullptr, 0, &bti), ZX_ERR_INVALID_ARGS);
  ASSERT_OK(bus->GetBti(bus->GetDevice({0, 0, 0}), 0, &bti));

  zx_info_bti_t info = {};
  zx_info_bti_t info2 = GetRootBtiInfo();
  ASSERT_OK(bti.get_info(ZX_INFO_BTI, &info, sizeof(info), nullptr, nullptr));
  ASSERT_EQ(info.aspace_size, info2.aspace_size);
  ASSERT_EQ(info.minimum_contiguity, info2.minimum_contiguity);
  ASSERT_EQ(info.pmo_count, info2.pmo_count);
  ASSERT_EQ(info.quarantine_count, info2.quarantine_count);
}

TEST_F(PciBusTests, BdiAllocateMsi) {
  ASSERT_OK(StartDriver());
  auto* bus = this->bus();

  for (uint32_t cnt = 1; cnt <= 32; cnt *= 2) {
    for (bool can_target_64bit : {false, true}) {
      zx::result result = bus->AllocateMsi(cnt, can_target_64bit);
      ASSERT_OK(result.status_value());
      EXPECT_TRUE(result->allocation.is_valid());
      EXPECT_EQ(result->info.irq_count, cnt);
      EXPECT_EQ(result->info.target_addr, 0xCAFEu);
      EXPECT_EQ(result->info.target_data, 0xC0FEu);
      driver_test().RunInEnvironmentTypeContext([can_target_64bit](PciBusTestEnvironment& env) {
        EXPECT_EQ(env.root_server().last_msi_can_target_64bit(), can_target_64bit);
      });
    }
  }
}

TEST_F(PciBusTests, BdiGetMsiHandle) {
  ASSERT_OK(StartDriver());
  auto* bus = this->bus();

  zx::result alloc = bus->AllocateMsi(2, /*can_target_64bit=*/true);
  ASSERT_OK(alloc.status_value());

  zx::vmo cfg_vmo;
  ASSERT_OK(zx::vmo::create(4096, 0, &cfg_vmo));
  ASSERT_OK(cfg_vmo.set_cache_policy(ZX_CACHE_POLICY_UNCACHED_DEVICE));

  zx::interrupt interrupt;
  ASSERT_OK(bus->GetMsiHandle(alloc->allocation, /*options=*/0, 0, cfg_vmo, 0, &interrupt));
  EXPECT_TRUE(interrupt.is_valid());
  interrupt.reset();
}

TEST_F(PciBusTests, BdiLinkUnlinkDevice) {
  ecam()
      .get_device({.bus_id = 0, .device_id = 0, .function_id = 0})
      ->set_vendor_id(8086)
      .set_device_id(8086);
  ASSERT_OK(StartDriver());
  auto* bus = this->bus();
  ASSERT_EQ(bus->GetDeviceCount(), 1u);

  auto device = bus->GetDevice({.bus_id = 0, .device_id = 0, .function_id = 0});
  auto reffed_device = fbl::RefPtr(bus->GetDevice({.bus_id = 0, .device_id = 0, .function_id = 0}));
  EXPECT_EQ(bus->LinkDevice(reffed_device), ZX_ERR_ALREADY_EXISTS);
  EXPECT_OK(bus->UnlinkDevice(device));
  EXPECT_EQ(bus->GetDeviceCount(), 0u);
  EXPECT_EQ(bus->UnlinkDevice(device), ZX_ERR_NOT_FOUND);

  // Insert the device back into the bus topology so the disable / unplug
  // lifecycle runs. Otherwise, the normal teardown path of Device will assert
  // that it was never disabled.
  ASSERT_OK(bus->LinkDevice(fbl::RefPtr(device)));
  ASSERT_EQ(bus->GetDeviceCount(), 1u);
}

TEST_F(PciBusTests, IrqRoutingEntries) {
  // Add |int_cnt| interrupts, but make them share vectors based on |int_mod|. This ensures that
  // we handle duplicate IRQ entries properly.
  const size_t int_cnt = 5;
  const uint32_t int_mod = 3;
  zx::interrupt interrupt = {};
  for (uint32_t i = 0; i < int_cnt; i++) {
    ASSERT_OK(zx::interrupt::create(*zx::unowned_resource(ZX_HANDLE_INVALID), i,
                                    ZX_INTERRUPT_VIRTUAL, &interrupt));
    SetLegacyIrq((i % int_mod) + 1, std::move(interrupt));
  }
  ecam()
      .get_device({.bus_id = 0, .device_id = 0, .function_id = 0})
      ->set_vendor_id(1)
      .set_device_id(2)
      .set_interrupt_pin(1);

  AddRoutingEntryToBus(/*p_dev=*/std::nullopt, /*p_func=*/std::nullopt, /*dev_id=*/0,
                       /*a=*/1, /*b=*/2, /*c=*/3, /*d=*/4);

  ASSERT_OK(StartDriver());
  auto* bus = this->bus();
  ASSERT_EQ(int_mod, bus->GetSharedIrqCount());
}

TEST_F(PciBusTests, IrqRoutingMissingVectorSkipped) {
  ecam()
      .get_device({.bus_id = 0, .device_id = 0, .function_id = 0})
      ->set_vendor_id(1)
      .set_device_id(2)
      .set_interrupt_pin(1);
  AddRoutingEntryToBus(/*p_dev=*/std::nullopt, /*p_func=*/std::nullopt, /*dev_id=*/0,
                       /*a=*/42, /*b=*/0, /*c=*/0, /*d=*/0);

  ASSERT_OK(StartDriver());
  EXPECT_EQ(0u, bus()->GetSharedIrqCount());
}

TEST_F(PciBusTests, IrqRoutingInjectedErrorSkipped) {
  driver_test().RunInEnvironmentTypeContext([](PciBusTestEnvironment& env) {
    env.root_server().set_get_legacy_interrupt_status(ZX_ERR_INTERNAL);
  });
  ecam()
      .get_device({.bus_id = 0, .device_id = 0, .function_id = 0})
      ->set_vendor_id(1)
      .set_device_id(2)
      .set_interrupt_pin(1);
  AddRoutingEntryToBus(/*p_dev=*/std::nullopt, /*p_func=*/std::nullopt, /*dev_id=*/0,
                       /*a=*/1, /*b=*/2, /*c=*/3, /*d=*/4);

  ASSERT_OK(StartDriver());
  EXPECT_EQ(0u, bus()->GetSharedIrqCount());
}

TEST_F(PciBusTests, LegacyIrqSignalTest) {
  // Establish the IRQ in the Pciroot implementation so that the bus will configure our device to
  // use it if the device id is 0x1 and it uses pin B.
  uint32_t vector = 0xA;
  zx::interrupt interrupt = AddLegacyIrqToBus(vector);
  AddRoutingEntryToBus(/*p_dev=*/std::nullopt, /*p_func=*/std::nullopt, /*dev_id=*/0,
                       /*a=*/vector,
                       /*b=*/vector, /*c=*/0, /*d=*/0);
  // Have the routing table target device 0, pin B. This is configured in
  // SetupTopology for the device itself.
  SetupTopology();
  // These devices need interrupt pins mapped before Bus scans the topology.
  ecam().get_device({.bus_id = 0, .device_id = 0, .function_id = 0})->set_interrupt_pin(0x1);
  ecam().get_device({.bus_id = 0, .device_id = 0, .function_id = 1})->set_interrupt_pin(0x2);
  ASSERT_OK(StartDriver());
  auto* bus = this->bus();
  ASSERT_EQ(1u, bus->GetSharedIrqCount());

  zx::interrupt dev_interrupt[2];
  // Configure both devices and map their driver facing interrupts. They have
  // different pins, but the pins are mapped to the same vector.
  for (uint8_t i = 0; i < 2; i++) {
    auto* bus_device = bus->GetDevice({0, 0, i});
    ASSERT_OK(bus_device->SetIrqMode(fuchsia_hardware_pci::InterruptMode::kLegacy, 1u));
    // Map the interrupt the same way a driver would.
    auto result = bus->GetDevice({0, 0, i})->MapInterrupt(0);
    ASSERT_TRUE(result.is_ok());
    dev_interrupt[i] = std::move(result.value());
  }

  // Bind device 00:00.0's interrupt to a port so we can "peek" at the interrupt
  // status via a port wait.
  zx::port port;
  ASSERT_OK(zx::port::create(ZX_PORT_BIND_TO_INTERRUPT, &port));
  ASSERT_OK(dev_interrupt[0].bind(port, 1, ZX_INTERRUPT_BIND));

  // Here we simulate triggering the hardware vector and track it all the way to
  // the interrupt event a downstream driver bound to this device would get.
  // Timestamps of the original vector must match.
  zx::time_boot receive_time;
  zx::time_boot trigger_time = zx::clock::get_boot();
  ecam().get_device({.bus_id = 0, .device_id = 0, .function_id = 1})->set_status(kStatusInterrupt);
  ASSERT_OK(interrupt.trigger(0, trigger_time));

  // Process the interrupt event on the async dispatcher.
  driver_test().runtime().RunUntilIdle();

  // Only the device at 00:00.1 should trigger because 00:00.0 does not have the interrupt status
  // bit set in its config space. The interrupt time the driver receives must match the time the
  // interrupt dispatcher logged.
  ASSERT_OK(dev_interrupt[1].wait(&receive_time));
  ASSERT_EQ(trigger_time, receive_time);

  // If we handled the interrupt status check then there should be no packet on this port.
  zx_port_packet_t packet{};
  ASSERT_EQ(ZX_ERR_TIMED_OUT, port.wait(zx::deadline_after(zx::sec(0)), &packet));
}

TEST_F(PciBusTests, LegacyIrqMaskOnDeliverTest) {
  // Legacy (INTx) interrupts are level-triggered: a device holds its interrupt
  // line asserted until its driver services it. After the bus driver dispatches
  // the interrupt it must mask the device so the line deasserts; otherwise the
  // kernel re-delivers the still-asserted line in a storm. The mask is cleared
  // again once the driver acknowledges. This test verifies that mask/unmask.
  fuchsia_hardware_pci::wire::Bdf device = {.bus_id = 0, .device_id = 0, .function_id = 0};
  ecam()
      .get_device(device)
      ->set_vendor_id(0x8086)
      .set_device_id(0x8086)
      .set_interrupt_pin(0x1)
      .set_status(kStatusInterrupt);
  // Route pin A to vector 16.
  constexpr uint8_t kVector = 0x10;
  zx::interrupt bus_interrupt = AddLegacyIrqToBus(kVector);
  AddRoutingEntryToBus(/*p_dev=*/std::nullopt, /*p_func=*/std::nullopt, /*dev_id=*/0,
                       /*a=*/kVector,
                       /*b=*/0, /*c=*/0, /*d=*/0);
  ASSERT_OK(StartDriver());
  auto* bus = this->bus();

  auto* bus_device = bus->GetDevice(device);
  ASSERT_OK(bus_device->SetIrqMode(fuchsia_hardware_pci::InterruptMode::kLegacy, 1));
  auto result = bus_device->MapInterrupt(0);
  ASSERT_TRUE(result.is_ok());
  zx::interrupt dev_interrupt = std::move(result.value());

  zx::port port;
  ASSERT_OK(zx::port::create(ZX_PORT_BIND_TO_INTERRUPT, &port));
  ASSERT_OK(dev_interrupt.bind(port, 0, 0));

  ASSERT_FALSE(IsLegacyIrqDisabled(bus_device));
  ASSERT_FALSE(IsCommandIntDisabled(device));

  // Fire the hardware vector. The async IRQ handler signals the device's virtual
  // interrupt and then masks the device.
  ASSERT_OK(bus_interrupt.trigger(0, zx::clock::get_boot()));
  driver_test().runtime().RunUntilIdle();

  zx_port_packet_t packet;
  ASSERT_OK(port.wait(zx::time::infinite(), &packet));
  ASSERT_TRUE(IsLegacyIrqDisabled(bus_device));
  ASSERT_TRUE(IsCommandIntDisabled(device));

  // Acknowledging the virtual interrupt handle re-arms the device automatically
  // via the ZX_VIRTUAL_INTERRUPT_UNTRIGGERED signal handler.
  ASSERT_OK(dev_interrupt.ack());
  driver_test().runtime().RunUntilIdle();
  ASSERT_FALSE(IsLegacyIrqDisabled(bus_device));
  ASSERT_FALSE(IsCommandIntDisabled(device));

  // Trigger a second interrupt to verify consecutive delivery and re-arming.
  ASSERT_OK(bus_interrupt.trigger(0, zx::clock::get_boot()));
  driver_test().runtime().RunUntilIdle();
  ASSERT_OK(port.wait(zx::time::infinite(), &packet));
  ASSERT_TRUE(IsLegacyIrqDisabled(bus_device));
  ASSERT_TRUE(IsCommandIntDisabled(device));

  ASSERT_OK(dev_interrupt.ack());
  driver_test().runtime().RunUntilIdle();
  ASSERT_FALSE(IsLegacyIrqDisabled(bus_device));
  ASSERT_FALSE(IsCommandIntDisabled(device));
}

TEST_F(PciBusTests, LegacyInterruptLifecycleSyncWait) {
  fuchsia_hardware_pci::wire::Bdf device = {.bus_id = 0, .device_id = 0, .function_id = 0};
  ecam()
      .get_device(device)
      ->set_vendor_id(0x8086)
      .set_device_id(0x8086)
      .set_interrupt_pin(0x1)
      .set_status(kStatusInterrupt);
  constexpr uint8_t kVector = 0x10;
  zx::interrupt bus_interrupt = AddLegacyIrqToBus(kVector);
  AddRoutingEntryToBus(/*p_dev=*/std::nullopt, /*p_func=*/std::nullopt, /*dev_id=*/0,
                       /*a=*/kVector, /*b=*/0, /*c=*/0, /*d=*/0);
  ASSERT_OK(StartDriver());
  auto* bus = this->bus();

  auto* bus_device = bus->GetDevice(device);
  ASSERT_OK(bus_device->SetIrqMode(fuchsia_hardware_pci::InterruptMode::kLegacy, 1));
  auto result = bus_device->MapInterrupt(0);
  ASSERT_TRUE(result.is_ok());
  zx::interrupt dev_interrupt = std::move(result.value());

  ASSERT_FALSE(IsLegacyIrqDisabled(bus_device));
  ASSERT_FALSE(IsCommandIntDisabled(device));

  // Trigger physical IRQ vector to signal the virtual interrupt to the waiter thread.
  ASSERT_OK(bus_interrupt.trigger(0, zx::clock::get_boot()));
  driver_test().runtime().RunUntilIdle();

  zx::time_boot receive_time;
  ASSERT_OK(dev_interrupt.wait(&receive_time));
  ASSERT_TRUE(IsLegacyIrqDisabled(bus_device));
  ASSERT_TRUE(IsCommandIntDisabled(device));

  // In synchronous mode, the consumer does not call ack(); instead, its subsequent call
  // to wait() transitions the virtual interrupt to untriggered, unmasking the device.
  thrd_t waiter_thrd;
  auto waiter_entry = [](void* arg) -> int {
    auto* irq = static_cast<zx::interrupt*>(arg);
    zx::time_boot ts;
    return irq->wait(&ts);
  };
  ASSERT_EQ(thrd_create(&waiter_thrd, waiter_entry, &dev_interrupt), thrd_success);
  int thrd_res = 0;
  auto cleanup = fit::defer([&]() {
    dev_interrupt.destroy();
    thrd_join(waiter_thrd, &thrd_res);
  });

  // Wait for the waiter thread to enter wait() and assert ZX_VIRTUAL_INTERRUPT_UNTRIGGERED.
  zx_signals_t observed;
  ASSERT_OK(
      dev_interrupt.wait_one(ZX_VIRTUAL_INTERRUPT_UNTRIGGERED, zx::time::infinite(), &observed));

  driver_test().runtime().RunUntilIdle();
  ASSERT_FALSE(IsLegacyIrqDisabled(bus_device));
  ASSERT_FALSE(IsCommandIntDisabled(device));

  cleanup.call();
  EXPECT_EQ(thrd_res, ZX_ERR_CANCELED);
}

TEST_F(PciBusTests, LegacyInterruptWaitCancellation) {
  fuchsia_hardware_pci::wire::Bdf device = {.bus_id = 0, .device_id = 0, .function_id = 0};
  ecam()
      .get_device(device)
      ->set_vendor_id(0x8086)
      .set_device_id(0x8086)
      .set_interrupt_pin(0x1)
      .set_status(kStatusInterrupt);
  constexpr uint8_t kVector = 0x10;
  zx::interrupt bus_interrupt = AddLegacyIrqToBus(kVector);
  AddRoutingEntryToBus(/*p_dev=*/std::nullopt, /*p_func=*/std::nullopt, /*dev_id=*/0,
                       /*a=*/kVector, /*b=*/0, /*c=*/0, /*d=*/0);
  ASSERT_OK(StartDriver());
  auto* bus = this->bus();
  auto* bus_device = bus->GetDevice(device);
  ASSERT_OK(bus_device->SetIrqMode(fuchsia_hardware_pci::InterruptMode::kLegacy, 1));
  auto result = bus_device->MapInterrupt(0);
  ASSERT_TRUE(result.is_ok());
  zx::interrupt dev_interrupt = std::move(result.value());
  zx::port port;
  ASSERT_OK(zx::port::create(ZX_PORT_BIND_TO_INTERRUPT, &port));
  ASSERT_OK(dev_interrupt.bind(port, 0, 0));

  ASSERT_FALSE(IsLegacyIrqDisabled(bus_device));
  ASSERT_FALSE(IsCommandIntDisabled(device));

  // Fire interrupt to start untriggered wait.
  ASSERT_OK(bus_interrupt.trigger(0, zx::clock::get_boot()));
  driver_test().runtime().RunUntilIdle();
  zx_port_packet_t packet;
  ASSERT_OK(port.wait(zx::time::infinite(), &packet));
  ASSERT_TRUE(IsLegacyIrqDisabled(bus_device));
  ASSERT_TRUE(IsCommandIntDisabled(device));

  // Disabling interrupts cancels the pending wait cleanly.
  ASSERT_OK(bus_device->SetIrqMode(fuchsia_hardware_pci::InterruptMode::kDisabled, 0));
  driver_test().runtime().RunUntilIdle();

  // Acknowledging the handle after disable must not unmask the device.
  ASSERT_OK(dev_interrupt.ack());
  driver_test().runtime().RunUntilIdle();
  {
    fbl::AutoLock _(bus_device->dev_lock());
    EXPECT_EQ(bus_device->irqs().mode, fuchsia_hardware_pci::InterruptMode::kDisabled);
    EXPECT_TRUE(bus_device->irqs().legacy_disabled);
  }
}

TEST_F(PciBusTests, LegacyInterruptSharedVectorConcurrentAssert) {
  fuchsia_hardware_pci::wire::Bdf device_a = {.bus_id = 0, .device_id = 0, .function_id = 0};
  fuchsia_hardware_pci::wire::Bdf device_b = {.bus_id = 0, .device_id = 1, .function_id = 0};
  ecam()
      .get_device(device_a)
      ->set_vendor_id(0x8086)
      .set_device_id(0x8086)
      .set_interrupt_pin(0x1)
      .set_status(kStatusInterrupt);
  ecam().get_device(device_b)->set_vendor_id(0x8086).set_device_id(0x8086).set_interrupt_pin(0x1);
  constexpr uint8_t kVector = 0x10;
  zx::interrupt bus_interrupt = AddLegacyIrqToBus(kVector);
  AddRoutingEntryToBus(/*p_dev=*/std::nullopt, /*p_func=*/std::nullopt, /*dev_id=*/0,
                       /*a=*/kVector, /*b=*/0, /*c=*/0, /*d=*/0);
  AddRoutingEntryToBus(/*p_dev=*/std::nullopt, /*p_func=*/std::nullopt, /*dev_id=*/1,
                       /*a=*/kVector, /*b=*/0, /*c=*/0, /*d=*/0);
  ASSERT_OK(StartDriver());
  auto* bus = this->bus();

  auto* bus_dev_a = bus->GetDevice(device_a);
  auto* bus_dev_b = bus->GetDevice(device_b);
  ASSERT_OK(bus_dev_a->SetIrqMode(fuchsia_hardware_pci::InterruptMode::kLegacy, 1));
  ASSERT_OK(bus_dev_b->SetIrqMode(fuchsia_hardware_pci::InterruptMode::kLegacy, 1));
  auto res_a = bus_dev_a->MapInterrupt(0);
  auto res_b = bus_dev_b->MapInterrupt(0);
  ASSERT_TRUE(res_a.is_ok());
  ASSERT_TRUE(res_b.is_ok());
  zx::interrupt dev_a_irq = std::move(res_a.value());
  zx::interrupt dev_b_irq = std::move(res_b.value());

  zx::port port;
  ASSERT_OK(zx::port::create(ZX_PORT_BIND_TO_INTERRUPT, &port));
  ASSERT_OK(dev_a_irq.bind(port, 1, 0));
  ASSERT_OK(dev_b_irq.bind(port, 2, 0));

  // Assert vector: Device A asserts while Device B is idle.
  ASSERT_OK(bus_interrupt.trigger(0, zx::clock::get_boot()));
  driver_test().runtime().RunUntilIdle();

  zx_port_packet_t packet;
  ASSERT_OK(port.wait(zx::time::infinite(), &packet));
  EXPECT_EQ(packet.key, 1u);
  ASSERT_TRUE(IsLegacyIrqDisabled(bus_dev_a));
  ASSERT_TRUE(IsCommandIntDisabled(device_a));
  ASSERT_FALSE(IsLegacyIrqDisabled(bus_dev_b));
  ASSERT_FALSE(IsCommandIntDisabled(device_b));

  // Vector triggers again while Device A ack is pending; Device B asserts.
  ecam().get_device(device_b)->set_status(kStatusInterrupt);
  ASSERT_OK(bus_interrupt.trigger(0, zx::clock::get_boot()));
  driver_test().runtime().RunUntilIdle();

  // Device B is signaled and masked; Device A was skipped without error.
  ASSERT_OK(port.wait(zx::time::infinite(), &packet));
  EXPECT_EQ(packet.key, 2u);
  ASSERT_TRUE(IsLegacyIrqDisabled(bus_dev_b));
  ASSERT_TRUE(IsCommandIntDisabled(device_b));
  ASSERT_TRUE(IsLegacyIrqDisabled(bus_dev_a));
  ASSERT_TRUE(IsCommandIntDisabled(device_a));

  // Acknowledging Device A unmasks it while Device B remains masked.
  ASSERT_OK(dev_a_irq.ack());
  driver_test().runtime().RunUntilIdle();
  ASSERT_FALSE(IsLegacyIrqDisabled(bus_dev_a));
  ASSERT_FALSE(IsCommandIntDisabled(device_a));
  ASSERT_TRUE(IsLegacyIrqDisabled(bus_dev_b));
  ASSERT_TRUE(IsCommandIntDisabled(device_b));

  // Acknowledging Device B unmasks the remaining device.
  ASSERT_OK(dev_b_irq.ack());
  driver_test().runtime().RunUntilIdle();
  ASSERT_FALSE(IsLegacyIrqDisabled(bus_dev_b));
  ASSERT_FALSE(IsCommandIntDisabled(device_b));
}

TEST_F(PciBusTests, LegacyInterruptWorkaroundPendingSkip) {
  fuchsia_hardware_pci::wire::Bdf device_a = {.bus_id = 0, .device_id = 0, .function_id = 0};
  fuchsia_hardware_pci::wire::Bdf device_b = {.bus_id = 0, .device_id = 1, .function_id = 0};
  ecam().get_device(device_a)->set_vendor_id(0x8086).set_device_id(0x8086).set_interrupt_pin(0x1);
  ecam().get_device(device_b)->set_vendor_id(0x8086).set_device_id(0x8086).set_interrupt_pin(0x1);
  constexpr uint8_t kVector = 0x10;
  zx::interrupt bus_interrupt = AddLegacyIrqToBus(kVector);
  AddRoutingEntryToBus(/*p_dev=*/std::nullopt, /*p_func=*/std::nullopt, /*dev_id=*/0,
                       /*a=*/kVector, /*b=*/0, /*c=*/0, /*d=*/0);
  AddRoutingEntryToBus(/*p_dev=*/std::nullopt, /*p_func=*/std::nullopt, /*dev_id=*/1,
                       /*a=*/kVector, /*b=*/0, /*c=*/0, /*d=*/0);

  // Set use_intx_workaround board config.
  fuchsia_hardware_pci::BoardConfiguration board_config;
  board_config.use_intx_workaround(true);
  driver_test().RunInEnvironmentTypeContext(
      [&](PciBusTestEnvironment& env) { env.SetMetadata(std::move(board_config)); });

  ASSERT_OK(StartDriver());
  auto* bus = this->bus();

  auto* bus_dev_a = bus->GetDevice(device_a);
  auto* bus_dev_b = bus->GetDevice(device_b);
  ASSERT_OK(bus_dev_a->SetIrqMode(fuchsia_hardware_pci::InterruptMode::kLegacy, 1));
  ASSERT_OK(bus_dev_b->SetIrqMode(fuchsia_hardware_pci::InterruptMode::kLegacy, 1));
  auto res_a = bus_dev_a->MapInterrupt(0);
  auto res_b = bus_dev_b->MapInterrupt(0);
  ASSERT_TRUE(res_a.is_ok());
  ASSERT_TRUE(res_b.is_ok());
  zx::interrupt dev_a_irq = std::move(res_a.value());
  zx::interrupt dev_b_irq = std::move(res_b.value());

  zx::port port;
  ASSERT_OK(zx::port::create(ZX_PORT_BIND_TO_INTERRUPT, &port));
  ASSERT_OK(dev_a_irq.bind(port, 1, 0));
  ASSERT_OK(dev_b_irq.bind(port, 2, 0));

  // Under workaround, both devices are signaled and masked on vector trigger.
  ASSERT_OK(bus_interrupt.trigger(0, zx::clock::get_boot()));
  driver_test().runtime().RunUntilIdle();
  zx_port_packet_t packet;
  ASSERT_OK(port.wait(zx::time::infinite(), &packet));
  EXPECT_TRUE(packet.key == 1u || packet.key == 2u);
  uint64_t first_key = packet.key;
  ASSERT_OK(port.wait(zx::time::infinite(), &packet));
  EXPECT_TRUE(packet.key == 1u || packet.key == 2u);
  EXPECT_NE(packet.key, first_key);
  ASSERT_TRUE(IsLegacyIrqDisabled(bus_dev_a));
  ASSERT_TRUE(IsCommandIntDisabled(device_a));
  ASSERT_TRUE(IsLegacyIrqDisabled(bus_dev_b));
  ASSERT_TRUE(IsCommandIntDisabled(device_b));

  // Acknowledge Device A only -> Device A unmasks.
  ASSERT_OK(dev_a_irq.ack());
  driver_test().runtime().RunUntilIdle();
  ASSERT_FALSE(IsLegacyIrqDisabled(bus_dev_a));
  ASSERT_FALSE(IsCommandIntDisabled(device_a));
  ASSERT_TRUE(IsLegacyIrqDisabled(bus_dev_b));
  ASSERT_TRUE(IsCommandIntDisabled(device_b));

  // Trigger vector again -> Device A is signaled and masked; Device B (pending) is skipped.
  ASSERT_OK(bus_interrupt.trigger(0, zx::clock::get_boot()));
  driver_test().runtime().RunUntilIdle();
  ASSERT_OK(port.wait(zx::time::infinite(), &packet));
  EXPECT_EQ(packet.key, 1u);
  ASSERT_TRUE(IsLegacyIrqDisabled(bus_dev_a));
  ASSERT_TRUE(IsCommandIntDisabled(device_a));
  ASSERT_TRUE(IsLegacyIrqDisabled(bus_dev_b));
  ASSERT_TRUE(IsCommandIntDisabled(device_b));

  // Acknowledge both devices to return them to unmasked state.
  ASSERT_OK(dev_a_irq.ack());
  ASSERT_OK(dev_b_irq.ack());
  driver_test().runtime().RunUntilIdle();
  ASSERT_FALSE(IsLegacyIrqDisabled(bus_dev_a));
  ASSERT_FALSE(IsCommandIntDisabled(device_a));
  ASSERT_FALSE(IsLegacyIrqDisabled(bus_dev_b));
  ASSERT_FALSE(IsCommandIntDisabled(device_b));
}

TEST_F(PciBusTests, LegacyIrqHandlerErrorAndEdgeCases) {
  fuchsia_hardware_pci::wire::Bdf device_bdf = {.bus_id = 0, .device_id = 0, .function_id = 0};
  ecam()
      .get_device(device_bdf)
      ->set_vendor_id(0x8086)
      .set_device_id(0x8086)
      .set_interrupt_pin(0x1)
      .set_status(kStatusInterrupt);
  constexpr uint8_t kVector = 0x10;
  zx::interrupt bus_interrupt = AddLegacyIrqToBus(kVector);
  AddRoutingEntryToBus(/*p_dev=*/std::nullopt, /*p_func=*/std::nullopt, /*dev_id=*/0,
                       /*a=*/kVector, /*b=*/0, /*c=*/0, /*d=*/0);

  ASSERT_OK(StartDriver());
  auto* bus = this->bus();
  auto* bus_device = bus->GetDevice(device_bdf);
  ASSERT_OK(bus_device->SetIrqMode(fuchsia_hardware_pci::InterruptMode::kLegacy, 1));

  // HandleLegacyIrq with ZX_ERR_CANCELED returns early.
  bus->HandleLegacyIrq(nullptr, nullptr, ZX_ERR_CANCELED, nullptr, kVector);

  // HandleLegacyIrq with non-OK status logs error and returns early.
  bus->HandleLegacyIrq(nullptr, nullptr, ZX_ERR_INTERNAL, nullptr, kVector);

  // HandleLegacyIrq with null interrupt packet logs error and returns early.
  bus->HandleLegacyIrq(nullptr, nullptr, ZX_OK, nullptr, kVector);

  // HandleLegacyIrq with untracked vector logs error and returns early.
  zx_packet_interrupt_t packet = {};
  bus->HandleLegacyIrq(nullptr, nullptr, ZX_OK, &packet, 0x99);

  // HandleDeviceLegacyIrqUntriggered with ZX_ERR_CANCELED returns early.
  bus->HandleDeviceLegacyIrqUntriggered(nullptr, nullptr, ZX_ERR_CANCELED, nullptr, bus_device);

  // HandleDeviceLegacyIrqUntriggered with non-OK status logs error and returns early.
  bus->HandleDeviceLegacyIrqUntriggered(nullptr, nullptr, ZX_ERR_INTERNAL, nullptr, bus_device);

  // Invalidate the device's virtual interrupt handle so SignalLegacyIrq fails.
  // Device remains masked to prevent interrupt storms, and ack failure on
  // the untriggered bus_interrupt is safely handled.
  {
    fbl::AutoLock _(bus_device->dev_lock());
    bus_device->irqs().legacy.reset();
  }
  packet.timestamp = zx::clock::get_boot().get();
  bus->HandleLegacyIrq(nullptr, nullptr, ZX_OK, &packet, kVector);
  {
    fbl::AutoLock _(bus_device->dev_lock());
    EXPECT_TRUE(bus_device->irqs().legacy_disabled);
  }
  EXPECT_STATUS(bus_device->MapInterrupt(0), ZX_ERR_BAD_HANDLE);

  // HandleDeviceLegacyIrqUntriggered returns early if mode is not kLegacy.
  ASSERT_OK(bus_device->SetIrqMode(fuchsia_hardware_pci::InterruptMode::kDisabled, 0));
  bus->HandleDeviceLegacyIrqUntriggered(nullptr, nullptr, ZX_OK, nullptr, bus_device);
  {
    fbl::AutoLock _(bus_device->dev_lock());
    EXPECT_TRUE(bus_device->irqs().legacy_disabled);
    EXPECT_EQ(bus_device->irqs().mode, fuchsia_hardware_pci::InterruptMode::kDisabled);
  }
}

TEST_F(PciBusTests, ObeysHeaderTypeMultiFn) {
  ecam()
      .get_device({.bus_id = 0, .device_id = 0, .function_id = 0})
      ->set_vendor_id(0x8086)
      .set_device_id(1)
      .set_header_type(config::HeaderType.FromValue(0).set_multi_function(1).reg_value());
  ecam()
      .get_device({.bus_id = 0, .device_id = 0, .function_id = 1})
      ->set_vendor_id(0x8086)
      .set_device_id(2);
  ecam()
      .get_device({.bus_id = 0, .device_id = 1, .function_id = 0})
      ->set_vendor_id(0x8086)
      .set_device_id(3)
      .set_header_type(0);
  ecam()
      .get_device({.bus_id = 0, .device_id = 1, .function_id = 1})
      ->set_vendor_id(0x8086)
      .set_device_id(4);

  ASSERT_OK(StartDriver());
  auto* bus = this->bus();
  ASSERT_EQ(bus->GetDeviceCount(), 3u);
}

TEST_F(PciBusTests, MultiFnAllFunctionsScanned) {
  uint32_t dev_cnt = SetupMultifunctionTopology();
  ASSERT_OK(StartDriver());
  auto* bus = this->bus();
  ASSERT_EQ(bus->GetDeviceCount(), dev_cnt);
}

// A device whose BDF the platform reports as described by the board
// configuration gets only a fragment from the bus driver; the bus driver does
// not publish a composite node spec for it (the board driver owns the
// composite).
TEST_F(PciBusTests, DevicetreeDeviceSkipsCompositeSpec) {
  ecam()
      .get_device({.bus_id = 0, .device_id = 0, .function_id = 0})
      ->set_vendor_id(0x8086)
      .set_device_id(1);
  AddDevicetreeDevice(fuchsia_hardware_pci::Bdf{{.bus_id = 0, .device_id = 0, .function_id = 0}});

  ASSERT_OK(StartDriver());
  auto* bus = this->bus();
  ASSERT_EQ(bus->GetDeviceCount(), 1u);
  EXPECT_EQ(GetCompositeSpecs().size(), 0u);
}

// The same topology without the board configuration entry: the bus driver
// publishes a composite node spec as usual.
TEST_F(PciBusTests, NonDevicetreeDeviceAddsCompositeSpec) {
  ecam()
      .get_device({.bus_id = 0, .device_id = 0, .function_id = 0})
      ->set_vendor_id(0x8086)
      .set_device_id(1);

  ASSERT_OK(StartDriver());
  auto* bus = this->bus();
  ASSERT_EQ(bus->GetDeviceCount(), 1u);
  auto specs = GetCompositeSpecs();
  ASSERT_EQ(specs.size(), 1u);
  const auto& parents = specs[0].parents2();
  ASSERT_TRUE(parents.has_value());
  EXPECT_EQ(parents->size(), 1u);
}

TEST_F(PciBusTests, AcpiDeviceCompositeSpecIncludesAcpiParent) {
  ecam()
      .get_device({.bus_id = 0, .device_id = 0, .function_id = 0})
      ->set_vendor_id(0x8086)
      .set_device_id(1);
  AddAcpiDevice(fuchsia_hardware_pci::Bdf{{.bus_id = 0, .device_id = 0, .function_id = 0}});

  ASSERT_OK(StartDriver());
  ASSERT_EQ(bus()->GetDeviceCount(), 1u);
  auto specs = GetCompositeSpecs();
  ASSERT_EQ(specs.size(), 1u);
  const auto& parents = specs[0].parents2();
  ASSERT_TRUE(parents.has_value());
  ASSERT_EQ(parents->size(), 2u);

  const auto& acpi_rules = parents->at(1).bind_rules();
  auto service_rule = std::ranges::find_if(
      acpi_rules, [](const auto& rule) { return rule.key() == bind_fuchsia::SERVICE; });
  ASSERT_NE(service_rule, acpi_rules.end());
  ASSERT_EQ(service_rule->values().size(), 1u);
  ASSERT_TRUE(service_rule->values()[0].string_value().has_value());
  EXPECT_EQ(service_rule->values()[0].string_value().value(), "fuchsia.hardware.acpi.Service");

  const auto& acpi_properties = parents->at(1).properties();
  auto service_property = std::ranges::find_if(
      acpi_properties, [](const auto& prop) { return prop.key() == bind_fuchsia::SERVICE; });
  ASSERT_NE(service_property, acpi_properties.end());
  ASSERT_TRUE(service_property->value().string_value().has_value());
  EXPECT_EQ(service_property->value().string_value().value(), "fuchsia.hardware.acpi.Service");
}

// Functions with the same BDF in different segments get distinct composite specs that each
// match only their own segment's PCI node.
TEST(PciCompositeSpecTests, SpecIsSegmentScoped) {
  auto make_spec = [](uint32_t segment_group) {
    return pci::CreateCompositeNodeSpec(pci::CompositeInfo{
        .vendor_id = 0x8086,
        .device_id = 1,
        .segment_group = segment_group,
        .bus_id = 0x12,
        .dev_id = 0x3,
        .func_id = 0x4,
    });
  };
  fuchsia_driver_framework::CompositeNodeSpec spec0 = make_spec(0);
  fuchsia_driver_framework::CompositeNodeSpec spec1 = make_spec(1);

  EXPECT_EQ(spec0.name(), "0000_12_03_4");
  EXPECT_EQ(spec1.name(), "0001_12_03_4");

  ASSERT_TRUE(spec1.parents2().has_value());
  const auto& rules = spec1.parents2()->at(0).bind_rules();
  auto segment_rule = std::ranges::find_if(
      rules, [](const auto& rule) { return rule.key() == bind_fuchsia_pci::SEGMENT; });
  ASSERT_NE(segment_rule, rules.end());
  ASSERT_EQ(segment_rule->values().size(), 1u);
  EXPECT_EQ(segment_rule->values()[0].int_value().value(), 1u);

  const auto& properties = spec1.parents2()->at(0).properties();
  auto segment_property = std::ranges::find_if(
      properties, [](const auto& prop) { return prop.key() == bind_fuchsia_pci::SEGMENT; });
  ASSERT_NE(segment_property, properties.end());
  EXPECT_EQ(segment_property->value().int_value().value(), 1u);
}

// A composite spec rejected with a domain error leaves the device and its fragment node in place.
TEST_F(PciBusTests, CompositeNodeSpecDomainErrorKeepsDevice) {
  ecam()
      .get_device({.bus_id = 0, .device_id = 0, .function_id = 0})
      ->set_vendor_id(0x8086)
      .set_device_id(1);
  driver_test().RunInEnvironmentTypeContext([](PciBusTestEnvironment& env) {
    env.composite_manager().set_status(
        fuchsia_driver_framework::CompositeNodeSpecError::kDriverIndexFailure);
  });

  ASSERT_OK(StartDriver());
  EXPECT_EQ(bus()->GetDeviceCount(), 1u);
  size_t child_count = driver_test().RunInNodeContext<size_t>([](fdf_testing::TestNode& node) {
    return node.children().at("bus").children().count("00_00_0");
  });
  EXPECT_EQ(child_count, 1u);
}

// A composite spec rejected with a framework error disables the device and removes its node.
TEST_F(PciBusTests, CompositeNodeSpecFrameworkErrorDisablesDevice) {
  ecam()
      .get_device({.bus_id = 0, .device_id = 0, .function_id = 0})
      ->set_vendor_id(0x8086)
      .set_device_id(1);
  driver_test().RunInEnvironmentTypeContext(
      [](PciBusTestEnvironment& env) { env.composite_manager().set_epitaph(ZX_ERR_INTERNAL); });

  ASSERT_OK(StartDriver());
  EXPECT_EQ(bus()->GetDeviceCount(), 1u);

  driver_test().runtime().RunUntil([&]() {
    return driver_test().RunInNodeContext<size_t>([](fdf_testing::TestNode& node) {
      return node.children().at("bus").children().count("00_00_0");
    }) == 0u;
  });

  zx::result device_client_end =
      driver_test().Connect<fuchsia_hardware_pci::Service::Device>("00_00_0");
  ASSERT_OK(device_client_end);
  zx::result run_result = driver_test().RunOnBackgroundDispatcherSync([&]() {
    fidl::SyncClient client(std::move(*device_client_end));
    auto info_result = client->GetDeviceInfo();
    EXPECT_TRUE(info_result.is_error());
    EXPECT_TRUE(info_result.error_value().is_peer_closed());
  });
  ASSERT_OK(run_result);
}

// A device disabled during downstream configuration is not published.
TEST_F(PciBusTests, DisabledDeviceIsUnpublished) {
  auto cfg_buf = kFakeVirtioInputDeviceConfig;
  cfg_buf[kFakeVirtioInputMsixCapabilityOffset + MsixCapability::kMsixTableRegisterOffset] =
      kMaxBarCount;
  ecam()
      .get_config_view({.bus_id = 0, .device_id = 0, .function_id = 0})
      .WriteBuffer(0, cfg_buf.data(), cfg_buf.size());

  ASSERT_OK(StartDriver());
  EXPECT_EQ(bus()->GetDeviceCount(), 1u);

  size_t child_count = driver_test().RunInNodeContext<size_t>([](fdf_testing::TestNode& node) {
    return node.children().at("bus").children().count("00_00_0");
  });
  EXPECT_EQ(child_count, 0u);

  zx::result device_client_end =
      driver_test().Connect<fuchsia_hardware_pci::Service::Device>("00_00_0");
  ASSERT_OK(device_client_end);
  zx::result run_result = driver_test().RunOnBackgroundDispatcherSync([&]() {
    fidl::SyncClient client(std::move(*device_client_end));
    auto info_result = client->GetDeviceInfo();
    EXPECT_TRUE(info_result.is_error());
    EXPECT_TRUE(info_result.error_value().is_peer_closed());
  });
  ASSERT_OK(run_result);
}

TEST_F(PciBusTests, CompositeNodeManagerAlreadyExistsSucceeds) {
  ecam()
      .get_device({.bus_id = 0, .device_id = 0, .function_id = 0})
      ->set_vendor_id(0x8086)
      .set_device_id(1);
  driver_test().RunInEnvironmentTypeContext([](PciBusTestEnvironment& env) {
    env.composite_manager().set_status(
        fuchsia_driver_framework::CompositeNodeSpecError::kAlreadyExists);
  });

  ASSERT_OK(StartDriver());
  EXPECT_EQ(bus()->GetDeviceCount(), 1u);
  size_t child_count = driver_test().RunInNodeContext<size_t>([](fdf_testing::TestNode& node) {
    return node.children().at("bus").children().count("00_00_0");
  });
  EXPECT_EQ(child_count, 1u);
}

TEST_F(PciBusTests, MetadataEmpty) {
  ASSERT_OK(StartDriver());
  EXPECT_TRUE(bus()->GetBoardConfiguration().IsEmpty());
}

TEST_F(PciBusTests, MetadataPopulated) {
  driver_test().RunInEnvironmentTypeContext([](PciBusTestEnvironment& env) {
    env.SetMetadata({{.use_intx_workaround = PciFidl::UseIntxWorkaroundType()}});
  });
  ASSERT_OK(StartDriver());
  EXPECT_FALSE(bus()->GetBoardConfiguration().IsEmpty());
  EXPECT_TRUE(bus()->GetBoardConfiguration().use_intx_workaround().has_value());
}

TEST_F(PciBusTests, ScanBusInvalidBridgeDoesNotCrash) {
  ecam()
      .get_bridge({.bus_id = 0, .device_id = 1, .function_id = 0})
      ->set_vendor_id(0x8086)
      .set_device_id(1)
      .set_header_type(kHeaderTypePciBridge)
      .set_primary_bus_number(0)
      .set_secondary_bus_number(0);
  ecam()
      .get_device({.bus_id = 0, .device_id = 2, .function_id = 0})
      ->set_vendor_id(0x8086)
      .set_device_id(2);

  ASSERT_OK(StartDriver());
  auto* bus = this->bus();
  ASSERT_EQ(bus->GetDeviceCount(), 1u);
  EXPECT_NE(bus->GetDevice({.bus_id = 0, .device_id = 2, .function_id = 0}), nullptr);
  EXPECT_EQ(GetCompositeSpecs().size(), 1u);
}

TEST_F(PciBusTests, BridgeWindowsSurviveBusRestart) {
  ecam()
      .get_bridge({.bus_id = 0, .device_id = 1, .function_id = 0})
      ->set_vendor_id(0x8086)
      .set_device_id(1)
      .set_header_type(kHeaderTypePciBridge)
      .set_io_base(0x10)
      .set_io_limit(0xF0)
      .set_memory_base(0x1000)
      .set_memory_limit(0xBFFF)
      .set_primary_bus_number(0)
      .set_secondary_bus_number(1)
      .set_subordinate_bus_number(1);
  ecam()
      .get_device({.bus_id = 1, .device_id = 0, .function_id = 0})
      ->set_vendor_id(0x8086)
      .set_device_id(2);

  {
    ASSERT_OK(StartDriver());
    ASSERT_EQ(bus()->GetDeviceCount(), 2u);
    EXPECT_TRUE(ecam().get_bridge({.bus_id = 0, .device_id = 1, .function_id = 0})->mem_space_en());
    EXPECT_TRUE(ecam().get_bridge({.bus_id = 0, .device_id = 1, .function_id = 0})->io_space_en());
    StopAndDestroyDriver();
  }

  // Verify that Bridge::Disable() disabled command decoding without wiping out
  // the pre-configured bridge window registers in hardware config space.
  EXPECT_FALSE(ecam().get_bridge({.bus_id = 0, .device_id = 1, .function_id = 0})->mem_space_en());
  EXPECT_FALSE(ecam().get_bridge({.bus_id = 0, .device_id = 1, .function_id = 0})->io_space_en());
  EXPECT_FALSE(ecam().get_bridge({.bus_id = 0, .device_id = 1, .function_id = 0})->bus_master_en());
  EXPECT_EQ(ecam().get_bridge({.bus_id = 0, .device_id = 1, .function_id = 0})->io_base(), 0x10u);
  EXPECT_EQ(ecam().get_bridge({.bus_id = 0, .device_id = 1, .function_id = 0})->io_limit(), 0xF0u);
  EXPECT_EQ(ecam().get_bridge({.bus_id = 0, .device_id = 1, .function_id = 0})->memory_base(),
            0x1000u);
  EXPECT_EQ(ecam().get_bridge({.bus_id = 0, .device_id = 1, .function_id = 0})->memory_limit(),
            0xBFFFu);

  // Initializing a second bus against the same ECAM must parse the preserved
  // bridge windows and re-enable bridge decoding (PCI_COMMAND_MEM_EN / PCI_COMMAND_IO_EN).
  ASSERT_OK(StartDriver());
  ASSERT_EQ(bus()->GetDeviceCount(), 2u);
  EXPECT_TRUE(ecam().get_bridge({.bus_id = 0, .device_id = 1, .function_id = 0})->mem_space_en());
  EXPECT_TRUE(ecam().get_bridge({.bus_id = 0, .device_id = 1, .function_id = 0})->io_space_en());
  auto* bridge =
      static_cast<pci::Bridge*>(bus()->GetDevice({.bus_id = 0, .device_id = 1, .function_id = 0}));
  ASSERT_NE(bridge, nullptr);
  EXPECT_EQ(bridge->io_base(), 0x1000u);
  EXPECT_EQ(bridge->io_limit(), 0xFFFFu);
  EXPECT_EQ(bridge->mmio32_base(), 0x10000000u);
  EXPECT_EQ(bridge->mmio32_limit(), 0xBFFFFFFFu);
}

TEST_F(PciBusTests, ReadBar) {
  ecam().get_device({})->set_vendor_id(0x8086).set_device_id(0x8086);
  ASSERT_OK(StartDriver());
  auto* bus = this->bus();

  constexpr size_t kBarSize = 0x2000;
  pci::Device* dev = bus->GetDevice({});
  ASSERT_NE(dev, nullptr);
  {
    fbl::AutoLock _(dev->dev_lock());
    dev->bars() = {};
    dev->bars()[0] = Bar{
        .size = kBarSize,
        .bar_id = 0,
        .is_mmio = true,
        .allocation = std::make_unique<FakeAllocation>(
            fuchsia_hardware_pci_root::AddressSpace::kMemory, 0, kBarSize),
    };
    dev->bars()[1] = Bar{.size = kBarSize, .bar_id = 1, .is_mmio = true};
    dev->bars()[2] = Bar{.size = 0x100, .bar_id = 2, .is_mmio = false};
  }
  config::Command.FromValue(0).set_memory_space(true).WriteTo(dev->config().get());

  async::Loop loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  ASSERT_OK(loop.StartThread());
  auto [client_end, server_end] = fidl::Endpoints<fuchsia_hardware_pci::Debug>::Create();
  fidl::BindServer(loop.dispatcher(), std::move(server_end), bus);
  fidl::WireSyncClient client(std::move(client_end));

  {
    auto res = client->ReadBar({}, /*bar_id=*/0, /*offset=*/kBarSize - 16, /*size=*/16);
    ASSERT_OK(res.status());
    ASSERT_OK(*res);
    EXPECT_EQ(res->value()->buffer.size(), 16u);
  }
  {
    auto res = client->ReadBar({}, /*bar_id=*/0, /*offset=*/0, /*size=*/kBarSize);
    ASSERT_OK(res.status());
    ASSERT_OK(*res);
    EXPECT_EQ(res->value()->buffer.size(), fuchsia_hardware_pci::wire::kReadbarMaxSize);
  }

  EXPECT_STATUS(*client->ReadBar({.bus_id = 1}, /*bar_id=*/0, /*offset=*/0, /*size=*/16),
                ZX_ERR_NOT_FOUND);
  EXPECT_STATUS(*client->ReadBar({}, /*bar_id=*/pci::kMaxBarCount, /*offset=*/0, /*size=*/16),
                ZX_ERR_INVALID_ARGS);
  EXPECT_STATUS(*client->ReadBar({}, /*bar_id=*/3, /*offset=*/0, /*size=*/16), ZX_ERR_NOT_FOUND);
  EXPECT_STATUS(*client->ReadBar({}, /*bar_id=*/0, /*offset=*/0, /*size=*/0), ZX_ERR_INVALID_ARGS);
  EXPECT_STATUS(*client->ReadBar({}, /*bar_id=*/0, /*offset=*/kBarSize, /*size=*/0),
                ZX_ERR_INVALID_ARGS);
  EXPECT_STATUS(
      *client->ReadBar({}, /*bar_id=*/0, /*offset=*/kBarSize, /*size=*/UINT64_MAX - kBarSize + 1),
      ZX_ERR_INVALID_ARGS);
  EXPECT_STATUS(*client->ReadBar({}, /*bar_id=*/0, /*offset=*/kBarSize - 16, /*size=*/17),
                ZX_ERR_INVALID_ARGS);
  EXPECT_STATUS(*client->ReadBar({}, /*bar_id=*/2, /*offset=*/0, /*size=*/16),
                ZX_ERR_NOT_SUPPORTED);
  EXPECT_STATUS(*client->ReadBar({}, /*bar_id=*/1, /*offset=*/0, /*size=*/16), ZX_ERR_BAD_STATE);

  config::Command.FromValue(0).WriteTo(dev->config().get());
  EXPECT_STATUS(*client->ReadBar({}, /*bar_id=*/0, /*offset=*/0, /*size=*/16), ZX_ERR_BAD_STATE);
}

uint16_t ReadLe16(const std::vector<uint8_t>& bytes, size_t offset) {
  return static_cast<uint16_t>(bytes[offset]) |
         static_cast<uint16_t>(static_cast<uint16_t>(bytes[offset + 1]) << 8u);
}

TEST_F(PciBusTests, DebugGetDevicesPaginationAndConfig) {
  // Fifteen 4096-byte PCIe snapshots fit in a 64 KiB channel message (32-byte header +
  // 15 * 4168 = 62552 bytes), so 17 PCIe devices plus one 256-byte conventional PCI device
  // split across two non-empty batches (15 + 3) followed by an empty batch.
  constexpr uint8_t kPcieDeviceCount = 17;
  constexpr fuchsia_hardware_pci::wire::Bdf kConventionalBdf = {
      .bus_id = 0,
      .device_id = kPcieDeviceCount,
      .function_id = 0,
  };
  auto& ecam = this->ecam();
  for (uint8_t i = 0; i < kPcieDeviceCount; i++) {
    const fuchsia_hardware_pci::wire::Bdf bdf = {.bus_id = 0, .device_id = i, .function_id = 0};
    ecam.get_device(bdf)->set_vendor_id(0x1af4).set_device_id(i);
    // A minimal PCIe capability list: the status register advertises a capability list at
    // 0x40, which holds a version 2 PCI Express capability for an endpoint.
    auto view = ecam.get_config_view(bdf);
    view.Write16(view.Read16(kConfigStatus) | kStatusNewCaps, kConfigStatus);
    view.Write8(0x40, kConfigCapabilities);
    view.Write16(0x0010, 0x40);
    view.Write16(0x0002, 0x42);
    // Mark the end of extended config space so each PCIe snapshot is verifiable to byte 4095.
    view.Write32(0xdeadbe00u | i, 0xffc);
  }
  ecam.get_device(kConventionalBdf)->set_vendor_id(0x8086).set_device_id(0x1234);
  ecam.get_config_view(kConventionalBdf).Write32(0xcafebabe, 0x100);

  ASSERT_OK(StartDriver());
  auto* bus = this->bus();
  ASSERT_EQ(bus->GetDeviceCount(), kPcieDeviceCount + 1u);

  // The Debug server and its iterators run on the driver's foreground dispatcher, so the
  // synchronous client calls run on a separate thread while the dispatcher is pumped.
  auto [client_end, server_end] = fidl::Endpoints<fuchsia_hardware_pci::Debug>::Create();
  fidl::BindServer(fdf::Dispatcher::GetCurrent()->async_dispatcher(), std::move(server_end),
                   static_cast<fidl::WireServer<fuchsia_hardware_pci::Debug>*>(bus));

  std::vector<fuchsia_hardware_pci::DeviceSnapshot> devices;
  driver_test().runtime().PerformBlockingWork([&, client_end = std::move(client_end)] mutable {
    fidl::WireSyncClient client(std::move(client_end));
    {
      auto info = client->GetRootInfo();
      ASSERT_OK(info.status());
      EXPECT_EQ(info->info.start_bus_number, 0u);
      EXPECT_EQ(info->info.end_bus_number, 2u);
      EXPECT_EQ(info->info.segment_group, 0u);
    }

    auto open_iterator = [&] {
      auto [iter_client, iter_server] =
          fidl::Endpoints<fuchsia_hardware_pci::DeviceIterator>::Create();
      EXPECT_OK(client->GetDevices(std::move(iter_server)).status());
      return fidl::WireSyncClient(std::move(iter_client));
    };

    // Start a second iterator partway through the first to show they don't share state.
    auto first = open_iterator();
    auto first_batch = first->GetNext();
    ASSERT_OK(first_batch.status());
    EXPECT_EQ(first_batch->devices.size(), 15u);
    auto first_devices = fidl::ToNatural(first_batch->devices);
    ASSERT_TRUE(first_devices.has_value());
    devices = std::move(*first_devices);

    auto second = open_iterator();
    size_t second_count = 0;
    while (true) {
      auto next = second->GetNext();
      ASSERT_OK(next.status());
      if (next->devices.empty()) {
        break;
      }
      second_count += next->devices.size();
    }
    EXPECT_EQ(second_count, kPcieDeviceCount + 1u);

    auto second_batch = first->GetNext();
    ASSERT_OK(second_batch.status());
    EXPECT_EQ(second_batch->devices.size(), 3u);
    auto tail = fidl::ToNatural(second_batch->devices);
    ASSERT_TRUE(tail.has_value());
    devices.insert(devices.end(), tail->begin(), tail->end());

    auto empty_batch = first->GetNext();
    ASSERT_OK(empty_batch.status());
    EXPECT_TRUE(empty_batch->devices.empty());

    // The server closes the iterator channel cleanly after the terminal empty batch.
    EXPECT_TRUE(first->GetNext().is_peer_closed());
  });

  ASSERT_EQ(devices.size(), kPcieDeviceCount + 1u);
  for (uint8_t i = 0; i < kPcieDeviceCount; i++) {
    const auto& device = devices[i];
    EXPECT_EQ(device.bdf().bus_id(), 0u);
    EXPECT_EQ(device.bdf().device_id(), i);
    EXPECT_EQ(device.bdf().function_id(), 0u);
    ASSERT_EQ(device.config().size(), kExtendedConfigSize);
    EXPECT_EQ(ReadLe16(device.config(), 0), 0x1af4);
    EXPECT_EQ(ReadLe16(device.config(), 2), i);
    EXPECT_EQ(device.config()[0x40], 0x10);
    EXPECT_EQ(device.config()[0xffc], i);
    EXPECT_EQ(device.config()[0xffd], 0xbe);
    EXPECT_EQ(device.config()[0xffe], 0xad);
    EXPECT_EQ(device.config()[0xfff], 0xde);
    // BAR sizes match what the bus driver probed.
    pci::Device* bus_device = bus->GetDevice({.bus_id = 0, .device_id = i, .function_id = 0});
    ASSERT_NE(bus_device, nullptr);
    fbl::AutoLock _(bus_device->dev_lock());
    EXPECT_GT(device.bar_sizes()[0], 0u);
    for (size_t bar = 0; bar < device.bar_sizes().size(); bar++) {
      const auto& probed = bus_device->bars()[bar];
      EXPECT_EQ(device.bar_sizes()[bar], probed.has_value() ? probed->size : 0u);
    }
  }
  const auto& conventional = devices.back();
  EXPECT_EQ(conventional.bdf().bus_id(), kConventionalBdf.bus_id);
  EXPECT_EQ(conventional.bdf().device_id(), kConventionalBdf.device_id);
  EXPECT_EQ(conventional.bdf().function_id(), kConventionalBdf.function_id);
  ASSERT_EQ(conventional.config().size(), kBaseConfigSize);
  EXPECT_EQ(ReadLe16(conventional.config(), 0), 0x8086);
  EXPECT_EQ(ReadLe16(conventional.config(), 2), 0x1234);
  pci::Device* bus_device = bus->GetDevice(kConventionalBdf);
  ASSERT_NE(bus_device, nullptr);
  fbl::AutoLock _(bus_device->dev_lock());
  for (size_t bar = 0; bar < conventional.bar_sizes().size(); bar++) {
    const auto& probed = bus_device->bars()[bar];
    EXPECT_EQ(conventional.bar_sizes()[bar], probed.has_value() ? probed->size : 0u);
  }
}

TEST_F(PciBusTests, DebugReadBarMsixPageProtection) {
  const size_t page_size = zx_system_get_page_size();
  // 00:00.0 has a 4-page MMIO BAR 0 with the MSI-X table on page 1 and the PBA on page 2, plus an
  // I/O BAR 1.
  driver_test().RunInEnvironmentTypeContext([&](PciBusTestEnvironment& env) {
    env.root_server().set_enable_cam(false);
    constexpr fuchsia_hardware_pci::wire::Bdf kBdf = {
        .bus_id = 0,
        .device_id = 0,
        .function_id = 0,
    };
    constexpr uint8_t kMsixCapOffset = 0x80;
    auto& ecam = env.ecam();
    ecam.get_device(kBdf)
        ->set_vendor_id(0x8086)
        .set_device_id(0x1234)
        .set_capabilities_list(1)
        .set_capabilities_ptr(kMsixCapOffset);
    auto view = ecam.get_config_view(kBdf);
    auto cfg = ecam.CreateMmioConfig(kBdf);
    config::BaseAddress(1).FromValue(0).io().set_is_io_space(1).WriteTo(cfg.get());
    view.Write<uint8_t>(std::to_underlying(Capability::Id::kMsiX), kMsixCapOffset);
    view.Write<uint8_t>(0, kMsixCapOffset + 1);
    hwreg::RegisterAddr<MsixControlReg>(
        static_cast<uint16_t>(kMsixCapOffset + MsixCapability::kMsixControlRegisterOffset))
        .FromValue(0)
        .set_table_size(7)
        .WriteTo(cfg.get());
    hwreg::RegisterAddr<MsixTableReg>(
        static_cast<uint16_t>(kMsixCapOffset + MsixCapability::kMsixTableRegisterOffset))
        .FromValue(0)
        .set_offset(static_cast<uint32_t>(page_size + 0x80))
        .set_bir(0)
        .WriteTo(cfg.get());
    hwreg::RegisterAddr<MsixPbaReg>(
        static_cast<uint16_t>(kMsixCapOffset + MsixCapability::kMsixPbaRegisterOffset))
        .FromValue(0)
        .set_offset(static_cast<uint32_t>((2 * page_size) + 0x40))
        .set_bir(0)
        .WriteTo(cfg.get());
    env.config_server().SetBarSizes(kBdf, {static_cast<uint32_t>(4 * page_size), 128, 0, 0, 0, 0});
  });

  ASSERT_OK(StartDriver());
  ASSERT_EQ(bus()->GetDeviceCount(), 1u);

  zx::result debug_client_end = driver_test().Connect<fuchsia_hardware_pci::DebugService::Debug>();
  ASSERT_OK(debug_client_end);

  zx::result run_result = driver_test().RunOnBackgroundDispatcherSync([&] {
    fidl::SyncClient debug_client(std::move(*debug_client_end));
    const fuchsia_hardware_pci::Bdf bdf{{.bus_id = 0, .device_id = 0, .function_id = 0}};

    auto expect_read_ok = [&](uint8_t bar_id, uint64_t offset, uint64_t size) {
      auto res = debug_client->ReadBar({{
          .device = bdf,
          .bar_id = bar_id,
          .offset = offset,
          .size = size,
      }});
      ASSERT_TRUE(res.is_ok()) << "offset=" << offset << " size=" << size << ": "
                               << res.error_value().FormatDescription();
      EXPECT_EQ(res->buffer().size(), size);
    };

    auto expect_read_err = [&](uint8_t bar_id, uint64_t offset, uint64_t size,
                               zx_status_t expected) {
      auto res = debug_client->ReadBar({{
          .device = bdf,
          .bar_id = bar_id,
          .offset = offset,
          .size = size,
      }});
      ASSERT_TRUE(res.is_error()) << "offset=" << offset << " size=" << size;
      ASSERT_TRUE(res.error_value().is_domain_error()) << res.error_value().FormatDescription();
      EXPECT_STATUS(res.error_value().domain_error(), expected);
    };

    // Pages before and after the table and PBA stay readable.
    expect_read_ok(0, 0, 64);
    expect_read_ok(0, 3 * page_size, 64);

    // Oversized reads clamp to kReadbarMaxSize before checking protected pages, so a read starting
    // at 0 stays within page 0 while one whose clamped range crosses into page 1 is still denied.
    {
      constexpr size_t kClampedReadMax = fuchsia_hardware_pci::wire::kReadbarMaxSize;
      auto res = debug_client->ReadBar({{
          .device = bdf,
          .bar_id = 0,
          .offset = 0,
          .size = 2 * page_size,
      }});
      ASSERT_TRUE(res.is_ok()) << res.error_value().FormatDescription();
      EXPECT_EQ(res->buffer().size(), kClampedReadMax);

      expect_read_err(0, page_size - (kClampedReadMax / 2), 2 * page_size, ZX_ERR_ACCESS_DENIED);
    }

    // Reads of the table and PBA pages are denied.
    expect_read_err(0, page_size, 16, ZX_ERR_ACCESS_DENIED);
    expect_read_err(0, 2 * page_size, 16, ZX_ERR_ACCESS_DENIED);

    // I/O BARs can't be read, and an offset + size that overflows is rejected.
    expect_read_err(1, 0, 16, ZX_ERR_NOT_SUPPORTED);
    expect_read_err(0, 64, std::numeric_limits<uint64_t>::max(), ZX_ERR_INVALID_ARGS);
  });
  ASSERT_OK(run_result);
}

TEST_F(PciBusTests, TwoRegionsDisjointRanges) {
  // Region 0: ECAM covering bus 0..0. Region 1: ECAM covering bus 1..1.
  auto ecam0 = std::make_shared<FakeEcam>(/*bus_start=*/0, /*bus_cnt=*/1, /*is_extended=*/true);
  auto ecam1 = std::make_shared<FakeEcam>(/*bus_start=*/1, /*bus_cnt=*/1, /*is_extended=*/true);

  // Set up 00:00.0 as a bridge to secondary bus 1.
  constexpr fuchsia_hardware_pci::wire::Bdf kBridgeBdf = {
      .bus_id = 0,
      .device_id = 0,
      .function_id = 0,
  };
  ecam0->get_bridge(kBridgeBdf)
      ->set_vendor_id(0x8086)
      .set_device_id(0x1234)
      .set_header_type(kHeaderTypePciBridge)
      .set_primary_bus_number(0)
      .set_secondary_bus_number(1)
      .set_subordinate_bus_number(1);

  // Set up 01:00.0 as an endpoint device.
  constexpr fuchsia_hardware_pci::wire::Bdf kEndpointBdf = {
      .bus_id = 1,
      .device_id = 0,
      .function_id = 0,
  };
  ecam1->get_device(kEndpointBdf)->set_vendor_id(0x8086).set_device_id(0x5678);

  driver_test().RunInEnvironmentTypeContext(
      [&](PciBusTestEnvironment& env) { env.SetEcams({ecam0, ecam1}); });

  ASSERT_OK(StartDriver());
  auto* bus = this->bus();
  ASSERT_EQ(bus->GetDeviceCount(), 2u);

  pci::Device* bridge = bus->GetDevice(kBridgeBdf);
  ASSERT_NE(bridge, nullptr);
  EXPECT_EQ(bridge->vendor_id(), 0x8086u);
  EXPECT_EQ(bridge->device_id(), 0x1234u);

  pci::Device* endpoint = bus->GetDevice(kEndpointBdf);
  ASSERT_NE(endpoint, nullptr);
  EXPECT_EQ(endpoint->vendor_id(), 0x8086u);
  EXPECT_EQ(endpoint->device_id(), 0x5678u);
}

TEST_F(PciBusTests, BusWithNoRegionHasNoDevices) {
  // Region 0 covers bus 0..0. Region 2 covers bus 2..2. Bus 1 has no ECAM region.
  auto ecam0 = std::make_shared<FakeEcam>(/*bus_start=*/0, /*bus_cnt=*/1, /*is_extended=*/true);
  auto ecam2 = std::make_shared<FakeEcam>(/*bus_start=*/2, /*bus_cnt=*/1, /*is_extended=*/true);

  // Set up 00:00.0 as a bridge to secondary bus 1.
  constexpr fuchsia_hardware_pci::wire::Bdf kBridgeBdf = {
      .bus_id = 0,
      .device_id = 0,
      .function_id = 0,
  };
  ecam0->get_bridge(kBridgeBdf)
      ->set_vendor_id(0x8086)
      .set_device_id(0x1234)
      .set_header_type(kHeaderTypePciBridge)
      .set_primary_bus_number(0)
      .set_secondary_bus_number(1)
      .set_subordinate_bus_number(1);

  driver_test().RunInEnvironmentTypeContext(
      [&](PciBusTestEnvironment& env) { env.SetEcams({ecam0, ecam2}); });

  ASSERT_OK(StartDriver());
  auto* bus = this->bus();
  // Only the root bridge exists; bus 1 has no region, so no devices can be found on it.
  ASSERT_EQ(bus->GetDeviceCount(), 1u);
  EXPECT_NE(bus->GetDevice(kBridgeBdf), nullptr);
  EXPECT_EQ(bus->GetDevice({.bus_id = 1, .device_id = 0, .function_id = 0}), nullptr);
}

TEST_F(PciBusTests, StartFailsWhenCamsOverlap) {
  auto ecam0 = std::make_shared<FakeEcam>(/*bus_start=*/0, /*bus_cnt=*/2, /*is_extended=*/true);
  auto ecam1 = std::make_shared<FakeEcam>(/*bus_start=*/1, /*bus_cnt=*/2, /*is_extended=*/true);
  driver_test().RunInEnvironmentTypeContext(
      [&](PciBusTestEnvironment& env) { env.SetEcams({ecam0, ecam1}); });
  EXPECT_STATUS(StartDriver().status_value(), ZX_ERR_INVALID_ARGS);
}

TEST_F(PciBusTests, StartFailsWhenCamOutOfRange) {
  // Region end falls outside PlatformInfo end (PlatformInfo is 0..2, region is 0..3).
  auto ecam = std::make_shared<FakeEcam>(/*bus_start=*/0, /*bus_cnt=*/1, /*is_extended=*/true);
  ecam->set_bus_end(3);
  driver_test().RunInEnvironmentTypeContext([&](PciBusTestEnvironment& env) {
    env.set_bus_range(0, 2);
    env.SetEcams({ecam});
  });
  EXPECT_STATUS(StartDriver().status_value(), ZX_ERR_INVALID_ARGS);
}

TEST_F(PciBusTests, StartFailsWhenCamOutOfRangeLow) {
  // Region start falls outside PlatformInfo start (PlatformInfo is 1..2, region is 0..1).
  auto ecam = std::make_shared<FakeEcam>(/*bus_start=*/0, /*bus_cnt=*/2, /*is_extended=*/true);
  driver_test().RunInEnvironmentTypeContext([&](PciBusTestEnvironment& env) {
    env.set_bus_range(1, 2);
    env.SetEcams({ecam});
  });
  EXPECT_STATUS(StartDriver().status_value(), ZX_ERR_INVALID_ARGS);
}

TEST_F(PciBusTests, StartFailsWhenCamInverted) {
  auto ecam = std::make_shared<FakeEcam>(/*bus_start=*/2, /*bus_cnt=*/1, /*is_extended=*/true);
  ecam->set_bus_end(1);
  driver_test().RunInEnvironmentTypeContext([&](PciBusTestEnvironment& env) {
    env.set_bus_range(0, 2);
    env.SetEcams({ecam});
  });
  EXPECT_STATUS(StartDriver().status_value(), ZX_ERR_INVALID_ARGS);
}

TEST_F(PciBusTests, StartFailsWhenCamsEmpty) {
  driver_test().RunInEnvironmentTypeContext([&](PciBusTestEnvironment& env) { env.SetEcams({}); });
  EXPECT_STATUS(StartDriver().status_value(), ZX_ERR_INVALID_ARGS);
}

TEST_F(PciBusTests, StartFailsWhenCamsUnordered) {
  auto ecam0 = std::make_shared<FakeEcam>(/*bus_start=*/2, /*bus_cnt=*/1, /*is_extended=*/true);
  auto ecam1 = std::make_shared<FakeEcam>(/*bus_start=*/0, /*bus_cnt=*/1, /*is_extended=*/true);
  driver_test().RunInEnvironmentTypeContext([&](PciBusTestEnvironment& env) {
    env.set_bus_range(0, 2);
    env.SetEcams({ecam0, ecam1});
  });
  EXPECT_STATUS(StartDriver().status_value(), ZX_ERR_INVALID_ARGS);
}

void AddPcieCapability(FakeEcam& ecam, fuchsia_hardware_pci::wire::Bdf bdf) {
  constexpr uint8_t kPcieCapOffset = 0x40;
  constexpr uint16_t kPcieCapVersion2 = 0x0002;
  constexpr uint16_t kPcieCapId = std::to_underlying(Capability::Id::kPciExpress);

  auto view = ecam.get_config_view(bdf);
  view.Write16(view.Read16(kConfigStatus) | kStatusNewCaps, kConfigStatus);
  view.Write8(kPcieCapOffset, kConfigCapabilities);
  view.Write16(kPcieCapId, kPcieCapOffset);
  view.Write16(kPcieCapVersion2, kPcieCapOffset + 2);
}

TEST_F(PciBusTests, LspciSnapshotsReport4KiBConfigForExtendedRegion) {
  constexpr uint16_t kExtendedTrailerOffset = 0xffc;
  constexpr uint32_t kExtendedTrailerSentinel = 0xdeadbeef;

  // Region 0: legacy CAM (is_extended = false, 256 bytes/function) covering bus 0..0.
  auto ecam0 = std::make_shared<FakeEcam>(/*bus_start=*/0, /*bus_cnt=*/1, /*is_extended=*/false);
  // Region 1: ECAM (is_extended = true, 4 KiB/function) covering bus 1..1.
  auto ecam1 = std::make_shared<FakeEcam>(/*bus_start=*/1, /*bus_cnt=*/1, /*is_extended=*/true);

  // Set up 00:00.0 on bus 0 as a PCIe endpoint device. Even though it advertises PCIe caps,
  // its config space in Region 0 is only 256 bytes.
  constexpr fuchsia_hardware_pci::wire::Bdf kBus0Bdf = {
      .bus_id = 0,
      .device_id = 0,
      .function_id = 0,
  };
  ecam0->get_device(kBus0Bdf)->set_vendor_id(0x8086).set_device_id(0x1111);
  AddPcieCapability(*ecam0, kBus0Bdf);

  // Set up 00:01.0 as a bridge to secondary bus 1.
  constexpr fuchsia_hardware_pci::wire::Bdf kBridgeBdf = {
      .bus_id = 0,
      .device_id = 1,
      .function_id = 0,
  };
  ecam0->get_bridge(kBridgeBdf)
      ->set_vendor_id(0x8086)
      .set_device_id(0x1234)
      .set_header_type(kHeaderTypePciBridge)
      .set_primary_bus_number(0)
      .set_secondary_bus_number(1)
      .set_subordinate_bus_number(1);

  // Set up 01:00.0 on bus 1 as a PCIe endpoint device in the extended ECAM region.
  constexpr fuchsia_hardware_pci::wire::Bdf kBus1Bdf = {
      .bus_id = 1,
      .device_id = 0,
      .function_id = 0,
  };
  ecam1->get_device(kBus1Bdf)->set_vendor_id(0x8086).set_device_id(0x2222);
  AddPcieCapability(*ecam1, kBus1Bdf);
  ecam1->get_config_view(kBus1Bdf).Write32(kExtendedTrailerSentinel, kExtendedTrailerOffset);

  driver_test().RunInEnvironmentTypeContext(
      [&](PciBusTestEnvironment& env) { env.SetEcams({ecam0, ecam1}); });

  ASSERT_OK(StartDriver());
  ASSERT_EQ(bus()->GetDeviceCount(), 3u);

  const std::vector<fuchsia_hardware_pci::DeviceSnapshot> devices = FetchDeviceSnapshots();
  ASSERT_EQ(devices.size(), 3u);
  // Device on bus 0 (legacy CAM region) reports 256 bytes config snapshot.
  EXPECT_EQ(devices[0].bdf().bus_id(), 0u);
  EXPECT_EQ(devices[0].bdf().device_id(), 0u);
  EXPECT_EQ(devices[0].config().size(), kBaseConfigSize);

  // Device on bus 1 (extended ECAM region) reports 4096 bytes config snapshot.
  EXPECT_EQ(devices[2].bdf().bus_id(), 1u);
  EXPECT_EQ(devices[2].bdf().device_id(), 0u);
  ASSERT_EQ(devices[2].config().size(), kExtendedConfigSize);
  EXPECT_EQ(devices[2].config()[0xffc], 0xef);
  EXPECT_EQ(devices[2].config()[0xffd], 0xbe);
  EXPECT_EQ(devices[2].config()[0xffe], 0xad);
  EXPECT_EQ(devices[2].config()[0xfff], 0xde);
}

TEST_F(PciBusTests, LspciSnapshotsReportBaseConfigForProxyConfig) {
  constexpr fuchsia_hardware_pci::wire::Bdf kDevBdf = {
      .bus_id = 0,
      .device_id = 0,
      .function_id = 0,
  };

  driver_test().RunInEnvironmentTypeContext([&](PciBusTestEnvironment& env) {
    env.root_server().set_enable_cam(false);
    env.ecam().get_device(kDevBdf)->set_vendor_id(0x8086).set_device_id(0x3333);
    AddPcieCapability(env.ecam(), kDevBdf);
  });

  ASSERT_OK(StartDriver());
  ASSERT_EQ(bus()->GetDeviceCount(), 1u);

  const std::vector<fuchsia_hardware_pci::DeviceSnapshot> devices = FetchDeviceSnapshots();
  ASSERT_EQ(devices.size(), 1u);
  EXPECT_EQ(devices[0].bdf().bus_id(), 0u);
  EXPECT_EQ(devices[0].config().size(), kBaseConfigSize);
}

}  // namespace
}  // namespace pci
