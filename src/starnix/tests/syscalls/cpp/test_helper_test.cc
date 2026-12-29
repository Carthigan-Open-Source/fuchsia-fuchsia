// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/starnix/tests/syscalls/cpp/test_helper.h"

#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <lib/fit/defer.h>
#include <signal.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/ptrace.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <sys/xattr.h>
#include <time.h>
#include <unistd.h>

#include <atomic>
#include <chrono>
#include <cstring>
#include <optional>
#include <sstream>
#include <thread>
#include <tuple>
#include <utility>

#include <gmock/gmock.h>
#include <gtest/gtest-spi.h>
#include <gtest/gtest.h>
#include <linux/capability.h>
#include <linux/posix_acl_xattr.h>

#include "src/lib/files/file.h"
#include "src/starnix/tests/syscalls/cpp/capabilities_helper.h"
#include "src/starnix/tests/syscalls/cpp/posix_acl_helper.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"

namespace {

TEST(TestHelperTest, DetectFailingChildren) {
  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([] { FAIL() << "Expected failure"; });

  EXPECT_FALSE(helper.WaitForChildren());
}

TEST(TestHelperTest, DetectSkippedForkedChildren) {
  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([] { GTEST_SKIP() << "Unexpected child skip"; });

  EXPECT_FALSE(helper.WaitForChildren());
}

TEST(TestHelperTest, DetectSkippedClonedChildren) {
  test_helper::CloneHelper helper;

  int child_pid = helper.runInClonedChild(SIGCHLD, [] { GTEST_SKIP() << "Unexpected child skip"; });
  ASSERT_GT(child_pid, 0);

  int status = 0;
  ASSERT_THAT(HANDLE_EINTR(waitpid(child_pid, &status, 0)), SyscallSucceedsWithValue(child_pid));
  ASSERT_TRUE(WIFEXITED(status));
  EXPECT_NE(WEXITSTATUS(status), 0);
}

TEST(ScopedTestDirTest, DoesntLeakFileDescriptors) {
  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([] {
    struct rlimit limit;
    ASSERT_EQ(getrlimit(RLIMIT_NOFILE, &limit), 0) << "getrlimit: " << std::strerror(errno);
    auto cleanup = fit::defer([limit]() {
      EXPECT_EQ(setrlimit(RLIMIT_NOFILE, &limit), 0) << "setrlimit: " << std::strerror(errno);
    });

    struct rlimit new_limit = {.rlim_cur = 100, .rlim_max = limit.rlim_max};
    ASSERT_EQ(setrlimit(RLIMIT_NOFILE, &new_limit), 0) << "setrlimit: " << std::strerror(errno);

    for (size_t i = 0; i <= new_limit.rlim_cur; i++) {
      test_helper::ScopedTempDir scoped_dir;
      fbl::unique_fd mem_fd(test_helper::MemFdCreate("try_create", O_WRONLY));
      EXPECT_TRUE(mem_fd.is_valid()) << "memfd_create: " << std::strerror(errno);
    }
  });

  EXPECT_TRUE(helper.WaitForChildren());
}

TEST(EventFdSemTest, WaitFromThread) {
  test_helper::EventFdSem sem(0);
  std::thread t1([&sem]() { SAFE_SYSCALL(sem.Wait()); });

  SAFE_SYSCALL(sem.Notify(1));
  t1.join();
}

TEST(EventFdSemTest, WaitFromFork) {
  test_helper::EventFdSem sem(0);
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&sem]() { SAFE_SYSCALL(sem.Wait()); });

  SAFE_SYSCALL(sem.Notify(1));
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST(EventFdSemTest, CheckWaitThreaded) {
  test_helper::EventFdSem sem(0);
  std::atomic<bool> flag = false;

  std::thread t1([&sem, &flag]() {
    SAFE_SYSCALL(sem.Wait());
    flag = true;
  });

  EXPECT_EQ(flag, false);
  SAFE_SYSCALL(sem.Notify(1));
  t1.join();
  EXPECT_EQ(flag, true);
}

TEST(EventFdSemTest, NotifyFromThread) {
  test_helper::EventFdSem sem(0);
  std::thread t1([&sem]() { SAFE_SYSCALL(sem.Notify(1)); });

  t1.join();
  SAFE_SYSCALL(sem.Wait());
}

TEST(EventFdSemTest, NotifyFromFork) {
  test_helper::EventFdSem sem(0);
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&sem]() { SAFE_SYSCALL(sem.Notify(1)); });

  EXPECT_TRUE(helper.WaitForChildren());
  SAFE_SYSCALL(sem.Wait());
}

TEST(TestHelperTest, WaitForChildrenWithResults) {
  test_helper::ForkHelper helper;

  pid_t failing_child = helper.RunInForkedProcess([] { exit(1); });
  pid_t succeeding_child = helper.RunInForkedProcess([] { exit(0); });

  helper.ExpectExitValue(0);
  auto results = helper.WaitForChildrenWithResults();

  ASSERT_EQ(results.size(), 2u);

  bool found_failing = false;
  bool found_succeeding = false;
  for (const auto& result : results) {
    if (result.subprocess_id == failing_child) {
      EXPECT_FALSE(result.determined_result);
      EXPECT_EQ(result.subprocess_exit_status, 1);
      found_failing = true;
    } else if (result.subprocess_id == succeeding_child) {
      EXPECT_TRUE(result.determined_result);
      EXPECT_EQ(result.subprocess_exit_status, 0);
      found_succeeding = true;
    }
  }
  EXPECT_TRUE(found_failing);
  EXPECT_TRUE(found_succeeding);
}

TEST(TestHelperTest, WaitForChild) {
  test_helper::ForkHelper helper;

  pid_t failing_child = helper.RunInForkedProcess([] { exit(1); });
  pid_t succeeding_child = helper.RunInForkedProcess([] { exit(0); });
  pid_t custom_exit_child = helper.RunInForkedProcess([] { exit(42); });
  pid_t signaled_child = helper.RunInForkedProcess([] { raise(SIGUSR1); });

  helper.ExpectExitValue(0);
  auto failing_result = helper.WaitForChild(failing_child);
  EXPECT_FALSE(failing_result.determined_result);
  EXPECT_EQ(failing_result.subprocess_exit_status, 1);

  auto succeeding_result = helper.WaitForChild(succeeding_child);
  EXPECT_TRUE(succeeding_result.determined_result);
  EXPECT_EQ(succeeding_result.subprocess_exit_status, 0);

  auto custom_exit_result = helper.WaitForChild(custom_exit_child, /*expected_exit_status=*/42);
  EXPECT_TRUE(custom_exit_result.determined_result);
  EXPECT_EQ(custom_exit_result.subprocess_exit_status, 42);

  auto signaled_result =
      helper.WaitForChild(signaled_child, /*expected_exit_status=*/0, /*death_signum=*/SIGUSR1);
  EXPECT_TRUE(signaled_result.determined_result);
}

TEST(TestHelperTest, WaitForChildMultipleTimes) {
  test_helper::ForkHelper helper;

  pid_t child1 = helper.RunInForkedProcess([] { exit(1); });
  pid_t child2 = helper.RunInForkedProcess([] { exit(0); });
  pid_t child3 = helper.RunInForkedProcess([] { exit(2); });

  helper.ExpectExitValue(0);

  test_helper::ForkResult result1 = helper.WaitForChild(child1);
  EXPECT_FALSE(result1.determined_result);
  EXPECT_EQ(result1.subprocess_exit_status, 1);

  test_helper::ForkResult result2 = helper.WaitForChild(child2);
  EXPECT_TRUE(result2.determined_result);
  EXPECT_EQ(result2.subprocess_exit_status, 0);

  test_helper::ForkResult result3 = helper.WaitForChild(child3);
  EXPECT_FALSE(result3.determined_result);
  EXPECT_EQ(result3.subprocess_exit_status, 2);
}

TEST(TestHelperTest, WaitForChildThenWaitForChildren) {
  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([] { exit(0); });
  pid_t second_child = helper.RunInForkedProcess([] { exit(20); });
  helper.RunInForkedProcess([] { exit(0); });

  helper.ExpectExitValue(0);

  // Wait for the second child specifically.
  test_helper::ForkResult second_result = helper.WaitForChild(second_child);
  EXPECT_FALSE(second_result.determined_result);
  EXPECT_EQ(second_result.subprocess_exit_status, 20);
  EXPECT_EQ(second_result.subprocess_id, second_child);

  // Wait for the remaining children. The children not explicitly waited for will be reaped here.
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST(TestHelperTest, MultipleChildrenPassing) {
  test_helper::ForkHelper helper;

  for (int i = 0; i < 5; i++) {
    helper.RunInForkedProcess([]() { exit(0); });
  }

  helper.ExpectExitValue(0);
  auto results = helper.WaitForChildrenWithResults();
  EXPECT_EQ(results.size(), 5u);
  for (const auto& result : results) {
    EXPECT_TRUE(result.determined_result);
  }
}

TEST(TestHelperTest, MultipleChildrenFailing) {
  test_helper::ForkHelper helper;
  helper.ExpectExitValue(0);

  for (int i = 0; i < 5; i++) {
    helper.RunInForkedProcess([i]() { exit(i + 1); });
  }

  auto results = helper.WaitForChildrenWithResults();
  EXPECT_EQ(results.size(), 5u);
  for (const auto& result : results) {
    EXPECT_FALSE(result.determined_result);
  }
}

TEST(TestHelperTest, KillChildrenOnDestroyKillsRunningAndStoppedChildren) {
  pid_t paused_child = -1;
  pid_t stopped_child = -1;
  {
    test_helper::ForkHelper helper;
    helper.OnlyWaitForForkedChildren();
    helper.KillChildrenOnDestroy();

    stopped_child = helper.RunInForkedProcess([] {
      SAFE_SYSCALL(ptrace(PTRACE_TRACEME, 0, nullptr, nullptr));
      SAFE_SYSCALL(raise(SIGSTOP));
      pause();
    });
    paused_child = helper.RunInForkedProcess([] { pause(); });

    // WaitForChildren observes the ptrace stop on stopped_child, reports failure, and leaves both
    // children in child_pids_ to be killed and reaped by ~ForkHelper().
    EXPECT_FALSE(helper.WaitForChildren());
  }

  int status = 0;
  EXPECT_THAT(waitpid(paused_child, &status, WNOHANG), SyscallFailsWithErrno(ECHILD));
  EXPECT_THAT(waitpid(stopped_child, &status, WNOHANG), SyscallFailsWithErrno(ECHILD));
}

TEST(TestHelperTest, KillChildrenOnDestroyHandlesExitedAndReapedChildren) {
  pid_t reaped_child = -1;
  pid_t zombie_child = -1;
  pid_t running_child = -1;
  {
    test_helper::ForkHelper helper;
    helper.OnlyWaitForForkedChildren();
    helper.KillChildrenOnDestroy();

    reaped_child = helper.RunInForkedProcess([] { _exit(0); });
    int status = 0;
    ASSERT_EQ(HANDLE_EINTR(waitpid(reaped_child, &status, 0)), reaped_child);

    zombie_child = helper.RunInForkedProcess([] { _exit(0); });
    siginfo_t info = {};
    ASSERT_THAT(HANDLE_EINTR(waitid(P_PID, zombie_child, &info, WEXITED | WNOWAIT)),
                SyscallSucceeds());

    running_child = helper.RunInForkedProcess([] { pause(); });
  }

  int status = 0;
  EXPECT_THAT(waitpid(reaped_child, &status, WNOHANG), SyscallFailsWithErrno(ECHILD));
  EXPECT_THAT(waitpid(zombie_child, &status, WNOHANG), SyscallFailsWithErrno(ECHILD));
  EXPECT_THAT(waitpid(running_child, &status, WNOHANG), SyscallFailsWithErrno(ECHILD));
}

TEST(TestHelperTest, KillChildrenExplicitlyKillsAndReapsChildren) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();

  pid_t exited_child = helper.RunInForkedProcess([] { _exit(0); });
  siginfo_t info = {};
  ASSERT_THAT(HANDLE_EINTR(waitid(P_PID, exited_child, &info, WEXITED | WNOWAIT)),
              SyscallSucceeds());

  pid_t running_child = helper.RunInForkedProcess([] { pause(); });

  EXPECT_TRUE(helper.KillChildren());

  int status = 0;
  EXPECT_THAT(waitpid(exited_child, &status, WNOHANG), SyscallFailsWithErrno(ECHILD));
  EXPECT_THAT(waitpid(running_child, &status, WNOHANG), SyscallFailsWithErrno(ECHILD));
}

TEST(SyscallResultMatchersTest, SyscallResultIsOk) {
  fit::result<int> ok_result = fit::ok();
  EXPECT_THAT(ok_result, SyscallResultIsOk());
  EXPECT_THAT(ok_result, ::testing::Not(SyscallResultIsOk("hello")));
  EXPECT_THAT(ok_result, ::testing::Not(SyscallResultIsOkWithValue("hello")));

  fit::result<int, std::string> ok_val_result = fit::ok("hello");
  EXPECT_THAT(ok_val_result, SyscallResultIsOk());
  EXPECT_THAT(ok_val_result, SyscallResultIsOk("hello"));
  EXPECT_THAT(ok_val_result, SyscallResultIsOk(::testing::StartsWith("hell")));
  using ResultType = fit::result<int, std::string>;
  EXPECT_EQ(
      "is fit::ok with value starts with \"hell\"",
      ::testing::DescribeMatcher<ResultType>(SyscallResultIsOk(::testing::StartsWith("hell"))));
  EXPECT_THAT(ok_val_result, ::testing::Not(SyscallResultIsOk("world")));
  EXPECT_THAT(ok_val_result, SyscallResultIsOkWithValue("hello"));

  fit::result<int> err_result = fit::error(ENOENT);
  EXPECT_THAT(err_result, ::testing::Not(SyscallResultIsOk()));

  fit::result<int, std::string> err_val_result = fit::error(EACCES);
  EXPECT_THAT(err_val_result, ::testing::Not(SyscallResultIsOk()));
  EXPECT_THAT(err_val_result, ::testing::Not(SyscallResultIsOk("hello")));
  EXPECT_THAT(err_val_result, ::testing::Not(SyscallResultIsOkWithValue("hello")));
}

TEST(SyscallResultMatchersTest, SyscallResultIsErrno) {
  fit::result<int> err_result = fit::error(ENOENT);
  EXPECT_THAT(err_result, SyscallResultIsErrno(ENOENT));
  EXPECT_THAT(err_result, ::testing::Not(SyscallResultIsErrno(EACCES)));

  fit::result<int, std::string> err_val_result = fit::error(EEXIST);
  EXPECT_THAT(err_val_result, SyscallResultIsErrno(EEXIST));
  EXPECT_THAT(err_val_result, ::testing::Not(SyscallResultIsErrno(ENOENT)));

  fit::result<int> ok_result = fit::ok();
  EXPECT_THAT(ok_result, ::testing::Not(SyscallResultIsErrno(ENOENT)));
}

TEST(SyscallMatchersTest, SyscallSucceedsRejectsMinusOneEvenWhenErrnoIsZero) {
  errno = 0;
  EXPECT_THAT(-1, ::testing::Not(SyscallSucceeds()));
  EXPECT_THAT(0, SyscallSucceeds());
}

TEST(SyscallMatchersTest, SyscallMatchesResultAndSucceedsOrFailsWithErrno) {
  EXPECT_THAT(0, SyscallMatchesResult(fit::ok()));
  EXPECT_THAT(42, SyscallMatchesResult(fit::ok()));
  EXPECT_THAT(intptr_t{-4096}, SyscallMatchesResult(fit::ok()));
  EXPECT_THAT(0, SyscallSucceedsOrFailsWithErrno(/* expect_success = */ true, EACCES));

  errno = EACCES;
  EXPECT_THAT(-1, ::testing::Not(SyscallMatchesResult(fit::ok())));
  EXPECT_THAT(-1,
              ::testing::Not(SyscallSucceedsOrFailsWithErrno(/* expect_success = */ true, EACCES)));
  EXPECT_THAT(-1, SyscallMatchesResult(fit::error(EACCES)));
  EXPECT_THAT(-1, SyscallSucceedsOrFailsWithErrno(/* expect_success = */ false, EACCES));

  EXPECT_THAT(0, ::testing::Not(SyscallMatchesResult(fit::error(EACCES))));
  EXPECT_THAT(
      0, ::testing::Not(SyscallSucceedsOrFailsWithErrno(/* expect_success = */ false, EACCES)));

  errno = ENOENT;
  EXPECT_THAT(-1, ::testing::Not(SyscallMatchesResult(fit::error(EACCES))));
  EXPECT_THAT(
      -1, ::testing::Not(SyscallSucceedsOrFailsWithErrno(/* expect_success = */ false, EACCES)));
}

TEST(TestHelperTest, SignalMaskHelperBlocksMultipleSignalsAndRestoresOnDestroy) {
  sigset_t initial_mask;
  ASSERT_THAT(sigprocmask(SIG_SETMASK, nullptr, &initial_mask), SyscallSucceeds());
  ASSERT_EQ(sigismember(&initial_mask, SIGUSR1), 0);
  ASSERT_EQ(sigismember(&initial_mask, SIGUSR2), 0);

  {
    test_helper::SignalMaskHelper mask_helper;
    mask_helper.blockSignal(SIGUSR1);
    mask_helper.blockSignal(SIGUSR2);

    sigset_t current_mask;
    ASSERT_THAT(sigprocmask(SIG_SETMASK, nullptr, &current_mask), SyscallSucceeds());
    EXPECT_EQ(sigismember(&current_mask, SIGUSR1), 1);
    EXPECT_EQ(sigismember(&current_mask, SIGUSR2), 1);
  }

  sigset_t restored_mask;
  ASSERT_THAT(sigprocmask(SIG_SETMASK, nullptr, &restored_mask), SyscallSucceeds());
  EXPECT_EQ(sigismember(&restored_mask, SIGUSR1), 0);
  EXPECT_EQ(sigismember(&restored_mask, SIGUSR2), 0);
}

TEST(TestHelperTest, SignalMaskHelperWaitsForSpecificPendingSignal) {
  test_helper::SignalMaskHelper mask_helper;
  mask_helper.blockSignal(SIGUSR1);
  mask_helper.blockSignal(SIGUSR2);

  ASSERT_THAT(raise(SIGUSR1), SyscallSucceeds());
  ASSERT_THAT(raise(SIGUSR2), SyscallSucceeds());

  // Wait for SIGUSR2 even though SIGUSR1 is also pending.
  ASSERT_NO_FATAL_FAILURE(mask_helper.waitForSignal(SIGUSR2));

  sigset_t pending;
  ASSERT_THAT(sigpending(&pending), SyscallSucceeds());
  EXPECT_EQ(sigismember(&pending, SIGUSR1), 1);

  EXPECT_EQ(mask_helper.timedWaitForSignal(SIGUSR1, 100), SIGUSR1);
  EXPECT_THAT(mask_helper.timedWaitForSignal(SIGUSR1, 1), SyscallFailsWithErrno(EAGAIN));
}

TEST(TestHelperTest, ScopedSocketPairLifecycleAndAccessors) {
  int closed_client_fd = -1;
  int closed_server_fd = -1;
  {
    test_helper::ScopedSocketPair pair;
    ASSERT_TRUE(pair.is_valid());
    ASSERT_TRUE(static_cast<bool>(pair));
    EXPECT_EQ(pair[0].get(), pair.client_fd());
    EXPECT_EQ(pair[1].get(), pair.server_fd());

    const char kMessage[] = "ping";
    ASSERT_EQ(write(pair.client_fd(), kMessage, sizeof(kMessage)),
              static_cast<ssize_t>(sizeof(kMessage)));
    char buf[sizeof(kMessage)] = {};
    ASSERT_EQ(read(pair.server_fd(), buf, sizeof(buf)), static_cast<ssize_t>(sizeof(buf)));
    EXPECT_STREQ(buf, kMessage);

    test_helper::ScopedSocketPair moved(std::move(pair));
    EXPECT_TRUE(moved.is_valid());
    EXPECT_FALSE(pair.is_valid());
    closed_client_fd = moved.client_fd();
    closed_server_fd = moved.server_fd();
  }
  EXPECT_THAT(fcntl(closed_client_fd, F_GETFD), SyscallFailsWithErrno(EBADF));
  EXPECT_THAT(fcntl(closed_server_fd, F_GETFD), SyscallFailsWithErrno(EBADF));

  auto dgram =
      ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedSocketPair::Create(AF_UNIX, SOCK_DGRAM));
  EXPECT_TRUE(dgram.is_valid());
  EXPECT_THAT(test_helper::ScopedSocketPair::Create(-1, SOCK_STREAM),
              SyscallResultIsErrno(EAFNOSUPPORT));
}

TEST(TestHelperTest, ScopedMMapLifecycleAndAccessors) {
  test_helper::ScopedMMap empty;
  EXPECT_FALSE(empty.is_valid());
  EXPECT_FALSE(static_cast<bool>(empty));
  EXPECT_EQ(empty.address(), 0u);
  EXPECT_EQ(empty.as<uint8_t>(), nullptr);
  EXPECT_NONFATAL_FAILURE(EXPECT_EQ(empty.at(0), nullptr), "out of range");

  const size_t page_size = static_cast<size_t>(sysconf(_SC_PAGESIZE));
  auto mapped = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMapAnon(2 * page_size));
  ASSERT_TRUE(mapped.is_valid());
  EXPECT_EQ(mapped.address(), reinterpret_cast<uintptr_t>(mapped.mapping()));

  auto* second_page = mapped.at<uint8_t>(page_size);
  ASSERT_NE(second_page, nullptr);
  EXPECT_EQ(reinterpret_cast<uintptr_t>(second_page), mapped.address() + page_size);
  EXPECT_EQ(mapped.at(page_size), static_cast<void*>(second_page));
  EXPECT_NONFATAL_FAILURE(EXPECT_EQ(mapped.at(2 * page_size), nullptr), "out of range");
  EXPECT_NONFATAL_FAILURE(EXPECT_EQ(mapped.at<uint32_t>(2 * page_size - 2), nullptr),
                          "out of range");
  mapped.as<uint8_t>()[0] = 0xAB;
  *second_page = 0xCD;
  EXPECT_EQ(mapped.as<uint8_t>()[0], 0xAB);
  EXPECT_EQ(mapped.as<uint8_t>()[page_size], 0xCD);

  test_helper::ScopedMMap* self = &mapped;
  mapped = std::move(*self);
  EXPECT_TRUE(mapped.is_valid());
}

TEST(TestHelperTest, ScopedMMapUnmapTail) {
  test_helper::ScopedMMap empty;
  EXPECT_THAT(empty.UnmapTail(4096), SyscallResultIsErrno(EINVAL));

  const size_t page_size = static_cast<size_t>(sysconf(_SC_PAGESIZE));
  auto mapped = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMapAnon(3 * page_size));
  ASSERT_TRUE(mapped.is_valid());
  const uintptr_t base = mapped.address();
  EXPECT_THAT(mapped.UnmapTail(0), SyscallResultIsErrno(EINVAL));
  EXPECT_THAT(mapped.UnmapTail(4 * page_size), SyscallResultIsErrno(EINVAL));

  // Unaligned tail length fails with `EINVAL` and preserves the existing mapping.
  if (page_size > 1) {
    EXPECT_THAT(mapped.UnmapTail(page_size - 1), SyscallResultIsErrno(EINVAL));
    EXPECT_TRUE(mapped.is_valid());
    EXPECT_NE(mapped.at<uint8_t>(2 * page_size), nullptr);
    EXPECT_TRUE(test_helper::TryRead(base + 2 * page_size));
  }

  // Partial shrink unmaps the trailing page and removes it from ownership.
  ASSERT_THAT(mapped.UnmapTail(page_size), SyscallResultIsOk());
  EXPECT_TRUE(mapped.is_valid());
  EXPECT_NE(mapped.at<uint8_t>(page_size), nullptr);
  EXPECT_NONFATAL_FAILURE(EXPECT_EQ(mapped.at(2 * page_size), nullptr), "out of range");
  EXPECT_TRUE(test_helper::TryRead(base));
  EXPECT_TRUE(test_helper::TryRead(base + page_size));
  EXPECT_FALSE(test_helper::TryRead(base + 2 * page_size));

  // Unmapping the entire remaining length unmaps the remaining pages and invalidates the handle.
  ASSERT_THAT(mapped.UnmapTail(2 * page_size), SyscallResultIsOk());
  EXPECT_FALSE(mapped.is_valid());
  EXPECT_EQ(mapped.address(), 0u);
  EXPECT_FALSE(test_helper::TryRead(base));
  EXPECT_FALSE(test_helper::TryRead(base + page_size));
  EXPECT_THAT(mapped.UnmapTail(page_size), SyscallResultIsErrno(EINVAL));
}

TEST(TestHelperTest, ScopedPipeInvalidFlags) {
  std::optional<test_helper::ScopedPipe> pipe;
  EXPECT_NONFATAL_FAILURE(pipe.emplace(-1), std::strerror(EINVAL));
  ASSERT_TRUE(pipe.has_value());
  EXPECT_FALSE(pipe->ReadSide().is_valid());
  EXPECT_FALSE(pipe->WriteSide().is_valid());
}

std::atomic<int> g_hold_sigalrm_count{0};
static_assert(std::atomic<int>::is_always_lock_free);

void HoldSigAlrmHandler(int) { g_hold_sigalrm_count.fetch_add(1, std::memory_order_relaxed); }

TEST(TestHelperTest, RendezvousTimedHold) {
  auto rendezvous = test_helper::MakeRendezvous();
  EXPECT_NONFATAL_FAILURE(EXPECT_TRUE(rendezvous.holder.hold(std::chrono::milliseconds(-1))),
                          "Timed out after 0ms");
  EXPECT_NONFATAL_FAILURE(EXPECT_TRUE(rendezvous.holder.hold(std::chrono::milliseconds(1))),
                          "Timed out after 1ms");
  rendezvous.poker.poke();
  EXPECT_TRUE(rendezvous.holder.hold(std::chrono::seconds(1)));
  EXPECT_TRUE(rendezvous.holder.hold(std::chrono::milliseconds(0)));
  EXPECT_TRUE(rendezvous.holder.hold(std::chrono::milliseconds::max()));

  auto unpoked = test_helper::MakeRendezvous();
  unpoked.poker = {};
  EXPECT_NONFATAL_FAILURE(EXPECT_TRUE(unpoked.holder.hold(std::chrono::seconds(1))),
                          "Peer closed pipe");

  test_helper::Holder invalid;
  EXPECT_NONFATAL_FAILURE(EXPECT_TRUE(invalid.hold(std::chrono::seconds(1))),
                          "Holder pipe is invalid");
  EXPECT_NONFATAL_FAILURE(invalid.hold(), "Holder pipe is invalid");
}

TEST(TestHelperTest, RendezvousTimedHoldRetriesOnEintr) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([] {
    g_hold_sigalrm_count.store(0, std::memory_order_relaxed);
    auto rendezvous = test_helper::MakeRendezvous();
    // poll() always returns EINTR on signal delivery even with SA_RESTART (see signal(7)).
    test_helper::ScopedSigAction sa(SIGALRM, HoldSigAlrmHandler, SA_RESTART);

    struct itimerval timer = {};
    timer.it_value.tv_usec = 5000;
    timer.it_interval.tv_usec = 5000;
    ASSERT_THAT(setitimer(ITIMER_REAL, &timer, nullptr), SyscallSucceeds());
    auto disarm_timer = fit::defer([] {
      struct itimerval zero = {};
      setitimer(ITIMER_REAL, &zero, nullptr);
      // Block late in-flight SIGALRM delivery before `sa` restores SIG_DFL on scope exit.
      sigset_t set;
      sigemptyset(&set);
      sigaddset(&set, SIGALRM);
      sigprocmask(SIG_BLOCK, &set, nullptr);
    });

    EXPECT_NONFATAL_FAILURE(EXPECT_TRUE(rendezvous.holder.hold(std::chrono::milliseconds(100))),
                            "Timed out");
    disarm_timer.call();
    EXPECT_GT(g_hold_sigalrm_count.load(std::memory_order_relaxed), 0);
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST(CapabilitiesHelperTest, GetLastCap) {
  EXPECT_THAT(test_helper::GetLastCap(), SyscallResultIsOk(::testing::Gt(0)));
}

TEST(CapabilitiesHelperTest, RejectsInvalidCapabilityIndex) {
  EXPECT_THAT(test_helper::TrySetCapabilityEffective(-1), SyscallResultIsErrno(EINVAL));
  EXPECT_THAT(test_helper::TrySetCapabilityEffective(64), SyscallResultIsErrno(EINVAL));
  EXPECT_THAT(test_helper::TrySetCapabilityPermitted(64), SyscallResultIsErrno(EINVAL));
  EXPECT_THAT(test_helper::TryUnsetCapabilityPermitted(-1), SyscallResultIsErrno(EINVAL));
  EXPECT_THAT(test_helper::TrySetCapabilityAmbient(-1), SyscallResultIsErrno(EINVAL));

  EXPECT_NONFATAL_FAILURE(EXPECT_FALSE(test_helper::HasCapabilityEffective(-1)),
                          "Invalid capability");
  EXPECT_NONFATAL_FAILURE(EXPECT_FALSE(test_helper::HasCapabilityEffective(64)),
                          "Invalid capability");
}

TEST(CapabilitiesHelperTest, CheckResUidAndGid) {
  uid_t ruid = 0, euid = 0, suid = 0;
  ASSERT_THAT(getresuid(&ruid, &euid, &suid), SyscallSucceeds());
  EXPECT_TRUE(test_helper::CheckResUid(ruid, euid, suid));
  EXPECT_FALSE(test_helper::CheckResUid(ruid + 1, euid, suid));
  EXPECT_FALSE(test_helper::CheckResUid(ruid, euid + 1, suid));
  EXPECT_FALSE(test_helper::CheckResUid(ruid, euid, suid + 1));

  gid_t rgid = 0, egid = 0, sgid = 0;
  ASSERT_THAT(getresgid(&rgid, &egid, &sgid), SyscallSucceeds());
  EXPECT_TRUE(test_helper::CheckResGid(rgid, egid, sgid));
  EXPECT_FALSE(test_helper::CheckResGid(rgid + 1, egid, sgid));
  EXPECT_FALSE(test_helper::CheckResGid(rgid, egid + 1, sgid));
  EXPECT_FALSE(test_helper::CheckResGid(rgid, egid, sgid + 1));

  if (test_helper::HasCapability(CAP_SETUID) && test_helper::HasCapability(CAP_SETGID)) {
    test_helper::ForkHelper fork_helper;
    fork_helper.RunInForkedProcess([] {
      // Set GIDs before dropping euid, which clears CAP_SETGID.
      ASSERT_THAT(setresgid(1001, 2001, 3001), SyscallSucceeds());
      ASSERT_THAT(setresuid(1000, 2000, 3000), SyscallSucceeds());

      EXPECT_TRUE(test_helper::CheckResUid(1000u, 2000u, 3000u));
      EXPECT_FALSE(test_helper::CheckResUid(2000u, 1000u, 3000u));
      EXPECT_FALSE(test_helper::CheckResUid(1000u, 3000u, 2000u));
      EXPECT_FALSE(test_helper::CheckResUid(3000u, 2000u, 1000u));

      EXPECT_TRUE(test_helper::CheckResGid(1001u, 2001u, 3001u));
      EXPECT_FALSE(test_helper::CheckResGid(2001u, 1001u, 3001u));
      EXPECT_FALSE(test_helper::CheckResGid(1001u, 3001u, 2001u));
      EXPECT_FALSE(test_helper::CheckResGid(3001u, 2001u, 1001u));
    });
    EXPECT_TRUE(fork_helper.WaitForChildren());
  }
}

TEST(CapabilitiesHelperTest, SwitchToUnprivilegedUser) {
  if (!test_helper::HasCapability(CAP_SETUID) || !test_helper::HasCapability(CAP_SETGID)) {
    GTEST_SKIP() << "Requires CAP_SETUID and CAP_SETGID";
  }

  test_helper::ForkHelper fork_helper;
  fork_helper.RunInForkedProcess([] {
    const gid_t groups[] = {1000};
    ASSERT_THAT(setgroups(1, groups), SyscallSucceeds());
    ASSERT_THAT(prctl(PR_SET_KEEPCAPS, 1UL, 0UL, 0UL, 0UL), SyscallSucceeds());
    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(65533, 65534, /*keep_caps=*/false));

    EXPECT_TRUE(test_helper::CheckResUid(65533u, 65533u, 65533u));
    EXPECT_TRUE(test_helper::CheckResGid(65534u, 65534u, 65534u));
    EXPECT_EQ(getgroups(0, nullptr), 0);
    EXPECT_EQ(prctl(PR_GET_KEEPCAPS, 0UL, 0UL, 0UL, 0UL), 0);
    EXPECT_FALSE(test_helper::HasCapabilityPermitted(CAP_SETUID));
    EXPECT_FALSE(test_helper::SwitchToUnprivilegedUser(0, 0));
  });

  fork_helper.RunInForkedProcess([] {
    const gid_t groups[] = {1000};
    ASSERT_THAT(setgroups(1, groups), SyscallSucceeds());
    test_helper::UnsetCapabilityEffective(CAP_SETGID);
    EXPECT_FALSE(test_helper::SwitchToUnprivilegedUser(getuid(), getgid()));
  });

  fork_helper.RunInForkedProcess([] {
    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(65533, 65534, /*keep_caps=*/true));

    EXPECT_TRUE(test_helper::CheckResUid(65533u, 65533u, 65533u));
    EXPECT_TRUE(test_helper::CheckResGid(65534u, 65534u, 65534u));
    EXPECT_EQ(getgroups(0, nullptr), 0);
    EXPECT_EQ(prctl(PR_GET_KEEPCAPS, 0UL, 0UL, 0UL, 0UL), 1);
    EXPECT_TRUE(test_helper::HasCapabilityPermitted(CAP_SETUID));
  });
  EXPECT_TRUE(fork_helper.WaitForChildren());
}

TEST(TestHelperTest, GetTaskState) {
  EXPECT_EQ(test_helper::GetTaskState("123 (test_binary) S 1 123 123 0 -1"), "S");
  EXPECT_EQ(test_helper::GetTaskState("456 (name (with) parens) R 1 456 456"), "R");
  EXPECT_EQ(test_helper::GetTaskState("789 (Z) T 1 789 789"), "T");
  EXPECT_EQ(test_helper::GetTaskState("invalid stat"), std::nullopt);
}

TEST(TestHelperTest, GetStatusFieldInKb) {
  test_helper::ScopedTempFD status_file;
  ASSERT_TRUE(status_file.is_valid());
  ASSERT_TRUE(files::WriteFile(status_file.name(),
                               "Name:\ttest\nVmSize:\t  1234 kB\nVmLck:\t0 kB\nBad:\tnot_kb\n"));

  EXPECT_EQ(test_helper::GetStatusFieldInKb(status_file.name(), "VmSize"), 1234u);
  EXPECT_EQ(test_helper::GetStatusFieldInKb(status_file.name(), "VmLck"), 0u);
  EXPECT_EQ(test_helper::GetStatusFieldInKb(status_file.name(), "Bad"), std::nullopt);
  EXPECT_EQ(test_helper::GetStatusFieldInKb(status_file.name(), "Missing"), std::nullopt);
  EXPECT_EQ(test_helper::GetStatusFieldInKb("/proc/nonexistent_test_helper_status", "VmSize"),
            std::nullopt);

  auto self_vmsize = test_helper::GetStatusFieldInKb("/proc/self/status", "VmSize");
  ASSERT_TRUE(self_vmsize.has_value());
  EXPECT_GT(*self_vmsize, 0u);
}

TEST(TestHelperTest, ParseFieldsInKb) {
  auto fields = test_helper::ParseFieldsInKb(
      "00000000-ffffffffffffffff ---p 00000000 00:00 0 [rollup]\n"
      "Rss:                  64 kB\n"
      "Pss:                  40 kB\n"
      "Bad:             not_kb\n");
  EXPECT_THAT(fields, ::testing::UnorderedElementsAre(::testing::Pair("Rss", 64u),
                                                      ::testing::Pair("Pss", 40u)));
}

constexpr std::string_view kSampleSmaps =
    "70000000-70004000 rw-p 00000000 00:00 0                                  [anon:test]\n"
    "Size:                 64 kB\n"
    "Rss:                  52 kB\n"
    "Pss:                  48 kB\n"
    "Pss_Dirty:            44 kB\n"
    "Shared_Clean:         40 kB\n"
    "Shared_Dirty:         36 kB\n"
    "Private_Clean:        32 kB\n"
    "Private_Dirty:        28 kB\n"
    "Referenced:           24 kB\n"
    "Anonymous:            20 kB\n"
    "Swap:                 16 kB\n"
    "SwapPss:              12 kB\n"
    "Locked:                8 kB\n"
    "VmFlags: rd wr mr mw me ac lo\n"
    "ffffffffff600000-ffffffffff601000 --xp 00000000 00:00 0                  [vsyscall]\n"
    "Size:                  4 kB\n"
    "Rss:                   0 kB\n"
    "VmFlags:\n";

TEST(TestHelperTest, FindMemoryMappingExtParsesSmapsFields) {
  auto ext = test_helper::find_memory_mapping_ext(0x70001000u, kSampleSmaps);
  ASSERT_TRUE(ext.has_value());
  EXPECT_EQ(ext->pathname, "[anon:test]");
  EXPECT_EQ(ext->size, 64u);
  EXPECT_EQ(ext->rss, 52u);
  EXPECT_EQ(ext->pss, 48u);
  EXPECT_EQ(ext->pss_dirty, 44u);
  EXPECT_EQ(ext->shared_clean, 40u);
  EXPECT_EQ(ext->shared_dirty, 36u);
  EXPECT_EQ(ext->private_clean, 32u);
  EXPECT_EQ(ext->private_dirty, 28u);
  EXPECT_EQ(ext->referenced, 24u);
  EXPECT_EQ(ext->anonymous, 20u);
  EXPECT_EQ(ext->swap, 16u);
  EXPECT_EQ(ext->swap_pss, 12u);
  EXPECT_EQ(ext->locked, 8u);
  EXPECT_TRUE(ext->ContainsFlag("lo"));

  std::ostringstream oss;
  oss << *ext;
  const std::string formatted = oss.str();
  EXPECT_THAT(formatted, ::testing::HasSubstr("\toffset:\t0x0\n"));
  EXPECT_THAT(formatted, ::testing::HasSubstr("\tsize:\t64\n"));
  EXPECT_THAT(formatted, ::testing::HasSubstr("\tpss_dirty:\t44\n"));
  EXPECT_THAT(formatted, ::testing::HasSubstr("\tshared_clean:\t40\n"));
  EXPECT_THAT(formatted, ::testing::HasSubstr("\tshared_dirty:\t36\n"));
  EXPECT_THAT(formatted, ::testing::HasSubstr("\tprivate_clean:\t32\n"));
  EXPECT_THAT(formatted, ::testing::HasSubstr("\tprivate_dirty:\t28\n"));
  EXPECT_THAT(formatted, ::testing::HasSubstr("\treferenced:\t24\n"));
  EXPECT_THAT(formatted, ::testing::HasSubstr("\tanonymous:\t20\n"));
  EXPECT_THAT(formatted, ::testing::HasSubstr("\tswap:\t16\n"));
  EXPECT_THAT(formatted, ::testing::HasSubstr("\tswap_pss:\t12\n"));
  EXPECT_THAT(formatted, ::testing::HasSubstr("\tlocked:\t8\n"));

  EXPECT_EQ(test_helper::find_memory_mapping_ext(0x70001000u, "Size: 16 kB\n"), std::nullopt);
}

TEST(TestHelperTest, ParseMemoryMappingsExt) {
  auto all = test_helper::parse_memory_mappings_ext(kSampleSmaps);
  ASSERT_TRUE(all.has_value());
  ASSERT_EQ(all->size(), 2u);
  EXPECT_EQ((*all)[0].pathname, "[anon:test]");
  EXPECT_EQ((*all)[1].pathname, "[vsyscall]");
  EXPECT_TRUE((*all)[1].vm_flags.empty());

  EXPECT_EQ(test_helper::parse_memory_mappings_ext("Size: 16 kB\n"), std::nullopt);
  // A malformed subsequent mapping header contains a `:` in its device column (e.g. `00:00`) and
  // must fail closed rather than being ignored as an unknown `Key: Value` line.
  EXPECT_EQ(
      test_helper::parse_memory_mappings_ext(
          "70000000-70004000 rw-p 00000000 00:00 0                                  [anon:test]\n"
          "Size:                 16 kB\n"
          "zzzz-70008000 rw-p 00000000 00:00 0 /bad_header\n"
          "Size:                  4 kB\n"),
      std::nullopt);
  // A malformed value for a recognized `kB` field must also fail closed.
  EXPECT_EQ(
      test_helper::parse_memory_mappings_ext(
          "70000000-70004000 rw-p 00000000 00:00 0                                  [anon:test]\n"
          "Size:                 bad\n"),
      std::nullopt);
}

TEST(TestHelperTest, FindMemoryMappingPathnameColumns) {
  auto short_header = test_helper::find_memory_mapping(
      0x1000u, "00001000-00002000 ---p 00000000 00:00 0 [rollup]\n");
  ASSERT_TRUE(short_header.has_value());
  EXPECT_EQ(short_header->pathname, "[rollup]");

  auto wide_header = test_helper::find_memory_mapping(
      0xffffffffff600000ULL,
      "ffffffffff600000-ffffffffff601000 r--p 0000000000000000 fe:01 18446744073709551615 /wide\n");
  ASSERT_TRUE(wide_header.has_value());
  EXPECT_EQ(wide_header->pathname, "/wide");

  // Padded header: 39 chars before padding + 34 spaces reaches column 73, so two additional spaces
  // are preserved as leading spaces in the filename.
  auto padded_leading_spaces = test_helper::find_memory_mapping(
      0x70000000u,
      "70000000-70004000 rw-p 00000000 00:00 0                                    /leading spaces\n");
  ASSERT_TRUE(padded_leading_spaces.has_value());
  EXPECT_EQ(padded_leading_spaces->pathname, "  /leading spaces");
}

TEST(TestHelperTest, ScopedSysctlCreateRestoresAndReturnsErrno) {
  test_helper::ScopedSysctl empty;
  EXPECT_FALSE(empty.is_valid());
  EXPECT_FALSE(static_cast<bool>(empty));
  empty.Restore();
  EXPECT_FALSE(empty.is_valid());

  test_helper::ScopedTempFD temp_file;
  ASSERT_TRUE(temp_file.is_valid());
  ASSERT_TRUE(files::WriteFile(temp_file.name(), "initial"));

  {
    auto sysctl = test_helper::ScopedSysctl::Create(temp_file.name(), "updated");
    ASSERT_THAT(sysctl, SyscallResultIsOk());
    EXPECT_TRUE(sysctl.value().is_valid());
    EXPECT_TRUE(static_cast<bool>(sysctl.value()));
    std::string content;
    ASSERT_TRUE(files::ReadFileToString(temp_file.name(), &content));
    EXPECT_EQ(content, "updated");
  }

  std::string restored;
  ASSERT_TRUE(files::ReadFileToString(temp_file.name(), &restored));
  EXPECT_EQ(restored, "initial");

  {
    auto save_only = test_helper::ScopedSysctl::Create(temp_file.name());
    ASSERT_THAT(save_only, SyscallResultIsOk());
    EXPECT_TRUE(save_only.value().is_valid());
    ASSERT_TRUE(files::WriteFile(temp_file.name(), "modified_later"));
  }

  ASSERT_TRUE(files::ReadFileToString(temp_file.name(), &restored));
  EXPECT_EQ(restored, "initial");

  test_helper::ScopedTempFD second_file;
  ASSERT_TRUE(second_file.is_valid());
  ASSERT_TRUE(files::WriteFile(second_file.name(), "second_initial"));
  {
    auto first = test_helper::ScopedSysctl::Create(temp_file.name(), "first_updated");
    ASSERT_THAT(first, SyscallResultIsOk());
    test_helper::ScopedSysctl moved(std::move(first.value()));
    EXPECT_FALSE(first.value().is_valid());
    EXPECT_TRUE(moved.is_valid());
    ASSERT_TRUE(files::WriteFile(temp_file.name(), "clobbered_before_restore"));

    auto second = test_helper::ScopedSysctl::Create(second_file.name(), "second_updated");
    ASSERT_THAT(second, SyscallResultIsOk());
    moved = std::move(second.value());
    EXPECT_FALSE(second.value().is_valid());
    EXPECT_TRUE(moved.is_valid());

    // Move-assigning over `moved` must have restored `temp_file` to "initial".
    ASSERT_TRUE(files::ReadFileToString(temp_file.name(), &restored));
    EXPECT_EQ(restored, "initial");
    ASSERT_TRUE(files::WriteFile(temp_file.name(), "stays_after_moved_from_destroyed"));

    // Self-move-assignment must remain valid without prematurely restoring `second_file`.
    test_helper::ScopedSysctl* self = &moved;
    moved = std::move(*self);
    EXPECT_TRUE(moved.is_valid());
    ASSERT_TRUE(files::ReadFileToString(second_file.name(), &restored));
    EXPECT_EQ(restored, "second_updated");

    // Explicit `Restore()` restores immediately and is idempotent.
    moved.Restore();
    EXPECT_FALSE(moved.is_valid());
    ASSERT_TRUE(files::ReadFileToString(second_file.name(), &restored));
    EXPECT_EQ(restored, "second_initial");
    ASSERT_TRUE(files::WriteFile(second_file.name(), "stays_after_explicit_restore"));
    moved.Restore();
  }

  ASSERT_TRUE(files::ReadFileToString(temp_file.name(), &restored));
  EXPECT_EQ(restored, "stays_after_moved_from_destroyed");
  ASSERT_TRUE(files::ReadFileToString(second_file.name(), &restored));
  EXPECT_EQ(restored, "stays_after_explicit_restore");

  {
    ASSERT_TRUE(files::WriteFile(temp_file.name(), "before_assign_empty"));
    auto early_result = test_helper::ScopedSysctl::Create(temp_file.name(), "during_assign_empty");
    ASSERT_THAT(early_result, SyscallResultIsOk());
    test_helper::ScopedSysctl early = std::move(early_result.value());
    early = {};
    EXPECT_FALSE(early.is_valid());
    ASSERT_TRUE(files::ReadFileToString(temp_file.name(), &restored));
    EXPECT_EQ(restored, "before_assign_empty");
    ASSERT_TRUE(files::WriteFile(temp_file.name(), "stays_after_assign_empty"));
  }

  ASSERT_TRUE(files::ReadFileToString(temp_file.name(), &restored));
  EXPECT_EQ(restored, "stays_after_assign_empty");

  auto missing = test_helper::ScopedSysctl::Create("/proc/sys/nonexistent_test_helper_sysctl", "1");
  EXPECT_THAT(missing, SyscallResultIsErrno(ENOENT));

  test_helper::ScopedTempFD read_only_file;
  ASSERT_TRUE(read_only_file.is_valid());
  ASSERT_TRUE(files::WriteFile(read_only_file.name(), "read_only_initial"));
  ASSERT_THAT(fchmod(read_only_file.fd(), 0444), SyscallSucceeds());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&read_only_file] {
    test_helper::DropAllCapabilities();
    EXPECT_THAT(test_helper::ScopedSysctl::Create(read_only_file.name(), "updated"),
                SyscallResultIsErrno(EACCES));
  });
  EXPECT_TRUE(helper.WaitForChildren());
  ASSERT_TRUE(files::ReadFileToString(read_only_file.name(), &restored));
  EXPECT_EQ(restored, "read_only_initial");
}

void DummySignalHandler(int) {}
void DummySigInfoHandler(int, siginfo_t*, void*) {}

TEST(TestHelperTest, ScopedSigActionRestoresPreviousHandler) {
  struct sigaction original = {};
  ASSERT_THAT(sigaction(SIGUSR1, nullptr, &original), SyscallSucceeds());
  {
    test_helper::ScopedSigAction scoped(SIGUSR1, DummySignalHandler, SA_RESTART);
    struct sigaction active = {};
    ASSERT_THAT(sigaction(SIGUSR1, nullptr, &active), SyscallSucceeds());
    EXPECT_EQ(active.sa_handler, &DummySignalHandler);
    EXPECT_EQ(active.sa_flags & SA_RESTART, SA_RESTART);

    {
      test_helper::ScopedSigAction nested(SIGUSR1, DummySigInfoHandler, SA_RESTART);
      ASSERT_THAT(sigaction(SIGUSR1, nullptr, &active), SyscallSucceeds());
      EXPECT_EQ(active.sa_sigaction, &DummySigInfoHandler);
      EXPECT_EQ(active.sa_flags & (SA_SIGINFO | SA_RESTART), SA_SIGINFO | SA_RESTART);
    }

    ASSERT_THAT(sigaction(SIGUSR1, nullptr, &active), SyscallSucceeds());
    EXPECT_EQ(active.sa_handler, &DummySignalHandler);
    EXPECT_EQ(active.sa_flags & (SA_SIGINFO | SA_RESTART), SA_RESTART);
  }
  struct sigaction restored = {};
  ASSERT_THAT(sigaction(SIGUSR1, nullptr, &restored), SyscallSucceeds());
  EXPECT_EQ(restored.sa_handler, original.sa_handler);
}

TEST(TestHelperTest, WaitForCtimeTick) {
  // Past timestamps succeed immediately even with zero or negative timeouts.
  const struct timespec past = {.tv_sec = 0, .tv_nsec = 0};
  EXPECT_TRUE(test_helper::WaitForCtimeTick(past, std::chrono::milliseconds(0)));
  EXPECT_TRUE(test_helper::WaitForCtimeTick(past, std::chrono::milliseconds(-1)));

  // Waiting on the current coarse timestamp advances CLOCK_REALTIME_COARSE.
  struct timespec now = {};
  ASSERT_THAT(clock_gettime(CLOCK_REALTIME_COARSE, &now), SyscallSucceeds());
  ASSERT_TRUE(test_helper::WaitForCtimeTick(now));
  struct timespec after = {};
  ASSERT_THAT(clock_gettime(CLOCK_REALTIME_COARSE, &after), SyscallSucceeds());
  EXPECT_GT(std::tie(after.tv_sec, after.tv_nsec), std::tie(now.tv_sec, now.tv_nsec));

  // Subsequent file metadata updates observe a strictly greater st_ctim.
  test_helper::ScopedTempFD temp_file;
  ASSERT_TRUE(temp_file.is_valid());
  struct stat before_stat = {};
  ASSERT_THAT(fstat(temp_file.fd(), &before_stat), SyscallSucceeds());
  ASSERT_TRUE(test_helper::WaitForCtimeTick(before_stat.st_ctim));
  ASSERT_THAT(fchmod(temp_file.fd(), 0644), SyscallSucceeds());
  struct stat after_stat = {};
  ASSERT_THAT(fstat(temp_file.fd(), &after_stat), SyscallSucceeds());
  EXPECT_GT(std::tie(after_stat.st_ctim.tv_sec, after_stat.st_ctim.tv_nsec),
            std::tie(before_stat.st_ctim.tv_sec, before_stat.st_ctim.tv_nsec));

  // Future timestamps time out with a descriptive message for non-positive and positive timeouts.
  const struct timespec future = {.tv_sec = after.tv_sec + 3600, .tv_nsec = after.tv_nsec};
  for (const auto timeout : {std::chrono::milliseconds(-1), std::chrono::milliseconds(0)}) {
    testing::AssertionResult res = test_helper::WaitForCtimeTick(future, timeout);
    EXPECT_FALSE(res);
    EXPECT_THAT(res.message(), ::testing::HasSubstr("did not advance past"));
    EXPECT_THAT(res.message(), ::testing::HasSubstr("within 0ms"));
  }
  testing::AssertionResult timed_res =
      test_helper::WaitForCtimeTick(future, std::chrono::milliseconds(10));
  EXPECT_FALSE(timed_res);
  EXPECT_THAT(timed_res.message(), ::testing::HasSubstr("did not advance past"));
  EXPECT_THAT(timed_res.message(), ::testing::HasSubstr("within 10ms"));
}

TEST(TestHelperTest, WaitForCtimeTickRetriesOnEintr) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([] {
    g_hold_sigalrm_count.store(0, std::memory_order_relaxed);
    test_helper::ScopedSigAction sa(SIGALRM, HoldSigAlrmHandler, SA_RESTART);

    struct itimerval timer = {};
    timer.it_value.tv_usec = 5000;
    timer.it_interval.tv_usec = 5000;
    ASSERT_THAT(setitimer(ITIMER_REAL, &timer, nullptr), SyscallSucceeds());
    auto disarm_timer = fit::defer([] {
      struct itimerval zero = {};
      setitimer(ITIMER_REAL, &zero, nullptr);
      sigset_t set;
      sigemptyset(&set);
      sigaddset(&set, SIGALRM);
      sigprocmask(SIG_BLOCK, &set, nullptr);
    });

    struct timespec now = {};
    ASSERT_THAT(clock_gettime(CLOCK_REALTIME_COARSE, &now), SyscallSucceeds());
    const struct timespec future = {.tv_sec = now.tv_sec + 3600, .tv_nsec = now.tv_nsec};
    testing::AssertionResult res =
        test_helper::WaitForCtimeTick(future, std::chrono::milliseconds(50));
    EXPECT_FALSE(res);
    EXPECT_THAT(res.message(), ::testing::HasSubstr("within 50ms"));
    EXPECT_GT(g_hold_sigalrm_count.load(std::memory_order_relaxed), 0);

    ASSERT_THAT(clock_gettime(CLOCK_REALTIME_COARSE, &now), SyscallSucceeds());
    EXPECT_TRUE(test_helper::WaitForCtimeTick(now));
    disarm_timer.call();
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST(TestHelperTest, ScopedUmaskRestoresPreviousMask) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([] {
    umask(0022);
    {
      test_helper::ScopedUmask outer(0077);
      EXPECT_EQ(outer.prev(), mode_t{0022});
      {
        test_helper::ScopedUmask inner(0007);
        EXPECT_EQ(inner.prev(), mode_t{0077});
        EXPECT_EQ(umask(0007), mode_t{0007});
      }
      EXPECT_EQ(umask(0077), mode_t{0077});
    }
    EXPECT_EQ(umask(0022), mode_t{0022});
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST(CapabilitiesHelperTest, SwitchToUnprivilegedUserWithGroups) {
  if (!test_helper::CanSwitchUids()) {
    ASSERT_FALSE(test_helper::IsStarnix())
        << "Starnix syscall test must support multi-UID switching.";
    GTEST_SKIP() << "Requires CAP_SETUID, CAP_SETGID, and multi-UID mapping.";
  }

  test_helper::ForkHelper fork_helper;
  fork_helper.RunInForkedProcess([] {
    ASSERT_TRUE(
        test_helper::SwitchToUnprivilegedUser(2000, 2001, /*keep_caps=*/false, {3000, 3001}));
    EXPECT_TRUE(test_helper::CheckResUid(2000u, 2000u, 2000u));
    EXPECT_TRUE(test_helper::CheckResGid(2001u, 2001u, 2001u));
    int ngroups = getgroups(0, nullptr);
    ASSERT_EQ(ngroups, 2);
    std::vector<gid_t> groups(static_cast<size_t>(ngroups));
    ASSERT_EQ(getgroups(ngroups, groups.data()), 2);
    EXPECT_THAT(groups, ::testing::UnorderedElementsAre(3000u, 3001u));
    EXPECT_FALSE(test_helper::HasCapabilityPermitted(CAP_SETUID));
  });

  fork_helper.RunInForkedProcess([] {
    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(2000, 2001, /*keep_caps=*/true, {4000}));
    EXPECT_TRUE(test_helper::CheckResUid(2000u, 2000u, 2000u));
    EXPECT_TRUE(test_helper::CheckResGid(2001u, 2001u, 2001u));
    int ngroups = getgroups(0, nullptr);
    ASSERT_EQ(ngroups, 1);
    gid_t group = 0;
    ASSERT_EQ(getgroups(1, &group), 1);
    EXPECT_EQ(group, 4000u);
    EXPECT_TRUE(test_helper::HasCapabilityPermitted(CAP_SETUID));
  });
  fork_helper.RunInForkedProcess([] {
    test_helper::UnsetCapabilityEffective(CAP_SETGID);
    EXPECT_FALSE(
        test_helper::SwitchToUnprivilegedUser(getuid(), getgid(), /*keep_caps=*/false, {3000}));
  });
  EXPECT_TRUE(fork_helper.WaitForChildren());
}

TEST(CapabilitiesHelperTest, KeepOnlyCapability) {
  if (!test_helper::HasCapabilityEffective(CAP_DAC_READ_SEARCH) ||
      !test_helper::HasCapabilityEffective(CAP_DAC_OVERRIDE)) {
    ASSERT_FALSE(test_helper::IsStarnix())
        << "Starnix syscall test must have CAP_DAC_READ_SEARCH and CAP_DAC_OVERRIDE.";
    GTEST_SKIP() << "Requires CAP_DAC_READ_SEARCH and CAP_DAC_OVERRIDE.";
  }

  test_helper::ForkHelper fork_helper;
  fork_helper.RunInForkedProcess([] {
    test_helper::SetCapabilityInheritable(CAP_DAC_OVERRIDE);
    test_helper::SetCapabilityInheritable(CAP_DAC_READ_SEARCH);
    test_helper::UnsetCapabilityEffective(CAP_DAC_READ_SEARCH);
    ASSERT_FALSE(test_helper::HasCapabilityEffective(CAP_DAC_READ_SEARCH));
    ASSERT_TRUE(test_helper::HasCapabilityInheritable(CAP_DAC_READ_SEARCH));

    ASSERT_NO_FATAL_FAILURE(test_helper::KeepOnlyCapability(CAP_DAC_READ_SEARCH));

    EXPECT_TRUE(test_helper::HasCapabilityEffective(CAP_DAC_READ_SEARCH));
    EXPECT_TRUE(test_helper::HasCapabilityPermitted(CAP_DAC_READ_SEARCH));
    EXPECT_FALSE(test_helper::HasCapabilityInheritable(CAP_DAC_READ_SEARCH));

    EXPECT_FALSE(test_helper::HasCapabilityEffective(CAP_DAC_OVERRIDE));
    EXPECT_FALSE(test_helper::HasCapabilityPermitted(CAP_DAC_OVERRIDE));
    EXPECT_FALSE(test_helper::HasCapabilityInheritable(CAP_DAC_OVERRIDE));
  });
  EXPECT_TRUE(fork_helper.WaitForChildren());
}

TEST(CapabilitiesHelperTest, UidMapCoversRangeAndCanSwitchUids) {
  // Single-UID `unshare -Ur` map covers only [0, 0].
  EXPECT_TRUE(test_helper::UidMapCoversRange("         0       1000          1\n", 0));
  EXPECT_FALSE(test_helper::UidMapCoversRange("         0       1000          1\n", 1));
  EXPECT_FALSE(test_helper::UidMapCoversRange("         0       1000          1\n", 65535));

  // Standard 65536-ID rootless container split across two lines covers [0, 65535], not 65536+.
  constexpr char kRootless64k[] =
      "         0       1000          1\n"
      "         1     100000      65535\n";
  EXPECT_TRUE(test_helper::UidMapCoversRange(kRootless64k, 0));
  EXPECT_TRUE(test_helper::UidMapCoversRange(kRootless64k, 1));
  EXPECT_TRUE(test_helper::UidMapCoversRange(kRootless64k, 65535));
  EXPECT_FALSE(test_helper::UidMapCoversRange(kRootless64k, 65536));
  EXPECT_FALSE(test_helper::UidMapCoversRange(kRootless64k, 1010200));

  // Unsorted and overlapping extents still merge contiguously from 0.
  constexpr char kUnsortedOverlapping[] =
      "       500     200500        600\n"
      "         0       1000        510\n";
  EXPECT_TRUE(test_helper::UidMapCoversRange(kUnsortedOverlapping, 1099));
  EXPECT_FALSE(test_helper::UidMapCoversRange(kUnsortedOverlapping, 1100));

  // Disjoint map with a gap covers only [0, 0], NOT [0, 1010200].
  constexpr char kDisjoint[] =
      "         0       1000          1\n"
      "   1010000     200000       1000\n";
  EXPECT_TRUE(test_helper::UidMapCoversRange(kDisjoint, 0));
  EXPECT_FALSE(test_helper::UidMapCoversRange(kDisjoint, 1));
  EXPECT_FALSE(test_helper::UidMapCoversRange(kDisjoint, 1010200));

  // Empty, malformed, negative, zero-length, trailing-token, non-zero-start, or partially
  // corrupted maps are rejected.
  EXPECT_FALSE(test_helper::UidMapCoversRange("", 0));
  EXPECT_FALSE(test_helper::UidMapCoversRange("invalid line\n", 0));
  EXPECT_FALSE(test_helper::UidMapCoversRange("0 1000 -1\n", 0));
  EXPECT_FALSE(test_helper::UidMapCoversRange("-1 1000 10\n", 0));
  EXPECT_FALSE(test_helper::UidMapCoversRange("0 1000 0\n", 0));
  EXPECT_FALSE(test_helper::UidMapCoversRange("1 1000 65535\n", 0));
  EXPECT_FALSE(test_helper::UidMapCoversRange("1 1000 65535\n", 1));
  EXPECT_FALSE(test_helper::UidMapCoversRange("0 1000 65536 extra\n", 0));
  EXPECT_FALSE(test_helper::UidMapCoversRange("0 1000 65536\ninvalid\n", 0));

  // Dropping capabilities makes CanSwitchUids() return false even when uid_map allows switching;
  // dropping CAP_SETUID or CAP_SETGID individually also disables CanSwitchUids(), whereas dropping
  // CAP_CHOWN alone does not.
  test_helper::ForkHelper fork_helper;
  fork_helper.RunInForkedProcess([] {
    test_helper::DropAllCapabilities();
    EXPECT_FALSE(test_helper::CanSwitchUids(0));
    EXPECT_FALSE(test_helper::CanSwitchUids(65535));
  });
  if (test_helper::CanSwitchUids(0)) {
    fork_helper.RunInForkedProcess([] {
      test_helper::UnsetCapabilityEffective(CAP_CHOWN);
      EXPECT_TRUE(test_helper::CanSwitchUids(0));
    });
    fork_helper.RunInForkedProcess([] {
      test_helper::UnsetCapabilityEffective(CAP_SETUID);
      EXPECT_FALSE(test_helper::CanSwitchUids(0));
    });
    fork_helper.RunInForkedProcess([] {
      test_helper::UnsetCapabilityEffective(CAP_SETGID);
      EXPECT_FALSE(test_helper::CanSwitchUids(0));
    });
  }
  EXPECT_TRUE(fork_helper.WaitForChildren());
}

TEST(PosixAclHelperTest, EncodeAndDecodeRoundTripAndErrors) {
  using ::posix_acl_helper::AclEntry;
  using ::posix_acl_helper::DecodeAcl;
  using ::posix_acl_helper::EncodeAcl;
  using ::posix_acl_helper::Group;
  using ::posix_acl_helper::GroupObj;
  using ::posix_acl_helper::kAclXattrVersion;
  using ::posix_acl_helper::kPermNone;
  using ::posix_acl_helper::kPermRead;
  using ::posix_acl_helper::kPermRW;
  using ::posix_acl_helper::kPermRWX;
  using ::posix_acl_helper::kPermRX;
  using ::posix_acl_helper::Mask;
  using ::posix_acl_helper::Other;
  using ::posix_acl_helper::User;
  using ::posix_acl_helper::UserObj;

  constexpr AclEntry kConstexprEntries[] = {
      UserObj(kPermRWX),    User(2000, kPermRX), GroupObj(kPermRead),
      Group(3000, kPermRW), Mask(kPermRWX),      Other(kPermNone),
  };
  const std::vector<AclEntry> entries(std::begin(kConstexprEntries), std::end(kConstexprEntries));
  std::vector<uint8_t> encoded = EncodeAcl(entries);
  ASSERT_EQ(encoded.size(),
            sizeof(posix_acl_xattr_header) + (entries.size() * sizeof(posix_acl_xattr_entry)));
  EXPECT_THAT(DecodeAcl(encoded), SyscallResultIsOk(entries));

  // Header-only v2 payload matches explicit little-endian wire bytes and decodes to empty.
  const std::vector<uint8_t> kExpectedEmptyWire = {0x02, 0x00, 0x00, 0x00};
  std::vector<uint8_t> empty_v2 = EncodeAcl({});
  ASSERT_EQ(empty_v2.size(), sizeof(posix_acl_xattr_header));
  EXPECT_EQ(empty_v2, kExpectedEmptyWire);
  EXPECT_THAT(DecodeAcl(kExpectedEmptyWire), SyscallResultIsOk(std::vector<AclEntry>{}));

  // Single named-user entry matches exact 12-byte little-endian header + entry wire layout.
  const std::vector<uint8_t> kExpectedSingleEntryWire = {
      0x02, 0x00, 0x00, 0x00,  // a_version = 2
      0x02, 0x00,              // e_tag = ACL_USER (0x0002)
      0x05, 0x00,              // e_perm = ACL_READ | ACL_EXECUTE (0x0005)
      0x78, 0x56, 0x34, 0x12,  // e_id = 0x12345678
  };
  const std::vector<AclEntry> single_entry = {User(0x12345678, kPermRX)};
  EXPECT_EQ(EncodeAcl(single_entry), kExpectedSingleEntryWire);
  EXPECT_THAT(DecodeAcl(kExpectedSingleEntryWire), SyscallResultIsOk(single_entry));

  // Unsupported version fails with EOPNOTSUPP.
  std::vector<uint8_t> wrong_version = EncodeAcl(entries, kAclXattrVersion + 1);
  EXPECT_THAT(DecodeAcl(wrong_version), SyscallResultIsErrno(EOPNOTSUPP));

  // Truncated header and non-multiple-of-entry trailing bytes fail with EINVAL.
  EXPECT_THAT(DecodeAcl({}), SyscallResultIsErrno(EINVAL));
  EXPECT_THAT(DecodeAcl({2, 0, 0}), SyscallResultIsErrno(EINVAL));
  encoded.push_back(0);
  EXPECT_THAT(DecodeAcl(encoded), SyscallResultIsErrno(EINVAL));

  // Verify `operator<<` omits `kUndefinedId`, formats defined IDs, avoids doubled `0x` with
  // `std::showbase`, and preserves caller stream format flags (`std::oct`, `std::hex`).
  {
    std::ostringstream oss;
    oss << std::oct << UserObj(kPermRWX) << ' ' << 10;
    EXPECT_EQ(oss.str(), "AclEntry{tag=0x1, perm=7} 12");
  }
  {
    std::ostringstream oss;
    oss << std::hex << std::showbase << User(2000, kPermRX) << ' ' << 26;
    EXPECT_EQ(oss.str(), "AclEntry{tag=0x2, perm=5, id=2000} 0x1a");
  }
}

TEST(TestHelperTest, ParseXattrListValidAndInvalid) {
  using ::test_helper::ParseXattrList;

  EXPECT_THAT(ParseXattrList(""), SyscallResultIsOk(std::vector<std::string>{}));
  EXPECT_THAT(ParseXattrList(std::string_view("user.a\0", 7)),
              SyscallResultIsOk(std::vector<std::string>{"user.a"}));
  EXPECT_THAT(ParseXattrList(std::string_view("user.a\0user.b\0", 14)),
              SyscallResultIsOk(std::vector<std::string>{"user.a", "user.b"}));

  // Unterminated entries fail with EINVAL.
  EXPECT_THAT(ParseXattrList("user.a"), SyscallResultIsErrno(EINVAL));
  EXPECT_THAT(ParseXattrList(std::string_view("user.a\0user.b", 13)), SyscallResultIsErrno(EINVAL));

  // Stray, leading, consecutive, or trailing empty NUL entries fail with EINVAL.
  EXPECT_THAT(ParseXattrList(std::string_view("\0", 1)), SyscallResultIsErrno(EINVAL));
  EXPECT_THAT(ParseXattrList(std::string_view("\0user.a\0", 8)), SyscallResultIsErrno(EINVAL));
  EXPECT_THAT(ParseXattrList(std::string_view("user.a\0\0user.b\0", 15)),
              SyscallResultIsErrno(EINVAL));
  EXPECT_THAT(ParseXattrList(std::string_view("user.a\0\0", 8)), SyscallResultIsErrno(EINVAL));
}

TEST(TestHelperTest, ReadXattrBufferBranches) {
  using ::test_helper::ReadXattrBuffer;

  // Initial size probe failure propagates errno without making a second call.
  {
    int calls = 0;
    auto res = ReadXattrBuffer<char>([&](char* data, size_t len) -> ssize_t {
      ++calls;
      EXPECT_EQ(data, nullptr);
      EXPECT_EQ(len, 0u);
      errno = ENODATA;
      return -1;
    });
    EXPECT_EQ(calls, 1);
    EXPECT_THAT(res, SyscallResultIsErrno(ENODATA));
  }

  // Initial zero size returns an empty vector without making a second call.
  {
    int calls = 0;
    auto res = ReadXattrBuffer<char>([&](char* data, size_t len) -> ssize_t {
      ++calls;
      EXPECT_EQ(data, nullptr);
      EXPECT_EQ(len, 0u);
      return 0;
    });
    EXPECT_EQ(calls, 1);
    EXPECT_THAT(res, SyscallResultIsOk(std::vector<char>{}));
  }

  // Second call failure propagates errno.
  {
    int calls = 0;
    auto res = ReadXattrBuffer<char>([&](char* data, size_t len) -> ssize_t {
      ++calls;
      if (calls == 1) {
        return 4;
      }
      EXPECT_NE(data, nullptr);
      EXPECT_EQ(len, 4u);
      errno = EIO;
      return -1;
    });
    EXPECT_EQ(calls, 2);
    EXPECT_THAT(res, SyscallResultIsErrno(EIO));
  }

  // Second call returning more bytes than allocated returns ERANGE.
  {
    int calls = 0;
    auto res = ReadXattrBuffer<char>([&](char* data, size_t len) -> ssize_t {
      ++calls;
      return calls == 1 ? 4 : 5;
    });
    EXPECT_EQ(calls, 2);
    EXPECT_THAT(res, SyscallResultIsErrno(ERANGE));
  }

  // Second call returning fewer bytes than allocated shrinks the returned vector.
  {
    int calls = 0;
    auto res = ReadXattrBuffer<char>([&](char* data, size_t len) -> ssize_t {
      ++calls;
      if (calls == 1) {
        return 4;
      }
      EXPECT_EQ(len, 4u);
      data[0] = 'a';
      data[1] = 'b';
      return 2;
    });
    EXPECT_EQ(calls, 2);
    EXPECT_THAT(res, SyscallResultIsOk(std::vector<char>{'a', 'b'}));
  }

  // Second call filling the exact buffer size returns the complete payload.
  {
    int calls = 0;
    auto res = ReadXattrBuffer<char>([&](char* data, size_t len) -> ssize_t {
      ++calls;
      if (calls == 1) {
        return 3;
      }
      EXPECT_EQ(len, 3u);
      data[0] = 'x';
      data[1] = 'y';
      data[2] = 'z';
      return 3;
    });
    EXPECT_EQ(calls, 2);
    EXPECT_THAT(res, SyscallResultIsOk(std::vector<char>{'x', 'y', 'z'}));
  }
}

TEST(TestHelperTest, ListXattrsRoundTripAndErrors) {
  using ::test_helper::FListXattrs;
  using ::test_helper::ListXattrs;
  using ::test_helper::LListXattrs;

  test_helper::ScopedTempFD temp_fd;
  ASSERT_TRUE(temp_fd);

  constexpr char kFirstXattr[] = "user.test_helper_list_xattrs_first";
  constexpr char kSecondXattr[] = "user.test_helper_list_xattrs_second";

  // Path and fd error propagation independent of filesystem xattr support.
  EXPECT_THAT(ListXattrs(temp_fd.name() + ".missing"), SyscallResultIsErrno(ENOENT));
  EXPECT_THAT(LListXattrs(temp_fd.name() + ".missing"), SyscallResultIsErrno(ENOENT));
  EXPECT_THAT(FListXattrs(-1), SyscallResultIsErrno(EBADF));

  // Initial listxattr / flistxattr on a fresh file (no user.* xattrs yet).
  auto initial_names = ListXattrs(temp_fd.name());
  if (initial_names.is_error() && initial_names.error_value() == EOPNOTSUPP) {
    ASSERT_FALSE(test_helper::IsStarnix()) << "Starnix tmpfs must support xattrs.";
    GTEST_SKIP() << "Host filesystem does not support xattrs.";
  }
  ASSERT_THAT(initial_names, SyscallResultIsOk());
  EXPECT_THAT(initial_names.value(), ::testing::Not(::testing::Contains(kFirstXattr)));
  auto initial_fnames = FListXattrs(temp_fd.fd());
  ASSERT_THAT(initial_fnames, SyscallResultIsOk());
  EXPECT_EQ(initial_fnames.value(), initial_names.value());

  int set_res = setxattr(temp_fd.name().c_str(), kFirstXattr, "a", 1, 0);
  if (set_res == -1 && errno == EOPNOTSUPP) {
    ASSERT_FALSE(test_helper::IsStarnix()) << "Starnix tmpfs must support user.* xattrs.";
    GTEST_SKIP() << "Host filesystem does not support user.* xattrs.";
  }
  ASSERT_THAT(set_res, SyscallSucceeds());
  ASSERT_THAT(setxattr(temp_fd.name().c_str(), kSecondXattr, "b", 1, 0), SyscallSucceeds());

  EXPECT_THAT(ListXattrs(temp_fd.name()),
              SyscallResultIsOk(::testing::IsSupersetOf({kFirstXattr, kSecondXattr})));
  EXPECT_THAT(LListXattrs(temp_fd.name()),
              SyscallResultIsOk(::testing::IsSupersetOf({kFirstXattr, kSecondXattr})));
  EXPECT_THAT(FListXattrs(temp_fd.fd()),
              SyscallResultIsOk(::testing::IsSupersetOf({kFirstXattr, kSecondXattr})));

  // LListXattrs inspects the symlink itself without following to the target's user.* xattrs.
  test_helper::ScopedTempSymlink sym(temp_fd.name().c_str());
  ASSERT_TRUE(sym);
  EXPECT_THAT(ListXattrs(sym.path()),
              SyscallResultIsOk(::testing::IsSupersetOf({kFirstXattr, kSecondXattr})));
  auto sym_xattrs = LListXattrs(sym.path());
  ASSERT_THAT(sym_xattrs, SyscallResultIsOk());
  EXPECT_THAT(sym_xattrs.value(), ::testing::Not(::testing::Contains(kFirstXattr)));
  EXPECT_THAT(sym_xattrs.value(), ::testing::Not(::testing::Contains(kSecondXattr)));
}

TEST(PosixAclHelperTest, XattrWrappersRoundTripAndErrors) {
  using ::posix_acl_helper::AclEntry;
  using ::posix_acl_helper::FGetAcl;
  using ::posix_acl_helper::FSetAcl;
  using ::posix_acl_helper::GetAcl;
  using ::posix_acl_helper::GroupObj;
  using ::posix_acl_helper::kPermNone;
  using ::posix_acl_helper::kPermRead;
  using ::posix_acl_helper::kPermRW;
  using ::posix_acl_helper::kPermRWX;
  using ::posix_acl_helper::Mask;
  using ::posix_acl_helper::Other;
  using ::posix_acl_helper::SetAcl;
  using ::posix_acl_helper::User;
  using ::posix_acl_helper::UserObj;

  test_helper::ScopedTempFD temp_fd;
  ASSERT_TRUE(temp_fd);

  constexpr char kTestXattr[] = "user.posix_acl_helper_test";
  constexpr char kEmptyXattr[] = "user.posix_acl_helper_empty";
  constexpr char kTruncatedXattr[] = "user.posix_acl_helper_truncated";

  // Path and fd error propagation independent of filesystem xattr support.
  EXPECT_THAT(SetAcl(temp_fd.name() + ".missing", kTestXattr, {}), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(FSetAcl(-1, kTestXattr, {}), SyscallFailsWithErrno(EBADF));
  EXPECT_THAT(GetAcl(temp_fd.name() + ".missing", kTestXattr), SyscallResultIsErrno(ENOENT));
  EXPECT_THAT(FGetAcl(-1, kTestXattr), SyscallResultIsErrno(EBADF));

  // Absent user.* xattr fails with ENODATA (or EOPNOTSUPP on host Linux without user.* xattrs).
  auto missing_acl = GetAcl(temp_fd.name(), kTestXattr);
  if (missing_acl.is_error() && missing_acl.error_value() == EOPNOTSUPP) {
    ASSERT_FALSE(test_helper::IsStarnix()) << "Starnix tmpfs must support user.* xattrs.";
    GTEST_SKIP() << "Host filesystem does not support user.* xattrs.";
  }
  EXPECT_THAT(missing_acl, SyscallResultIsErrno(ENODATA));
  EXPECT_THAT(FGetAcl(temp_fd.fd(), kTestXattr), SyscallResultIsErrno(ENODATA));

  const std::vector<AclEntry> entries_a = {
      UserObj(kPermRWX), User(2000, kPermRead), GroupObj(kPermNone),
      Mask(kPermRead),   Other(kPermNone),
  };
  const std::vector<AclEntry> entries_b = {
      UserObj(kPermRW),
      GroupObj(kPermRead),
      Other(kPermNone),
  };

  int set_res = SetAcl(temp_fd.name(), kTestXattr, entries_a);
  if (set_res == -1 && errno == EOPNOTSUPP) {
    ASSERT_FALSE(test_helper::IsStarnix()) << "Starnix tmpfs must support user.* xattrs.";
    GTEST_SKIP() << "Host filesystem does not support user.* xattrs.";
  }
  ASSERT_THAT(set_res, SyscallSucceeds());

  EXPECT_THAT(GetAcl(temp_fd.name(), kTestXattr), SyscallResultIsOk(entries_a));
  EXPECT_THAT(FGetAcl(temp_fd.fd(), kTestXattr), SyscallResultIsOk(entries_a));

  // Empty (0-byte) and truncated user.* xattrs exercise ReadXattrBuffer's `size == 0` path and
  // propagate DecodeAcl's EINVAL through GetAcl and FGetAcl.
  ASSERT_THAT(setxattr(temp_fd.name().c_str(), kEmptyXattr, "", 0, 0), SyscallSucceeds());
  EXPECT_THAT(GetAcl(temp_fd.name(), kEmptyXattr), SyscallResultIsErrno(EINVAL));
  EXPECT_THAT(FGetAcl(temp_fd.fd(), kEmptyXattr), SyscallResultIsErrno(EINVAL));
  ASSERT_THAT(setxattr(temp_fd.name().c_str(), kTruncatedXattr, "ab", 2, 0), SyscallSucceeds());
  EXPECT_THAT(GetAcl(temp_fd.name(), kTruncatedXattr), SyscallResultIsErrno(EINVAL));
  EXPECT_THAT(FGetAcl(temp_fd.fd(), kTruncatedXattr), SyscallResultIsErrno(EINVAL));

  // XATTR_CREATE fails with EEXIST when the xattr already exists.
  EXPECT_THAT(SetAcl(temp_fd.name(), kTestXattr, entries_b, XATTR_CREATE),
              SyscallFailsWithErrno(EEXIST));
  EXPECT_THAT(FSetAcl(temp_fd.fd(), kTestXattr, entries_b, XATTR_CREATE),
              SyscallFailsWithErrno(EEXIST));

  // FSetAcl overwrites the xattr and both GetAcl / FGetAcl observe the updated payload.
  ASSERT_THAT(FSetAcl(temp_fd.fd(), kTestXattr, entries_b), SyscallSucceeds());
  EXPECT_THAT(GetAcl(temp_fd.name(), kTestXattr), SyscallResultIsOk(entries_b));
  EXPECT_THAT(FGetAcl(temp_fd.fd(), kTestXattr), SyscallResultIsOk(entries_b));
}

TEST(CapabilitiesHelperTest, MultiCapabilityChecks) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([] {
    test_helper::DropAllCapabilities();

    testing::AssertionResult single = test_helper::HasCapabilities({CAP_SYS_ADMIN});
    EXPECT_FALSE(single);
    EXPECT_THAT(single.message(),
                testing::HasSubstr("Missing effective capability: CAP_SYS_ADMIN"));

    testing::AssertionResult multi = test_helper::HasCapabilities({CAP_SYS_ADMIN, CAP_SYS_CHROOT});
    EXPECT_FALSE(multi);
    EXPECT_THAT(
        multi.message(),
        testing::HasSubstr("Missing effective capabilities: CAP_SYS_ADMIN, CAP_SYS_CHROOT"));

    testing::AssertionResult permitted = test_helper::HasPermittedCapabilities({CAP_SYS_PTRACE});
    EXPECT_FALSE(permitted);
    EXPECT_THAT(permitted.message(),
                testing::HasSubstr("Missing permitted capability: CAP_SYS_PTRACE"));

    testing::AssertionResult newer_caps = test_helper::HasCapabilities({38, 39, 40});
    EXPECT_FALSE(newer_caps);
    EXPECT_THAT(
        newer_caps.message(),
        testing::HasSubstr(
            "Missing effective capabilities: CAP_PERFMON, CAP_BPF, CAP_CHECKPOINT_RESTORE"));

    testing::AssertionResult invalid = test_helper::HasCapabilities({-1, 9999});
    EXPECT_FALSE(invalid);
    EXPECT_THAT(invalid.message(), testing::HasSubstr("CAP(-1) (invalid), CAP(9999) (invalid)"));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_SYS_ADMIN, CAP_SYS_CHROOT}));
  ASSERT_TRUE(test_helper::HasCapabilities({CAP_SYS_ADMIN, CAP_SYS_CHROOT}));
  ASSERT_TRUE(test_helper::HasPermittedCapabilities({CAP_SYS_ADMIN, CAP_SYS_CHROOT}));

  helper.RunInForkedProcess([] {
    test_helper::UnsetCapabilityEffective(CAP_SYS_ADMIN);
    testing::AssertionResult partial =
        test_helper::HasCapabilities({CAP_SYS_ADMIN, CAP_SYS_CHROOT});
    EXPECT_FALSE(partial);
    EXPECT_THAT(partial.message(),
                testing::HasSubstr("Missing effective capability: CAP_SYS_ADMIN"));
    EXPECT_THAT(partial.message(), testing::Not(testing::HasSubstr("CAP_SYS_CHROOT")));
    EXPECT_TRUE(test_helper::HasPermittedCapabilities({CAP_SYS_ADMIN}));
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST(SkipMacrosTest, PassingConditionsShortCircuit) {
  int stream_evals = 0;
  auto count_eval = [&stream_evals] {
    ++stream_evals;
    return "should not be evaluated";
  };

  std::optional<int> present = 42;
  SKIP_UNLESS_PRIVILEGED(true) << count_eval();
  SKIP_UNLESS_PRIVILEGED(present) << count_eval();
  SKIP_UNLESS_PRIVILEGED(testing::AssertionSuccess()) << count_eval();
  EXPECT_EQ(stream_evals, 0);
}

TEST(SkipMacrosTest, SkipUnlessPrivilegedBehavior) {
  // With TEST_REQUIRE_PRIVILEGES=1, missing capabilities emit a fatal failure at the call site
  // rather than silently skipping.
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([] {
    ASSERT_THAT(setenv("TEST_REQUIRE_PRIVILEGES", "1", 1), SyscallSucceeds());
    ASSERT_TRUE(test_helper::IsPrivilegedTestEnvironment());
    test_helper::DropAllCapabilities();
    testing::TestPartResultArray results;
    bool continued = false;
    int expected_line = 0;
    {
      testing::ScopedFakeTestPartResultReporter reporter(
          testing::ScopedFakeTestPartResultReporter::INTERCEPT_ONLY_CURRENT_THREAD, &results);
      [&continued, &expected_line] {
        expected_line = __LINE__ + 1;
        SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_SYS_ADMIN, CAP_SYS_CHROOT}))
            << "extra context";
        continued = true;
      }();
    }
    EXPECT_FALSE(continued);
    ASSERT_EQ(results.size(), 1);
    const testing::TestPartResult& result = results.GetTestPartResult(0);
    EXPECT_EQ(result.type(), testing::TestPartResult::kFatalFailure);
    EXPECT_STREQ(result.file_name(), __FILE__);
    EXPECT_EQ(result.line_number(), expected_line);
    EXPECT_THAT(result.message(),
                testing::HasSubstr("Missing effective capabilities: CAP_SYS_ADMIN, CAP_SYS_CHROOT: "
                                   "extra context (privileged test runner requires precondition)"));
  });

  // With TEST_REQUIRE_PRIVILEGES unset, SKIP_UNLESS_PRIVILEGED must emit GTEST_SKIP() at the call
  // site without recording a failure.
  helper.RunInForkedProcess([] {
    ASSERT_THAT(unsetenv("TEST_REQUIRE_PRIVILEGES"), SyscallSucceeds());
    ASSERT_FALSE(test_helper::IsPrivilegedTestEnvironment());
    testing::TestPartResultArray results;
    bool continued = false;
    int expected_line = 0;
    {
      testing::ScopedFakeTestPartResultReporter reporter(
          testing::ScopedFakeTestPartResultReporter::INTERCEPT_ONLY_CURRENT_THREAD, &results);
      [&continued, &expected_line] {
        expected_line = __LINE__ + 1;
        SKIP_UNLESS_PRIVILEGED(false) << "unprivileged host skip";
        continued = true;
      }();
    }
    EXPECT_FALSE(continued);
    ASSERT_EQ(results.size(), 1);
    const testing::TestPartResult& result = results.GetTestPartResult(0);
    EXPECT_EQ(result.type(), testing::TestPartResult::kSkip);
    EXPECT_STREQ(result.file_name(), __FILE__);
    EXPECT_EQ(result.line_number(), expected_line);
    EXPECT_STREQ(result.message(), "Precondition not met: false: unprivileged host skip\n");
  });

  // Non-"1" values leave the environment lax, and an unstreamed invocation omits any trailing ": ".
  helper.RunInForkedProcess([] {
    ASSERT_THAT(setenv("TEST_REQUIRE_PRIVILEGES", "0", 1), SyscallSucceeds());
    ASSERT_FALSE(test_helper::IsPrivilegedTestEnvironment());
    testing::TestPartResultArray results;
    bool continued = false;
    int expected_line = 0;
    {
      testing::ScopedFakeTestPartResultReporter reporter(
          testing::ScopedFakeTestPartResultReporter::INTERCEPT_ONLY_CURRENT_THREAD, &results);
      [&continued, &expected_line] {
        expected_line = __LINE__ + 1;
        SKIP_UNLESS_PRIVILEGED(false);
        continued = true;
      }();
    }
    EXPECT_FALSE(continued);
    ASSERT_EQ(results.size(), 1);
    const testing::TestPartResult& result = results.GetTestPartResult(0);
    EXPECT_EQ(result.type(), testing::TestPartResult::kSkip);
    EXPECT_STREQ(result.file_name(), __FILE__);
    EXPECT_EQ(result.line_number(), expected_line);
    EXPECT_STREQ(result.message(), "Precondition not met: false\n");
  });
  EXPECT_TRUE(helper.WaitForChildren());

  // Guards the syscalls_gtest.cml environment configuration on Starnix.
  if (test_helper::IsStarnix()) {
    EXPECT_STREQ(getenv("TEST_REQUIRE_PRIVILEGES"), "1");
  }
}

TEST(TestHelperTest, SetSelfTimerSlack) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([] {
    test_helper::UnsetCapabilityEffective(CAP_SYS_NICE);

    auto get_timerslack = [] {
      return static_cast<int64_t>(syscall(SYS_prctl, PR_GET_TIMERSLACK, 0, 0, 0, 0));
    };

    int64_t initial = get_timerslack();
    ASSERT_GT(initial, 0) << strerror(errno);
    uint64_t initial_u64 = static_cast<uint64_t>(initial);
    uint64_t target = initial_u64 + 12345;

    // prctl path: set a non-default value, verify readback, and reset with 0.
    ASSERT_TRUE(test_helper::SetSelfTimerSlack(target, /*via_procfs=*/false));
    EXPECT_EQ(static_cast<uint64_t>(get_timerslack()), target);
    ASSERT_TRUE(test_helper::SetSelfTimerSlack(0, /*via_procfs=*/false));
    EXPECT_EQ(static_cast<uint64_t>(get_timerslack()), initial_u64);

    // procfs path: set a non-default value, verify readback, and reset with 0.
    if (!test_helper::SetSelfTimerSlack(target, /*via_procfs=*/true)) {
      // SetSelfTimerSlack records a failure unless /proc/self/timerslack_ns returned EROFS.
      return;
    }
    std::string contents;
    ASSERT_TRUE(files::ReadFileToString("/proc/self/timerslack_ns", &contents));
    EXPECT_EQ(contents, std::to_string(target) + "\n");
    EXPECT_EQ(static_cast<uint64_t>(get_timerslack()), target);

    ASSERT_TRUE(test_helper::SetSelfTimerSlack(0, /*via_procfs=*/true));
    ASSERT_TRUE(files::ReadFileToString("/proc/self/timerslack_ns", &contents));
    EXPECT_EQ(contents, std::to_string(initial_u64) + "\n");
    EXPECT_EQ(static_cast<uint64_t>(get_timerslack()), initial_u64);
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

}  // namespace
