// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/async/wait.h>
#include <lib/fdf/cpp/dispatcher.h>
#include <lib/fdf/env.h>
#include <lib/fit/defer.h>
#include <lib/sync/cpp/completion.h>
#include <lib/zx/event.h>

#include <zxtest/zxtest.h>

#include "src/devices/bin/driver_runtime/dispatcher.h"
#include "src/devices/bin/driver_runtime/dispatcher_coordinator.h"
#include "src/devices/bin/driver_runtime/test_utils.h"
#include "src/devices/bin/driver_runtime/thread_context.h"

namespace driver_runtime {
extern DispatcherCoordinator& GetDispatcherCoordinator();
}

TEST(DispatcherDeathTest, DestroyAllDispatchersCrashesIfInObserver) {
  test_utils::RunWithLsanDisabled([&] {
    ASSERT_EQ(ZX_OK, driver_runtime::GetDispatcherCoordinator().Start(0));

    uint32_t fake_driver = 0;
    thread_context::PushDriver(&fake_driver);
    auto pop_driver = fit::defer([]() { thread_context::PopDriver(); });

    libsync::Completion entered_observer;
    libsync::Completion complete_observer;

    // This dispatcher will block in its shutdown observer callback.
    auto dispatcher = fdf::SynchronizedDispatcher::Create(
        {}, "",
        [&](fdf_dispatcher_t* dispatcher) {
          entered_observer.Signal();
          complete_observer.Wait();
        },
        "");
    ASSERT_OK(dispatcher.status_value());

    // This will start the shutdown, but the runtime thread will be blocked
    // on the shutdown observer callback.
    dispatcher->ShutdownAsync();
    // Check the observer is called.
    entered_observer.Wait();

    // This should crash as we are still running the dispatcher shutdown observer callback.
    ASSERT_DEATH([&] { fdf_env_destroy_all_dispatchers(); });

    complete_observer.Signal();
    // The crash means we cannot properly destruct the dispatcher.
    dispatcher->release();
  });
}

TEST(DispatcherDeathTest, UnregisterResumeRequesterReentrantlyCrashes) {
  test_utils::RunWithLsanDisabled([&] {
    ASSERT_EQ(ZX_OK, driver_runtime::GetDispatcherCoordinator().Start(0));

    static uint32_t kFakeDriver = 0;
    thread_context::PushDriver(&kFakeDriver);
    auto pop_driver = fit::defer([] { thread_context::PopDriver(); });

    auto dispatcher = fdf::SynchronizedDispatcher::Create(
        fdf::SynchronizedDispatcher::Options::kAllowSyncCalls, "", [](fdf_dispatcher_t*) {}, "");
    ASSERT_OK(dispatcher.status_value());

    zx::event event;
    ASSERT_OK(zx::event::create(0, &event));
    ASSERT_OK(
        fdf_dispatcher_register_wake_vector(dispatcher->get(), event.get(), ZX_USER_SIGNAL_0));

    // Heap-allocate the wait so leaking the suspended dispatcher after ASSERT_DEATH leaves no
    // dangling stack pointers.
    auto* wait = new async_wait_t{};
    wait->state = ASYNC_STATE_INIT;
    wait->object = event.get();
    wait->trigger = ZX_USER_SIGNAL_0;
    wait->handler = [](async_dispatcher_t*, async_wait_t*, zx_status_t, const zx_packet_signal_t*) {
    };
    ASSERT_OK(async_begin_wait(dispatcher->async_dispatcher(), wait));

    // Install a probe requester so we can deterministically wait until the wake wait enters
    // wake_queue_ before invoking the reentrant requester under ASSERT_DEATH.
    struct ProbeRequester : public fdf_env_resume_requester_t {
      libsync::Completion wake_queued;
    };
    ProbeRequester probe_requester{};
    probe_requester.handler = [](fdf_env_resume_requester_t* r) -> zx_status_t {
      static_cast<ProbeRequester*>(r)->wake_queued.Signal();
      return ZX_OK;
    };
    fdf_env_register_resume_requester(&kFakeDriver, &probe_requester);

    // Suspend while idle so completer finishes cleanly before ASSERT_DEATH.
    struct SuspendCompleter : public fdf_env_suspend_completer_t {
      libsync::Completion completed;
    };
    SuspendCompleter completer{};
    completer.handler = [](fdf_env_suspend_completer_t* c) {
      static_cast<SuspendCompleter*>(c)->completed.Signal();
    };
    fdf_env_driver_suspend(&kFakeDriver, &completer);
    ASSERT_OK(completer.completed.Wait(zx::time::infinite()));

    // Trigger the wake vector while suspended and wait until it is queued on wake_queue_.
    ASSERT_OK(event.signal(0, ZX_USER_SIGNAL_0));
    ASSERT_OK(probe_requester.wake_queued.Wait(zx::time::infinite()));

    struct ReentrantRequester : public fdf_env_resume_requester_t {
      const void* driver;
    };
    ReentrantRequester requester{};
    requester.driver = &kFakeDriver;
    requester.handler = [](fdf_env_resume_requester_t* r) -> zx_status_t {
      auto* self = static_cast<ReentrantRequester*>(r);
      fdf_env_register_resume_requester(self->driver, nullptr);
      return ZX_OK;
    };

    ASSERT_DEATH([&] { fdf_env_register_resume_requester(&kFakeDriver, &requester); });

    // The reentrancy assert traps before InvokeResumeRequester decrements
    // in_flight_resume_requests_, so the dispatcher can never become idle to complete shutdown.
    dispatcher->release();
  });
}

TEST(DispatcherDeathTest, ResumeReentrantlyFromSuspendCompleterCrashes) {
  test_utils::RunWithLsanDisabled([&] {
    ASSERT_EQ(ZX_OK, driver_runtime::GetDispatcherCoordinator().Start(0));

    static uint32_t kFakeDriver = 0;
    thread_context::PushDriver(&kFakeDriver);
    auto pop_driver = fit::defer([] { thread_context::PopDriver(); });

    auto dispatcher = fdf::SynchronizedDispatcher::Create(
        fdf::SynchronizedDispatcher::Options::kAllowSyncCalls, "", [](fdf_dispatcher_t*) {}, "");
    ASSERT_OK(dispatcher.status_value());

    struct ReentrantCompleter : public fdf_env_suspend_completer_t {
      const void* driver;
    };
    ReentrantCompleter completer{};
    completer.driver = &kFakeDriver;
    completer.handler = [](fdf_env_suspend_completer_t* c) {
      fdf_env_driver_resume(static_cast<ReentrantCompleter*>(c)->driver);
    };

    ASSERT_DEATH([&] { fdf_env_driver_suspend(&kFakeDriver, &completer); });

    dispatcher->release();
  });
}

TEST(DispatcherDeathTest, ResumeReentrantlyFromResumeRequesterCrashes) {
  test_utils::RunWithLsanDisabled([&] {
    ASSERT_EQ(ZX_OK, driver_runtime::GetDispatcherCoordinator().Start(0));

    static uint32_t kFakeDriver = 0;
    thread_context::PushDriver(&kFakeDriver);
    auto pop_driver = fit::defer([] { thread_context::PopDriver(); });

    auto dispatcher = fdf::SynchronizedDispatcher::Create(
        fdf::SynchronizedDispatcher::Options::kAllowSyncCalls, "", [](fdf_dispatcher_t*) {}, "");
    ASSERT_OK(dispatcher.status_value());

    zx::event event;
    ASSERT_OK(zx::event::create(0, &event));
    ASSERT_OK(
        fdf_dispatcher_register_wake_vector(dispatcher->get(), event.get(), ZX_USER_SIGNAL_0));

    auto* wait = new async_wait_t{};
    wait->state = ASYNC_STATE_INIT;
    wait->object = event.get();
    wait->trigger = ZX_USER_SIGNAL_0;
    wait->handler = [](async_dispatcher_t*, async_wait_t*, zx_status_t, const zx_packet_signal_t*) {
    };
    ASSERT_OK(async_begin_wait(dispatcher->async_dispatcher(), wait));

    struct ProbeRequester : public fdf_env_resume_requester_t {
      libsync::Completion wake_queued;
    };
    ProbeRequester probe_requester{};
    probe_requester.handler = [](fdf_env_resume_requester_t* r) -> zx_status_t {
      static_cast<ProbeRequester*>(r)->wake_queued.Signal();
      return ZX_OK;
    };
    fdf_env_register_resume_requester(&kFakeDriver, &probe_requester);

    struct SuspendCompleter : public fdf_env_suspend_completer_t {
      libsync::Completion completed;
    };
    SuspendCompleter completer{};
    completer.handler = [](fdf_env_suspend_completer_t* c) {
      static_cast<SuspendCompleter*>(c)->completed.Signal();
    };
    fdf_env_driver_suspend(&kFakeDriver, &completer);
    ASSERT_OK(completer.completed.Wait(zx::time::infinite()));

    ASSERT_OK(event.signal(0, ZX_USER_SIGNAL_0));
    ASSERT_OK(probe_requester.wake_queued.Wait(zx::time::infinite()));

    struct ReentrantRequester : public fdf_env_resume_requester_t {
      const void* driver;
    };
    ReentrantRequester requester{};
    requester.driver = &kFakeDriver;
    requester.handler = [](fdf_env_resume_requester_t* r) -> zx_status_t {
      fdf_env_driver_resume(static_cast<ReentrantRequester*>(r)->driver);
      return ZX_OK;
    };

    ASSERT_DEATH([&] { fdf_env_register_resume_requester(&kFakeDriver, &requester); });

    // The reentrancy assert traps before InvokeResumeRequester decrements
    // in_flight_resume_requests_, so the dispatcher can never become idle to complete shutdown.
    dispatcher->release();
  });
}
