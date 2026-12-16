// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/debug_agent/debugged_job.h"

#include <gtest/gtest.h>

#include "src/developer/debug/debug_agent/mock_debug_agent_harness.h"
#include "src/developer/debug/debug_agent/mock_process.h"
#include "src/developer/debug/debug_agent/mock_thread.h"

namespace debug_agent {
namespace {

TEST(DebuggedJob, ReportUnhandledException) {
  debug_agent::MockDebugAgentHarness harness;
  DebuggedJob job(harness.debug_agent());

  constexpr zx_koid_t kJobKoid = 1234;
  auto mock_job_handle = std::make_unique<MockJobHandle>(kJobKoid);

  constexpr zx_koid_t kProcess1Koid = 1235;
  constexpr zx_koid_t kProcess1Thread1Koid = 1236;
  constexpr zx_koid_t kProcess2Koid = 1237;
  constexpr zx_koid_t kProcess2Thread1Koid = 1238;
  constexpr zx_koid_t kProcess2Thread2Koid = 1239;

  MockProcessHandle p1_handle(kProcess1Koid, "p1");
  p1_handle.set_threads({MockThreadHandle(kProcess1Thread1Koid, "t1")});

  MockProcessHandle p2_handle(kProcess2Koid, "p2");
  p2_handle.set_threads(
      {MockThreadHandle(kProcess2Thread1Koid, "t1"), MockThreadHandle(kProcess2Thread2Koid, "t2")});

  mock_job_handle->set_child_processes({p1_handle, p2_handle});

  MockJobHandle* job_handle = mock_job_handle.get();

  DebuggedJobCreateInfo create_info(std::move(mock_job_handle));
  // This tells the MockJobHandle that we are allowed to receive exception events, mimicking a real
  // system.
  create_info.priority = debug_ipc::AttachConfig::Priority::kStrong;
  ASSERT_TRUE(job.Init(std::move(create_info)).ok());

  auto mock_exception = std::make_unique<MockExceptionHandle>(kProcess1Koid, kProcess1Thread1Koid);

  job_handle->OnException(std::move(mock_exception), MockJobExceptionInfo::kException);

  ASSERT_EQ(harness.stream_backend()->process_starts().size(), 1u);
  EXPECT_EQ(harness.stream_backend()->process_starts()[0].koid, kProcess1Koid);
  EXPECT_EQ(harness.stream_backend()->process_starts()[0].attach_config.priority,
            debug_ipc::AttachConfig::Priority::kMinimal);
  EXPECT_EQ(harness.stream_backend()->process_starts()[0].attach_config.target,
            debug_ipc::TaskType::kJob);

  ASSERT_EQ(harness.stream_backend()->thread_starts().size(), 1u);
  EXPECT_EQ(harness.stream_backend()->thread_starts()[0].record.id.thread, kProcess1Thread1Koid);

  ASSERT_EQ(harness.stream_backend()->exceptions().size(), 1u);
  EXPECT_FALSE(harness.stream_backend()->exceptions()[0].job_only);
  EXPECT_TRUE(harness.stream_backend()->exceptions()[0].hit_breakpoints.empty());
  EXPECT_TRUE(harness.stream_backend()->exceptions()[0].other_affected_threads.empty());

  // The process is lazily tracked without claiming its exception channel, and the faulting thread
  // retains the exception handle for interactive inspection or detachment.
  EXPECT_EQ(mock_exception, nullptr);
  DebuggedProcess* tracked_process = harness.debug_agent()->GetDebuggedProcess(kProcess1Koid);
  ASSERT_NE(tracked_process, nullptr);
  EXPECT_FALSE(tracked_process->IsAttached());
  DebuggedThread* faulting_thread = tracked_process->GetThread(kProcess1Thread1Koid);
  ASSERT_NE(faulting_thread, nullptr);
  EXPECT_TRUE(faulting_thread->in_exception());
}

class DestructorNotifierExceptionHandle : public MockExceptionHandle {
 public:
  DestructorNotifierExceptionHandle(uint64_t process_koid, uint64_t thread_koid, bool* destroyed)
      : MockExceptionHandle(process_koid, thread_koid), destroyed_(destroyed) {}
  ~DestructorNotifierExceptionHandle() override { *destroyed_ = true; }

 private:
  bool* destroyed_;
};

TEST(DebuggedJob, Init_AttachConfig) {
  debug_agent::MockDebugAgentHarness harness;
  DebuggedJob job(harness.debug_agent());

  constexpr zx_koid_t kJobKoid = 1234;
  auto mock_job_handle = std::make_unique<MockJobHandle>(kJobKoid);
  MockJobHandle* handle_ptr = mock_job_handle.get();

  DebuggedJobCreateInfo create_info(std::move(mock_job_handle));
  create_info.priority = debug_ipc::AttachConfig::Priority::kMinimal;
  ASSERT_TRUE(job.Init(std::move(create_info)).ok());

  EXPECT_EQ(job.type(), JobExceptionChannelType::kNone);
  EXPECT_FALSE(job.catches_exceptions());
  EXPECT_EQ(handle_ptr->observer(), &job);
  EXPECT_EQ(handle_ptr->observer_type(), JobExceptionChannelType::kNone);
  EXPECT_FALSE(handle_ptr->catch_exceptions());

  // Test kWeak priority with catch_exceptions enabled (default) and disabled.
  auto mock_job_handle_weak = std::make_unique<MockJobHandle>(kJobKoid);
  MockJobHandle* handle_weak_ptr = mock_job_handle_weak.get();
  DebuggedJob job_weak(harness.debug_agent());
  DebuggedJobCreateInfo create_info_weak(std::move(mock_job_handle_weak));
  create_info_weak.priority = debug_ipc::AttachConfig::Priority::kWeak;
  ASSERT_TRUE(job_weak.Init(std::move(create_info_weak)).ok());
  EXPECT_EQ(job_weak.type(), JobExceptionChannelType::kDebugger);
  EXPECT_TRUE(job_weak.catches_exceptions());
  EXPECT_EQ(handle_weak_ptr->observer(), &job_weak);
  EXPECT_EQ(handle_weak_ptr->observer_type(), JobExceptionChannelType::kDebugger);
  EXPECT_TRUE(handle_weak_ptr->catch_exceptions());

  auto mock_job_handle_weak_no_catch = std::make_unique<MockJobHandle>(kJobKoid);
  MockJobHandle* handle_weak_no_catch_ptr = mock_job_handle_weak_no_catch.get();
  DebuggedJob job_weak_no_catch(harness.debug_agent());
  DebuggedJobCreateInfo create_info_weak_no_catch(std::move(mock_job_handle_weak_no_catch));
  create_info_weak_no_catch.priority = debug_ipc::AttachConfig::Priority::kWeak;
  create_info_weak_no_catch.catch_exceptions = false;
  ASSERT_TRUE(job_weak_no_catch.Init(std::move(create_info_weak_no_catch)).ok());
  EXPECT_EQ(job_weak_no_catch.type(), JobExceptionChannelType::kDebugger);
  EXPECT_FALSE(job_weak_no_catch.catches_exceptions());
  EXPECT_EQ(handle_weak_no_catch_ptr->observer_type(), JobExceptionChannelType::kDebugger);
  EXPECT_FALSE(handle_weak_no_catch_ptr->catch_exceptions());

  // Test kStrong priority.
  auto mock_job_handle_strong = std::make_unique<MockJobHandle>(kJobKoid);
  MockJobHandle* handle_strong_ptr = mock_job_handle_strong.get();
  DebuggedJob job_strong(harness.debug_agent());
  DebuggedJobCreateInfo create_info_strong(std::move(mock_job_handle_strong));
  create_info_strong.priority = debug_ipc::AttachConfig::Priority::kStrong;
  ASSERT_TRUE(job_strong.Init(std::move(create_info_strong)).ok());
  EXPECT_EQ(job_strong.type(), JobExceptionChannelType::kDebugger);
  EXPECT_TRUE(job_strong.catches_exceptions());
  EXPECT_EQ(handle_strong_ptr->observer(), &job_strong);
  EXPECT_EQ(handle_strong_ptr->observer_type(), JobExceptionChannelType::kDebugger);
  EXPECT_TRUE(handle_strong_ptr->catch_exceptions());
}

TEST(DebuggedJob, SetCatchExceptionsInPlaceToggle) {
  constexpr zx_koid_t kMinimalJobKoid = 1001;
  constexpr zx_koid_t kDebuggerJobKoid = 1002;

  MockDebugAgentHarness harness;

  // A minimal-priority job has no debugger channel and cannot enable exception catching.
  auto raw_minimal = std::make_unique<MockJobHandle>(kMinimalJobKoid);
  auto* minimal_handle = raw_minimal.get();
  DebuggedJob minimal_job(harness.debug_agent());
  DebuggedJobCreateInfo minimal_info(std::move(raw_minimal));
  minimal_info.priority = debug_ipc::AttachConfig::Priority::kMinimal;
  ASSERT_TRUE(minimal_job.Init(std::move(minimal_info)).ok());
  EXPECT_TRUE(minimal_job.SetCatchExceptions(false).ok());
  EXPECT_TRUE(minimal_job.SetCatchExceptions(true).has_error());
  EXPECT_FALSE(minimal_job.catches_exceptions());
  EXPECT_FALSE(minimal_handle->catch_exceptions());

  // A kDebugger job updates catch_exceptions on its existing kDebugger config.
  auto raw_dbg = std::make_unique<MockJobHandle>(kDebuggerJobKoid);
  auto* dbg_handle = raw_dbg.get();
  DebuggedJob dbg_job(harness.debug_agent());
  DebuggedJobCreateInfo dbg_info(std::move(raw_dbg));
  dbg_info.priority = debug_ipc::AttachConfig::Priority::kWeak;
  dbg_info.catch_exceptions = false;
  ASSERT_TRUE(dbg_job.Init(std::move(dbg_info)).ok());
  EXPECT_FALSE(dbg_job.catches_exceptions());
  EXPECT_FALSE(dbg_handle->catch_exceptions());

  ASSERT_TRUE(dbg_job.SetCatchExceptions(true).ok());
  EXPECT_EQ(dbg_job.type(), JobExceptionChannelType::kDebugger);
  EXPECT_TRUE(dbg_job.catches_exceptions());
  EXPECT_TRUE(dbg_handle->catch_exceptions());

  ASSERT_TRUE(dbg_job.SetCatchExceptions(false).ok());
  EXPECT_EQ(dbg_job.type(), JobExceptionChannelType::kDebugger);
  EXPECT_FALSE(dbg_job.catches_exceptions());
  EXPECT_FALSE(dbg_handle->catch_exceptions());
}

class LifetimeCheckingProcessHandle : public MockProcessHandle {
 public:
  LifetimeCheckingProcessHandle(zx_koid_t process_koid, const bool* exception_destroyed)
      : MockProcessHandle(process_koid), exception_destroyed_(exception_destroyed) {}

  zx_koid_t GetKoid() const override {
    EXPECT_FALSE(*exception_destroyed_);
    return MockProcessHandle::GetKoid();
  }

 private:
  const bool* exception_destroyed_;
};

TEST(DebuggedJob, OnProcessStarting_ExceptionLifetime) {
  MockDebugAgentHarness harness;
  DebuggedJob job(harness.debug_agent());

  constexpr zx_koid_t kJobKoid = 1234;
  auto mock_job_handle = std::make_unique<MockJobHandle>(kJobKoid);
  DebuggedJobCreateInfo create_info(std::move(mock_job_handle));
  create_info.priority = debug_ipc::AttachConfig::Priority::kStrong;
  ASSERT_TRUE(job.Init(std::move(create_info)).ok());

  bool exception_destroyed = false;
  constexpr zx_koid_t kProcessKoid = 5678;
  constexpr zx_koid_t kThreadKoid = 5679;

  auto process =
      std::make_unique<LifetimeCheckingProcessHandle>(kProcessKoid, &exception_destroyed);
  auto exception = std::make_unique<DestructorNotifierExceptionHandle>(kProcessKoid, kThreadKoid,
                                                                       &exception_destroyed);

  static_cast<JobExceptionObserver&>(job).OnProcessStarting(std::move(process),
                                                            std::move(exception));

  EXPECT_TRUE(exception_destroyed);
}

TEST(DebuggedJob, OnProcessNameChanged_ExceptionLifetime) {
  MockDebugAgentHarness harness;
  DebuggedJob job(harness.debug_agent());

  constexpr zx_koid_t kJobKoid = 1234;
  auto mock_job_handle = std::make_unique<MockJobHandle>(kJobKoid);
  DebuggedJobCreateInfo create_info(std::move(mock_job_handle));
  create_info.priority = debug_ipc::AttachConfig::Priority::kStrong;
  ASSERT_TRUE(job.Init(std::move(create_info)).ok());

  bool exception_destroyed = false;
  constexpr zx_koid_t kProcessKoid = 5678;
  constexpr zx_koid_t kThreadKoid = 5679;

  auto process =
      std::make_unique<LifetimeCheckingProcessHandle>(kProcessKoid, &exception_destroyed);
  auto exception = std::make_unique<DestructorNotifierExceptionHandle>(kProcessKoid, kThreadKoid,
                                                                       &exception_destroyed);

  static_cast<JobExceptionObserver&>(job).OnProcessNameChanged(std::move(process),
                                                               std::move(exception));

  EXPECT_TRUE(exception_destroyed);
}

}  // namespace
}  // namespace debug_agent
