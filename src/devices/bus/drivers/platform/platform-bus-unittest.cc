// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
#include "src/devices/bus/drivers/platform/platform-bus.h"

#include <fidl/fuchsia.boot/cpp/wire.h>
#include <fidl/fuchsia.driver.compat/cpp/wire.h>
#include <fidl/fuchsia.driver.framework/cpp/fidl.h>
#include <fidl/fuchsia.hardware.interrupt/cpp/fidl.h>
#include <lib/ddk/metadata.h>
#include <lib/ddk/platform-defs.h>
#include <lib/driver/component/cpp/composite_node_spec.h>
#include <lib/driver/component/cpp/node_offers.h>
#include <lib/driver/component/cpp/node_properties.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/fake-bti/bti.h>
#include <lib/zbi-format/partition.h>
#include <lib/zbi-format/zbi.h>
#include <zircon/status.h>

#include <algorithm>

#include <bind/fuchsia/cpp/bind.h>
#include <ddk/metadata/test.h>
#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/devices/bus/drivers/platform/node-util.h"
#include "src/devices/bus/drivers/platform/platform_bus_config.h"
#include "src/lib/testing/predicates/status.h"

namespace {

const zbi_platform_id_t kPlatformId = []() {
  zbi_platform_id_t plat_id = {};
  plat_id.vid = PDEV_VID_TEST;
  plat_id.pid = PDEV_PID_PBUS_TEST;
  strcpy(plat_id.board_name, "pbus-unit-test");
  return plat_id;
}();

class BootItems final : public fidl::WireServer<fuchsia_boot::Items> {
 public:
  fidl::ProtocolHandler<fuchsia_boot::Items> handler(async_dispatcher_t* dispatcher) {
    return bindings_.CreateHandler(this, dispatcher, fidl::kIgnoreBindingClosure);
  }

  void Get(GetRequestView request, GetCompleter::Sync& completer) override;
  void Get2(Get2RequestView request, Get2Completer::Sync& completer) override;
  void GetBootloaderFile(GetBootloaderFileRequestView request,
                         GetBootloaderFileCompleter::Sync& completer) override;

  void SetPartitionMap(const zbi_partition_map_t& map,
                       std::span<const zbi_partition_t> partitions) {
    auto& bytes = partition_map_bytes_.emplace();
    bytes.reserve(sizeof(zbi_partition_map_t) + (partitions.size() * sizeof(zbi_partition_t)));

    const auto* map_bytes = reinterpret_cast<const uint8_t*>(&map);
    bytes.insert(bytes.end(), map_bytes, map_bytes + sizeof(zbi_partition_map_t));

    const auto* partitions_bytes = reinterpret_cast<const uint8_t*>(partitions.data());
    bytes.insert(bytes.end(), partitions_bytes, partitions_bytes + partitions.size_bytes());
  }

  void SetPlatformId(std::optional<zbi_platform_id_t> platform_id) { platform_id_ = platform_id; }

 private:
  zx_status_t GetBootItem(const std::vector<board_test::DeviceEntry>& entries, uint32_t type,
                          uint32_t extra, zx::vmo* out, uint32_t* length);

  std::optional<zbi_platform_id_t> platform_id_ = kPlatformId;
  std::optional<std::vector<uint8_t>> partition_map_bytes_;

  fidl::ServerBindingGroup<fuchsia_boot::Items> bindings_;
};

#define BOARD_REVISION_TEST 42

const zbi_board_info_t kBoardInfo = []() {
  zbi_board_info_t board_info = {};
  board_info.revision = BOARD_REVISION_TEST;
  return board_info;
}();

zx_status_t BootItems::GetBootItem(const std::vector<board_test::DeviceEntry>& entries,
                                   uint32_t type, uint32_t extra, zx::vmo* out, uint32_t* length) {
  zx::vmo vmo;
  switch (type) {
    case ZBI_TYPE_DRV_PARTITION_MAP: {
      if (!partition_map_bytes_.has_value()) {
        return ZX_ERR_NOT_FOUND;
      }
      const auto& partition_map = partition_map_bytes_.value();
      zx_status_t status = zx::vmo::create(partition_map.size(), 0, &vmo);
      if (status != ZX_OK) {
        return status;
      }
      status = vmo.write(partition_map.data(), 0, partition_map.size());
      if (status != ZX_OK) {
        return status;
      }
      *length = static_cast<uint32_t>(partition_map.size());
      break;
    }
    case ZBI_TYPE_PLATFORM_ID: {
      if (!platform_id_.has_value()) {
        return ZX_ERR_NOT_FOUND;
      }
      zx_status_t status = zx::vmo::create(sizeof(*platform_id_), 0, &vmo);
      if (status != ZX_OK) {
        return status;
      }
      status = vmo.write(&(*platform_id_), 0, sizeof(*platform_id_));
      if (status != ZX_OK) {
        return status;
      }
      *length = sizeof(*platform_id_);
      break;
    }
    case ZBI_TYPE_DRV_BOARD_INFO: {
      zx_status_t status = zx::vmo::create(sizeof(kBoardInfo), 0, &vmo);
      if (status != ZX_OK) {
        return status;
      }
      status = vmo.write(&kBoardInfo, 0, sizeof(kBoardInfo));
      if (status != ZX_OK) {
        return status;
      }
      *length = sizeof(kBoardInfo);
      break;
    }
    case ZBI_TYPE_DRV_BOARD_PRIVATE: {
      size_t list_size = sizeof(board_test::DeviceList);
      size_t entry_size = entries.size() * sizeof(board_test::DeviceEntry);

      size_t metadata_size = 0;
      for (const board_test::DeviceEntry& entry : entries) {
        metadata_size += entry.metadata_size;
      }

      zx_status_t status = zx::vmo::create(list_size + entry_size + metadata_size, 0, &vmo);
      if (status != ZX_OK) {
        return status;
      }

      // Write DeviceList to vmo.
      board_test::DeviceList list{.count = entries.size()};
      status = vmo.write(&list, 0, sizeof(list));
      if (status != ZX_OK) {
        return status;
      }

      // Write DeviceEntries to vmo.
      status = vmo.write(entries.data(), list_size, entry_size);
      if (status != ZX_OK) {
        return status;
      }

      // Write Metadata to vmo.
      size_t write_offset = list_size + entry_size;
      for (const board_test::DeviceEntry& entry : entries) {
        status = vmo.write(entry.metadata, write_offset, entry.metadata_size);
        if (status != ZX_OK) {
          return status;
        }
        write_offset += entry.metadata_size;
      }

      *length = static_cast<uint32_t>(list_size + entry_size + metadata_size);
      break;
    }
    default:
      return ZX_ERR_NOT_FOUND;
  }
  *out = std::move(vmo);
  return ZX_OK;
}

void BootItems::Get(GetRequestView request, GetCompleter::Sync& completer) {
  zx::vmo vmo;
  uint32_t length = 0;
  std::vector<board_test::DeviceEntry> entries = {};
  std::ignore = GetBootItem(entries, request->type, request->extra, &vmo, &length);
  completer.Reply(std::move(vmo), length);
}

void BootItems::Get2(Get2RequestView request, Get2Completer::Sync& completer) {
  std::vector<board_test::DeviceEntry> entries = {};
  zx::vmo vmo;
  uint32_t length = 0;
  uint32_t extra = 0;
  zx_status_t status = GetBootItem(entries, request->type, extra, &vmo, &length);
  if (status != ZX_OK) {
    completer.Reply(zx::error(status));
    return;
  }
  std::vector<fuchsia_boot::wire::RetrievedItems> result;
  if (request->type == ZBI_TYPE_DRV_BOARD_INFO) {
    const zbi_board_info_t kEarlierBoardInfo = {.revision = BOARD_REVISION_TEST + 1};
    zx::vmo earlier_vmo;
    ASSERT_OK(zx::vmo::create(sizeof(kEarlierBoardInfo), 0, &earlier_vmo));
    ASSERT_OK(earlier_vmo.write(&kEarlierBoardInfo, 0, sizeof(kEarlierBoardInfo)));
    result.push_back({
        .payload = std::move(earlier_vmo),
        .length = sizeof(kEarlierBoardInfo),
        .extra = extra,
    });
  }
  fuchsia_boot::wire::RetrievedItems items = {
      .payload = std::move(vmo), .length = length, .extra = extra};
  result.emplace_back(std::move(items));
  completer.ReplySuccess(
      fidl::VectorView<fuchsia_boot::wire::RetrievedItems>::FromExternal(result));
}

void BootItems::GetBootloaderFile(GetBootloaderFileRequestView request,
                                  GetBootloaderFileCompleter::Sync& completer) {
  completer.Reply(zx::vmo());
}

class FakeInterruptController : public fidl::Server<fuchsia_hardware_interrupt::Controller> {
 public:
  struct RegisteredInterrupt {
    uint32_t irq;
    fuchsia_hardware_platform_bus::ZirconInterruptMode mode;
    fuchsia_hardware_interrupt::InterruptOptions options;
    zx::interrupt interrupt;
  };

  void RegisterController(
      fidl::ClientEnd<fuchsia_hardware_interrupt::ControllerRegistry> registry_client_end) {
    auto [controller_client_end, controller_server_end] =
        fidl::Endpoints<fuchsia_hardware_interrupt::Controller>::Create();

    bindings_.AddBinding(fdf::Dispatcher::GetCurrent()->async_dispatcher(),
                         std::move(controller_server_end), this, fidl::kIgnoreBindingClosure);

    fidl::WireSyncClient<fuchsia_hardware_interrupt::ControllerRegistry> registry(
        std::move(registry_client_end));

    fidl::WireResult result = registry->RegisterController(std::move(controller_client_end));
    ASSERT_TRUE(result.ok());
    EXPECT_TRUE(result->is_ok());
  }

  void RegisterInterrupt(RegisterInterruptRequest& request,
                         RegisterInterruptCompleter::Sync& completer) override {
    registered_interrupts.push_back({
        .irq = request.irq(),
        .mode = request.mode(),
        .options = request.options(),
        .interrupt = std::move(request.interrupt()),
    });
    completer.Reply(fit::ok());
  }

  void handle_unknown_method(
      fidl::UnknownMethodMetadata<fuchsia_hardware_interrupt::Controller> metadata,
      fidl::UnknownMethodCompleter::Sync& completer) override {
    FAIL();
  }

  std::vector<RegisteredInterrupt> take_registered_interrupts() {
    std::vector<RegisteredInterrupt> interrupts = std::move(registered_interrupts);
    registered_interrupts.clear();
    return interrupts;
  }

 private:
  fidl::ServerBindingGroup<fuchsia_hardware_interrupt::Controller> bindings_;
  std::vector<RegisteredInterrupt> registered_interrupts;
};

class FakeCompositeNodeManager final
    : public fidl::Server<fuchsia_driver_framework::CompositeNodeManager> {
 public:
  fidl::ProtocolHandler<fuchsia_driver_framework::CompositeNodeManager> handler(
      async_dispatcher_t* dispatcher) {
    return bindings_.CreateHandler(this, dispatcher, fidl::kIgnoreBindingClosure);
  }

  void AddSpec(AddSpecRequest& request, AddSpecCompleter::Sync& completer) override {
    specs_.push_back(std::move(request));
    completer.Reply(fit::ok());
  }

  void handle_unknown_method(
      fidl::UnknownMethodMetadata<fuchsia_driver_framework::CompositeNodeManager> metadata,
      fidl::UnknownMethodCompleter::Sync& completer) override {
    FAIL();
  }

  const std::vector<fuchsia_driver_framework::CompositeNodeSpec>& specs() const { return specs_; }

 private:
  std::vector<fuchsia_driver_framework::CompositeNodeSpec> specs_;
  fidl::ServerBindingGroup<fuchsia_driver_framework::CompositeNodeManager> bindings_;
};

class TestEnvironment : public fdf_testing::Environment {
 public:
  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override {
    auto dispatcher = fdf::Dispatcher::GetCurrent()->async_dispatcher();
    zx::result result = to_driver_vfs.component().AddUnmanagedProtocol<fuchsia_boot::Items>(
        boot_items_.handler(dispatcher));
    if (result.is_error()) {
      return result;
    }
    return to_driver_vfs.component()
        .AddUnmanagedProtocol<fuchsia_driver_framework::CompositeNodeManager>(
            composite_node_manager_.handler(dispatcher));
  }

  BootItems& boot_items() { return boot_items_; }

  FakeInterruptController& fake_controller() { return fake_controller_; }

  FakeCompositeNodeManager& composite_node_manager() { return composite_node_manager_; }

 private:
  BootItems boot_items_;
  FakeInterruptController fake_controller_;
  FakeCompositeNodeManager composite_node_manager_;
};

class TestConfig final {
 public:
  using DriverType = platform_bus::PlatformBus;
  using EnvironmentType = TestEnvironment;
};

class PlatformBusTest : public ::testing::Test {
 public:
  void SetUp() override {
    ASSERT_OK(driver_test().StartDriverWithCustomStartArgs([](fdf::DriverStartArgs& args) {
      platform_bus_config::Config config;
      args.config(config.ToVmo());
    }));

    zx::result pbus =
        driver_test_.Connect<fuchsia_hardware_platform_bus::Service::PlatformBus>("pt");
    ASSERT_OK(pbus);
    pbus_.Bind(std::move(pbus.value()));
  }

  void TearDown() override { ASSERT_OK(driver_test().StopDriver()); }

 protected:
  void SetPartitionMapBootItem(const zbi_partition_map_t& map,
                               std::span<const zbi_partition_t> partitions) {
    driver_test_.RunInEnvironmentTypeContext(
        [&](auto& env) { env.boot_items().SetPartitionMap(map, partitions); });
  }

  fdf_testing::BackgroundDriverTest<TestConfig>& driver_test() { return driver_test_; }
  fdf::WireSyncClient<fuchsia_hardware_platform_bus::PlatformBus>& pbus() { return pbus_; }

 private:
  fdf_testing::BackgroundDriverTest<TestConfig> driver_test_;
  fdf::WireSyncClient<fuchsia_hardware_platform_bus::PlatformBus> pbus_;
};

// Verify that the platform bus can create a platform device that exposes an empty partition map
// found in boot args as metadata.
TEST_F(PlatformBusTest, EmptyPartitionMapMetadata) {
  const std::array<uint8_t, 16> kGuid = {0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15};

  constexpr std::string_view kNodeName = "test-platform-device";

  const std::vector<fuchsia_hardware_platform_bus::BootMetadata> kBootMetadata{
      {{
          .zbi_type = ZBI_TYPE_DRV_PARTITION_MAP,
          .zbi_extra = 0,
      }},
  };

  const fuchsia_hardware_platform_bus::Node kNode{
      {.name{kNodeName}, .boot_metadata = kBootMetadata}};

  zbi_partition_map_t boot_item_partition_map{
      .block_count = 0,
      .block_size = 0,
      .partition_count = 0,
      .reserved = 0,
  };
  std::ranges::copy(kGuid, boot_item_partition_map.guid);
  SetPartitionMapBootItem(boot_item_partition_map, {});

  // Create a platform device that should serve the partition map as metadata.
  fdf::Arena arena{'PBUS'};
  fdf::WireUnownedResult result = pbus().buffer(arena)->NodeAdd(fidl::ToWire(arena, kNode));
  ASSERT_OK(result.status());
  ASSERT_TRUE(result->is_ok());

  // Verify that the platform device serves the partition map as metadata.
  zx::result metadata = fdf_metadata::GetMetadata<fuchsia_boot_metadata::PartitionMap>(
      driver_test().ConnectToDriverSvcDir(), kNodeName);
  ASSERT_OK(metadata);
  const auto& partition_map = metadata.value();
  EXPECT_TRUE(partition_map.block_count().has_value());
  EXPECT_EQ(partition_map.block_count().value(), 0u);
  EXPECT_TRUE(partition_map.block_size().has_value());
  EXPECT_EQ(partition_map.block_size().value(), 0u);
  EXPECT_TRUE(partition_map.guid().has_value());
  EXPECT_THAT(partition_map.guid().value(), ::testing::ElementsAreArray(kGuid));
  EXPECT_TRUE(partition_map.partitions().has_value());
  EXPECT_TRUE(partition_map.partitions().value().empty());
}

// Verify that the platform bus can create a platform device that exposes a non-empty partition map
// found in boot args as metadata.
TEST_F(PlatformBusTest, PartitionMapMetadata) {
  const std::array<uint8_t, 16> kGuid = {0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15};

  constexpr std::string_view kNodeName = "test-platform-device";

  const std::vector<fuchsia_hardware_platform_bus::BootMetadata> kBootMetadata{
      {{
          .zbi_type = ZBI_TYPE_DRV_PARTITION_MAP,
          .zbi_extra = 0,
      }},
  };

  const fuchsia_hardware_platform_bus::Node kNode{
      {.name{kNodeName}, .boot_metadata = kBootMetadata}};

  const std::array<uint8_t, 16> kPartition1TypeGuid = {15, 14, 13, 12, 11, 10, 9, 8,
                                                       7,  6,  5,  4,  3,  2,  1, 0};
  const std::array<uint8_t, 16> kPartition1UniqueGuid = {1, 1, 1, 1, 1, 1, 1, 1,
                                                         1, 1, 1, 1, 1, 1, 1, 1};

  const std::array<uint8_t, 16> kPartition2TypeGuid = {1, 2, 3, 4, 1, 2, 3, 4,
                                                       1, 2, 3, 4, 1, 2, 3, 4};
  const std::array<uint8_t, 16> kPartition2UniqueGuid = {4, 3, 2, 1, 4, 3, 2, 1,
                                                         4, 3, 2, 1, 4, 3, 2, 1};

  std::array<zbi_partition_t, 2> boot_item_partitions = {
      zbi_partition_t{.first_block = 1, .last_block = 3, .flags = 3, .name = "partition 1"},
      zbi_partition_t{.first_block = 4, .last_block = 10, .flags = 255, .name = "partition 2"}};

  std::ranges::copy(kPartition1TypeGuid, boot_item_partitions[0].type_guid);
  std::ranges::copy(kPartition1UniqueGuid, boot_item_partitions[0].uniq_guid);
  std::ranges::copy(kPartition2TypeGuid, boot_item_partitions[1].type_guid);
  std::ranges::copy(kPartition2UniqueGuid, boot_item_partitions[1].uniq_guid);

  zbi_partition_map_t boot_item_partition_map{
      .block_count = 10,
      .block_size = 4,
      .partition_count = 2,
      .reserved = 0,
  };
  std::ranges::copy(kGuid, boot_item_partition_map.guid);
  SetPartitionMapBootItem(boot_item_partition_map, boot_item_partitions);

  // Create a platform device that should serve the partition map as metadata.
  fdf::Arena arena{'PBUS'};
  fdf::WireUnownedResult result = pbus().buffer(arena)->NodeAdd(fidl::ToWire(arena, kNode));
  ASSERT_OK(result.status());
  ASSERT_TRUE(result->is_ok());

  // Verify that the platform device serves the partition map as metadata.
  zx::result metadata = fdf_metadata::GetMetadata<fuchsia_boot_metadata::PartitionMap>(
      driver_test().ConnectToDriverSvcDir(), kNodeName);
  ASSERT_OK(metadata);
  const auto& partition_map = metadata.value();
  EXPECT_TRUE(partition_map.block_count().has_value());
  EXPECT_EQ(partition_map.block_count().value(), 10u);
  EXPECT_TRUE(partition_map.block_size().has_value());
  EXPECT_EQ(partition_map.block_size().value(), 4u);
  EXPECT_TRUE(partition_map.guid().has_value());
  EXPECT_THAT(partition_map.guid().value(), ::testing::ElementsAreArray(kGuid));
  EXPECT_TRUE(partition_map.partitions().has_value());
  const auto& partitions = partition_map.partitions().value();
  EXPECT_EQ(partitions.size(), 2u);

  const auto& partition1 = partitions[0];
  EXPECT_EQ(partition1.first_block(), 1u);
  EXPECT_EQ(partition1.last_block(), 3u);
  EXPECT_EQ(partition1.flags(), 3u);
  EXPECT_EQ(partition1.name(), "partition 1");
  EXPECT_THAT(partition1.type_guid(), ::testing::ElementsAreArray(kPartition1TypeGuid));
  EXPECT_THAT(partition1.unique_guid(), ::testing::ElementsAreArray(kPartition1UniqueGuid));

  const auto& partition2 = partitions[1];
  EXPECT_EQ(partition2.first_block(), 4u);
  EXPECT_EQ(partition2.last_block(), 10u);
  EXPECT_EQ(partition2.flags(), 255u);
  EXPECT_EQ(partition2.name(), "partition 2");
  EXPECT_THAT(partition2.type_guid(), ::testing::ElementsAreArray(kPartition2TypeGuid));
  EXPECT_THAT(partition2.unique_guid(), ::testing::ElementsAreArray(kPartition2UniqueGuid));
}

TEST_F(PlatformBusTest, UserspaceInterrupts) {
  constexpr std::string_view kControllerName = "fake-interrupt-controller";
  const fuchsia_hardware_platform_bus::Node kControllerNode{{
      .name{kControllerName},
      .interrupt_controller_id = 1,
  }};

  fdf::Arena arena{'PBUS'};
  fdf::WireUnownedResult result =
      pbus().buffer(arena)->NodeAdd(fidl::ToWire(arena, kControllerNode));
  ASSERT_TRUE(result.ok());
  EXPECT_TRUE(result->is_ok());

  zx::result registry_client_end =
      driver_test().Connect<fuchsia_hardware_interrupt::ControllerRegistryService::Registry>(
          kControllerName);
  ASSERT_TRUE(registry_client_end.is_ok());

  driver_test().RunInEnvironmentTypeContext(
      [registry_client_end = std::move(registry_client_end)](TestEnvironment& env) mutable {
        env.fake_controller().RegisterController(std::move(registry_client_end.value()));
      });

  constexpr std::string_view kDeviceName = "test-device";
  fuchsia_hardware_platform_bus::UserspaceIrq userspace_irq{{
      .irq = 10,
      .controller_id = 1,
  }};

  const fuchsia_hardware_platform_bus::Node kDeviceNode{{
      .name{kDeviceName},
      .irq = std::vector<fuchsia_hardware_platform_bus::Irq>{{
          {
              .irq = fuchsia_hardware_platform_bus::IrqSpec::WithUserspaceIrq(
                  std::move(userspace_irq)),
              .mode = fuchsia_hardware_platform_bus::ZirconInterruptMode::kEdgeHigh,
          },
      }},
  }};

  result = pbus().buffer(arena)->NodeAdd(fidl::ToWire(arena, kDeviceNode));
  ASSERT_TRUE(result.ok());
  EXPECT_TRUE(result->is_ok());

  zx::result device_client_end =
      driver_test().Connect<fuchsia_hardware_platform_device::Service::Device>(kDeviceName);
  ASSERT_OK(device_client_end);

  fidl::WireSyncClient<fuchsia_hardware_platform_device::Device> device(
      std::move(device_client_end.value()));

  fidl::WireResult get_interrupt_result = device->GetInterruptById(0, ZX_INTERRUPT_TIMESTAMP_MONO);
  ASSERT_TRUE(get_interrupt_result.ok());
  EXPECT_TRUE(get_interrupt_result->is_ok());

  std::vector<FakeInterruptController::RegisteredInterrupt> registered_interrupts;
  // Interrupts are registered on the environment dispatcher, which may not have finished processing
  // the registration request by the time GetInterruptById() returns.
  driver_test().runtime().RunUntil([&]() {
    registered_interrupts =
        driver_test()
            .RunInEnvironmentTypeContext<std::vector<FakeInterruptController::RegisteredInterrupt>>(
                [](TestEnvironment& env) {
                  return env.fake_controller().take_registered_interrupts();
                });
    return !registered_interrupts.empty();
  });

  ASSERT_EQ(registered_interrupts.size(), 1u);
  const FakeInterruptController::RegisteredInterrupt& interrupt = registered_interrupts[0];

  EXPECT_EQ(interrupt.irq, 10u);
  EXPECT_EQ(interrupt.mode, fuchsia_hardware_platform_bus::ZirconInterruptMode::kEdgeHigh);
  EXPECT_EQ(interrupt.options, fuchsia_hardware_interrupt::InterruptOptions::kTimestampMono);

  // Verify that the interrupt controller and interrupt consumer got handles to the same interrupt
  // object.
  zx_info_handle_basic_t info{};
  EXPECT_OK(get_interrupt_result->value()->irq.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info),
                                                        nullptr, nullptr));
  const zx_koid_t expected_koid = info.koid;

  EXPECT_OK(
      interrupt.interrupt.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr));
  EXPECT_EQ(info.koid, expected_koid);
}

TEST_F(PlatformBusTest, GetUserspaceInterruptDeferred) {
  constexpr std::string_view kDeviceName = "test-device";
  fuchsia_hardware_platform_bus::UserspaceIrq userspace_irq{{
      .irq = 10,
      .controller_id = 1,
  }};

  const fuchsia_hardware_platform_bus::Node kDeviceNode{{
      .name{kDeviceName},
      .irq = std::vector<fuchsia_hardware_platform_bus::Irq>{{
          {
              .irq = fuchsia_hardware_platform_bus::IrqSpec::WithUserspaceIrq(
                  std::move(userspace_irq)),
              .mode = fuchsia_hardware_platform_bus::ZirconInterruptMode::kEdgeHigh,
          },
      }},
  }};

  // This time, add the interrupt consumer before adding the controller.
  fdf::Arena arena{'PBUS'};
  fdf::WireUnownedResult result = pbus().buffer(arena)->NodeAdd(fidl::ToWire(arena, kDeviceNode));
  ASSERT_TRUE(result.ok());
  EXPECT_TRUE(result->is_ok());

  zx::result device_client_end =
      driver_test().Connect<fuchsia_hardware_platform_device::Service::Device>(kDeviceName);
  ASSERT_OK(device_client_end);

  fidl::WireClient<fuchsia_hardware_platform_device::Device> device(
      std::move(device_client_end.value()), fdf::Dispatcher::GetCurrent()->async_dispatcher());

  zx::interrupt client_interrupt;
  device->GetInterruptById(0, ZX_INTERRUPT_TIMESTAMP_MONO)
      .ThenExactlyOnce(
          [&](fidl::WireUnownedResult<fuchsia_hardware_platform_device::Device::GetInterruptById>&
                  result) {
            ASSERT_TRUE(result.ok());
            EXPECT_TRUE(result->is_ok());
            client_interrupt = std::move(result->value()->irq);
          });

  constexpr std::string_view kControllerName = "fake-interrupt-controller";
  const fuchsia_hardware_platform_bus::Node kControllerNode{{
      .name{kControllerName},
      .interrupt_controller_id = 1,
  }};

  result = pbus().buffer(arena)->NodeAdd(fidl::ToWire(arena, kControllerNode));
  ASSERT_TRUE(result.ok());
  EXPECT_TRUE(result->is_ok());

  zx::result registry_client_end =
      driver_test().Connect<fuchsia_hardware_interrupt::ControllerRegistryService::Registry>(
          kControllerName);
  ASSERT_TRUE(registry_client_end.is_ok());

  driver_test().RunInEnvironmentTypeContext(
      [registry_client_end = std::move(registry_client_end)](TestEnvironment& env) mutable {
        env.fake_controller().RegisterController(std::move(registry_client_end.value()));
      });

  // GetInterruptById() should have been completed by platform-bus after registering the controller.
  driver_test().runtime().RunUntil([&]() { return client_interrupt.is_valid(); });

  std::vector<FakeInterruptController::RegisteredInterrupt> registered_interrupts;
  driver_test().runtime().RunUntil([&]() {
    registered_interrupts =
        driver_test()
            .RunInEnvironmentTypeContext<std::vector<FakeInterruptController::RegisteredInterrupt>>(
                [](TestEnvironment& env) {
                  return env.fake_controller().take_registered_interrupts();
                });
    return !registered_interrupts.empty();
  });

  ASSERT_EQ(registered_interrupts.size(), 1u);
  const FakeInterruptController::RegisteredInterrupt& interrupt = registered_interrupts[0];

  EXPECT_EQ(interrupt.irq, 10u);
  EXPECT_EQ(interrupt.mode, fuchsia_hardware_platform_bus::ZirconInterruptMode::kEdgeHigh);
  EXPECT_EQ(interrupt.options, fuchsia_hardware_interrupt::InterruptOptions::kTimestampMono);

  zx_info_handle_basic_t info{};
  EXPECT_OK(client_interrupt.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr));
  const zx_koid_t expected_koid = info.koid;

  EXPECT_OK(
      interrupt.interrupt.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr));
  EXPECT_EQ(info.koid, expected_koid);
}

TEST_F(PlatformBusTest, InterruptControllerDisconnect) {
  constexpr std::string_view kControllerName = "fake-interrupt-controller";
  const fuchsia_hardware_platform_bus::Node kControllerNode{{
      .name{kControllerName},
      .interrupt_controller_id = 1,
  }};

  fdf::Arena arena{'PBUS'};
  fdf::WireUnownedResult add_result =
      pbus().buffer(arena)->NodeAdd(fidl::ToWire(arena, kControllerNode));
  ASSERT_TRUE(add_result.ok());
  EXPECT_TRUE(add_result->is_ok());

  zx::result registry_client_end =
      driver_test().Connect<fuchsia_hardware_interrupt::ControllerRegistryService::Registry>(
          kControllerName);
  ASSERT_TRUE(registry_client_end.is_ok());

  fidl::WireSyncClient<fuchsia_hardware_interrupt::ControllerRegistry> registry(
      std::move(registry_client_end.value()));

  auto [client_end1, server_end1] =
      fidl::Endpoints<fuchsia_hardware_interrupt::Controller>::Create();

  // Register first controller.
  {
    auto result = registry->RegisterController(std::move(client_end1));
    ASSERT_TRUE(result.ok());
    EXPECT_TRUE(result->is_ok());
  }

  auto [client_end2, server_end2] =
      fidl::Endpoints<fuchsia_hardware_interrupt::Controller>::Create();

  // Trying to register another one with same ID should fail.
  {
    auto result = registry->RegisterController(std::move(client_end2));
    ASSERT_TRUE(result.ok());
    ASSERT_TRUE(result->is_error());
    EXPECT_EQ(result->error_value(), ZX_ERR_ALREADY_BOUND);
  }

  // Now disconnect the first one.
  server_end1.reset();

  // Wait for the disconnect to propagate and register again.
  driver_test().runtime().RunUntil([&registry]() {
    auto [client_end, server_end] =
        fidl::Endpoints<fuchsia_hardware_interrupt::Controller>::Create();
    auto result = registry->RegisterController(std::move(client_end));
    return result.ok() && result->is_ok();
  });
}

TEST_F(PlatformBusTest, GetInterruptControllerId) {
  constexpr std::string_view kControllerName = "fake-interrupt-controller";
  constexpr uint32_t kControllerId = 42;
  const fuchsia_hardware_platform_bus::Node kControllerNode{{
      .name{kControllerName},
      .interrupt_controller_id = kControllerId,
  }};

  fdf::Arena arena{'PBUS'};
  fdf::WireUnownedResult add_result =
      pbus().buffer(arena)->NodeAdd(fidl::ToWire(arena, kControllerNode));
  ASSERT_TRUE(add_result.ok());
  EXPECT_TRUE(add_result->is_ok());

  zx::result registry_client_end =
      driver_test().Connect<fuchsia_hardware_interrupt::ControllerRegistryService::Registry>(
          kControllerName);
  ASSERT_TRUE(registry_client_end.is_ok());

  fidl::WireSyncClient<fuchsia_hardware_interrupt::ControllerRegistry> registry(
      std::move(registry_client_end.value()));

  fidl::WireResult result = registry->GetControllerId();
  ASSERT_TRUE(result.ok());
  ASSERT_TRUE(result->is_ok());
  EXPECT_EQ(result->value()->controller_id, kControllerId);
}

TEST(PlatformBusTest2, GetMmioIndex) {
  const std::vector<fuchsia_hardware_platform_bus::Mmio> mmios{
      {{
          .base = 1,
          .length = 2,
          .name = "first",
      }},
      {{
          .base = 3,
          .length = 4,
          .name = "second",
      }},
  };

  fuchsia_hardware_platform_bus::Node node = {};
  node.mmio() = mmios;

  {
    auto result = platform_bus::GetMmioIndex(node, "first");
    ASSERT_TRUE(result.has_value());
    ASSERT_EQ(result.value(), 0u);
  }
  {
    auto result = platform_bus::GetMmioIndex(node, "second");
    ASSERT_TRUE(result.has_value());
    ASSERT_EQ(result.value(), 1u);
  }
  {
    auto result = platform_bus::GetMmioIndex(node, "none");
    ASSERT_FALSE(result.has_value());
  }
}

TEST(PlatformBusTest2, GetMmioIndexNoMmios) {
  fuchsia_hardware_platform_bus::Node node = {};
  {
    auto result = platform_bus::GetMmioIndex(node, "none");
    ASSERT_FALSE(result.has_value());
  }
}

TEST_F(PlatformBusTest, BoardInfoRevision) {
  fdf::Arena arena('TEST');
  auto result = pbus().buffer(arena)->GetBoardInfo();
  ASSERT_TRUE(result.ok());
  ASSERT_TRUE(result->is_ok());
  EXPECT_EQ(result->value()->info.board_revision, static_cast<uint32_t>(BOARD_REVISION_TEST));
}

TEST_F(PlatformBusTest, AddCompositeNodeSpecForwardsProperties) {
  const fuchsia_hardware_platform_bus::Node kNode{{
      .name = "test-composite-pdev",
      .properties = std::vector<fuchsia_driver_framework::NodeProperty2>{
          fdf::MakeProperty2(bind_fuchsia::COMPATIBLE, "test,compat"),
      },
  }};
  const fuchsia_driver_framework::CompositeNodeSpec kSpec{{
      .name = "test-composite",
      .parents2 = std::vector<fuchsia_driver_framework::ParentSpec2>{},
  }};

  fdf::Arena arena{'PBUS'};
  fdf::WireUnownedResult result = pbus().buffer(arena)->AddCompositeNodeSpec(
      fidl::ToWire(arena, kNode), fidl::ToWire(arena, kSpec));
  ASSERT_OK(result.status());
  ASSERT_TRUE(result->is_ok());

  driver_test().RunInEnvironmentTypeContext([&](TestEnvironment& env) {
    const auto& specs = env.composite_node_manager().specs();
    ASSERT_EQ(specs.size(), 1u);
    ASSERT_TRUE(specs[0].parents2().has_value());
    ASSERT_EQ(specs[0].parents2()->size(), 1u);

    const auto& pdev_parent = specs[0].parents2()->at(0);
    EXPECT_THAT(
        pdev_parent.bind_rules(),
        ::testing::ElementsAre(fdf::MakeAcceptBindRule(bind_fuchsia::SERVICE,
                                                       "fuchsia.hardware.platform.device.Service"),
                               fdf::MakeAcceptBindRule(bind_fuchsia::NAME, "test-composite-pdev")));
    EXPECT_THAT(
        pdev_parent.properties(),
        ::testing::ElementsAre(
            fdf::MakeProperty2(bind_fuchsia::SERVICE, "fuchsia.hardware.platform.device.Service"),
            fdf::MakeProperty2(bind_fuchsia::COMPATIBLE, "test,compat")));
    for (const auto& prop : pdev_parent.properties()) {
      EXPECT_NE(prop.key(), bind_fuchsia::NAME);
    }
  });

  driver_test().RunInNodeContext([](fdf_testing::TestNode& root) {
    ASSERT_TRUE(root.children().contains("sys"));
    auto& sys_node = root.children().at("sys");
    ASSERT_TRUE(sys_node.children().contains("platform"));
    auto& platform_node = sys_node.children().at("platform");
    ASSERT_TRUE(platform_node.children().contains("test-composite-pdev"));
    const auto props = platform_node.children().at("test-composite-pdev").GetProperties();
    EXPECT_THAT(
        props,
        ::testing::IsSupersetOf({
            fdf::MakeProperty2(bind_fuchsia::NAME, "test-composite-pdev"),
            fdf::MakeProperty2(bind_fuchsia::SERVICE, "fuchsia.hardware.platform.device.Service"),
            fdf::MakeProperty2(bind_fuchsia::COMPATIBLE, "test,compat"),
        }));
  });
}

TEST_F(PlatformBusTest, AddCompositeNodeSpecSanitizesColonInName) {
  const fuchsia_hardware_platform_bus::Node kNode{{
      .name = "test:colon:name",
  }};
  const fuchsia_driver_framework::CompositeNodeSpec kSpec{{
      .name = "test-composite-colon",
      .parents2 = std::vector<fuchsia_driver_framework::ParentSpec2>{},
  }};

  fdf::Arena arena{'PBUS'};
  fdf::WireUnownedResult result = pbus().buffer(arena)->AddCompositeNodeSpec(
      fidl::ToWire(arena, kNode), fidl::ToWire(arena, kSpec));
  ASSERT_OK(result.status());
  ASSERT_TRUE(result->is_ok());

  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    const auto& specs = env.composite_node_manager().specs();
    ASSERT_EQ(specs.size(), 1u);
    ASSERT_TRUE(specs[0].parents2().has_value());
    ASSERT_EQ(specs[0].parents2()->size(), 1u);

    const auto& pdev_parent = specs[0].parents2()->at(0);
    EXPECT_THAT(
        pdev_parent.bind_rules(),
        ::testing::ElementsAre(fdf::MakeAcceptBindRule(bind_fuchsia::SERVICE,
                                                       "fuchsia.hardware.platform.device.Service"),
                               fdf::MakeAcceptBindRule(bind_fuchsia::NAME, "test_colon_name")));
    EXPECT_THAT(pdev_parent.properties(),
                ::testing::ElementsAre(fdf::MakeProperty2(
                    bind_fuchsia::SERVICE, "fuchsia.hardware.platform.device.Service")));
    for (const auto& prop : pdev_parent.properties()) {
      EXPECT_NE(prop.key(), bind_fuchsia::NAME);
    }
  });

  driver_test().RunInNodeContext([](fdf_testing::TestNode& root) {
    ASSERT_TRUE(root.children().contains("sys"));
    auto& sys_node = root.children().at("sys");
    ASSERT_TRUE(sys_node.children().contains("platform"));
    auto& platform_node = sys_node.children().at("platform");
    ASSERT_TRUE(platform_node.children().contains("test_colon_name"));
    const auto props = platform_node.children().at("test_colon_name").GetProperties();
    EXPECT_THAT(
        props,
        ::testing::IsSupersetOf({
            fdf::MakeProperty2(bind_fuchsia::NAME, "test_colon_name"),
            fdf::MakeProperty2(bind_fuchsia::SERVICE, "fuchsia.hardware.platform.device.Service"),
        }));
  });
}

TEST_F(PlatformBusTest, RejectsEmptyOrMissingNodeName) {
  fdf::Arena arena{'PBUS'};

  {
    const fuchsia_hardware_platform_bus::Node kEmptyNameNode{{.name = ""}};
    fdf::WireUnownedResult result =
        pbus().buffer(arena)->NodeAdd(fidl::ToWire(arena, kEmptyNameNode));
    ASSERT_OK(result.status());
    ASSERT_TRUE(result->is_error());
    EXPECT_EQ(result->error_value(), ZX_ERR_INVALID_ARGS);
  }

  {
    const fuchsia_hardware_platform_bus::Node kEmptyNameNode{{.name = ""}};
    const fuchsia_driver_framework::CompositeNodeSpec kSpec{{
        .name = "empty-name-composite",
        .parents2 = std::vector<fuchsia_driver_framework::ParentSpec2>{},
    }};
    fdf::WireUnownedResult result = pbus().buffer(arena)->AddCompositeNodeSpec(
        fidl::ToWire(arena, kEmptyNameNode), fidl::ToWire(arena, kSpec));
    ASSERT_OK(result.status());
    ASSERT_TRUE(result->is_error());
    EXPECT_EQ(result->error_value(), ZX_ERR_INVALID_ARGS);
  }

  {
    const fuchsia_hardware_platform_bus::Node kMissingNameNode{};
    const fuchsia_driver_framework::CompositeNodeSpec kSpec{{
        .name = "missing-name-composite",
        .parents2 = std::vector<fuchsia_driver_framework::ParentSpec2>{},
    }};
    fdf::WireUnownedResult result = pbus().buffer(arena)->AddCompositeNodeSpec(
        fidl::ToWire(arena, kMissingNameNode), fidl::ToWire(arena, kSpec));
    ASSERT_OK(result.status());
    ASSERT_TRUE(result->is_error());
    EXPECT_EQ(result->error_value(), ZX_ERR_INVALID_ARGS);
  }

  driver_test().RunInEnvironmentTypeContext(
      [](TestEnvironment& env) { EXPECT_TRUE(env.composite_node_manager().specs().empty()); });
}

class CapturingNode final : public fidl::Server<fuchsia_driver_framework::Node>,
                            public fidl::Server<fuchsia_driver_framework::NodeController> {
 public:
  void Bind(fidl::ServerEnd<fuchsia_driver_framework::Node> server_end) {
    node_bindings_.AddBinding(fdf::Dispatcher::GetCurrent()->async_dispatcher(),
                              std::move(server_end), this, fidl::kIgnoreBindingClosure);
  }

  void BindController(fidl::ServerEnd<fuchsia_driver_framework::NodeController> server_end) {
    controller_bindings_.AddBinding(fdf::Dispatcher::GetCurrent()->async_dispatcher(),
                                    std::move(server_end), this, fidl::kIgnoreBindingClosure);
  }

  void AddChild(AddChildRequest& request, AddChildCompleter::Sync& completer) override {
    std::string name = request.args().name().value_or("");
    auto [it, inserted] = children_.try_emplace(name, std::make_unique<CapturingNode>());
    if (!inserted) {
      completer.Reply(fit::error(fuchsia_driver_framework::NodeError::kNameAlreadyExists));
      return;
    }
    CapturingNode& child = *it->second;
    child.bus_info_ = request.args().bus_info();
    if (request.args().properties2().has_value()) {
      child.properties_ = *request.args().properties2();
    }
    if (request.args().offers2().has_value()) {
      child.offers_ = *request.args().offers2();
    }
    child.BindController(std::move(request.controller()));
    if (request.node().is_valid()) {
      child.Bind(std::move(request.node()));
    }
    completer.Reply(fit::ok());
  }

  void ProvideResource(ProvideResourceRequest& request,
                       ProvideResourceCompleter::Sync& completer) override {
    completer.Reply(fit::ok());
  }

  void Remove(RemoveCompleter::Sync& completer) override {}

  void RequestBind(RequestBindRequest& request, RequestBindCompleter::Sync& completer) override {
    completer.Reply(fit::ok());
  }

  void WaitForDriver(WaitForDriverCompleter::Sync& completer) override {
    completer.Reply(
        fit::ok(fuchsia_driver_framework::DriverResult::WithMatchError(ZX_ERR_NOT_FOUND)));
  }

  void handle_unknown_method(fidl::UnknownMethodMetadata<fuchsia_driver_framework::Node> metadata,
                             fidl::UnknownMethodCompleter::Sync& completer) override {}

  void handle_unknown_method(
      fidl::UnknownMethodMetadata<fuchsia_driver_framework::NodeController> metadata,
      fidl::UnknownMethodCompleter::Sync& completer) override {}

  const std::unordered_map<std::string, std::unique_ptr<CapturingNode>>& children() const {
    return children_;
  }
  const std::optional<fuchsia_driver_framework::BusInfo>& bus_info() const { return bus_info_; }
  const std::vector<fuchsia_driver_framework::NodeProperty2>& properties() const {
    return properties_;
  }
  const std::vector<fuchsia_driver_framework::Offer>& offers() const { return offers_; }

 private:
  fidl::ServerBindingGroup<fuchsia_driver_framework::Node> node_bindings_;
  fidl::ServerBindingGroup<fuchsia_driver_framework::NodeController> controller_bindings_;
  std::optional<fuchsia_driver_framework::BusInfo> bus_info_;
  std::vector<fuchsia_driver_framework::NodeProperty2> properties_;
  std::vector<fuchsia_driver_framework::Offer> offers_;
  std::unordered_map<std::string, std::unique_ptr<CapturingNode>> children_;
};

TEST(PlatformBusBusTypeTest, BusTypeSelection) {
  fdf_testing::BackgroundDriverTest<TestConfig> driver_test;
  fdf::UnownedSynchronizedDispatcher node_dispatcher =
      driver_test.runtime().StartBackgroundDispatcher();
  async_patterns::TestDispatcherBound<CapturingNode> root_node(node_dispatcher->async_dispatcher(),
                                                               std::in_place);

  ASSERT_OK(driver_test.StartDriverWithCustomStartArgs([&](fdf::DriverStartArgs& args) {
    platform_bus_config::Config config;
    args.config(config.ToVmo());

    auto [client_end, server_end] = fidl::Endpoints<fuchsia_driver_framework::Node>::Create();
    root_node.SyncCall(&CapturingNode::Bind, std::move(server_end));
    args.node(std::move(client_end));
  }));

  zx::result pbus_client =
      driver_test.Connect<fuchsia_hardware_platform_bus::Service::PlatformBus>("pt");
  ASSERT_OK(pbus_client);
  fdf::WireSyncClient<fuchsia_hardware_platform_bus::PlatformBus> pbus(
      std::move(pbus_client.value()));

  fdf::Arena arena{'PBUS'};

  const std::array<fuchsia_hardware_platform_bus::Node, 3> kNodes = {{
      fuchsia_hardware_platform_bus::Node{{
          .name = "platform-default",
      }},
      fuchsia_hardware_platform_bus::Node{{
          .name = "explicit-devicetree",
          .bus_type = fuchsia_driver_framework::BusType::kDeviceTree,
      }},
      fuchsia_hardware_platform_bus::Node{{
          .name = "explicit-platform",
          .bus_type = fuchsia_driver_framework::BusType::kPlatform,
      }},
  }};

  for (const auto& node : kNodes) {
    fdf::WireUnownedResult result = pbus.buffer(arena)->NodeAdd(fidl::ToWire(arena, node));
    ASSERT_OK(result.status());
    ASSERT_TRUE(result->is_ok());
  }

  root_node.SyncCall([](CapturingNode* root) {
    ASSERT_TRUE(root->children().contains("sys"));
    const auto& sys = *root->children().at("sys");
    ASSERT_TRUE(sys.children().contains("platform"));
    const auto& platform = *sys.children().at("platform");

    auto check = [&](const std::string& name, fuchsia_driver_framework::BusType expected_bus) {
      SCOPED_TRACE(name);
      ASSERT_TRUE(platform.children().contains(name));
      const auto& child = *platform.children().at(name);
      ASSERT_TRUE(child.bus_info().has_value());
      EXPECT_EQ(child.bus_info()->bus(), expected_bus);
      EXPECT_THAT(child.properties(),
                  ::testing::Contains(fdf::MakeProperty2(bind_fuchsia::NAME, name)));
    };

    check("platform-default", fuchsia_driver_framework::BusType::kPlatform);
    check("explicit-devicetree", fuchsia_driver_framework::BusType::kDeviceTree);
    check("explicit-platform", fuchsia_driver_framework::BusType::kPlatform);
  });

  ASSERT_OK(driver_test.StopDriver());
  driver_test.ShutdownAndDestroyDriver();
}

TEST_F(PlatformBusTest, IrqsDoNotCreateInterruptFragmentNodes) {
  constexpr std::string_view kDeviceName = "test-irq-device";
  const fuchsia_hardware_platform_bus::Node kDeviceNode{{
      .name{kDeviceName},
      .irq = std::vector<fuchsia_hardware_platform_bus::Irq>{
          {{
              .irq = fuchsia_hardware_platform_bus::IrqSpec::WithIrq(42),
              .mode = fuchsia_hardware_platform_bus::ZirconInterruptMode::kEdgeHigh,
          }},
          {{
              .irq = fuchsia_hardware_platform_bus::IrqSpec::WithIrq(43),
              .mode = fuchsia_hardware_platform_bus::ZirconInterruptMode::kLevelHigh,
          }},
      },
  }};

  fdf::Arena arena{'PBUS'};
  fdf::WireUnownedResult result = pbus().buffer(arena)->NodeAdd(fidl::ToWire(arena, kDeviceNode));
  ASSERT_OK(result.status());
  ASSERT_TRUE(result->is_ok());

  driver_test().RunInNodeContext([&](fdf_testing::TestNode& root) {
    ASSERT_TRUE(root.children().contains("sys"));
    auto& sys_node = root.children().at("sys");
    ASSERT_TRUE(sys_node.children().contains("platform"));
    auto& platform_node = sys_node.children().at("platform");
    EXPECT_THAT(platform_node.children(),
                ::testing::UnorderedElementsAre(::testing::Key("pt"),
                                                ::testing::Key(std::string(kDeviceName))));
  });

  zx::result device_client_end =
      driver_test().Connect<fuchsia_hardware_platform_device::Service::Device>(kDeviceName);
  ASSERT_OK(device_client_end);
  fidl::WireSyncClient<fuchsia_hardware_platform_device::Device> device(
      std::move(device_client_end.value()));

  fidl::WireResult info_result = device->GetNodeDeviceInfo();
  ASSERT_OK(info_result.status());
  ASSERT_TRUE(info_result->is_ok());
  ASSERT_TRUE(info_result->value()->has_irq_count());
  EXPECT_EQ(info_result->value()->irq_count(), 2u);
}

class PlatformBusCompatOfferTest : public ::testing::Test {
 public:
  void SetUp() override {
    fdf::UnownedSynchronizedDispatcher node_dispatcher =
        driver_test_.runtime().StartBackgroundDispatcher();
    root_node_.emplace(node_dispatcher->async_dispatcher(), std::in_place);

    ASSERT_OK(driver_test_.StartDriverWithCustomStartArgs([&](fdf::DriverStartArgs& args) {
      platform_bus_config::Config config;
      args.config(config.ToVmo());

      auto [client_end, server_end] = fidl::Endpoints<fuchsia_driver_framework::Node>::Create();
      root_node_->SyncCall(&CapturingNode::Bind, std::move(server_end));
      args.node(std::move(client_end));
    }));

    zx::result pbus_client =
        driver_test_.Connect<fuchsia_hardware_platform_bus::Service::PlatformBus>("pt");
    ASSERT_OK(pbus_client);
    pbus_.Bind(std::move(pbus_client.value()));
  }

  void TearDown() override {
    ASSERT_OK(driver_test_.StopDriver());
    driver_test_.ShutdownAndDestroyDriver();
    root_node_.reset();
  }

 protected:
  fdf_testing::BackgroundDriverTest<TestConfig>& driver_test() { return driver_test_; }
  fdf::WireSyncClient<fuchsia_hardware_platform_bus::PlatformBus>& pbus() { return pbus_; }
  async_patterns::TestDispatcherBound<CapturingNode>& root_node() { return *root_node_; }

 private:
  fdf_testing::BackgroundDriverTest<TestConfig> driver_test_;
  std::optional<async_patterns::TestDispatcherBound<CapturingNode>> root_node_;
  fdf::WireSyncClient<fuchsia_hardware_platform_bus::PlatformBus> pbus_;
};

TEST_F(PlatformBusCompatOfferTest, StringMetadataOnlyDoesNotOfferCompatService) {
  constexpr std::string_view kStringMetadataDevice = "string-metadata-device";
  constexpr std::string_view kMetadataId = "fuchsia.test.FidlMetadata";
  const std::vector<uint8_t> kMetadataData = {1, 2, 3, 4};

  const fuchsia_hardware_platform_bus::Node kStringMetadataNode{{
      .name{kStringMetadataDevice},
      .metadata = std::vector<fuchsia_hardware_platform_bus::Metadata>{
          {{
              .id{kMetadataId},
              .data = kMetadataData,
          }},
      },
  }};

  constexpr std::string_view kMissingBootMetadataDevice = "missing-boot-metadata-device";
  const fuchsia_hardware_platform_bus::Node kMissingBootMetadataNode{{
      .name{kMissingBootMetadataDevice},
      .boot_metadata = std::vector<fuchsia_hardware_platform_bus::BootMetadata>{
          {{
              .zbi_type = ZBI_TYPE_SERIAL_NUMBER,
              .zbi_extra = 0,
          }},
      },
  }};

  fdf::Arena arena{'PBUS'};
  {
    fdf::WireUnownedResult result =
        pbus().buffer(arena)->NodeAdd(fidl::ToWire(arena, kStringMetadataNode));
    ASSERT_OK(result.status());
    ASSERT_TRUE(result->is_ok());
  }
  {
    fdf::WireUnownedResult result =
        pbus().buffer(arena)->NodeAdd(fidl::ToWire(arena, kMissingBootMetadataNode));
    ASSERT_OK(result.status());
    ASSERT_TRUE(result->is_ok());
  }

  root_node().SyncCall([&](CapturingNode* root) {
    ASSERT_TRUE(root->children().contains("sys"));
    const auto& sys = *root->children().at("sys");
    ASSERT_TRUE(sys.children().contains("platform"));
    const auto& platform = *sys.children().at("platform");

    {
      ASSERT_TRUE(platform.children().contains(std::string(kStringMetadataDevice)));
      const auto& child = *platform.children().at(std::string(kStringMetadataDevice));
      EXPECT_THAT(child.offers(),
                  ::testing::Contains(fdf::MakeOffer2<fuchsia_hardware_platform_device::Service>(
                      kStringMetadataDevice)));
      EXPECT_THAT(child.offers(),
                  ::testing::Not(::testing::Contains(
                      fdf::MakeOffer2<fuchsia_driver_compat::Service>(kStringMetadataDevice))));
    }
    {
      ASSERT_TRUE(platform.children().contains(std::string(kMissingBootMetadataDevice)));
      const auto& child = *platform.children().at(std::string(kMissingBootMetadataDevice));
      EXPECT_THAT(
          child.offers(),
          ::testing::Not(::testing::Contains(
              fdf::MakeOffer2<fuchsia_driver_compat::Service>(kMissingBootMetadataDevice))));
    }
  });

  // Verify the string-keyed metadata is still served over fuchsia.hardware.platform.device/Device.
  zx::result device_client_end =
      driver_test().Connect<fuchsia_hardware_platform_device::Service::Device>(
          kStringMetadataDevice);
  ASSERT_OK(device_client_end);
  fidl::WireSyncClient<fuchsia_hardware_platform_device::Device> device(
      std::move(device_client_end.value()));

  fidl::WireResult metadata_result =
      device->GetMetadata(fidl::StringView::FromExternal(kMetadataId));
  ASSERT_OK(metadata_result.status());
  ASSERT_TRUE(metadata_result->is_ok());
  EXPECT_THAT(metadata_result->value()->metadata.get(), ::testing::ElementsAreArray(kMetadataData));
}

TEST_F(PlatformBusCompatOfferTest, NumericAndBootMetadataOfferCompatService) {
  zbi_partition_map_t boot_item_partition_map{
      .block_count = 0,
      .block_size = 0,
      .partition_count = 0,
      .reserved = 0,
  };
  driver_test().RunInEnvironmentTypeContext(
      [&](TestEnvironment& env) { env.boot_items().SetPartitionMap(boot_item_partition_map, {}); });

  constexpr std::string_view kNumericMetadataDevice = "numeric-metadata-device";
  constexpr uint32_t kNumericMetadataType = 1234;
  const std::vector<uint8_t> kNumericData = {5, 6, 7};
  const fuchsia_hardware_platform_bus::Node kNumericMetadataNode{{
      .name{kNumericMetadataDevice},
      .metadata = std::vector<fuchsia_hardware_platform_bus::Metadata>{
          {{
              .id = std::to_string(kNumericMetadataType),
              .data = kNumericData,
          }},
      },
  }};

  constexpr std::string_view kBootMetadataDevice = "boot-metadata-device";
  const fuchsia_hardware_platform_bus::Node kBootMetadataNode{{
      .name{kBootMetadataDevice},
      .boot_metadata = std::vector<fuchsia_hardware_platform_bus::BootMetadata>{
          {{
              .zbi_type = ZBI_TYPE_DRV_PARTITION_MAP,
              .zbi_extra = 0,
          }},
      },
  }};

  fdf::Arena arena{'PBUS'};
  {
    fdf::WireUnownedResult result =
        pbus().buffer(arena)->NodeAdd(fidl::ToWire(arena, kNumericMetadataNode));
    ASSERT_OK(result.status());
    ASSERT_TRUE(result->is_ok());
  }
  {
    fdf::WireUnownedResult result =
        pbus().buffer(arena)->NodeAdd(fidl::ToWire(arena, kBootMetadataNode));
    ASSERT_OK(result.status());
    ASSERT_TRUE(result->is_ok());
  }

  root_node().SyncCall([&](CapturingNode* root) {
    ASSERT_TRUE(root->children().contains("sys"));
    const auto& sys = *root->children().at("sys");
    ASSERT_TRUE(sys.children().contains("platform"));
    const auto& platform = *sys.children().at("platform");

    {
      ASSERT_TRUE(platform.children().contains(std::string(kNumericMetadataDevice)));
      const auto& child = *platform.children().at(std::string(kNumericMetadataDevice));
      EXPECT_THAT(child.offers(),
                  ::testing::Contains(
                      fdf::MakeOffer2<fuchsia_driver_compat::Service>(kNumericMetadataDevice)));
    }
    {
      ASSERT_TRUE(platform.children().contains(std::string(kBootMetadataDevice)));
      const auto& child = *platform.children().at(std::string(kBootMetadataDevice));
      EXPECT_THAT(child.offers(),
                  ::testing::Contains(
                      fdf::MakeOffer2<fuchsia_driver_compat::Service>(kBootMetadataDevice)));
    }
  });

  // Verify numeric metadata is served via fuchsia.driver.compat/Device.
  {
    zx::result compat_client_end =
        driver_test().Connect<fuchsia_driver_compat::Service::Device>(kNumericMetadataDevice);
    ASSERT_OK(compat_client_end);
    fidl::WireSyncClient<fuchsia_driver_compat::Device> compat(
        std::move(compat_client_end.value()));

    fidl::WireResult metadata_result = compat->GetMetadata();
    ASSERT_OK(metadata_result.status());
    ASSERT_TRUE(metadata_result->is_ok());
    const auto& items = metadata_result->value()->metadata;
    ASSERT_EQ(items.size(), 1u);
    EXPECT_EQ(items[0].type, kNumericMetadataType);

    size_t size = 0;
    ASSERT_OK(items[0].data.get_property(ZX_PROP_VMO_CONTENT_SIZE, &size, sizeof(size)));
    ASSERT_EQ(size, kNumericData.size());
    std::vector<uint8_t> actual(size);
    ASSERT_OK(items[0].data.read(actual.data(), 0, actual.size()));
    EXPECT_THAT(actual, ::testing::ElementsAreArray(kNumericData));
  }

  // Verify found boot metadata is served via fuchsia.driver.compat/Device.
  {
    zx::result compat_client_end =
        driver_test().Connect<fuchsia_driver_compat::Service::Device>(kBootMetadataDevice);
    ASSERT_OK(compat_client_end);
    fidl::WireSyncClient<fuchsia_driver_compat::Device> compat(
        std::move(compat_client_end.value()));

    fidl::WireResult metadata_result = compat->GetMetadata();
    ASSERT_OK(metadata_result.status());
    ASSERT_TRUE(metadata_result->is_ok());
    const auto& items = metadata_result->value()->metadata;
    ASSERT_EQ(items.size(), 1u);
    EXPECT_EQ(items[0].type, static_cast<uint32_t>(ZBI_TYPE_DRV_PARTITION_MAP));
  }
}

TEST(PlatformBusSoftwareDevicesTest, SoftwareDeviceNamesEmitCompatible) {
  fdf_testing::BackgroundDriverTest<TestConfig> driver_test;
  ASSERT_OK(driver_test.StartDriverWithCustomStartArgs([](fdf::DriverStartArgs& args) {
    platform_bus_config::Config config;
    config.software_device_names() = {
        "virtual-audio",
        "virtual-audio-legacy",
        "pci",
    };
    args.config(config.ToVmo());
  }));

  driver_test.RunInNodeContext([](fdf_testing::TestNode& root) {
    ASSERT_TRUE(root.children().contains("sys"));
    auto& sys_node = root.children().at("sys");
    ASSERT_TRUE(sys_node.children().contains("platform"));
    auto& platform_node = sys_node.children().at("platform");

    ASSERT_TRUE(platform_node.children().contains("virtual-audio"));
    EXPECT_THAT(
        platform_node.children().at("virtual-audio").GetProperties(),
        ::testing::Contains(fdf::MakeProperty2(bind_fuchsia::COMPATIBLE, "fuchsia,virtual-audio")));

    ASSERT_TRUE(platform_node.children().contains("virtual-audio-legacy"));
    EXPECT_THAT(platform_node.children().at("virtual-audio-legacy").GetProperties(),
                ::testing::Contains(
                    fdf::MakeProperty2(bind_fuchsia::COMPATIBLE, "fuchsia,virtual-audio-legacy")));

    ASSERT_TRUE(platform_node.children().contains("pci"));
    EXPECT_THAT(platform_node.children().at("pci").GetProperties(),
                ::testing::Contains(fdf::MakeProperty2(bind_fuchsia::COMPATIBLE, "fuchsia,pci")));
  });

  ASSERT_OK(driver_test.StopDriver());
}

TEST(PlatformBusSoftwareDevicesTest, EmptySoftwareDeviceNameFailsStart) {
  fdf_testing::BackgroundDriverTest<TestConfig> driver_test;
  EXPECT_STATUS(driver_test.StartDriverWithCustomStartArgs([](fdf::DriverStartArgs& args) {
    platform_bus_config::Config config;
    config.software_device_names() = {""};
    args.config(config.ToVmo());
  }),
                ZX_ERR_INVALID_ARGS);
}

TEST_F(PlatformBusTest, BoardNodeEmitsCompatible) {
  driver_test().RunInNodeContext([](fdf_testing::TestNode& root) {
    ASSERT_TRUE(root.children().contains("sys"));
    auto& sys_node = root.children().at("sys");
    ASSERT_TRUE(sys_node.children().contains("platform"));
    auto& platform_node = sys_node.children().at("platform");
    ASSERT_TRUE(platform_node.children().contains("pt"));
    const auto props = platform_node.children().at("pt").GetProperties();
    EXPECT_THAT(props, ::testing::Contains(
                           fdf::MakeProperty2(bind_fuchsia::COMPATIBLE, "fuchsia,pbus-unit-test")));
  });
}

TEST(PlatformBusBoardNodeTest, BoardCompatibleStringDerivation) {
  struct TestCase {
    uint32_t vid;
    uint32_t pid;
    const char* board_name;
    const char* expected_compat;
  };
  constexpr TestCase kTestCases[] = {
      {PDEV_VID_GOOGLE, PDEV_PID_ASTRO, "astro", "google,astro"},
      {PDEV_VID_KHADAS, PDEV_PID_VIM3, "vim3", "khadas,vim3"},
      {PDEV_VID_QEMU, PDEV_PID_QEMU, "qemu-arm64", "qemu,arm64"},
      {PDEV_VID_QEMU, PDEV_PID_QEMU, "qemu-riscv64", "qemu,riscv64"},
      {PDEV_VID_96BOARDS, 0, "crosvm", "google,crosvm"},
      {PDEV_VID_96BOARDS, 0, "hikey", "96boards,hikey"},
      {PDEV_VID_INTEL, PDEV_PID_X86, "x64", "fuchsia,x64"},
      {PDEV_VID_INTEL, PDEV_PID_X86, "nuc", "intel,nuc"},
      {PDEV_VID_TEST, PDEV_PID_PBUS_TEST, "driver-integration-test",
       "fuchsia,driver-integration-test"},
      {PDEV_VID_GOOGLE, PDEV_PID_ASTRO, "custom,board", "custom,board"},
  };

  for (const auto& tc : kTestCases) {
    SCOPED_TRACE(tc.expected_compat);
    zbi_platform_id_t plat_id = {};
    plat_id.vid = tc.vid;
    plat_id.pid = tc.pid;
    strncpy(plat_id.board_name, tc.board_name, sizeof(plat_id.board_name) - 1);

    fdf_testing::BackgroundDriverTest<TestConfig> driver_test;
    driver_test.RunInEnvironmentTypeContext(
        [plat_id](TestEnvironment& env) { env.boot_items().SetPlatformId(plat_id); });
    ASSERT_OK(driver_test.StartDriverWithCustomStartArgs([](fdf::DriverStartArgs& args) {
      platform_bus_config::Config config;
      args.config(config.ToVmo());
    }));

    driver_test.RunInNodeContext([&](fdf_testing::TestNode& root) {
      ASSERT_TRUE(root.children().contains("sys"));
      auto& sys_node = root.children().at("sys");
      ASSERT_TRUE(sys_node.children().contains("platform"));
      auto& platform_node = sys_node.children().at("platform");
      ASSERT_TRUE(platform_node.children().contains("pt"));
      EXPECT_THAT(
          platform_node.children().at("pt").GetProperties(),
          ::testing::Contains(fdf::MakeProperty2(bind_fuchsia::COMPATIBLE, tc.expected_compat)));
    });

    ASSERT_OK(driver_test.StopDriver());
  }
}

#if __x86_64__
TEST(PlatformBusBoardNodeTest, MissingPlatformIdEmitsX64Compatible) {
  fdf_testing::BackgroundDriverTest<TestConfig> driver_test;
  driver_test.RunInEnvironmentTypeContext(
      [](TestEnvironment& env) { env.boot_items().SetPlatformId(std::nullopt); });
  ASSERT_OK(driver_test.StartDriverWithCustomStartArgs([](fdf::DriverStartArgs& args) {
    platform_bus_config::Config config;
    args.config(config.ToVmo());
  }));

  driver_test.RunInNodeContext([](fdf_testing::TestNode& root) {
    ASSERT_TRUE(root.children().contains("sys"));
    auto& sys_node = root.children().at("sys");
    ASSERT_TRUE(sys_node.children().contains("platform"));
    auto& platform_node = sys_node.children().at("platform");
    ASSERT_TRUE(platform_node.children().contains("pt"));
    const auto props = platform_node.children().at("pt").GetProperties();
    EXPECT_THAT(props,
                ::testing::Contains(fdf::MakeProperty2(bind_fuchsia::COMPATIBLE, "fuchsia,x64")));
  });

  zx::result pbus_client =
      driver_test.Connect<fuchsia_hardware_platform_bus::Service::PlatformBus>("pt");
  ASSERT_OK(pbus_client);
  fdf::WireSyncClient<fuchsia_hardware_platform_bus::PlatformBus> pbus(
      std::move(pbus_client.value()));
  fdf::Arena arena('TEST');
  auto info = pbus.buffer(arena)->GetBoardInfo();
  ASSERT_TRUE(info.ok());
  ASSERT_TRUE(info->is_ok());
  EXPECT_TRUE(info->value()->info.board_name.empty());

  ASSERT_OK(driver_test.StopDriver());
}

TEST(PlatformBusBoardNodeTest, EmptyBoardNameEmitsX64Compatible) {
  zbi_platform_id_t plat_id = {};
  plat_id.vid = PDEV_VID_INTEL;
  plat_id.pid = PDEV_PID_X86;

  fdf_testing::BackgroundDriverTest<TestConfig> driver_test;
  driver_test.RunInEnvironmentTypeContext(
      [plat_id](TestEnvironment& env) { env.boot_items().SetPlatformId(plat_id); });
  ASSERT_OK(driver_test.StartDriverWithCustomStartArgs([](fdf::DriverStartArgs& args) {
    platform_bus_config::Config config;
    args.config(config.ToVmo());
  }));

  driver_test.RunInNodeContext([](fdf_testing::TestNode& root) {
    ASSERT_TRUE(root.children().contains("sys"));
    auto& sys_node = root.children().at("sys");
    ASSERT_TRUE(sys_node.children().contains("platform"));
    auto& platform_node = sys_node.children().at("platform");
    ASSERT_TRUE(platform_node.children().contains("pt"));
    EXPECT_THAT(platform_node.children().at("pt").GetProperties(),
                ::testing::Contains(fdf::MakeProperty2(bind_fuchsia::COMPATIBLE, "fuchsia,x64")));
  });

  zx::result pbus_client =
      driver_test.Connect<fuchsia_hardware_platform_bus::Service::PlatformBus>("pt");
  ASSERT_OK(pbus_client);
  fdf::WireSyncClient<fuchsia_hardware_platform_bus::PlatformBus> pbus(
      std::move(pbus_client.value()));
  fdf::Arena arena('TEST');
  auto info = pbus.buffer(arena)->GetBoardInfo();
  ASSERT_TRUE(info.ok());
  ASSERT_TRUE(info->is_ok());
  EXPECT_TRUE(info->value()->info.board_name.empty());

  ASSERT_OK(driver_test.StopDriver());
}
#endif

TEST(PlatformBusTest2, GetIommuIndex) {
  const std::vector<fuchsia_hardware_platform_bus::NodeIommu> iommus{
      {{
          .iommu_id = 1,
          .name = "dpu-smmu",
      }},
      {{
          .iommu_id = 2,
      }},
      {{
          .iommu_id = 3,
          .name = "gpu-smmu",
      }},
  };

  fuchsia_hardware_platform_bus::Node node = {};
  node.iommu() = iommus;

  {
    auto result = platform_bus::GetIommuIndex(node, "dpu-smmu");
    ASSERT_TRUE(result.has_value());
    EXPECT_EQ(result.value(), 0u);
  }
  {
    auto result = platform_bus::GetIommuIndex(node, "gpu-smmu");
    ASSERT_TRUE(result.has_value());
    EXPECT_EQ(result.value(), 2u);
  }
  {
    auto result = platform_bus::GetIommuIndex(node, "missing");
    EXPECT_FALSE(result.has_value());
  }
}

TEST(PlatformBusTest2, GetIommuIndexNoIommus) {
  fuchsia_hardware_platform_bus::Node node = {};
  EXPECT_FALSE(platform_bus::GetIommuIndex(node, "none").has_value());
}

TEST_F(PlatformBusTest, NodeAddInvalidIommuRejected) {
  const fuchsia_hardware_platform_bus::Node kNode{{
      .name = "invalid-iommu-device",
      .iommu = std::vector<fuchsia_hardware_platform_bus::NodeIommu>{
          {{.name = "missing-id"}},
      },
  }};

  fdf::Arena arena{'PBUS'};
  fdf::WireUnownedResult result = pbus().buffer(arena)->NodeAdd(fidl::ToWire(arena, kNode));
  ASSERT_TRUE(result.ok());
  ASSERT_TRUE(result->is_error());
  EXPECT_EQ(result->error_value(), ZX_ERR_INVALID_ARGS);
}

TEST_F(PlatformBusTest, GetIommuByIdAndNameErrors) {
  constexpr std::string_view kDeviceName = "iommu-error-test-device";
  const fuchsia_hardware_platform_bus::Node kNode{{
      .name{kDeviceName},
      .iommu = std::vector<fuchsia_hardware_platform_bus::NodeIommu>{
          {{.iommu_id = 7, .name = "dpu-smmu"}},
          {{.iommu_id = 8}},
      },
  }};

  fdf::Arena arena{'PBUS'};
  fdf::WireUnownedResult add_result = pbus().buffer(arena)->NodeAdd(fidl::ToWire(arena, kNode));
  ASSERT_TRUE(add_result.ok());
  ASSERT_TRUE(add_result->is_ok());

  zx::result device_client_end =
      driver_test().Connect<fuchsia_hardware_platform_device::Service::Device>(kDeviceName);
  ASSERT_OK(device_client_end);
  fidl::WireSyncClient<fuchsia_hardware_platform_device::Device> device(
      std::move(device_client_end.value()));

  {
    auto result = device->GetIommuById(2);
    ASSERT_TRUE(result.ok());
    ASSERT_TRUE(result->is_error());
    EXPECT_EQ(result->error_value(), ZX_ERR_OUT_OF_RANGE);
  }
  {
    auto result = device->GetIommuByName("");
    ASSERT_TRUE(result.ok());
    ASSERT_TRUE(result->is_error());
    EXPECT_EQ(result->error_value(), ZX_ERR_INVALID_ARGS);
  }
  {
    auto result = device->GetIommuByName("nonexistent");
    ASSERT_TRUE(result.ok());
    ASSERT_TRUE(result->is_error());
    EXPECT_EQ(result->error_value(), ZX_ERR_NOT_FOUND);
  }
  {
    // Valid node index / name, but IOMMU ID 7 is not registered in PlatformBus.
    auto result = device->GetIommuById(0);
    ASSERT_TRUE(result.ok());
    ASSERT_TRUE(result->is_error());
    EXPECT_EQ(result->error_value(), ZX_ERR_NOT_FOUND);
  }
  {
    auto result = device->GetIommuByName("dpu-smmu");
    ASSERT_TRUE(result.ok());
    ASSERT_TRUE(result->is_error());
    EXPECT_EQ(result->error_value(), ZX_ERR_NOT_FOUND);
  }
}

TEST_F(PlatformBusTest, GetIommuPowerOnlyRights) {
  constexpr std::string_view kDeviceName = "iommu-rights-test-device";
  const fuchsia_hardware_platform_bus::Node kNode{{
      .name{kDeviceName},
      .iommu = std::vector<fuchsia_hardware_platform_bus::NodeIommu>{
          {{.iommu_id = 42, .name = "dpu-smmu"}},
      },
  }};

  fdf::Arena arena{'PBUS'};
  fdf::WireUnownedResult add_result = pbus().buffer(arena)->NodeAdd(fidl::ToWire(arena, kNode));
  ASSERT_TRUE(add_result.ok());
  ASSERT_TRUE(add_result->is_ok());

  // Unit tests run without fuchsia.kernel.IommuResource; inject a kernel handle that has
  // ZX_RIGHT_DUPLICATE | ZX_RIGHT_TRANSFER | ZX_RIGHT_INSPECT | ZX_RIGHT_WRITE (plus extra
  // rights) so we can verify PlatformBus::GetIommu strips all rights except the power-only set.
  zx::vmo backing_handle;
  ASSERT_OK(zx::vmo::create(zx_system_get_page_size(), 0, &backing_handle));
  zx::iommu injected_handle(backing_handle.release());

  driver_test().RunInDriverContext([&](platform_bus::PlatformBus& driver) {
    driver.SetIommuForTesting(42, std::move(injected_handle));

    const platform_bus::PlatformDevice* dev = driver.GetDeviceForTesting(kDeviceName);
    ASSERT_NE(dev, nullptr);

    zx::result<zx::iommu> iommu = dev->GetIommu(0);
    ASSERT_OK(iommu);
    ASSERT_TRUE(iommu->is_valid());

    zx_info_handle_basic_t info{};
    ASSERT_OK(iommu->get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr));
    constexpr zx_rights_t kExpectedRights = ZX_RIGHT_TRANSFER | ZX_RIGHT_INSPECT | ZX_RIGHT_WRITE;
    EXPECT_EQ(info.rights, kExpectedRights);
    EXPECT_NE(info.rights & ZX_RIGHT_WRITE, 0u);
    EXPECT_EQ(info.rights & ZX_RIGHT_OP_CHILDREN, 0u);
    EXPECT_EQ(info.rights & ZX_RIGHT_DUPLICATE, 0u);

    EXPECT_EQ(dev->GetIommu(1).status_value(), ZX_ERR_OUT_OF_RANGE);
    EXPECT_EQ(driver.GetIommu(99).status_value(), ZX_ERR_NOT_FOUND);
  });
}

}  // namespace

__EXPORT
zx_status_t zx_bti_create(zx_handle_t handle, uint32_t options, uint64_t bti_id, zx_handle_t* out) {
  return fake_bti_create(out);
}
