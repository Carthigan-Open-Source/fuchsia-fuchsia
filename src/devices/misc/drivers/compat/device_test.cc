// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/misc/drivers/compat/device.h"

#include <fidl/fuchsia.component.runner/cpp/wire_types.h>
#include <fidl/fuchsia.device/cpp/markers.h>
#include <fidl/fuchsia.driver.framework/cpp/wire_test_base.h>
#include <fidl/test.placeholders/cpp/wire.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/ddk/metadata.h>
#include <lib/driver/compat/cpp/symbols.h>
#include <lib/driver/testing/cpp/driver_runtime.h>
#include <lib/driver/testing/cpp/internal/test_environment.h>
#include <lib/driver/testing/cpp/test_node.h>
#include <lib/fidl/cpp/wire/connect_service.h>
#include <lib/fidl/cpp/wire/transaction.h>
#include <lib/svc/dir.h>
#include <lib/sync/cpp/completion.h>
#include <lib/zx/vmo.h>
#include <zircon/rights.h>

#include <bind/fuchsia/cpp/bind.h>
#include <ddktl/device.h>
#include <gtest/gtest.h>

#include "lib/ddk/binding_priv.h"
#include "lib/ddk/device.h"
#include "lib/ddk/driver.h"

namespace fdf {
using namespace fuchsia_driver_framework;
}
namespace fio = fuchsia_io;
namespace frunner = fuchsia_component_runner;

namespace {

class DeviceTest : public ::testing::Test {
 public:
  static async_dispatcher_t* dispatcher() {
    return fdf::Dispatcher::GetCurrent()->async_dispatcher();
  }

  DeviceTest() : loop_(&kAsyncLoopConfigNoAttachToCurrentThread) {}
  ~DeviceTest() {
    if (svc_dir_) {
      svc_directory_destroy(svc_dir_);
    }
  }

  void SetUp() override {
    auto svc = fidl::CreateEndpoints<fio::Directory>();
    ASSERT_EQ(ZX_OK, svc.status_value());
    auto ns = CreateNamespace(std::move(svc->client));
    ASSERT_EQ(ZX_OK, ns.status_value());

    ASSERT_EQ(svc_directory_create(&svc_dir_), ZX_OK);

    constexpr std::string_view log_sink_name(
        fidl::DiscoverableProtocolName<fuchsia_logger::LogSink>);
    ASSERT_EQ(
        svc_directory_add_service(
            svc_dir_, nullptr, 0, log_sink_name.data(), log_sink_name.size(), nullptr,
            +[](void* context, const char* service_name, zx_handle_t service_request) {
              ZX_ASSERT(component::Connect<fuchsia_logger::LogSink>(
                            fidl::ServerEnd<fuchsia_logger::LogSink>(zx::channel(service_request)))
                            .is_ok());
            }),
        ZX_OK);

    loop_.StartThread();

    ASSERT_EQ(
        svc_directory_serve(svc_dir_, loop_.dispatcher(), svc->server.TakeChannel().release()),
        ZX_OK);

    auto logger = fdf::Logger::Create2(*ns, dispatcher(), "test-logger", FUCHSIA_LOG_INFO);
    logger_ = std::shared_ptr<fdf::Logger>(logger.release());
  }

  bool RunLoopUntilIdle() {
    runtime_.RunUntilIdle();
    return true;
  }

 protected:
  std::shared_ptr<fdf::Logger> logger() { return logger_; }

 private:
  zx::result<fdf::Namespace> CreateNamespace(fidl::ClientEnd<fio::Directory> client_end) {
    fidl::Arena arena;
    fidl::VectorView<frunner::wire::ComponentNamespaceEntry> entries(arena, 1);
    entries[0] = frunner::wire::ComponentNamespaceEntry::Builder(arena)
                     .path("/svc")
                     .directory(std::move(client_end))
                     .Build();
    return fdf::Namespace::Create(entries);
  }

  async::Loop loop_;
  svc_dir_t* svc_dir_ = nullptr;
  fdf_testing::DriverRuntime runtime_;
  std::shared_ptr<fdf::Logger> logger_;
};

TEST_F(DeviceTest, ConstructDevice) {
  fdf_testing::TestNode node("root", dispatcher());
  zx::result node_client = node.CreateNodeChannel();
  ASSERT_EQ(ZX_OK, node_client.status_value());

  // Create a device.
  zx_protocol_device_t ops{};
  compat::Device device(compat::kDefaultDevice, &ops, nullptr, std::nullopt, logger(),
                        dispatcher());
  device.Bind({std::move(node_client.value()), dispatcher()});

  // Test basic functions on the device.
  EXPECT_EQ(reinterpret_cast<uintptr_t>(&device), reinterpret_cast<uintptr_t>(device.ZxDevice()));
  EXPECT_STREQ("compat-device", device.Name());
  EXPECT_FALSE(device.HasChildren());

  device.Unbind();
  ASSERT_TRUE(RunLoopUntilIdle());
}

TEST_F(DeviceTest, AddChildDevice) {
  fdf_testing::TestNode node("root", dispatcher());
  zx::result node_client = node.CreateNodeChannel();
  ASSERT_EQ(ZX_OK, node_client.status_value());

  // Create a device.
  zx_protocol_device_t ops{};
  compat::Device parent(compat::kDefaultDevice, &ops, nullptr, std::nullopt, logger(),
                        dispatcher());
  parent.Bind({std::move(node_client.value()), dispatcher()});

  // Add a child device.
  device_add_args_t args{.name = "child"};
  zx_device_t* child = nullptr;
  ASSERT_EQ(ZX_OK, parent.Add(&args, &child));
  ASSERT_EQ(ZX_OK, child->CreateNode());
  EXPECT_NE(nullptr, child);
  EXPECT_STREQ("child", child->Name());
  EXPECT_TRUE(parent.HasChildren());

  // Ensure that AddChild was executed.
  ASSERT_TRUE(RunLoopUntilIdle());
}

TEST_F(DeviceTest, RemoveChildren) {
  fdf_testing::TestNode node("root", dispatcher());
  zx::result node_client = node.CreateNodeChannel();
  ASSERT_EQ(ZX_OK, node_client.status_value());

  // Create a device.
  zx_protocol_device_t ops{};
  compat::Device parent(compat::kDefaultDevice, &ops, nullptr, std::nullopt, logger(),
                        dispatcher());
  parent.Bind({std::move(node_client.value()), dispatcher()});
  parent.InitReply(ZX_OK);
  ASSERT_TRUE(RunLoopUntilIdle());

  // Add a child device.
  device_add_args_t args{.name = "child"};
  zx_device_t* child = nullptr;
  ASSERT_EQ(ZX_OK, parent.Add(&args, &child));
  EXPECT_NE(nullptr, child);
  EXPECT_STREQ("child", child->Name());
  EXPECT_TRUE(parent.HasChildren());

  // Ensure that AddChild was executed.
  ASSERT_TRUE(RunLoopUntilIdle());

  // Add a second child device.
  device_add_args_t args2{.name = "child2"};
  zx_device_t* child2 = nullptr;
  ASSERT_EQ(ZX_OK, parent.Add(&args2, &child2));
  EXPECT_NE(nullptr, child2);
  EXPECT_STREQ("child2", child2->Name());
  EXPECT_TRUE(parent.HasChildren());

  // Ensure that AddChild was executed.
  ASSERT_TRUE(RunLoopUntilIdle());

  // Call Remove children and check that the callback finished and the children
  // were removed.
  parent.parent().emplace(nullptr);
  bool callback_finished = false;
  parent.executor().schedule_task(parent.RemoveChildren().and_then(
      [&callback_finished]() mutable { callback_finished = true; }));
  ASSERT_TRUE(RunLoopUntilIdle());
  ASSERT_TRUE(callback_finished);
  ASSERT_FALSE(parent.HasChildren());
  parent.parent().reset();
}

TEST_F(DeviceTest, SuspendClosesDevfsConnections) {
  fdf_testing::TestNode node("root", dispatcher());
  zx::result node_client = node.CreateNodeChannel();
  ASSERT_EQ(ZX_OK, node_client.status_value());

  zx_protocol_device_t ops{};
  compat::Device device(compat::kDefaultDevice, &ops, nullptr, std::nullopt, logger(),
                        dispatcher());
  device.Bind({std::move(node_client.value()), dispatcher()});

  // Open a devfs connection to the device.
  auto [client, server] = fidl::Endpoints<fuchsia_device::Controller>::Create();
  device.devfs_server().ServeDeviceFidl(server.TakeChannel());
  ASSERT_TRUE(RunLoopUntilIdle());
  EXPECT_EQ(ZX_ERR_TIMED_OUT,
            client.channel().wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite_past(), nullptr));

  bool suspended = false;
  device.executor().schedule_task(
      device.SuspendOp().and_then([&suspended]() { suspended = true; }));
  ASSERT_TRUE(RunLoopUntilIdle());
  EXPECT_TRUE(suspended);

  // Suspending the device must close its devfs connections, so that none of them can outlive the
  // device.
  EXPECT_EQ(ZX_OK,
            client.channel().wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite_past(), nullptr));

  device.Unbind();
  ASSERT_TRUE(RunLoopUntilIdle());
}

TEST_F(DeviceTest, DestroyWithOpenDevfsConnection) {
  fdf_testing::TestNode node("root", dispatcher());
  zx::result node_client = node.CreateNodeChannel();
  ASSERT_EQ(ZX_OK, node_client.status_value());

  zx_protocol_device_t ops{};
  auto device = std::make_unique<compat::Device>(compat::kDefaultDevice, &ops, nullptr,
                                                 std::nullopt, logger(), dispatcher());
  device->Bind({std::move(node_client.value()), dispatcher()});

  auto [client, server] = fidl::Endpoints<fuchsia_device::Controller>::Create();
  device->devfs_server().ServeDeviceFidl(server.TakeChannel());
  ASSERT_TRUE(RunLoopUntilIdle());

  device->Unbind();
  device.reset();

  // Messages sent after the device is destroyed must not be dispatched to it, and the connection
  // is closed.
  uint8_t message[sizeof(fidl_message_header_t)] = {};
  client.channel().write(0, message, sizeof(message), nullptr, 0);
  ASSERT_TRUE(RunLoopUntilIdle());
  EXPECT_EQ(ZX_OK,
            client.channel().wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite_past(), nullptr));
}

TEST_F(DeviceTest, CloseAllConnectionsCalledTwice) {
  fdf_testing::TestNode node("root", dispatcher());
  zx::result node_client = node.CreateNodeChannel();
  ASSERT_EQ(ZX_OK, node_client.status_value());

  zx_protocol_device_t ops{};
  compat::Device device(compat::kDefaultDevice, &ops, nullptr, std::nullopt, logger(),
                        dispatcher());
  device.Bind({std::move(node_client.value()), dispatcher()});

  auto [client, server] = fidl::Endpoints<fuchsia_device::Controller>::Create();
  device.devfs_server().ServeDeviceFidl(server.TakeChannel());
  ASSERT_TRUE(RunLoopUntilIdle());

  // Both callbacks are called once the open connection has been torn down.
  bool first_called = false;
  bool second_called = false;
  device.devfs_server().CloseAllConnections([&first_called]() { first_called = true; });
  device.devfs_server().CloseAllConnections([&second_called]() { second_called = true; });
  ASSERT_TRUE(RunLoopUntilIdle());
  EXPECT_TRUE(first_called);
  EXPECT_TRUE(second_called);
  EXPECT_EQ(ZX_OK,
            client.channel().wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite_past(), nullptr));

  device.Unbind();
  ASSERT_TRUE(RunLoopUntilIdle());
}

TEST_F(DeviceTest, AddChildWithProtoStrPropAndProtoId) {
  fdf_testing::TestNode node("root", dispatcher());
  zx::result node_client = node.CreateNodeChannel();
  ASSERT_EQ(ZX_OK, node_client.status_value());

  // Create a device.
  zx_protocol_device_t ops{};
  compat::Device parent(compat::kDefaultDevice, &ops, nullptr, std::nullopt, logger(),
                        dispatcher());
  parent.Bind({std::move(node_client.value()), dispatcher()});

  // Add a child device.
  zx_device_str_prop_t prop =
      ddk::MakeStrProperty(bind_fuchsia::PROTOCOL, static_cast<uint32_t>(ZX_PROTOCOL_I2C));

  device_add_args_t args{
      .name = "child", .str_props = &prop, .str_prop_count = 1, .proto_id = ZX_PROTOCOL_I2C};
  zx_device_t* child = nullptr;
  ASSERT_EQ(ZX_OK, parent.Add(&args, &child));
  ASSERT_EQ(ZX_OK, child->CreateNode());

  EXPECT_NE(nullptr, child);
  EXPECT_STREQ("child", child->Name());
  EXPECT_TRUE(parent.HasChildren());

  ASSERT_TRUE(RunLoopUntilIdle());

  // Check the child was added with the right properties.
  ASSERT_EQ(node.children().count("child"), 1ul);
  const fdf_testing::TestNode& child_node = node.children().at("child");
  std::vector properties = child_node.GetProperties();
  ASSERT_EQ(1ul, properties.size());
  ASSERT_EQ(properties[0].key(), bind_fuchsia::PROTOCOL);
  ASSERT_EQ(properties[0].value().int_value().value(), static_cast<uint32_t>(ZX_PROTOCOL_I2C));
}

TEST_F(DeviceTest, AddChildWithStringProps) {
  fdf_testing::TestNode node("root", dispatcher());
  zx::result node_client = node.CreateNodeChannel();
  ASSERT_EQ(ZX_OK, node_client.status_value());

  // Create a device.
  zx_protocol_device_t ops{};
  compat::Device parent(compat::kDefaultDevice, &ops, nullptr, std::nullopt, logger(),
                        dispatcher());
  parent.Bind({std::move(node_client.value()), dispatcher()});

  // Add a child device.
  zx_device_str_prop_t props[4] = {
      ddk::MakeStrProperty("hello", 1u),
      ddk::MakeStrProperty("another", true),
      ddk::MakeStrProperty("key", "value"),
      zx_device_str_prop_t{
          .key = "enum_key",
          .property_value = str_prop_enum_val("enum_value"),
      },
  };
  device_add_args_t args{.name = "child",
                         .str_props = props,
                         .str_prop_count = sizeof(props) / sizeof(props[0]),
                         .proto_id = ZX_PROTOCOL_I2C};
  zx_device_t* child = nullptr;
  ASSERT_EQ(ZX_OK, parent.Add(&args, &child));
  ASSERT_EQ(ZX_OK, child->CreateNode());
  EXPECT_NE(nullptr, child);
  EXPECT_STREQ("child", child->Name());
  EXPECT_TRUE(parent.HasChildren());

  ASSERT_TRUE(RunLoopUntilIdle());
  // Check the child was added with the right properties.
  ASSERT_EQ(node.children().count("child"), 1ul);
  const fdf_testing::TestNode& child_node = node.children().at("child");
  std::vector properties = child_node.GetProperties();
  ASSERT_EQ(5ul, properties.size());
  ASSERT_EQ(properties[0].key(), "hello");
  ASSERT_EQ(properties[0].value().int_value().value(), 1u);
  ASSERT_EQ(properties[1].key(), "another");
  ASSERT_EQ(properties[1].value().bool_value().value(), true);
  ASSERT_EQ(properties[2].key(), "key");
  ASSERT_EQ(properties[2].value().string_value().value(), "value");
  ASSERT_EQ(properties[3].key(), "enum_key");
  ASSERT_EQ(properties[3].value().string_value().value(), "enum_value");
}

TEST_F(DeviceTest, AddChildDeviceWithInit) {
  fdf_testing::TestNode node("root", dispatcher());
  zx::result node_client = node.CreateNodeChannel();
  ASSERT_EQ(ZX_OK, node_client.status_value());

  // Create a device.
  zx_protocol_device_t parent_ops{};
  compat::Device parent(compat::kDefaultDevice, &parent_ops, nullptr, std::nullopt, logger(),
                        dispatcher());
  parent.Bind({std::move(node_client.value()), dispatcher()});

  // Add a child device.
  bool child_ctx = false;
  static zx_protocol_device_t child_ops{
      .init = [](void* ctx) { *static_cast<bool*>(ctx) = true; },
  };
  device_add_args_t args{
      .name = "child",
      .ctx = &child_ctx,
      .ops = &child_ops,
  };
  zx_device_t* child = nullptr;
  ASSERT_EQ(ZX_OK, parent.Add(&args, &child));
  EXPECT_STREQ("child", child->Name());
  EXPECT_TRUE(parent.HasChildren());

  // Run the loop which should call the init op.
  ASSERT_TRUE(RunLoopUntilIdle());

  // Check that init promise hasn't finished yet.
  bool init_is_finished = false;
  child->executor().schedule_task(child->WaitForInitToComplete().and_then(
      [&init_is_finished]() mutable { init_is_finished = true; }));
  ASSERT_TRUE(RunLoopUntilIdle());
  EXPECT_FALSE(init_is_finished);

  // Reply to init. This shouldn't be marked as finished because the parent hasn't finished
  // initializing.
  device_init_reply(child, ZX_OK, nullptr);
  EXPECT_TRUE(RunLoopUntilIdle());
  ASSERT_FALSE(init_is_finished);

  // Parent finishes initializing.
  parent.InitReply(ZX_OK);
  EXPECT_TRUE(RunLoopUntilIdle());
  ASSERT_TRUE(init_is_finished);
}

TEST_F(DeviceTest, AddChildDeviceWithInitFailure) {
  fdf_testing::TestNode node("root", dispatcher());
  zx::result node_client = node.CreateNodeChannel();
  ASSERT_EQ(ZX_OK, node_client.status_value());

  // Create a device.
  zx_protocol_device_t parent_ops{};
  compat::Device parent(compat::kDefaultDevice, &parent_ops, nullptr, std::nullopt, logger(),
                        dispatcher());
  parent.Bind({std::move(node_client.value()), dispatcher()});

  // Add a child device.
  bool child_ctx = false;
  static zx_protocol_device_t child_ops{
      .init = [](void* ctx) { *static_cast<bool*>(ctx) = true; },
  };
  device_add_args_t args{
      .name = "child",
      .ctx = &child_ctx,
      .ops = &child_ops,
  };
  zx_device_t* child = nullptr;
  ASSERT_EQ(ZX_OK, parent.Add(&args, &child));
  EXPECT_STREQ("child", child->Name());
  EXPECT_TRUE(parent.HasChildren());

  // Run the loop which should call the init op.
  ASSERT_TRUE(RunLoopUntilIdle());

  // Reply to init with error.
  device_init_reply(child, ZX_ERR_BAD_STATE, nullptr);
  EXPECT_TRUE(RunLoopUntilIdle());

  // Parent init finishes.
  parent.InitReply(ZX_OK);
  parent.parent().emplace(nullptr);
  EXPECT_TRUE(RunLoopUntilIdle());

  // Should not have a child since the init failed on the child.
  ASSERT_FALSE(parent.HasChildren());
  parent.parent().reset();
}

TEST_F(DeviceTest, ParentInitFails) {
  fdf_testing::TestNode node("root", dispatcher());
  zx::result node_client = node.CreateNodeChannel();
  ASSERT_EQ(ZX_OK, node_client.status_value());

  // Create a device.
  zx_protocol_device_t parent_ops{};
  compat::Device parent(compat::kDefaultDevice, &parent_ops, nullptr, std::nullopt, logger(),
                        dispatcher());
  parent.Bind({std::move(node_client.value()), dispatcher()});
  parent.InitReply(ZX_OK);

  // Add child one.
  zx_protocol_device_t ops = {
      .init = [](void*) {},
  };
  device_add_args_t args_one{
      .name = "child-one",
      .ops = &ops,
  };
  zx_device_t* child_one = nullptr;
  ASSERT_EQ(ZX_OK, parent.Add(&args_one, &child_one));
  EXPECT_NE(nullptr, child_one);
  EXPECT_TRUE(parent.HasChildren());

  // Add child two.
  device_add_args_t args{
      .name = "child-two",
      .ops = &ops,
  };
  zx_device_t* child_two = nullptr;
  ASSERT_EQ(ZX_OK, child_one->Add(&args, &child_two));
  EXPECT_NE(nullptr, child_two);
  EXPECT_TRUE(child_one->HasChildren());

  // Run the loop which should call the init op.
  ASSERT_TRUE(RunLoopUntilIdle());

  // Finish the initialization with an error. Child_two should now be freed once it's finished
  // initializing.
  device_init_reply(child_one, ZX_ERR_INTERNAL, nullptr);

  EXPECT_TRUE(RunLoopUntilIdle());
  ASSERT_TRUE(child_one->HasChildren());

  parent.parent().emplace(nullptr);
  device_init_reply(child_two, ZX_OK, nullptr);
  EXPECT_TRUE(RunLoopUntilIdle());
  ASSERT_FALSE(parent.HasChildren());
  parent.parent().reset();
}

TEST_F(DeviceTest, AddAndRemoveChildDevice) {
  fdf_testing::TestNode node("root", dispatcher());
  zx::result node_client = node.CreateNodeChannel();
  ASSERT_EQ(ZX_OK, node_client.status_value());

  // Create a device.
  zx_protocol_device_t ops{};
  compat::Device parent(compat::kDefaultDevice, &ops, nullptr, std::nullopt, logger(),
                        dispatcher());
  parent.Bind({std::move(node_client.value()), dispatcher()});
  parent.InitReply(ZX_OK);

  // Add a child device.
  device_add_args_t args{.name = "child"};
  zx_device_t* child = nullptr;
  ASSERT_EQ(ZX_OK, parent.Add(&args, &child));
  EXPECT_NE(nullptr, child);
  EXPECT_STREQ("child", child->Name());
  EXPECT_TRUE(parent.HasChildren());

  // Remove the child device.
  parent.parent().emplace(nullptr);
  child->Remove();
  ASSERT_TRUE(RunLoopUntilIdle());

  // Check that the related child device is removed from the parent device.
  EXPECT_FALSE(parent.HasChildren());
  parent.parent().reset();
}

TEST_F(DeviceTest, AddChildToBindableDevice) {
  zx_protocol_device_t ops{};
  compat::Device parent(compat::kDefaultDevice, &ops, nullptr, std::nullopt, logger(),
                        dispatcher());
  parent.InitReply(ZX_OK);

  // Try to a child device.
  device_add_args_t args{.name = "child"};
  zx_device_t* child = nullptr;
  ASSERT_EQ(ZX_OK, parent.Add(&args, &child));

  // The parent does not have a Node, so child won't be able to create its own Node.
  ASSERT_EQ(ZX_ERR_NOT_SUPPORTED, child->CreateNode());
}

TEST_F(DeviceTest, GetProtocolFromDevice) {
  // Create a device without a get_protocol hook.
  zx_protocol_device_t ops{};
  compat::Device without(compat::kDefaultDevice, &ops, nullptr, std::nullopt, logger(),
                         dispatcher());
  ASSERT_EQ(ZX_ERR_BAD_STATE, without.GetProtocol(ZX_PROTOCOL_I2C, nullptr));

  // Create a device with a get_protocol hook.
  ops.get_protocol = [](void* ctx, uint32_t proto_id, void* protocol) {
    EXPECT_EQ(ZX_PROTOCOL_I2C, proto_id);
    return ZX_OK;
  };
  compat::Device with(compat::kDefaultDevice, &ops, nullptr, std::nullopt, logger(), dispatcher());
  ASSERT_EQ(ZX_OK, with.GetProtocol(ZX_PROTOCOL_I2C, nullptr));
}

TEST_F(DeviceTest, DeviceMetadata) {
  // Create a device.
  zx_protocol_device_t ops{};
  compat::Device device(compat::kDefaultDevice, &ops, nullptr, std::nullopt, logger(),
                        dispatcher());

  // Add metadata to the device.
  const uint64_t metadata = 0xAABBCCDDEEFF0011;
  zx_status_t status = device.AddMetadata(DEVICE_METADATA_PRIVATE, &metadata, sizeof(metadata));
  ASSERT_EQ(ZX_OK, status);

  // Add the same metadata again.
  status = device.AddMetadata(DEVICE_METADATA_PRIVATE, &metadata, sizeof(metadata));
  ASSERT_EQ(ZX_OK, status);

  // Get the metadata.
  uint64_t found = 0;
  size_t found_size = 0;
  status = device.GetMetadata(DEVICE_METADATA_PRIVATE, &found, sizeof(found), &found_size);
  ASSERT_EQ(ZX_OK, status);
  EXPECT_EQ(metadata, found);
  EXPECT_EQ(sizeof(metadata), found_size);

  // Get the metadata for missing metadata.
  status = device.GetMetadata(DEVICE_METADATA_BOARD_PRIVATE, &found, sizeof(found), &found_size);
  ASSERT_EQ(ZX_ERR_NOT_FOUND, status);
}

TEST_F(DeviceTest, DeviceFragmentMetadata) {
  // Create a device.
  zx_protocol_device_t ops{};
  compat::Device device(compat::kDefaultDevice, &ops, nullptr, std::nullopt, logger(),
                        dispatcher());

  // Add metadata to the device.
  const uint64_t metadata = 0xAABBCCDDEEFF0011;
  zx_status_t status = device.AddMetadata(DEVICE_METADATA_PRIVATE, &metadata, sizeof(metadata));
  ASSERT_EQ(ZX_OK, status);

  // Get the metadata.
  uint64_t found = 0;
  size_t found_size = 0;
  status = device_get_fragment_metadata(device.ZxDevice(), "fragment-name", DEVICE_METADATA_PRIVATE,
                                        &found, sizeof(found), &found_size);
  ASSERT_EQ(ZX_OK, status);
  EXPECT_EQ(metadata, found);
  EXPECT_EQ(sizeof(metadata), found_size);
}

TEST_F(DeviceTest, GetFragmentProtocolFromDeviceNoDriver) {
  // Create a device.
  zx_protocol_device_t ops{};
  compat::Device with(compat::kDefaultDevice, &ops, nullptr, std::nullopt, logger(), dispatcher());
  std::vector<std::string> fragments;
  fragments.push_back("fragment-name");
  with.set_fragments(std::move(fragments));

  struct GenericProtocol {
    const void* ops;
    void* ctx;
  } proto;
  ASSERT_EQ(ZX_ERR_BAD_STATE, device_get_fragment_protocol(with.ZxDevice(), "fragment-name",
                                                           ZX_PROTOCOL_I2C, &proto));
}

TEST_F(DeviceTest, TestBind) {
  fdf_testing::TestNode node("root", dispatcher());
  zx::result node_client = node.CreateNodeChannel();
  ASSERT_EQ(ZX_OK, node_client.status_value());

  // Create a device.
  zx_protocol_device_t ops{};
  compat::Device device(compat::kDefaultDevice, &ops, nullptr, std::nullopt, logger(),
                        dispatcher());
  device.Bind({std::move(node_client.value()), dispatcher()});

  zx_device_t* second_device;
  device_add_args_t args{
      .name = "second-device",
  };
  ASSERT_EQ(ZX_OK, device.Add(&args, &second_device));
  ASSERT_EQ(ZX_OK, second_device->CreateNode());

  auto dev_endpoints = fidl::Endpoints<fuchsia_device::Controller>::Create();

  fidl::BindServer(dispatcher(), std::move(dev_endpoints.server), second_device);
  fidl::WireClient client{std::move(dev_endpoints.client), dispatcher()};

  bool callback_called = false;
  client->Bind("gpt.so").Then(
      [&callback_called](fidl::WireUnownedResult<fuchsia_device::Controller::Bind>& result) {
        if (!result.ok()) {
          FAIL() << result.error();
          return;
        }
        ASSERT_TRUE(result->is_ok())
            << "Bind result failed " << zx_status_get_string(result->error_value());
        callback_called = true;
      });

  ASSERT_TRUE(RunLoopUntilIdle());
  ASSERT_TRUE(callback_called);
  ASSERT_FALSE(static_cast<devfs_fidl::DeviceInterface*>(second_device)->IsUnbound());

  ASSERT_EQ(node.children().count("second-device"), 1ul);
  const fdf_testing::TestNode& child_node = node.children().at("second-device");
  std::vector bind_data = child_node.GetBindData();
  ASSERT_EQ(1ul, bind_data.size());
  ASSERT_FALSE(bind_data[0].force_rebind);
  ASSERT_EQ(bind_data[0].driver_url_suffix, "gpt.so");
}

TEST_F(DeviceTest, TestBindAlreadyBound) {
  fdf_testing::TestNode node("root", dispatcher());
  zx::result node_client = node.CreateNodeChannel();
  ASSERT_EQ(ZX_OK, node_client.status_value());

  // Create a device.
  zx_protocol_device_t ops{};
  compat::Device device(compat::kDefaultDevice, &ops, nullptr, std::nullopt, logger(),
                        dispatcher());
  device.Bind({std::move(node_client.value()), dispatcher()});

  zx_device_t* second_device;
  device_add_args_t args{
      .name = "second-device",
      .flags = DEVICE_ADD_NON_BINDABLE,
  };
  device.Add(&args, &second_device);
  ASSERT_EQ(ZX_OK, second_device->CreateNode());

  // create another device.
  zx_device_t* third_device;
  second_device->Add(&args, &third_device);
  ASSERT_EQ(ZX_OK, third_device->CreateNode());

  auto dev_endpoints = fidl::Endpoints<fuchsia_device::Controller>::Create();

  fidl::BindServer(dispatcher(), std::move(dev_endpoints.server), second_device);
  fidl::WireClient client{std::move(dev_endpoints.client), dispatcher()};

  bool got_reply = false;
  client->Bind("gpt.so").Then(
      [&got_reply](fidl::WireUnownedResult<fuchsia_device::Controller::Bind>& result) {
        if (!result.ok()) {
          FAIL() << "Bind failed: " << result.error();
          return;
        }
        ASSERT_TRUE(result->is_error());
        ASSERT_EQ(ZX_ERR_ALREADY_BOUND, result->error_value());
        got_reply = true;
      });

  ASSERT_TRUE(RunLoopUntilIdle());
  ASSERT_TRUE(got_reply);
}

TEST_F(DeviceTest, TestRebind) {
  fdf_testing::TestNode node("root", dispatcher());
  zx::result node_client = node.CreateNodeChannel();
  ASSERT_EQ(ZX_OK, node_client.status_value());

  // Create a device.
  zx_protocol_device_t ops{};
  compat::Device device(compat::kDefaultDevice, &ops, nullptr, std::nullopt, logger(),
                        dispatcher());
  device.Bind({std::move(node_client.value()), dispatcher()});

  zx_device_t* second_device;
  device_add_args_t args{
      .name = "second-device",
  };
  ASSERT_EQ(ZX_OK, device.Add(&args, &second_device));
  ASSERT_EQ(ZX_OK, second_device->CreateNode());

  bool got_reply = false;

  auto dev_endpoints = fidl::Endpoints<fuchsia_device::Controller>::Create();

  fidl::BindServer(dispatcher(), std::move(dev_endpoints.server), second_device);
  fidl::WireClient client{std::move(dev_endpoints.client), dispatcher()};

  client->Rebind("gpt.so").Then(
      [&got_reply](fidl::WireUnownedResult<fuchsia_device::Controller::Rebind>& result) {
        if (!result.ok()) {
          FAIL() << "Rebind failed: " << result.error();
          return;
        }
        ASSERT_TRUE(result->is_ok())
            << "Rebind failed " << zx_status_get_string(result->error_value());
        got_reply = true;
      });

  ASSERT_TRUE(RunLoopUntilIdle());
  ASSERT_TRUE(got_reply);

  const fdf_testing::TestNode& child_node = node.children().at("second-device");
  std::vector bind_data = child_node.GetBindData();
  ASSERT_EQ(1ul, bind_data.size());
  ASSERT_TRUE(bind_data[0].force_rebind);
  ASSERT_EQ(bind_data[0].driver_url_suffix, "gpt.so");
}

TEST_F(DeviceTest, CreateNodeProperties) {
  fidl::Arena<512> arena;
  fdf::Logger logger;
  device_add_args_t args = {};

  zx_device_str_prop_t str_prop;
  str_prop.key = "test";
  str_prop.property_value = str_prop_int_val(5);
  args.str_props = &str_prop;
  args.str_prop_count = 1;

  args.proto_id = 10;

  const char* service_offer = "fuchsia.hardware.i2c.Service";
  args.fidl_service_offers = &service_offer;
  args.fidl_service_offer_count = 1;

  const char* runtime_offer = "fuchsia.hardware.gpio.Service";
  args.runtime_service_offers = &runtime_offer;
  args.runtime_service_offer_count = 1;

  auto properties = compat::CreateProperties(arena, logger, &args);

  ASSERT_EQ(2ul, properties.size());

  EXPECT_EQ("test", properties[0].key.get());
  EXPECT_EQ(5u, properties[0].value.int_value());

  EXPECT_EQ(bind_fuchsia::PROTOCOL, properties[1].key.get());
  EXPECT_EQ(10u, properties[1].value.int_value());
}

// Verify that the device does not call its release hook if the device failed to be added to its
// parents list of children.
TEST_F(DeviceTest, AddDeviceFailureDoesNotRelease) {
  fdf_testing::TestNode node("root", dispatcher());
  zx::result node_client = node.CreateNodeChannel();
  ASSERT_EQ(ZX_OK, node_client.status_value());

  // Create a parent device.
  zx_protocol_device_t parent_ops{};
  compat::Device parent(compat::kDefaultDevice, &parent_ops, nullptr, std::nullopt, logger(),
                        dispatcher());
  parent.Bind({std::move(node_client.value()), dispatcher()});

  // Track if release was called on the child.
  struct Context {
    bool release_called = false;
  } context;

  zx_protocol_device_t child_ops{
      .release = [](void* ctx) {
        auto c = static_cast<Context*>(ctx);
        c->release_called = true;
      },
  };

  // Add a child device but make it fail by passing an inspect VMO without
  // ZX_RIGHT_DUPLICATE so `PublishInspect()` fails `duplicate()` cleanly.
  zx::vmo inspect_vmo;
  ASSERT_EQ(ZX_OK, zx::vmo::create(zx_system_get_page_size(), 0, &inspect_vmo));
  zx::vmo non_duplicable_vmo;
  ASSERT_EQ(ZX_OK, inspect_vmo.replace(ZX_RIGHT_READ, &non_duplicable_vmo));

  device_add_args_t args{
      .name = "child",
      .ctx = &context,
      .ops = &child_ops,
      .inspect_vmo = non_duplicable_vmo.release(),
  };
  zx_device_t* child = nullptr;
  ASSERT_EQ(ZX_ERR_ACCESS_DENIED, parent.Add(&args, &child));
  EXPECT_EQ(nullptr, child);

  // Run loop to ensure any pending tasks are run.
  ASSERT_TRUE(RunLoopUntilIdle());

  // Release should NOT have been called because `Device::Add()` failed.
  EXPECT_FALSE(context.release_called);
}

TEST_F(DeviceTest, PublishInspectInvalidVmo) {
  zx_protocol_device_t ops{};
  compat::Device device(compat::kDefaultDevice, &ops, nullptr, std::nullopt, logger(),
                        dispatcher());
  EXPECT_EQ(ZX_ERR_BAD_HANDLE, device.PublishInspect(zx::vmo()));
}

class RecordingNode : public fidl::testing::WireTestBase<fdf::Node> {
 public:
  struct AddedChild {
    std::string name;
    bool has_devfs_args = false;
    bool has_connector = false;
    bool has_controller_connector = false;
    std::optional<std::string> class_name;
    std::vector<fdf::NodeProperty2> properties;
  };

  void AddChild(AddChildRequestView request, AddChildCompleter::Sync& completer) override {
    AddedChild child{
        .name = std::string(request->args.name().get()),
        .has_devfs_args = request->args.has_devfs_args(),
    };
    if (request->args.has_properties2()) {
      std::optional properties = fidl::ToNatural(request->args.properties2());
      if (properties.has_value()) {
        child.properties = std::move(*properties);
      }
    }
    if (request->args.has_devfs_args()) {
      const auto& devfs_args = request->args.devfs_args();
      child.has_connector = devfs_args.has_connector() && devfs_args.connector().is_valid();
      child.has_controller_connector =
          devfs_args.has_controller_connector() && devfs_args.controller_connector().is_valid();
      if (devfs_args.has_class_name()) {
        child.class_name = std::string(devfs_args.class_name().get());
      }
    }
    controllers_.push_back(std::move(request->controller));
    children_.push_back(std::move(child));
    completer.ReplySuccess();
  }

  void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) override {
    ADD_FAILURE() << "Unexpected Node call: " << name;
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

  const std::vector<AddedChild>& children() const { return children_; }

 private:
  std::vector<AddedChild> children_;
  std::vector<fidl::ServerEnd<fdf::NodeController>> controllers_;
};

TEST_F(DeviceTest, CreateNodeSetsClassNameForMappedProtocol) {
  RecordingNode recording_node;
  auto [node_client, node_server] = fidl::Endpoints<fdf::Node>::Create();
  fidl::ServerBinding<fdf::Node> binding(dispatcher(), std::move(node_server), &recording_node,
                                         fidl::kIgnoreBindingClosure);

  zx_protocol_device_t ops{};
  compat::Device parent(compat::kDefaultDevice, &ops, nullptr, std::nullopt, logger(),
                        dispatcher());
  parent.Bind({std::move(node_client), dispatcher()});

  struct Case {
    const char* name;
    uint32_t proto_id;
    const char* expected_class_name;
  };
  const Case cases[] = {
      {.name = "temp-child",
       .proto_id = ZX_PROTOCOL_TEMPERATURE,
       .expected_class_name = "temperature"},
      {.name = "test-child", .proto_id = ZX_PROTOCOL_TEST, .expected_class_name = "test"},
  };

  for (const Case& test_case : cases) {
    device_add_args_t args{.name = test_case.name, .proto_id = test_case.proto_id};
    zx_device_t* child = nullptr;
    ASSERT_EQ(ZX_OK, parent.Add(&args, &child));
    ASSERT_EQ(ZX_OK, child->CreateNode());
  }
  ASSERT_TRUE(RunLoopUntilIdle());

  ASSERT_EQ(recording_node.children().size(), std::size(cases));
  for (size_t i = 0; i < std::size(cases); ++i) {
    const RecordingNode::AddedChild& recorded = recording_node.children()[i];
    EXPECT_EQ(recorded.name, cases[i].name);
    EXPECT_TRUE(recorded.has_devfs_args);
    EXPECT_TRUE(recorded.has_connector);
    EXPECT_TRUE(recorded.has_controller_connector);
    EXPECT_EQ(recorded.class_name, std::optional<std::string>(cases[i].expected_class_name));
    ASSERT_EQ(recorded.properties.size(), 1ul);
    EXPECT_EQ(recorded.properties[0].key(), bind_fuchsia::PROTOCOL);
    ASSERT_TRUE(recorded.properties[0].value().int_value().has_value());
    EXPECT_EQ(recorded.properties[0].value().int_value().value(), cases[i].proto_id);
  }

  parent.Unbind();
  ASSERT_TRUE(RunLoopUntilIdle());
}

TEST_F(DeviceTest, CreateNodeOmitsClassNameForUnmappedProtocol) {
  RecordingNode recording_node;
  auto [node_client, node_server] = fidl::Endpoints<fdf::Node>::Create();
  fidl::ServerBinding<fdf::Node> binding(dispatcher(), std::move(node_server), &recording_node,
                                         fidl::kIgnoreBindingClosure);

  zx_protocol_device_t ops{};
  compat::Device parent(compat::kDefaultDevice, &ops, nullptr, std::nullopt, logger(),
                        dispatcher());
  parent.Bind({std::move(node_client), dispatcher()});

  struct Case {
    const char* name;
    uint32_t proto_id;
  };
  const Case cases[] = {
      {.name = "ctap-child", .proto_id = ZX_PROTOCOL_CTAP},
      {.name = "eth-impl-child", .proto_id = ZX_PROTOCOL_ETHERNET_IMPL},
  };

  for (const Case& test_case : cases) {
    device_add_args_t args{.name = test_case.name, .proto_id = test_case.proto_id};
    zx_device_t* child = nullptr;
    ASSERT_EQ(ZX_OK, parent.Add(&args, &child));
    ASSERT_EQ(ZX_OK, child->CreateNode());
  }
  ASSERT_TRUE(RunLoopUntilIdle());

  ASSERT_EQ(recording_node.children().size(), std::size(cases));
  for (size_t i = 0; i < std::size(cases); ++i) {
    const RecordingNode::AddedChild& recorded = recording_node.children()[i];
    EXPECT_EQ(recorded.name, cases[i].name);
    EXPECT_TRUE(recorded.has_devfs_args);
    EXPECT_TRUE(recorded.has_connector);
    EXPECT_TRUE(recorded.has_controller_connector);
    EXPECT_FALSE(recorded.class_name.has_value());
    ASSERT_EQ(recorded.properties.size(), 1ul);
    EXPECT_EQ(recorded.properties[0].key(), bind_fuchsia::PROTOCOL);
    ASSERT_TRUE(recorded.properties[0].value().int_value().has_value());
    EXPECT_EQ(recorded.properties[0].value().int_value().value(), cases[i].proto_id);
  }

  parent.Unbind();
  ASSERT_TRUE(RunLoopUntilIdle());
}

}  // namespace
