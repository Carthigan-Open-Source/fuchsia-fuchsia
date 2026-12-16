// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/block/bin/lsblk/lsblk.h"

#include <fidl/fuchsia.hardware.skipblock/cpp/wire_test_base.h>
#include <fidl/fuchsia.storage.block/cpp/wire_test_base.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/async_patterns/testing/cpp/dispatcher_bound.h>
#include <zircon/hw/gpt.h>

#include <cstdint>
#include <optional>
#include <sstream>
#include <string>
#include <vector>

#include <gtest/gtest.h>

namespace lsblk {
namespace {

// A fake block device. Each method fails with ZX_ERR_NOT_SUPPORTED until its setter is called.
class FakeBlockServer final : public fidl::testing::WireTestBase<fuchsia_storage_block::Block> {
 public:
  FakeBlockServer(async_dispatcher_t* dispatcher,
                  fidl::ServerEnd<fuchsia_storage_block::Block> server_end)
      : binding_(dispatcher, std::move(server_end), this, fidl::kIgnoreBindingClosure) {}

  void set_info(fuchsia_storage_block::wire::BlockInfo info) { info_ = info; }
  void set_type_guid(fuchsia_storage_block::wire::Guid type_guid) {
    type_guid_ = type_guid;
    type_guid_status_ = ZX_OK;
  }
  void set_null_type_guid() {
    type_guid_.reset();
    type_guid_status_ = ZX_OK;
  }
  void set_name(std::string name) { name_ = std::move(name); }

  void GetInfo(GetInfoCompleter::Sync& completer) override {
    if (info_.has_value()) {
      completer.ReplySuccess(*info_);
    } else {
      completer.ReplyError(ZX_ERR_NOT_SUPPORTED);
    }
  }

  void GetTypeGuid(GetTypeGuidCompleter::Sync& completer) override {
    if (type_guid_.has_value()) {
      completer.Reply(
          ZX_OK, fidl::ObjectView<fuchsia_storage_block::wire::Guid>::FromExternal(&*type_guid_));
    } else {
      completer.Reply(type_guid_status_, nullptr);
    }
  }

  void GetName(GetNameCompleter::Sync& completer) override {
    if (name_.has_value()) {
      completer.Reply(ZX_OK, fidl::StringView::FromExternal(*name_));
    } else {
      completer.Reply(ZX_ERR_NOT_SUPPORTED, {});
    }
  }

  void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) override {
    ADD_FAILURE() << "unexpected call to " << name;
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

 private:
  fidl::ServerBinding<fuchsia_storage_block::Block> binding_;
  std::optional<fuchsia_storage_block::wire::BlockInfo> info_;
  std::optional<fuchsia_storage_block::wire::Guid> type_guid_;
  zx_status_t type_guid_status_ = ZX_ERR_NOT_SUPPORTED;
  std::optional<std::string> name_;
};

// A fake skip-block device. GetPartitionInfo() fails with ZX_ERR_NOT_SUPPORTED until
// set_partition_info() is called.
class FakeSkipBlockServer final
    : public fidl::testing::WireTestBase<fuchsia_hardware_skipblock::SkipBlock> {
 public:
  FakeSkipBlockServer(async_dispatcher_t* dispatcher,
                      fidl::ServerEnd<fuchsia_hardware_skipblock::SkipBlock> server_end)
      : binding_(dispatcher, std::move(server_end), this, fidl::kIgnoreBindingClosure) {}

  void set_partition_info(fuchsia_hardware_skipblock::wire::PartitionInfo partition_info) {
    partition_info_ = partition_info;
  }

  void GetPartitionInfo(GetPartitionInfoCompleter::Sync& completer) override {
    if (partition_info_.has_value()) {
      completer.Reply(ZX_OK, *partition_info_);
    } else {
      completer.Reply(ZX_ERR_NOT_SUPPORTED, {});
    }
  }

  void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) override {
    ADD_FAILURE() << "unexpected call to " << name;
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

 private:
  fidl::ServerBinding<fuchsia_hardware_skipblock::SkipBlock> binding_;
  std::optional<fuchsia_hardware_skipblock::wire::PartitionInfo> partition_info_;
};

class LsblkTest : public ::testing::Test {
 public:
  LsblkTest() {
    EXPECT_EQ(loop_.StartThread("lsblk-test-loop"), ZX_OK);

    auto [block_client, block_server] = fidl::Endpoints<fuchsia_storage_block::Block>::Create();
    block_client_ = std::move(block_client);
    block_server_.emplace(async_patterns::PassDispatcher, std::move(block_server));

    auto [skip_block_client, skip_block_server] =
        fidl::Endpoints<fuchsia_hardware_skipblock::SkipBlock>::Create();
    skip_block_client_ = std::move(skip_block_client);
    skip_block_server_.emplace(async_patterns::PassDispatcher, std::move(skip_block_server));

    // Wait for both servers to bind on the loop thread before the test body or teardown runs.
    block_server_.SyncCall([](FakeBlockServer*) {});
    skip_block_server_.SyncCall([](FakeSkipBlockServer*) {});
  }

 protected:
  void SetBlockInfo(fuchsia_storage_block::wire::BlockInfo info) {
    block_server_.SyncCall(&FakeBlockServer::set_info, info);
  }

  void SetTypeGuid(fuchsia_storage_block::wire::Guid type_guid) {
    block_server_.SyncCall(&FakeBlockServer::set_type_guid, type_guid);
  }

  void SetNullTypeGuid() { block_server_.SyncCall(&FakeBlockServer::set_null_type_guid); }

  void SetName(std::string name) {
    block_server_.SyncCall(&FakeBlockServer::set_name, std::move(name));
  }

  void SetPartitionInfo(fuchsia_hardware_skipblock::wire::PartitionInfo partition_info) {
    skip_block_server_.SyncCall(&FakeSkipBlockServer::set_partition_info, partition_info);
  }

  std::string FormatRow(const std::string& source = "") {
    return FormatBlockDevice("000", block_client_, source);
  }

  std::string FormatSkipBlockRow(const std::string& topological_path) {
    return FormatSkipBlockDevice("000", skip_block_client_, topological_path);
  }

  // Splits |row| at whitespace. An empty column produces no word.
  static std::vector<std::string> Words(const std::string& row) {
    std::istringstream stream(row);
    std::vector<std::string> words;
    std::string word;
    while (stream >> word) {
      words.push_back(std::move(word));
    }
    return words;
  }

 private:
  async::Loop loop_{&kAsyncLoopConfigNoAttachToCurrentThread};
  async_patterns::TestDispatcherBound<FakeBlockServer> block_server_{loop_.dispatcher()};
  async_patterns::TestDispatcherBound<FakeSkipBlockServer> skip_block_server_{loop_.dispatcher()};
  fidl::ClientEnd<fuchsia_storage_block::Block> block_client_;
  fidl::ClientEnd<fuchsia_hardware_skipblock::SkipBlock> skip_block_client_;
};

TEST_F(LsblkTest, PrintsAllColumns) {
  SetBlockInfo({
      .block_count = 2048,
      .block_size = 512,
      .flags = fuchsia_storage_block::wire::DeviceFlag::kReadonly |
               fuchsia_storage_block::wire::DeviceFlag::kRemovable,
  });
  SetTypeGuid({.value = GUID_FVM_VALUE});
  SetName("fvm");

  const std::string expected =
      "000 "                           // ID
      "  1M "                          // SIZE, 4 wide, right-aligned
      "fuchsia-fvm      "              // TYPE, 16 wide (11 chars + 5 pad + 1 separator)
      "fvm                  "          // LABEL, 20 wide (3 chars + 17 pad + 1 separator)
      "RO RE  "                        // FLAGS, 6 wide (6 chars + 1 separator)
      "/dev/sys/platform/ram-disk\n";  // DEVICE
  EXPECT_EQ(FormatRow("/dev/sys/platform/ram-disk"), expected);
}

TEST_F(LsblkTest, LeavesColumnsEmptyWhenDeviceReportsNothing) {
  const std::string expected =
      "000 "                   // ID
      "     "                  // SIZE, 4 pad + 1 separator
      "                 "      // TYPE, 16 pad + 1 separator
      "                     "  // LABEL, 20 pad + 1 separator
      "       "                // FLAGS, 6 pad + 1 separator
      "\n";                    // DEVICE
  EXPECT_EQ(FormatRow(), expected);
}

TEST_F(LsblkTest, LeavesColumnsEmptyWhenTransportCloses) {
  auto [block_client, block_server] = fidl::Endpoints<fuchsia_storage_block::Block>::Create();
  block_server.reset();
  const std::vector<std::string> expected_block = {"000", "/source"};
  EXPECT_EQ(Words(FormatBlockDevice("000", block_client, "/source")), expected_block);

  auto [skip_client, skip_server] =
      fidl::Endpoints<fuchsia_hardware_skipblock::SkipBlock>::Create();
  skip_server.reset();
  const std::vector<std::string> expected_skip = {"000", "/dev/sys/platform/nand/skip-block"};
  EXPECT_EQ(Words(FormatSkipBlockDevice("000", skip_client, "/dev/sys/platform/nand/skip-block")),
            expected_skip);
}

TEST_F(LsblkTest, FormatsSizeInLargestWholeUnit) {
  struct TestCase {
    uint32_t block_size;
    uint64_t block_count;
    const char* expected;
  };
  const TestCase kCases[] = {
      {.block_size = 512, .block_count = 0, .expected = "0"},
      {.block_size = 512, .block_count = 1, .expected = "512"},
      {.block_size = 1, .block_count = 1023, .expected = "1023"},
      {.block_size = 512, .block_count = 2, .expected = "1K"},
      {.block_size = 1024, .block_count = 1023, .expected = "1023K"},
      {.block_size = 1024, .block_count = 1024, .expected = "1M"},
      {.block_size = 4096, .block_count = uint64_t{1} << 18u, .expected = "1G"},
      {.block_size = 4096, .block_count = uint64_t{1} << 28u, .expected = "1T"},
      {.block_size = 4096, .block_count = uint64_t{1} << 39u, .expected = "2048T"},
      {.block_size = 1, .block_count = UINT64_MAX, .expected = "16777215T"},
  };

  for (const TestCase& tc : kCases) {
    SetBlockInfo({
        .block_count = tc.block_count,
        .block_size = tc.block_size,
    });
    const std::vector<std::string> expected = {"000", tc.expected};
    EXPECT_EQ(Words(FormatRow()), expected);
  }
}

TEST_F(LsblkTest, PrintsReadOnlyAndRemovableFlags) {
  using fuchsia_storage_block::wire::DeviceFlag;
  struct TestCase {
    DeviceFlag flags;
    std::vector<std::string> expected;
  };
  const TestCase kCases[] = {
      {.flags = DeviceFlag{}, .expected = {"000", "512"}},
      {.flags = DeviceFlag::kReadonly, .expected = {"000", "512", "RO"}},
      {.flags = DeviceFlag::kRemovable, .expected = {"000", "512", "RE"}},
      {
          .flags = DeviceFlag::kReadonly | DeviceFlag::kRemovable,
          .expected = {"000", "512", "RO", "RE"},
      },
      {.flags = DeviceFlag::kTrimSupport | DeviceFlag::kFuaSupport, .expected = {"000", "512"}},
  };

  for (const TestCase& tc : kCases) {
    SetBlockInfo({
        .block_count = 1,
        .block_size = 512,
        .flags = tc.flags,
    });
    EXPECT_EQ(Words(FormatRow()), tc.expected);
  }
}

TEST_F(LsblkTest, LeavesTypeEmptyForUnknownTypeGuid) {
  SetBlockInfo({
      .block_count = 1,
      .block_size = 512,
  });
  SetTypeGuid({.value = {0x11}});
  SetName("data");

  const std::vector<std::string> expected = {"000", "512", "data", "/source"};
  EXPECT_EQ(Words(FormatRow("/source")), expected);
}

TEST_F(LsblkTest, LeavesTypeEmptyWhenTypeGuidIsNull) {
  SetBlockInfo({
      .block_count = 1,
      .block_size = 512,
  });
  SetNullTypeGuid();
  SetName("data");

  const std::vector<std::string> expected = {"000", "512", "data", "/source"};
  EXPECT_EQ(Words(FormatRow("/source")), expected);
}

TEST_F(LsblkTest, PrintsSkipBlockSizeTypeAndPath) {
  SetPartitionInfo({
      .partition_guid = GUID_ZIRCON_A_VALUE,
      .block_size_bytes = 4096,
      .partition_block_count = 256,
  });

  const std::string expected =
      "000 "                                  // ID
      "  1M "                                 // SIZE, 4 wide, right-aligned
      "zircon-a         "                     // TYPE, 16 wide (8 chars + 8 pad + 1 separator)
      "                     "                 // LABEL, 20 pad + 1 separator
      "       "                               // FLAGS, 6 pad + 1 separator
      "/dev/sys/platform/nand/skip-block\n";  // DEVICE
  EXPECT_EQ(FormatSkipBlockRow("/dev/sys/platform/nand/skip-block"), expected);
}

TEST_F(LsblkTest, LeavesSkipBlockSizeAndTypeEmptyWithoutPartitionInfo) {
  const std::vector<std::string> expected = {"000", "/dev/sys/platform/nand/skip-block"};
  EXPECT_EQ(Words(FormatSkipBlockRow("/dev/sys/platform/nand/skip-block")), expected);
}

}  // namespace
}  // namespace lsblk
