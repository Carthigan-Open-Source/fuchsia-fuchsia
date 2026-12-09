// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#include <chrono>

#include <gtest/gtest.h>

#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace {

void ExpectWaitReapsChild(int pid, unsigned int wait_flag) {
  int status = -1;
  pid_t waited = waitpid(pid, &status, wait_flag);
  EXPECT_THAT(waited, SyscallSucceedsWithValue(pid));
  if (waited != pid) {
    kill(pid, SIGKILL);
    waitpid(pid, nullptr, __WALL);
    return;
  }
  EXPECT_EQ(status, 0);
}

void WaitForRunningChildSucceeds(unsigned int wait_flag, int clone_flags) {
  test_helper::CloneHelper clone_helper;
  pid_t parent_pid = getpid();
  int pid = clone_helper.runInClonedChild(clone_flags, [parent_pid] {
    // Wait until the parent is blocked in waitpid() before exiting.
    EXPECT_TRUE(test_helper::WaitUntilBlocked(parent_pid, /*ignore_tracer=*/true));
  });
  ASSERT_GT(pid, 0);

  ExpectWaitReapsChild(pid, wait_flag);
}

void WaitForExitedChildSucceeds(unsigned int wait_flag, int clone_flags) {
  test_helper::CloneHelper clone_helper;
  int pid = clone_helper.runInClonedChild(clone_flags, test_helper::CloneHelper::doNothing);
  ASSERT_GT(pid, 0);
  EXPECT_TRUE(test_helper::WaitUntilZombie(pid));

  ExpectWaitReapsChild(pid, wait_flag);
}

void WaitForRunningChildFails(unsigned int wait_flag, int clone_flags) {
  test_helper::CloneHelper clone_helper;
  test_helper::Rendezvous exit_gate = test_helper::MakeRendezvous();
  int pid = clone_helper.runInClonedChild(clone_flags, [&exit_gate]() {
    exit_gate.poker = {};
    exit_gate.holder.hold();
  });
  ASSERT_GT(pid, 0);
  exit_gate.holder = {};

  // Probe with WNOHANG first so a bug matching the still-running child fails instead of
  // deadlocking in blocking waitpid() while the child waits on `exit_gate`.
  int nonblocking = waitpid(pid, nullptr, wait_flag | WNOHANG);
  EXPECT_THAT(nonblocking, SyscallFailsWithErrno(ECHILD));
  if (nonblocking == -1) {
    EXPECT_THAT(waitpid(pid, nullptr, wait_flag), SyscallFailsWithErrno(ECHILD));
  }

  exit_gate.poker.poke();
  int status = -1;
  EXPECT_THAT(waitpid(pid, &status, __WALL), SyscallSucceedsWithValue(pid));
  EXPECT_EQ(status, 0);
}

void WaitForExitedChildFails(unsigned int wait_flag, int clone_flags) {
  test_helper::CloneHelper clone_helper;
  int pid = clone_helper.runInClonedChild(clone_flags, test_helper::CloneHelper::doNothing);
  ASSERT_GT(pid, 0);
  EXPECT_TRUE(test_helper::WaitUntilZombie(pid));

  EXPECT_THAT(waitpid(pid, nullptr, wait_flag), SyscallFailsWithErrno(ECHILD));

  int status = -1;
  EXPECT_THAT(waitpid(pid, &status, __WALL), SyscallSucceedsWithValue(pid));
  EXPECT_EQ(status, 0);
}

}  // namespace

class WaitpidFlagsTest : public testing::Test {
 protected:
  void SetUp() override {
    sigmask_helper_.blockSignal(SIGUSR1);
    errno = 0;
  }

  void TearDown() override { sigmask_helper_.restoreSigmask(); }

  test_helper::SignalMaskHelper sigmask_helper_;
};

TEST_F(WaitpidFlagsTest, waitpidWithNoFlagsFailsWhenChildSendsNoSignal) {
  ASSERT_NO_FATAL_FAILURE(WaitForRunningChildFails(0, 0));
  ASSERT_NO_FATAL_FAILURE(WaitForExitedChildFails(0, 0));
}

TEST_F(WaitpidFlagsTest, waitpidWithCloneFlagSucceedsWhenChildSendsNoSignal) {
  ASSERT_NO_FATAL_FAILURE(WaitForRunningChildSucceeds(__WCLONE, 0));
  ASSERT_NO_FATAL_FAILURE(WaitForExitedChildSucceeds(__WCLONE, 0));
}

TEST_F(WaitpidFlagsTest, waitpidWithWallFlagSucceedsWhenChildSendsNoSignal) {
  ASSERT_NO_FATAL_FAILURE(WaitForRunningChildSucceeds(__WALL, 0));
  ASSERT_NO_FATAL_FAILURE(WaitForExitedChildSucceeds(__WALL, 0));
}

TEST_F(WaitpidFlagsTest, waitpidWithNoFlagsFailsWhenChildSendsSIGUSR1) {
  ASSERT_NO_FATAL_FAILURE(WaitForRunningChildFails(0, SIGUSR1));
  sigmask_helper_.waitForSignal(SIGUSR1);
  ASSERT_NO_FATAL_FAILURE(WaitForExitedChildFails(0, SIGUSR1));
  sigmask_helper_.waitForSignal(SIGUSR1);
}

TEST_F(WaitpidFlagsTest, waitpidWithCloneFlagSucceedsWhenChildSendsSIGUSR1) {
  ASSERT_NO_FATAL_FAILURE(WaitForRunningChildSucceeds(__WCLONE, SIGUSR1));
  sigmask_helper_.waitForSignal(SIGUSR1);
  ASSERT_NO_FATAL_FAILURE(WaitForExitedChildSucceeds(__WCLONE, SIGUSR1));
  sigmask_helper_.waitForSignal(SIGUSR1);
}

TEST_F(WaitpidFlagsTest, waitpidWithWallFlagSucceedsWhenChildSendsSIGUSR1) {
  ASSERT_NO_FATAL_FAILURE(WaitForRunningChildSucceeds(__WALL, SIGUSR1));
  sigmask_helper_.waitForSignal(SIGUSR1);
  ASSERT_NO_FATAL_FAILURE(WaitForExitedChildSucceeds(__WALL, SIGUSR1));
  sigmask_helper_.waitForSignal(SIGUSR1);
}

TEST_F(WaitpidFlagsTest, waitpidWithNoFlagsSucceedsWhenChildSendsSIGCHLD) {
  ASSERT_NO_FATAL_FAILURE(WaitForRunningChildSucceeds(0, SIGCHLD));
  ASSERT_NO_FATAL_FAILURE(WaitForExitedChildSucceeds(0, SIGCHLD));
}

TEST_F(WaitpidFlagsTest, waitpidWithCloneFlagFailsWhenChildSendsSIGCHLD) {
  ASSERT_NO_FATAL_FAILURE(WaitForRunningChildFails(__WCLONE, SIGCHLD));
  ASSERT_NO_FATAL_FAILURE(WaitForExitedChildFails(__WCLONE, SIGCHLD));
}

TEST_F(WaitpidFlagsTest, waitpidWithWallFlagSucceedsWhenChildSendsSIGCHLD) {
  ASSERT_NO_FATAL_FAILURE(WaitForRunningChildSucceeds(__WALL, SIGCHLD));
  ASSERT_NO_FATAL_FAILURE(WaitForExitedChildSucceeds(__WALL, SIGCHLD));
}

TEST_F(WaitpidFlagsTest, waitpidFailsWaitingWhenChildIsNotThreadGroupLeader) {
  constexpr int kCloneFlags = SIGCHLD | CLONE_VM | CLONE_THREAD | CLONE_SIGHAND;
  test_helper::CloneHelper clone_helper;
  int tid = clone_helper.runInClonedChild(kCloneFlags, test_helper::CloneHelper::doNothing);
  ASSERT_GT(tid, 0);
  // Wait for the cloned thread to exit and be released so waitpid() observes the post-exit state
  // and `clone_helper` can safely unmap the CLONE_VM thread's stack when the test returns.
  const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(10);
  int64_t res = 0;
  while ((res = syscall(SYS_tgkill, getpid(), tid, 0)) == 0 &&
         std::chrono::steady_clock::now() < deadline) {
    sched_yield();
  }
  ASSERT_THAT(res, SyscallFailsWithErrno(ESRCH))
      << "Timed out waiting for cloned thread " << tid << " to exit";
  EXPECT_THAT(waitpid(tid, nullptr, __WALL), SyscallFailsWithErrno(ECHILD));
}

TEST_F(WaitpidFlagsTest, waitPidStopContinue) {
  // Structure of this test:
  // - One process (the grandchild) is blocked in pause().
  // - Another process (the child) is waiting for the grandchild to change state.
  // - A third process (the main process) changes the state of the grandchild.
  test_helper::ScopedPipe pid_pipe;
  test_helper::Rendezvous stop_observed = test_helper::MakeRendezvous();

  test_helper::ForkHelper helper;
  helper.KillChildrenOnDestroy();
  pid_t child_pid = helper.RunInForkedProcess([&] {
    pid_pipe.ReadSide().reset();
    stop_observed.holder = {};

    test_helper::ForkHelper child_helper;
    child_helper.KillChildrenOnDestroy();
    pid_t parent_pid = getpid();
    pid_t grandchild_pid = child_helper.RunInForkedProcess([&] {
      pid_pipe.WriteSide().reset();
      stop_observed.poker = {};
      // Ensure the paused grandchild dies if the child exits early so the outer ForkHelper's
      // wait-all teardown cannot hang (it only SIGKILLs its direct fork). Check getppid() after
      // prctl() in case the child already exited before PR_SET_PDEATHSIG took effect.
      if (prctl(PR_SET_PDEATHSIG, SIGKILL) != 0 || getppid() != parent_pid) {
        _exit(1);
      }
      pause();
    });
    ASSERT_GT(grandchild_pid, 0);
    child_helper.ExpectSignal(SIGKILL);

    ASSERT_EQ(write(pid_pipe.WriteSide().get(), &grandchild_pid, sizeof(grandchild_pid)),
              static_cast<ssize_t>(sizeof(grandchild_pid)));
    pid_pipe.WriteSide().reset();

    int status = 0;
    // Wakes on main process's SIGSTOP. Grandchild is now waitable using WUNTRACED.
    ASSERT_THAT(waitpid(grandchild_pid, &status, WUNTRACED),
                SyscallSucceedsWithValue(grandchild_pid));
    EXPECT_TRUE(WIFSTOPPED(status));
    EXPECT_EQ(WSTOPSIG(status), SIGSTOP);

    // The same wait does not happen twice.
    ASSERT_THAT(waitpid(grandchild_pid, &status, WNOHANG | WUNTRACED), SyscallSucceedsWithValue(0));

    stop_observed.poker.poke();

    // Wakes on main process's SIGCONT.
    ASSERT_THAT(waitpid(grandchild_pid, &status, WCONTINUED | WUNTRACED),
                SyscallSucceedsWithValue(grandchild_pid));
    EXPECT_TRUE(WIFCONTINUED(status));

    // The same wait does not happen twice.
    ASSERT_THAT(waitpid(grandchild_pid, &status, WNOHANG | WCONTINUED | WUNTRACED),
                SyscallSucceedsWithValue(0));
    ASSERT_THAT(kill(grandchild_pid, SIGKILL), SyscallSucceeds());
  });
  ASSERT_GT(child_pid, 0);

  pid_pipe.WriteSide().reset();
  stop_observed.poker = {};
  pid_t grandchild_pid = 0;
  ASSERT_EQ(read(pid_pipe.ReadSide().get(), &grandchild_pid, sizeof(grandchild_pid)),
            static_cast<ssize_t>(sizeof(grandchild_pid)));
  ASSERT_GT(grandchild_pid, 0);
  // Wait until the grandchild is blocked in pause() (ensuring PR_SET_PDEATHSIG is armed before
  // SIGSTOP) and until the child is blocked in waitpid().
  ASSERT_TRUE(test_helper::WaitUntilBlocked(grandchild_pid, /*ignore_tracer=*/true));
  ASSERT_TRUE(test_helper::WaitUntilBlocked(child_pid, /*ignore_tracer=*/true));

  ASSERT_THAT(kill(grandchild_pid, SIGSTOP), SyscallSucceeds());
  ASSERT_TRUE(stop_observed.holder.hold(std::chrono::seconds(10)));
  // Wait until the child is blocked in its second waitpid() before sending SIGCONT.
  ASSERT_TRUE(test_helper::WaitUntilBlocked(child_pid, /*ignore_tracer=*/true));
  ASSERT_THAT(kill(grandchild_pid, SIGCONT), SyscallSucceeds());
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(WaitpidFlagsTest, WaitpidFailsWithEchildWhenSaNocldwaitIsSet) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([] {
    test_helper::ScopedSigAction scoped_sigchld(SIGCHLD, SIG_DFL, SA_NOCLDWAIT);

    test_helper::ScopedPipe pipe;
    test_helper::ForkHelper child_helper;
    pid_t pid = child_helper.RunInForkedProcess([&pipe] {
      pipe.ReadSide().reset();
      // Child exits immediately, closing write-end automatically.
    });
    ASSERT_GE(pid, 0);

    pipe.WriteSide().reset();

    char buf;
    ASSERT_EQ(read(pipe.ReadSide().get(), &buf, 1), 0);

    int status = 0;
    EXPECT_THAT(waitpid(pid, &status, 0), SyscallFailsWithErrno(ECHILD));
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(WaitpidFlagsTest, WaitpidFailsWithEchildWhenSigchldIsIgnored) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([] {
    test_helper::ScopedSigAction scoped_sigchld(SIGCHLD, SIG_IGN, 0);

    test_helper::ScopedPipe pipe;
    test_helper::ForkHelper child_helper;
    pid_t pid = child_helper.RunInForkedProcess([&pipe] {
      pipe.ReadSide().reset();
      // Child exits immediately, closing write-end automatically.
    });
    ASSERT_GE(pid, 0);

    pipe.WriteSide().reset();

    char buf;
    ASSERT_EQ(read(pipe.ReadSide().get(), &buf, 1), 0);

    int status = 0;
    EXPECT_THAT(waitpid(pid, &status, 0), SyscallFailsWithErrno(ECHILD));
  });
  EXPECT_TRUE(helper.WaitForChildren());
}
