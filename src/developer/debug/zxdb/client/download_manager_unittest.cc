// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/zxdb/client/download_manager.h"

#include <random>
#include <vector>

#include <gtest/gtest.h>

#include "src/developer/debug/shared/logging/logging.h"
#include "src/developer/debug/zxdb/client/download_observer.h"
#include "src/developer/debug/zxdb/client/mock_symbol_server.h"
#include "src/developer/debug/zxdb/client/process.h"
#include "src/developer/debug/zxdb/client/process_impl.h"
#include "src/developer/debug/zxdb/client/remote_api_test.h"
#include "src/developer/debug/zxdb/client/session.h"
#include "src/developer/debug/zxdb/common/host_util.h"
#include "src/developer/debug/zxdb/common/scoped_test_env.h"
#include "src/developer/debug/zxdb/symbols/loaded_module_symbols.h"
#include "src/developer/debug/zxdb/symbols/mock_module_symbols.h"
#include "src/developer/debug/zxdb/symbols/module_symbols.h"
#include "src/developer/debug/zxdb/symbols/process_symbols.h"
#include "src/lib/fxl/memory/ref_ptr.h"

namespace zxdb {

namespace {

constexpr char kPublicBuildId1[] = "abc123";
constexpr char kPublicBuildId2[] = "deadbeef";
constexpr char kPrivateBuildId1[] = "fed098";
constexpr char kPrivateBuildId2[] = "fee567";

class DownloadManagerTest : public DownloadObserver, public RemoteAPITest {
 public:
  DownloadManagerTest() {
    static auto fake_home =
        std::filesystem::path(GetSelfPath()).parent_path() / "test_data" / "zxdb" / "fake_home";

    test_env_.Set("HOME", fake_home.string());
    test_env_.Unset("XDG_CACHE_HOME");
    test_env_.Unset("GCE_METADATA_HOST");
  }
  ~DownloadManagerTest() = default;

  size_t succeeded() const { return downloads_succeeded_; }

  size_t failed() const { return downloads_failed_; }

  size_t fetch_count(const std::string& build_id) const {
    auto it = fetch_counts_.find(build_id);
    return it != fetch_counts_.end() ? it->second : 0;
  }

  DownloadManager* DownloadManager() { return session().system().GetDownloadManager(); }

  // Notably, this is different from |RemoteAPITest::InjectModule| by explicitly
  // *not* injecting the modules into the system symbols cache. Instead this
  // class's |OnFetch| method will insert the newly "downloaded" modules into
  // SystemSymbols.
  void InjectModulesToProcess(
      const std::map<std::string, std::pair<uint64_t, fxl::RefPtr<ModuleSymbols>>>& mods) {
    std::vector<debug_ipc::Module> modules;

    for (const auto& it : mods) {
      debug_ipc::Module module;
      module.build_id = it.first;
      module.base = it.second.first;
      module.name = it.first + "_mock_module.so";
      module_map_[it.first] = it.second.second;
      modules.push_back(module);
    }

    // Need to convert to an actual ProcessImpl.
    ProcessImpl* process_impl = session().system().ProcessImplFromKoid(process_->GetKoid());
    FX_CHECK(process_impl);
    process_impl->OnModules(modules);
  }

  void MakeServersUnreachable() {
    mock_public_server_->ForceUnreachable();
    mock_private_server_->ForceUnreachable();
  }

  void RegisterModule(const std::string& build_id, fxl::RefPtr<ModuleSymbols> module) {
    module_map_[build_id] = std::move(module);
  }

 protected:
  void SetUp() override {
    RemoteAPITest::SetUp();

    session().AddDownloadObserver(this);

    process_ = InjectProcess(0x1234);

    // Create the non-authenticated server. This will report as ready immediately to
    // DownloadManager.
    auto server =
        std::make_unique<MockSymbolServer>(&session(), "https://debuginfod.fake.server.net");
    mock_public_server_ = server.get();

    mock_public_server_->on_fetch = [this](const std::string& build_id,
                                           DebugSymbolFileType file_type,
                                           SymbolServer::FetchCallback cb) mutable {
      std::set<std::string> build_ids = {kPublicBuildId1, kPublicBuildId2};
      OnFetch(build_ids, build_id, file_type, std::move(cb));
    };

    mock_public_server_->InitForTest();
    session().system().InjectSymbolServerForTesting(std::move(server));

    // Create an authenticated server, which will become ready shortly.
    server =
        std::make_unique<MockSymbolServer>(&session(), "https://debuginfod.private.server.com");
    mock_private_server_ = server.get();

    mock_private_server_->on_fetch = [this](const std::string& build_id,
                                            DebugSymbolFileType file_type,
                                            SymbolServer::FetchCallback cb) mutable {
      std::set<std::string> build_ids = {kPrivateBuildId1, kPrivateBuildId2};
      OnFetch(build_ids, build_id, file_type, std::move(cb));
    };

    // Set the authentication callback to always successfully authenticate by posting the callback
    // back to the message loop. This is a good enough approximation for simulating an actual
    // authentication exchange which typically happens pretty quickly, but is not immediate.
    mock_private_server_->on_do_authenticate = [this](const std::map<std::string, std::string>&,
                                                      fit::callback<void(const Err&)>) mutable {
      loop().PostTask(FROM_HERE, [this]() mutable { mock_private_server_->ForceReady(); });
    };

    mock_private_server_->InitForTest();
    session().system().InjectSymbolServerForTesting(std::move(server));
  }

  void TearDown() override {
    session().RemoveDownloadObserver(this);

    RemoteAPITest::TearDown();
  }

  void OnFetch(const std::set<std::string>& valid_build_ids, const std::string& build_id,
               DebugSymbolFileType file_type, SymbolServer::FetchCallback cb) {
    fetch_counts_[build_id]++;
    if (valid_build_ids.contains(build_id)) {
      // Insert the mock module directly into SystemSymbol's cache to avoid trying to actually load
      // a real binary.
      session().system().GetSymbols()->InjectModuleForTesting(build_id,
                                                              module_map_[build_id].get());

      loop().PostTask(FROM_HERE, [cb = std::move(cb)] mutable { cb(Err(), "some/path"); });
    } else {
      loop().PostTask(FROM_HERE, [cb = std::move(cb)] mutable { cb(Err(ErrType::kNotFound), ""); });
    }
  }

  MockSymbolServer* mock_public_server() { return mock_public_server_; }
  MockSymbolServer* mock_private_server() { return mock_private_server_; }

  // DownloadObserver implementation.
  void OnDownloadsStopped(size_t num_succeeded, size_t num_failed) override {
    downloads_succeeded_ = num_succeeded;
    downloads_failed_ = num_failed;
    loop().QuitNow();
  }

 private:
  size_t downloads_succeeded_ = 0;
  size_t downloads_failed_ = 0;

  ScopedTestEnv test_env_;

  // This server will become ready immediately.
  MockSymbolServer* mock_public_server_;

  // This server will become ready after a small delay.
  MockSymbolServer* mock_private_server_;

  // Process to inject symbols to.
  Process* process_;

  // Keep an owning handle to the module symbols we inject into processes so they aren't deleted in
  // the middle of the test. Normally this handle would be held by LoadedModuleSymbols with a real
  // ModuleSymbolsImpl backing it with all the symbols.
  std::map<std::string, fxl::RefPtr<ModuleSymbols>> module_map_;

  // Tracks fetch requests per build ID across all symbol servers.
  std::map<std::string, size_t> fetch_counts_;
};

// Download a buildid from a non-authenticated server.
TEST_F(DownloadManagerTest, PublicDownload) {
  auto sym1 = fxl::MakeRefCounted<MockModuleSymbols>("abc123_mock.so");

  std::map<std::string, std::pair<uint64_t, fxl::RefPtr<ModuleSymbols>>> module_map = {
      {kPublicBuildId1, {0x1000, std::move(sym1)}},
  };

  // Inject the module to the process, but not the system.
  InjectModulesToProcess(module_map);
  EXPECT_TRUE(DownloadManager()->HasDownload(kPublicBuildId1));

  loop().Run();

  EXPECT_EQ(succeeded(), 1ull);
  EXPECT_EQ(failed(), 0ull);
  EXPECT_FALSE(DownloadManager()->HasDownload(kPublicBuildId1));

  // Now the symbols should be available synchronously.
  fxl::RefPtr<ModuleSymbols> mod;
  session().system().GetSymbols()->GetModule("", kPublicBuildId1, false, &mod);

  // This should be the module we asked for.
  ASSERT_NE(mod.get(), nullptr);
  EXPECT_STREQ(mod->GetStatus().name.c_str(), "abc123_mock.so");
  EXPECT_TRUE(mod->GetStatus().symbols_loaded);
}

// Download a buildid from an authenticated server. This should not report any failures even though
// the non-authenticated server is tried first where it will not be found.
TEST_F(DownloadManagerTest, AuthenticatedDownload) {
  auto sym1 = fxl::MakeRefCounted<MockModuleSymbols>("fed098_mock.so");

  std::map<std::string, std::pair<uint64_t, fxl::RefPtr<ModuleSymbols>>> module_map = {
      {kPrivateBuildId1, {0x4000, std::move(sym1)}},
  };

  InjectModulesToProcess(module_map);
  EXPECT_TRUE(DownloadManager()->HasDownload(kPrivateBuildId1));

  loop().Run();

  EXPECT_EQ(succeeded(), 1ull);
  EXPECT_EQ(failed(), 0ull);
  EXPECT_FALSE(DownloadManager()->HasDownload(kPrivateBuildId1));

  fxl::RefPtr<ModuleSymbols> mod;
  session().system().GetSymbols()->GetModule("", kPrivateBuildId1, false, &mod);

  ASSERT_NE(mod.get(), nullptr);
  EXPECT_STREQ(mod->GetStatus().name.c_str(), "fed098_mock.so");
  EXPECT_TRUE(mod->GetStatus().symbols_loaded);
}

// Attempt to download a buildid that is not available on any registered servers.
TEST_F(DownloadManagerTest, BuildIDNotFound) {
  auto sym1 = fxl::MakeRefCounted<MockModuleSymbols>("notreal");

  std::map<std::string, std::pair<uint64_t, fxl::RefPtr<ModuleSymbols>>> module_map = {
      {"badbuildid", {0x0, std::move(sym1)}},
  };

  InjectModulesToProcess(module_map);
  EXPECT_TRUE(DownloadManager()->HasDownload("badbuildid"));

  loop().Run();

  EXPECT_EQ(succeeded(), 0ull);
  EXPECT_EQ(failed(), 1ull);
  EXPECT_FALSE(DownloadManager()->HasDownload("badbuildid"));

  fxl::RefPtr<ModuleSymbols> mod;
  session().system().GetSymbols()->GetModule("", "badbuildid", false, &mod);
  EXPECT_EQ(mod.get(), nullptr);
}

TEST_F(DownloadManagerTest, MultipleDownloads) {
  auto sym1 = fxl::MakeRefCounted<MockModuleSymbols>("abc123_mock.so");
  auto sym2 = fxl::MakeRefCounted<MockModuleSymbols>("deadbeef_mock.so");
  auto sym3 = fxl::MakeRefCounted<MockModuleSymbols>("fed098_mock.so");
  auto sym4 = fxl::MakeRefCounted<MockModuleSymbols>("fee567_mock.so");

  std::map<std::string, std::pair<uint64_t, fxl::RefPtr<ModuleSymbols>>> module_map = {
      {kPublicBuildId1, {0x1000, sym1}},
      {kPublicBuildId2, {0x2000, sym2}},
      {kPrivateBuildId1, {0x3000, sym3}},
      {kPrivateBuildId2, {0x4000, sym4}},
  };

  // These should kick off downloads when we try to save the module without
  // inserting it into the SystemSymbols.
  InjectModulesToProcess(module_map);

  // The downloads should all be present from injecting them into the process.
  for (const auto& buildid :
       {kPrivateBuildId1, kPrivateBuildId2, kPublicBuildId2, kPublicBuildId1}) {
    EXPECT_TRUE(DownloadManager()->HasDownload(buildid));
  }

  loop().Run();

  EXPECT_EQ(succeeded(), 4ull);
  EXPECT_EQ(failed(), 0ull);

  for (const auto& buildid :
       {kPrivateBuildId1, kPrivateBuildId2, kPublicBuildId2, kPublicBuildId1}) {
    EXPECT_FALSE(DownloadManager()->HasDownload(buildid));
  }

  fxl::RefPtr<ModuleSymbols> private_mod1;
  fxl::RefPtr<ModuleSymbols> private_mod2;
  fxl::RefPtr<ModuleSymbols> public_mod2;
  fxl::RefPtr<ModuleSymbols> public_mod1;

  // Now all the symbols should be available syncrhonously.
  session().system().GetSymbols()->GetModule("", kPrivateBuildId1, false, &private_mod1);
  session().system().GetSymbols()->GetModule("", kPrivateBuildId2, false, &private_mod2);
  session().system().GetSymbols()->GetModule("", kPublicBuildId1, false, &public_mod1);
  session().system().GetSymbols()->GetModule("", kPublicBuildId2, false, &public_mod2);

  for (const auto& mod : {private_mod1, private_mod2, public_mod2, public_mod1}) {
    ASSERT_NE(mod.get(), nullptr);
  }

  EXPECT_STREQ(public_mod1->GetStatus().name.c_str(), "abc123_mock.so");
  EXPECT_STREQ(public_mod2->GetStatus().name.c_str(), "deadbeef_mock.so");
  EXPECT_STREQ(private_mod1->GetStatus().name.c_str(), "fed098_mock.so");
  EXPECT_STREQ(private_mod2->GetStatus().name.c_str(), "fee567_mock.so");
  EXPECT_TRUE(public_mod1->GetStatus().symbols_loaded);
  EXPECT_TRUE(public_mod2->GetStatus().symbols_loaded);
  EXPECT_TRUE(private_mod1->GetStatus().symbols_loaded);
  EXPECT_TRUE(private_mod2->GetStatus().symbols_loaded);
}

TEST_F(DownloadManagerTest, SomeSucceedSomeFail) {
  auto sym1 = fxl::MakeRefCounted<MockModuleSymbols>("deadbeef_mock.so");
  auto sym2 = fxl::MakeRefCounted<MockModuleSymbols>("notfound.so");

  std::map<std::string, std::pair<uint64_t, fxl::RefPtr<ModuleSymbols>>> module_map = {
      {kPublicBuildId2, {0x1000, sym1}},
      {"notfound", {0x2000, sym2}},
  };

  InjectModulesToProcess(module_map);
  EXPECT_TRUE(DownloadManager()->HasDownload(kPublicBuildId2));
  EXPECT_TRUE(DownloadManager()->HasDownload("notfound"));

  loop().Run();

  EXPECT_EQ(succeeded(), 1ull);
  EXPECT_EQ(failed(), 1ull);
  EXPECT_FALSE(DownloadManager()->HasDownload(kPublicBuildId2));
  EXPECT_FALSE(DownloadManager()->HasDownload("notfound"));

  // Should have loaded the one that succeeded.
  fxl::RefPtr<ModuleSymbols> mod;
  session().system().GetSymbols()->GetModule("", kPublicBuildId2, false, &mod);
  ASSERT_NE(mod.get(), nullptr);
  EXPECT_STREQ(mod->GetStatus().name.c_str(), "deadbeef_mock.so");
  EXPECT_TRUE(mod->GetStatus().symbols_loaded);
}

// Download a buildid from a non-authenticated server.
TEST_F(DownloadManagerTest, DownloadUnreachable) {
  auto sym1 = fxl::MakeRefCounted<MockModuleSymbols>("abc123_mock.so");

  // Mark all the symbol servers as unreachable, preventing them from being used
  // for downloads.
  MakeServersUnreachable();

  std::map<std::string, std::pair<uint64_t, fxl::RefPtr<ModuleSymbols>>> module_map = {
      {kPublicBuildId1, {0x1000, std::move(sym1)}},
  };

  // Inject the module to the process, but not the system.
  InjectModulesToProcess(module_map);

  // No downloads will be started, because all symbol servers are unreachable
  EXPECT_FALSE(DownloadManager()->HasDownload(kPublicBuildId1));

  loop().RunUntilNoTasks();  // loop().Run() will hang because OnDownloadsStopped() is never called

  EXPECT_FALSE(DownloadManager()->HasDownload(kPublicBuildId1));

  fxl::RefPtr<ModuleSymbols> mod;
  session().system().GetSymbols()->GetModule("", "abc123_mock.so", false, &mod);
  EXPECT_EQ(mod.get(), nullptr);
}

// Verifies that a 404/not-found failure populates the negative cache so subsequent requests for the
// same build ID return early without querying symbol servers again, until ClearFailedDownloads() is
// called.
TEST_F(DownloadManagerTest, FailedDownloadsNegativeCachePreventsDuplicateQueriesUntilCleared) {
  // Drain SetUp() authentication so both ready servers participate in the initial query.
  loop().RunUntilNoTasks();

  constexpr char kMissingBuildId[] = "missing_build_id_1";

  // Request the missing build ID.
  DownloadManager()->RequestDownload(kMissingBuildId, DebugSymbolFileType::kDebugInfo);
  EXPECT_TRUE(DownloadManager()->HasDownload(kMissingBuildId));

  loop().Run();

  EXPECT_EQ(0ULL, succeeded());
  EXPECT_EQ(1ULL, failed());
  EXPECT_FALSE(DownloadManager()->HasDownload(kMissingBuildId));

  const size_t initial_fetches = fetch_count(kMissingBuildId);
  EXPECT_EQ(2ULL, initial_fetches);

  // Subsequent download request for the same missing build ID must hit the negative cache
  // and return immediately without querying symbol servers again.
  DownloadManager()->RequestDownload(kMissingBuildId, DebugSymbolFileType::kDebugInfo);
  EXPECT_FALSE(DownloadManager()->HasDownload(kMissingBuildId));
  loop().RunUntilNoTasks();

  EXPECT_EQ(initial_fetches, fetch_count(kMissingBuildId));

  // Explicitly clearing the failed downloads cache allows new attempts.
  DownloadManager()->ClearFailedDownloads();

  DownloadManager()->RequestDownload(kMissingBuildId, DebugSymbolFileType::kDebugInfo);
  EXPECT_TRUE(DownloadManager()->HasDownload(kMissingBuildId));

  loop().Run();

  EXPECT_EQ(4ULL, fetch_count(kMissingBuildId));
}

// Verifies that when a symbol server transitions to the kReady state, the failed downloads negative
// cache is invalidated so previously failed build IDs are retried against newly available servers.
TEST_F(DownloadManagerTest, FailedDownloadsCacheInvalidatedOnSymbolServerReadyTransition) {
  // Drain SetUp() authentication so both ready servers participate in the initial query.
  loop().RunUntilNoTasks();

  constexpr char kMissingBuildId[] = "missing_build_id_2";

  // Trigger an initial failed download.
  DownloadManager()->RequestDownload(kMissingBuildId, DebugSymbolFileType::kDebugInfo);
  EXPECT_TRUE(DownloadManager()->HasDownload(kMissingBuildId));
  loop().Run();

  EXPECT_EQ(1ULL, failed());
  const size_t initial_fetches = fetch_count(kMissingBuildId);
  EXPECT_EQ(2ULL, initial_fetches);

  // Inject a third symbol server in kInitializing state. It must not clear the negative cache
  // until it transitions to kReady.
  auto server =
      std::make_unique<MockSymbolServer>(&session(), "https://debuginfod.third.server.com");
  MockSymbolServer* mock_third_server = server.get();
  mock_third_server->on_fetch = [this, kMissingBuildId](const std::string& build_id,
                                                        DebugSymbolFileType file_type,
                                                        SymbolServer::FetchCallback cb) mutable {
    std::set<std::string> build_ids = {kMissingBuildId};
    OnFetch(build_ids, build_id, file_type, std::move(cb));
  };
  session().system().InjectSymbolServerForTesting(std::move(server));
  ASSERT_EQ(SymbolServer::State::kInitializing, mock_third_server->state());

  // Negative cache must still hold while the third server is not yet ready.
  DownloadManager()->RequestDownload(kMissingBuildId, DebugSymbolFileType::kDebugInfo);
  EXPECT_FALSE(DownloadManager()->HasDownload(kMissingBuildId));
  loop().RunUntilNoTasks();
  EXPECT_EQ(initial_fetches, fetch_count(kMissingBuildId));

  // Forcing the new server into the ready state must clear the negative cache.
  mock_third_server->ForceReady();
  loop().RunUntilNoTasks();

  // Now requesting the download again must query servers and succeed with the new server.
  auto sym = fxl::MakeRefCounted<MockModuleSymbols>("missing_resolved.so");
  RegisterModule(kMissingBuildId, std::move(sym));

  DownloadManager()->RequestDownload(kMissingBuildId, DebugSymbolFileType::kDebugInfo);
  EXPECT_TRUE(DownloadManager()->HasDownload(kMissingBuildId));
  loop().Run();

  EXPECT_GT(fetch_count(kMissingBuildId), initial_fetches);
  EXPECT_EQ(1ULL, succeeded());
}

// Verifies that requesting a download with an empty build ID does not initiate any download
// tasks and records zero fetches.
TEST_F(DownloadManagerTest, RequestDownloadWithEmptyBuildIdDoesNotStartDownload) {
  DownloadManager()->RequestDownload("", DebugSymbolFileType::kDebugInfo);
  EXPECT_FALSE(DownloadManager()->HasDownload(""));
  EXPECT_FALSE(DownloadManager()->DownloadsInProgress());

  loop().RunUntilNoTasks();

  EXPECT_EQ(0ULL, succeeded());
  EXPECT_EQ(0ULL, failed());
  EXPECT_EQ(0ULL, fetch_count(""));
}

// Verifies that transient errors (non-404, such as connection or 5xx errors) are not cached in
// failed_downloads_, even when another ready server returns 404, allowing subsequent download
// requests to retry.
TEST_F(DownloadManagerTest, TransientErrorsAreNotCachedInFailedDownloads) {
  // Let the initial private server finish authenticating from SetUp() so both servers participate.
  loop().RunUntilNoTasks();

  constexpr char kTransientBuildId[] = "transient_error_build_id";
  bool return_transient_error = true;

  mock_public_server()->on_fetch = [this, &return_transient_error, kTransientBuildId](
                                       const std::string& build_id, DebugSymbolFileType file_type,
                                       SymbolServer::FetchCallback cb) mutable {
    if (return_transient_error) {
      loop().PostTask(FROM_HERE,
                      [cb = std::move(cb)] mutable { cb(Err(ErrType::kGeneral, "HTTP 503"), ""); });
      return;
    }
    OnFetch({kPublicBuildId1, kPublicBuildId2, kTransientBuildId}, build_id, file_type,
            std::move(cb));
  };

  DownloadManager()->RequestDownload(kTransientBuildId, DebugSymbolFileType::kDebugInfo);
  EXPECT_TRUE(DownloadManager()->HasDownload(kTransientBuildId));
  loop().Run();

  EXPECT_EQ(0ULL, succeeded());
  EXPECT_EQ(1ULL, failed());
  // mock_private_server_ should have been queried via OnFetch (returning 404) after
  // mock_public_server_ failed with a transient error.
  EXPECT_EQ(1ULL, fetch_count(kTransientBuildId));

  // Subsequent request must not be blocked by the negative cache and should succeed once the
  // transient condition clears.
  return_transient_error = false;
  auto sym = fxl::MakeRefCounted<MockModuleSymbols>("transient_resolved.so");
  RegisterModule(kTransientBuildId, std::move(sym));

  DownloadManager()->RequestDownload(kTransientBuildId, DebugSymbolFileType::kDebugInfo);
  EXPECT_TRUE(DownloadManager()->HasDownload(kTransientBuildId));
  loop().Run();

  EXPECT_EQ(1ULL, succeeded());
  EXPECT_EQ(2ULL, fetch_count(kTransientBuildId));
}

// Verifies that System::OnDownloadsStopped clears post_download_tasks_ so moved-from callbacks
// from an earlier batch are not re-invoked in a subsequent download batch.
TEST_F(DownloadManagerTest, PostDownloadTasksClearedBetweenBatches) {
  int batch1_runs = 0;
  int batch2_runs = 0;

  DownloadManager()->RequestDownload("missing_batch_1", DebugSymbolFileType::kDebugInfo);
  ASSERT_TRUE(DownloadManager()->DownloadsInProgress());
  session().system().AddPostDownloadTask([&batch1_runs] { batch1_runs++; });

  loop().Run();
  loop().RunUntilNoTasks();
  EXPECT_EQ(1, batch1_runs);

  DownloadManager()->RequestDownload("missing_batch_2", DebugSymbolFileType::kDebugInfo);
  ASSERT_TRUE(DownloadManager()->DownloadsInProgress());
  session().system().AddPostDownloadTask([&batch2_runs] { batch2_runs++; });

  loop().Run();
  loop().RunUntilNoTasks();
  EXPECT_EQ(1, batch1_runs);
  EXPECT_EQ(1, batch2_runs);
}

// Verifies that when a download finishes all currently ready servers while another server is still
// initializing, DownloadFinished() is still called so download_count_ stays balanced and
// OnDownloadsStopped fires without leaking the in-flight counter.
TEST_F(DownloadManagerTest, PendingServerDoesNotLeakDownloadCountWhenReadyServersFail) {
  // Let the initial private server finish authenticating from SetUp().
  loop().RunUntilNoTasks();

  // Add a third symbol server that stays in the kInitializing state.
  auto pending_server =
      std::make_unique<MockSymbolServer>(&session(), "https://debuginfod.pending.server.com");
  session().system().InjectSymbolServerForTesting(std::move(pending_server));

  constexpr char kMissingBuildId[] = "missing_while_pending";
  DownloadManager()->RequestDownload(kMissingBuildId, DebugSymbolFileType::kDebugInfo);
  EXPECT_TRUE(DownloadManager()->HasDownload(kMissingBuildId));

  // If MakeDownload returned early without calling DownloadFinished(), download_count_ would leak
  // and OnDownloadsStopped (which quits the loop) would never fire.
  loop().Run();

  EXPECT_FALSE(DownloadManager()->HasDownload(kMissingBuildId));
  EXPECT_FALSE(DownloadManager()->DownloadsInProgress());
  EXPECT_EQ(0ULL, succeeded());
  EXPECT_EQ(0ULL, failed());

  // The build ID must not be negatively cached while a server is still initializing.
  DownloadManager()->RequestDownload(kMissingBuildId, DebugSymbolFileType::kDebugInfo);
  EXPECT_TRUE(DownloadManager()->HasDownload(kMissingBuildId));
  loop().Run();
}

// Verifies that negative caching is scoped by DebugSymbolFileType so a cached kDebugInfo 404 does
// not block requesting kBinary for the same build ID.
TEST_F(DownloadManagerTest, FailedDownloadsNegativeCacheScopedByFileType) {
  loop().RunUntilNoTasks();

  static constexpr char kBuildId[] = "debuginfo_missing_binary_present";
  auto sym = fxl::MakeRefCounted<MockModuleSymbols>("binary_only.so");
  RegisterModule(kBuildId, std::move(sym));

  std::vector<DebugSymbolFileType> requested_types;
  mock_public_server()->on_fetch = [this, &requested_types](const std::string& build_id,
                                                            DebugSymbolFileType file_type,
                                                            SymbolServer::FetchCallback cb) {
    requested_types.push_back(file_type);
    if (build_id == kBuildId && file_type == DebugSymbolFileType::kBinary) {
      OnFetch({kBuildId}, build_id, file_type, std::move(cb));
      return;
    }
    OnFetch({}, build_id, file_type, std::move(cb));
  };

  // A 404 for kDebugInfo populates the negative cache for kDebugInfo only.
  DownloadManager()->RequestDownload(kBuildId, DebugSymbolFileType::kDebugInfo);
  EXPECT_TRUE(DownloadManager()->HasDownload(kBuildId));
  loop().Run();

  EXPECT_EQ(0ULL, succeeded());
  EXPECT_EQ(1ULL, failed());
  EXPECT_EQ(2ULL, fetch_count(kBuildId));
  ASSERT_EQ(1ULL, requested_types.size());
  EXPECT_EQ(DebugSymbolFileType::kDebugInfo, requested_types[0]);

  // Repeating the kDebugInfo request hits the negative cache.
  DownloadManager()->RequestDownload(kBuildId, DebugSymbolFileType::kDebugInfo);
  EXPECT_FALSE(DownloadManager()->HasDownload(kBuildId));
  loop().RunUntilNoTasks();
  EXPECT_EQ(2ULL, fetch_count(kBuildId));

  // Requesting kBinary for the same build ID must not be blocked and should succeed.
  DownloadManager()->RequestDownload(kBuildId, DebugSymbolFileType::kBinary);
  EXPECT_TRUE(DownloadManager()->HasDownload(kBuildId));
  loop().Run();

  EXPECT_EQ(1ULL, succeeded());
  EXPECT_EQ(0ULL, failed());
  EXPECT_EQ(3ULL, fetch_count(kBuildId));
  ASSERT_EQ(2ULL, requested_types.size());
  EXPECT_EQ(DebugSymbolFileType::kBinary, requested_types[1]);
}

// Verifies that calling ClearFailedDownloads() while a 404 Download has already queued its
// Download::Finish() completion task prevents the stale completion from repopulating
// failed_downloads_.
TEST_F(DownloadManagerTest, ClearFailedDownloadsWhileFinishQueuedDoesNotRepopulateCache) {
  loop().RunUntilNoTasks();

  constexpr char kBuildId[] = "clear_during_finish_queued";
  bool cleared_after_finish_queued = false;
  mock_private_server()->on_fetch = [this, &cleared_after_finish_queued](
                                        const std::string& build_id, DebugSymbolFileType file_type,
                                        SymbolServer::FetchCallback cb) {
    OnFetch({}, build_id, file_type, std::move(cb));
    if (!cleared_after_finish_queued) {
      cleared_after_finish_queued = true;
      // OnFetch posted the final server 404 callback, which calls Download::Finish() and posts the
      // MakeDownload completion lambda after this task in the FIFO message loop.
      loop().PostTask(FROM_HERE, [this] { DownloadManager()->ClearFailedDownloads(); });
    }
  };

  DownloadManager()->RequestDownload(kBuildId, DebugSymbolFileType::kDebugInfo);
  EXPECT_TRUE(DownloadManager()->HasDownload(kBuildId));
  loop().Run();

  EXPECT_TRUE(cleared_after_finish_queued);
  EXPECT_EQ(0ULL, succeeded());
  EXPECT_EQ(1ULL, failed());
  EXPECT_EQ(2ULL, fetch_count(kBuildId));

  // The subsequent request must not be blocked by the invalidated 404 completion.
  DownloadManager()->RequestDownload(kBuildId, DebugSymbolFileType::kDebugInfo);
  EXPECT_TRUE(DownloadManager()->HasDownload(kBuildId));
  loop().Run();

  EXPECT_EQ(4ULL, fetch_count(kBuildId));
}

// Verifies that a symbol server transitioning to kReady while a 404 Download has already queued its
// Download::Finish() completion task prevents the stale completion from repopulating
// failed_downloads_, so a subsequent request queries the newly ready server.
TEST_F(DownloadManagerTest, ServerReadyWhileFinishQueuedDoesNotRepopulateCache) {
  loop().RunUntilNoTasks();

  static constexpr char kBuildId[] = "server_ready_during_finish_queued";
  int third_server_fetches = 0;

  auto third_server =
      std::make_unique<MockSymbolServer>(&session(), "https://debuginfod.third.server.com");
  MockSymbolServer* mock_third_server = third_server.get();
  mock_third_server->on_fetch = [this, &third_server_fetches](const std::string& build_id,
                                                              DebugSymbolFileType file_type,
                                                              SymbolServer::FetchCallback cb) {
    third_server_fetches++;
    OnFetch({kBuildId}, build_id, file_type, std::move(cb));
  };
  session().system().InjectSymbolServerForTesting(std::move(third_server));
  ASSERT_EQ(SymbolServer::State::kInitializing, mock_third_server->state());

  bool became_ready_after_finish_queued = false;
  mock_private_server()->on_fetch = [this, mock_third_server, &became_ready_after_finish_queued](
                                        const std::string& build_id, DebugSymbolFileType file_type,
                                        SymbolServer::FetchCallback cb) {
    OnFetch({}, build_id, file_type, std::move(cb));
    if (!became_ready_after_finish_queued) {
      became_ready_after_finish_queued = true;
      // Runs after the final ready server's 404 callback queues Download::Finish()'s completion
      // lambda, but before that completion lambda executes.
      loop().PostTask(FROM_HERE, [mock_third_server] { mock_third_server->ForceReady(); });
    }
  };

  DownloadManager()->RequestDownload(kBuildId, DebugSymbolFileType::kDebugInfo);
  EXPECT_TRUE(DownloadManager()->HasDownload(kBuildId));
  loop().Run();

  EXPECT_TRUE(became_ready_after_finish_queued);
  EXPECT_EQ(0, third_server_fetches);
  EXPECT_EQ(2ULL, fetch_count(kBuildId));

  // The stale 404 completion must not poison failed_downloads_, so retrying succeeds against the
  // newly ready server.
  auto sym = fxl::MakeRefCounted<MockModuleSymbols>("third_server_resolved.so");
  RegisterModule(kBuildId, std::move(sym));

  DownloadManager()->RequestDownload(kBuildId, DebugSymbolFileType::kDebugInfo);
  EXPECT_TRUE(DownloadManager()->HasDownload(kBuildId));
  loop().Run();

  EXPECT_EQ(1, third_server_fetches);
  EXPECT_EQ(1ULL, succeeded());
  EXPECT_EQ(0ULL, failed());
  EXPECT_GT(fetch_count(kBuildId), 2ULL);
}

}  // namespace

}  // namespace zxdb
