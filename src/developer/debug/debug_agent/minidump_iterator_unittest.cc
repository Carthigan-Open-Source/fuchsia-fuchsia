// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/debug_agent/minidump_iterator.h"

#include <lib/async/default.h>

#include <algorithm>

#include <gtest/gtest.h>

#include "src/developer/debug/debug_agent/mock_debug_agent_harness.h"
#include "src/developer/debug/debug_agent/mock_process.h"
#include "src/developer/debug/debug_agent/mock_process_handle.h"
#include "src/developer/debug/debug_agent/mock_thread.h"
#include "src/developer/debug/shared/test_with_loop.h"

namespace debug_agent {

class MinidumpIteratorTest : public debug::TestWithLoop {
 public:
  MockDebugAgentHarness* harness() { return &harness_; }
  DebugAgent* GetDebugAgent() { return harness_.debug_agent(); }

  void ExpectSingleMinidump(std::unique_ptr<ProcessHandle> process) {
    std::vector<std::unique_ptr<ProcessHandle>> processes;
    processes.emplace_back(std::move(process));

    auto [client_end, server_end] = *fidl::CreateEndpoints<fuchsia_debugger::MinidumpIterator>();
    fidl::BindServer(
        async_get_default_dispatcher(), std::move(server_end),
        std::make_unique<MinidumpIterator>(GetDebugAgent()->GetWeakPtr(), std::move(processes)));

    fidl::Client<fuchsia_debugger::MinidumpIterator> client(std::move(client_end),
                                                            async_get_default_dispatcher());

    bool first_ok = false;
    bool second_ok = false;
    client->GetNext().Then([&](fidl::Result<fuchsia_debugger::MinidumpIterator::GetNext>& result) {
      ASSERT_TRUE(result.is_ok());
      EXPECT_TRUE(result->minidump().is_valid());
      first_ok = true;

      client->GetNext().Then(
          [&](fidl::Result<fuchsia_debugger::MinidumpIterator::GetNext>& end_result) {
            ASSERT_TRUE(end_result.is_ok());
            EXPECT_TRUE(end_result->minidump().is_valid());
            uint64_t size = 1;
            ASSERT_EQ(end_result->minidump().get_size(&size), ZX_OK);
            EXPECT_EQ(size, 0u);
            second_ok = true;
            loop().QuitNow();
          });
    });

    loop().Run();
    EXPECT_TRUE(first_ok);
    EXPECT_TRUE(second_ok);
  }

  static size_t GetCurrentIndex(const MinidumpIterator& iter) { return iter.index_; }
  static ProcessHandle* GetCurrentProcess(const MinidumpIterator& iter) {
    return iter.current_process_;
  }

 private:
  MockDebugAgentHarness harness_;
};

namespace {

TEST_F(MinidumpIteratorTest, Advance) {
  std::vector<std::unique_ptr<ProcessHandle>> processes;
  processes.emplace_back(std::make_unique<MockProcessHandle>(0x1));
  ProcessHandle* expected_process = processes[0].get();

  MinidumpIterator iter(GetDebugAgent()->GetWeakPtr(), std::move(processes));

  // Initially the index will be zero. |current_process_| will be set by the first call to
  // |Advance|.
  ASSERT_EQ(GetCurrentIndex(iter), 0u);
  ASSERT_EQ(GetCurrentProcess(iter), nullptr);

  ASSERT_TRUE(iter.Advance());

  ASSERT_EQ(GetCurrentIndex(iter), 1u);
  ASSERT_EQ(GetCurrentProcess(iter), expected_process);

  ASSERT_FALSE(iter.Advance());

  // Didn't increment the index, but did reset the pointer to null.
  ASSERT_EQ(GetCurrentIndex(iter), 1u);
  ASSERT_EQ(GetCurrentProcess(iter), nullptr);
}

TEST_F(MinidumpIteratorTest, NoProcesses) {
  MinidumpIterator iter(GetDebugAgent()->GetWeakPtr(), {});

  // Calling code should never call Advance with an empty vector of processes, but if it does, we
  // should behave sanely.
  ASSERT_FALSE(iter.Advance());
}

TEST_F(MinidumpIteratorTest, GetNextUnattachedProcess) {
  constexpr zx_koid_t kUnattachedProcessKoid = 0x1234;
  ASSERT_EQ(GetDebugAgent()->GetDebuggedProcess(kUnattachedProcessKoid), nullptr);

  auto process = std::make_unique<MockProcessHandle>(kUnattachedProcessKoid, "unattached");
  size_t save_minidump_calls = 0;
  process->set_on_save_minidump([&](const std::vector<DebuggedThread*>& threads) {
    ++save_minidump_calls;
    EXPECT_TRUE(threads.empty());
  });

  ExpectSingleMinidump(std::move(process));
  EXPECT_EQ(save_minidump_calls, 1u);
}

TEST_F(MinidumpIteratorTest, GetNextAttachedProcessForwardsThreads) {
  constexpr zx_koid_t kAttachedProcessKoid = 0x5678;
  constexpr zx_koid_t kThread1Koid = 0x5679;
  constexpr zx_koid_t kThread2Koid = 0x567a;

  MockProcess* mock_process = harness()->AddProcess(kAttachedProcessKoid);
  MockThread* thread1 = mock_process->AddThread(kThread1Koid);
  MockThread* thread2 = mock_process->AddThread(kThread2Koid);
  ASSERT_EQ(GetDebugAgent()->GetDebuggedProcess(kAttachedProcessKoid), mock_process);

  size_t save_minidump_calls = 0;
  std::vector<DebuggedThread*> received_threads;
  mock_process->mock_process_handle().set_on_save_minidump(
      [&](const std::vector<DebuggedThread*>& threads) {
        ++save_minidump_calls;
        received_threads = threads;
      });

  ExpectSingleMinidump(mock_process->process_handle().Duplicate());
  EXPECT_EQ(save_minidump_calls, 1u);
  std::ranges::sort(received_threads);
  std::vector<DebuggedThread*> expected_threads = {thread1, thread2};
  std::ranges::sort(expected_threads);
  EXPECT_EQ(received_threads, expected_threads);
}

}  // namespace

}  // namespace debug_agent
