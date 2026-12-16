// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.kernel/cpp/fidl.h>
#include <inttypes.h>
#include <lib/component/incoming/cpp/protocol.h>
#include <lib/fit/defer.h>
#include <lib/zx/channel.h>
#include <lib/zx/exception.h>
#include <lib/zx/profile.h>
#include <lib/zx/resource.h>
#include <lib/zx/thread.h>
#include <lib/zx/time.h>
#include <threads.h>
#include <zircon/syscalls.h>
#include <zircon/syscalls/exception.h>
#include <zircon/syscalls/object.h>
#include <zircon/syscalls/profile.h>
#include <zircon/threads.h>

#include <atomic>

#include <gtest/gtest.h>

namespace {

constexpr uint32_t kBusyCpu = 1;
constexpr uint64_t kBusyCpuMask = uint64_t{1} << kBusyCpu;
constexpr uint64_t kTestCpuMask = 1;

struct State {
  std::atomic<bool> spinner_go{false};
  // The waiter blocks on this until the test starts it, so that it is not runnable, and so not
  // starved, before then.
  std::atomic<zx_futex_t> waiter_go{0};
  std::atomic<bool> stop{false};
  std::atomic<bool> waiter_ran{false};
  std::atomic<uint64_t> yields{0};
};

// Polls with yield under a deadline profile, like a thread that busy-waits instead of blocking.
// Kept out of line so that it is easy to recognize in a backtrace.
[[gnu::noinline]] void PollWithYield(State* state) {
  while (!state->stop.load()) {
    zx_thread_legacy_yield(0);
    state->yields.fetch_add(1, std::memory_order_relaxed);
  }
}

int SpinnerThread(void* arg) {
  auto* state = static_cast<State*>(arg);
  while (!state->spinner_go.load()) {
    zx::nanosleep(zx::deadline_after(zx::msec(1)));
  }
  PollWithYield(state);
  return 0;
}

int WaiterThread(void* arg) {
  auto* state = static_cast<State*>(arg);
  while (state->waiter_go.load() == 0) {
    zx_futex_wait(reinterpret_cast<const zx_futex_t*>(&state->waiter_go), 0, ZX_HANDLE_INVALID,
                  ZX_TIME_INFINITE);
  }
  state->waiter_ran.store(true);
  return 0;
}

void StartWaiter(State* state) {
  state->waiter_go.store(1);
  zx_futex_wake(reinterpret_cast<const zx_futex_t*>(&state->waiter_go), UINT32_MAX);
}

struct Result {
  // Whether the fair thread got to run within the time limit, and how long it waited.
  bool waiter_ran = false;
  zx::duration waited;
  // Whether the kernel's policy exception was received for the polling thread.
  bool exception_received = false;
  // Whether the polling thread made progress after the fair thread ran.
  bool poller_resumed = false;
  // Set by `RunStarvationOutsideRelief` when every attempt looked like it was cut short by
  // relief left over from an earlier report, so this result says nothing about a new report.
  bool always_cut_short_by_relief = false;
};

// A run in which the fair thread ran sooner than this, with no exception seen, is taken to have
// been cut short by relief from an earlier report. `fair-starvation-threshold-ms` has to be well
// above this for that to be told apart from a real report; the BUILD.gn comment says so.
constexpr zx::duration kTooSoon = zx::msec(100);

// A deadline thread at 100% utilization polls with yield on one CPU while a fair thread waits
// behind it. The fair thread only gets to run if the kernel's fair starvation check steps in.
// It can do that in two ways, depending on the boot options:
//
//   - `kernel.lockup-detector.fair-starvation-exception=true`: the kernel raises a policy
//     exception on the polling thread. This process watches for it but does not handle it. crashsvc
//     prints the thread and resumes it, and the fair thread runs while the polling thread is held.
//     Under `fx test` the test framework sees the exception as well and prints it as "fatal
//     exception" with a backtrace, although the thread is resumed.
//   - `kernel.lockup-detector.fair-starvation-relief-ms=<nonzero>`: the kernel gives fair
//     threads a share of the CPU for a while after its report.
//
// Either is enough for the fair thread to run. This reports which was seen.
void RunStarvation(Result* out) {
  ASSERT_GE(zx_system_get_num_cpus(), 2u);

  auto client = component::Connect<fuchsia_kernel::ProfileResource>();
  ASSERT_TRUE(client.is_ok()) << client.status_string();
  auto result = fidl::SyncClient(std::move(*client))->Get();
  ASSERT_TRUE(result.is_ok()) << result.error_value();
  zx::resource profile_resource = std::move(result->resource());

  zx_profile_info_t spinner_info = {};
  spinner_info.flags = ZX_PROFILE_INFO_FLAG_DEADLINE | ZX_PROFILE_INFO_FLAG_CPU_MASK;
  spinner_info.deadline_params = zx_sched_deadline_params_t{ZX_MSEC(2), ZX_MSEC(2), ZX_MSEC(2)};
  spinner_info.cpu_affinity_mask.mask[0] = kBusyCpuMask;
  zx_profile_info_t waiter_info = {};
  waiter_info.flags = ZX_PROFILE_INFO_FLAG_PRIORITY | ZX_PROFILE_INFO_FLAG_CPU_MASK;
  waiter_info.priority = ZX_PRIORITY_DEFAULT;
  waiter_info.cpu_affinity_mask.mask[0] = kBusyCpuMask;
  zx_profile_info_t test_info = {};
  test_info.flags = ZX_PROFILE_INFO_FLAG_CPU_MASK;
  test_info.cpu_affinity_mask.mask[0] = kTestCpuMask;

  zx::profile spinner_profile, waiter_profile, test_profile;
  ASSERT_EQ(ZX_OK, zx::profile::create(profile_resource, 0u, &spinner_info, &spinner_profile));
  ASSERT_EQ(ZX_OK, zx::profile::create(profile_resource, 0u, &waiter_info, &waiter_profile));
  ASSERT_EQ(ZX_OK, zx::profile::create(profile_resource, 0u, &test_info, &test_profile));
  ASSERT_EQ(ZX_OK, zx::thread::self()->set_profile(test_profile, 0));

  // The threads use `state`, so they are stopped and joined however this function returns. The
  // poller is stopped first: the waiter may not get to run until then.
  State state;
  thrd_t spinner, waiter;
  ASSERT_EQ(thrd_success, thrd_create(&waiter, WaiterThread, &state));
  auto join_waiter = fit::defer([&] {
    StartWaiter(&state);
    EXPECT_EQ(thrd_success, thrd_join(waiter, nullptr));
  });
  ASSERT_EQ(thrd_success, thrd_create(&spinner, SpinnerThread, &state));
  auto join_spinner = fit::defer([&] {
    state.spinner_go.store(true);
    state.stop.store(true);
    EXPECT_EQ(thrd_success, thrd_join(spinner, nullptr));
  });
  zx::unowned_thread spinner_thread{thrd_get_zx_handle(spinner)};
  zx::unowned_thread waiter_thread{thrd_get_zx_handle(waiter)};
  constexpr char kSpinnerName[] = "yield-poller";
  constexpr char kWaiterName[] = "fair-waiter";
  ASSERT_EQ(ZX_OK, spinner_thread->set_property(ZX_PROP_NAME, kSpinnerName, sizeof(kSpinnerName)));
  ASSERT_EQ(ZX_OK, waiter_thread->set_property(ZX_PROP_NAME, kWaiterName, sizeof(kWaiterName)));
  ASSERT_EQ(ZX_OK, spinner_thread->set_profile(spinner_profile, 0));
  ASSERT_EQ(ZX_OK, waiter_thread->set_profile(waiter_profile, 0));

  // Watch the poller's exceptions on its own channel, so that the kernel's report is seen however
  // briefly the thread is held. A thread's channel gets an exception before the process's and
  // job's channels, which is where crashsvc listens. Each exception is noted and then released
  // unhandled, which passes it on unchanged: resuming the thread is still left to crashsvc.
  // (Sampling the thread's state for `ZX_THREAD_STATE_BLOCKED_EXCEPTION` instead misses reports
  // that crashsvc resumes within a sampling interval.)
  zx::channel exceptions;
  ASSERT_EQ(ZX_OK, spinner_thread->create_exception_channel(0, &exceptions));
  // Waits up to `timeout` for an exception on the poller and passes it on.
  auto note_exception = [&](zx::duration timeout) {
    if (exceptions.wait_one(ZX_CHANNEL_READABLE, zx::deadline_after(timeout), nullptr) != ZX_OK) {
      return;
    }
    zx_exception_info_t info = {};
    zx::exception exception;
    ASSERT_EQ(ZX_OK, exceptions.read(0, &info, exception.reset_and_get_address(), sizeof(info), 1,
                                     nullptr, nullptr));
    zx_exception_report_t report = {};
    ASSERT_EQ(ZX_OK, spinner_thread->get_info(ZX_INFO_THREAD_EXCEPTION_REPORT, &report,
                                              sizeof(report), nullptr, nullptr));
    EXPECT_EQ(ZX_EXCP_POLICY_ERROR, info.type);
    EXPECT_EQ(ZX_EXCP_POLICY_CODE_SPIN_DETECTION, report.context.synth_code);
    EXPECT_EQ(kBusyCpu, report.context.synth_data) << "the report should name the busy CPU";
    out->exception_received = true;
    // Dropping `exception` here, not marked handled, sends it on to the next handler.
  };
  auto poller_in_exception = [&]() {
    zx_info_thread_t info = {};
    return spinner_thread->get_info(ZX_INFO_THREAD, &info, sizeof(info), nullptr, nullptr) ==
               ZX_OK &&
           info.state == ZX_THREAD_STATE_BLOCKED_EXCEPTION;
  };

  // Start the poller, give it the CPU, then make the waiter runnable behind it. The waiter is
  // starved from this point.
  state.spinner_go.store(true);
  zx::nanosleep(zx::deadline_after(zx::msec(50)));
  const zx::time start = zx::clock::get_monotonic();
  StartWaiter(&state);

  const zx::time deadline = start + zx::sec(30);
  while (!state.waiter_ran.load() && zx::clock::get_monotonic() < deadline) {
    ASSERT_NO_FATAL_FAILURE(note_exception(zx::msec(1)));
  }
  out->waiter_ran = state.waiter_ran.load();
  out->waited = zx::clock::get_monotonic() - start;
  const uint64_t yields_at_release = state.yields.load();

  // Show that the poller resumed. Keep watching for a while first: the fair thread can run
  // before the exception reaches this thread. The poller may then be held while its handlers
  // unwind and print it, which can take a while on a slow target. Wait for it to leave the
  // exception, then for it to yield again.
  const zx::time watch_until = zx::clock::get_monotonic() + zx::msec(200);
  const zx::time resume_deadline = zx::clock::get_monotonic() + zx::sec(10);
  for (;;) {
    ASSERT_NO_FATAL_FAILURE(note_exception(zx::msec(1)));
    const zx::time now = zx::clock::get_monotonic();
    if (now >= resume_deadline || (!poller_in_exception() && now >= watch_until)) {
      break;
    }
  }
  const uint64_t yields_at_resume = state.yields.load();
  uint64_t yields_after = yields_at_resume;
  while (yields_after == yields_at_resume && zx::clock::get_monotonic() < resume_deadline) {
    // Keep passing exceptions on: a further report would hold the poller until it is read.
    ASSERT_NO_FATAL_FAILURE(note_exception(zx::msec(1)));
    yields_after = state.yields.load();
  }
  out->poller_resumed = yields_after > yields_at_resume;

  // Close the channel before joining, so that an exception that arrives from here on cannot hold
  // the poller.
  exceptions.reset();
  join_spinner.call();
  join_waiter.call();

  printf("fair waiter ran: %d after %" PRId64
         " ms; exception received for the poller: %d; yields when the waiter ran %" PRIu64
         ", when the poller was seen running again %" PRIu64 "\n",
         out->waiter_ran, out->waited.to_msecs(), out->exception_received, yields_at_release,
         yields_after);
}

// Runs `RunStarvation` until a run is not cut short by relief that an earlier report left in
// effect on the busy CPU. The test runner starts each test case in its own process, one straight
// after the other, so a case can begin while the previous case's relief is still running. The
// fair thread then runs at once and nothing is reported, which says nothing about this run.
//
// Such a run is recognized by the fair thread running almost immediately with no exception
// received. Relief only lasts for `kernel.lockup-detector.fair-starvation-relief-ms`, which this
// test cannot read, so it waits and tries again a few times. If every attempt looks like that,
// the last result is returned with `always_cut_short_by_relief` set. That happens when relief
// lasts longer than all the attempts together (about 20 s), and also when the threshold is so
// short that a real report comes within `kTooSoon`.
void RunStarvationOutsideRelief(Result* out) {
  constexpr int kMaxAttempts = 10;
  for (int attempt = 0; attempt < kMaxAttempts; ++attempt) {
    *out = Result{};
    ASSERT_NO_FATAL_FAILURE(RunStarvation(out));
    if (!out->waiter_ran || out->waited >= kTooSoon || out->exception_received) {
      return;
    }
    printf("the fair thread ran after %" PRId64
           " ms with no exception seen: relief from an earlier "
           "report is probably still in effect; waiting and trying again\n",
           out->waited.to_msecs());
    zx::nanosleep(zx::deadline_after(zx::sec(2)));
  }
  out->always_cut_short_by_relief = true;
  printf("every attempt was cut short, probably by relief from an earlier report\n");
}

// Passes when the kernel's fair starvation check lets the fair thread run, by either means, and
// the polling thread carries on afterwards. Needs
// `kernel.lockup-detector.fair-starvation-threshold-ms` and at least one of
// `fair-starvation-exception=true` and `fair-starvation-relief-ms`.
TEST(KernelFairStarvation, FairThreadRuns) {
  Result result;
  ASSERT_NO_FATAL_FAILURE(RunStarvationOutsideRelief(&result));
  EXPECT_TRUE(result.waiter_ran)
      << "the fair thread never ran; is the fair starvation check enabled?";
  EXPECT_TRUE(result.poller_resumed) << "the polling thread did not resume";
}

// Passes when, in addition, the kernel's policy exception was received for the polling thread and
// the thread then resumed: crashsvc handled the exception without ending the process.
// Needs `kernel.lockup-detector.fair-starvation-exception=true`; it fails with relief alone.
TEST(KernelFairStarvation, ExceptionIsRaisedAndResumed) {
  Result result;
  ASSERT_NO_FATAL_FAILURE(RunStarvationOutsideRelief(&result));
  EXPECT_TRUE(result.waiter_ran)
      << "the fair thread never ran; is the fair starvation check enabled?";
  if (result.always_cut_short_by_relief) {
    ADD_FAILURE() << "no run got as far as a new report: in every attempt the fair thread ran "
                     "within "
                  << kTooSoon.to_msecs()
                  << " ms. Either kernel.lockup-detector.fair-starvation-relief-ms is too long "
                     "for this test to wait out, or fair-starvation-threshold-ms is too short.";
  } else {
    EXPECT_TRUE(result.exception_received)
        << "no exception was received for the polling thread; is "
           "kernel.lockup-detector.fair-starvation-exception set?";
  }
  EXPECT_TRUE(result.poller_resumed) << "the polling thread did not resume";
}

}  // namespace
