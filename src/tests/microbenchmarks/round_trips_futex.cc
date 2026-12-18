// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/syslog/cpp/macros.h>
#include <unistd.h>

#include <atomic>
#include <functional>
#include <string>
#include <thread>

#include <perftest/perftest.h>

#include "test_runner.h"

#if defined(__Fuchsia__)

#include <lib/scheduler/role.h>
#include <lib/zx/thread.h>
#include <zircon/syscalls.h>
#if !defined(EXCLUDE_TESTONLY_SYSCALLS)
#include <zircon/syscalls-next.h>
#endif

#include "assert.h"

#elif defined(__linux__)

#include <sys/syscall.h>

#include <linux/futex.h>

#else
#error "Unsupported operating system"
#endif

namespace {

#if defined(__Fuchsia__)

void FutexWake(volatile int* ptr) { ASSERT_OK(zx_futex_wake(const_cast<int*>(ptr), 1)); }

void FutexWait(volatile int* ptr, int expected_value) {
  zx_status_t status =
      zx_futex_wait(const_cast<int*>(ptr), expected_value, ZX_HANDLE_INVALID, ZX_TIME_INFINITE);
  // zx_futex_wait() returns ZX_ERR_BAD_STATE if *ptr != expected_value, or
  // ZX_OK if woken by a zx_futex_wake() call.
  FX_CHECK(status == ZX_OK || status == ZX_ERR_BAD_STATE);
}

void SetSchedulerRole(const std::string& sched_role_name) {
  if (sched_role_name.empty()) {
    return;
  }
  ASSERT_OK(fuchsia_scheduler::SetRoleForThisThread(sched_role_name));
}

void CallWithSchedulerRole(const std::string& sched_role_name, std::function<void()> func) {
  if (sched_role_name.empty()) {
    func();
  } else {
    std::thread thread([=] {
      SetSchedulerRole(sched_role_name);
      func();
    });
    thread.join();
  }
}

template <class TestClass, typename... Args>
void RegisterTestWithSchedulerRole(const char* test_name, const std::string& sched_role_name,
                                   Args... args) {
  perftest::RegisterTest(test_name, [=](perftest::RepeatState* state) {
    CallWithSchedulerRole(sched_role_name, [=] {
      TestClass test(args...);

      // Warm up the test to synchronize with any test helper startup.
      test.Run();

      while (state->KeepRunning()) {
        test.Run();
      }
    });
    return true;
  });
}

#elif defined(__linux__)

void FutexWake(volatile int* ptr) {
  long woken_count =
      syscall(__NR_futex, ptr, FUTEX_WAKE | FUTEX_PRIVATE_FLAG, 1, nullptr, nullptr, 0);
  FX_CHECK(woken_count >= 0);
}

void FutexWait(volatile int* ptr, int expected_value) {
  long result = syscall(__NR_futex, ptr, FUTEX_WAIT | FUTEX_PRIVATE_FLAG, expected_value, nullptr,
                        nullptr, 0);
  // FUTEX_WAIT returns the error EAGAIN if *ptr != expected_value, or 0
  // (success) if woken by a FUTEX_WAKE call.
  FX_CHECK(result == 0 || (result < 0 && errno == EAGAIN));
}

#else
#error "Unsupported operating system"
#endif

// Test the round trip time for waking up threads using futexes.
//
// Note that Zircon does not support cross-process futexes, only
// within-process futexes, so there is no multi-process version of this
// test case.
class FutexTest {
 public:
  explicit FutexTest(std::string child_role_name = "")
      : child_role_name_(std::move(child_role_name)) {
    thread_ = std::thread([this]() { ThreadFunc(); });
  }

  ~FutexTest() {
    Wake(&futex1_, 2);  // Tell the thread to shut down.
    thread_.join();
  }

  void Run() {
    Wake(&futex1_, 1);
    FX_CHECK(!Wait(&futex2_));
  }

 private:
  void ThreadFunc() {
#if defined(__Fuchsia__)
    SetSchedulerRole(child_role_name_);
#endif
    for (;;) {
      if (Wait(&futex1_))
        break;
      Wake(&futex2_, 1);
    }
  }

  void Wake(volatile int* ptr, int wake_value) {
    *ptr = wake_value;
    FutexWake(ptr);
  }

  bool Wait(volatile int* ptr) {
    for (;;) {
      int val = *ptr;
      if (val != 0) {
        // We were signaled.  Reset the state to unsignaled.
        *ptr = 0;
        // Return whether we got a request to shut down.
        return val == 2;
      }
      FutexWait(ptr, val);
    }
  }

  std::string child_role_name_;
  std::thread thread_;
  volatile int futex1_ = 0;  // Signals from client to server.
  volatile int futex2_ = 0;  // Signals from server to client.
};

#if defined(__Fuchsia__) && !defined(EXCLUDE_TESTONLY_SYSCALLS)

// Test the round trip time for waking and waiting on two futexes in a single
// syscall using zx_futex_swap().
class FutexSwapTest {
 public:
  explicit FutexSwapTest(std::string child_role_name = "", bool with_owner = false)
      : child_role_name_(std::move(child_role_name)), with_owner_(with_owner) {
    thread_ = std::thread([this]() { ThreadFunc(); });
    while (!ready_.load(std::memory_order_acquire)) {
      zx::nanosleep(zx::deadline_after(zx::usec(10)));
    }
  }

  ~FutexSwapTest() {
    futex1_.store(2, std::memory_order_release);
    ASSERT_OK(zx_futex_wake(reinterpret_cast<const zx_futex_t*>(&futex1_), 1));
    thread_.join();
  }

  void Run() {
    const zx_handle_t owner = with_owner_ ? server_handle_.get() : ZX_HANDLE_INVALID;
    futex1_.store(1, std::memory_order_release);
    zx_status_t st =
        zx_futex_swap(reinterpret_cast<const zx_futex_t*>(&futex1_),
                      reinterpret_cast<const zx_futex_t*>(&futex2_), 0, owner, ZX_TIME_INFINITE);
    FX_CHECK(st == ZX_OK || st == ZX_ERR_BAD_STATE);
    while (futex2_.load(std::memory_order_acquire) == 0) {
      st = zx_futex_wait(reinterpret_cast<const zx_futex_t*>(&futex2_), 0, ZX_HANDLE_INVALID,
                         ZX_TIME_INFINITE);
      FX_CHECK(st == ZX_OK || st == ZX_ERR_BAD_STATE);
    }
    futex2_.store(0, std::memory_order_relaxed);
  }

 private:
  void ThreadFunc() {
    SetSchedulerRole(child_role_name_);
    if (with_owner_) {
      ASSERT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &server_handle_));
    }
    ready_.store(true, std::memory_order_release);

    for (;;) {
      int32_t val = futex1_.load(std::memory_order_acquire);
      while (val == 0) {
        zx_status_t st = zx_futex_wait(reinterpret_cast<const zx_futex_t*>(&futex1_), 0,
                                       ZX_HANDLE_INVALID, ZX_TIME_INFINITE);
        FX_CHECK(st == ZX_OK || st == ZX_ERR_BAD_STATE);
        val = futex1_.load(std::memory_order_acquire);
      }
      if (val == 2) {
        break;
      }
      futex1_.store(0, std::memory_order_relaxed);
      futex2_.store(1, std::memory_order_release);
      zx_status_t st = zx_futex_swap(reinterpret_cast<const zx_futex_t*>(&futex2_),
                                     reinterpret_cast<const zx_futex_t*>(&futex1_), 0,
                                     ZX_HANDLE_INVALID, ZX_TIME_INFINITE);
      FX_CHECK(st == ZX_OK || st == ZX_ERR_BAD_STATE);
    }
  }

  std::string child_role_name_;
  bool with_owner_ = false;
  zx::thread server_handle_;
  std::atomic<bool> ready_{false};
  std::thread thread_;
  std::atomic<int32_t> futex1_{0};  // Signals from client to server.
  std::atomic<int32_t> futex2_{0};  // Signals from server to client.
};

#endif  // defined(__Fuchsia__)

void RegisterTests() {
  fbenchmark::RegisterTest<FutexTest>("RoundTrip_Futex_SingleProcess");

#if defined(__Fuchsia__)
#if BOARD_IS_VIM3
  constexpr const char* kCpuA = "fuchsia.microbenchmarks.pin_to_cpu_2";
  constexpr const char* kCpuB = "fuchsia.microbenchmarks.pin_to_cpu_3";
#else
  constexpr const char* kCpuA = "fuchsia.microbenchmarks.pin_to_cpu_0";
  constexpr const char* kCpuB = "fuchsia.microbenchmarks.pin_to_cpu_1";
#endif

  RegisterTestWithSchedulerRole<FutexTest>("RoundTrip_Futex_SingleProcess_SameCpu", kCpuA,
                                           std::string(kCpuA));
  RegisterTestWithSchedulerRole<FutexTest>("RoundTrip_Futex_SingleProcess_DiffCpu", kCpuA,
                                           std::string(kCpuB));

#if !defined(EXCLUDE_TESTONLY_SYSCALLS)
  fbenchmark::RegisterTest<FutexSwapTest>("RoundTrip_FutexSwap_SingleProcess", std::string(""),
                                          /*with_owner=*/false);
  RegisterTestWithSchedulerRole<FutexSwapTest>("RoundTrip_FutexSwap_SingleProcess_SameCpu", kCpuA,
                                               std::string(kCpuA), /*with_owner=*/false);
  RegisterTestWithSchedulerRole<FutexSwapTest>("RoundTrip_FutexSwap_SingleProcess_DiffCpu", kCpuA,
                                               std::string(kCpuB), /*with_owner=*/false);

  fbenchmark::RegisterTest<FutexSwapTest>("RoundTrip_FutexSwapOwner_SingleProcess", std::string(""),
                                          /*with_owner=*/true);
  RegisterTestWithSchedulerRole<FutexSwapTest>("RoundTrip_FutexSwapOwner_SingleProcess_SameCpu",
                                               kCpuA, std::string(kCpuA), /*with_owner=*/true);
  RegisterTestWithSchedulerRole<FutexSwapTest>("RoundTrip_FutexSwapOwner_SingleProcess_Deadline",
                                               "fuchsia.microbenchmarks.deadline", std::string(""),
                                               /*with_owner=*/true);
#endif  // !defined(EXCLUDE_TESTONLY_SYSCALLS)
#endif  // defined(__Fuchsia__)
}
PERFTEST_CTOR(RegisterTests)

}  // namespace
