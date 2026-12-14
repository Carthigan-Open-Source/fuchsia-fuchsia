// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <errno.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <signal.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <unistd.h>

#include <fbl/unique_fd.h>
#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace {

TEST(PollTest, REventsIsCleared) {
  test_helper::ScopedPipe pipe;

  struct pollfd fds[] = {{
                             .fd = pipe.ReadSide().get(),
                             .events = POLLIN,
                             .revents = 42,
                         },
                         {
                             .fd = pipe.WriteSide().get(),
                             .events = POLLOUT,
                             .revents = 42,
                         }};

  ASSERT_THAT(poll(fds, 2, 0), SyscallSucceedsWithValue(1));
  ASSERT_EQ(0, fds[0].revents);
  ASSERT_EQ(POLLOUT, fds[1].revents);
}

TEST(PollTest, UnconnectedSocket) {
  fbl::unique_fd fd(socket(PF_INET, SOCK_STREAM, 0));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);

  struct pollfd p;
  p.fd = fd.get();
  p.events = 0x7FFF;

  EXPECT_THAT(poll(&p, 1, 0), SyscallSucceedsWithValue(1));
  EXPECT_EQ(p.revents, POLLHUP | POLLWRNORM | POLLOUT);
}

// Waits until the forked child reports that it is about to block, then gives it a moment to get
// there.
void WaitForChildToBlock(test_helper::ScopedPipe &ready) {
  char token;
  ASSERT_THAT(read(ready.ReadSide().get(), &token, 1), SyscallSucceedsWithValue(1));
  usleep(100000);
}

// An interrupted `poll` that runs no signal handler must resume instead of reporting the
// interruption. Stopping and continuing the process interrupts the wait without running a handler.
TEST(PollTest, ResumesAfterStopAndContinue) {
  test_helper::ScopedPipe pipe;
  test_helper::ScopedPipe ready;

  test_helper::ForkHelper helper;
  helper.KillChildrenOnDestroy();
  pid_t child = helper.RunInForkedProcess([&] {
    SAFE_SYSCALL(write(ready.WriteSide().get(), "r", 1));

    struct pollfd p = {.fd = pipe.ReadSide().get(), .events = POLLIN, .revents = 0};
    EXPECT_THAT(poll(&p, 1, -1), SyscallSucceedsWithValue(1));
    EXPECT_EQ(p.revents & POLLIN, POLLIN);
  });
  ASSERT_THAT(child, SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(WaitForChildToBlock(ready));
  ASSERT_THAT(kill(child, SIGSTOP), SyscallSucceeds());
  usleep(50000);
  ASSERT_THAT(kill(child, SIGCONT), SyscallSucceeds());
  usleep(50000);

  EXPECT_THAT(write(pipe.WriteSide().get(), "x", 1), SyscallSucceedsWithValue(1));
  ASSERT_TRUE(helper.WaitForChildren());
}

// `ppoll` with a null timeout takes a separate path from finite timeouts and must also resume when
// interrupted without running a handler.
TEST(PollTest, PpollResumesAfterStopAndContinue) {
  test_helper::ScopedPipe pipe;
  test_helper::ScopedPipe ready;

  test_helper::ForkHelper helper;
  helper.KillChildrenOnDestroy();
  pid_t child = helper.RunInForkedProcess([&] {
    SAFE_SYSCALL(write(ready.WriteSide().get(), "r", 1));

    struct pollfd p = {.fd = pipe.ReadSide().get(), .events = POLLIN, .revents = 0};
    EXPECT_THAT(ppoll(&p, 1, nullptr, nullptr), SyscallSucceedsWithValue(1));
    EXPECT_EQ(p.revents & POLLIN, POLLIN);
  });
  ASSERT_THAT(child, SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(WaitForChildToBlock(ready));
  ASSERT_THAT(kill(child, SIGSTOP), SyscallSucceeds());
  usleep(50000);
  ASSERT_THAT(kill(child, SIGCONT), SyscallSucceeds());
  usleep(50000);

  EXPECT_THAT(write(pipe.WriteSide().get(), "x", 1), SyscallSucceedsWithValue(1));
  ASSERT_TRUE(helper.WaitForChildren());
}

// A restarted `poll` must keep its original deadline rather than starting its relative timeout
// over on every interruption.
TEST(PollTest, PreservesTimeoutOnRestart) {
  test_helper::ScopedPipe pipe;
  test_helper::ScopedPipe ready;

  test_helper::ForkHelper helper;
  helper.KillChildrenOnDestroy();
  pid_t child = helper.RunInForkedProcess([&] {
    SAFE_SYSCALL(write(ready.WriteSide().get(), "r", 1));

    struct pollfd p = {.fd = pipe.ReadSide().get(), .events = POLLIN, .revents = 0};
    EXPECT_THAT(poll(&p, 1, 200), SyscallSucceedsWithValue(0));
  });
  ASSERT_THAT(child, SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(WaitForChildToBlock(ready));
  ASSERT_THAT(kill(child, SIGSTOP), SyscallSucceeds());
  // Let the original deadline expire while the child is stopped so the restarted wait finishes
  // immediately once continued.
  usleep(200000);
  ASSERT_THAT(kill(child, SIGCONT), SyscallSucceeds());

  ASSERT_TRUE(helper.WaitForChildren());
}

// Conversely, `poll` is never resumed once a handler has run, even a handler installed with
// SA_RESTART.
TEST(PollTest, ReportsEintrWhenHandlerRuns) {
  test_helper::ScopedPipe pipe;

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    test_helper::ScopedSigAction sa(SIGALRM, [](int) {}, SA_RESTART);

    // Arming the timer just before the call keeps the signal from arriving too early.
    struct itimerval timer = {};
    timer.it_value.tv_usec = 100000;
    SAFE_SYSCALL(setitimer(ITIMER_REAL, &timer, nullptr));

    // Nothing is ever written to the pipe, so only the timer can end this wait. The timeout is a
    // backstop against hanging.
    struct pollfd p = {.fd = pipe.ReadSide().get(), .events = POLLIN, .revents = 0};
    EXPECT_THAT(poll(&p, 1, 30000), SyscallFailsWithErrno(EINTR));
  });

  ASSERT_TRUE(helper.WaitForChildren());
}

}  // namespace
