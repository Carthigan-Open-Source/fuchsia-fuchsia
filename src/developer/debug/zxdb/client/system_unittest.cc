// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/zxdb/client/system.h"

#include <filesystem>

#include <gtest/gtest.h>

#include "lib/fit/function.h"
#include "src/developer/debug/ipc/protocol.h"
#include "src/developer/debug/ipc/records.h"
#include "src/developer/debug/zxdb/client/download_manager.h"
#include "src/developer/debug/zxdb/client/mock_remote_api.h"
#include "src/developer/debug/zxdb/client/mock_symbol_server.h"
#include "src/developer/debug/zxdb/client/process.h"
#include "src/developer/debug/zxdb/client/process_observer.h"
#include "src/developer/debug/zxdb/client/remote_api_test.h"
#include "src/developer/debug/zxdb/client/session.h"
#include "src/developer/debug/zxdb/client/setting_schema_definition.h"
#include "src/developer/debug/zxdb/client/target_observer.h"
#include "src/developer/debug/zxdb/client/thread.h"
#include "src/developer/debug/zxdb/common/host_util.h"
#include "src/developer/debug/zxdb/common/scoped_test_env.h"

namespace zxdb {

namespace {

class APISink : public MockRemoteAPI {
 public:
  void Attach(const debug_ipc::AttachRequest& request,
              fit::callback<void(const Err&, debug_ipc::AttachReply)> cb) override {
    attach_requests_.push_back(request);

    debug_ipc::AttachReply reply = std::move(attach_replies_.front());
    attach_replies_.pop_front();
    cb(Err(), std::move(reply));
  }

  void UpdateGlobalSettings(
      const debug_ipc::UpdateGlobalSettingsRequest& request,
      fit::callback<void(const Err&, debug_ipc::UpdateGlobalSettingsReply)> cb) override {
    global_setting_requests_.push_back(request);
    debug_ipc::UpdateGlobalSettingsReply reply;
    cb(Err(), std::move(reply));
  }

  const std::vector<debug_ipc::UpdateGlobalSettingsRequest>& global_setting_requests() const {
    return global_setting_requests_;
  }

  std::vector<debug_ipc::AttachRequest> attach_requests_;
  std::deque<debug_ipc::AttachReply> attach_replies_;
  std::vector<debug_ipc::UpdateGlobalSettingsRequest> global_setting_requests_;
};

class SystemTest : public RemoteAPITest {
 public:
  SystemTest() = default;
  ~SystemTest() override = default;

  APISink* sink() { return sink_; }

 private:
  std::unique_ptr<RemoteAPI> GetRemoteAPIImpl() override {
    auto sink = std::make_unique<APISink>();
    // The session will own the sink.
    sink_ = sink.get();
    return sink;
  }

  APISink* sink_;
};

// We need a RAII-esque wrapper because observers are supposed to outlive the system.
class MockSystemObserver : public TargetObserver, public ProcessObserver {
 public:
  explicit MockSystemObserver(Session* session) : session_(session) {
    session->target_observers().AddObserver(this);
    session->process_observers().AddObserver(this);
  }
  ~MockSystemObserver() {
    session_->process_observers().RemoveObserver(this);
    session_->target_observers().RemoveObserver(this);
  }

  // TargetObserver.
  void DidCreateTarget(Target*) override { target_create_count_++; }

  // ProcessObserver.
  void DidCreateProcess(Process*, uint64_t) override { process_create_count_++; }

  int target_create_count() const { return target_create_count_; }
  int process_create_count() const { return process_create_count_; }

 private:
  Session* session_ = nullptr;

  int target_create_count_ = 0;
  int process_create_count_ = 0;
};

void ExpectFailedDownloadsClearedBy(Session& session, debug::MessageLoop& loop,
                                    fit::function<void()> reset_action) {
  ScopedTestEnv env;
  static auto fake_home =
      std::filesystem::path(GetSelfPath()).parent_path() / "test_data" / "zxdb" / "fake_home";
  ASSERT_EQ(env.Set("HOME", fake_home.string()), 0);
  env.Unset("XDG_CACHE_HOME");
  env.Unset("GCE_METADATA_HOST");

  size_t fetch_count = 0;
  auto server = std::make_unique<MockSymbolServer>(&session, "https://debuginfod.fake.server.net");
  server->on_fetch = [&fetch_count](const std::string&, DebugSymbolFileType,
                                    SymbolServer::FetchCallback cb) {
    fetch_count++;
    cb(Err(ErrType::kNotFound), "");
  };
  server->InitForTest();
  ASSERT_EQ(SymbolServer::State::kReady, server->state());
  session.system().InjectSymbolServerForTesting(std::move(server));

  constexpr char kMissingBuildId[] = "missing_build_id";
  DownloadManager* download_manager = session.system().GetDownloadManager();

  // Initial request misses and populates the negative cache.
  download_manager->RequestDownload(kMissingBuildId, DebugSymbolFileType::kDebugInfo);
  EXPECT_TRUE(download_manager->HasDownload(kMissingBuildId));
  loop.RunUntilNoTasks();
  EXPECT_EQ(1u, fetch_count);

  // Subsequent request is blocked by the negative cache.
  download_manager->RequestDownload(kMissingBuildId, DebugSymbolFileType::kDebugInfo);
  EXPECT_FALSE(download_manager->HasDownload(kMissingBuildId));
  loop.RunUntilNoTasks();
  EXPECT_EQ(1u, fetch_count);

  // Running the reset action clears the negative cache and allows retrying.
  reset_action();
  download_manager->RequestDownload(kMissingBuildId, DebugSymbolFileType::kDebugInfo);
  EXPECT_TRUE(download_manager->HasDownload(kMissingBuildId));
  loop.RunUntilNoTasks();
  EXPECT_EQ(2u, fetch_count);
}

TEST_F(SystemTest, DidConnectClearsFailedDownloads) {
  ExpectFailedDownloadsClearedBy(session(), loop(),
                                 [this] { session().system().DidConnect(System::Where::kRemote); });
}

TEST_F(SystemTest, SymbolSettingChangeClearsFailedDownloads) {
  ExpectFailedDownloadsClearedBy(session(), loop(), [this] {
    session().system().settings().SetList(ClientSettings::System::kSymbolPaths,
                                          {"/nonexistent/path"});
  });
}

// Tests that thread state is updated when doing a system-wide continue.
TEST_F(SystemTest, GlobalContinue) {
  // Make a process and thread for notifying about.
  constexpr uint64_t kProcessKoid = 1234;
  InjectProcess(kProcessKoid);
  constexpr uint64_t kThread1Koid = 5678;
  Thread* thread1 = InjectThread(kProcessKoid, kThread1Koid);
  constexpr uint64_t kThread2Koid = 9012;
  Thread* thread2 = InjectThread(kProcessKoid, kThread2Koid);
  sink()->GetAndResetResumeCount();  // Clear from thread init.

  constexpr uint64_t kAddress = 0x12345678;
  constexpr uint64_t kStack = 0x7890;

  // Notify of thread stop on thread 1.
  debug_ipc::NotifyException break_notification;
  break_notification.type = debug_ipc::ExceptionType::kSoftwareBreakpoint;
  break_notification.thread.id = {.process = kProcessKoid, .thread = kThread1Koid};
  break_notification.thread.state = debug_ipc::ThreadRecord::State::kBlocked;
  break_notification.thread.frames.emplace_back(kAddress, kStack, kStack);
  InjectException(break_notification);
  EXPECT_EQ(0, sink()->GetAndResetResumeCount());

  // Same on thread 2.
  break_notification.thread.id = {.process = kProcessKoid, .thread = kThread2Koid};
  InjectException(break_notification);

  // Continue globally. This should in turn update the thread.
  session().system().Continue(false);

  // Both threads should have been resumed in the backend.
  EXPECT_EQ(2, sink()->GetAndResetResumeCount());

  // The threads should have no stack.
  EXPECT_FALSE(thread1->GetStack().has_all_frames());
  ASSERT_EQ(0u, thread1->GetStack().size());
  EXPECT_FALSE(thread2->GetStack().has_all_frames());
  ASSERT_EQ(0u, thread2->GetStack().size());
}

TEST_F(SystemTest, FilterMatchesAndRematching) {
  System& system = session().system();
  MockSystemObserver system_observer(&session());

  ASSERT_TRUE(sink()->attach_requests_.empty());

  // There should be only one empty target.
  auto targets = system.GetTargets();
  ASSERT_EQ(targets.size(), 1u);
  EXPECT_FALSE(targets[0]->GetProcess());

  // We match on a new process.
  constexpr uint64_t kProcessKoid = 0x5678;
  std::string kProcessName = "some-process";
  sink()->attach_replies_.push_back(
      debug_ipc::AttachReply{.koid = kProcessKoid, .name = kProcessName});

  debug_ipc::Filter filter;
  filter.pattern = "some-process";
  filter.type = debug_ipc::Filter::Type::kProcessNameSubstr;
  filter.id = debug_ipc::Filter::Identifier(1, debug_ipc::Filter::Originator::kZxdb);
  session().system().CreateNewFilter(filter);

  session().system().OnFilterMatches({debug_ipc::FilterMatch(
      filter.id, {{.koid = kProcessKoid, .type = debug_ipc::TaskType::kProcess}})});

  // There should be an attach request.
  auto& requests = sink()->attach_requests_;
  ASSERT_EQ(requests.size(), 1u);
  EXPECT_EQ(requests[0].koid, kProcessKoid);

  // The system should've reused the empty target.
  ASSERT_EQ(system_observer.target_create_count(), 0);
  targets = system.GetTargets();
  ASSERT_EQ(targets.size(), 1u);

  // Should've created the process.
  ASSERT_EQ(system_observer.process_create_count(), 1);
  Process* process = targets[0]->GetProcess();
  ASSERT_TRUE(process);
  EXPECT_EQ(process->GetKoid(), kProcessKoid);
  EXPECT_EQ(process->GetName(), kProcessName);

  // Rematching should not create a new target.
  sink()->attach_replies_.push_back(
      debug_ipc::AttachReply{.koid = kProcessKoid, .name = kProcessName});

  session().system().OnFilterMatches({debug_ipc::FilterMatch(
      debug_ipc::Filter::Identifier(2, debug_ipc::Filter::Originator::kZxdb),
      {{.koid = kProcessKoid, .type = debug_ipc::TaskType::kProcess}})});

  // The system should've reused the empty target.
  ASSERT_EQ(system_observer.target_create_count(), 0);
  targets = system.GetTargets();
  ASSERT_EQ(targets.size(), 1u);

  // Should've created the process.
  ASSERT_EQ(system_observer.process_create_count(), 1);
  process = targets[0]->GetProcess();
  ASSERT_TRUE(process);
  EXPECT_EQ(process->GetKoid(), kProcessKoid);
  EXPECT_EQ(process->GetName(), kProcessName);
}

TEST_F(SystemTest, ExistenProcessShouldCreateTarget) {
  System& system = session().system();
  MockSystemObserver system_observer(&session());

  ASSERT_TRUE(sink()->attach_requests_.empty());

  // Before injecting the process there should not be an event, after it there should be one.
  ASSERT_EQ(system_observer.process_create_count(), 0);
  constexpr uint64_t kProcessKoid1 = 0x1;
  InjectProcess(kProcessKoid1);
  ASSERT_EQ(system_observer.process_create_count(), 1);

  // There should be a target with a process.
  auto targets = system.GetTargets();
  ASSERT_EQ(targets.size(), 1u);
  Process* process = targets[0]->GetProcess();
  ASSERT_TRUE(process);
  ASSERT_EQ(process->GetKoid(), kProcessKoid1);

  // We match on a new process.
  constexpr uint64_t kProcessKoid2 = 0x2;
  std::string kProcessName = "some-process";
  sink()->attach_replies_.push_back(
      debug_ipc::AttachReply{.koid = kProcessKoid2, .name = kProcessName});

  debug_ipc::Filter filter;
  filter.pattern = "some-process";
  filter.type = debug_ipc::Filter::Type::kProcessNameSubstr;
  filter.id = debug_ipc::Filter::Identifier(1, debug_ipc::Filter::Originator::kZxdb);
  session().system().CreateNewFilter(filter);
  session().system().OnFilterMatches({debug_ipc::FilterMatch(
      filter.id, {{.koid = kProcessKoid2, .type = debug_ipc::TaskType::kProcess}})});

  // There should be an attach request.
  auto& requests = sink()->attach_requests_;
  ASSERT_EQ(requests.size(), 1u);
  EXPECT_EQ(requests[0].koid, kProcessKoid2);

  // The system should've created a new target.
  ASSERT_EQ(system_observer.target_create_count(), 1);
  targets = system.GetTargets();
  ASSERT_EQ(targets.size(), 2u);

  // Should've created the process.
  ASSERT_EQ(system_observer.process_create_count(), 2);
  process = targets[1]->GetProcess();
  ASSERT_TRUE(process);
  EXPECT_EQ(process->GetKoid(), kProcessKoid2);
  EXPECT_EQ(process->GetName(), kProcessName);
}

TEST_F(SystemTest, UpdateSecondChanceExceptions) {
  System& system = session().system();
  {
    system.settings().SetList(ClientSettings::System::kSecondChanceExceptions, {"pf"});
    ASSERT_EQ(1u, sink()->global_setting_requests().size());
    auto& request = sink()->global_setting_requests()[0];
    std::set<debug_ipc::ExceptionType> second_chance_excps;
    for (const auto& update : request.exception_strategies) {
      if (update.value == debug_ipc::ExceptionStrategy::kSecondChance) {
        second_chance_excps.insert(update.type);
      }
    }
    EXPECT_EQ(std::set({debug_ipc::ExceptionType::kPageFault}), second_chance_excps);
  }

  {
    system.settings().SetList(ClientSettings::System::kSecondChanceExceptions, {"gen", "ua"});
    ASSERT_EQ(2u, sink()->global_setting_requests().size());
    auto& request = sink()->global_setting_requests()[1];
    std::set<debug_ipc::ExceptionType> second_chance_excps;
    for (const auto& update : request.exception_strategies) {
      if (update.value == debug_ipc::ExceptionStrategy::kSecondChance) {
        second_chance_excps.insert(update.type);
      }
    }
    EXPECT_EQ(
        std::set({debug_ipc::ExceptionType::kGeneral, debug_ipc::ExceptionType::kUnalignedAccess}),
        second_chance_excps);
  }
}

TEST_F(SystemTest, UpdateSourceCodeContextLines) {
  System& system = session().system();

  {
    // Setting |kContextLines| should overwrite both |kContextLinesBefore| and
    // |kContextLinesAfter|.
    system.settings().SetInt(ClientSettings::System::kContextLines, 10);
    EXPECT_EQ(system.settings().GetInt(ClientSettings::System::kContextLinesBefore),
              system.settings().GetInt(ClientSettings::System::kContextLines));
    EXPECT_EQ(system.settings().GetInt(ClientSettings::System::kContextLinesAfter),
              system.settings().GetInt(ClientSettings::System::kContextLines));
  }

  // Setting either |kContextLinesBefore| or |kContextLinesAfter| should leave
  // the other and |kContextLines| unaffected.
  {
    system.settings().SetInt(ClientSettings::System::kContextLinesBefore, 2);
    EXPECT_EQ(system.settings().GetInt(ClientSettings::System::kContextLinesBefore), 2);
    EXPECT_EQ(system.settings().GetInt(ClientSettings::System::kContextLinesAfter), 10);
    EXPECT_EQ(system.settings().GetInt(ClientSettings::System::kContextLinesAfter),
              system.settings().GetInt(ClientSettings::System::kContextLines));
  }
  {
    system.settings().SetInt(ClientSettings::System::kContextLinesAfter, 5);
    EXPECT_EQ(system.settings().GetInt(ClientSettings::System::kContextLinesBefore), 2);
    EXPECT_EQ(system.settings().GetInt(ClientSettings::System::kContextLinesAfter), 5);
    EXPECT_EQ(system.settings().GetInt(ClientSettings::System::kContextLines), 10);
  }

  // Now setting |kContextLines| again should make everything equal again.
  {
    system.settings().SetInt(ClientSettings::System::kContextLines, 15);
    EXPECT_EQ(system.settings().GetInt(ClientSettings::System::kContextLinesBefore),
              system.settings().GetInt(ClientSettings::System::kContextLines));
    EXPECT_EQ(system.settings().GetInt(ClientSettings::System::kContextLinesAfter),
              system.settings().GetInt(ClientSettings::System::kContextLines));
  }
}

TEST_F(SystemTest, AttachToPidAndFilterMatchesUpgradeMinimalProcessInPlace) {
  System& system = session().system();
  MockSystemObserver system_observer(&session());

  constexpr uint64_t kMinimalKoid = 0x9001;
  debug_ipc::NotifyProcessStarting notify;
  notify.type = debug_ipc::NotifyProcessStarting::Type::kAttach;
  notify.koid = kMinimalKoid;
  notify.name = "child-proc";
  notify.attach_config = {
      .priority = debug_ipc::AttachConfig::Priority::kMinimal,
      .target = debug_ipc::TaskType::kJob,
  };
  session().DispatchNotifyProcessStarting(notify);

  ASSERT_EQ(system_observer.process_create_count(), 1);
  Process* proc = system.ProcessFromKoid(kMinimalKoid);
  ASSERT_NE(proc, nullptr);
  EXPECT_EQ(proc->attach_priority(), debug_ipc::AttachConfig::Priority::kMinimal);
  Target* original_target = proc->GetTarget();

  // AttachToPid upgrades the kMinimal process in place to kWeak.
  sink()->attach_replies_.push_back(
      debug_ipc::AttachReply{.koid = kMinimalKoid, .name = "child-proc"});
  Err weak_err;
  system.AttachToPid(
      kMinimalKoid,
      {
          .priority = debug_ipc::AttachConfig::Priority::kWeak,
          .target = debug_ipc::TaskType::kProcess,
      },
      [&](const fxl::WeakPtr<Target>& target, const Err& err, uint64_t) { weak_err = err; });
  loop().RunUntilNoTasks();
  EXPECT_FALSE(weak_err.has_error()) << weak_err.msg();
  EXPECT_EQ(system_observer.process_create_count(), 1);
  EXPECT_EQ(system.ProcessFromKoid(kMinimalKoid)->GetTarget(), original_target);
  EXPECT_EQ(proc->attach_priority(), debug_ipc::AttachConfig::Priority::kWeak);

  // Subsequent AttachToPid on kWeak process is rejected without sending an RPC.
  const size_t attach_count_after_weak = sink()->attach_requests_.size();
  Err dup_err;
  system.AttachToPid(kMinimalKoid,
                     {
                         .priority = debug_ipc::AttachConfig::Priority::kStrong,
                         .target = debug_ipc::TaskType::kProcess,
                     },
                     [&](const fxl::WeakPtr<Target>&, const Err& err, uint64_t) { dup_err = err; });
  loop().RunUntilNoTasks();
  EXPECT_TRUE(dup_err.has_error());
  EXPECT_EQ(sink()->attach_requests_.size(), attach_count_after_weak);

  // OnFilterMatches skips kWeak/kStrong processes but upgrades a second kMinimal process in place.
  constexpr uint64_t kMinimalKoid2 = 0x9002;
  notify.koid = kMinimalKoid2;
  notify.name = "child-proc-2";
  session().DispatchNotifyProcessStarting(notify);
  ASSERT_EQ(system_observer.process_create_count(), 2);
  Process* proc2 = system.ProcessFromKoid(kMinimalKoid2);
  ASSERT_NE(proc2, nullptr);

  debug_ipc::Filter filter;
  filter.pattern = "child-proc";
  filter.type = debug_ipc::Filter::Type::kProcessNameSubstr;
  filter.id = debug_ipc::Filter::Identifier(10, debug_ipc::Filter::Originator::kZxdb);
  system.CreateNewFilter(filter);

  sink()->attach_replies_.push_back(
      debug_ipc::AttachReply{.koid = kMinimalKoid2, .name = "child-proc-2"});
  system.OnFilterMatches({
      debug_ipc::FilterMatch(filter.id,
                             {
                                 {
                                     .koid = kMinimalKoid,
                                     .type = debug_ipc::TaskType::kProcess,
                                 },
                                 {
                                     .koid = kMinimalKoid2,
                                     .type = debug_ipc::TaskType::kProcess,
                                 },
                             }),
  });
  loop().RunUntilNoTasks();

  ASSERT_EQ(sink()->attach_requests_.size(), attach_count_after_weak + 1);
  EXPECT_EQ(sink()->attach_requests_.back().koid, kMinimalKoid2);
  EXPECT_EQ(system_observer.process_create_count(), 2);
  EXPECT_EQ(proc2->attach_priority(), debug_ipc::AttachConfig::Priority::kStrong);

  // Rematching the now-kStrong process is skipped.
  system.OnFilterMatches({
      debug_ipc::FilterMatch(filter.id,
                             {
                                 {
                                     .koid = kMinimalKoid2,
                                     .type = debug_ipc::TaskType::kProcess,
                                 },
                             }),
  });
  EXPECT_EQ(sink()->attach_requests_.size(), attach_count_after_weak + 1);
}

}  // namespace

}  // namespace zxdb
