// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/zxdb/debug_adapter/handlers/request_sym_stat.h"

#include <cstdint>
#include <filesystem>
#include <fstream>
#include <memory>
#include <string>
#include <utility>

#include <gtest/gtest.h>

#include "src/developer/debug/zxdb/client/download_manager.h"
#include "src/developer/debug/zxdb/client/mock_symbol_server.h"
#include "src/developer/debug/zxdb/client/process.h"
#include "src/developer/debug/zxdb/client/session.h"
#include "src/developer/debug/zxdb/client/system.h"
#include "src/developer/debug/zxdb/common/host_util.h"
#include "src/developer/debug/zxdb/common/scoped_temp_file.h"
#include "src/developer/debug/zxdb/common/scoped_test_env.h"
#include "src/developer/debug/zxdb/debug_adapter/context_test.h"
#include "src/developer/debug/zxdb/symbols/build_id_index.h"
#include "src/developer/debug/zxdb/symbols/mock_module_symbols.h"
#include "src/developer/debug/zxdb/symbols/module_symbol_status.h"
#include "src/developer/debug/zxdb/symbols/system_symbols.h"

namespace zxdb {

namespace {

class StatusMockModuleSymbols : public MockModuleSymbols {
 public:
  ModuleSymbolStatus GetStatus() const override {
    ModuleSymbolStatus status = MockModuleSymbols::GetStatus();
    status.symbol_file = symbol_file_;
    status.files_indexed = files_indexed_;
    status.functions_indexed = functions_indexed_;
    return status;
  }

 private:
  FRIEND_MAKE_REF_COUNTED(StatusMockModuleSymbols);

  StatusMockModuleSymbols(const std::string& name, const std::string& build_id,
                          std::string symbol_file, size_t files_indexed, size_t functions_indexed)
      : MockModuleSymbols(name, build_id, true),
        symbol_file_(std::move(symbol_file)),
        files_indexed_(files_indexed),
        functions_indexed_(functions_indexed) {}

  std::string symbol_file_;
  size_t files_indexed_;
  size_t functions_indexed_;
};

class RequestSymStatTest : public DebugAdapterContextTest {};

TEST_F(RequestSymStatTest, IndexStatusWithoutProcess) {
  InitializeDebugging();

  ScopedTempFile temp_file;
  {
    std::ofstream out(temp_file.name());
    ASSERT_TRUE(out.is_open());
    out << "deadbeef /path/to/deadbeef.debug\n";
    out << "cafebabe /path/to/cafebabe.debug\n";
  }

  BuildIDIndex& index = context().session()->system().GetSymbols()->build_id_index();
  index.ClearAll();

  // Empty symbol index returns an empty indexStatus list.
  {
    dap::ZxdbSymStatRequest empty_request;
    auto empty_response = client().send(empty_request);
    context().OnStreamReadable();
    RunClient();
    auto empty_got = empty_response.get();
    EXPECT_FALSE(empty_got.error);
    EXPECT_TRUE(empty_got.response.indexStatus.empty());
    EXPECT_TRUE(empty_got.response.modules.empty());
  }

  index.AddIdsTxt(temp_file.name());
  index.AddBuildIdDir("/fake/build-id-dir");
  index.EntryForBuildID("missing_build_id");
  ASSERT_TRUE(index.build_id_to_files().contains("missing_build_id"));

  dap::ZxdbSymStatRequest request;
  auto response = client().send(request);
  context().OnStreamReadable();
  RunClient();

  auto got = response.get();
  EXPECT_FALSE(got.error);
  EXPECT_FALSE(index.build_id_to_files().contains("missing_build_id"));
  ASSERT_EQ(got.response.indexStatus.size(), 2u);
  EXPECT_EQ(got.response.indexStatus[0].sourcePath, temp_file.name());
  EXPECT_FALSE(got.response.indexStatus[0].isFolder);
  EXPECT_EQ(got.response.indexStatus[0].filesIndexed, 2);
  EXPECT_EQ(got.response.indexStatus[1].sourcePath, "/fake/build-id-dir");
  EXPECT_TRUE(got.response.indexStatus[1].isFolder);
  EXPECT_EQ(got.response.indexStatus[1].filesIndexed, 0);
  EXPECT_TRUE(got.response.modules.empty());
}

TEST_F(RequestSymStatTest, ProcessModulesSortedByBaseAndDownloadingState) {
  ScopedTestEnv env;
  const std::filesystem::path fake_home =
      std::filesystem::path(GetSelfPath()).parent_path() / "test_data" / "zxdb" / "fake_home";
  ASSERT_EQ(env.Set("HOME", fake_home), 0);
  env.Unset("XDG_CACHE_HOME");
  env.Unset("GCE_METADATA_HOST");

  InitializeDebugging();

  auto server = std::make_unique<MockSymbolServer>(context().session(), "gs://fake-bucket");
  server->InitForTest();
  context().session()->system().InjectSymbolServerForTesting(std::move(server));

  Process* process = InjectProcess(kProcessKoid);
  RunClient();

  dap::ZxdbSymStatRequest request;
  request.processId = static_cast<int64_t>(kProcessKoid);

  // Process with no modules loaded returns an empty modules list.
  {
    auto empty_response = client().send(request);
    context().OnStreamReadable();
    RunClient();
    auto empty_got = empty_response.get();
    EXPECT_FALSE(empty_got.error);
    EXPECT_TRUE(empty_got.response.modules.empty());
  }

  // Inject modules out of load-address order (including zero and high-bit 64-bit addresses) to
  // verify ascending uint64_t load-address ordering and signed-64 two's-complement conversion.
  constexpr uint64_t kHighBitBase = 0xffffffff80002000ULL;
  auto high_module = fxl::MakeRefCounted<StatusMockModuleSymbols>("high.so", "build_id_high",
                                                                  "/path/to/high.debug", 12u, 34u);
  auto mid_module = fxl::MakeRefCounted<StatusMockModuleSymbols>("mid.so", "build_id_mid",
                                                                 "/path/to/mid.debug", 5u, 10u);
  auto kernel_module = fxl::MakeRefCounted<StatusMockModuleSymbols>(
      "kernel.elf", "build_id_kernel", "/path/to/kernel.debug", 1u, 2u);
  auto zero_module = fxl::MakeRefCounted<MockModuleSymbols>("zero.so", "build_id_zero", false);
  InjectModule(process, high_module, "high.so", 0x300000, "build_id_high");
  InjectMockModule(process, 0x100000, "build_id_low", false);
  InjectModule(process, kernel_module, "kernel.elf", kHighBitBase, "build_id_kernel");
  InjectModule(process, mid_module, "mid.so", 0x200000, "build_id_mid");
  InjectModule(process, zero_module, "zero.so", 0, "build_id_zero");
  context().session()->system().GetDownloadManager()->InjectDownloadForTesting("build_id_low");

  auto response = client().send(request);
  context().OnStreamReadable();
  RunClient();

  auto got = response.get();
  EXPECT_FALSE(got.error);
  ASSERT_EQ(got.response.modules.size(), 5u);

  EXPECT_EQ(got.response.modules[0].base, 0);
  EXPECT_EQ(got.response.modules[0].buildId, "build_id_zero");
  EXPECT_FALSE(got.response.modules[0].symbolsLoaded);
  EXPECT_FALSE(got.response.modules[0].isDownloading);

  EXPECT_EQ(got.response.modules[1].base, 0x100000);
  EXPECT_EQ(got.response.modules[1].buildId, "build_id_low");
  EXPECT_FALSE(got.response.modules[1].symbolsLoaded);
  EXPECT_TRUE(got.response.modules[1].isDownloading);
  EXPECT_TRUE(got.response.modules[1].symbolFile.empty());
  EXPECT_EQ(got.response.modules[1].filesIndexed, 0);
  EXPECT_EQ(got.response.modules[1].functionsIndexed, 0);

  EXPECT_EQ(got.response.modules[2].name, "mid.so");
  EXPECT_EQ(got.response.modules[2].base, 0x200000);
  EXPECT_EQ(got.response.modules[2].buildId, "build_id_mid");
  EXPECT_TRUE(got.response.modules[2].symbolsLoaded);
  EXPECT_FALSE(got.response.modules[2].isDownloading);
  EXPECT_EQ(got.response.modules[2].symbolFile, "/path/to/mid.debug");
  EXPECT_EQ(got.response.modules[2].filesIndexed, 5);
  EXPECT_EQ(got.response.modules[2].functionsIndexed, 10);

  EXPECT_EQ(got.response.modules[3].name, "high.so");
  EXPECT_EQ(got.response.modules[3].base, 0x300000);
  EXPECT_EQ(got.response.modules[3].buildId, "build_id_high");
  EXPECT_TRUE(got.response.modules[3].symbolsLoaded);
  EXPECT_FALSE(got.response.modules[3].isDownloading);
  EXPECT_EQ(got.response.modules[3].symbolFile, "/path/to/high.debug");
  EXPECT_EQ(got.response.modules[3].filesIndexed, 12);
  EXPECT_EQ(got.response.modules[3].functionsIndexed, 34);

  EXPECT_EQ(got.response.modules[4].name, "kernel.elf");
  EXPECT_EQ(got.response.modules[4].base, static_cast<int64_t>(kHighBitBase));
  EXPECT_EQ(got.response.modules[4].buildId, "build_id_kernel");
  EXPECT_TRUE(got.response.modules[4].symbolsLoaded);

  context().session()->system().GetDownloadManager()->AbandonTestingDownload("build_id_low");

  auto response_after = client().send(request);
  context().OnStreamReadable();
  RunClient();

  auto got_after = response_after.get();
  EXPECT_FALSE(got_after.error);
  ASSERT_EQ(got_after.response.modules.size(), 5u);
  EXPECT_FALSE(got_after.response.modules[1].isDownloading);
}

TEST_F(RequestSymStatTest, ClearsFailedDownloads) {
  ScopedTestEnv env;
  const std::filesystem::path fake_home =
      std::filesystem::path(GetSelfPath()).parent_path() / "test_data" / "zxdb" / "fake_home";
  ASSERT_EQ(env.Set("HOME", fake_home), 0);
  env.Unset("XDG_CACHE_HOME");
  env.Unset("GCE_METADATA_HOST");

  InitializeDebugging();

  constexpr char kMissingBuildId[] = "missing_build_id";
  size_t fetch_count = 0;
  auto server = std::make_unique<MockSymbolServer>(context().session(), "gs://fake-bucket");
  server->on_fetch = [&fetch_count, kMissingBuildId](const std::string& build_id,
                                                     DebugSymbolFileType,
                                                     SymbolServer::FetchCallback cb) {
    if (build_id == kMissingBuildId) {
      fetch_count++;
    }
    cb(Err(ErrType::kNotFound), "");
  };
  server->InitForTest();
  ASSERT_EQ(SymbolServer::State::kReady, server->state());
  context().session()->system().InjectSymbolServerForTesting(std::move(server));

  DownloadManager* download_manager = context().session()->system().GetDownloadManager();
  download_manager->RequestDownload(kMissingBuildId, DebugSymbolFileType::kDebugInfo);
  EXPECT_TRUE(download_manager->HasDownload(kMissingBuildId));
  loop().RunUntilNoTasks();
  EXPECT_EQ(1u, fetch_count);

  // zxdb.SymStat clears the negative download cache so retries proceed.
  {
    dap::ZxdbSymStatRequest request;
    auto response = client().send(request);
    context().OnStreamReadable();
    RunClient();
    EXPECT_FALSE(response.get().error);
  }
  download_manager->RequestDownload(kMissingBuildId, DebugSymbolFileType::kDebugInfo);
  EXPECT_TRUE(download_manager->HasDownload(kMissingBuildId));
  loop().RunUntilNoTasks();
  EXPECT_EQ(2u, fetch_count);
}

TEST_F(RequestSymStatTest, ProcessNotFound) {
  InitializeDebugging();

  InjectProcess(kProcessKoid);
  RunClient();

  dap::ZxdbSymStatRequest request;
  request.processId = 9999999;
  auto response = client().send(request);
  context().OnStreamReadable();
  RunClient();

  auto got = response.get();
  EXPECT_TRUE(got.error);
  EXPECT_EQ(got.error.message, "Process not found");
}

TEST_F(RequestSymStatTest, InvalidPid) {
  InitializeDebugging();

  {
    dap::ZxdbSymStatRequest request;
    request.processId = 0;
    auto response = client().send(request);
    context().OnStreamReadable();
    RunClient();

    auto got = response.get();
    EXPECT_TRUE(got.error);
    EXPECT_EQ(got.error.message, "PID must be positive");
  }

  {
    dap::ZxdbSymStatRequest request;
    request.processId = -5;
    auto response = client().send(request);
    context().OnStreamReadable();
    RunClient();

    auto got = response.get();
    EXPECT_TRUE(got.error);
    EXPECT_EQ(got.error.message, "PID must be positive");
  }
}

}  // namespace

}  // namespace zxdb
