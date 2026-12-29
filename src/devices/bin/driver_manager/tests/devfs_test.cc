// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/bin/driver_manager/devfs/devfs.h"

#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/component/outgoing/cpp/outgoing_directory.h>
#include <lib/ddk/driver.h>

#include <algorithm>
#include <cstring>
#include <functional>
#include <vector>

#include <zxtest/zxtest.h>

#include "src/storage/lib/vfs/cpp/synchronous_vfs.h"
#include "src/storage/lib/vfs/cpp/vfs_types.h"

namespace {

using driver_manager::Devfs;
using driver_manager::DevfsDevice;
using driver_manager::Devnode;

class Connecter : public fidl::WireServer<fuchsia_device_fs::Connector> {
 public:
 private:
  void Connect(ConnectRequestView request, ConnectCompleter::Sync& completer) override {
    ASSERT_EQ(channel_.get(), ZX_HANDLE_INVALID);
    channel_ = std::move(request->server);
  }

  zx::channel channel_;
};

std::optional<std::reference_wrapper<const Devnode>> lookup(const Devnode& parent,
                                                            std::string_view name) {
  {
    fbl::RefPtr<fs::Vnode> out;
    switch (const zx_status_t status = parent.children().Lookup(name, &out); status) {
      case ZX_OK:
        return std::reference_wrapper(fbl::RefPtr<Devnode::VnodeImpl>::Downcast(out)->holder_);
      case ZX_ERR_NOT_FOUND:
        break;
      default:
        ADD_FAILURE("%s", zx_status_get_string(status));
        return {};
    }
  }
  const auto it = parent.children().unpublished.find(name);
  if (it != parent.children().unpublished.end()) {
    return it->second.get();
  }
  return {};
}

TEST(Devfs, Export) {
  async::Loop loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  std::optional<Devnode> root_slot;
  const Devfs devfs(root_slot, loop.dispatcher());
  ASSERT_TRUE(root_slot.has_value());
  Devnode& root_node = root_slot.value();
  std::vector<std::unique_ptr<Devnode>> out;

  ASSERT_OK(root_node.export_dir(Devnode::Target(), "one/two", {}, out));

  std::optional node_one = lookup(root_node, "one");
  ASSERT_TRUE(node_one.has_value());
  EXPECT_EQ("one", node_one->get().name());
  std::optional node_two = lookup(node_one->get(), "two");
  ASSERT_TRUE(node_two.has_value());
  EXPECT_EQ("two", node_two->get().name());
}

TEST(Devfs, Export_ExcessSeparators) {
  async::Loop loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  std::optional<Devnode> root_slot;
  const Devfs devfs(root_slot, loop.dispatcher());
  ASSERT_TRUE(root_slot.has_value());
  Devnode& root_node = root_slot.value();
  std::vector<std::unique_ptr<Devnode>> out;

  ASSERT_STATUS(root_node.export_dir(Devnode::Target(), "one//two", {}, out), ZX_ERR_INVALID_ARGS);

  ASSERT_FALSE(lookup(root_node, "one").has_value());
  ASSERT_FALSE(lookup(root_node, "two").has_value());
}

TEST(Devfs, Export_OneByOne) {
  async::Loop loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  std::optional<Devnode> root_slot;
  const Devfs devfs(root_slot, loop.dispatcher());
  ASSERT_TRUE(root_slot.has_value());
  Devnode& root_node = root_slot.value();
  std::vector<std::unique_ptr<Devnode>> out;

  ASSERT_OK(root_node.export_dir(Devnode::Target(), "one", {}, out));
  std::optional node_one = lookup(root_node, "one");
  ASSERT_TRUE(node_one.has_value());
  EXPECT_EQ("one", node_one->get().name());

  ASSERT_OK(root_node.export_dir(Devnode::Target(), "one/two", {}, out));
  std::optional node_two = lookup(node_one->get(), "two");
  ASSERT_TRUE(node_two.has_value());
  EXPECT_EQ("two", node_two->get().name());
}

TEST(Devfs, Export_InvalidPath) {
  async::Loop loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  std::optional<Devnode> root_slot;
  const Devfs devfs(root_slot, loop.dispatcher());
  ASSERT_TRUE(root_slot.has_value());
  Devnode& root_node = root_slot.value();
  std::vector<std::unique_ptr<Devnode>> out;

  ASSERT_STATUS(ZX_ERR_INVALID_ARGS, root_node.export_dir(Devnode::Target(), "", {}, out));
  ASSERT_STATUS(ZX_ERR_INVALID_ARGS, root_node.export_dir(Devnode::Target(), "/one/two", {}, out));
  ASSERT_STATUS(ZX_ERR_INVALID_ARGS, root_node.export_dir(Devnode::Target(), "one/two/", {}, out));
  ASSERT_STATUS(ZX_ERR_INVALID_ARGS, root_node.export_dir(Devnode::Target(), "/one/two/", {}, out));
}

TEST(Devfs, Export_WithProtocol) {
  async::Loop loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  std::optional<Devnode> root_slot;
  const Devfs devfs(root_slot, loop.dispatcher());
  ASSERT_TRUE(root_slot.has_value());
  Devnode& root_node = root_slot.value();

  std::vector<std::unique_ptr<Devnode>> out;
  ASSERT_OK(root_node.export_dir(Devnode::Target(), "one/two", "test", out));

  std::optional node_one = lookup(root_node, "one");
  ASSERT_TRUE(node_one.has_value());
  EXPECT_EQ("one", node_one->get().name());

  std::optional node_two = lookup(node_one->get(), "two");
  ASSERT_TRUE(node_two.has_value());
  EXPECT_EQ("two", node_two->get().name());
}

TEST(Devfs, Export_AlreadyExists) {
  async::Loop loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  std::optional<Devnode> root_slot;
  const Devfs devfs(root_slot, loop.dispatcher());
  ASSERT_TRUE(root_slot.has_value());
  Devnode& root_node = root_slot.value();
  std::vector<std::unique_ptr<Devnode>> out;

  ASSERT_OK(root_node.export_dir(Devnode::Target(), "one/two", {}, out));
  ASSERT_STATUS(ZX_ERR_ALREADY_EXISTS, root_node.export_dir(Devnode::Target(), "one/two", {}, out));
}

TEST(Devfs, Export_DropDevfs) {
  async::Loop loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  std::optional<Devnode> root_slot;
  const Devfs devfs(root_slot, loop.dispatcher());
  ASSERT_TRUE(root_slot.has_value());
  Devnode& root_node = root_slot.value();
  std::vector<std::unique_ptr<Devnode>> out;

  ASSERT_OK(root_node.export_dir(Devnode::Target(), "one/two", {}, out));

  {
    std::optional node_one = lookup(root_node, "one");
    ASSERT_TRUE(node_one.has_value());
    EXPECT_EQ("one", node_one->get().name());

    std::optional node_two = lookup(node_one->get(), "two");
    ASSERT_TRUE(node_two.has_value());
    EXPECT_EQ("two", node_two->get().name());
  }

  out.clear();

  ASSERT_FALSE(lookup(root_node, "one").has_value());
}

TEST(Devfs, PassthroughTarget) {
  async::Loop loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  fs::SynchronousVfs vfs(loop.dispatcher());

  std::optional<Devnode> root_slot;
  Devfs devfs(root_slot, loop.dispatcher());
  ASSERT_TRUE(root_slot.has_value());
  fuchsia_device_fs::ConnectionType connection_type;
  Devnode::PassThrough passthrough(
      {
          [&loop, &connection_type](zx::channel server) {
            connection_type = fuchsia_device_fs::ConnectionType::kDevice;
            loop.Quit();
            return ZX_OK;
          },
      },
      {
          [&loop, &connection_type](fidl::ServerEnd<fuchsia_device::Controller> server_end) {
            connection_type = fuchsia_device_fs::ConnectionType::kController;
            loop.Quit();
            return ZX_OK;
          },
      });

  DevfsDevice device;
  ASSERT_OK(root_slot.value().add_child("test", std::nullopt, passthrough, device));
  device.publish();

  zx::result devfs_client = devfs.Connect(vfs);
  ASSERT_OK(devfs_client);

  struct TestRun {
    const char* file_name;
    fuchsia_device_fs::ConnectionType expected;
  };

  const TestRun tests[] = {
      {
          .file_name = "test",
          .expected = fuchsia_device_fs::ConnectionType::kDevice,
      },
      {
          .file_name = "test/device_controller",
          .expected = fuchsia_device_fs::ConnectionType::kController,
      },
      {
          .file_name = "test/device_protocol",
          .expected = fuchsia_device_fs::ConnectionType::kDevice,
      },
  };

  for (const TestRun& test : tests) {
    SCOPED_TRACE(test.file_name);
    auto [_, server_end] = fidl::Endpoints<fuchsia_io::Node>::Create();

    ASSERT_OK(fidl::WireCall(devfs_client.value())
                  ->Open(fidl::StringView::FromExternal(test.file_name),
                         fuchsia_io::wire::Flags::kProtocolService, {}, server_end.TakeChannel())
                  .status());
    loop.Run();
    loop.ResetQuit();

    ASSERT_EQ(connection_type, test.expected);
  }
}

TEST(Devfs, DeviceTopologyUseAfterFree) {
  async::Loop loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  std::optional<Devnode> root_slot;
  Devfs devfs(root_slot, loop.dispatcher());
  ASSERT_TRUE(root_slot.has_value());
  Devnode& root_node = root_slot.value();

  Devnode::PassThrough passthrough(
      [](zx::channel server) { return ZX_OK; },
      [](fidl::ServerEnd<fuchsia_device::Controller> server_end) { return ZX_OK; });

  DevfsDevice child;
  ASSERT_OK(root_node.add_child("test-device", "devfs_service_test", passthrough, child));

  auto test_class_dir = devfs.get_class_entry("devfs_service_test");
  ASSERT_NE(test_class_dir, nullptr);
  ASSERT_EQ(1u, test_class_dir->unpublished.size());
  std::string instance_name(test_class_dir->unpublished.begin()->first);
  ASSERT_FALSE(instance_name.empty());

  child.publish();

  auto [client_end, server_end] = fidl::Endpoints<fuchsia_io::Directory>::Create();
  ASSERT_OK(devfs.outgoing().Serve(std::move(server_end)));

  // Unpublish the device. This destroys the Devnode.
  child.unpublish();

  // Try to connect to the device_topology protocol of the destroyed node.
  std::string topo_path = "svc/fuchsia.services.test.Device/" + instance_name + "/" +
                          fuchsia_device_fs::wire::kDeviceTopologyName;
  auto [topo_client, topo_server] = fidl::Endpoints<fuchsia_device_fs::TopologicalPath>::Create();

  ASSERT_OK(fidl::WireCall(client_end)
                ->Open(fidl::StringView::FromExternal(topo_path),
                       fuchsia_io::wire::Flags::kProtocolService, {}, topo_server.TakeChannel())
                .status());

  // Run the loop. If the handler was not removed, this will call the handler
  // which accesses the destroyed Devnode's path_server_, causing a UAF.
  loop.RunUntilIdle();

  // Check if the channel was closed.
  ASSERT_OK(
      topo_client.channel().wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite_past(), nullptr));
}

TEST(Devfs, RemoveServiceInstanceOnUnpublish) {
  async::Loop loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  std::optional<Devnode> root_slot;
  Devfs devfs(root_slot, loop.dispatcher());
  if (!root_slot.has_value()) {
    FAIL("root_slot should have a value");
  }
  Devnode& root_node = *root_slot;

  Devnode::PassThrough passthrough(
      [](zx::channel server) { return ZX_OK; },
      [](fidl::ServerEnd<fuchsia_device::Controller> server_end) { return ZX_OK; });

  auto [outgoing_client, outgoing_server] = fidl::Endpoints<fuchsia_io::Directory>::Create();
  ASSERT_OK(devfs.outgoing().Serve(std::move(outgoing_server)));

  DevfsDevice child;
  ASSERT_OK(root_node.add_child("test-device", "devfs_service_test", passthrough, child));

  auto test_class_dir = devfs.get_class_entry("devfs_service_test");
  ASSERT_NE(test_class_dir, nullptr);
  ASSERT_EQ(1u, test_class_dir->unpublished.size());
  std::string instance_name(test_class_dir->unpublished.begin()->first);
  ASSERT_FALSE(instance_name.empty());

  child.publish();

  auto [svc_client_end, svc_server] = fidl::Endpoints<fuchsia_io::Directory>::Create();
  ASSERT_OK(
      fidl::WireCall(outgoing_client)
          ->Open(fidl::StringView("svc/fuchsia.services.test.Device"),
                 fuchsia_io::wire::kPermReadable | fuchsia_io::wire::Flags::kProtocolDirectory, {},
                 svc_server.TakeChannel())
          .status());
  loop.RunUntilIdle();

  fidl::WireClient<fuchsia_io::Directory> svc_client(std::move(svc_client_end), loop.dispatcher());

  auto list_entries = [&] {
    std::vector<std::string> names;
    bool rewind_done = false;
    svc_client->Rewind().Then([&](fidl::WireUnownedResult<fuchsia_io::Directory::Rewind>& res) {
      EXPECT_OK(res.status());
      if (res.ok()) {
        EXPECT_OK(res->s);
      }
      rewind_done = true;
    });
    loop.RunUntilIdle();
    EXPECT_TRUE(rewind_done);

    while (true) {
      bool read_done = false;
      bool empty = false;
      svc_client->ReadDirents(fuchsia_io::wire::kMaxBuf)
          .Then([&](fidl::WireUnownedResult<fuchsia_io::Directory::ReadDirents>& res) {
            read_done = true;
            EXPECT_OK(res.status());
            if (!res.ok()) {
              empty = true;
              return;
            }
            EXPECT_OK(res->s);
            if (res->dirents.empty()) {
              empty = true;
              return;
            }
            const uint8_t* ptr = res->dirents.data();
            const uint8_t* end = ptr + res->dirents.size();
            while (ptr < end) {
              const size_t remaining = static_cast<size_t>(end - ptr);
              EXPECT_GE(remaining, sizeof(fs::DirectoryEntry));
              if (remaining < sizeof(fs::DirectoryEntry)) {
                break;
              }
              fs::DirectoryEntry entry;
              std::memcpy(&entry, ptr, sizeof(entry));
              const size_t entry_size = sizeof(entry) + entry.name_length;
              EXPECT_GE(remaining, entry_size);
              if (remaining < entry_size) {
                break;
              }
              names.emplace_back(reinterpret_cast<const char*>(ptr + sizeof(entry)),
                                 entry.name_length);
              ptr += entry_size;
            }
          });
      loop.RunUntilIdle();
      EXPECT_TRUE(read_done);
      if (empty || !read_done) {
        break;
      }
    }
    return names;
  };

  std::vector<std::string> entries_before = list_entries();
  EXPECT_NE(std::ranges::find(entries_before, instance_name), entries_before.end());

  child.unpublish();
  loop.RunUntilIdle();

  std::vector<std::string> entries_after = list_entries();
  EXPECT_EQ(std::ranges::find(entries_after, instance_name), entries_after.end());
}

TEST(Devfs, ProtodefsPublishableEntriesAreMapped) {
  struct ProtocolInfo {
    std::string_view name;
    uint32_t id;
    uint32_t flags;
  };
  static constexpr ProtocolInfo kProtocolInfos[] = {
#define DDK_PROTOCOL_DEF(tag, val, name, flags) {name, val, flags},
#include <lib/ddk/protodefs.h>
  };

  async::Loop loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  std::optional<Devnode> root_slot;
  Devfs devfs(root_slot, loop.dispatcher());
  if (!root_slot.has_value()) {
    FAIL("Devfs failed to initialize root node");
  }

  fbl::RefPtr<fs::Vnode> class_dir;
  ASSERT_OK(root_slot->children().Lookup("class", &class_dir));

  for (const ProtocolInfo& info : kProtocolInfos) {
    if ((info.flags & static_cast<uint32_t>(PF_NOPUB)) != 0) {
      continue;
    }
    fbl::RefPtr<fs::Vnode> entry;
    EXPECT_OK(class_dir->Lookup(info.name, &entry),
              "protodefs.h entry '%.*s' (id=%u) is not mapped in devfs class_names.h; "
              "mark it PF_NOPUB in src/lib/ddk/include/lib/ddk/protodefs.h",
              static_cast<int>(info.name.size()), info.name.data(), info.id);
  }
}

}  // namespace
