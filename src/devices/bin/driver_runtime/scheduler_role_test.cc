// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/async/cpp/irq.h>
#include <lib/async/cpp/task.h>
#include <lib/async/cpp/wait.h>
#include <lib/driver/testing/cpp/driver_runtime.h>
#include <lib/fdf/cpp/dispatcher.h>
#include <lib/fdf/cpp/env.h>
#include <lib/sync/cpp/completion.h>
#include <lib/zx/interrupt.h>
#include <lib/zx/thread.h>

#include <set>

#include "src/devices/bin/driver_runtime/dispatcher.h"
#include "src/devices/bin/driver_runtime/dispatcher_coordinator.h"
#include "src/devices/bin/driver_runtime/runtime_test_case.h"
#include "src/devices/bin/driver_runtime/thread_context.h"

namespace {

zx_koid_t GetCurrentThreadKoid() {
  zx_info_handle_basic_t info;
  ZX_ASSERT(zx::thread::self()->get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr,
                                         nullptr) == ZX_OK);
  return info.koid;
}

}  // namespace

class DispatcherLoopTest : public RuntimeTestCase {
 public:
  void SetUp() override;
  void TearDown() override;

  void InitTestDispatcher(std::string_view scheduler_role,
                          fdf::SynchronizedDispatcher::Options options = {});

  driver_runtime::Dispatcher* runtime_dispatcher() { return dispatcher_.get()->GetDispatcher(); }

 protected:
  fdf_testing::internal::DriverRuntimeEnv runtime_env;

  fdf::SynchronizedDispatcher dispatcher_;
  libsync::Completion shutdown_completion_;
};

void DispatcherLoopTest::SetUp() {
  // Make sure each test starts with exactly one thread.
  driver_runtime::GetDispatcherCoordinator().Reset();
  ASSERT_EQ(ZX_OK, driver_runtime::GetDispatcherCoordinator().Start(0));
}

void DispatcherLoopTest::TearDown() {
  if (dispatcher_.get() != nullptr) {
    dispatcher_.ShutdownAsync();
    shutdown_completion_.Wait();
  }
}

void DispatcherLoopTest::InitTestDispatcher(std::string_view scheduler_role,
                                            fdf::SynchronizedDispatcher::Options options) {
  ZX_ASSERT(dispatcher_.get() == nullptr);

  auto fake_driver = CreateFakeDriver();
  auto shutdown_handler = [&](fdf_dispatcher_t* dispatcher) { shutdown_completion_.Signal(); };
  auto dispatcher = fdf_env::DispatcherBuilder::CreateSynchronizedWithOwner(
      fake_driver, options, "dispatcher", shutdown_handler, scheduler_role);
  ASSERT_FALSE(dispatcher.is_error());
  dispatcher_ = *std::move(dispatcher);
}

TEST_F(DispatcherLoopTest, NoSchedulerRole) {
  constexpr std::string_view kSchedulerRole = "";
  ASSERT_NO_FATAL_FAILURE(InitTestDispatcher(kSchedulerRole));

  libsync::Completion task_completion;
  ASSERT_OK(async::PostTask(dispatcher_.async_dispatcher(), [&] {
    auto role_profile_status = thread_context::GetRoleProfileStatus();
    ASSERT_FALSE(role_profile_status.has_value());

    task_completion.Signal();
  }));
  task_completion.Wait();
}

TEST_F(DispatcherLoopTest, WithSchedulerRole) {
  constexpr std::string_view kSchedulerRole = "fuchsia.default";
  ASSERT_NO_FATAL_FAILURE(InitTestDispatcher(kSchedulerRole));

  libsync::Completion task_completion;
  ASSERT_OK(async::PostTask(dispatcher_.async_dispatcher(), [&] {
    auto role_profile_status = thread_context::GetRoleProfileStatus();
    ASSERT_TRUE(role_profile_status.has_value());
    ASSERT_OK(role_profile_status.value());

    task_completion.Signal();
  }));
  task_completion.Wait();
}

TEST_F(DispatcherLoopTest, BadSchedulerRole) {
  constexpr std::string_view kSchedulerRole = "fuchsia.test-role:not-found";
  ASSERT_NO_FATAL_FAILURE(InitTestDispatcher(kSchedulerRole));

  libsync::Completion task_completion;
  ASSERT_OK(async::PostTask(dispatcher_.async_dispatcher(), [&] {
    auto role_profile_status = thread_context::GetRoleProfileStatus();
    ASSERT_TRUE(role_profile_status.has_value());
    ASSERT_NE(ZX_OK, *role_profile_status);

    task_completion.Signal();
  }));
  task_completion.Wait();
}

TEST_F(DispatcherLoopTest, AllowSyncCalls) {
  constexpr std::string_view kSchedulerRole = "fuchsia.default";
  ASSERT_NO_FATAL_FAILURE(
      InitTestDispatcher(kSchedulerRole, fdf::SynchronizedDispatcher::Options::kAllowSyncCalls));

  libsync::Completion task_completion;
  ASSERT_OK(async::PostTask(dispatcher_.async_dispatcher(), [&] {
    auto role_profile_status = thread_context::GetRoleProfileStatus();
    ASSERT_TRUE(role_profile_status.has_value());
    ASSERT_OK(role_profile_status.value());

    auto dispatcher_loop = runtime_dispatcher()->dispatcher_loop();

    // Each managed dispatcher has its own dedicated thread, with the scheduler role applied.
    ASSERT_FALSE(dispatcher_loop->is_unmanaged());
    ASSERT_EQ(dispatcher_loop->scheduler_role(), kSchedulerRole);
    ASSERT_EQ(dispatcher_loop->num_threads(), 1u);

    task_completion.Signal();
  }));
  task_completion.Wait();
}

TEST_F(DispatcherLoopTest, Shutdown) {
  constexpr std::string_view kSchedulerRole = "fuchsia.default";

  auto fake_driver = CreateFakeDriver();
  libsync::Completion shutdown_completion;
  auto shutdown_handler = [&](fdf_dispatcher_t* dispatcher) {
    auto role_profile_status = thread_context::GetRoleProfileStatus();
    ASSERT_TRUE(role_profile_status.has_value());
    ASSERT_OK(role_profile_status.value());

    shutdown_completion.Signal();
  };
  auto dispatcher = fdf_env::DispatcherBuilder::CreateSynchronizedWithOwner(
      fake_driver, {}, "dispatcher", shutdown_handler, kSchedulerRole);
  ASSERT_FALSE(dispatcher.is_error());

  dispatcher->ShutdownAsync();
  shutdown_completion.Wait();
}

class MultipleDispatcherLoopsTest : public RuntimeTestCase {
 public:
  void TearDown() override;

  zx::result<fdf::Unowned<fdf::SynchronizedDispatcher>> CreateTestDispatcher(
      std::string_view scheduler_role, fdf::SynchronizedDispatcher::Options options);

  driver_runtime::DispatcherLoop* GetDispatcherLoop(
      fdf::Unowned<fdf::SynchronizedDispatcher>& dispatcher) {
    return dispatcher->get()->GetDispatcher()->dispatcher_loop();
  }

 protected:
  std::vector<fdf::SynchronizedDispatcher> dispatchers_;
  libsync::Completion shutdown_completion_;

  fbl::Mutex lock_;
  uint32_t num_dispatchers_shutdown_ __TA_GUARDED(&lock_) = 0;
};

void MultipleDispatcherLoopsTest::TearDown() {
  for (auto& dispatcher : dispatchers_) {
    dispatcher.ShutdownAsync();
  }
  if (!dispatchers_.empty()) {
    shutdown_completion_.Wait();
  }
}

zx::result<fdf::Unowned<fdf::SynchronizedDispatcher>>
MultipleDispatcherLoopsTest::CreateTestDispatcher(std::string_view scheduler_role,
                                                  fdf::SynchronizedDispatcher::Options options) {
  auto fake_driver = CreateFakeDriver();
  auto shutdown_handler = [&](fdf_dispatcher_t* dispatcher) {
    bool signal = false;
    {
      fbl::AutoLock lock(&lock_);
      num_dispatchers_shutdown_++;
      if (num_dispatchers_shutdown_ == dispatchers_.size()) {
        signal = true;
      }
    }
    if (signal) {
      shutdown_completion_.Signal();
    }
  };

  auto dispatcher = fdf_env::DispatcherBuilder::CreateSynchronizedWithOwner(
      fake_driver, options, "dispatcher", shutdown_handler, scheduler_role);
  if (dispatcher.is_error()) {
  }

  fdf::Unowned<fdf::SynchronizedDispatcher> unowned = dispatcher->borrow();
  dispatchers_.push_back(*std::move(dispatcher));
  return zx::ok(unowned);
}

TEST_F(MultipleDispatcherLoopsTest, ManyDispatchers) {
  constexpr std::string_view kSchedulerRole = "fuchsia.default";
  constexpr std::string_view kBadSchedulerRole = "fuchsia.test-role:not-found";
  constexpr uint32_t kNumDispatchers = 5;

  std::set<driver_runtime::DispatcherLoop*> dispatcher_loops;
  std::set<zx_koid_t> thread_koids;

  for (uint32_t i = 0; i < kNumDispatchers; i++) {
    auto dispatcher = CreateTestDispatcher(kSchedulerRole, {});
    ASSERT_OK(dispatcher.status_value());

    // Dispatchers sharing a scheduler role do not share threads. Each dispatcher has its
    // own dedicated thread, which has the scheduler role applied.
    auto dispatcher_loop = GetDispatcherLoop(*dispatcher);
    ASSERT_TRUE(dispatcher_loops.insert(dispatcher_loop).second);
    ASSERT_EQ(dispatcher_loop->scheduler_role(), kSchedulerRole);

    libsync::Completion task_completion;
    zx_koid_t task_thread_koid = ZX_KOID_INVALID;
    ASSERT_OK(async::PostTask(dispatcher->async_dispatcher(), [&] {
      auto role_profile_status = thread_context::GetRoleProfileStatus();
      ASSERT_TRUE(role_profile_status.has_value());
      ASSERT_OK(role_profile_status.value());

      task_thread_koid = GetCurrentThreadKoid();
      task_completion.Signal();
    }));
    task_completion.Wait();
    ASSERT_TRUE(thread_koids.insert(task_thread_koid).second);
  }

  {
    auto dispatcher = CreateTestDispatcher(kBadSchedulerRole, {});
    ASSERT_OK(dispatcher.status_value());

    auto dispatcher_loop = GetDispatcherLoop(*dispatcher);
    ASSERT_FALSE(dispatcher_loops.contains(dispatcher_loop));
  }
}

// Tests that every managed dispatcher gets exactly one dedicated thread, regardless of whether it
// allows sync calls.
TEST_F(MultipleDispatcherLoopsTest, NumThreads) {
  constexpr std::string_view kSchedulerRole = "fuchsia.default";

  std::set<driver_runtime::DispatcherLoop*> dispatcher_loops;
  auto check_dispatcher = [&](fdf::SynchronizedDispatcher::Options options) {
    auto dispatcher = CreateTestDispatcher(kSchedulerRole, options);
    ASSERT_OK(dispatcher.status_value());
    auto dispatcher_loop = GetDispatcherLoop(*dispatcher);
    ASSERT_EQ(1u, dispatcher_loop->num_threads());
    ASSERT_TRUE(dispatcher_loops.insert(dispatcher_loop).second);
  };

  ASSERT_NO_FATAL_FAILURE(check_dispatcher({}));
  ASSERT_NO_FATAL_FAILURE(check_dispatcher({}));
  ASSERT_NO_FATAL_FAILURE(check_dispatcher(fdf::SynchronizedDispatcher::Options::kAllowSyncCalls));
  ASSERT_NO_FATAL_FAILURE(check_dispatcher(fdf::SynchronizedDispatcher::Options::kAllowSyncCalls));
  ASSERT_NO_FATAL_FAILURE(check_dispatcher({}));
}

// Tests that the threads of dispatchers with a scheduler role are reported in the thread dump.
TEST_F(MultipleDispatcherLoopsTest, DumpThreads) {
  constexpr std::string_view kSchedulerRole = "fuchsia.default";
  constexpr uint32_t kNumDispatchers = 3;

  for (uint32_t i = 0; i < kNumDispatchers; i++) {
    auto dispatcher = CreateTestDispatcher(kSchedulerRole, {});
    ASSERT_OK(dispatcher.status_value());
  }

  std::vector<driver_runtime::DispatcherLoop::ThreadInfo> threads;
  driver_runtime::DispatcherCoordinator::DumpThreads(&threads);
  std::set<zx_koid_t> koids;
  for (auto& thread : threads) {
    if (thread.scheduler_role == kSchedulerRole) {
      EXPECT_EQ(thread.name, "fdf-dispatcher-thread-dispatcher:fuchsia.default");
      koids.insert(thread.koid);
    }
  }
  EXPECT_EQ(koids.size(), kNumDispatchers);
}
