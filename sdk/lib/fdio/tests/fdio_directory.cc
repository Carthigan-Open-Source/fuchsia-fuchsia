// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.io/cpp/wire.h>
#include <fidl/fuchsia.io/cpp/wire_test_base.h>
#include <fidl/fuchsia.process/cpp/wire.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/fdio/directory.h>
#include <lib/fdio/fd.h>
#include <lib/fit/defer.h>
#include <lib/zx/channel.h>
#include <sys/stat.h>

#include <atomic>

#include <fbl/unique_fd.h>
#include <zxtest/zxtest.h>

namespace {

class DirectoryTest : public zxtest::Test {
  void TearDown() override {
    ZX_ASSERT_MSG(chdir("/") == 0, "Failed to reset working directory to /: %s", strerror(errno));
  }
};

constexpr uint64_t kFlags = static_cast<uint64_t>(fuchsia_io::wire::kRStarDir);

// kPathTooLong is `/a{4095}\0` (leading forward slash then 4,095 'a's then null), which including
// the null at the end, is 4,097 bytes total. This is longer than the maximum allowed length (4096):
// https://cs.opensource.google/fuchsia/fuchsia/+/main:sdk/fidl/fuchsia.io/io.fidl;l=47;drc=e7cbd843e8ced20ea21f9213989d803ae64fcfaf
constexpr std::string_view kPathTooLong =
    "/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
static_assert(kPathTooLong.length() == 4096);

TEST_F(DirectoryTest, ServiceConnect) {
  ASSERT_STATUS(fdio_service_connect(nullptr, ZX_HANDLE_INVALID), ZX_ERR_INVALID_ARGS);

  zx::channel h1, h2;
  ASSERT_OK(zx::channel::create(0, &h1, &h2));
  ASSERT_STATUS(fdio_service_connect("/x/y/z", h1.release()), ZX_ERR_NOT_FOUND);
  ASSERT_STATUS(fdio_service_connect("/", h2.release()), ZX_ERR_NOT_SUPPORTED);

  ASSERT_OK(zx::channel::create(0, &h1, &h2));
  ASSERT_OK(fdio_service_connect(fidl::DiscoverableProtocolDefaultPath<fuchsia_process::Launcher>,
                                 h1.release()));
}

TEST_F(DirectoryTest, ServiceConnectAt) {
  zx::channel h1, h2;
  ASSERT_OK(zx::channel::create(0, &h1, &h2));
  ASSERT_OK(fdio_open3("/svc", kFlags, h1.release()));

  ASSERT_STATUS(fdio_service_connect_at(h2.get(), nullptr, ZX_HANDLE_INVALID), ZX_ERR_INVALID_ARGS);

  zx::channel h3, h4;
  ASSERT_OK(zx::channel::create(0, &h3, &h4));
  ASSERT_OK(fdio_service_connect_at(
      h2.get(), fidl::DiscoverableProtocolName<fuchsia_process::Launcher>, h3.release()));
}

TEST_F(DirectoryTest, Open3) {
  ASSERT_STATUS(fdio_open3(nullptr, 0, ZX_HANDLE_INVALID), ZX_ERR_INVALID_ARGS);

  zx::channel h1, h2;
  ASSERT_OK(zx::channel::create(0, &h1, &h2));
  ASSERT_STATUS(fdio_open3("/x/y/z", kFlags, h1.release()), ZX_ERR_NOT_FOUND);
  ASSERT_STATUS(fdio_open3("/", kFlags, h2.release()), ZX_ERR_NOT_SUPPORTED);
}

TEST_F(DirectoryTest, Open3Fd) {
  fbl::unique_fd fd;
  ASSERT_STATUS(fdio_open3_fd(nullptr, kFlags, fd.reset_and_get_address()), ZX_ERR_INVALID_ARGS);
  ASSERT_STATUS(fdio_open3_fd("/x/y/z", kFlags, fd.reset_and_get_address()), ZX_ERR_NOT_FOUND);

  // Opening local directories, like the root of the namespace, should be supported.
  ASSERT_OK(fdio_open3_fd("/", kFlags, fd.reset_and_get_address()));

  // Paths should be canonicalized per
  // https://cs.opensource.google/fuchsia/fuchsia/+/main:sdk/fidl/fuchsia.io/io.fidl;l=41-43;drc=e7cbd843e8ced20ea21f9213989d803ae64fcfaf
  ASSERT_OK(fdio_open3_fd("/pkg/..", kFlags, fd.reset_and_get_address()));

  // Paths of 4,097 bytes (including the null) or more should be rejected.
  ASSERT_STATUS(fdio_open3_fd(kPathTooLong.data(), kFlags, fd.reset_and_get_address()),
                ZX_ERR_BAD_PATH);

  // Path canonicalization of consecutive '/'s should be handled gracefully.
  ASSERT_OK(fdio_open3_fd("//", kFlags, fd.reset_and_get_address()));

  // Relative paths are interpreted to CWD which is '/' at this point of the test.
  ASSERT_OK(fdio_open3_fd("pkg", kFlags, fd.reset_and_get_address()));

  // Should fail to open path ending with a slash if last component is not a directory.
  ASSERT_STATUS(fdio_open3_fd("/pkg/test/fdio-test/", kFlags, fd.reset_and_get_address()),
                ZX_ERR_NOT_DIR);
}

TEST_F(DirectoryTest, Open3FdChangeWorkingDir) {
  // Ensure changes to the working directory are handled.
  ASSERT_EQ(chdir("/pkg"), 0, "errno %d: %s", errno, strerror(errno));

  fbl::unique_fd fd;
  ASSERT_OK(fdio_open3_fd("test", kFlags, fd.reset_and_get_address()));
  ASSERT_TRUE(fd.is_valid());
}

TEST_F(DirectoryTest, Open3FdAt) {
  fbl::unique_fd fd;
  ASSERT_OK(fdio_open3_fd("/pkg/test", kFlags, fd.reset_and_get_address()));
  ASSERT_TRUE(fd.is_valid());

  fbl::unique_fd fd2;
  ASSERT_STATUS(fdio_open3_fd_at(fd.get(), nullptr, kFlags, fd2.reset_and_get_address()),
                ZX_ERR_INVALID_ARGS);
  ASSERT_FALSE(fd2.is_valid());
  ASSERT_STATUS(
      fdio_open3_fd_at(fd.get(), "some-nonexistent-file", kFlags, fd2.reset_and_get_address()),
      ZX_ERR_NOT_FOUND);
  ASSERT_FALSE(fd2.is_valid());

  // fdio_open3_fd_at() should not resolve absolute paths to the root directory, unlike openat().
  ASSERT_STATUS(fdio_open3_fd_at(fd.get(), "/pkg", kFlags, fd2.reset_and_get_address()),
                ZX_ERR_INVALID_ARGS);
  ASSERT_FALSE(fd2.is_valid());

  ASSERT_STATUS(fdio_open3_fd_at(fd.get(), "/fdio-test", kFlags, fd2.reset_and_get_address()),
                ZX_ERR_INVALID_ARGS);
  ASSERT_FALSE(fd2.is_valid());

  // fdio_open3_fd_at rejects paths of 4,097 bytes (including the null) or more.
  ASSERT_STATUS(
      fdio_open3_fd_at(fd.get(), kPathTooLong.data(), kFlags, fd2.reset_and_get_address()),
      ZX_ERR_BAD_PATH);

  // Verify that we can open and read from the binary this test is compiled into.
  ASSERT_OK(fdio_open3_fd_at(fd.get(), "fdio-test", kFlags, fd2.reset_and_get_address()));
  ASSERT_TRUE(fd2.is_valid());
  char buf[256];
  ssize_t bytes_read = read(fd2.get(), buf, 256);
  ASSERT_EQ(bytes_read, 256);

  // Paths should be canonicalized per
  // https://cs.opensource.google/fuchsia/fuchsia/+/main:sdk/fidl/fuchsia.io/io.fidl;l=41-43;drc=e7cbd843e8ced20ea21f9213989d803ae64fcfaf
  ASSERT_OK(fdio_open3_fd_at(fd.get(), "fdio-test/..", kFlags, fd2.reset_and_get_address()));
  ASSERT_TRUE(fd2.is_valid());

  // Should fail to open path ending with a slash if last component is not a directory.
  ASSERT_STATUS(fdio_open3_fd_at(fd.get(), "fdio-test/", kFlags, fd2.reset_and_get_address()),
                ZX_ERR_NOT_DIR);
  ASSERT_FALSE(fd2.is_valid());
}

TEST_F(DirectoryTest, Open3AtConsumesHandleOnFailure) {
  zx::channel h1, h2;
  ASSERT_OK(zx::channel::create(0, &h1, &h2));
  ASSERT_OK(fdio_open3("/svc", kFlags, h1.release()));

  zx::channel h3, h4;
  ASSERT_OK(zx::channel::create(0, &h3, &h4));
  // Passing nullptr for path should fail with ERR_INVALID_ARGS.
  ASSERT_STATUS(fdio_open3_at(h2.get(), nullptr, kFlags, h3.release()), ZX_ERR_INVALID_ARGS);

  // fdio_open3_at should take ownership of the request handle even on failure.
  zx_signals_t pending;
  ASSERT_OK(h4.wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite_past(), &pending));
  ASSERT_TRUE((pending & ZX_CHANNEL_PEER_CLOSED) != 0);
}

TEST_F(DirectoryTest, FstatatRequestsAttributesInOpen) {
  namespace fio = fuchsia_io;

  class NodeServer final : public fidl::testing::WireTestBase<fio::Node> {
   public:
    void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) final {
      ADD_FAILURE("%s should not be called on Node during fstatat", name.c_str());
      completer.Close(ZX_ERR_NOT_SUPPORTED);
    }

    void Close(CloseCompleter::Sync& completer) final {
      completer.ReplySuccess();
      completer.Close(ZX_OK);
    }
  };

  class DirServer final : public fidl::testing::WireTestBase<fio::Directory> {
   public:
    explicit DirServer(async_dispatcher_t* dispatcher) : dispatcher_(dispatcher) {}

    void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) final {
      ADD_FAILURE("%s should not be called", name.c_str());
      completer.Close(ZX_ERR_NOT_SUPPORTED);
    }

    void Query(QueryCompleter::Sync& completer) final {
      const std::string_view kProtocol = fidl::DiscoverableProtocolName<fio::Directory>;
      uint8_t* data = reinterpret_cast<uint8_t*>(const_cast<char*>(kProtocol.data()));
      completer.Reply(fidl::VectorView<uint8_t>::FromExternal(data, kProtocol.size()));
    }

    void Close(CloseCompleter::Sync& completer) final {
      completer.ReplySuccess();
      completer.Close(ZX_OK);
    }

    void Open(OpenRequestView request, OpenCompleter::Sync& completer) final {
      open_called_.store(true, std::memory_order_release);
      EXPECT_EQ(request->path.get(), "file");
      EXPECT_TRUE(request->flags & fio::Flags::kProtocolNode);
      EXPECT_TRUE(request->flags & fio::Flags::kPermGetAttributes);
      EXPECT_TRUE(request->flags & fio::Flags::kFlagSendRepresentation);
      ASSERT_TRUE(request->options.has_attributes());
      constexpr fio::NodeAttributesQuery kExpectedQuery =
          fio::NodeAttributesQuery::kProtocols | fio::NodeAttributesQuery::kAbilities |
          fio::NodeAttributesQuery::kId | fio::NodeAttributesQuery::kContentSize |
          fio::NodeAttributesQuery::kStorageSize | fio::NodeAttributesQuery::kLinkCount |
          fio::NodeAttributesQuery::kModificationTime | fio::NodeAttributesQuery::kChangeTime |
          fio::NodeAttributesQuery::kMode;
      EXPECT_EQ(request->options.attributes(), kExpectedQuery);

      fidl::Arena arena;
      auto mutable_attrs = fio::wire::MutableNodeAttributes::Builder(arena)
                               .modification_time(ZX_SEC(123) + 456)
                               .mode(S_IFREG | 0644)
                               .Build();
      auto immutable_attrs = fio::wire::ImmutableNodeAttributes::Builder(arena)
                                 .protocols(fio::NodeProtocolKinds::kFile)
                                 .id(42)
                                 .content_size(1234)
                                 .storage_size(4096)
                                 .link_count(2)
                                 .change_time(ZX_SEC(789) + 101)
                                 .Build();
      fio::wire::NodeAttributes2 attrs{
          .mutable_attributes = mutable_attrs,
          .immutable_attributes = immutable_attrs,
      };
      auto node_info = fio::wire::NodeInfo::Builder(arena).attributes(attrs).Build();
      auto representation = fio::wire::Representation::WithNode(arena, node_info);

      fidl::ServerEnd<fio::Node> node_server_end(std::move(request->object));
      auto binding = fidl::BindServer(dispatcher_, std::move(node_server_end), &node_server_);
      ASSERT_OK(fidl::WireSendEvent(binding)->OnRepresentation(std::move(representation)).status());
    }

    bool open_called() const { return open_called_.load(std::memory_order_acquire); }

   private:
    async_dispatcher_t* dispatcher_;
    NodeServer node_server_;
    std::atomic<bool> open_called_ = false;
  };

  async::Loop loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  ASSERT_OK(loop.StartThread("fstatat-open-attrs-test"));

  DirServer dir_server(loop.dispatcher());
  auto shutdown_loop = fit::defer([&loop] { loop.Shutdown(); });
  auto [client, server] = fidl::Endpoints<fio::Directory>::Create();
  fidl::BindServer(loop.dispatcher(), std::move(server), &dir_server);

  fbl::unique_fd dir_fd;
  ASSERT_OK(fdio_fd_create(client.TakeChannel().release(), dir_fd.reset_and_get_address()));

  struct stat s = {};
  ASSERT_EQ(fstatat(dir_fd.get(), "file", &s, 0), 0, "%s", strerror(errno));
  EXPECT_TRUE(dir_server.open_called());
  EXPECT_EQ(s.st_ino, 42u);
  EXPECT_EQ(s.st_size, 1234);
  EXPECT_EQ(s.st_blocks, 4096 / 512);
  EXPECT_EQ(s.st_nlink, 2u);
  EXPECT_EQ(s.st_mode, static_cast<mode_t>(S_IFREG | 0644));
  EXPECT_EQ(s.st_mtim.tv_sec, 123);
  EXPECT_EQ(s.st_mtim.tv_nsec, 456);
  EXPECT_EQ(s.st_ctim.tv_sec, 789);
  EXPECT_EQ(s.st_ctim.tv_nsec, 101);
}

TEST_F(DirectoryTest, FstatatFallsBackToGetAttributesWhenOpenOmitsAttributes) {
  namespace fio = fuchsia_io;

  class NodeServer final : public fidl::testing::WireTestBase<fio::Node> {
   public:
    void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) final {
      ADD_FAILURE("%s should not be called on Node", name.c_str());
      completer.Close(ZX_ERR_NOT_SUPPORTED);
    }

    void GetAttributes(GetAttributesRequestView request,
                       GetAttributesCompleter::Sync& completer) final {
      get_attributes_called_.store(true, std::memory_order_release);
      fidl::Arena arena;
      auto mutable_attrs =
          fio::wire::MutableNodeAttributes::Builder(arena).mode(S_IFREG | 0644).Build();
      auto immutable_attrs = fio::wire::ImmutableNodeAttributes::Builder(arena)
                                 .protocols(fio::NodeProtocolKinds::kFile)
                                 .id(42)
                                 .content_size(1234)
                                 .Build();
      completer.ReplySuccess(mutable_attrs, immutable_attrs);
    }

    void Close(CloseCompleter::Sync& completer) final {
      completer.ReplySuccess();
      completer.Close(ZX_OK);
    }

    bool get_attributes_called() const {
      return get_attributes_called_.load(std::memory_order_acquire);
    }

   private:
    std::atomic<bool> get_attributes_called_ = false;
  };

  class DirServer final : public fidl::testing::WireTestBase<fio::Directory> {
   public:
    explicit DirServer(async_dispatcher_t* dispatcher) : dispatcher_(dispatcher) {}

    void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) final {
      ADD_FAILURE("%s should not be called", name.c_str());
      completer.Close(ZX_ERR_NOT_SUPPORTED);
    }

    void Query(QueryCompleter::Sync& completer) final {
      const std::string_view kProtocol = fidl::DiscoverableProtocolName<fio::Directory>;
      uint8_t* data = reinterpret_cast<uint8_t*>(const_cast<char*>(kProtocol.data()));
      completer.Reply(fidl::VectorView<uint8_t>::FromExternal(data, kProtocol.size()));
    }

    void Close(CloseCompleter::Sync& completer) final {
      completer.ReplySuccess();
      completer.Close(ZX_OK);
    }

    void Open(OpenRequestView request, OpenCompleter::Sync& completer) final {
      const int call = open_count_.fetch_add(1, std::memory_order_acq_rel);
      if (call == 0) {
        EXPECT_TRUE(request->options.has_attributes());
      } else {
        EXPECT_FALSE(request->options.has_attributes());
      }

      fidl::Arena arena;
      auto node_info = fio::wire::NodeInfo::Builder(arena).Build();
      auto representation = fio::wire::Representation::WithNode(arena, node_info);

      fidl::ServerEnd<fio::Node> node_server_end(std::move(request->object));
      auto binding = fidl::BindServer(dispatcher_, std::move(node_server_end), &node_server_);
      ASSERT_OK(fidl::WireSendEvent(binding)->OnRepresentation(std::move(representation)).status());
    }

    int open_count() const { return open_count_.load(std::memory_order_acquire); }
    const NodeServer& node_server() const { return node_server_; }

   private:
    async_dispatcher_t* dispatcher_;
    NodeServer node_server_;
    std::atomic<int> open_count_ = 0;
  };

  async::Loop loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  ASSERT_OK(loop.StartThread("fstatat-fallback-test"));

  DirServer dir_server(loop.dispatcher());
  auto shutdown_loop = fit::defer([&loop] { loop.Shutdown(); });
  auto [client, server] = fidl::Endpoints<fio::Directory>::Create();
  fidl::BindServer(loop.dispatcher(), std::move(server), &dir_server);

  fbl::unique_fd dir_fd;
  ASSERT_OK(fdio_fd_create(client.TakeChannel().release(), dir_fd.reset_and_get_address()));

  struct stat s = {};
  ASSERT_EQ(fstatat(dir_fd.get(), "file", &s, 0), 0, "%s", strerror(errno));
  EXPECT_EQ(dir_server.open_count(), 2);
  EXPECT_TRUE(dir_server.node_server().get_attributes_called());
  EXPECT_EQ(s.st_ino, 42u);
  EXPECT_EQ(s.st_size, 1234);
  EXPECT_EQ(s.st_mode, static_cast<mode_t>(S_IFREG | 0644));
}

}  // namespace
