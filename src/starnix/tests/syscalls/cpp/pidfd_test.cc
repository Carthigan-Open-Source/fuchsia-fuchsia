// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fcntl.h>
#include <lib/fit/defer.h>
#include <sched.h>
#include <signal.h>
#include <sys/poll.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#include <algorithm>
#include <atomic>
#include <string>
#include <thread>
#include <vector>

#include <gmock/gmock.h>
#include <gtest/gtest.h>
#include <linux/sched.h>

#include "src/lib/files/file.h"
#include "src/lib/files/path.h"
#include "src/lib/fxl/strings/string_number_conversions.h"
#include "src/starnix/tests/syscalls/cpp/capabilities_helper.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace {

// As of this writing, our sysroot's syscall.h lacks the SYS_clone3 definition.
#ifndef SYS_clone3
#if defined(__aarch64__) || defined(__x86_64__) || defined(__riscv)
#define SYS_clone3 435
#else
#error SYS_clone3 needs a definition for this architecture.
#endif
#endif

#ifndef SYS_pidfd_send_signal
#if defined(__aarch64__) || defined(__x86_64__) || defined(__riscv)
#define SYS_pidfd_send_signal 424
#else
#error SYS_pidfd_send_signal needs a definition for this architecture.
#endif
#endif

#ifndef P_PIDFD
#define P_PIDFD static_cast<idtype_t>(3)
#endif

#ifndef PIDFD_NONBLOCK
#define PIDFD_NONBLOCK 2048
#endif

pid_t ForkUsingClone3(const clone_args* cl_args, size_t size) {
  return static_cast<pid_t>(syscall(SYS_clone3, cl_args, size));
}

// Our Linux sysroot doesn't seem to have pidfd_open() and gettid().
fbl::unique_fd DoPidFdOpen(pid_t pid, unsigned int flags = 0u) {
  return fbl::unique_fd(test_helper::PidFdOpen(pid, flags));
}
fbl::unique_fd DoPidFdGetFd(int pidfd, int targetfd, unsigned int flags = 0u) {
  return fbl::unique_fd(test_helper::PidFdGetFd(pidfd, targetfd, flags));
}
pid_t DoGetTid() { return static_cast<pid_t>(syscall(SYS_gettid)); }

TEST(PidFdTest, ProcessCanBeOpened) {
  auto pid_fd = DoPidFdOpen(getpid());
  ASSERT_TRUE(pid_fd.is_valid()) << strerror(errno);
}

TEST(PidFdTest, ThreadCannotBeOpened) {
  std::thread([] {
    auto pid_fd = DoPidFdOpen(DoGetTid());
    ASSERT_FALSE(pid_fd.is_valid());
    // Both Linux and Starnix return EINVAL when trying to open a secondary thread TID without
    // PIDFD_THREAD, since pidfd_open only allows opening thread group leaders. However, newer Linux
    // kernels using the pidfs filesystem may return ENOENT instead. Accept both to be compatible
    // with different host kernels.
    EXPECT_THAT(errno, testing::AnyOf(EINVAL, ENOENT));
  }).join();
}

TEST(PidFdTest, CanPollProcessExit) {
  test_helper::Rendezvous exit_gate = test_helper::MakeRendezvous();

  test_helper::ForkHelper helper;
  helper.KillChildrenOnDestroy();
  pid_t pid = helper.RunInForkedProcess(
      [holder = std::move(exit_gate.holder)]() mutable { holder.hold(); });
  ASSERT_GT(pid, 0);

  auto pid_fd = DoPidFdOpen(pid);
  ASSERT_TRUE(pid_fd.is_valid()) << strerror(errno);

  // Verify that poll does not return POLLIN while the process is running.
  pollfd pfd = {.fd = pid_fd.get(), .events = POLLIN};
  ASSERT_EQ(poll(&pfd, 1, 0), 0);

  // Verify that poll returns POLLIN when the process stops running.
  {
    // Do not let SIGCHLD interrupt our poll() call.
    test_helper::SignalMaskHelper signal_mask_helper;
    signal_mask_helper.blockSignal(SIGCHLD);

    exit_gate.poker.poke();
    ASSERT_EQ(poll(&pfd, 1, -1), 1);
    EXPECT_EQ(pfd.revents, POLLIN);
  }

  // Verify that poll returns POLLIN even if the wait starts after the process has exited.
  ASSERT_EQ(HANDLE_EINTR(poll(&pfd, 1, -1)), 1);
  EXPECT_EQ(pfd.revents, POLLIN);

  pid_fd.reset();
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST(PidFdTest, PollWaitsForSecondaryThreadsToo) {
  test_helper::Rendezvous exit_gate = test_helper::MakeRendezvous();

  test_helper::ForkHelper helper;
  helper.KillChildrenOnDestroy();
  pid_t pid = helper.RunInForkedProcess([holder = std::move(exit_gate.holder)]() mutable {
    std::thread([holder = std::move(holder)]() mutable { holder.hold(); }).detach();

    // Immediately exit the main thread, leaving the secondary thread running.
    syscall(SYS_exit, 0);
  });
  ASSERT_GT(pid, 0);

  // Wait for the main thread to exit.
  ASSERT_TRUE(test_helper::WaitUntilZombie(pid));

  // Open a pidfd using the main thread's pid.
  auto pid_fd = DoPidFdOpen(pid);
  ASSERT_TRUE(pid_fd.is_valid()) << strerror(errno);

  // Verify that poll does not return POLLIN even after the main thread exited,
  // if a secondary thread is still running.
  pollfd pfd = {.fd = pid_fd.get(), .events = POLLIN};
  ASSERT_EQ(poll(&pfd, 1, 500), 0);

  // Verify that poll returns POLLIN when the secondary thread stops running.
  exit_gate.poker.poke();
  ASSERT_EQ(HANDLE_EINTR(poll(&pfd, 1, -1)), 1);
  EXPECT_EQ(pfd.revents, POLLIN);

  pid_fd.reset();
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST(PidFdTest, PidFdOpenAfterZombification) {
  struct clone_args ca = {};
  ca.flags = CLONE_PIDFD;
  ca.exit_signal = SIGCHLD;  // Needed in order to wait on the child.

  // Ask for a PID FD through which the child process can be observed.
  fbl::unique_fd pid_fd;
  ca.pidfd = reinterpret_cast<uint64_t>(pid_fd.reset_and_get_address());

  auto child_pid = ForkUsingClone3(&ca, sizeof(ca));
  ASSERT_THAT(child_pid, SyscallSucceeds());
  if (child_pid == 0) {
    _exit(0);
  }
  auto reap_child = fit::defer([child_pid] {
    int wait_status = 0;
    EXPECT_THAT(HANDLE_EINTR(waitpid(child_pid, &wait_status, 0)),
                SyscallSucceedsWithValue(child_pid));
  });

  ASSERT_TRUE(pid_fd.is_valid());

  // Use the `pid_fd` to wait for the child to exit, becoming a zombie.
  pollfd pfd{.fd = pid_fd.get(), .events = POLLIN};
  ASSERT_THAT(HANDLE_EINTR(poll(&pfd, 1, -1)), SyscallSucceedsWithValue(1));

  // Connect a new PID-FD, which should be immediately in the signalled state.
  auto new_pid_fd = DoPidFdOpen(child_pid);
  ASSERT_TRUE(new_pid_fd.is_valid()) << strerror(errno);
  pfd = {.fd = new_pid_fd.get(), .events = POLLIN};
  EXPECT_THAT(HANDLE_EINTR(poll(&pfd, 1, 0)), SyscallSucceedsWithValue(1));

  // Verify that the zombie child can be queried with waitid using the new PID-FD.
  siginfo_t info = {};
  ASSERT_THAT(HANDLE_EINTR(waitid(P_PIDFD, new_pid_fd.get(), &info, WEXITED | WNOWAIT)),
              SyscallSucceeds());
  EXPECT_EQ(info.si_pid, child_pid);
}

TEST(PidFdTest, PidFdSendSignal) {
  fbl::unique_fd pid_fd(DoPidFdOpen(getpid()));
  ASSERT_TRUE(pid_fd.is_valid()) << strerror(errno);

  test_helper::SignalMaskHelper signal_mask_helper;
  signal_mask_helper.blockSignal(SIGTERM);

  ASSERT_THAT(syscall(SYS_pidfd_send_signal, pid_fd.get(), SIGTERM, nullptr, 0), SyscallSucceeds());

  siginfo_t info = {};
  ASSERT_EQ(signal_mask_helper.timedWaitForSignal(SIGTERM, 5000, &info), SIGTERM);
  EXPECT_EQ(info.si_signo, SIGTERM);
  EXPECT_EQ(info.si_code, SI_USER);
}

TEST(PidFdTest, PidFdSendSiginfo) {
  fbl::unique_fd pid_fd(DoPidFdOpen(getpid()));
  ASSERT_TRUE(pid_fd.is_valid()) << strerror(errno);

  test_helper::SignalMaskHelper signal_mask_helper;
  signal_mask_helper.blockSignal(SIGTERM);

  siginfo_t info_send = {};
  info_send.si_signo = SIGTERM;
  info_send.si_code = SI_USER;
  ASSERT_THAT(syscall(SYS_pidfd_send_signal, pid_fd.get(), SIGTERM, &info_send, 0),
              SyscallSucceeds());

  siginfo_t info_recv = {};
  ASSERT_EQ(signal_mask_helper.timedWaitForSignal(SIGTERM, 5000, &info_recv), SIGTERM);
  EXPECT_EQ(info_recv.si_signo, SIGTERM);
  EXPECT_EQ(info_recv.si_code, SI_USER);
}

TEST(PidFdTest, PidFdSendSiginfoMismatchedSignoFails) {
  fbl::unique_fd pid_fd(DoPidFdOpen(getpid()));
  ASSERT_TRUE(pid_fd.is_valid()) << strerror(errno);

  siginfo_t info_send = {};
  info_send.si_signo = SIGUSR1;  // signo is different from the signal number passed to the syscall
  info_send.si_code = SI_USER;
  ASSERT_THAT(syscall(SYS_pidfd_send_signal, pid_fd.get(), SIGTERM, &info_send, 0),
              SyscallFailsWithErrno(EINVAL));

  info_send.si_signo = 0;
  ASSERT_THAT(syscall(SYS_pidfd_send_signal, pid_fd.get(), SIGTERM, &info_send, 0),
              SyscallFailsWithErrno(EINVAL));
}

TEST(PidFdTest, PidFdSendSignalInvalidFlagsFails) {
  fbl::unique_fd pid_fd(DoPidFdOpen(getpid()));
  ASSERT_THAT(pid_fd.get(), SyscallSucceeds());

  EXPECT_THAT(syscall(SYS_pidfd_send_signal, pid_fd.get(), SIGTERM, nullptr, 1),
              SyscallFailsWithErrno(EINVAL));
}

TEST(PidFdTest, PidFdSendSiginfoInvalidAddressFails) {
  fbl::unique_fd pid_fd(DoPidFdOpen(getpid()));
  ASSERT_THAT(pid_fd.get(), SyscallSucceeds());

  EXPECT_THAT(
      syscall(SYS_pidfd_send_signal, pid_fd.get(), SIGTERM, reinterpret_cast<void*>(0x1), 0),
      SyscallFailsWithErrno(EFAULT));
}

TEST(PidFdTest, PidFdSendSignalZeroSignal) {
  fbl::unique_fd pid_fd(DoPidFdOpen(getpid()));
  ASSERT_THAT(pid_fd.get(), SyscallSucceeds());

  EXPECT_THAT(syscall(SYS_pidfd_send_signal, pid_fd.get(), 0, nullptr, 0), SyscallSucceeds());

  siginfo_t info_send = {};
  info_send.si_signo = 0;
  info_send.si_code = SI_USER;
  EXPECT_THAT(syscall(SYS_pidfd_send_signal, pid_fd.get(), 0, &info_send, 0), SyscallSucceeds());

  info_send.si_signo = SIGCHLD;
  EXPECT_THAT(syscall(SYS_pidfd_send_signal, pid_fd.get(), 0, &info_send, 0),
              SyscallFailsWithErrno(EINVAL));
}

std::string GetExecChildBinaryPath() {
  return test_helper::GetTestResourcePath("procfs_test_exec_child");
}

// Verify that polling a pidfd across execve does not wake up prematurely.
TEST(PidFdTest, PidFdPollAcrossExecve) {
  test_helper::ForkHelper helper;
  test_helper::ScopedPipe child_stdin;
  test_helper::ScopedPipe child_stdout;
  test_helper::Rendezvous exec_ready = test_helper::MakeRendezvous();

  pid_t pid = helper.RunInForkedProcess([&child_stdin, &child_stdout, &exec_ready]() mutable {
    SAFE_SYSCALL(dup2(child_stdin.ReadSide().get(), STDIN_FILENO));
    child_stdin.ReadSide().reset();
    child_stdin.WriteSide().reset();

    SAFE_SYSCALL(dup2(child_stdout.WriteSide().get(), STDOUT_FILENO));
    child_stdout.ReadSide().reset();
    child_stdout.WriteSide().reset();

    // Wait until the parent has opened the pidfd.
    exec_ready.holder.hold();

    std::string binary_path = GetExecChildBinaryPath();
    char* const argv[] = {const_cast<char*>(binary_path.c_str()), nullptr};
    SAFE_SYSCALL(execve(binary_path.c_str(), argv, nullptr));
    _exit(127);
  });

  child_stdin.ReadSide().reset();
  child_stdout.WriteSide().reset();

  auto pid_fd = DoPidFdOpen(pid);
  ASSERT_TRUE(pid_fd.is_valid()) << strerror(errno);

  // Trigger execve.
  exec_ready.poker.poke();

  // Wait for the exec'd process to start running and indicate readiness via stdout.
  char buf[5] = {};
  ASSERT_THAT(HANDLE_EINTR(read(child_stdout.ReadSide().get(), buf, sizeof(buf))),
              SyscallSucceedsWithValue(sizeof(buf)));
  EXPECT_STREQ(buf, "poke");

  // At this point, execve has completed and the child process is alive, waiting on stdin.
  // Verify that poll does not return POLLIN while the child process is still alive.
  pollfd pfd = {.fd = pid_fd.get(), .events = POLLIN};
  EXPECT_THAT(HANDLE_EINTR(poll(&pfd, 1, 0)), SyscallSucceedsWithValue(0));

  // Verify that waitid with WNOHANG reports no state change.
  siginfo_t info = {};
  ASSERT_THAT(HANDLE_EINTR(waitid(P_PIDFD, pid_fd.get(), &info, WEXITED | WNOHANG)),
              SyscallSucceedsWithValue(0));
  EXPECT_EQ(info.si_pid, 0);

  // Close the child stdin pipe to signal the exec'd process to exit.
  child_stdin.WriteSide().reset();

  // Wait for the child to exit via pidfd polling.
  ASSERT_THAT(HANDLE_EINTR(poll(&pfd, 1, 5000)), SyscallSucceedsWithValue(1));
  EXPECT_EQ(pfd.revents, POLLIN);

  // Reap the child using waitid on the pidfd.
  memset(&info, 0, sizeof(info));
  ASSERT_THAT(HANDLE_EINTR(waitid(P_PIDFD, pid_fd.get(), &info, WEXITED)), SyscallSucceeds());
  EXPECT_EQ(info.si_pid, pid);
  EXPECT_EQ(info.si_code, CLD_EXITED);
  EXPECT_EQ(info.si_status, 0);

  ASSERT_TRUE(helper.WaitForChildren());
}

// Verify that a zombie process can be reaped via waitid on its pidfd.
TEST(PidFdTest, ReapZombieViaPidFd) {
  test_helper::ForkHelper helper;
  helper.ExpectExitValue(42);

  pid_t pid = helper.RunInForkedProcess([] { _exit(42); });

  // Wait until the child has exited and become a zombie without reaping it.
  siginfo_t info = {};
  ASSERT_THAT(HANDLE_EINTR(waitid(P_PID, pid, &info, WEXITED | WNOWAIT)), SyscallSucceeds());
  EXPECT_EQ(info.si_pid, pid);

  // Open a pidfd for the zombie process.
  auto pid_fd = DoPidFdOpen(pid);
  ASSERT_TRUE(pid_fd.is_valid()) << strerror(errno);

  // A pidfd for a zombie process must be immediately readable.
  pollfd pfd = {.fd = pid_fd.get(), .events = POLLIN};
  EXPECT_THAT(HANDLE_EINTR(poll(&pfd, 1, 0)), SyscallSucceedsWithValue(1));
  EXPECT_EQ(pfd.revents, POLLIN);

  // Reap the zombie process using waitid on the pidfd without WNOWAIT.
  memset(&info, 0, sizeof(info));
  ASSERT_THAT(HANDLE_EINTR(waitid(P_PIDFD, pid_fd.get(), &info, WEXITED)), SyscallSucceeds());
  EXPECT_EQ(info.si_pid, pid);
  EXPECT_EQ(info.si_code, CLD_EXITED);
  EXPECT_EQ(info.si_status, 42);

  // Verify that the child process was reaped. A subsequent wait must fail with ECHILD.
  int wait_status = 0;
  EXPECT_THAT(HANDLE_EINTR(waitpid(pid, &wait_status, WNOHANG)), SyscallFailsWithErrno(ECHILD));

  ASSERT_TRUE(helper.WaitForChildren());
}

// Verify that waitid with WNOHANG clears siginfo_t when no child changed state.
TEST(PidFdTest, WaitidWNOHANGZeroesSiginfo) {
  test_helper::ForkHelper helper;
  test_helper::Rendezvous sync = test_helper::MakeRendezvous();

  pid_t pid = helper.RunInForkedProcess([holder = std::move(sync.holder)]() mutable {
    // Keep the child blocked until the parent finishes inspecting waitid.
    holder.hold();
    _exit(0);
  });

  auto pid_fd = DoPidFdOpen(pid);
  ASSERT_TRUE(pid_fd.is_valid()) << strerror(errno);

  // Under Linux, when WNOHANG is specified and no child changed state,
  // waitid succeeds and zeroes siginfo_t (setting si_pid to 0).
  siginfo_t info;
  memset(&info, 0xFF, sizeof(info));
  ASSERT_THAT(HANDLE_EINTR(waitid(P_PIDFD, pid_fd.get(), &info, WEXITED | WNOHANG)),
              SyscallSucceedsWithValue(0));
  EXPECT_EQ(info.si_pid, 0);
  EXPECT_EQ(info.si_signo, 0);

  // Also test with a non-blocking pidfd.
  fbl::unique_fd nonblock_pid_fd = DoPidFdOpen(pid, PIDFD_NONBLOCK);
  if (nonblock_pid_fd.is_valid()) {
    memset(&info, 0xFF, sizeof(info));
    ASSERT_THAT(HANDLE_EINTR(waitid(P_PIDFD, nonblock_pid_fd.get(), &info, WEXITED | WNOHANG)),
                SyscallSucceedsWithValue(0));
    EXPECT_EQ(info.si_pid, 0);
    EXPECT_EQ(info.si_signo, 0);
  }

  // Also test with P_PID.
  memset(&info, 0xFF, sizeof(info));
  ASSERT_THAT(HANDLE_EINTR(waitid(P_PID, pid, &info, WEXITED | WNOHANG)),
              SyscallSucceedsWithValue(0));
  EXPECT_EQ(info.si_pid, 0);
  EXPECT_EQ(info.si_signo, 0);

  // Unblock child and wait for the child to exit.
  sync.poker.poke();
  ASSERT_TRUE(helper.WaitForChildren());
}

// Verify that opening a reaped process returns ESRCH rather than EINVAL.
TEST(PidFdTest, ReapedProcessCannotBeOpened) {
  test_helper::ForkHelper helper;
  pid_t pid = helper.RunInForkedProcess([] { _exit(0); });
  ASSERT_TRUE(helper.WaitForChildren());

  auto pid_fd = DoPidFdOpen(pid);
  ASSERT_FALSE(pid_fd.is_valid());
  EXPECT_EQ(errno, ESRCH);
}

// Opens pidfds for processes that are concurrently exiting. Creating a pidfd
// looks up the target's process entry and the drop notifier of its memory
// manager, both of which are torn down by the exit, so the lookup and the
// teardown must never observe each other half-updated and a pidfd taken before
// the exit must still report it.
TEST(PidFdTest, ConcurrentExitAndPidFdOpenRace) {
  const unsigned int kReaderCount = std::clamp(std::thread::hardware_concurrency(), 2u, 4u);
  constexpr int kIterations = 50;
  constexpr int kPollTimeoutMs = 10000;

  std::atomic<bool> stop{false};
  // The most recently forked child, or 0 before the first fork. Readers skip 0
  // so that every result below describes a child racing through exit.
  std::atomic<pid_t> latest_pid{0};
  std::atomic<int> unexpected{0};
  std::atomic<int> unexpected_errno{0};

  std::vector<std::thread> readers;
  readers.reserve(kReaderCount);
  for (unsigned int i = 0; i < kReaderCount; ++i) {
    readers.emplace_back([&] {
      while (!stop.load(std::memory_order_relaxed)) {
        pid_t pid = latest_pid.load(std::memory_order_relaxed);
        if (pid == 0) {
          sched_yield();
          continue;
        }

        fbl::unique_fd fd = DoPidFdOpen(pid);
        if (!fd.is_valid() && errno != ESRCH && errno != EINVAL) {
          // A pidfd lookup on an exiting or reaped process may return ESRCH or
          // EINVAL (if the freed PID was recycled or observed during teardown).
          // Any other error indicates an unexpected failure.
          unexpected_errno.store(errno, std::memory_order_relaxed);
          unexpected.fetch_add(1, std::memory_order_relaxed);
        }
      }
    });
  }

  // The readers capture stack state by reference, so they have to be stopped on
  // every path out of here, including an ASSERT below returning early.
  auto join_readers = fit::defer([&] {
    stop.store(true, std::memory_order_relaxed);
    for (auto& t : readers) {
      t.join();
    }
  });

  for (int i = 0; i < kIterations; ++i) {
    int clone_pidfd = -1;
    clone_args args = {
        .flags = CLONE_PIDFD,
        .pidfd = reinterpret_cast<uint64_t>(&clone_pidfd),
        .exit_signal = SIGCHLD,
    };
    pid_t pid = ForkUsingClone3(&args, sizeof(args));
    ASSERT_THAT(pid, SyscallSucceeds());
    if (pid == 0) {
      sched_yield();
      _exit(0);
    }
    auto reap_child = fit::defer([&latest_pid, pid] {
      latest_pid.store(0, std::memory_order_relaxed);
      EXPECT_THAT(HANDLE_EINTR(waitpid(pid, nullptr, 0)), SyscallSucceedsWithValue(pid));
    });

    // Taken while the child was still alive, so it is not subject to the race.
    fbl::unique_fd pidfd(clone_pidfd);
    ASSERT_TRUE(pidfd.is_valid());

    // Published only now, so that a reader that fails to open a pidfd for this
    // pid is racing with an exit rather than with the fork.
    latest_pid.store(pid, std::memory_order_relaxed);

    fbl::unique_fd racing_pidfd_1 = DoPidFdOpen(pid);
    fbl::unique_fd racing_pidfd_2 = DoPidFdOpen(pid);

    // Clear latest_pid and reap the child so readers do not race on an already-reaped PID.
    reap_child.call();

    // A pidfd left unsignalled here means the monitor missed the teardown it
    // was waiting for.
    pollfd pfd = {.fd = pidfd.get(), .events = POLLIN};
    ASSERT_THAT(HANDLE_EINTR(poll(&pfd, 1, kPollTimeoutMs)), SyscallSucceedsWithValue(1))
        << "pidfd never reported the exit of child " << pid << " (iteration " << i << ")";
    ASSERT_EQ(static_cast<uint32_t>(pfd.revents) & static_cast<uint32_t>(POLLIN),
              static_cast<uint32_t>(POLLIN));
  }

  join_readers.call();

  EXPECT_EQ(unexpected.load(), 0) << "pidfd_open() failed " << unexpected.load()
                                  << " time(s) with an unreachable error, last: "
                                  << strerror(unexpected_errno.load()) << " ("
                                  << unexpected_errno.load() << ")";
}

TEST(PidFdTest, PidFdGetFdSelfAndValidation) {
  constexpr char kPayload[] = "pidfd-getfd-self";
  constexpr int kUnusedFd = 9999;

  fbl::unique_fd memfd(test_helper::MemFdCreate("pidfd_getfd_self", 0));
  ASSERT_TRUE(memfd.is_valid()) << strerror(errno);
  ASSERT_THAT(HANDLE_EINTR(write(memfd.get(), kPayload, sizeof(kPayload) - 1)),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(kPayload) - 1)));
  ASSERT_THAT(fcntl(memfd.get(), F_GETFD), SyscallSucceedsWithValue(0));

  fbl::unique_fd opath_fd(open("/", O_PATH));
  ASSERT_TRUE(opath_fd.is_valid()) << strerror(errno);

  fbl::unique_fd closed_fd(test_helper::MemFdCreate("pidfd_getfd_closed", 0));
  ASSERT_TRUE(closed_fd.is_valid()) << strerror(errno);

  // Open `pidfd` before closing `closed_fd` so `pidfd_open()` does not reuse `closed_raw_fd`.
  fbl::unique_fd pidfd = DoPidFdOpen(getpid());
  ASSERT_TRUE(pidfd.is_valid()) << strerror(errno);

  int closed_raw_fd = closed_fd.release();
  ASSERT_THAT(close(closed_raw_fd), SyscallSucceeds());

  // Non-zero flags return EINVAL.
  EXPECT_THAT(test_helper::PidFdGetFd(pidfd.get(), memfd.get(), 1), SyscallFailsWithErrno(EINVAL));

  // Passing a non-pidfd as `pidfd`, or an invalid/closed `targetfd`, returns EBADF.
  EXPECT_THAT(test_helper::PidFdGetFd(memfd.get(), memfd.get(), 0), SyscallFailsWithErrno(EBADF));
  EXPECT_THAT(test_helper::PidFdGetFd(pidfd.get(), kUnusedFd, 0), SyscallFailsWithErrno(EBADF));
  EXPECT_THAT(test_helper::PidFdGetFd(pidfd.get(), closed_raw_fd, 0), SyscallFailsWithErrno(EBADF));

  // `O_PATH` descriptors can be duplicated, preserving `O_PATH` and setting `FD_CLOEXEC`.
  fbl::unique_fd dup_opath = DoPidFdGetFd(pidfd.get(), opath_fd.get());
  ASSERT_TRUE(dup_opath.is_valid()) << strerror(errno);
  EXPECT_NE(dup_opath.get(), opath_fd.get());
  EXPECT_THAT(fcntl(dup_opath.get(), F_GETFD), SyscallSucceedsWithValue(FD_CLOEXEC));
  int dup_opath_flags = fcntl(dup_opath.get(), F_GETFL);
  ASSERT_THAT(dup_opath_flags, SyscallSucceeds());
  EXPECT_EQ(static_cast<unsigned int>(dup_opath_flags) & static_cast<unsigned int>(O_PATH),
            static_cast<unsigned int>(O_PATH));
  char opath_byte = 0;
  EXPECT_THAT(read(dup_opath.get(), &opath_byte, 1), SyscallFailsWithErrno(EBADF));

  // Self-process duplication succeeds, sets FD_CLOEXEC only on the duplicate, and shares contents.
  fbl::unique_fd dup_fd = DoPidFdGetFd(pidfd.get(), memfd.get());
  ASSERT_TRUE(dup_fd.is_valid()) << strerror(errno);
  EXPECT_NE(dup_fd.get(), memfd.get());
  EXPECT_THAT(fcntl(dup_fd.get(), F_GETFD), SyscallSucceedsWithValue(FD_CLOEXEC));
  EXPECT_THAT(fcntl(memfd.get(), F_GETFD), SyscallSucceedsWithValue(0));

  char buf[sizeof(kPayload)] = {};
  ASSERT_THAT(HANDLE_EINTR(pread(dup_fd.get(), buf, sizeof(kPayload) - 1, 0)),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(kPayload) - 1)));
  EXPECT_STREQ(buf, kPayload);
}

TEST(PidFdTest, PidFdGetFdDumpableEnforcement) {
  if (!test_helper::IsStarnix() && !test_helper::CanSwitchUids()) {
    GTEST_SKIP() << "Requires ability to switch to an unprivileged UID/GID.";
  }

  constexpr uid_t kUid = 65533;
  constexpr gid_t kGid = 65534;
  constexpr char kPayload[] = "pidfd-getfd-child";
  constexpr int kUnusedFd = 9999;

  test_helper::ForkHelper outer_helper;
  outer_helper.RunInForkedProcess([&] {
    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(kUid, kGid));
    ASSERT_THAT(prctl(PR_SET_DUMPABLE, 1), SyscallSucceeds());

    test_helper::ScopedPipe fd_pipe;
    test_helper::Rendezvous make_nondumpable = test_helper::MakeRendezvous();
    test_helper::Rendezvous nondumpable_ready = test_helper::MakeRendezvous();
    test_helper::Rendezvous exit_gate = test_helper::MakeRendezvous();

    test_helper::ForkHelper child_helper;
    child_helper.KillChildrenOnDestroy();
    pid_t child_pid = child_helper.RunInForkedProcess([&] {
      fd_pipe.ReadSide().reset();
      make_nondumpable.poker = {};
      nondumpable_ready.holder = {};
      exit_gate.poker = {};
      fbl::unique_fd memfd(test_helper::MemFdCreate("pidfd_getfd_child", 0));
      ASSERT_TRUE(memfd.is_valid()) << strerror(errno);
      ASSERT_THAT(HANDLE_EINTR(write(memfd.get(), kPayload, sizeof(kPayload) - 1)),
                  SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(kPayload) - 1)));

      int target_fd = memfd.get();
      ASSERT_THAT(HANDLE_EINTR(write(fd_pipe.WriteSide().get(), &target_fd, sizeof(target_fd))),
                  SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(target_fd))));
      fd_pipe.WriteSide().reset();

      make_nondumpable.holder.hold();
      ASSERT_THAT(prctl(PR_SET_DUMPABLE, 0), SyscallSucceeds());
      nondumpable_ready.poker.poke();
      exit_gate.holder.hold();
    });
    fd_pipe.WriteSide().reset();
    make_nondumpable.holder = {};
    nondumpable_ready.poker = {};
    exit_gate.holder = {};

    int target_fd = -1;
    ASSERT_THAT(HANDLE_EINTR(read(fd_pipe.ReadSide().get(), &target_fd, sizeof(target_fd))),
                SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(target_fd))));
    ASSERT_GE(target_fd, 0);

    fbl::unique_fd pidfd = DoPidFdOpen(child_pid);
    ASSERT_TRUE(pidfd.is_valid()) << strerror(errno);

    // Same-UID dumpable child: duplication succeeds with FD_CLOEXEC.
    fbl::unique_fd dup_fd = DoPidFdGetFd(pidfd.get(), target_fd);
    ASSERT_TRUE(dup_fd.is_valid()) << strerror(errno);
    EXPECT_THAT(fcntl(dup_fd.get(), F_GETFD), SyscallSucceedsWithValue(FD_CLOEXEC));
    char buf[sizeof(kPayload)] = {};
    ASSERT_THAT(HANDLE_EINTR(pread(dup_fd.get(), buf, sizeof(kPayload) - 1, 0)),
                SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(kPayload) - 1)));
    EXPECT_STREQ(buf, kPayload);
    dup_fd.reset();

    // Once the child sets PR_SET_DUMPABLE=0, pidfd_getfd fails with EPERM for both open and
    // unopened descriptors.
    make_nondumpable.poker.poke();
    nondumpable_ready.holder.hold();
    EXPECT_THAT(test_helper::PidFdGetFd(pidfd.get(), target_fd, 0), SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(test_helper::PidFdGetFd(pidfd.get(), kUnusedFd, 0), SyscallFailsWithErrno(EPERM));

    exit_gate.poker.poke();
    ASSERT_TRUE(child_helper.WaitForChildren());
  });
  ASSERT_TRUE(outer_helper.WaitForChildren());
}

TEST(PidFdTest, PidFdGetFdCrossUidDenied) {
  if (!test_helper::IsStarnix() && !test_helper::CanSwitchUids()) {
    GTEST_SKIP() << "Requires ability to switch to distinct unprivileged UIDs/GIDs.";
  }

  constexpr uid_t kTargetUid = 65532;
  constexpr gid_t kTargetGid = 65532;
  constexpr uid_t kCallerUid = 65533;
  constexpr gid_t kCallerGid = 65533;

  test_helper::ScopedPipe fd_pipe;
  test_helper::Rendezvous exit_gate = test_helper::MakeRendezvous();

  test_helper::ForkHelper helper;
  helper.KillChildrenOnDestroy();
  pid_t target_pid = helper.RunInForkedProcess([&] {
    fd_pipe.ReadSide().reset();
    exit_gate.poker = {};
    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(kTargetUid, kTargetGid));
    ASSERT_THAT(prctl(PR_SET_DUMPABLE, 1), SyscallSucceeds());

    fbl::unique_fd memfd(test_helper::MemFdCreate("pidfd_getfd_other_uid", 0));
    ASSERT_TRUE(memfd.is_valid()) << strerror(errno);
    int target_fd = memfd.get();
    ASSERT_THAT(HANDLE_EINTR(write(fd_pipe.WriteSide().get(), &target_fd, sizeof(target_fd))),
                SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(target_fd))));
    fd_pipe.WriteSide().reset();
    exit_gate.holder.hold();
  });
  fd_pipe.WriteSide().reset();
  exit_gate.holder = {};

  int target_fd = -1;
  ASSERT_THAT(HANDLE_EINTR(read(fd_pipe.ReadSide().get(), &target_fd, sizeof(target_fd))),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(target_fd))));
  ASSERT_GE(target_fd, 0);

  test_helper::ForkHelper caller_helper;
  caller_helper.OnlyWaitForForkedChildren();
  caller_helper.RunInForkedProcess([&] {
    exit_gate.poker = {};
    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(kCallerUid, kCallerGid));

    fbl::unique_fd pidfd = DoPidFdOpen(target_pid);
    ASSERT_TRUE(pidfd.is_valid()) << strerror(errno);
    EXPECT_THAT(test_helper::PidFdGetFd(pidfd.get(), target_fd, 0), SyscallFailsWithErrno(EPERM));
  });
  ASSERT_TRUE(caller_helper.WaitForChildren());

  exit_gate.poker.poke();
  ASSERT_TRUE(helper.WaitForChildren());
}

}  // namespace
