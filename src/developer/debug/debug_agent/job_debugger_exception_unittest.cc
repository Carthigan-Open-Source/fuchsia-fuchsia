// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <zircon/types.h>

#include <array>
#include <cstdint>
#include <cstring>
#include <memory>
#include <string>
#include <utility>
#include <vector>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/developer/debug/debug_agent/arch.h"
#include "src/developer/debug/debug_agent/debug_agent.h"
#include "src/developer/debug/debug_agent/debugged_job.h"
#include "src/developer/debug/debug_agent/debugged_process.h"
#include "src/developer/debug/debug_agent/debugged_thread.h"
#include "src/developer/debug/debug_agent/exception_handle.h"
#include "src/developer/debug/debug_agent/job_debugger_exception_test_helpers.h"
#include "src/developer/debug/debug_agent/job_exception_channel_type.h"
#include "src/developer/debug/debug_agent/job_exception_observer.h"
#include "src/developer/debug/debug_agent/job_handle.h"
#include "src/developer/debug/debug_agent/mock_debug_agent_harness.h"
#include "src/developer/debug/debug_agent/mock_exception_handle.h"
#include "src/developer/debug/debug_agent/mock_job_handle.h"
#include "src/developer/debug/debug_agent/mock_process_handle.h"
#include "src/developer/debug/debug_agent/mock_stream_backend.h"
#include "src/developer/debug/debug_agent/mock_system_interface.h"
#include "src/developer/debug/debug_agent/mock_thread_handle.h"
#include "src/developer/debug/debug_agent/test_utils.h"
#include "src/developer/debug/ipc/protocol.h"
#include "src/developer/debug/ipc/records.h"
#include "src/developer/debug/shared/test_with_loop.h"

namespace debug_agent {
namespace {

using ::testing::ElementsAre;

// Tracks resolution, strategy mutations, and destruction for a MockExceptionHandle.
struct ExceptionTracker {
  ExceptionHandle::Resolution resolution = ExceptionHandle::Resolution::kTryNext;
  debug_ipc::ExceptionStrategy strategy = debug_ipc::ExceptionStrategy::kFirstChance;
  bool strategy_set = false;
  bool destroyed = false;
  bool cleanup_called = false;
};

class TrackingMockExceptionHandle final : public MockExceptionHandle {
 public:
  TrackingMockExceptionHandle(zx_koid_t process_koid, zx_koid_t thread_koid,
                              debug_ipc::ExceptionType type,
                              std::shared_ptr<ExceptionTracker> tracker)
      : MockExceptionHandle(process_koid, thread_koid, type), tracker_(std::move(tracker)) {}

  ~TrackingMockExceptionHandle() override {
    if (tracker_) {
      tracker_->destroyed = true;
    }
  }

  debug::Status SetResolution(Resolution resolution) override {
    debug::Status status = MockExceptionHandle::SetResolution(resolution);
    if (status.ok() && tracker_) {
      tracker_->resolution = resolution;
    }
    return status;
  }

  debug::Status SetStrategy(debug_ipc::ExceptionStrategy strategy) override {
    debug::Status status = MockExceptionHandle::SetStrategy(strategy);
    if (status.ok() && tracker_) {
      tracker_->strategy = strategy;
      tracker_->strategy_set = true;
    }
    return status;
  }

  fit::result<debug::Status, bool> HandleBacktraceRequest(bool consume) override {
    auto result = MockExceptionHandle::HandleBacktraceRequest(consume);
    if (consume && (result.is_error() || result.value()) && tracker_) {
      tracker_->cleanup_called = true;
    }
    return result;
  }

 private:
  std::shared_ptr<ExceptionTracker> tracker_;
};

std::pair<std::unique_ptr<TrackingMockExceptionHandle>, std::shared_ptr<ExceptionTracker>>
MakeTrackedException(
    zx_koid_t process_koid, zx_koid_t thread_koid, debug_ipc::ExceptionType type,
    debug_ipc::ExceptionStrategy initial_strategy = debug_ipc::ExceptionStrategy::kFirstChance,
    uint64_t exception_koid = ZX_KOID_INVALID) {
  auto tracker = std::make_shared<ExceptionTracker>();
  tracker->strategy = initial_strategy;
  auto exc =
      std::make_unique<TrackingMockExceptionHandle>(process_koid, thread_koid, type, tracker);
  exc->set_koid(exception_koid);
  // Seed the mock strategy directly without triggering tracker->strategy_set.
  exc->MockExceptionHandle::SetStrategy(initial_strategy);
  return {std::move(exc), std::move(tracker)};
}

std::pair<std::unique_ptr<TrackingMockExceptionHandle>, std::shared_ptr<ExceptionTracker>>
MakeTrackedBacktraceException(zx_koid_t process_koid, zx_koid_t thread_koid,
                              debug::Status cleanup_status = debug::Status(),
                              uint64_t exception_koid = ZX_KOID_INVALID) {
  auto [exc, tracker] =
      MakeTrackedException(process_koid, thread_koid, debug_ipc::ExceptionType::kSoftwareBreakpoint,
                           debug_ipc::ExceptionStrategy::kFirstChance, exception_koid);
  exc->set_is_backtrace_request(true);
  exc->set_cleanup_backtrace_request_status(std::move(cleanup_status));
  return {std::move(exc), std::move(tracker)};
}

MockJobHandle* AttachClientJob(
    DebugAgent* agent, zx_koid_t job_koid,
    debug_ipc::AttachConfig::Priority priority = debug_ipc::AttachConfig::Priority::kWeak) {
  debug_ipc::AttachRequest request;
  request.koid = job_koid;
  request.config.target = debug_ipc::TaskType::kJob;
  request.config.priority = priority;

  debug_ipc::AttachReply reply;
  agent->OnAttach(request, &reply);
  EXPECT_TRUE(reply.status.ok()) << reply.status.message();

  DebuggedJob* job = agent->GetDebuggedJob(job_koid);
  EXPECT_NE(job, nullptr);
  if (!job) {
    return nullptr;
  }
  return static_cast<MockJobHandle*>(&job->job_handle());
}

DebuggedProcess* AttachProcess(
    DebugAgent* agent, debug::MessageLoop* loop, zx_koid_t process_koid,
    debug_ipc::AttachConfig::Priority priority = debug_ipc::AttachConfig::Priority::kStrong) {
  debug_ipc::AttachRequest request;
  request.koid = process_koid;
  request.config.target = debug_ipc::TaskType::kProcess;
  request.config.priority = priority;

  debug_ipc::AttachReply reply;
  agent->OnAttach(request, &reply);
  EXPECT_TRUE(reply.status.ok()) << reply.status.message();
  if (loop) {
    loop->RunUntilNoTasks();
  }

  DebuggedProcess* proc = agent->GetDebuggedProcess(process_koid);
  EXPECT_NE(proc, nullptr);
  if (proc && priority != debug_ipc::AttachConfig::Priority::kMinimal) {
    EXPECT_TRUE(proc->IsAttached());
  }
  return proc;
}

// -------------------------------------------------------------------------------------------------
// Section A: Interactive JOB_DEBUGGER, supports_second_chance, Headless Deferral, Guards, & Detach
// -------------------------------------------------------------------------------------------------

class JobDebuggerExceptionTest : public debug::TestWithLoop {};

TEST_F(JobDebuggerExceptionTest, LazyDiscoveryWireOrderingAndInteractiveResumeForward) {
  // MockSystemInterface::CreateWithData() places process 9 (thread 10) directly under job1 (8).
  constexpr zx_koid_t kJobKoid = 8;
  constexpr zx_koid_t kProcessKoid = 9;
  constexpr zx_koid_t kThreadKoid = 10;

  MockDebugAgentHarness harness;
  RecordingNotificationObserver observer(harness.debug_agent());

  MockJobHandle* job_handle = AttachClientJob(harness.debug_agent(), kJobKoid);
  ASSERT_NE(job_handle, nullptr);
  EXPECT_EQ(job_handle->observer_type(), JobExceptionChannelType::kDebugger);
  EXPECT_TRUE(job_handle->catch_exceptions());

  auto [exc1, tracker1] =
      MakeTrackedException(kProcessKoid, kThreadKoid, debug_ipc::ExceptionType::kPageFault);
  job_handle->OnException(std::move(exc1), MockJobExceptionInfo::kException);

  EXPECT_THAT(observer.events(), ElementsAre("process_starting", "thread_starting", "exception"));

  ASSERT_EQ(harness.stream_backend()->process_starts().size(), 1u);
  const auto& proc_start = harness.stream_backend()->process_starts()[0];
  EXPECT_EQ(proc_start.type, debug_ipc::NotifyProcessStarting::Type::kAttach);
  EXPECT_EQ(proc_start.koid, kProcessKoid);
  EXPECT_EQ(proc_start.attach_config.priority, debug_ipc::AttachConfig::Priority::kMinimal);
  EXPECT_EQ(proc_start.attach_config.target, debug_ipc::TaskType::kJob);
  EXPECT_TRUE(proc_start.filter_ids.empty());

  ASSERT_EQ(harness.stream_backend()->thread_starts().size(), 1u);
  EXPECT_EQ(harness.stream_backend()->thread_starts()[0].record.id.process, kProcessKoid);
  EXPECT_EQ(harness.stream_backend()->thread_starts()[0].record.id.thread, kThreadKoid);

  ASSERT_EQ(harness.stream_backend()->exceptions().size(), 1u);
  EXPECT_FALSE(harness.stream_backend()->exceptions()[0].job_only);
  EXPECT_EQ(harness.stream_backend()->exceptions()[0].type, debug_ipc::ExceptionType::kPageFault);
  EXPECT_EQ(harness.stream_backend()->exceptions()[0].thread.id.process, kProcessKoid);
  EXPECT_EQ(harness.stream_backend()->exceptions()[0].thread.id.thread, kThreadKoid);

  DebuggedProcess* proc = harness.debug_agent()->GetDebuggedProcess(kProcessKoid);
  ASSERT_NE(proc, nullptr);
  EXPECT_FALSE(proc->IsAttached());
  DebuggedThread* thread = proc->GetThread(kThreadKoid);
  ASSERT_NE(thread, nullptr);
  EXPECT_TRUE(thread->in_exception());
  EXPECT_FALSE(tracker1->destroyed);

  harness.Resume(debug_ipc::ResumeRequest::How::kResolveAndContinue, kProcessKoid, kThreadKoid);
  EXPECT_FALSE(thread->in_exception());
  EXPECT_TRUE(tracker1->destroyed);
  EXPECT_EQ(tracker1->resolution, ExceptionHandle::Resolution::kHandled);

  // Deliver a second exception on the now-tracked process and forward it.
  auto [exc2, tracker2] =
      MakeTrackedException(kProcessKoid, kThreadKoid, debug_ipc::ExceptionType::kPageFault);
  job_handle->OnException(std::move(exc2), MockJobExceptionInfo::kException);
  EXPECT_TRUE(thread->in_exception());
  EXPECT_FALSE(tracker2->destroyed);

  harness.Resume(debug_ipc::ResumeRequest::How::kForwardAndContinue, kProcessKoid, kThreadKoid);
  EXPECT_FALSE(thread->in_exception());
  EXPECT_TRUE(tracker2->destroyed);
  EXPECT_EQ(tracker2->resolution, ExceptionHandle::Resolution::kTryNext);
  EXPECT_EQ(tracker2->strategy, debug_ipc::ExceptionStrategy::kSecondChance);
}

TEST_F(JobDebuggerExceptionTest, PreTrackedMinimalProcessDiscoversNewThreadOnJobException) {
  constexpr zx_koid_t kJobKoid = 8;
  constexpr zx_koid_t kProcessKoid = 9;
  constexpr zx_koid_t kInitialThreadKoid = 10;
  constexpr zx_koid_t kUndiscoveredThreadKoid = 1099;

  MockDebugAgentHarness harness;
  MockJobHandle* job_handle = AttachClientJob(harness.debug_agent(), kJobKoid);
  ASSERT_NE(job_handle, nullptr);

  auto proc_handle = std::make_unique<MockProcessHandle>(kProcessKoid, "job1-p1");
  proc_handle->set_job_koid(kJobKoid);
  proc_handle->set_threads({MockThreadHandle(kInitialThreadKoid, "initial-thread")});
  DebuggedProcess* proc = nullptr;
  ASSERT_TRUE(harness.debug_agent()->TrackProcess(std::move(proc_handle), &proc).ok());
  ASSERT_NE(proc, nullptr);
  EXPECT_FALSE(proc->IsAttached());

  proc->PopulateCurrentThreads();
  ASSERT_EQ(harness.stream_backend()->thread_starts().size(), 1u);
  ASSERT_EQ(harness.stream_backend()->process_starts().size(), 0u);

  // Expose a new thread in the underlying process handle without a ThreadStarting event.
  static_cast<MockProcessHandle&>(proc->process_handle())
      .set_threads({
          MockThreadHandle(kInitialThreadKoid, "initial-thread"),
          MockThreadHandle(kUndiscoveredThreadKoid, "worker-thread"),
      });

  RecordingNotificationObserver observer(harness.debug_agent());

  auto [exc, tracker] = MakeTrackedException(kProcessKoid, kUndiscoveredThreadKoid,
                                             debug_ipc::ExceptionType::kUndefinedInstruction);
  job_handle->OnException(std::move(exc), MockJobExceptionInfo::kException);

  EXPECT_TRUE(harness.stream_backend()->process_starts().empty());
  EXPECT_THAT(observer.events(), ElementsAre("thread_starting", "exception"));

  ASSERT_EQ(harness.stream_backend()->thread_starts().size(), 2u);
  EXPECT_EQ(harness.stream_backend()->thread_starts()[1].record.id.process, kProcessKoid);
  EXPECT_EQ(harness.stream_backend()->thread_starts()[1].record.id.thread, kUndiscoveredThreadKoid);

  ASSERT_EQ(harness.stream_backend()->exceptions().size(), 1u);
  EXPECT_FALSE(harness.stream_backend()->exceptions()[0].job_only);
  EXPECT_EQ(harness.stream_backend()->exceptions()[0].thread.id.thread, kUndiscoveredThreadKoid);

  DebuggedThread* new_thread = proc->GetThread(kUndiscoveredThreadKoid);
  ASSERT_NE(new_thread, nullptr);
  EXPECT_TRUE(new_thread->in_exception());
  EXPECT_FALSE(tracker->destroyed);
}

TEST_F(JobDebuggerExceptionTest, AlreadyAttachedProcessGuardDropsJobFaultUntouched) {
  constexpr zx_koid_t kJobKoid = 8;
  constexpr zx_koid_t kProcessKoid = 9;
  constexpr zx_koid_t kThreadKoid = 10;

  MockDebugAgentHarness harness;
  MockJobHandle* job_handle = AttachClientJob(harness.debug_agent(), kJobKoid);
  ASSERT_NE(job_handle, nullptr);

  DebuggedProcess* proc = AttachProcess(harness.debug_agent(), &loop(), kProcessKoid);
  ASSERT_NE(proc, nullptr);

  RecordingNotificationObserver observer(harness.debug_agent());

  auto [exc, tracker] =
      MakeTrackedException(kProcessKoid, kThreadKoid, debug_ipc::ExceptionType::kPageFault);
  job_handle->OnException(std::move(exc), MockJobExceptionInfo::kException);

  EXPECT_TRUE(tracker->destroyed);
  EXPECT_EQ(tracker->resolution, ExceptionHandle::Resolution::kTryNext);
  EXPECT_FALSE(tracker->strategy_set);
  EXPECT_TRUE(observer.events().empty());
}

TEST_F(JobDebuggerExceptionTest, SelfProcessGuardDropsFaultUntouched) {
  constexpr zx_koid_t kJobKoid = 8;
  constexpr zx_koid_t kSelfProcessKoid = 9;
  constexpr zx_koid_t kThreadKoid = 10;

  MockDebugAgentHarness harness;
  harness.system_interface()->set_current_process_koid(kSelfProcessKoid);

  MockJobHandle* job_handle = AttachClientJob(harness.debug_agent(), kJobKoid);
  ASSERT_NE(job_handle, nullptr);

  auto [exc, tracker] =
      MakeTrackedException(kSelfProcessKoid, kThreadKoid, debug_ipc::ExceptionType::kPageFault);
  job_handle->OnException(std::move(exc), MockJobExceptionInfo::kException);

  EXPECT_TRUE(tracker->destroyed);
  EXPECT_EQ(tracker->resolution, ExceptionHandle::Resolution::kTryNext);
  EXPECT_FALSE(tracker->strategy_set);
  EXPECT_EQ(harness.debug_agent()->GetDebuggedProcess(kSelfProcessKoid), nullptr);
  EXPECT_TRUE(harness.stream_backend()->process_starts().empty());
  EXPECT_TRUE(harness.stream_backend()->thread_starts().empty());
  EXPECT_TRUE(harness.stream_backend()->exceptions().empty());
}

TEST_F(JobDebuggerExceptionTest, ConnectedSecondChanceStrategyDirectChildVsAncestor) {
  // Under job1 (8), process 9 is a direct child and process 14 (under job11 = 13) is a grandchild.
  constexpr zx_koid_t kJobKoid = 8;
  constexpr zx_koid_t kDirectProcessKoid = 9;
  constexpr zx_koid_t kDirectThreadKoid = 10;
  constexpr zx_koid_t kGrandchildProcessKoid = 14;
  constexpr zx_koid_t kGrandchildThreadKoid = 15;

  MockDebugAgentHarness harness;
  MockJobHandle* job_handle = AttachClientJob(harness.debug_agent(), kJobKoid);
  ASSERT_NE(job_handle, nullptr);

  const debug_ipc::UpdateGlobalSettingsRequest settings_req = {
      .exception_strategies = {
          {
              .type = debug_ipc::ExceptionType::kPageFault,
              .value = debug_ipc::ExceptionStrategy::kSecondChance,
          },
      },
  };
  debug_ipc::UpdateGlobalSettingsReply settings_reply;
  harness.debug_agent()->OnUpdateGlobalSettings(settings_req, &settings_reply);
  ASSERT_TRUE(settings_reply.status.ok());

  // Direct child first-chance defers to second chance without notifying.
  auto [direct_first_exc, direct_first] = MakeTrackedException(
      kDirectProcessKoid, kDirectThreadKoid, debug_ipc::ExceptionType::kPageFault,
      debug_ipc::ExceptionStrategy::kFirstChance);
  job_handle->OnException(std::move(direct_first_exc), MockJobExceptionInfo::kException);

  EXPECT_TRUE(direct_first->destroyed);
  EXPECT_EQ(direct_first->resolution, ExceptionHandle::Resolution::kTryNext);
  EXPECT_TRUE(direct_first->strategy_set);
  EXPECT_EQ(direct_first->strategy, debug_ipc::ExceptionStrategy::kSecondChance);
  EXPECT_TRUE(harness.stream_backend()->exceptions().empty());

  // Direct child second-chance notifies and holds.
  auto [direct_second_exc, direct_second] = MakeTrackedException(
      kDirectProcessKoid, kDirectThreadKoid, debug_ipc::ExceptionType::kPageFault,
      debug_ipc::ExceptionStrategy::kSecondChance);
  job_handle->OnException(std::move(direct_second_exc), MockJobExceptionInfo::kException);

  EXPECT_FALSE(direct_second->destroyed);
  ASSERT_EQ(harness.stream_backend()->exceptions().size(), 1u);
  EXPECT_EQ(harness.stream_backend()->exceptions()[0].type, debug_ipc::ExceptionType::kPageFault);
  EXPECT_EQ(harness.stream_backend()->exceptions()[0].exception.strategy,
            debug_ipc::ExceptionStrategy::kSecondChance);
  EXPECT_FALSE(harness.stream_backend()->exceptions()[0].job_only);

  DebuggedProcess* direct_proc = harness.debug_agent()->GetDebuggedProcess(kDirectProcessKoid);
  ASSERT_NE(direct_proc, nullptr);
  ASSERT_NE(direct_proc->GetThread(kDirectThreadKoid), nullptr);
  EXPECT_TRUE(direct_proc->GetThread(kDirectThreadKoid)->in_exception());

  harness.Resume(debug_ipc::ResumeRequest::How::kResolveAndContinue, kDirectProcessKoid,
                 kDirectThreadKoid);
  EXPECT_TRUE(direct_second->destroyed);
  EXPECT_EQ(direct_second->resolution, ExceptionHandle::Resolution::kHandled);

  // Ancestor job first-chance does not defer and notifies immediately.
  auto [ancestor_first_exc, ancestor_first] = MakeTrackedException(
      kGrandchildProcessKoid, kGrandchildThreadKoid, debug_ipc::ExceptionType::kPageFault,
      debug_ipc::ExceptionStrategy::kFirstChance);
  job_handle->OnException(std::move(ancestor_first_exc), MockJobExceptionInfo::kException);

  EXPECT_FALSE(ancestor_first->destroyed);
  EXPECT_FALSE(ancestor_first->strategy_set);
  ASSERT_EQ(harness.stream_backend()->exceptions().size(), 2u);
  EXPECT_EQ(harness.stream_backend()->exceptions()[1].thread.id.process, kGrandchildProcessKoid);
  EXPECT_EQ(harness.stream_backend()->exceptions()[1].type, debug_ipc::ExceptionType::kPageFault);

  DebuggedProcess* grandchild_proc =
      harness.debug_agent()->GetDebuggedProcess(kGrandchildProcessKoid);
  ASSERT_NE(grandchild_proc, nullptr);
  ASSERT_NE(grandchild_proc->GetThread(kGrandchildThreadKoid), nullptr);
  EXPECT_TRUE(grandchild_proc->GetThread(kGrandchildThreadKoid)->in_exception());

  // Forwarding from an ancestor job must release kTryNext without calling SetStrategy.
  harness.Resume(debug_ipc::ResumeRequest::How::kForwardAndContinue, kGrandchildProcessKoid,
                 kGrandchildThreadKoid);
  EXPECT_FALSE(grandchild_proc->GetThread(kGrandchildThreadKoid)->in_exception());
  EXPECT_TRUE(ancestor_first->destroyed);
  EXPECT_EQ(ancestor_first->resolution, ExceptionHandle::Resolution::kTryNext);
  EXPECT_FALSE(ancestor_first->strategy_set);
}

TEST_F(JobDebuggerExceptionTest, HeadlessDirectChildFirstChanceDefersWithoutTracking) {
  constexpr zx_koid_t kJobKoid = 8;
  constexpr zx_koid_t kProcessKoid = 9;
  constexpr zx_koid_t kThreadKoid = 10;

  DebugAgent agent(MockSystemInterface::CreateWithData());
  ASSERT_FALSE(agent.is_connected());

  RecordingNotificationObserver observer(&agent);

  MockJobHandle* job_handle = AttachClientJob(&agent, kJobKoid);
  ASSERT_NE(job_handle, nullptr);

  constexpr std::array<debug_ipc::ExceptionType, 2> kDeferredTypes = {
      debug_ipc::ExceptionType::kPageFault,
      debug_ipc::ExceptionType::kSoftwareBreakpoint,
  };

  for (debug_ipc::ExceptionType type : kDeferredTypes) {
    SCOPED_TRACE(debug_ipc::ExceptionTypeToString(type));
    auto [exc, tracker] = MakeTrackedException(kProcessKoid, kThreadKoid, type,
                                               debug_ipc::ExceptionStrategy::kFirstChance);
    job_handle->OnException(std::move(exc), MockJobExceptionInfo::kException);

    EXPECT_TRUE(tracker->destroyed);
    EXPECT_EQ(tracker->resolution, ExceptionHandle::Resolution::kTryNext);
    EXPECT_TRUE(tracker->strategy_set);
    EXPECT_EQ(tracker->strategy, debug_ipc::ExceptionStrategy::kSecondChance);
    EXPECT_EQ(agent.GetDebuggedProcess(kProcessKoid), nullptr);
    EXPECT_TRUE(observer.events().empty());
  }
}

TEST_F(JobDebuggerExceptionTest, HeadlessSecondChanceAndAncestorTriggerServerTeardown) {
  constexpr zx_koid_t kJobKoid = 8;
  constexpr zx_koid_t kDirectProcessKoid = 9;
  constexpr zx_koid_t kDirectThreadKoid = 10;
  constexpr zx_koid_t kGrandchildProcessKoid = 14;
  constexpr zx_koid_t kGrandchildThreadKoid = 15;

  struct Case {
    const char* name;
    zx_koid_t pid;
    zx_koid_t tid;
    debug_ipc::ExceptionStrategy initial_strategy;
    debug::Status set_strategy_status;
  };
  const std::array<Case, 3> kCases = {
      Case{
          .name = "DirectChildSecondChance",
          .pid = kDirectProcessKoid,
          .tid = kDirectThreadKoid,
          .initial_strategy = debug_ipc::ExceptionStrategy::kSecondChance,
      },
      Case{
          .name = "AncestorJobFirstChance",
          .pid = kGrandchildProcessKoid,
          .tid = kGrandchildThreadKoid,
          .initial_strategy = debug_ipc::ExceptionStrategy::kFirstChance,
      },
      Case{
          .name = "DirectChildSetStrategyFailure",
          .pid = kDirectProcessKoid,
          .tid = kDirectThreadKoid,
          .initial_strategy = debug_ipc::ExceptionStrategy::kFirstChance,
          .set_strategy_status = debug::Status("cannot set strategy"),
      },
  };

  for (const Case& tc : kCases) {
    SCOPED_TRACE(tc.name);

    DebugAgent agent(MockSystemInterface::CreateWithData());
    ASSERT_FALSE(agent.is_connected());

    bool got_fatal_event = false;
    ScopedFidlFatalClient fidl_client(&agent, &loop(), [&] {
      got_fatal_event = true;
      loop().QuitNow();
    });

    MockJobHandle* job_handle = AttachClientJob(&agent, kJobKoid);
    ASSERT_NE(job_handle, nullptr);

    auto [exc, tracker] = MakeTrackedException(tc.pid, tc.tid, debug_ipc::ExceptionType::kPageFault,
                                               tc.initial_strategy);
    if (tc.set_strategy_status.has_error()) {
      exc->set_set_strategy_status(tc.set_strategy_status);
    }
    job_handle->OnException(std::move(exc), MockJobExceptionInfo::kException);

    ASSERT_TRUE(RunLoopWithTimeout(loop()));
    loop().RunUntilNoTasks();

    EXPECT_TRUE(got_fatal_event);
    ASSERT_EQ(fidl_client.exceptions().size(), 1u);
    ASSERT_TRUE(fidl_client.exceptions()[0].thread().has_value());
    EXPECT_EQ(fidl_client.exceptions()[0].thread().value_or(ZX_KOID_INVALID), tc.tid);

    EXPECT_TRUE(tracker->destroyed);
    EXPECT_EQ(tracker->resolution, ExceptionHandle::Resolution::kTryNext);
    EXPECT_FALSE(tracker->strategy_set);
    EXPECT_EQ(agent.GetDebuggedProcess(tc.pid), nullptr);
    EXPECT_NE(agent.GetDebuggedJob(kJobKoid), nullptr);
  }
}

TEST_F(JobDebuggerExceptionTest, CatchingParentJobBlocksDescendantJobAttach) {
  // In MockSystemInterface::CreateWithData(), root (1) -> job1 (8) -> job11 (13).
  constexpr zx_koid_t kJob1Koid = 8;
  constexpr zx_koid_t kJob11Koid = 13;

  // Root job alone must not block child job attaches.
  {
    MockDebugAgentHarness harness;

    MockJobHandle* job1 = AttachClientJob(harness.debug_agent(), kJob1Koid,
                                          debug_ipc::AttachConfig::Priority::kStrong);
    ASSERT_NE(job1, nullptr);
    EXPECT_EQ(job1->observer_type(), JobExceptionChannelType::kDebugger);
    EXPECT_TRUE(job1->catch_exceptions());

    // Parent attached with kDebugger + catch_exceptions = true blocks child job attach.
    debug_ipc::AttachRequest child_req;
    child_req.koid = kJob11Koid;
    child_req.config.target = debug_ipc::TaskType::kJob;
    child_req.config.priority = debug_ipc::AttachConfig::Priority::kWeak;
    debug_ipc::AttachReply child_reply;
    harness.debug_agent()->OnAttach(child_req, &child_reply);
    EXPECT_TRUE(child_reply.status.has_error());
    EXPECT_EQ(child_reply.status.type(), debug::Status::kAlreadyExists);
    EXPECT_EQ(harness.debug_agent()->GetDebuggedJob(kJob11Koid), nullptr);
  }

  // Minimal parent job attach (kNone) does not block child job attach.
  {
    MockDebugAgentHarness harness;
    MockJobHandle* job1 = AttachClientJob(harness.debug_agent(), kJob1Koid,
                                          debug_ipc::AttachConfig::Priority::kMinimal);
    ASSERT_NE(job1, nullptr);
    EXPECT_EQ(job1->observer_type(), JobExceptionChannelType::kNone);

    MockJobHandle* job11 = AttachClientJob(harness.debug_agent(), kJob11Koid,
                                           debug_ipc::AttachConfig::Priority::kWeak);
    ASSERT_NE(job11, nullptr);
  }
}

TEST_F(JobDebuggerExceptionTest, ExplicitRootJobAttachBlocksRepeatAndDescendantJobAttaches) {
  // In MockSystemInterface::CreateWithData(), root (1) -> job1 (8) -> job11 (13).
  constexpr zx_koid_t kRootKoid = 1;
  constexpr zx_koid_t kJob1Koid = 8;
  constexpr zx_koid_t kJob11Koid = 13;

  MockDebugAgentHarness harness;
  MockJobHandle* root_client_job = AttachClientJob(harness.debug_agent(), kRootKoid);
  ASSERT_NE(root_client_job, nullptr);
  DebuggedJob* attached_root = harness.debug_agent()->GetDebuggedJob(kRootKoid);
  ASSERT_NE(attached_root, nullptr);

  // IsAttachedToDescendantJobOf remains strictly below ancestor_job_koid.
  EXPECT_FALSE(harness.debug_agent()->IsAttachedToDescendantJobOf(kRootKoid, kRootKoid));
  EXPECT_FALSE(harness.debug_agent()->IsAttachedToDescendantJobOf(kRootKoid, kJob1Koid));
  EXPECT_FALSE(harness.debug_agent()->IsAttachedToDescendantJobOf(kRootKoid, kJob11Koid));

  // Repeat attach to root_koid and attaches to descendant jobs must be rejected.
  for (zx_koid_t target_koid : {kRootKoid, kJob1Koid, kJob11Koid}) {
    debug_ipc::AttachRequest req;
    req.koid = target_koid;
    req.config.target = debug_ipc::TaskType::kJob;
    req.config.priority = debug_ipc::AttachConfig::Priority::kWeak;
    debug_ipc::AttachReply reply;
    harness.debug_agent()->OnAttach(req, &reply);
    EXPECT_TRUE(reply.status.has_error());
    EXPECT_EQ(reply.status.type(), debug::Status::kAlreadyExists);
  }

  EXPECT_EQ(harness.debug_agent()->GetDebuggedJob(kRootKoid), attached_root);
  EXPECT_EQ(harness.debug_agent()->GetDebuggedJob(kJob1Koid), nullptr);
  EXPECT_EQ(harness.debug_agent()->GetDebuggedJob(kJob11Koid), nullptr);
}

void SeedSoftwareBreakpointInstruction(DebuggedProcess* proc, zx_koid_t thread_koid) {
  constexpr uint64_t kBreakpointAddress = 0x2000;
  std::vector<uint8_t> break_bytes(arch::kBreakInstructionSize);
  std::memcpy(break_bytes.data(), &arch::kBreakInstruction, arch::kBreakInstructionSize);
  static_cast<MockProcessHandle&>(proc->process_handle())
      .mock_memory()
      .AddMemory(kBreakpointAddress, break_bytes);
  DebuggedThread* thread = proc->GetThread(thread_koid);
  ASSERT_NE(thread, nullptr);
  GeneralRegisters regs;
  regs.set_ip(kBreakpointAddress + arch::kExceptionOffsetForSoftwareBreakpoint);
  static_cast<MockThreadHandle&>(thread->thread_handle()).SetGeneralRegisters(regs);
}

void AttachDeliverAndDetach(MockDebugAgentHarness& harness, debug::MessageLoop* loop,
                            zx_koid_t process_koid, zx_koid_t thread_koid, uint64_t exception_koid,
                            bool backtrace_request = false) {
  DebuggedProcess* proc = AttachProcess(harness.debug_agent(), loop, process_koid);
  ASSERT_NE(proc, nullptr);
  if (backtrace_request) {
    ASSERT_NO_FATAL_FAILURE(SeedSoftwareBreakpointInstruction(proc, thread_koid));
  }

  const size_t prior_exceptions = harness.stream_backend()->exceptions().size();
  auto [proc_exc, proc_tracker] =
      backtrace_request
          ? MakeTrackedBacktraceException(process_koid, thread_koid, debug::Status(),
                                          exception_koid)
          : MakeTrackedException(process_koid, thread_koid, debug_ipc::ExceptionType::kPageFault,
                                 debug_ipc::ExceptionStrategy::kFirstChance, exception_koid);
  proc->OnException(std::move(proc_exc));
  ASSERT_EQ(harness.stream_backend()->exceptions().size(), prior_exceptions + 1);
  ASSERT_NE(proc->GetThread(thread_koid), nullptr);
  ASSERT_TRUE(proc->GetThread(thread_koid)->in_exception());

  DetachTask(harness.debug_agent(), process_koid);
  EXPECT_EQ(harness.debug_agent()->GetDebuggedProcess(process_koid), nullptr);
  EXPECT_TRUE(proc_tracker->destroyed);
  EXPECT_EQ(proc_tracker->resolution, ExceptionHandle::Resolution::kTryNext);
  EXPECT_FALSE(proc_tracker->strategy_set);
}

void DeliverAndExpectTryNext(MockDebugAgentHarness& harness, MockJobHandle* job_handle,
                             zx_koid_t process_koid, zx_koid_t thread_koid,
                             uint64_t exception_koid) {
  RecordingNotificationObserver observer(harness.debug_agent());
  auto [exc, tracker] =
      MakeTrackedException(process_koid, thread_koid, debug_ipc::ExceptionType::kPageFault,
                           debug_ipc::ExceptionStrategy::kFirstChance, exception_koid);
  job_handle->OnException(std::move(exc), MockJobExceptionInfo::kException);
  EXPECT_TRUE(tracker->destroyed);
  EXPECT_EQ(tracker->resolution, ExceptionHandle::Resolution::kTryNext);
  EXPECT_FALSE(tracker->strategy_set);
  EXPECT_EQ(harness.debug_agent()->GetDebuggedProcess(process_koid), nullptr);
  EXPECT_TRUE(observer.events().empty());
}

void DeliverAndExpectCaught(MockDebugAgentHarness& harness, MockJobHandle* job_handle,
                            zx_koid_t process_koid, zx_koid_t thread_koid, uint64_t exception_koid,
                            const std::vector<std::string>& expected_events) {
  RecordingNotificationObserver observer(harness.debug_agent());
  auto [exc, tracker] =
      MakeTrackedException(process_koid, thread_koid, debug_ipc::ExceptionType::kPageFault,
                           debug_ipc::ExceptionStrategy::kFirstChance, exception_koid);
  job_handle->OnException(std::move(exc), MockJobExceptionInfo::kException);
  EXPECT_FALSE(tracker->destroyed);
  EXPECT_THAT(observer.events(), ::testing::ElementsAreArray(expected_events));
  EXPECT_NE(harness.debug_agent()->GetDebuggedProcess(process_koid), nullptr);
}

TEST_F(JobDebuggerExceptionTest, NonRootParentJobYieldsToClientAttachedChildJob) {
  // In MockSystemInterface::CreateWithData(), job1 (8) -> proc 9 (t10) and job11 (13) -> proc 14
  // (t15).
  constexpr zx_koid_t kParentJobKoid = 8;
  constexpr zx_koid_t kChildJobKoid = 13;
  constexpr zx_koid_t kChildProcKoid = 14;
  constexpr zx_koid_t kChildThreadKoid = 15;
  constexpr zx_koid_t kDirectProcKoid = 9;
  constexpr zx_koid_t kDirectThreadKoid = 10;

  MockDebugAgentHarness harness;

  ASSERT_NE(AttachClientJob(harness.debug_agent(), kChildJobKoid), nullptr);
  MockJobHandle* parent_job_handle = AttachClientJob(harness.debug_agent(), kParentJobKoid);
  ASSERT_NE(parent_job_handle, nullptr);

  // Non-root parent job1 yields for processes covered by attached child job11.
  DeliverAndExpectTryNext(harness, parent_job_handle, kChildProcKoid, kChildThreadKoid,
                          ZX_KOID_INVALID);

  // Parent job1 still catches faults for its own direct child process outside job11.
  DeliverAndExpectCaught(harness, parent_job_handle, kDirectProcKoid, kDirectThreadKoid,
                         ZX_KOID_INVALID, {"process_starting", "thread_starting", "exception"});
}

// -------------------------------------------------------------------------------------------------
// Section B: backtrace_request Handling
// -------------------------------------------------------------------------------------------------

void DeliverBacktraceAndExpect(MockDebugAgentHarness& harness, MockJobHandle* job_handle,
                               zx_koid_t process_koid, zx_koid_t thread_koid,
                               ExceptionHandle::Resolution expected_resolution,
                               bool expected_cleanup_called,
                               debug::Status cleanup_status = debug::Status(),
                               uint64_t exception_koid = ZX_KOID_INVALID,
                               debug::Status set_resolution_status = debug::Status()) {
  RecordingNotificationObserver observer(harness.debug_agent());
  const size_t prior_process_starts = harness.stream_backend()->process_starts().size();
  const size_t prior_thread_starts = harness.stream_backend()->thread_starts().size();
  const size_t prior_exceptions = harness.stream_backend()->exceptions().size();

  auto [exc, tracker] = MakeTrackedBacktraceException(process_koid, thread_koid,
                                                      std::move(cleanup_status), exception_koid);
  if (set_resolution_status.has_error()) {
    exc->set_set_resolution_status(std::move(set_resolution_status));
  }
  job_handle->OnException(std::move(exc), MockJobExceptionInfo::kException);

  EXPECT_TRUE(tracker->destroyed);
  EXPECT_EQ(tracker->cleanup_called, expected_cleanup_called);
  EXPECT_EQ(tracker->resolution, expected_resolution);
  EXPECT_EQ(harness.debug_agent()->GetDebuggedProcess(process_koid), nullptr);
  EXPECT_EQ(harness.stream_backend()->process_starts().size(), prior_process_starts);
  EXPECT_EQ(harness.stream_backend()->thread_starts().size(), prior_thread_starts);
  EXPECT_EQ(harness.stream_backend()->exceptions().size(), prior_exceptions);
  EXPECT_TRUE(observer.events().empty());
}

TEST_F(JobDebuggerExceptionTest, ClientJobIgnoresBacktraceRequest) {
  constexpr zx_koid_t kJobKoid = 8;
  constexpr zx_koid_t kProcessKoid = 9;
  constexpr zx_koid_t kThreadKoid = 10;

  MockDebugAgentHarness harness;
  MockJobHandle* job_handle = AttachClientJob(harness.debug_agent(), kJobKoid);
  ASSERT_NE(job_handle, nullptr);

  DebuggedJob* client_job = harness.debug_agent()->GetDebuggedJob(kJobKoid);
  ASSERT_NE(client_job, nullptr);
  EXPECT_NE(client_job, harness.root_job());
  EXPECT_TRUE(client_job->catches_exceptions());

  DeliverBacktraceAndExpect(harness, job_handle, kProcessKoid, kThreadKoid,
                            ExceptionHandle::Resolution::kTryNext,
                            /*expected_cleanup_called=*/false);
}

TEST_F(JobDebuggerExceptionTest, RootJobBacktraceCleanupFailureLeavesTryNext) {
  constexpr zx_koid_t kRootJobKoid = 1;
  constexpr zx_koid_t kProcessKoid = 2;
  constexpr zx_koid_t kThreadKoid = 3;

  MockDebugAgentHarness harness;
  MockJobHandle* root_job_handle = AttachClientJob(harness.debug_agent(), kRootJobKoid);
  ASSERT_NE(root_job_handle, nullptr);

  DeliverBacktraceAndExpect(harness, root_job_handle, kProcessKoid, kThreadKoid,
                            ExceptionHandle::Resolution::kTryNext,
                            /*expected_cleanup_called=*/true, debug::Status("cleanup failed"));
}

TEST_F(JobDebuggerExceptionTest, RootJobBacktraceSetResolutionFailureLeavesTryNext) {
  constexpr zx_koid_t kRootJobKoid = 1;
  constexpr zx_koid_t kProcessKoid = 2;
  constexpr zx_koid_t kThreadKoid = 3;

  MockDebugAgentHarness harness;
  MockJobHandle* root_job_handle = AttachClientJob(harness.debug_agent(), kRootJobKoid);
  ASSERT_NE(root_job_handle, nullptr);

  DeliverBacktraceAndExpect(harness, root_job_handle, kProcessKoid, kThreadKoid,
                            ExceptionHandle::Resolution::kTryNext,
                            /*expected_cleanup_called=*/true, debug::Status(), ZX_KOID_INVALID,
                            debug::Status("set resolution failed"));
}

TEST_F(JobDebuggerExceptionTest, ExplicitRootJobAttachConsumesBacktraceRequest) {
  constexpr zx_koid_t kRootJobKoid = 1;
  constexpr zx_koid_t kProcessKoid = 9;
  constexpr zx_koid_t kThreadKoid = 10;

  MockDebugAgentHarness harness;
  MockJobHandle* root_job_handle = AttachClientJob(harness.debug_agent(), kRootJobKoid);
  ASSERT_NE(root_job_handle, nullptr);

  DeliverBacktraceAndExpect(harness, root_job_handle, kProcessKoid, kThreadKoid,
                            ExceptionHandle::Resolution::kHandled,
                            /*expected_cleanup_called=*/true);
}

TEST_F(JobDebuggerExceptionTest, DetachedBacktraceRequestOnCatchingRootJobReleasesTryNext) {
  constexpr zx_koid_t kRootJobKoid = 1;
  constexpr zx_koid_t kProcessKoid = 9;
  constexpr zx_koid_t kThreadKoid = 10;
  constexpr zx_koid_t kFirstExceptionKoid = 1001;
  constexpr zx_koid_t kSecondExceptionKoid = 1002;

  MockDebugAgentHarness harness;
  MockJobHandle* root_job_handle = AttachClientJob(harness.debug_agent(), kRootJobKoid);
  ASSERT_NE(root_job_handle, nullptr);

  ASSERT_NO_FATAL_FAILURE(AttachDeliverAndDetach(harness, &loop(), kProcessKoid, kThreadKoid,
                                                 kFirstExceptionKoid, /*backtrace_request=*/true));

  // The detached backtrace request propagating to the catching root job matches
  // detached_pending_exceptions_ and releases at TRY_NEXT without cleaning up or handling.
  DeliverBacktraceAndExpect(
      harness, root_job_handle, kProcessKoid, kThreadKoid, ExceptionHandle::Resolution::kTryNext,
      /*expected_cleanup_called=*/false, debug::Status(), kFirstExceptionKoid);

  // Re-delivering a subsequent backtrace request with a new koid is consumed by the root job.
  DeliverBacktraceAndExpect(
      harness, root_job_handle, kProcessKoid, kThreadKoid, ExceptionHandle::Resolution::kHandled,
      /*expected_cleanup_called=*/true, debug::Status(), kSecondExceptionKoid);
}

TEST_F(JobDebuggerExceptionTest, MultiJobDetachedBacktraceRequestPassesThroughChildJobToRootJob) {
  constexpr zx_koid_t kRootJobKoid = 1;
  constexpr zx_koid_t kChildJobKoid = 8;
  constexpr zx_koid_t kProcessKoid = 9;
  constexpr zx_koid_t kThreadKoid = 10;
  constexpr zx_koid_t kFirstExceptionKoid = 1001;
  constexpr zx_koid_t kSecondExceptionKoid = 1002;

  MockDebugAgentHarness harness;
  MockJobHandle* child_job_handle = AttachClientJob(harness.debug_agent(), kChildJobKoid);
  ASSERT_NE(child_job_handle, nullptr);
  MockJobHandle* root_job_handle = AttachClientJob(harness.debug_agent(), kRootJobKoid);
  ASSERT_NE(root_job_handle, nullptr);

  ASSERT_NO_FATAL_FAILURE(AttachDeliverAndDetach(harness, &loop(), kProcessKoid, kThreadKoid,
                                                 kFirstExceptionKoid, /*backtrace_request=*/true));

  // Read-only lookup preserves the detached KOID in detached_pending_exceptions_, so both the
  // child job and the catching root job release the detached backtrace request at TRY_NEXT.
  DeliverBacktraceAndExpect(
      harness, child_job_handle, kProcessKoid, kThreadKoid, ExceptionHandle::Resolution::kTryNext,
      /*expected_cleanup_called=*/false, debug::Status(), kFirstExceptionKoid);
  DeliverBacktraceAndExpect(
      harness, root_job_handle, kProcessKoid, kThreadKoid, ExceptionHandle::Resolution::kTryNext,
      /*expected_cleanup_called=*/false, debug::Status(), kFirstExceptionKoid);

  // A subsequent backtrace request is ignored by the child job and consumed by the root job.
  DeliverBacktraceAndExpect(
      harness, child_job_handle, kProcessKoid, kThreadKoid, ExceptionHandle::Resolution::kTryNext,
      /*expected_cleanup_called=*/false, debug::Status(), kSecondExceptionKoid);
  DeliverBacktraceAndExpect(
      harness, root_job_handle, kProcessKoid, kThreadKoid, ExceptionHandle::Resolution::kHandled,
      /*expected_cleanup_called=*/true, debug::Status(), kSecondExceptionKoid);
}

TEST_F(JobDebuggerExceptionTest, DetachFromProcessDoesNotRecatchNonDebuggerExceptionOnParentJob) {
  constexpr zx_koid_t kJobKoid = 8;
  constexpr zx_koid_t kProcessKoid = 9;
  constexpr zx_koid_t kThreadKoid = 10;
  constexpr zx_koid_t kFirstExceptionKoid = 1001;
  constexpr zx_koid_t kSecondExceptionKoid = 1002;

  MockDebugAgentHarness harness;
  MockJobHandle* job_handle = AttachClientJob(harness.debug_agent(), kJobKoid);
  ASSERT_NE(job_handle, nullptr);

  ASSERT_NO_FATAL_FAILURE(
      AttachDeliverAndDetach(harness, &loop(), kProcessKoid, kThreadKoid, kFirstExceptionKoid));

  // An incoming exception with ZX_KOID_INVALID does not match an armed entry.
  EXPECT_FALSE(harness.debug_agent()->IsDetachedPendingException(ZX_KOID_INVALID));

  // The same fault propagating as TRY_NEXT to the parent JOB_DEBUGGER must pass through untouched.
  DeliverAndExpectTryNext(harness, job_handle, kProcessKoid, kThreadKoid, kFirstExceptionKoid);

  // A subsequent new exception with a different KOID is caught.
  DeliverAndExpectCaught(harness, job_handle, kProcessKoid, kThreadKoid, kSecondExceptionKoid,
                         {"process_starting", "thread_starting", "exception"});
}

TEST_F(JobDebuggerExceptionTest,
       DetachedFirstChanceHandledInProcessDoesNotSuppressLaterJobException) {
  constexpr zx_koid_t kJobKoid = 8;
  constexpr zx_koid_t kProcessKoid = 9;
  constexpr zx_koid_t kThreadKoid = 10;
  constexpr zx_koid_t kFirstExceptionKoid = 1001;
  constexpr zx_koid_t kSecondExceptionKoid = 1002;

  MockDebugAgentHarness harness;
  MockJobHandle* job_handle = AttachClientJob(harness.debug_agent(), kJobKoid);
  ASSERT_NE(job_handle, nullptr);

  ASSERT_NO_FATAL_FAILURE(
      AttachDeliverAndDetach(harness, &loop(), kProcessKoid, kThreadKoid, kFirstExceptionKoid));

  // First exception is handled in-process or in restricted mode before reaching the parent job.
  // A later new exception on the same (pid, tid) with a new koid must still be caught.
  DeliverAndExpectCaught(harness, job_handle, kProcessKoid, kThreadKoid, kSecondExceptionKoid,
                         {"process_starting", "thread_starting", "exception"});
  DebuggedProcess* recaught = harness.debug_agent()->GetDebuggedProcess(kProcessKoid);
  ASSERT_NE(recaught, nullptr);
  ASSERT_NE(recaught->GetThread(kThreadKoid), nullptr);
  EXPECT_TRUE(recaught->GetThread(kThreadKoid)->in_exception());
}

TEST_F(JobDebuggerExceptionTest,
       JobOriginatedExceptionUpgradedViaAttachNowAndDetachedDoesNotSuppressLaterException) {
  constexpr zx_koid_t kJobKoid = 8;
  constexpr zx_koid_t kProcessKoid = 9;
  constexpr zx_koid_t kThreadKoid = 10;
  constexpr zx_koid_t kFirstExceptionKoid = 1001;
  constexpr zx_koid_t kSecondExceptionKoid = 1002;

  MockDebugAgentHarness harness;
  MockJobHandle* job_handle = AttachClientJob(harness.debug_agent(), kJobKoid);
  ASSERT_NE(job_handle, nullptr);

  // Job-originated exception lazily tracks the process at minimal priority.
  auto [first_exc, first_tracker] =
      MakeTrackedException(kProcessKoid, kThreadKoid, debug_ipc::ExceptionType::kPageFault,
                           debug_ipc::ExceptionStrategy::kFirstChance, kFirstExceptionKoid);
  job_handle->OnException(std::move(first_exc), MockJobExceptionInfo::kException);
  DebuggedProcess* proc = harness.debug_agent()->GetDebuggedProcess(kProcessKoid);
  ASSERT_NE(proc, nullptr);
  EXPECT_FALSE(proc->IsAttached());
  ASSERT_TRUE(proc->GetThread(kThreadKoid)->in_exception());

  // Upgrade to an explicit process attach via AttachNow(), then detach.
  ASSERT_EQ(AttachProcess(harness.debug_agent(), &loop(), kProcessKoid), proc);

  DetachTask(harness.debug_agent(), kProcessKoid);
  EXPECT_TRUE(first_tracker->destroyed);
  EXPECT_EQ(first_tracker->resolution, ExceptionHandle::Resolution::kTryNext);

  // A later exception with a new koid must be caught.
  DeliverAndExpectCaught(harness, job_handle, kProcessKoid, kThreadKoid, kSecondExceptionKoid,
                         {"process_starting", "thread_starting", "exception"});
  DebuggedProcess* recaught = harness.debug_agent()->GetDebuggedProcess(kProcessKoid);
  ASSERT_NE(recaught, nullptr);
  ASSERT_NE(recaught->GetThread(kThreadKoid), nullptr);
  EXPECT_TRUE(recaught->GetThread(kThreadKoid)->in_exception());
}

TEST_F(JobDebuggerExceptionTest, MultiJobDetachedExceptionPreservedAcrossChildAndParentJobs) {
  // In MockSystemInterface::CreateWithData(), root (1) -> job1 (8) -> job11 (13) -> proc 14 (t15).
  constexpr zx_koid_t kRootJobKoid = 1;
  constexpr zx_koid_t kParentJobKoid = 8;
  constexpr zx_koid_t kChildJobKoid = 13;
  constexpr zx_koid_t kProcessKoid = 14;
  constexpr zx_koid_t kThreadKoid = 15;
  constexpr zx_koid_t kFirstExceptionKoid = 1001;
  constexpr zx_koid_t kSecondExceptionKoid = 1002;

  MockDebugAgentHarness harness;
  MockJobHandle* child_job_handle = AttachClientJob(harness.debug_agent(), kChildJobKoid);
  ASSERT_NE(child_job_handle, nullptr);
  MockJobHandle* parent_job_handle = AttachClientJob(harness.debug_agent(), kParentJobKoid);
  ASSERT_NE(parent_job_handle, nullptr);
  MockJobHandle* root_job_handle = AttachClientJob(harness.debug_agent(), kRootJobKoid);
  ASSERT_NE(root_job_handle, nullptr);

  ASSERT_NO_FATAL_FAILURE(
      AttachDeliverAndDetach(harness, &loop(), kProcessKoid, kThreadKoid, kFirstExceptionKoid));

  // Read-only lookup lets all catching jobs in the hierarchy release the detached KOID at TRY_NEXT
  // regardless of delivery order.
  for (MockJobHandle* job_handle : {root_job_handle, child_job_handle, parent_job_handle}) {
    DeliverAndExpectTryNext(harness, job_handle, kProcessKoid, kThreadKoid, kFirstExceptionKoid);
  }

  // Process 14 has two threads in MockSystemInterface::CreateWithData(), so
  // PopulateCurrentThreads() emits two thread_starting notifications before the exception.
  DeliverAndExpectCaught(harness, child_job_handle, kProcessKoid, kThreadKoid, kSecondExceptionKoid,
                         {"process_starting", "thread_starting", "thread_starting", "exception"});
}

TEST_F(JobDebuggerExceptionTest, DetachedPendingExceptionsBoundedRingEvictsOldestAndSkipsInvalid) {
  constexpr zx_koid_t kJobKoid = 8;
  constexpr zx_koid_t kProcessKoid = 9;
  constexpr zx_koid_t kThreadKoid = 10;
  constexpr zx_koid_t kBaseExceptionKoid = 5000;

  MockDebugAgentHarness harness;
  MockJobHandle* job_handle = AttachClientJob(harness.debug_agent(), kJobKoid);
  ASSERT_NE(job_handle, nullptr);

  for (size_t i = 0; i < DebugAgent::kMaxDetachedPendingExceptions; ++i) {
    ASSERT_NO_FATAL_FAILURE(AttachDeliverAndDetach(harness, &loop(), kProcessKoid, kThreadKoid,
                                                   kBaseExceptionKoid + i));
  }

  // Detaching an exception with ZX_KOID_INVALID must neither be recorded nor evict oldest entries.
  ASSERT_NO_FATAL_FAILURE(
      AttachDeliverAndDetach(harness, &loop(), kProcessKoid, kThreadKoid, ZX_KOID_INVALID));
  EXPECT_FALSE(harness.debug_agent()->IsDetachedPendingException(ZX_KOID_INVALID));
  EXPECT_TRUE(harness.debug_agent()->IsDetachedPendingException(kBaseExceptionKoid));

  // Recording one more valid KOID evicts the oldest entry (kBaseExceptionKoid) while preserving
  // newer ones.
  const zx_koid_t newest_koid = kBaseExceptionKoid + DebugAgent::kMaxDetachedPendingExceptions;
  ASSERT_NO_FATAL_FAILURE(
      AttachDeliverAndDetach(harness, &loop(), kProcessKoid, kThreadKoid, newest_koid));

  EXPECT_FALSE(harness.debug_agent()->IsDetachedPendingException(kBaseExceptionKoid));
  EXPECT_TRUE(harness.debug_agent()->IsDetachedPendingException(kBaseExceptionKoid + 1));
  EXPECT_TRUE(harness.debug_agent()->IsDetachedPendingException(newest_koid));

  // The evicted KOID is no longer suppressed when delivered on the catching job.
  DeliverAndExpectCaught(harness, job_handle, kProcessKoid, kThreadKoid, kBaseExceptionKoid,
                         {"process_starting", "thread_starting", "exception"});
}

TEST_F(JobDebuggerExceptionTest, KillAttachedProcessResolvesHeldExceptionBeforeClearingThreads) {
  constexpr zx_koid_t kJobKoid = 8;
  constexpr zx_koid_t kProcessKoid = 9;
  constexpr zx_koid_t kThreadKoid = 10;
  constexpr zx_koid_t kExceptionKoid = 1001;

  MockDebugAgentHarness harness;
  ASSERT_NE(AttachClientJob(harness.debug_agent(), kJobKoid), nullptr);

  DebuggedProcess* proc = AttachProcess(harness.debug_agent(), &loop(), kProcessKoid);
  ASSERT_NE(proc, nullptr);

  auto [proc_exc, proc_tracker] =
      MakeTrackedException(kProcessKoid, kThreadKoid, debug_ipc::ExceptionType::kPageFault,
                           debug_ipc::ExceptionStrategy::kFirstChance, kExceptionKoid);
  proc->OnException(std::move(proc_exc));
  DebuggedThread* thread = proc->GetThread(kThreadKoid);
  ASSERT_NE(thread, nullptr);
  ASSERT_TRUE(thread->in_exception());

  bool on_kill_called = false;
  static_cast<MockProcessHandle&>(proc->process_handle()).set_on_kill([&] {
    on_kill_called = true;
    EXPECT_TRUE(proc->IsAttached());
    EXPECT_TRUE(thread->in_exception());
    EXPECT_FALSE(proc_tracker->destroyed);
  });

  debug_ipc::KillRequest kill_request;
  kill_request.process_koid = kProcessKoid;
  debug_ipc::KillReply kill_reply;
  harness.debug_agent()->OnKill(kill_request, &kill_reply);

  EXPECT_TRUE(on_kill_called);
  EXPECT_TRUE(kill_reply.status.ok()) << kill_reply.status.message();
  EXPECT_TRUE(proc_tracker->destroyed);
  EXPECT_EQ(proc_tracker->resolution, ExceptionHandle::Resolution::kHandled);
  EXPECT_EQ(harness.debug_agent()->GetDebuggedProcess(kProcessKoid), nullptr);
  EXPECT_FALSE(harness.debug_agent()->IsDetachedPendingException(kExceptionKoid));
}

TEST_F(JobDebuggerExceptionTest, KillFailureLimboFallbackRecordsDetachedPendingException) {
  constexpr zx_koid_t kJobKoid = 8;
  constexpr zx_koid_t kProcessKoid = 9;
  constexpr zx_koid_t kThreadKoid = 10;
  constexpr zx_koid_t kLimboExceptionKoid = 1001;
  constexpr zx_koid_t kSecondExceptionKoid = 1002;

  MockDebugAgentHarness harness;
  MockJobHandle* job_handle = AttachClientJob(harness.debug_agent(), kJobKoid);
  ASSERT_NE(job_handle, nullptr);

  MockProcessHandle mock_process(kProcessKoid, "job1-p1");
  mock_process.set_job_koid(kJobKoid);
  mock_process.set_kill_status(debug::Status("Access denied"));
  MockThreadHandle mock_thread(kThreadKoid, "t1");
  mock_process.set_threads({mock_thread});

  auto resolution_changed = std::make_shared<bool>(false);
  auto limbo_resolution =
      std::make_shared<ExceptionHandle::Resolution>(ExceptionHandle::Resolution::kTryNext);
  MockExceptionHandle mock_exception(
      [resolution_changed, limbo_resolution](ExceptionHandle::Resolution res) {
        *resolution_changed = true;
        *limbo_resolution = res;
      },
      [](debug_ipc::ExceptionStrategy) {});
  mock_exception.set_koid(kLimboExceptionKoid);

  harness.system_interface()->mock_limbo_provider().AppendException(mock_process, mock_thread,
                                                                    mock_exception);

  DebuggedProcess* proc = AttachProcess(harness.debug_agent(), &loop(), kProcessKoid);
  ASSERT_NE(proc, nullptr);
  ASSERT_TRUE(proc->from_limbo());
  ASSERT_TRUE(proc->IsAttached());
  ASSERT_TRUE(proc->GetThread(kThreadKoid)->in_exception());

  debug_ipc::KillRequest kill_request;
  kill_request.process_koid = kProcessKoid;
  debug_ipc::KillReply kill_reply;
  harness.debug_agent()->OnKill(kill_request, &kill_reply);

  EXPECT_TRUE(kill_reply.status.ok()) << kill_reply.status.message();
  EXPECT_FALSE(*resolution_changed);
  EXPECT_EQ(*limbo_resolution, ExceptionHandle::Resolution::kTryNext);
  EXPECT_EQ(harness.debug_agent()->GetDebuggedProcess(kProcessKoid), nullptr);

  DeliverAndExpectTryNext(harness, job_handle, kProcessKoid, kThreadKoid, kLimboExceptionKoid);

  DeliverAndExpectCaught(harness, job_handle, kProcessKoid, kThreadKoid, kSecondExceptionKoid,
                         {"process_starting", "thread_starting", "exception"});
}

}  // namespace
}  // namespace debug_agent
