// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/debug_agent/process_info_iterator.h"

#include <gtest/gtest.h>

#include "src/developer/debug/debug_agent/component_manager.h"
#include "src/developer/debug/debug_agent/debug_agent.h"
#include "src/developer/debug/debug_agent/mock_debug_agent_harness.h"
#include "src/developer/debug/debug_agent/mock_process_handle.h"
#include "src/developer/debug/debug_agent/mock_thread_handle.h"
#include "src/developer/debug/shared/test_with_loop.h"

namespace debug_agent {

namespace {
// Corresponding to processes in MockSystemInterface::CreateWithData.
constexpr zx_koid_t kProcess1JobKoid = 25;
constexpr zx_koid_t kProcess1Koid = 26;
constexpr zx_koid_t kProcess1Thread1Koid = 27;
constexpr zx_koid_t kProcess2JobKoid = 28;
constexpr zx_koid_t kProcess2Koid = 29;
constexpr zx_koid_t kProcess2Thread1Koid = 30;
constexpr zx_koid_t kProcess2Thread2Koid = 31;
}  // namespace

class ProcessInfoIteratorTest : public debug::TestWithLoop {
 public:
  // Individual tests may ignore this default set up by constructing an iterator without using
  // |MakeProcesses()|.
  void SetUp() override {
    debug::TestWithLoop::SetUp();

    MockProcessHandle process1(kProcess1Koid);
    process1.set_threads({MockThreadHandle(kProcess1Thread1Koid)});
    process1.set_job_koid(kProcess1JobKoid);
    all_procs_.push_back(std::move(process1));

    MockProcessHandle process2(kProcess2Koid);
    process2.set_threads(
        {MockThreadHandle(kProcess2Thread1Koid), MockThreadHandle(kProcess2Thread2Koid)});
    process2.set_job_koid(kProcess2JobKoid);
    all_procs_.push_back(std::move(process2));
  }

  DebugAgent* GetDebugAgent() { return harness_.debug_agent(); }

  std::vector<std::unique_ptr<ProcessHandle>> MakeProcesses() const {
    std::vector<std::unique_ptr<ProcessHandle>> result;
    result.reserve(all_procs_.size());
    for (const auto& proc : all_procs_) {
      result.push_back(std::make_unique<MockProcessHandle>(proc));
    }
    return result;
  }

  // Getters for iterator internals. This class doesn't own the iterator so the tests can configure
  // what is passed to the constructor.
  static size_t GetProcessIndex(const ProcessInfoIterator& iter) { return iter.process_index_; }
  static size_t GetThreadIndex(const ProcessInfoIterator& iter) { return iter.thread_index_; }
  static ProcessHandle* GetCurrentProcess(const ProcessInfoIterator& iter) {
    return iter.current_process_;
  }
  static ThreadHandle* GetCurrentThread(const ProcessInfoIterator& iter) {
    return iter.current_thread_;
  }
  static const std::string& GetCurrentMoniker(const ProcessInfoIterator& iter) {
    return iter.current_moniker_;
  }

 private:
  MockDebugAgentHarness harness_;

  std::vector<MockProcessHandle> all_procs_;
};

namespace {

TEST_F(ProcessInfoIteratorTest, NoProcesses) {
  // Doesn't use the processes set up in SetUp().
  ProcessInfoIterator iter(GetDebugAgent()->GetWeakPtr(), {}, std::nullopt);

  // In reality this should always produce an error to the FIDL client and never call this method,
  // but it's good to verify the edge cases anyway.
  EXPECT_FALSE(iter.Advance());
}

TEST_F(ProcessInfoIteratorTest, Advance) {
  ProcessInfoIterator iter(GetDebugAgent()->GetWeakPtr(), MakeProcesses(), std::nullopt);

  EXPECT_EQ(GetProcessIndex(iter), 0u);
  EXPECT_EQ(GetThreadIndex(iter), 0u);

  // This is nullptr because we have not called iter.Advance() yet.
  EXPECT_EQ(GetCurrentThread(iter), nullptr);
  ASSERT_NE(GetCurrentProcess(iter), nullptr);

  auto last_proc = GetCurrentProcess(iter);
  EXPECT_EQ(GetCurrentProcess(iter)->GetKoid(), kProcess1Koid);

  // Now advance the iterator. This will return true, the current process should remain the same and
  // current thread should be filled in now, while the thread index has advanced.
  EXPECT_TRUE(iter.Advance());
  EXPECT_EQ(GetProcessIndex(iter), 0u);
  EXPECT_EQ(GetThreadIndex(iter), 1u);
  EXPECT_EQ(GetCurrentProcess(iter), last_proc);
  ASSERT_NE(GetCurrentThread(iter), nullptr);
  EXPECT_EQ(GetCurrentThread(iter)->GetKoid(), kProcess1Thread1Koid);

  // Advance again. This time we should have updated to the next process and the first thread in
  // that process. Note that the thread index is actually 1, not 0. This is so that the caller isn't
  // required to call Advance twice at the boundary between the end of one process's threads and
  // another process's.
  EXPECT_TRUE(iter.Advance());
  EXPECT_EQ(GetProcessIndex(iter), 1u);
  EXPECT_EQ(GetThreadIndex(iter), 1u);
  EXPECT_NE(GetCurrentProcess(iter), last_proc);
  EXPECT_EQ(GetCurrentProcess(iter)->GetKoid(), kProcess2Koid);
  ASSERT_NE(GetCurrentThread(iter), nullptr);
  EXPECT_EQ(GetCurrentThread(iter)->GetKoid(), kProcess2Thread1Koid);

  // Update last_proc to reflect the change.
  last_proc = GetCurrentProcess(iter);

  // Advance to the second thread.
  EXPECT_TRUE(iter.Advance());
  EXPECT_EQ(GetProcessIndex(iter), 1u);
  EXPECT_EQ(GetThreadIndex(iter), 2u);
  EXPECT_EQ(GetCurrentProcess(iter), last_proc);
  EXPECT_EQ(GetCurrentProcess(iter)->GetKoid(), kProcess2Koid);
  ASSERT_NE(GetCurrentThread(iter), nullptr);
  EXPECT_EQ(GetCurrentThread(iter)->GetKoid(), kProcess2Thread2Koid);

  // Advance one final time. This will return false because we've hit every thread in every process.
  EXPECT_FALSE(iter.Advance());

  // The iterator is now invalid. Callers must ensure that their work is finished.
}

TEST_F(ProcessInfoIteratorTest, Interest) {
  // No interest means nothing is captured.
  ProcessInfoIterator iter_no_interest(GetDebugAgent()->GetWeakPtr(), MakeProcesses(),
                                       std::nullopt);
  EXPECT_FALSE(iter_no_interest.CaptureBacktrace());

  // An empty interest also means nothing is captured.
  fuchsia_debugger::ThreadDetailsInterest interest;
  ProcessInfoIterator iter_empty_interest(GetDebugAgent()->GetWeakPtr(), MakeProcesses(), interest);
  EXPECT_FALSE(iter_empty_interest.CaptureBacktrace());

  interest.backtrace(true);
  ProcessInfoIterator iter_backtrace(GetDebugAgent()->GetWeakPtr(), MakeProcesses(), interest);
  EXPECT_TRUE(iter_backtrace.CaptureBacktrace());
}

TEST_F(ProcessInfoIteratorTest, SkipProcessesWithNoThreads) {
  constexpr zx_koid_t kEmptyLeadingKoid = 100;
  constexpr zx_koid_t kPopulated1Koid = 101;
  constexpr zx_koid_t kPopulated1ThreadKoid = 102;
  constexpr zx_koid_t kEmptyMiddle1Koid = 103;
  constexpr zx_koid_t kEmptyMiddle2Koid = 104;
  constexpr zx_koid_t kPopulated2Koid = 105;
  constexpr zx_koid_t kPopulated2ThreadKoid = 106;
  constexpr zx_koid_t kEmptyTrailingKoid = 107;

  std::vector<std::unique_ptr<ProcessHandle>> processes;
  processes.push_back(std::make_unique<MockProcessHandle>(kEmptyLeadingKoid));

  auto populated1 = std::make_unique<MockProcessHandle>(kPopulated1Koid);
  populated1->set_threads({MockThreadHandle(kPopulated1ThreadKoid)});
  processes.push_back(std::move(populated1));

  processes.push_back(std::make_unique<MockProcessHandle>(kEmptyMiddle1Koid));
  processes.push_back(std::make_unique<MockProcessHandle>(kEmptyMiddle2Koid));

  auto populated2 = std::make_unique<MockProcessHandle>(kPopulated2Koid);
  populated2->set_threads({MockThreadHandle(kPopulated2ThreadKoid)});
  processes.push_back(std::move(populated2));

  processes.push_back(std::make_unique<MockProcessHandle>(kEmptyTrailingKoid));

  ProcessInfoIterator iter(GetDebugAgent()->GetWeakPtr(), std::move(processes), std::nullopt);

  EXPECT_TRUE(iter.Advance());
  ASSERT_NE(GetCurrentProcess(iter), nullptr);
  EXPECT_EQ(GetCurrentProcess(iter)->GetKoid(), kPopulated1Koid);
  ASSERT_NE(GetCurrentThread(iter), nullptr);
  EXPECT_EQ(GetCurrentThread(iter)->GetKoid(), kPopulated1ThreadKoid);

  EXPECT_TRUE(iter.Advance());
  ASSERT_NE(GetCurrentProcess(iter), nullptr);
  EXPECT_EQ(GetCurrentProcess(iter)->GetKoid(), kPopulated2Koid);
  ASSERT_NE(GetCurrentThread(iter), nullptr);
  EXPECT_EQ(GetCurrentThread(iter)->GetKoid(), kPopulated2ThreadKoid);

  EXPECT_FALSE(iter.Advance());
  EXPECT_EQ(GetCurrentThread(iter), nullptr);

  // An iterator where every process has zero threads must return false without out-of-bounds
  // access.
  std::vector<std::unique_ptr<ProcessHandle>> all_empty;
  all_empty.push_back(std::make_unique<MockProcessHandle>(200));
  all_empty.push_back(std::make_unique<MockProcessHandle>(201));

  ProcessInfoIterator empty_iter(GetDebugAgent()->GetWeakPtr(), std::move(all_empty), std::nullopt);
  EXPECT_FALSE(empty_iter.Advance());
  EXPECT_EQ(GetCurrentThread(empty_iter), nullptr);
  EXPECT_FALSE(empty_iter.Advance());
}

TEST_F(ProcessInfoIteratorTest, EmptyComponentInfoClearsMoniker) {
  constexpr zx_koid_t kUnmappedJobKoid = 9999;

  std::vector<std::unique_ptr<ProcessHandle>> processes;

  auto first = std::make_unique<MockProcessHandle>(kProcess1Koid);
  first->set_job_koid(kProcess1JobKoid);
  first->set_threads({MockThreadHandle(kProcess1Thread1Koid)});
  processes.push_back(std::move(first));

  auto second = std::make_unique<MockProcessHandle>(kProcess2Koid);
  second->set_job_koid(kUnmappedJobKoid);
  second->set_threads({MockThreadHandle(kProcess2Thread1Koid)});
  processes.push_back(std::move(second));

  ProcessInfoIterator iter(GetDebugAgent()->GetWeakPtr(), std::move(processes), std::nullopt);

  EXPECT_FALSE(GetCurrentMoniker(iter).empty());
  EXPECT_TRUE(iter.Advance());
  EXPECT_EQ(GetCurrentProcess(iter)->GetKoid(), kProcess1Koid);
  EXPECT_FALSE(GetCurrentMoniker(iter).empty());

  EXPECT_TRUE(iter.Advance());
  EXPECT_EQ(GetCurrentProcess(iter)->GetKoid(), kProcess2Koid);
  EXPECT_EQ(GetCurrentMoniker(iter), "");
  EXPECT_FALSE(iter.Advance());
}

}  // namespace

}  // namespace debug_agent
