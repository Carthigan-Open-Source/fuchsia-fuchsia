// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/fpromise/bridge.h>
#include <lib/fpromise/promise.h>
#include <lib/synchronous-executor/executor.h>

#include <atomic>
#include <memory>
#include <new>
#include <thread>
#include <utility>

#include <zxtest/zxtest.h>

#if __has_feature(address_sanitizer) || __has_feature(leak_sanitizer) || \
    __has_feature(hwaddress_sanitizer)
#include <sanitizer/lsan_interface.h>
#endif

namespace synchronous_executor {
namespace {

class AutoCleanup {
 public:
  explicit AutoCleanup(int* counter) : counter_(counter) {}
  ~AutoCleanup() { (*counter_)++; }

  AutoCleanup(const AutoCleanup&) = delete;
  AutoCleanup& operator=(const AutoCleanup&) = delete;

 private:
  int* counter_;
};

TEST(SynchronousExecutorTests, OnlyRunRunnableTasks) {
  synchronous_executor executor;
  int run_count = 0;
  fpromise::suspended_task task_handle;

  executor.schedule_task(
      fpromise::make_promise([&run_count, &task_handle](fpromise::context& context) {
        run_count++;
        task_handle = context.suspend_task();
        return fpromise::pending();
      }));

  executor.run_until_idle();
  executor.run_until_idle();
  ASSERT_EQ(run_count, 1);
  task_handle.resume_task();
  executor.run_until_idle();
  ASSERT_EQ(run_count, 2);
}

TEST(SynchronousExecutorTests, SuspendResumeTest) {
  synchronous_executor executor;
  int run_count = 0;
  fpromise::suspended_task task_handle;

  executor.schedule_task(
      fpromise::make_promise([&run_count, &task_handle](fpromise::context& context) {
        run_count++;
        task_handle = context.suspend_task();
        return fpromise::pending();
      }));

  executor.run_until_idle();
  ASSERT_EQ(run_count, 1);
  task_handle.resume_task();
  executor.run_until_idle();
  ASSERT_EQ(run_count, 2);
}

TEST(SynchronousExecutorTests, ExecutorIsReentrantSafe) {
  synchronous_executor executor;
  int run_count = 0;
  bool reentered = false;
  fpromise::suspended_task task_handle;

  executor.schedule_task(
      fpromise::make_promise([&run_count, &executor, &reentered](fpromise::context& context) {
        run_count++;
        bool set_var = false;
        executor.schedule_task(fpromise::make_promise([&set_var]() { set_var = true; }));
        EXPECT_FALSE(set_var);
        executor.run_until_idle();
        reentered = set_var;
        return fpromise::ok();
      }));

  executor.run_until_idle();
  ASSERT_EQ(run_count, 1);
  ASSERT_TRUE(reentered);
}

TEST(SynchronousExecutorTests, ExecutorIsThreadSafe) {
  synchronous_executor executor;
  std::atomic_size_t run_count = 0;
  std::thread thread([&]() {
    for (size_t i = 0; i < 1000; i++) {
      executor.schedule_task(fpromise::make_promise([&run_count](fpromise::context& context) {
        run_count++;
        return fpromise::ok();
      }));
      executor.run_until_idle();
    }
  });

  for (size_t i = 0; i < 1000; i++) {
    executor.schedule_task(fpromise::make_promise([&run_count](fpromise::context& context) {
      run_count++;
      return fpromise::ok();
    }));
    executor.run_until_idle();
  }
  thread.join();

  ASSERT_EQ(run_count.load(), 2000);
}

TEST(SynchronousExecutorTests, AbandonedTasksGetProperlyCleanedUp) {
  synchronous_executor executor;
  int run_count = 0;
  fpromise::suspended_task task_handle;
  int cleanup_count = 0;
  auto cleanup = std::make_unique<AutoCleanup>(&cleanup_count);
  executor.schedule_task(fpromise::make_promise(
      [&run_count, &task_handle, cleaner = std::move(cleanup)](fpromise::context& context) {
        run_count++;
        task_handle = context.suspend_task();
        return fpromise::pending();
      }));

  executor.run_until_idle();
  ASSERT_EQ(cleanup_count, 0);
  ASSERT_EQ(run_count, 1);
  task_handle.reset();
  ASSERT_EQ(run_count, 1);
  ASSERT_EQ(cleanup_count, 1);
}

TEST(SynchronousExecutorTests, DestroyWithSuspendedBridgeConsumerAndCompleter) {
  synchronous_executor executor;
  fpromise::bridge<void, void> bridge;
  fpromise::suspended_task suspended;

  executor.schedule_task(bridge.consumer.promise());
  executor.schedule_task(fpromise::make_promise(
      [&suspended, completer = std::move(bridge.completer)](fpromise::context& context) mutable {
        suspended = context.suspend_task();
        return fpromise::pending();
      }));

  executor.run_until_idle();
}

TEST(SynchronousExecutorTests, SuspendTaskMultipleTimesReusesSingleTicket) {
  int run_count = 0;
  int cleanup_count = 0;
  synchronous_executor executor;
  fpromise::suspended_task first;
  fpromise::suspended_task second;

  executor.schedule_task(fpromise::make_promise(
      [&run_count, &first, &second,
       cleanup = std::make_unique<AutoCleanup>(&cleanup_count)](fpromise::context& context) {
        ++run_count;
        first = context.suspend_task();
        second = context.suspend_task();
        return fpromise::pending();
      }));

  executor.run_until_idle();
  ASSERT_EQ(run_count, 1);
  ASSERT_EQ(cleanup_count, 0);

  // Dropping the second handle must not abandon the task, and resuming via
  // the first handle must wake and re-run it.
  second.reset();
  EXPECT_EQ(cleanup_count, 0);
  first.resume_task();
  executor.run_until_idle();
  ASSERT_EQ(run_count, 2);
  EXPECT_EQ(cleanup_count, 0);

  // Symmetric order: dropping the first handle keeps the task alive until
  // resumed via the second handle.
  first.reset();
  EXPECT_EQ(cleanup_count, 0);
  second.resume_task();
  executor.run_until_idle();
  ASSERT_EQ(run_count, 3);
  EXPECT_EQ(cleanup_count, 0);

  // Dropping both handles abandons and destroys the task cleanly.
  first.reset();
  EXPECT_EQ(cleanup_count, 0);
  second.reset();
  EXPECT_EQ(cleanup_count, 1);
}

TEST(SynchronousExecutorTests, SuspendTaskResumeThenResuspendInSamePollImmediatelyRepolls) {
  synchronous_executor executor;
  int run_count = 0;
  fpromise::suspended_task retained;

  executor.schedule_task(fpromise::make_promise(
      [&run_count, &retained](fpromise::context& context) -> fpromise::result<> {
        ++run_count;
        if (run_count == 1) {
          // Resuming the first handle marks the shared ticket resumed, so a
          // second suspend_task() in the same poll still re-polls immediately.
          fpromise::suspended_task first = context.suspend_task();
          first.resume_task();
          retained = context.suspend_task();
          return fpromise::pending();
        }
        return fpromise::ok();
      }));

  executor.run_until_idle();
  ASSERT_EQ(run_count, 2);
}

TEST(SynchronousExecutorTests, RaceTwoPromisesWakesWhenFirstPromiseCompletes) {
  synchronous_executor executor;
  fpromise::bridge<int, int> first_bridge;
  fpromise::bridge<int, int> second_bridge;
  bool completed = false;
  int observed_value = 0;

  auto first = first_bridge.consumer.promise();
  auto second = second_bridge.consumer.promise();
  executor.schedule_task(
      fpromise::make_promise([first = std::move(first), second = std::move(second)](
                                 fpromise::context& context) mutable -> fpromise::result<int, int> {
        if (auto res = first(context); !res.is_pending()) {
          return res;
        }
        if (auto res = second(context); !res.is_pending()) {
          return res;
        }
        return fpromise::pending();
      }).then([&completed, &observed_value](fpromise::result<int, int>& result) {
        completed = true;
        ASSERT_TRUE(result.is_ok());
        observed_value = result.value();
      }));

  executor.run_until_idle();
  ASSERT_FALSE(completed);

  // Completing the first-polled bridge must wake the task even though the
  // second-polled bridge also called context.suspend_task() in the same poll.
  first_bridge.completer.complete_ok(42);
  executor.run_until_idle();
  ASSERT_TRUE(completed);
  EXPECT_EQ(observed_value, 42);
  EXPECT_TRUE(second_bridge.completer.was_canceled());
}

TEST(SynchronousExecutorTests, RaceTimeoutThenChainedSuspendResumesCleanly) {
  constexpr int kTimedOut = -1;
  int cleanup_count = 0;
  bool cleanup_started = false;
  int observed_race_error = 0;
  bool finished = false;
  int final_error = 0;
  synchronous_executor executor;
  fpromise::bridge<int, int> request_bridge;
  fpromise::bridge<void, int> timeout_bridge;
  fpromise::bridge<void, int> cleanup_bridge;

  auto request = request_bridge.consumer.promise();
  auto timeout = timeout_bridge.consumer.promise();
  executor.schedule_task(
      fpromise::make_promise([request = std::move(request), timeout = std::move(timeout)](
                                 fpromise::context& context) mutable -> fpromise::result<int, int> {
        if (auto res = request(context); !res.is_pending()) {
          return res;
        }
        if (auto res = timeout(context); !res.is_pending()) {
          return fpromise::error(kTimedOut);
        }
        return fpromise::pending();
      })
          .or_else([&cleanup_started, &observed_race_error,
                    cleanup_consumer = std::move(cleanup_bridge.consumer),
                    guard = std::make_unique<AutoCleanup>(&cleanup_count)](
                       const int& err) mutable -> fpromise::promise<int, int> {
            cleanup_started = true;
            observed_race_error = err;
            return cleanup_consumer.promise()
                .then([err, guard = std::move(guard)](fpromise::result<void, int>&)
                          -> fpromise::result<int, int> { return fpromise::error(err); })
                .box();
          })
          .then([&finished, &final_error](fpromise::result<int, int>& result) {
            finished = true;
            if (result.is_error()) {
              final_error = result.error();
            }
          }));

  executor.run_until_idle();
  ASSERT_FALSE(cleanup_started);
  ASSERT_FALSE(finished);
  ASSERT_EQ(cleanup_count, 0);

  // Timeout completes while request still suspends in the same poll; the
  // abandoned request drops its handle and .or_else() synchronously suspends
  // on cleanup_bridge.
  timeout_bridge.completer.complete_ok();
  executor.run_until_idle();
  ASSERT_TRUE(cleanup_started);
  EXPECT_EQ(observed_race_error, kTimedOut);
  EXPECT_FALSE(finished);
  EXPECT_EQ(cleanup_count, 0);
  EXPECT_TRUE(request_bridge.completer.was_canceled());

  // Late completion of the canceled request is a no-op and does not complete or
  // corrupt the downstream cleanup promise.
  request_bridge.completer.complete_ok(7);
  executor.run_until_idle();
  EXPECT_FALSE(finished);
  EXPECT_EQ(cleanup_count, 0);

  cleanup_bridge.completer.complete_ok();
  executor.run_until_idle();
  ASSERT_TRUE(finished);
  EXPECT_EQ(final_error, kTimedOut);
  EXPECT_EQ(cleanup_count, 1);
  // ~synchronous_executor() asserts !scheduler_.has_outstanding_tickets(), so
  // leaked tickets from earlier request polls fail teardown unconditionally.
}

TEST(SynchronousExecutorTests, DestroyWithOutstandingTicketAsserts) {
  auto destroy_with_outstanding_ticket = [] {
#if __has_feature(address_sanitizer) || __has_feature(leak_sanitizer) || \
    __has_feature(hwaddress_sanitizer)
    // Disable LSan for this thread; it is expected to leak on crash because
    // zxtest terminates the crashing thread without unwinding destructors.
    __lsan::ScopedDisabler _;
#endif
    // Store the handle in an un-destroyed union so that if the destructor
    // assert were removed, exiting the lambda does not crash in
    // ~suspended_task() and mask the missing assertion under ASan.
    union UnownedTask {
      UnownedTask() {}
      ~UnownedTask() {}
      fpromise::suspended_task task;
    } dangling;
    {
      synchronous_executor executor;
      executor.schedule_task(fpromise::make_promise([&dangling](fpromise::context& context) {
        new (&dangling.task) fpromise::suspended_task(context.suspend_task());
        return fpromise::pending();
      }));
      executor.run_until_idle();
    }
  };
  ASSERT_DEATH(destroy_with_outstanding_ticket);
}

}  // namespace

}  // namespace synchronous_executor
