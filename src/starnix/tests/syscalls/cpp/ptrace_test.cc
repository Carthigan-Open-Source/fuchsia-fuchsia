// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <elf.h>
#include <errno.h>
#include <fcntl.h>
#include <lib/fit/defer.h>
#include <poll.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/ptrace.h>
#include <sys/resource.h>
#include <sys/signalfd.h>
#include <sys/uio.h>
#include <sys/user.h>
#include <sys/wait.h>
#include <syscall.h>
#include <time.h>
#include <unistd.h>

#include <atomic>
#include <initializer_list>
#include <latch>
#include <thread>

#include <linux/prctl.h>
#include <linux/sched.h>

#include "src/lib/fxl/strings/string_printf.h"

#if defined(__riscv)
#include <asm/ptrace.h>
#endif  // __riscv

#include <gtest/gtest.h>
#include <linux/capability.h>

#include "src/lib/files/file.h"
#include "src/lib/files/path.h"
#include "src/starnix/tests/syscalls/cpp/capabilities_helper.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

constexpr int kOriginalSigno = SIGUSR1;
constexpr int kInjectedSigno = SIGUSR2;
constexpr int kInjectedErrno = EIO;

namespace {

TEST(PtraceTest, SetSigInfo) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  pid_t child_pid = helper.RunInForkedProcess([] {
    struct sigaction sa = {};
    sa.sa_sigaction = +[](int sig, siginfo_t *info, void *ucontext) {
      if (sig != kInjectedSigno) {
        _exit(1);
      }
      if (info->si_errno != kInjectedErrno) {
        _exit(2);
      }
      _exit(0);
    };

    sa.sa_flags = SA_SIGINFO | SA_RESTART;
    ASSERT_EQ(sigemptyset(&sa.sa_mask), 0);
    sigaction(kInjectedSigno, &sa, nullptr);
    sigaction(kOriginalSigno, &sa, nullptr);

    ASSERT_EQ(ptrace(PTRACE_TRACEME, 0, 0, 0), 0);
    raise(kOriginalSigno);
    _exit(3);
  });

  int status;
  ASSERT_EQ(child_pid, waitpid(child_pid, &status, 0));
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == kOriginalSigno) << " status " << status;

  siginfo_t siginfo = {};
  ASSERT_EQ(ptrace(PTRACE_GETSIGINFO, child_pid, 0, &siginfo), 0)
      << "ptrace failed with error " << strerror(errno);
  ASSERT_EQ(kOriginalSigno, siginfo.si_signo);
  ASSERT_EQ(SI_TKILL, siginfo.si_code);

  // Replace the signal with kInjectedSigno, and check that the child exits
  // with kInjectedSigno, indicating that signal injection was successful.
  siginfo.si_signo = kInjectedSigno;
  siginfo.si_errno = kInjectedErrno;
  ASSERT_EQ(ptrace(PTRACE_SETSIGINFO, child_pid, 0, &siginfo), 0);
  ASSERT_EQ(ptrace(PTRACE_DETACH, child_pid, 0, kInjectedSigno), 0);
}

#ifndef PTRACE_EVENT_STOP  // Not defined in every libc
#define PTRACE_EVENT_STOP 128
#endif

TEST(PtraceTest, InterruptAfterListen) {
  volatile int child_should_spin = 1;
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  pid_t child_pid = helper.RunInForkedProcess([&child_should_spin] {
    const struct timespec req = {.tv_sec = 0, .tv_nsec = 1000};
    while (child_should_spin) {
      nanosleep(&req, nullptr);
    }
    _exit(0);
  });

  // In parent process.
  ASSERT_NE(child_pid, 0);

  ASSERT_EQ(ptrace(PTRACE_SEIZE, child_pid, 0, 0), 0);
  int status;
  ASSERT_EQ(waitpid(child_pid, &status, WNOHANG), 0);

  // Stop the child with PTRACE_INTERRUPT.
  ASSERT_EQ(ptrace(PTRACE_INTERRUPT, child_pid, 0, 0), 0);
  ASSERT_EQ(waitpid(child_pid, &status, 0), child_pid);
  ASSERT_EQ(SIGTRAP | (PTRACE_EVENT_STOP << 8), status >> 8);

  ASSERT_EQ(ptrace(PTRACE_POKEDATA, child_pid, &child_should_spin, 0), 0) << strerror(errno);

  // Send SIGSTOP to the child, then resume it, allowing it to proceed to
  // signal-delivery-stop.
  ASSERT_EQ(kill(child_pid, SIGSTOP), 0);
  ASSERT_EQ(ptrace(PTRACE_CONT, child_pid, 0, 0), 0);
  ASSERT_EQ(waitpid(child_pid, &status, 0), child_pid);
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP) << " status " << status;

  // Move out of signal-delivery-stop and deliver the SIGSTOP.
  ASSERT_EQ(ptrace(PTRACE_CONT, child_pid, 0, SIGSTOP), 0);
  ASSERT_EQ(waitpid(child_pid, &status, 0), child_pid);
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP)
      << "status = " << status << " WIFSTOPPED = " << WIFSTOPPED(status)
      << " WSTOPSIG = " << WSTOPSIG(status);

  ASSERT_EQ(SIGSTOP | (PTRACE_EVENT_STOP << 8), status >> 8);

  // Restart the child, but don't let it execute. Child continues to deliver
  // notifications of when it gets stop / continue signals.  This allows a
  // normal SIGCONT signal to be sent to a child to restart it, rather than
  // having the tracer restart it.  The tracer can then detect the SIGCONT.
  ASSERT_EQ(ptrace(PTRACE_LISTEN, child_pid, 0, 0), 0);

  // "If the tracee was already stopped by a signal and PTRACE_LISTEN was sent
  // to it, the tracee stops with PTRACE_EVENT_STOP and WSTOPSIG(status) returns
  // the stop signal."
  ASSERT_EQ(ptrace(PTRACE_INTERRUPT, child_pid, 0, 0), 0);
  ASSERT_EQ(waitpid(child_pid, &status, 0), child_pid);
  ASSERT_EQ(SIGSTOP | (PTRACE_EVENT_STOP << 8), status >> 8);

  // Allow the tracer to proceed normally.
  ASSERT_EQ(ptrace(PTRACE_CONT, child_pid, 0, 0), 0) << strerror(errno);
}

// None of this seems to be defined in our x64 and ARM sysroots.
#ifndef PTRACE_GET_SYSCALL_INFO
#define PTRACE_GET_SYSCALL_INFO 0x420e
#define PTRACE_SYSCALL_INFO_NONE 0
#define PTRACE_SYSCALL_INFO_ENTRY 1
#define PTRACE_SYSCALL_INFO_EXIT 2
#define PTRACE_SYSCALL_INFO_SECCOMP 3

struct ptrace_syscall_info {
  uint8_t op;
  uint8_t pad[3];
  uint32_t arch;
  uint64_t instruction_pointer;
  uint64_t stack_pointer;
  union {
    struct {
      uint64_t nr;
      uint64_t args[6];
    } entry;
    struct {
      int64_t rval;
      uint8_t is_error;
    } exit;
    struct {
      uint64_t nr;
      uint64_t args[6];
      uint32_t ret_data;
    } seccomp;
  };
};
#else
// In our RISC-V sysroot, this is called __ptrace_syscall_info
using ptrace_syscall_info = __ptrace_syscall_info;
#endif

constexpr int kMaxSyscallSteps = 20;

// Steps the tracee with PTRACE_SYSCALL until it stops at a syscall-enter stop matching
// one of the syscall numbers in `target_syscalls`.
//
// Standard libraries and runtime instrumentation can execute hidden intermediate syscalls
// (e.g. during raise(), signal masking, or thread setup), so this skips past uninteresting
// syscall stops until the expected syscall entry is reached.
//
// Assumes the tracee is already stopped and PTRACE_O_TRACESYSGOOD is enabled.
void StepToSyscallEntry(pid_t tracee_pid, std::initializer_list<uint64_t> target_syscalls) {
  for (int i = 0; i < kMaxSyscallSteps; ++i) {
    // Continue the tracee until the next syscall entry or exit.
    ASSERT_THAT(ptrace(PTRACE_SYSCALL, tracee_pid, 0, 0), SyscallSucceeds());
    int status;
    ASSERT_EQ(tracee_pid, waitpid(tracee_pid, &status, 0));
    ASSERT_TRUE(WIFSTOPPED(status))
        << "Tracee exited unexpectedly (status: " << status << ") before reaching target syscall.";
    ASSERT_EQ(WSTOPSIG(status), SIGTRAP | 0x80)
        << "Expected syscall stop (SIGTRAP | 0x80), got signal: " << WSTOPSIG(status);

    ptrace_syscall_info info;
    ASSERT_GT(ptrace(static_cast<enum __ptrace_request>(PTRACE_GET_SYSCALL_INFO), tracee_pid,
                     sizeof(info), &info),
              0)
        << strerror(errno);

    if (info.op == PTRACE_SYSCALL_INFO_ENTRY) {
      for (uint64_t target : target_syscalls) {
        if (info.entry.nr == target) {
          return;
        }
      }
    }
  }
  FAIL() << "Did not reach any target syscall within " << kMaxSyscallSteps << " steps.";
}

TEST(PtraceTest, TraceSyscall) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  pid_t child_pid = helper.RunInForkedProcess([] {
    ASSERT_EQ(ptrace(PTRACE_TRACEME, 0, 0, 0), 0);
    raise(SIGSTOP);
    struct timespec req = {.tv_sec = 0, .tv_nsec = 0};
    nanosleep(&req, nullptr);
  });

  int status;
  ASSERT_EQ(child_pid, waitpid(child_pid, &status, 0));
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP) << " status " << status;
  ASSERT_EQ(0, ptrace(PTRACE_SETOPTIONS, child_pid, 0, PTRACE_O_TRACESYSGOOD))
      << "error " << strerror(errno);

  ptrace_syscall_info info;
  const int kExpectedNoneSize =
      reinterpret_cast<uint8_t *>(&info.entry) - reinterpret_cast<uint8_t *>(&info);
  const int kExpectedEntrySize =
      reinterpret_cast<uint8_t *>(&info.entry.args[6]) - reinterpret_cast<uint8_t *>(&info);
  const int kExpectedExitSize =
      reinterpret_cast<uint8_t *>(&info.exit.is_error + 1) - reinterpret_cast<uint8_t *>(&info);

  // We are not at a syscall entry
  ASSERT_EQ(ptrace(static_cast<enum __ptrace_request>(PTRACE_GET_SYSCALL_INFO), child_pid,
                   sizeof(ptrace_syscall_info), &info),
            kExpectedNoneSize);
  ASSERT_EQ(info.op, PTRACE_SYSCALL_INFO_NONE);

  ASSERT_NO_FATAL_FAILURE(StepToSyscallEntry(child_pid, {__NR_clock_nanosleep, __NR_nanosleep}));

  // We are now at a syscall entry
  ASSERT_EQ(ptrace(static_cast<enum __ptrace_request>(PTRACE_GET_SYSCALL_INFO), child_pid,
                   sizeof(ptrace_syscall_info), &info),
            kExpectedEntrySize);
  ASSERT_EQ(info.op, PTRACE_SYSCALL_INFO_ENTRY);

  // Step to syscall exit
  ASSERT_EQ(ptrace(PTRACE_SYSCALL, child_pid, 0, 0), 0);
  ASSERT_EQ(child_pid, waitpid(child_pid, &status, 0));
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == (SIGTRAP | 0x80))
      << "WIFSTOPPED(status) " << WIFSTOPPED(status) << " WSTOPSIG(status) " << WSTOPSIG(status);

  // We are now at a syscall exit
  ASSERT_EQ(ptrace(static_cast<enum __ptrace_request>(PTRACE_GET_SYSCALL_INFO), child_pid,
                   sizeof(ptrace_syscall_info), &info),
            kExpectedExitSize);
  ASSERT_EQ(info.op, PTRACE_SYSCALL_INFO_EXIT);
  ASSERT_EQ(info.exit.rval, 0);
  ASSERT_EQ(info.exit.is_error, 0);

  ASSERT_EQ(ptrace(PTRACE_CONT, child_pid, 0, 0), 0);
}

TEST(PtraceTest, FailedSyscallRequestLeavesSyscallTracingOff) {
  test_helper::ScopedPipe exit_pipe;

  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.KillChildrenOnDestroy();
  pid_t child_pid = helper.RunInForkedProcess([&exit_pipe] {
    exit_pipe.WriteSide().reset();
    char c = 0;
    ASSERT_THAT(HANDLE_EINTR(read(exit_pipe.ReadSide().get(), &c, 1)), SyscallSucceedsWithValue(0));
  });
  exit_pipe.ReadSide().reset();

  // PTRACE_SEIZE attaches without stopping the tracee.
  ASSERT_THAT(ptrace(PTRACE_SEIZE, child_pid, nullptr, PTRACE_O_TRACESYSGOOD), SyscallSucceeds());

  // PTRACE_SYSCALL fails on a running tracee, and must not turn on syscall tracing.
  EXPECT_THAT(ptrace(PTRACE_SYSCALL, child_pid, nullptr, nullptr), SyscallFails());

  // Unblock the tracee, which must exit without a syscall-stop.
  exit_pipe.WriteSide().reset();
  EXPECT_TRUE(helper.WaitForChild(child_pid).determined_result);
}

// Forks a tracee that blocks reading from `exit_pipe` until its write side is closed, seizes it
// with PTRACE_O_TRACESYSGOOD, and leaves it in signal-delivery-stop with syscall tracing still on.
void ForkTraceeStoppedWithSyscallTracingOn(test_helper::ForkHelper &helper,
                                           test_helper::ScopedPipe &exit_pipe, pid_t *tracee_pid) {
  test_helper::Rendezvous tracee_ready = test_helper::MakeRendezvous();
  pid_t child_pid = helper.RunInForkedProcess([&exit_pipe,
                                               ready = std::move(tracee_ready.poker)]() mutable {
    exit_pipe.WriteSide().reset();
    ready.poke();
    char c = 0;
    ASSERT_THAT(HANDLE_EINTR(read(exit_pipe.ReadSide().get(), &c, 1)), SyscallSucceedsWithValue(0));
  });
  *tracee_pid = child_pid;
  exit_pipe.ReadSide().reset();

  // Newer glibc versions keep all signals blocked in a forked child until fork() is about to
  // return. Seize the tracee only once fork() has returned in it, so that the SIGWINCH sent below
  // isn't blocked.
  tracee_ready.holder.hold();

  ASSERT_THAT(ptrace(PTRACE_SEIZE, child_pid, nullptr, PTRACE_O_TRACESYSGOOD), SyscallSucceeds());
  ASSERT_THAT(ptrace(PTRACE_INTERRUPT, child_pid, nullptr, nullptr), SyscallSucceeds());
  int status = 0;
  ASSERT_THAT(waitpid(child_pid, &status, 0), SyscallSucceedsWithValue(child_pid));
  ASSERT_EQ(status >> 8, SIGTRAP | (PTRACE_EVENT_STOP << 8)) << "status " << status;

  // With SIGWINCH pending, a tracee resumed with PTRACE_SYSCALL stops to deliver it before it
  // makes another syscall, so syscall tracing is still on at that stop.
  ASSERT_THAT(kill(child_pid, SIGWINCH), SyscallSucceeds());
  ASSERT_THAT(ptrace(PTRACE_SYSCALL, child_pid, nullptr, nullptr), SyscallSucceeds());
  ASSERT_THAT(waitpid(child_pid, &status, 0), SyscallSucceedsWithValue(child_pid));
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGWINCH) << "status " << status;
}

TEST(PtraceTest, ContTurnsOffSyscallTracing) {
  test_helper::ScopedPipe exit_pipe;

  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.KillChildrenOnDestroy();
  pid_t child_pid = -1;
  ASSERT_NO_FATAL_FAILURE(ForkTraceeStoppedWithSyscallTracingOn(helper, exit_pipe, &child_pid));

  // PTRACE_CONT turns syscall tracing off, so the unblocked tracee exits without a syscall-stop.
  ASSERT_THAT(ptrace(PTRACE_CONT, child_pid, nullptr, nullptr), SyscallSucceeds());
  exit_pipe.WriteSide().reset();
  EXPECT_TRUE(helper.WaitForChild(child_pid).determined_result);
}

TEST(PtraceTest, DetachTurnsOffSyscallTracing) {
  test_helper::ScopedPipe exit_pipe;

  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.KillChildrenOnDestroy();
  pid_t child_pid = -1;
  ASSERT_NO_FATAL_FAILURE(ForkTraceeStoppedWithSyscallTracingOn(helper, exit_pipe, &child_pid));

  // PTRACE_DETACH turns syscall tracing off, so the next tracer doesn't inherit it. Seized again,
  // the unblocked tracee exits without a syscall-stop.
  ASSERT_THAT(ptrace(PTRACE_DETACH, child_pid, nullptr, nullptr), SyscallSucceeds());
  ASSERT_THAT(ptrace(PTRACE_SEIZE, child_pid, nullptr, PTRACE_O_TRACESYSGOOD), SyscallSucceeds());
  exit_pipe.WriteSide().reset();
  EXPECT_TRUE(helper.WaitForChild(child_pid).determined_result);
}

TEST(PtraceTest, TracerExitTurnsOffSyscallTracing) {
  test_helper::ScopedPipe exit_pipe;
  test_helper::Rendezvous tracee_ready = test_helper::MakeRendezvous();

  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.KillChildrenOnDestroy();
  pid_t tracee_pid = helper.RunInForkedProcess([&exit_pipe,
                                                ready = std::move(tracee_ready.poker)]() mutable {
    exit_pipe.WriteSide().reset();
    // Allow a tracer that is not an ancestor.
    SAFE_SYSCALL(prctl(PR_SET_PTRACER, PR_SET_PTRACER_ANY, 0, 0, 0));
    ready.poke();
    char c = 0;
    ASSERT_THAT(HANDLE_EINTR(read(exit_pipe.ReadSide().get(), &c, 1)), SyscallSucceedsWithValue(0));
  });
  exit_pipe.ReadSide().reset();
  tracee_ready.holder.hold();

  // The first tracer resumes the tracee into read() with PTRACE_SYSCALL, and exits while the tracee
  // is blocked there with syscall tracing on.
  pid_t tracer_pid = helper.RunInForkedProcess([&exit_pipe, tracee_pid] {
    exit_pipe.WriteSide().reset();
    ASSERT_THAT(ptrace(PTRACE_SEIZE, tracee_pid, nullptr, PTRACE_O_TRACESYSGOOD),
                SyscallSucceeds());
    ASSERT_THAT(ptrace(PTRACE_INTERRUPT, tracee_pid, nullptr, nullptr), SyscallSucceeds());
    int status = 0;
    ASSERT_THAT(waitpid(tracee_pid, &status, 0), SyscallSucceedsWithValue(tracee_pid));
    ASSERT_EQ(status >> 8, SIGTRAP | (PTRACE_EVENT_STOP << 8)) << "status " << status;
    ASSERT_NO_FATAL_FAILURE(StepToSyscallEntry(tracee_pid, {__NR_read}));
    ASSERT_THAT(ptrace(PTRACE_SYSCALL, tracee_pid, nullptr, nullptr), SyscallSucceeds());
  });
  ASSERT_TRUE(helper.WaitForChild(tracer_pid).determined_result);

  // The exiting tracer detached the tracee, so it can be traced again. Unblocked, it must exit
  // without stopping at the exit of read().
  ASSERT_THAT(ptrace(PTRACE_SEIZE, tracee_pid, nullptr, nullptr), SyscallSucceeds());
  exit_pipe.WriteSide().reset();
  EXPECT_TRUE(helper.WaitForChild(tracee_pid).determined_result);
}

static constexpr int kUnmaskedSignal = SIGUSR1;
static constexpr int kERESTARTSYS = 512;

#ifdef __x86_64__

// Linux has internal errnos that capture the circumstances when an interrupted
// syscall should restart rather than return.  These are ordinarily invisible to
// the user - the syscall is either restarted, or the internal errno is replaced
// by EINTR.  However, ptrace can detect them on ptrace-syscall-exit.
void TraceSyscallWithRestartWithCall(int call, long arg0, long arg1, long arg2, long arg3,
                                     int expected_errno) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.ExpectSignal(SIGKILL);
  pid_t child_pid = helper.RunInForkedProcess([call, arg0, arg1, arg2, arg3] {
    struct sigaction sa = {};
    sa.sa_handler = [](int signo) {};
    ASSERT_EQ(sigfillset(&sa.sa_mask), 0);
    ASSERT_EQ(sigaction(kUnmaskedSignal, &sa, nullptr), 0);
    ASSERT_EQ(sigprocmask(SIG_UNBLOCK, &sa.sa_mask, nullptr), 0);

    ASSERT_EQ(ptrace(PTRACE_TRACEME, 0, 0, 0), 0);
    raise(SIGSTOP);

    // When the following syscalls are interrupted, errno should be some weird
    // internal errno (expected_errno above).  This means that the syscall will
    // return -1 if it is interrupted by a signal that has a user handler.
    ASSERT_EQ(-1, syscall(call, arg0, arg1, arg2, arg3));
    ASSERT_EQ(EINTR, errno) << strerror(errno);
  });

  int status;
  ASSERT_EQ(child_pid, waitpid(child_pid, &status, 0));
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP)
      << "status = " << status << " WIFSTOPPED = " << WIFSTOPPED(status)
      << " WSTOPSIG = " << WSTOPSIG(status);

  struct user_regs_struct regs = {};
  int count = 0;
  do {
    // Suppress the SIGSTOP and wait for the child to enter syscall-enter-stop
    // for the given syscall.  Repeat this in case we're using a libc where
    // raise() makes a syscall after sending the signal.
    ASSERT_EQ(ptrace(PTRACE_SYSCALL, child_pid, 0, 0), 0);
    ASSERT_EQ(waitpid(child_pid, &status, 0), child_pid);
    ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGTRAP) << " status " << status;

    ASSERT_EQ(ptrace(PTRACE_GETREGS, child_pid, 0, &regs), 0);
    count += 1;
  } while (static_cast<int>(regs.orig_rax) != call && count < 100);
  ASSERT_EQ(call, static_cast<int>(regs.orig_rax));
  ASSERT_EQ(-ENOSYS, static_cast<int>(regs.rax));

  // Resume the child with PTRACE_SYSCALL and expect it to block in the syscall.
  ASSERT_EQ(ptrace(PTRACE_SYSCALL, child_pid, 0, 0), 0);
  ASSERT_TRUE(test_helper::WaitUntilBlocked(child_pid, true));
  ASSERT_EQ(waitpid(child_pid, &status, WNOHANG), 0);

  // Send the child kUnmaskedSignal, causing it to return the given errno and enter
  // syscall-exit-stop from the syscall.
  ASSERT_EQ(kill(child_pid, kUnmaskedSignal), 0);
  ASSERT_EQ(waitpid(child_pid, &status, 0), child_pid);
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGTRAP) << " status " << status;

  ASSERT_EQ(ptrace(PTRACE_GETREGS, child_pid, 0, &regs), 0);
  ASSERT_EQ(call, static_cast<int>(regs.orig_rax));
  ASSERT_EQ(-expected_errno, static_cast<int>(regs.rax));

  kill(child_pid, SIGKILL);
  ptrace(PTRACE_DETACH, child_pid, 0, 0);
}

static constexpr int ERESTARTNOHAND = 514;
static constexpr int ERESTART_RESTARTBLOCK = 516;

TEST(PtraceTest, TraceSyscallWithRestart_pause) {
  ASSERT_NO_FATAL_FAILURE(TraceSyscallWithRestartWithCall(SYS_pause, 0, 0, 0, 0, ERESTARTNOHAND));
}

TEST(PtraceTest, TraceSyscallWithRestart_nanosleep) {
  const struct timespec req = {.tv_sec = 10, .tv_nsec = 0};
  ASSERT_NO_FATAL_FAILURE(TraceSyscallWithRestartWithCall(
      SYS_nanosleep, reinterpret_cast<long>(&req), 0, 0, 0, ERESTART_RESTARTBLOCK));
}

TEST(PtraceTest, TraceSyscallWithRestart_rt_sigsuspend) {
  sigset_t sigset;
  ASSERT_EQ(0, sigfillset(&sigset));
  ASSERT_EQ(0, sigdelset(&sigset, kUnmaskedSignal));
  ASSERT_NO_FATAL_FAILURE(
      TraceSyscallWithRestartWithCall(SYS_rt_sigsuspend, reinterpret_cast<long>(&sigset),
                                      sizeof(unsigned long), 0, 0, ERESTARTNOHAND));
}

TEST(PtraceTest, TraceSyscallWithRestart_ppoll) {
  struct timespec req = {.tv_sec = 10, .tv_nsec = 0};
  ASSERT_NO_FATAL_FAILURE(TraceSyscallWithRestartWithCall(
      SYS_ppoll, 0, 0, reinterpret_cast<long>(&req), 0, ERESTARTNOHAND));
}

TEST(PtraceTest, PokeUser) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  constexpr long kStartPattern = 0xabababab;
  constexpr long kEndPattern = 0xcdcdcdcd;

  pid_t child_pid = helper.RunInForkedProcess([kEndPattern] {
    ASSERT_EQ(ptrace(PTRACE_TRACEME, 0, 0, 0), 0);
    long output;

    asm volatile("movq %0, %%rdi"
                 :  // No output
                 : "r"(kStartPattern));
    // Use kill explicitly because we check the syscall argument register below.
    kill(getpid(), SIGSTOP);

    asm volatile("movq %%rdi, %0" : "=r"(output));
    ASSERT_EQ(output, kEndPattern);
  });

  ASSERT_NE(child_pid, 0);

  // Wait for the child to send itself SIGSTOP and enter signal-delivery-stop.
  int status;
  ASSERT_EQ(waitpid(child_pid, &status, 0), child_pid);
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP) << " status " << status;

  ASSERT_EQ(0,
            ptrace(PTRACE_POKEUSER, child_pid, offsetof(struct user_regs_struct, rdi), kEndPattern))
      << strerror(errno);

  ASSERT_EQ(0, ptrace(PTRACE_DETACH, child_pid, 0, SIGCONT));
}

#endif  // __x86_64__

// Pokes a caller-saved scratch register that is neither a syscall argument used by read() nor
// the syscall number/return register. Callee-saved registers must not be used here: libc's
// syscall wrappers may keep live values in them across the syscall instruction (e.g. glibc on
// aarch64 holds a TLS pointer in x19 across `svc`), so clobbering them crashes the tracee.
void PokeScratchRegister(pid_t tracee_pid, unsigned long val) {
  struct user_regs_struct regs = {};
  struct iovec iov = {.iov_base = &regs, .iov_len = sizeof(regs)};
  ASSERT_THAT(ptrace(PTRACE_GETREGSET, tracee_pid, NT_PRSTATUS, &iov), SyscallSucceeds());
#if defined(__x86_64__)
  regs.r10 = val;
#elif defined(__aarch64__)
  regs.regs[12] = val;
#elif defined(__riscv)
  regs.t0 = val;
#else
#error "Unsupported architecture"
#endif
  ASSERT_THAT(ptrace(PTRACE_SETREGSET, tracee_pid, NT_PRSTATUS, &iov), SyscallSucceeds());
}

void AssertPokeLanded(pid_t tracee_pid, unsigned long expected) {
  struct user_regs_struct regs = {};
  struct iovec iov = {.iov_base = &regs, .iov_len = sizeof(regs)};
  ASSERT_THAT(ptrace(PTRACE_GETREGSET, tracee_pid, NT_PRSTATUS, &iov), SyscallSucceeds());
#if defined(__x86_64__)
  ASSERT_EQ(expected, static_cast<unsigned long>(regs.r10));
#elif defined(__aarch64__)
  ASSERT_EQ(expected, static_cast<unsigned long>(regs.regs[12]));
#elif defined(__riscv)
  ASSERT_EQ(expected, static_cast<unsigned long>(regs.t0));
#else
#error "Unsupported architecture"
#endif
}

// These tests validate that a tracer modifying registers at syscall-enter/exit must not disturb the
// kernel's saved copy of the syscall number or arguments.
class PtracePokePreservesRestartTest : public ::testing::Test {
 protected:
  void SetUp() override {
    helper_.OnlyWaitForForkedChildren();

    int fds[2];
    SAFE_SYSCALL(pipe(fds));
    child_read_fd_ = fds[0];
    read_fd_ = fbl::unique_fd(fds[0]);
    write_fd_ = fbl::unique_fd(fds[1]);

    child_pid_ = helper_.RunInForkedProcess([this] {
      write_fd_.reset();

      struct sigaction sa = {};
      sa.sa_handler = [](int) {};
      sa.sa_flags = SA_RESTART;
      ASSERT_THAT(sigaction(kUnmaskedSignal, &sa, nullptr), SyscallSucceeds());

      ASSERT_THAT(ptrace(PTRACE_TRACEME, 0, 0, 0), SyscallSucceeds());
      raise(SIGSTOP);

      char c = 0;
      ASSERT_THAT(read(read_fd_.get(), &c, 1), SyscallSucceedsWithValue(1));
      ASSERT_EQ('x', c);
    });
    read_fd_.reset();

    // Wait for the initial SIGSTOP.
    int status;
    ASSERT_EQ(waitpid(child_pid_, &status, 0), child_pid_);
    ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP)
        << "status = " << status << " WIFSTOPPED = " << WIFSTOPPED(status)
        << " WSTOPSIG = " << WSTOPSIG(status);

    ASSERT_THAT(ptrace(PTRACE_SETOPTIONS, child_pid_, 0, PTRACE_O_TRACESYSGOOD), SyscallSucceeds());
    ASSERT_NO_FATAL_FAILURE(StepToSyscallEntry(child_pid_, {SYS_read}));

    // At this point, the child is syscall-enter-stopped for read().
  }

  void PokeScratchRegister(unsigned long val) {
    ASSERT_NO_FATAL_FAILURE(::PokeScratchRegister(child_pid_, val));
  }

  void AssertPokeLanded(unsigned long expected) {
    ASSERT_NO_FATAL_FAILURE(::AssertPokeLanded(child_pid_, expected));
  }

  void AssertSyscallRestartRegisters() {
    struct user_regs_struct regs = {};
    struct iovec iov = {.iov_base = &regs, .iov_len = sizeof(regs)};
    ASSERT_THAT(ptrace(PTRACE_GETREGSET, child_pid_, NT_PRSTATUS, &iov), SyscallSucceeds());
#if defined(__x86_64__)
    ASSERT_EQ(SYS_read, static_cast<int>(regs.orig_rax));
    ASSERT_EQ(-kERESTARTSYS, static_cast<int>(regs.rax));
    ASSERT_EQ(child_read_fd_, static_cast<int>(regs.rdi));
#elif defined(__aarch64__)
    ASSERT_EQ(-kERESTARTSYS, static_cast<long>(regs.regs[0]));
#elif defined(__riscv)
    ASSERT_EQ(-kERESTARTSYS, static_cast<long>(regs.a0));
#else
#error "Unsupported architecture"
#endif
  }

  void TearDown() override {
    if (child_pid_ > 0) {
      ptrace(PTRACE_DETACH, child_pid_, 0, 0);
      write_fd_.reset();
      EXPECT_TRUE(helper_.WaitForChildren());
    }
  }

  test_helper::ForkHelper helper_;
  pid_t child_pid_ = -1;
  [[maybe_unused]] int child_read_fd_ = -1;
  fbl::unique_fd read_fd_;
  fbl::unique_fd write_fd_;
};

TEST_F(PtracePokePreservesRestartTest, PokeAtSyscallEnter) {
  // Poke a register so that the kernel marks the snapshot as dirty.
  ASSERT_NO_FATAL_FAILURE(PokeScratchRegister(0xabcd));

  // Allow the tracee to block on read().
  ASSERT_THAT(ptrace(PTRACE_SYSCALL, child_pid_, 0, 0), SyscallSucceeds());
  ASSERT_TRUE(test_helper::WaitUntilBlocked(child_pid_, true));

  ASSERT_THAT(kill(child_pid_, kUnmaskedSignal), SyscallSucceeds());

  // The kernel unblocks read() with internal -ERESTARTSYS. Before delivering the signal, the tracee
  // stops at syscall-exit-stop.
  int status;
  ASSERT_EQ(waitpid(child_pid_, &status, 0), child_pid_);
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == (SIGTRAP | 0x80)) << " status " << status;

  ASSERT_NO_FATAL_FAILURE(AssertPokeLanded(0xabcd));
  // Check that the read() is able to be restarted.
  ASSERT_NO_FATAL_FAILURE(AssertSyscallRestartRegisters());

  ASSERT_THAT(ptrace(PTRACE_DETACH, child_pid_, 0, 0), SyscallSucceeds());
  ASSERT_THAT(write(write_fd_.get(), "x", 1), SyscallSucceedsWithValue(1));
}

TEST_F(PtracePokePreservesRestartTest, PokeAtSyscallExit) {
  // Allow the tracee to block on read().
  ASSERT_THAT(ptrace(PTRACE_SYSCALL, child_pid_, 0, 0), SyscallSucceeds());
  ASSERT_TRUE(test_helper::WaitUntilBlocked(child_pid_, true));

  ASSERT_THAT(kill(child_pid_, kUnmaskedSignal), SyscallSucceeds());

  // The kernel unblocks read() with internal -ERESTARTSYS. Before delivering the signal, the tracee
  // stops at syscall-exit-stop.
  int status;
  ASSERT_EQ(waitpid(child_pid_, &status, 0), child_pid_);
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == (SIGTRAP | 0x80)) << " status " << status;

  // Check that the read() is able to be restarted.
  ASSERT_NO_FATAL_FAILURE(AssertSyscallRestartRegisters());

  // Poke a register so that the kernel marks the snapshot as dirty.
  ASSERT_NO_FATAL_FAILURE(PokeScratchRegister(0xabcd));

  // Resume to signal-delivery-stop for kUnmaskedSignal so the kernel writes back
  // the dirty snapshot from syscall-exit-stop and takes a fresh snapshot.
  ASSERT_THAT(ptrace(PTRACE_CONT, child_pid_, 0, 0), SyscallSucceeds());
  ASSERT_EQ(waitpid(child_pid_, &status, 0), child_pid_);
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == kUnmaskedSignal) << " status " << status;

  ASSERT_NO_FATAL_FAILURE(AssertPokeLanded(0xabcd));

  ASSERT_THAT(ptrace(PTRACE_DETACH, child_pid_, 0, kUnmaskedSignal), SyscallSucceeds());
  ASSERT_THAT(write(write_fd_.get(), "x", 1), SyscallSucceedsWithValue(1));
}

TEST(PtraceTest, PokePreservedAcrossBackToBackStop) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.KillChildrenOnDestroy();

  int notify_pipe[2];
  SAFE_SYSCALL(pipe(notify_pipe));
  fbl::unique_fd read_fd(notify_pipe[0]);
  fbl::unique_fd write_fd(notify_pipe[1]);

  pid_t child_pid =
      helper.RunInForkedProcess([read_fd = std::move(read_fd), write_pipe_fd = write_fd.get()] {
        SAFE_SYSCALL(close(write_pipe_fd));
        char c = 0;
        ASSERT_THAT(read(read_fd.get(), &c, 1), SyscallSucceedsWithValue(1));
        ASSERT_EQ('x', c);
        _exit(0);
      });
  read_fd.reset();

  // PTRACE_SEIZE attaches without delivering a SIGSTOP, allowing us to use PTRACE_INTERRUPT
  // to cleanly stop the tracee while it is blocked in a syscall.
  ASSERT_THAT(ptrace(PTRACE_SEIZE, child_pid, 0, 0), SyscallSucceeds());

  // Wait for the child to block in read() before interrupting it so that we do not stop it in
  // user space where the scratch register may hold a live caller-saved value.
  ASSERT_TRUE(test_helper::WaitUntilBlocked(child_pid, true));

  // Interrupt and stop the tracee while it is blocked in read().
  ASSERT_THAT(ptrace(PTRACE_INTERRUPT, child_pid, 0, 0), SyscallSucceeds());
  int status = 0;
  ASSERT_EQ(waitpid(child_pid, &status, 0), child_pid);
  ASSERT_TRUE(WIFSTOPPED(status));
  ASSERT_EQ(SIGTRAP | (PTRACE_EVENT_STOP << 8), status >> 8);

  // Poke a scratch register so the kernel snapshot is dirty.
  constexpr unsigned long kPokeValue = 0x1234abcd;
  ASSERT_NO_FATAL_FAILURE(PokeScratchRegister(child_pid, kPokeValue));

  // Issue another interrupt while the tracee is still stopped. In the kernel, ptrace_interrupt
  // is a no-op on an already-stopped tracee, and the parked tracee is not awakened. Verify that
  // issuing redundant stop interrupts does not disturb the tracee's stop state or corrupt the
  // dirty register snapshot.
  ASSERT_THAT(ptrace(PTRACE_INTERRUPT, child_pid, 0, 0), SyscallSucceeds());

  EXPECT_NO_FATAL_FAILURE(AssertPokeLanded(child_pid, kPokeValue));

  ASSERT_THAT(ptrace(PTRACE_DETACH, child_pid, 0, 0), SyscallSucceeds());
  ASSERT_THAT(write(write_fd.get(), "x", 1), SyscallSucceedsWithValue(1));

  EXPECT_TRUE(helper.WaitForChildren());
}

TEST(PtraceTest, GetGeneralRegs) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  pid_t child_pid = helper.RunInForkedProcess([] {
    ASSERT_EQ(ptrace(PTRACE_TRACEME, 0, 0, 0), 0);

    // Use kill explicitly because we check the syscall argument register below.
    kill(getpid(), SIGSTOP);

    _exit(0);
  });
  ASSERT_NE(child_pid, 0);

  // Wait for the child to send itself SIGSTOP and enter signal-delivery-stop.
  int status;
  ASSERT_EQ(waitpid(child_pid, &status, 0), child_pid);
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP) << " status " << status;

#if defined(__x86_64__)
#define __REG rsi
#elif defined(__aarch64__)
#define __REG regs[1]
#elif defined(__riscv)
#define __REG a1
#else
#error "Test does not support architecture for PTRACE_GETREGS";
#endif

  // Get the general registers with PTRACE_GETREGSET. Make this too large so
  // that ptrace can provide the correct value.
  struct user_regs_struct regs_set[2];
  struct iovec iov;
  iov.iov_base = regs_set;

  // Expect partial read on smaller size.
  iov.iov_len = sizeof(regs_set[0]) - 8;
  ASSERT_EQ(ptrace(PTRACE_GETREGSET, child_pid, NT_PRSTATUS, &iov), 0)
      << "Error " << errno << " " << strerror(errno);
  ASSERT_EQ(iov.iov_len, sizeof(regs_set[0]) - 8);

  // Provide a too large value for iov_len to make sure that ptrace resets it
  // correctly
  iov.iov_len = sizeof(regs_set);
  ASSERT_EQ(ptrace(PTRACE_GETREGSET, child_pid, NT_PRSTATUS, &iov), 0)
      << "Error " << errno << " " << strerror(errno);

  // Make sure ptrace set the correct size for the user_regs_struct.
  ASSERT_EQ(iov.iov_len, sizeof(struct user_regs_struct));

  // Child called kill(2), with SIGSTOP as arg 2.
  ASSERT_EQ(regs_set[0].__REG, static_cast<unsigned long>(SIGSTOP));

  // The appropriate defines for this are not in the ptrace header for arm64.
#ifdef __x86_64__
  // Get the general registers, with PTRACE_GETREGS
  struct user_regs_struct regs_old;
  ASSERT_EQ(ptrace(PTRACE_GETREGS, child_pid, nullptr, &regs_old), 0)
      << "Error " << errno << " " << strerror(errno);

  ASSERT_EQ(regs_old.__REG, static_cast<unsigned long>(SIGSTOP));
#endif

  // Get the appropriate general register with PTRACE_PEEKUSER
  ASSERT_EQ(ptrace(PTRACE_PEEKUSER, child_pid, offsetof(struct user_regs_struct, __REG), nullptr),
            SIGSTOP)
      << "Error " << errno << " " << strerror(errno);

  // Suppress SIGSTOP and resume the child.
  ASSERT_EQ(ptrace(PTRACE_DETACH, child_pid, 0, 0), 0);
}

namespace {
// As of this writing, our sysroot's syscall.h lacks the SYS_clone3 definition.
#ifndef SYS_clone3
#if defined(__aarch64__) || defined(__x86_64__) || defined(__riscv)
constexpr int SYS_clone3 = 435;
#else
#error SYS_clone3 needs a definition for this architecture.
#endif
#endif

// Generate a child process that will spawn a grandchild process,both of which
// will be traced.  We use SYS_clone3 directly here, as it removes libc
// discretion about whether this is fork/clone/vfork.
void ForkUsingClone3(bool is_seized, uint64_t addl_clone_args, pid_t *out) {
  struct clone_args ca;
  memset(&ca, 0, sizeof(ca));

  ca.flags = addl_clone_args;
  ca.exit_signal = SIGCHLD;  // Needed in order to wait on the child.

  pid_t child_pid = static_cast<pid_t>(syscall(SYS_clone3, &ca, sizeof(ca)));
  if (child_pid == 0) {
    if (!is_seized) {
      ASSERT_EQ(ptrace(PTRACE_TRACEME, 0, 0, 0), 0);
    }
    raise(SIGSTOP);
    pid_t grandchild_pid = static_cast<pid_t>(syscall(SYS_clone3, &ca, sizeof(ca)));
    if (grandchild_pid == 0) {
      // Automatically does a SIGSTOP if started traced
      exit(0);
    }
    int status;
    ASSERT_EQ(grandchild_pid, waitpid(grandchild_pid, &status, 0)) << strerror(errno);
    ASSERT_TRUE(WIFEXITED(status) && WEXITSTATUS(status) == 0)
        << "Failure: WIFEXITED(status) =" << WIFEXITED(status)
        << " WEXITSTATUS(status) == " << WEXITSTATUS(status);
    exit(0);
  }
  ASSERT_GT(child_pid, 0) << strerror(errno);
  *out = child_pid;
}

template <typename T>
long get_event_msg(pid_t traced_pid, T *message) {
  unsigned long value;
  long return_code = ptrace(PTRACE_GETEVENTMSG, traced_pid, 0, &value);
  *message = static_cast<T>(value);
  return return_code;
}

void DetectForkAndContinue(pid_t child_pid, bool is_seized, bool child_stops_on_clone) {
  int status;
  pid_t grandchild_pid = 0;
  ASSERT_EQ(0, ptrace(PTRACE_CONT, child_pid, 0, 0));
  if (child_stops_on_clone) {
    // Continue until we hit a fork.
    ASSERT_EQ(child_pid, waitpid(child_pid, &status, 0));

    ASSERT_TRUE(WIFSTOPPED(status) && (status >> 8) == (SIGTRAP | (PTRACE_EVENT_FORK << 8)))
        << "status = " << status;

    // Get the grandchild's pid as reported by ptrace
    ASSERT_EQ(0, get_event_msg<pid_t>(child_pid, &grandchild_pid))
        << strerror(errno) << ": with child pid: " << child_pid;
    ASSERT_EQ(0, ptrace(PTRACE_CONT, child_pid, 0, 0))
        << strerror(errno) << " with child pid " << child_pid;
    // A grandchild started with TRACEFORK will start with a SIGSTOP or a PTRACE_EVENT_STOP
    // (depending on whether we used PTRACE_SEIZE to attach).
    ASSERT_EQ(grandchild_pid, waitpid(grandchild_pid, &status, 0)) << strerror(errno);
  } else {
    grandchild_pid = waitpid(0, &status, 0);
    ASSERT_NE(-1, grandchild_pid) << strerror(errno);
  }

  if (is_seized) {
    ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGTRAP)
        << "status = " << status << " WIFSTOPPED = " << WIFSTOPPED(status)
        << " WSTOPSIG = " << WSTOPSIG(status);
    int shifted_status = status >> 8;
    ASSERT_TRUE(((PTRACE_EVENT_STOP << 8) | SIGTRAP) == shifted_status)
        << "shifted_status = " << shifted_status;
  } else {
    ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP)
        << " status " << status << " WIFSTOPPED = " << WIFSTOPPED(status)
        << " WSTOPSIG = " << WSTOPSIG(status);
  }

  ASSERT_EQ(0, ptrace(PTRACE_CONT, grandchild_pid, 0, SIGCONT));

  // The grandchild should now exit.
  ASSERT_EQ(grandchild_pid, waitpid(grandchild_pid, &status, 0)) << strerror(errno);
  ASSERT_TRUE(WIFEXITED(status)) << "WIFEXITED(status) = " << WIFEXITED(status);

  // When the grandchild exits, the child receives a SIGCHLD.
  ASSERT_EQ(child_pid, waitpid(child_pid, &status, 0));
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGCHLD);
  ASSERT_EQ(0, ptrace(PTRACE_CONT, child_pid, 0, SIGCHLD));

  // The child should now exit
  ASSERT_EQ(child_pid, waitpid(child_pid, &status, 0));
  ASSERT_TRUE(WIFEXITED(status) && WEXITSTATUS(status) == 0)
      << "WIFEXITED(status) == " << WIFEXITED(status)
      << " WEXITSTATUS(status) == " << WEXITSTATUS(status);
}
}  // namespace

// After a successful `PTRACE_ATTACH`, the traced process should receive SIGSTOP.
TEST(PtraceTest, PtraceAttachSendSigstop) {
  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([&] {
    pid_t pid;
    ASSERT_TRUE((pid = fork()) >= 0);
    if (pid == 0) {
      ASSERT_THAT(raise(SIGSTOP), SyscallSucceeds());
    } else {
      int wstatus;
      // Wait for the child to stop itself, then attach.
      ASSERT_THAT(waitpid(pid, &wstatus, WUNTRACED), SyscallSucceeds());
      ASSERT_TRUE(WIFSTOPPED(wstatus));
      ASSERT_THAT(ptrace(PTRACE_ATTACH, pid, nullptr, nullptr), SyscallSucceeds());

      // Expect that the child has received SIGSTOP since the last wait.
      // In theory we can't expect the signal to be delivered by any specific deadline,
      // but let's give up if it hasn't arrived within 5 seconds.
      int wait_result = 0;
      ASSERT_GE((wait_result = waitpid(pid, &wstatus, WNOHANG)), 0);
      int retry_seconds = 0;
      while (wait_result == 0 && retry_seconds < 5) {
        sleep(1);
        retry_seconds++;
        ASSERT_GE((wait_result = waitpid(pid, &wstatus, WNOHANG)), 0);
      }
      EXPECT_EQ(wait_result, pid);
      EXPECT_TRUE(WIFSTOPPED(wstatus));
      EXPECT_EQ(WSTOPSIG(wstatus), SIGSTOP);

      // Clean up: resume the child from the SIGSTOP sent by `ptrace`, then from
      // the self-signaled SIGSTOP.
      ASSERT_THAT(ptrace(PTRACE_CONT, pid, nullptr, 0), SyscallSucceeds());
      ASSERT_THAT(waitpid(pid, &wstatus, 0), SyscallSucceedsWithValue(pid));
      ASSERT_TRUE(WIFSTOPPED(wstatus));
      ASSERT_EQ(WSTOPSIG(wstatus), SIGSTOP);

      ASSERT_THAT(ptrace(PTRACE_CONT, pid, nullptr, 0), SyscallSucceeds());
      ASSERT_THAT(waitpid(pid, &wstatus, 0), SyscallSucceeds());
      ASSERT_TRUE(WIFEXITED(wstatus));
      ASSERT_EQ(WEXITSTATUS(wstatus), 0);
    }
  });

  EXPECT_TRUE(helper.WaitForChildren());
}

TEST(PtraceTest, PtraceEventStopWithFork) {
  // TODO(https://fxbug.dev/317285180) don't skip on baseline
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "This test does not work on Linux in CQ";
  }
  pid_t child_pid;
  ForkUsingClone3(false, 0, &child_pid);
  if (HasFatalFailure()) {
    return;
  }

  int status;
  ASSERT_EQ(child_pid, waitpid(child_pid, &status, 0));
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP) << " status " << status;
  ASSERT_EQ(0, ptrace(PTRACE_SETOPTIONS, child_pid, 0, PTRACE_O_TRACEFORK))
      << "error " << strerror(errno);

  DetectForkAndContinue(child_pid, false, true);
}

TEST(PtraceTest, PtraceEventStopWithForkAndSeize) {
  // TODO(https://fxbug.dev/317285180) don't skip on baseline
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "This test does not work on Linux in CQ";
  }
  pid_t child_pid;
  ForkUsingClone3(true, 0, &child_pid);
  if (HasFatalFailure()) {
    return;
  }

  ASSERT_EQ(ptrace(PTRACE_SEIZE, child_pid, 0, PTRACE_O_TRACEFORK), 0) << strerror(errno);
  int status;
  ASSERT_EQ(child_pid, waitpid(child_pid, &status, 0));
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP) << " status " << status;

  DetectForkAndContinue(child_pid, true, true);
}

TEST(PtraceTest, PtraceEventStopWithForkClonePtrace) {
  // TODO(https://fxbug.dev/317285180) don't skip on baseline
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "This test does not work on Linux in CQ";
  }
  pid_t child_pid;
  ForkUsingClone3(false, CLONE_PTRACE, &child_pid);
  if (HasFatalFailure()) {
    return;
  }
  int status;
  ASSERT_EQ(child_pid, waitpid(child_pid, &status, 0));
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP) << " status " << status;

  DetectForkAndContinue(child_pid, false, false);
}

// Exercises the wakeup race on dynamic child ptrace attachment (e.g. CLONE_PTRACE). The tracer is
// forced to sleep in waitpid() before the child transitions to its initial stopped state to verify
// that the wakeup is not lost.
TEST(PtraceTest, PtraceEventStopWithForkClonePtraceWakeup) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    test_helper::Rendezvous ready = test_helper::MakeRendezvous();
    test_helper::Rendezvous attached = test_helper::MakeRendezvous();

    pid_t tracee_pid = fork();
    if (tracee_pid == 0) {
      ready.poker.poke();
      attached.holder.hold();

      // Spawn grandchild via clone3 with CLONE_PTRACE.
      struct clone_args args;
      memset(&args, 0, sizeof(args));
      args.flags = CLONE_PTRACE;
      args.exit_signal = SIGCHLD;

      pid_t grandchild_pid =
          SAFE_SYSCALL(static_cast<pid_t>(syscall(SYS_clone3, &args, sizeof(args))));
      if (grandchild_pid == 0) {
        // Automatically stopped due to CLONE_PTRACE.
        exit(0);
      }

      exit(0);
    }

    ready.holder.hold();

    // Attach to the running tracee. This will automatically send a single SIGSTOP.
    ASSERT_THAT(ptrace(PTRACE_ATTACH, tracee_pid, nullptr, nullptr), SyscallSucceeds());

    int status;
    ASSERT_THAT(waitpid(tracee_pid, &status, 0), SyscallSucceedsWithValue(tracee_pid));
    ASSERT_TRUE(WIFSTOPPED(status));
    ASSERT_EQ(WSTOPSIG(status), SIGSTOP);

    ASSERT_THAT(ptrace(PTRACE_SETOPTIONS, tracee_pid, 0, PTRACE_O_TRACEFORK), SyscallSucceeds());
    attached.poker.poke();
    ASSERT_THAT(ptrace(PTRACE_CONT, tracee_pid, 0, 0), SyscallSucceeds());

    // Force the tracer to immediately block in waitpid(-1, ...) before the grandchild actually
    // finishes spawning or stopping. This simulates the race where the tracer is already asleep
    // when the grandchild is attached from state.
    //
    // We use a loop because the parent's PTRACE_EVENT_FORK and the grandchild's initial SIGSTOP
    // can arrive in either order, and waitpid(-1) will return whichever happens first.
    pid_t grandchild_pid = 0;
    bool got_parent_fork = false;
    bool got_grandchild_stop = false;
    while (!got_parent_fork || !got_grandchild_stop) {
      int status;
      pid_t pid = SAFE_SYSCALL(waitpid(-1, &status, 0));
      if (pid == tracee_pid) {
        ASSERT_TRUE(WIFSTOPPED(status));
        ASSERT_EQ((status >> 8), (SIGTRAP | (PTRACE_EVENT_FORK << 8)));
        got_parent_fork = true;

        pid_t forked_pid = 0;
        ASSERT_THAT(get_event_msg<pid_t>(tracee_pid, &forked_pid), SyscallSucceeds());
        if (got_grandchild_stop) {
          ASSERT_EQ(forked_pid, grandchild_pid);
        } else {
          grandchild_pid = forked_pid;
        }
      } else {
        // This must be the grandchild.
        ASSERT_TRUE(WIFSTOPPED(status));
        ASSERT_EQ(WSTOPSIG(status), SIGSTOP);
        got_grandchild_stop = true;
        if (got_parent_fork) {
          ASSERT_EQ(pid, grandchild_pid);
        } else {
          grandchild_pid = pid;
        }
      }
    }

    // Detach the parent tracee. When the grandchild exits, it sends SIGCHLD to the parent tracee.
    // If the parent tracee is still traced, it will stop on this SIGCHLD, causing
    // waitpid(tracee_pid) to return a stop event instead of the exit event. Detaching it here
    // ensures it can exit without stopping, allowing us to wait for its clean exit below.
    ASSERT_THAT(ptrace(PTRACE_DETACH, tracee_pid, 0, 0), SyscallSucceeds());

    ASSERT_THAT(ptrace(PTRACE_CONT, grandchild_pid, 0, 0), SyscallSucceeds());
    ASSERT_THAT(waitpid(grandchild_pid, &status, 0), SyscallSucceedsWithValue(grandchild_pid));
    ASSERT_TRUE(WIFEXITED(status));

    // Wait for tracee to exit. It won't stop now because it is detached.
    ASSERT_THAT(waitpid(tracee_pid, &status, 0), SyscallSucceedsWithValue(tracee_pid));
    ASSERT_TRUE(WIFEXITED(status));
  });

  EXPECT_TRUE(helper.WaitForChildren());
}

TEST(PtraceTest, PtraceEventStopWithVForkClonePtrace) {
  // TODO(https://fxbug.dev/317285180) don't skip on baseline
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "This test does not work on Linux in CQ";
  }
  pid_t child_pid = fork();
  if (child_pid == 0) {
    ASSERT_EQ(ptrace(PTRACE_TRACEME, 0, 0, 0), 0);
    raise(SIGSTOP);
    pid_t grandchild_pid = vfork();
    if (grandchild_pid == 0) {
      exit(99);
    }
    int status;
    ASSERT_EQ(grandchild_pid, waitpid(grandchild_pid, &status, 0));
    ASSERT_TRUE(WIFEXITED(status) && WEXITSTATUS(status) == 99)
        << "Failure: WIFEXITED(status) =" << WIFEXITED(status)
        << " WEXITSTATUS(status) == " << WEXITSTATUS(status);
    exit(0);
  }
  ASSERT_LT(0, child_pid);
  pid_t grandchild_pid;
  int status;
  ASSERT_EQ(child_pid, waitpid(child_pid, &status, 0));
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP) << " status " << status;
  ASSERT_EQ(0,
            ptrace(PTRACE_SETOPTIONS, child_pid, 0, PTRACE_O_TRACEVFORK | PTRACE_O_TRACEVFORKDONE));

  ASSERT_EQ(0, ptrace(PTRACE_CONT, child_pid, 0, 0))
      << strerror(errno) << ": with child pid " << child_pid;
  ASSERT_EQ(child_pid, waitpid(child_pid, &status, 0));

  ASSERT_TRUE(WIFSTOPPED(status) && (status >> 8) == (SIGTRAP | (PTRACE_EVENT_VFORK << 8)))
      << "status = " << status;

  // Get the grandchild's pid as reported by ptrace
  ASSERT_EQ(0, get_event_msg<pid_t>(child_pid, &grandchild_pid)) << strerror(errno);
  ASSERT_EQ(0, ptrace(PTRACE_CONT, child_pid, 0, 0))
      << strerror(errno) << ": with child pid " << child_pid;

  // Let the grandchild continue.
  ASSERT_EQ(grandchild_pid, waitpid(grandchild_pid, &status, 0)) << strerror(errno);
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP) << " status " << status;
  // Child should not have made progress..
  ASSERT_EQ(0, waitpid(child_pid, &status, WNOHANG)) << strerror(errno);
  ASSERT_EQ(0, ptrace(PTRACE_CONT, grandchild_pid, 0, 0)) << strerror(errno);
  ASSERT_EQ(grandchild_pid, waitpid(grandchild_pid, &status, 0)) << strerror(errno);
  ASSERT_TRUE(WIFEXITED(status) && WEXITSTATUS(status) == 99)
      << "WIFEXITED(status) == " << WIFEXITED(status)
      << " WEXITSTATUS(status) == " << WEXITSTATUS(status);

  // Grandchild is done, child should continue.
  ASSERT_EQ(child_pid, waitpid(child_pid, &status, 0)) << strerror(errno);
  ASSERT_TRUE(WIFSTOPPED(status) && (status >> 8) == (SIGTRAP | (PTRACE_EVENT_VFORK_DONE << 8)))
      << "status = " << status;
  ASSERT_EQ(0, ptrace(PTRACE_DETACH, child_pid, 0, 0)) << strerror(errno);
  ASSERT_EQ(child_pid, waitpid(child_pid, &status, 0)) << strerror(errno);
  ASSERT_TRUE(WIFEXITED(status) && WEXITSTATUS(status) == 0)
      << "WIFEXITED(status) == " << WIFEXITED(status)
      << " WEXITSTATUS(status) == " << WEXITSTATUS(status);
}

constexpr int kBadExitStatus = 0xabababab;

void DoExec(pid_t *out) {
  pid_t child_pid = fork();
  if (child_pid == 0) {
    ASSERT_EQ(ptrace(PTRACE_TRACEME, 0, 0, 0), 0) << strerror(errno);
    raise(SIGSTOP);

    std::string test_binary = test_helper::GetTestResourcePath("exit_zero");
    char *const argv[] = {const_cast<char *>(test_binary.c_str()), nullptr};
    execve(test_binary.c_str(), argv, nullptr);
    // Should not get here.
    _exit(kBadExitStatus);
  }
  *out = child_pid;
}

// Ensure that the tracee sends a SIGTRAP when it encounters an exec and
// TRACEEXEC is not enabled.
TEST(PtraceTest, ExecveWithSigtrap) {
  pid_t child_pid;
  DoExec(&child_pid);

  int status;
  ASSERT_EQ(child_pid, waitpid(child_pid, &status, 0));
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP)
      << "status = " << status << " WIFSTOPPED = " << WIFSTOPPED(status)
      << " WSTOPSIG = " << WSTOPSIG(status);

  ASSERT_EQ(0, ptrace(PTRACE_CONT, child_pid, 0, 0));

  ASSERT_EQ(child_pid, waitpid(child_pid, &status, 0));
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGTRAP)
      << "status = " << status << " WIFSTOPPED = " << WIFSTOPPED(status)
      << " WSTOPSIG = " << WSTOPSIG(status);

  ASSERT_EQ(0, ptrace(PTRACE_DETACH, child_pid, 0, 0));
  ASSERT_EQ(child_pid, waitpid(child_pid, &status, 0));
  ASSERT_TRUE(WIFEXITED(status) && WEXITSTATUS(status) == 0)
      << "WIFEXITED(status) == " << WIFEXITED(status)
      << " WEXITSTATUS(status) == " << WEXITSTATUS(status);
}

// Ensure that, if TRACEEXIT is enabled, and the tracee executes an exit, it
// then sends a SIGTRAP | (PTRACE_EVENT_EXIT << 8)
TEST(PtraceTest, PtraceEventStopWithExit) {
  // TODO(https://fxbug.dev/322238868): This test does not work on the LTO
  // builder in CQ.
  // TODO(https://fxbug.dev/317285180) don't skip on baseline
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "This test does not work on Linux in CQ";
  }

  pid_t child_pid;
  DoExec(&child_pid);

  int status;
  ASSERT_EQ(child_pid, waitpid(child_pid, &status, 0));
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP)
      << "status = " << status << " WIFSTOPPED = " << WIFSTOPPED(status)
      << " WSTOPSIG = " << WSTOPSIG(status);

  ASSERT_EQ(0, ptrace(PTRACE_SETOPTIONS, child_pid, 0, PTRACE_O_TRACEEXIT))
      << "error " << strerror(errno);
  ASSERT_EQ(0, ptrace(PTRACE_CONT, child_pid, 0, 0));

  // Wait for the exec
  ASSERT_EQ(child_pid, waitpid(child_pid, &status, 0));
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGTRAP)
      << "status = " << status << " WIFSTOPPED = " << WIFSTOPPED(status)
      << " WSTOPSIG = " << WSTOPSIG(status);
  ASSERT_EQ(0, ptrace(PTRACE_CONT, child_pid, 0, 0));

  // Wait for the exit
  ASSERT_EQ(child_pid, waitpid(child_pid, &status, 0));
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGTRAP)
      << "status = " << status << " WIFSTOPPED = " << WIFSTOPPED(status)
      << " WSTOPSIG = " << WSTOPSIG(status);

  ASSERT_EQ(SIGTRAP | (PTRACE_EVENT_EXIT << 8), status >> 8);
  int exit_status = kBadExitStatus;
  ASSERT_EQ(get_event_msg<int>(child_pid, &exit_status), 0);
  // The actual exit status seems to change depending on how this test is run,
  // so just make sure that something is returned.
  ASSERT_TRUE(kBadExitStatus != exit_status)
      << "expected = " << kBadExitStatus << " actual: " << exit_status;
  ASSERT_EQ(0, ptrace(PTRACE_DETACH, child_pid, 0, 0)) << " with child pid " << child_pid;
  ASSERT_EQ(child_pid, waitpid(child_pid, &status, 0));
  ASSERT_TRUE(WIFEXITED(status) && WEXITSTATUS(status) == 0)
      << "WIFEXITED(status) == " << WIFEXITED(status)
      << " WEXITSTATUS(status) == " << WEXITSTATUS(status);
}

// Ensure that, if TRACEEXEC is enabled, and the tracee executes an exec, it
// then sends a SIGTRAP | (PTRACE_EVENT_EXEC << 8).
TEST(PtraceTest, PtraceEventStopWithExecve) {
  // TODO(https://fxbug.dev/322238868): This test does not work on the LTO
  // builder in CQ.
  // TODO(https://fxbug.dev/317285180) don't skip on baseline
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "This test does not work on Linux in CQ";
  }
  pid_t child_pid;
  DoExec(&child_pid);

  int status;
  ASSERT_EQ(child_pid, waitpid(child_pid, &status, 0));
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP)
      << "status = " << status << " WIFSTOPPED = " << WIFSTOPPED(status)
      << " WSTOPSIG = " << WSTOPSIG(status);

  ASSERT_EQ(0, ptrace(PTRACE_SETOPTIONS, child_pid, 0, PTRACE_O_TRACEEXEC | PTRACE_O_TRACEEXIT))
      << "error " << strerror(errno);
  ASSERT_EQ(0, ptrace(PTRACE_CONT, child_pid, 0, 0));

  // Wait for the exec
  ASSERT_EQ(child_pid, waitpid(child_pid, &status, 0));
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGTRAP)
      << "status = " << status << " WIFSTOPPED = " << WIFSTOPPED(status)
      << " WSTOPSIG = " << WSTOPSIG(status);

  ASSERT_EQ(SIGTRAP | (PTRACE_EVENT_EXEC << 8), status >> 8);
  pid_t target_pid;
  ASSERT_EQ(get_event_msg<pid_t>(child_pid, &target_pid), 0);
  ASSERT_EQ(target_pid, child_pid);

  ASSERT_EQ(0, ptrace(PTRACE_DETACH, child_pid, 0, 0))
      << strerror(errno) << ": with child pid " << child_pid;
  ASSERT_EQ(child_pid, waitpid(child_pid, &status, 0));
  ASSERT_TRUE(WIFEXITED(status) && WEXITSTATUS(status) == 0)
      << "WIFEXITED(status) == " << WIFEXITED(status)
      << " WEXITSTATUS(status) == " << WEXITSTATUS(status);
}

// Ensure that, if TRACEEXIT is enabled, and the tracee is killed with a
// SIGTERM, it sends a SIGTRAP | (PTRACE_EVENT_EXIT << 8)
TEST(PtraceTest, PtraceEventStopWithSignalExit) {
  // TODO(https://fxbug.dev/322238868): This test does not work on the LTO
  // builder in CQ.
  // TODO(https://fxbug.dev/317285180) don't skip on baseline
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "This test does not work on Linux in CQ";
  }

  pid_t child_pid;
  DoExec(&child_pid);

  int status;
  ASSERT_EQ(child_pid, waitpid(child_pid, &status, 0));
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP)
      << "status = " << status << " WIFSTOPPED = " << WIFSTOPPED(status)
      << " WSTOPSIG = " << WSTOPSIG(status);

  ASSERT_EQ(0, ptrace(PTRACE_SETOPTIONS, child_pid, 0, PTRACE_O_TRACEEXIT))
      << "error " << strerror(errno);
  ASSERT_EQ(0, kill(child_pid, SIGTERM));
  ASSERT_EQ(0, ptrace(PTRACE_CONT, child_pid, 0, 0));

  // Wait for the signal-delivery-stop
  ASSERT_EQ(child_pid, waitpid(child_pid, &status, 0));
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGTERM)
      << "status = " << status << " WIFSTOPPED = " << WIFSTOPPED(status)
      << " WSTOPSIG = " << WSTOPSIG(status);
  ASSERT_EQ(0, ptrace(PTRACE_CONT, child_pid, 0, SIGTERM));

  // Wait for the exit
  ASSERT_EQ(child_pid, waitpid(child_pid, &status, 0));
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGTRAP)
      << "status = " << status << " WIFSTOPPED = " << WIFSTOPPED(status)
      << " WSTOPSIG = " << WSTOPSIG(status);

  ASSERT_EQ(SIGTRAP | (PTRACE_EVENT_EXIT << 8), status >> 8);
  int exit_status = 0xabababab;
  ASSERT_EQ(get_event_msg<int>(child_pid, &exit_status), 0);
  ASSERT_TRUE(SIGTERM == exit_status) << " exit_status " << exit_status;
  ASSERT_EQ(0, ptrace(PTRACE_DETACH, child_pid, 0, 0))
      << strerror(errno) << " with child pid " << child_pid;
  ASSERT_EQ(child_pid, waitpid(child_pid, &status, 0));
  ASSERT_TRUE(WIFSIGNALED(status) && WTERMSIG(status) == SIGTERM)
      << "WIFSIGNALED(status) == " << WIFEXITED(status)
      << " WTERMSIG(status) == " << WTERMSIG(status);
}

// Test that traced child correctly resumes when signal needs to be delivered
// because of a temporary mask.
TEST(PtraceTest, GrandchildWithSigsuspend) {
  // TODO(https://fxbug.dev/317285180) don't skip on baseline
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "This test does not work on Linux in CQ";
  }
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  pid_t child_pid = helper.RunInForkedProcess([] {
    ASSERT_EQ(0, ptrace(PTRACE_TRACEME, 0, 0, 0));
    ASSERT_EQ(0, raise(SIGSTOP));
    sigset_t child_mask, old_mask;
    ASSERT_EQ(0, sigemptyset(&child_mask));
    ASSERT_EQ(0, sigaddset(&child_mask, SIGCHLD));

    test_helper::ScopedSigAction scoped_sigchld(SIGCHLD, [](int) {});
    pid_t my_pid = getpid();
    ASSERT_EQ(0, sigprocmask(SIG_BLOCK, &child_mask, &old_mask));
    pid_t gc_pid = fork();
    if (gc_pid == 0) {
      ASSERT_TRUE(test_helper::WaitUntilBlocked(my_pid, false));
      exit(0);
    }
    ASSERT_EQ(-1, sigsuspend(&old_mask));
    int status;
    ASSERT_EQ(gc_pid, waitpid(gc_pid, &status, 0));
    ASSERT_TRUE(WIFEXITED(status) && WEXITSTATUS(status) == 0)
        << "WIFEXITED(status) == " << WIFEXITED(status)
        << " WEXITSTATUS(status) == " << WEXITSTATUS(status);
  });
  int status;
  ASSERT_EQ(child_pid, waitpid(child_pid, &status, 0));
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP)
      << WIFSTOPPED(status) << " " << WSTOPSIG(status);
  ASSERT_EQ(0, ptrace(PTRACE_CONT, child_pid, 0, 0));
  ASSERT_EQ(child_pid, waitpid(child_pid, &status, 0));
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGCHLD)
      << WIFSTOPPED(status) << " " << WSTOPSIG(status);
  ASSERT_EQ(0, ptrace(PTRACE_CONT, child_pid, 0, SIGCHLD));
}

TEST(PtraceTest, ExitKill) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.RunInForkedProcess([]() {
    // Test that the PtraceOExitKill works as expected.
    // Set ourselves as the subreaper.
    SAFE_SYSCALL(prctl(PR_SET_CHILD_SUBREAPER, 1));

    pid_t tracer_pid = SAFE_SYSCALL(fork());
    if (tracer_pid == 0) {
      // We are the tracer. Spawn the tracee.
      pid_t tracee_pid = SAFE_SYSCALL(fork());
      if (tracee_pid == 0) {
        ASSERT_THAT(ptrace(PTRACE_TRACEME, 0, nullptr, nullptr), SyscallSucceeds());
        SAFE_SYSCALL(raise(SIGSTOP));
        _exit(EXIT_FAILURE);
      }
      int status;
      SAFE_SYSCALL(waitpid(tracee_pid, &status, 0));
      ASSERT_TRUE(WIFSTOPPED(status));
      EXPECT_THAT(ptrace(PTRACE_SETOPTIONS, tracee_pid, nullptr, PTRACE_O_EXITKILL),
                  SyscallSucceeds());
      // With this exit, the kernel will send a sigkill to the tracee.
      _exit(EXIT_SUCCESS);
    }

    int status;
    pid_t pid = SAFE_SYSCALL(waitpid(tracer_pid, &status, 0));
    EXPECT_TRUE(WIFEXITED(status) && WEXITSTATUS(status) == 0);

    pid = SAFE_SYSCALL(waitpid(-1, &status, 0));
    EXPECT_NE(pid, tracer_pid);
    EXPECT_TRUE(WIFSIGNALED(status) && WTERMSIG(status) == SIGKILL);
  });

  EXPECT_TRUE(helper.WaitForChildren());
}

TEST(PtraceTest, ExitKillFromThread) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.RunInForkedProcess([] {
    // We are the thread-group leader. Create a thread that will be the ptracer.
    std::atomic<pid_t> tracee_pid{0};
    std::thread ptracer([&tracee_pid] {
      pid_t pid = fork();
      if (pid == 0) {
        // Only make async-signal-safe calls, since the parent process is multithreaded.
        if (ptrace(PTRACE_TRACEME, 0, nullptr, nullptr) == 0) {
          raise(SIGSTOP);
        }
        _exit(EXIT_FAILURE);
      }
      // Check fork() in the parent so the child never runs non-async-signal-safe GTest code.
      ASSERT_GT(pid, 0) << "fork() failed: " << strerror(errno);
      auto cleanup_child = fit::defer([pid] {
        kill(pid, SIGKILL);
        HANDLE_EINTR(waitpid(pid, nullptr, 0));
      });

      int status = 0;
      ASSERT_THAT(HANDLE_EINTR(waitpid(pid, &status, 0)), SyscallSucceedsWithValue(pid));
      if (WIFEXITED(status) || WIFSIGNALED(status)) {
        cleanup_child.cancel();
      }
      ASSERT_TRUE(WIFSTOPPED(status));
      ASSERT_THAT(ptrace(PTRACE_SETOPTIONS, pid, nullptr, PTRACE_O_EXITKILL), SyscallSucceeds());
      tracee_pid.store(pid);
      cleanup_child.cancel();
    });

    ptracer.join();

    // Tracee should exit once the thread that spawned it exited.
    pid_t pid = tracee_pid.load();
    ASSERT_GT(pid, 0);
    int status = 0;
    ASSERT_THAT(HANDLE_EINTR(waitpid(pid, &status, 0)), SyscallSucceedsWithValue(pid));
    EXPECT_TRUE(WIFSIGNALED(status) && WTERMSIG(status) == SIGKILL);
  });

  EXPECT_TRUE(helper.WaitForChildren());
}

// Tests that a tracer thread group detaches from its running tracees upon normal exit (i.e. when
// the last thread in the tracer thread group exits).
TEST(PtraceTest, RunningTraceeDetachedOnNormalTracerExit) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.RunInForkedProcess([]() {
    test_helper::ForkHelper trace_fork_helper;
    trace_fork_helper.OnlyWaitForForkedChildren();

    test_helper::Rendezvous tracee_ready = test_helper::MakeRendezvous();

    // Create the tracee as its own process. The tracer thread group must only have one thread.
    pid_t tracee_pid = trace_fork_helper.RunInForkedProcess(
        [tracee_ready = std::move(tracee_ready.poker)]() mutable {
          // Allow a non-parent tracer.
          SAFE_SYSCALL(prctl(PR_SET_PTRACER, PR_SET_PTRACER_ANY, 0, 0, 0));
          tracee_ready.poke();
          // Wait for the parent to kill the tracee.
          while (true) {
            pause();
          }
        });

    pid_t tracer_pid = trace_fork_helper.RunInForkedProcess(
        [tracee_ready = std::move(tracee_ready.holder), tracee_pid]() mutable {
          // Attach to the tracee once it's ready.
          tracee_ready.hold();
          ASSERT_THAT(ptrace(PTRACE_ATTACH, tracee_pid, nullptr, nullptr), SyscallSucceeds());

          // Wait for the tracee to start and stop, then resume it so it is running when the tracer
          // exits.
          int status;
          SAFE_SYSCALL(waitpid(tracee_pid, &status, 0));
          ASSERT_TRUE(WIFSTOPPED(status));
          ASSERT_THAT(ptrace(PTRACE_CONT, tracee_pid, nullptr, 0), SyscallSucceeds());

          // Cause the tracer thread group to exit normally by exiting its last thread directly with
          // SYS_exit.
          SAFE_SYSCALL(syscall(SYS_exit, EXIT_SUCCESS));
        });

    // Wait for tracer to exit.
    ASSERT_TRUE(trace_fork_helper.WaitForChild(tracer_pid).determined_result);

    // Verify that we (the parent) can attach to the tracee.
    // If the tracer did not detach, this will fail.
    ASSERT_THAT(ptrace(PTRACE_ATTACH, tracee_pid, nullptr, nullptr), SyscallSucceeds());

    // Detach and kill the tracee.
    int status;
    SAFE_SYSCALL(waitpid(tracee_pid, &status, 0));
    EXPECT_TRUE(WIFSTOPPED(status));
    ASSERT_THAT(ptrace(PTRACE_DETACH, tracee_pid, nullptr, 0), SyscallSucceeds());
    SAFE_SYSCALL(kill(tracee_pid, SIGKILL));
    ASSERT_TRUE(trace_fork_helper.WaitForChild(tracee_pid, /*expected_exit_status=*/0, SIGKILL)
                    .determined_result);
  });

  EXPECT_TRUE(helper.WaitForChildren());
}

// Tests that a tracer thread group detaches from its zombie tracees upon normal exit (i.e. when the
// last thread in the tracer thread group exits).
TEST(PtraceTest, ZombieTraceeDetachedOnNormalTracerExit) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.RunInForkedProcess([]() {
    test_helper::ForkHelper trace_fork_helper;
    trace_fork_helper.OnlyWaitForForkedChildren();

    test_helper::Rendezvous tracee_ready = test_helper::MakeRendezvous();

    // Create the tracee as its own process. The tracer thread group must only have one thread.
    pid_t tracee_pid = trace_fork_helper.RunInForkedProcess(
        [tracee_ready = std::move(tracee_ready.poker)]() mutable {
          // Allow a non-parent tracer.
          SAFE_SYSCALL(prctl(PR_SET_PTRACER, PR_SET_PTRACER_ANY, 0, 0, 0));
          tracee_ready.poke();
          // Stop to wait for SIGKILL to make a zombie of this tracee.
          SAFE_SYSCALL(raise(SIGSTOP));
          _exit(EXIT_SUCCESS);
        });

    pid_t tracer_pid = trace_fork_helper.RunInForkedProcess(
        [tracee_ready = std::move(tracee_ready.holder), tracee_pid]() mutable {
          // Attach to the tracee once it's ready.
          tracee_ready.hold();
          ASSERT_THAT(ptrace(PTRACE_ATTACH, tracee_pid, nullptr, nullptr), SyscallSucceeds());

          // Wait for the tracee to start and stop, then kill it and wait for it to become a zombie.
          int status;
          SAFE_SYSCALL(waitpid(tracee_pid, &status, 0));
          ASSERT_TRUE(WIFSTOPPED(status));
          siginfo_t siginfo;
          SAFE_SYSCALL(kill(tracee_pid, SIGKILL));
          SAFE_SYSCALL(waitid(P_PID, tracee_pid, &siginfo, WEXITED | WNOWAIT));
          ASSERT_EQ(siginfo.si_code, CLD_KILLED);
          ASSERT_EQ(siginfo.si_status, SIGKILL);

          // Once the tracee is a zombie, cause the tracer thread group to exit normally by exiting
          // its last thread directly with SYS_exit.
          SAFE_SYSCALL(syscall(SYS_exit, EXIT_SUCCESS));
        });

    // Wait for the tracer to become a zombie.
    siginfo_t siginfo;
    SAFE_SYSCALL(waitid(P_PID, tracer_pid, &siginfo, WEXITED | WNOWAIT));
    ASSERT_EQ(siginfo.si_code, CLD_EXITED);
    ASSERT_EQ(siginfo.si_status, EXIT_SUCCESS);

    // Wait for the tracee to be waitable by us again because its tracer exited and detached.
    SAFE_SYSCALL(waitid(P_PID, tracee_pid, &siginfo, WEXITED | WNOWAIT));
    ASSERT_EQ(siginfo.si_code, CLD_KILLED);
    ASSERT_EQ(siginfo.si_status, SIGKILL);

    // Reap the tracer before the tracee to ensure they are fully disconnected.
    ASSERT_TRUE(trace_fork_helper.WaitForChild(tracer_pid).determined_result);
    ASSERT_TRUE(trace_fork_helper.WaitForChild(tracee_pid, /*expected_exit_status=*/0, SIGKILL)
                    .determined_result);
  });

  EXPECT_TRUE(helper.WaitForChildren());
}

// Expects /proc/<pid>/status to report `tracer_pid` as the TracerPid of `pid`.
void ExpectTracerPid(pid_t pid, pid_t tracer_pid) {
  std::string status;
  ASSERT_TRUE(files::ReadFileToString(fxl::StringPrintf("/proc/%d/status", pid), &status));
  EXPECT_NE(status.find(fxl::StringPrintf("\nTracerPid:\t%d\n", tracer_pid)), std::string::npos)
      << status;
}

// Tests that a zombie tracee stops being reported as traced once a tracer that is not its parent
// has reaped it, while it is still waiting to be reaped by its parent.
TEST(PtraceTest, ZombieTraceeNotTracedAfterNonParentTracerReapsIt) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.RunInForkedProcess([]() {
    test_helper::ForkHelper trace_fork_helper;
    trace_fork_helper.OnlyWaitForForkedChildren();
    trace_fork_helper.KillChildrenOnDestroy();

    test_helper::Rendezvous tracee_ready = test_helper::MakeRendezvous();

    pid_t tracee_pid = trace_fork_helper.RunInForkedProcess(
        [tracee_ready = std::move(tracee_ready.poker)]() mutable {
          // Allow a non-parent tracer.
          SAFE_SYSCALL(prctl(PR_SET_PTRACER, PR_SET_PTRACER_ANY, 0, 0, 0));
          tracee_ready.poke();
          // Stop to wait for SIGKILL to make a zombie of this tracee.
          SAFE_SYSCALL(raise(SIGSTOP));
          _exit(EXIT_SUCCESS);
        });

    pid_t tracer_pid = trace_fork_helper.RunInForkedProcess(
        [tracee_ready = std::move(tracee_ready.holder), tracee_pid]() mutable {
          // Attach to the tracee once it's ready.
          tracee_ready.hold();
          ASSERT_THAT(ptrace(PTRACE_ATTACH, tracee_pid, nullptr, nullptr), SyscallSucceeds());

          // Wait for the tracee to start and stop, then kill it and wait for it to become a zombie.
          int status = 0;
          ASSERT_THAT(waitpid(tracee_pid, &status, 0), SyscallSucceedsWithValue(tracee_pid));
          ASSERT_TRUE(WIFSTOPPED(status));
          siginfo_t siginfo = {};
          ASSERT_THAT(kill(tracee_pid, SIGKILL), SyscallSucceeds());
          ASSERT_THAT(waitid(P_PID, tracee_pid, &siginfo, WEXITED | WNOWAIT), SyscallSucceeds());
          ASSERT_EQ(siginfo.si_code, CLD_KILLED);
          ASSERT_EQ(siginfo.si_status, SIGKILL);

          // The zombie tracee is still traced until its tracer reaps it.
          ASSERT_NO_FATAL_FAILURE(ExpectTracerPid(tracee_pid, getpid()));

          // Reap the tracee as its tracer. The tracee stays a zombie until its parent reaps it as
          // well, but it is no longer traced.
          ASSERT_THAT(waitpid(tracee_pid, &status, 0), SyscallSucceedsWithValue(tracee_pid));
          ASSERT_TRUE(WIFSIGNALED(status));
          ASSERT_EQ(WTERMSIG(status), SIGKILL);
          ASSERT_NO_FATAL_FAILURE(ExpectTracerPid(tracee_pid, 0));
        });

    // Reap the tracer before the tracee so that the tracee is still a zombie while the tracer
    // inspects it.
    ASSERT_TRUE(trace_fork_helper.WaitForChild(tracer_pid).determined_result);
    ASSERT_TRUE(trace_fork_helper.WaitForChild(tracee_pid, /*expected_exit_status=*/0, SIGKILL)
                    .determined_result);
  });

  EXPECT_TRUE(helper.WaitForChildren());
}

// Tests that a zombie tracee whose tracer is also its parent stays reported as traced until the
// parent reaps it.
TEST(PtraceTest, ZombieTraceeStaysTracedUntilParentTracerReapsIt) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.KillChildrenOnDestroy();
  pid_t child_pid = helper.RunInForkedProcess([] {
    ASSERT_THAT(ptrace(PTRACE_TRACEME, 0, nullptr, nullptr), SyscallSucceeds());
    raise(SIGSTOP);
    _exit(0);
  });

  int status = 0;
  ASSERT_THAT(waitpid(child_pid, &status, 0), SyscallSucceedsWithValue(child_pid));
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP) << "status " << status;
  ASSERT_THAT(ptrace(PTRACE_CONT, child_pid, nullptr, nullptr), SyscallSucceeds());
  siginfo_t siginfo = {};
  ASSERT_THAT(waitid(P_PID, child_pid, &siginfo, WEXITED | WNOWAIT), SyscallSucceeds());
  ASSERT_EQ(siginfo.si_code, CLD_EXITED);
  ASSERT_EQ(siginfo.si_status, 0);

  ExpectTracerPid(child_pid, getpid());

  ASSERT_THAT(waitpid(child_pid, &status, 0), SyscallSucceedsWithValue(child_pid));
  EXPECT_TRUE(WIFEXITED(status) && WEXITSTATUS(status) == 0) << "status " << status;
}

// Tests that when a parent tracing its own unreaped zombie child exits, the reparented zombie
// stops reporting the exited parent as its tracer even while the parent remains an unreaped
// zombie itself.
TEST(PtraceTest, ZombieTraceeNotTracedAfterParentTracerExitsAndReparentsIt) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.RunInForkedProcess([]() {
    test_helper::ScopedPipe child_pid_pipe;
    // `parent_helper` configures this process as a child subreaper so `child_pid` reparents here
    // when `parent_pid` exits without reaping it.
    test_helper::ForkHelper parent_helper;
    parent_helper.OnlyWaitForForkedChildren();
    parent_helper.KillChildrenOnDestroy();

    pid_t parent_pid = parent_helper.RunInForkedProcess([&child_pid_pipe]() {
      child_pid_pipe.ReadSide().reset();
      // Fork directly instead of using ForkHelper so the child is not automatically reaped when
      // this parent exits.
      pid_t child_pid = fork();
      ASSERT_THAT(child_pid, SyscallSucceeds());
      if (child_pid == 0) {
        child_pid_pipe.WriteSide().reset();
        ASSERT_THAT(ptrace(PTRACE_TRACEME, 0, nullptr, nullptr), SyscallSucceeds());
        SAFE_SYSCALL(raise(SIGSTOP));
        _exit(0);
      }

      int status = 0;
      ASSERT_THAT(waitpid(child_pid, &status, 0), SyscallSucceedsWithValue(child_pid));
      ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP) << "status " << status;
      ASSERT_THAT(ptrace(PTRACE_CONT, child_pid, nullptr, nullptr), SyscallSucceeds());

      siginfo_t siginfo = {};
      ASSERT_THAT(waitid(P_PID, child_pid, &siginfo, WEXITED | WNOWAIT), SyscallSucceeds());
      ASSERT_EQ(siginfo.si_code, CLD_EXITED);
      ASSERT_EQ(siginfo.si_status, 0);
      ASSERT_NO_FATAL_FAILURE(ExpectTracerPid(child_pid, getpid()));

      ASSERT_THAT(
          HANDLE_EINTR(write(child_pid_pipe.WriteSide().get(), &child_pid, sizeof(child_pid))),
          SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(child_pid))));
    });

    child_pid_pipe.WriteSide().reset();
    pid_t child_pid = -1;
    ASSERT_THAT(HANDLE_EINTR(read(child_pid_pipe.ReadSide().get(), &child_pid, sizeof(child_pid))),
                SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(child_pid))));

    // Wait for `parent_pid` without reaping it so it remains an unreaped zombie while we inspect
    // the reparented `child_pid`.
    siginfo_t siginfo = {};
    ASSERT_THAT(waitid(P_PID, parent_pid, &siginfo, WEXITED | WNOWAIT), SyscallSucceeds());
    ASSERT_EQ(siginfo.si_code, CLD_EXITED);
    ASSERT_EQ(siginfo.si_status, 0);

    // Wait for the reparented zombie child without reaping it, then verify its TracerPid is 0.
    siginfo = {};
    ASSERT_THAT(waitid(P_PID, child_pid, &siginfo, WEXITED | WNOWAIT), SyscallSucceeds());
    ASSERT_EQ(siginfo.si_code, CLD_EXITED);
    ASSERT_EQ(siginfo.si_status, 0);
    ExpectTracerPid(child_pid, 0);

    int status = 0;
    ASSERT_THAT(waitpid(child_pid, &status, 0), SyscallSucceedsWithValue(child_pid));
    EXPECT_TRUE(WIFEXITED(status) && WEXITSTATUS(status) == 0) << "status " << status;
    ASSERT_TRUE(parent_helper.WaitForChild(parent_pid).determined_result);
  });

  EXPECT_TRUE(helper.WaitForChildren());
}

// Returns the total user and system CPU time in `usage`, in microseconds.
int64_t TotalCpuTimeMicros(const struct rusage &usage) {
  auto micros = [](const struct timeval &tv) {
    return (static_cast<int64_t>(tv.tv_sec) * 1'000'000) + static_cast<int64_t>(tv.tv_usec);
  };
  return micros(usage.ru_utime) + micros(usage.ru_stime);
}

// Tests that a subreaper tracer that becomes the real parent of a traced leader's zombie (after
// the original parent exits) reports the zombie's exit status and CPU time, and accumulates that
// CPU time into its children's resource usage when reaping it.
TEST(PtraceTest, SubreaperTracerReapsReparentedTracedLeaderWithCpuTime) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.RunInForkedProcess([] {
    pid_t grandchild_pid = -1;
    // Declared before `subreaper_helper` so this runs after `parent_pid` is killed and reaped,
    // once `grandchild_pid` has reparented here.
    auto cleanup_grandchild = fit::defer([&grandchild_pid] {
      if (grandchild_pid > 0) {
        kill(grandchild_pid, SIGKILL);
        int status = 0;
        while (HANDLE_EINTR(waitpid(grandchild_pid, &status, 0)) > 0) {
        }
      }
    });

    // `subreaper_helper` configures this process as a child subreaper so the traced grandchild
    // reparents here when its parent exits.
    test_helper::ForkHelper subreaper_helper;
    subreaper_helper.OnlyWaitForForkedChildren();
    subreaper_helper.KillChildrenOnDestroy();

    test_helper::ScopedPipe grandchild_pid_pipe;
    test_helper::Rendezvous attached = test_helper::MakeRendezvous();
    test_helper::Rendezvous parent_may_exit = test_helper::MakeRendezvous();

    constexpr int kGrandchildExitStatus = 7;
    pid_t parent_pid = subreaper_helper.RunInForkedProcess(
        [&grandchild_pid_pipe, &attached_poker = attached.poker,
         &parent_may_exit_poker = parent_may_exit.poker,
         attached_holder = std::move(attached.holder),
         parent_may_exit_holder = std::move(parent_may_exit.holder)] mutable {
          grandchild_pid_pipe.ReadSide().reset();
          attached_poker = {};
          parent_may_exit_poker = {};
          // Fork directly instead of using ForkHelper so the grandchild is not automatically
          // reaped when this parent exits.
          pid_t grandchild_pid = fork();
          ASSERT_THAT(grandchild_pid, SyscallSucceeds());
          if (grandchild_pid == 0) {
            // Allow the subreaper (a non-parent) to trace this process.
            ASSERT_THAT(prctl(PR_SET_PTRACER, PR_SET_PTRACER_ANY, 0, 0, 0), SyscallSucceeds());
            pid_t self = getpid();
            ASSERT_THAT(
                HANDLE_EINTR(write(grandchild_pid_pipe.WriteSide().get(), &self, sizeof(self))),
                SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(self))));
            grandchild_pid_pipe.WriteSide().reset();
            attached_holder.hold();
            if (testing::Test::HasFailure()) {
              return;
            }

            // Burn some CPU so the zombie carries non-zero CPU time.
            struct timespec cpu_time = {};
            do {
              ASSERT_THAT(clock_gettime(CLOCK_PROCESS_CPUTIME_ID, &cpu_time), SyscallSucceeds());
            } while (cpu_time.tv_sec == 0 && cpu_time.tv_nsec < 20'000'000);
            _exit(kGrandchildExitStatus);
          }
          grandchild_pid_pipe.WriteSide().reset();
          // Exit without reaping the grandchild once the subreaper has observed its exit, so the
          // grandchild's deferred zombie notification reparents to the subreaper.
          parent_may_exit_holder.hold();
        });

    grandchild_pid_pipe.WriteSide().reset();
    ASSERT_THAT(HANDLE_EINTR(read(grandchild_pid_pipe.ReadSide().get(), &grandchild_pid,
                                  sizeof(grandchild_pid))),
                SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(grandchild_pid))));

    // Attach to the grandchild and let it run to completion.
    ASSERT_THAT(ptrace(PTRACE_ATTACH, grandchild_pid, nullptr, nullptr), SyscallSucceeds());
    int status = 0;
    ASSERT_THAT(waitpid(grandchild_pid, &status, 0), SyscallSucceedsWithValue(grandchild_pid));
    ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP) << "status " << status;
    ASSERT_THAT(ptrace(PTRACE_CONT, grandchild_pid, nullptr, nullptr), SyscallSucceeds());
    attached.poker.poke();

    // Observe the grandchild's exit as its tracer without reaping it.
    siginfo_t siginfo = {};
    ASSERT_THAT(waitid(P_PID, grandchild_pid, &siginfo, WEXITED | WNOWAIT), SyscallSucceeds());
    ASSERT_EQ(siginfo.si_code, CLD_EXITED);
    ASSERT_EQ(siginfo.si_status, kGrandchildExitStatus);

    // Let the parent exit and wait for it without reaping it, so the grandchild has been
    // reparented to this subreaper.
    parent_may_exit.poker.poke();
    siginfo = {};
    ASSERT_THAT(waitid(P_PID, parent_pid, &siginfo, WEXITED | WNOWAIT), SyscallSucceeds());
    ASSERT_EQ(siginfo.si_code, CLD_EXITED);

    struct rusage before = {};
    ASSERT_THAT(getrusage(RUSAGE_CHILDREN, &before), SyscallSucceeds());

    // Peeking reports the grandchild's exit status and CPU time without accumulating it.
    siginfo = {};
    struct rusage peek_usage = {};
    ASSERT_THAT(
        syscall(SYS_waitid, P_PID, grandchild_pid, &siginfo, WEXITED | WNOWAIT, &peek_usage),
        SyscallSucceeds());
    ASSERT_EQ(siginfo.si_code, CLD_EXITED);
    ASSERT_EQ(siginfo.si_status, kGrandchildExitStatus);
    EXPECT_GT(TotalCpuTimeMicros(peek_usage), 0);
    struct rusage after_peek = {};
    ASSERT_THAT(getrusage(RUSAGE_CHILDREN, &after_peek), SyscallSucceeds());
    EXPECT_EQ(TotalCpuTimeMicros(after_peek), TotalCpuTimeMicros(before));

    // Reaping reports the same exit status and CPU time and accumulates it.
    struct rusage reap_usage = {};
    ASSERT_THAT(wait4(grandchild_pid, &status, 0, &reap_usage),
                SyscallSucceedsWithValue(grandchild_pid));
    cleanup_grandchild.cancel();
    EXPECT_TRUE(WIFEXITED(status) && WEXITSTATUS(status) == kGrandchildExitStatus)
        << "status " << status;
    EXPECT_GT(TotalCpuTimeMicros(reap_usage), 0);
    struct rusage after_reap = {};
    ASSERT_THAT(getrusage(RUSAGE_CHILDREN, &after_reap), SyscallSucceeds());
    EXPECT_GT(TotalCpuTimeMicros(after_reap), TotalCpuTimeMicros(before));

    // The grandchild is fully reaped.
    ASSERT_THAT(wait4(grandchild_pid, &status, WNOHANG, nullptr), SyscallFailsWithErrno(ECHILD));

    ASSERT_TRUE(subreaper_helper.WaitForChild(parent_pid).determined_result);
  });

  EXPECT_TRUE(helper.WaitForChildren());
}

TEST(PtraceTest, PtraceAttachesToParentThread) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.RunInForkedProcess([] {
    std::latch fork_done(1);
    std::latch should_exit(1);
    std::atomic<pid_t> tracee_pid{0};

    std::thread ptracer([&tracee_pid, &fork_done, &should_exit] {
      auto notify_fork_done = fit::defer([&fork_done] { fork_done.count_down(); });
      pid_t pid = fork();
      if (pid == 0) {
        // Only make async-signal-safe calls, since the parent process is multithreaded.
        // Can be controlled by the thread that spawned it, but no one else can make it continue.
        if (ptrace(PTRACE_TRACEME, 0, nullptr, nullptr) == 0 && raise(SIGSTOP) == 0) {
          raise(SIGSTOP);
        }
        // PTRACE_O_EXITKILL must kill the tracee once the ptracer thread exits.
        _exit(EXIT_FAILURE);
      }
      // Check fork() in the parent so the child never runs non-async-signal-safe GTest code.
      ASSERT_GT(pid, 0) << "fork() failed: " << strerror(errno);
      auto cleanup_child = fit::defer([pid] {
        kill(pid, SIGKILL);
        HANDLE_EINTR(waitpid(pid, nullptr, 0));
      });

      int status = 0;
      ASSERT_THAT(HANDLE_EINTR(waitpid(pid, &status, 0)), SyscallSucceedsWithValue(pid));
      if (WIFEXITED(status) || WIFSIGNALED(status)) {
        cleanup_child.cancel();
      }
      ASSERT_TRUE(WIFSTOPPED(status));
      ASSERT_THAT(ptrace(PTRACE_SETOPTIONS, pid, nullptr, PTRACE_O_EXITKILL), SyscallSucceeds());
      ASSERT_THAT(ptrace(PTRACE_CONT, pid, nullptr, nullptr), SyscallSucceeds());

      tracee_pid.store(pid);
      cleanup_child.cancel();
      notify_fork_done.call();
      should_exit.wait();
    });
    auto join_ptracer = fit::defer([&] {
      should_exit.count_down();
      ptracer.join();
    });

    fork_done.wait();
    pid_t pid = tracee_pid.load();
    ASSERT_GT(pid, 0);

    bool tracee_stopped = false;
    std::thread another_thread([pid, &tracee_stopped] {
      int status = 0;
      ASSERT_THAT(HANDLE_EINTR(waitpid(pid, &status, 0)), SyscallSucceedsWithValue(pid));
      ASSERT_TRUE(WIFSTOPPED(status));
      tracee_stopped = true;
      EXPECT_THAT(ptrace(PTRACE_CONT, pid, nullptr, nullptr), SyscallFailsWithErrno(ESRCH));
    });
    another_thread.join();
    ASSERT_TRUE(tracee_stopped);

    // tracee is stopped, we know because of the waitpid in another_thread.
    EXPECT_THAT(ptrace(PTRACE_CONT, pid, nullptr, nullptr), SyscallFailsWithErrno(ESRCH));

    join_ptracer.call();

    int status = 0;
    ASSERT_THAT(HANDLE_EINTR(waitpid(pid, &status, 0)), SyscallSucceedsWithValue(pid));
    EXPECT_TRUE(WIFSIGNALED(status) && WTERMSIG(status) == SIGKILL);
  });

  EXPECT_TRUE(helper.WaitForChildren());
}

__attribute__((noinline)) void FunctionToBreak() {
  // Placeholder instruction to be replaced with a breakpoint by tracer.
  // Depending on the architecture, `nop` can be as small as 1 byte, so pad the function with
  // multiple `nop` instructions to ensure that the breakpoint does not overwrite the next
  // instruction.
  asm volatile(
      "nop\n"
      "nop\n"
      "nop\n"
      "nop\n"
      "nop\n"
      "nop\n"
      "nop\n"
      "nop\n");
}

long PokeBreakpoint(pid_t child_pid, const void *breakpoint_addr) {
  errno = 0;
  long original_data = ptrace(PTRACE_PEEKDATA, child_pid, breakpoint_addr, 0);
  if (original_data == -1 && errno != 0) {
    kill(child_pid, SIGKILL);
    ADD_FAILURE() << "PTRACE_PEEKDATA failed: " << strerror(errno) << "(" << errno << ")";
    return -1;
  }

  // Depending on the architecture and bitness, the breakpoint instruction could be smaller than
  // word length. Read original word, and overwrite the breakpoint instruction to it but keep the
  // rest as is.
#if defined(__x86_64__)
  const long break_insn = 0xCC;
  long breakpoint_data = (original_data & ~0xFFL) | break_insn;
#elif defined(__aarch64__)
  const long break_insn = 0xD4200000;
  long breakpoint_data = (original_data & ~0xFFFFFFFFL) | break_insn;
#elif defined(__riscv)
  const long break_insn = 0x00100073;
  long breakpoint_data = (original_data & ~0xFFFFFFFFL) | break_insn;
#else
#error "Unsupported architecture"
#endif

  SAFE_SYSCALL(ptrace(PTRACE_POKEDATA, child_pid, breakpoint_addr, breakpoint_data));
  return original_data;
}

// Sets a breakpoint in the child process using PTRACE_POKEDATA and expects that the child process
// triggers the breakpoint.
class SoftwareBreakpointTest : public ::testing::Test {
 public:
  void TearDown() override {
#if defined(__x86_64__)
    // On x86_64, PC is advanced after a breakpoint instruction, so the child should continue
    // execution and terminate successfully.
    helper_.ExpectSignal(0);
#else
    helper_.ExpectSignal(SIGTRAP);
#endif
    SAFE_SYSCALL(ptrace(PTRACE_DETACH, child_pid_, 0, 0));
    EXPECT_TRUE(helper_.WaitForChildren());

    ResetSignalReceived();
    RestoreSignalMask();
    RestoreSignalAction();
    ClosePipe();
  }

 protected:
  // Set a breakpoint at the given address in the process with ptrace POKEDATA.
  void SetBreakpointAndContinue() const {
    PokeBreakpoint(child_pid_, reinterpret_cast<void *>(&FunctionToBreak));
    if (::testing::Test::HasFailure()) {
      return;
    }
    SAFE_SYSCALL(ptrace(PTRACE_CONT, child_pid_, 0, 0));
  }

  void RunChildInForkedProcess() {
    child_pid_ = helper_.RunInForkedProcess([] {
      SAFE_SYSCALL(ptrace(PTRACE_TRACEME, 0, 0, 0));
      raise(SIGSTOP);
      FunctionToBreak();
    });
    ASSERT_NE(child_pid_, 0);
  }

  void WaitForChildStop(int expected_status) const {
    int status;
    ASSERT_EQ(SAFE_SYSCALL(waitpid(child_pid_, &status, 0)), child_pid_);
    ASSERT_TRUE(WIFSTOPPED(status));
    ASSERT_EQ(WSTOPSIG(status), expected_status);
  }

  void CheckSignalInfo(int signal, int code) const {
    siginfo_t info;
    SAFE_SYSCALL(ptrace(PTRACE_GETSIGINFO, child_pid_, nullptr, &info));
    EXPECT_EQ(info.si_signo, signal);
    EXPECT_EQ(info.si_code, code);
  }

  pid_t ChildPid() const { return child_pid_; }

  int CreateSignalFd(int signum) {
    sigset_t new_mask, old_mask;
    sigemptyset(&new_mask);
    sigaddset(&new_mask, signum);
    SAFE_SYSCALL(sigprocmask(SIG_BLOCK, &new_mask, &old_mask));
    old_sigmask_ = old_mask;

    return SAFE_SYSCALL(signalfd(-1, &new_mask, SFD_CLOEXEC));
  }

  void RestoreSignalMask() {
    if (old_sigmask_) {
      SAFE_SYSCALL(sigprocmask(SIG_SETMASK, &old_sigmask_.value(), nullptr));
      old_sigmask_.reset();
    }
  }

  // Create a pipe and set a signal handler for `signum` that writes a byte to the pipe and
  // records the signal code and status. The old signal handler is saved and restored by
  // `RestoreSignalAction`.
  void CreatePipeAndSetSignalAction(int signum) {
    ASSERT_FALSE(scoped_sigaction_.has_value()) << "Signal action already set";

    SAFE_SYSCALL(pipe2(pipefds_, O_CLOEXEC));
    pipe_write_fd_ = pipefds_[1];

    scoped_sigaction_.emplace(
        signum,
        [](int, siginfo_t *info, void *) {
          ASSERT_THAT(write(pipe_write_fd_, ".", 1), SyscallSucceedsWithValue(1));
          signal_code_ = info->si_code;
          signal_status_ = info->si_status;
        },
        SA_RESTART);
  }

  void RestoreSignalAction() { scoped_sigaction_.reset(); }

  void ClosePipe() {
    if (pipefds_[0] != -1) {
      close(pipefds_[0]);
      pipefds_[0] = -1;
    }
    if (pipefds_[1] != -1) {
      close(pipefds_[1]);
      pipefds_[1] = -1;
      pipe_write_fd_ = -1;
    }
  }

  int pipe_read_fd() const { return pipefds_[0]; }

  static void ResetSignalReceived() {
    signal_code_ = 0;
    signal_status_ = 0;
  }

  // Static inline so that they can be used in signal handlers.
  static inline volatile sig_atomic_t pipe_write_fd_ = -1;
  static inline volatile sig_atomic_t signal_code_ = 0;
  static inline volatile sig_atomic_t signal_status_ = 0;

 private:
  test_helper::ForkHelper helper_;
  pid_t child_pid_;

  std::optional<sigset_t> old_sigmask_;
  std::optional<test_helper::ScopedSigAction> scoped_sigaction_;
  int pipefds_[2] = {-1, -1};
};

TEST_F(SoftwareBreakpointTest, Waitpid) {
  RunChildInForkedProcess();

  // Wait for initial SIGSTOP.
  WaitForChildStop(SIGSTOP);

  CheckSignalInfo(SIGSTOP, SI_TKILL);

  SetBreakpointAndContinue();

  // Wait for breakpoint.
  WaitForChildStop(SIGTRAP);

#if defined(__x86_64__)
  CheckSignalInfo(SIGTRAP, SI_KERNEL);
#else
  CheckSignalInfo(SIGTRAP, TRAP_BRKPT);
#endif
}

TEST_F(SoftwareBreakpointTest, SignalHandlerWithPipe) {
  CreatePipeAndSetSignalAction(SIGCHLD);

  RunChildInForkedProcess();

  // Wait for initial SIGSTOP.
  char c;
  ASSERT_THAT(read(pipe_read_fd(), &c, 1), SyscallSucceedsWithValue(1));
  EXPECT_EQ(c, '.');

  EXPECT_EQ(signal_code_, CLD_TRAPPED);
  EXPECT_EQ(signal_status_, SIGSTOP);

  CheckSignalInfo(SIGSTOP, SI_TKILL);

  ResetSignalReceived();

  SetBreakpointAndContinue();

  // Wait for breakpoint.
  ASSERT_THAT(read(pipe_read_fd(), &c, 1), SyscallSucceedsWithValue(1));
  EXPECT_EQ(c, '.');

  EXPECT_EQ(signal_code_, CLD_TRAPPED);
  EXPECT_EQ(signal_status_, SIGTRAP);

#if defined(__x86_64__)
  CheckSignalInfo(SIGTRAP, SI_KERNEL);
#else
  CheckSignalInfo(SIGTRAP, TRAP_BRKPT);
#endif
}

// Similar to SignalHandlerWithPipe, but waits on a ppoll of the pipe, instead of a blocking read.
// This emulates LLDB's main loop on Posix systems.
TEST_F(SoftwareBreakpointTest, SignalHandlerWithPoll) {
  CreatePipeAndSetSignalAction(SIGCHLD);

  RunChildInForkedProcess();

  // Wait for initial SIGSTOP.
  struct pollfd pfds[] = {{.fd = pipe_read_fd(), .events = POLLIN}};
  int ret = HANDLE_EINTR(ppoll(pfds, 1, nullptr, nullptr));
  ASSERT_EQ(ret, 1);

  char c;
  ASSERT_THAT(read(pipe_read_fd(), &c, 1), SyscallSucceedsWithValue(1));
  EXPECT_EQ(c, '.');

  EXPECT_EQ(signal_code_, CLD_TRAPPED);
  EXPECT_EQ(signal_status_, SIGSTOP);

  CheckSignalInfo(SIGSTOP, SI_TKILL);

  ResetSignalReceived();

  SetBreakpointAndContinue();

  // Wait for breakpoint.
  ret = HANDLE_EINTR(ppoll(pfds, 1, nullptr, nullptr));
  ASSERT_EQ(ret, 1);

  ASSERT_THAT(read(pipe_read_fd(), &c, 1), SyscallSucceedsWithValue(1));
  EXPECT_EQ(c, '.');

  EXPECT_EQ(signal_code_, CLD_TRAPPED);
  EXPECT_EQ(signal_status_, SIGTRAP);

#if defined(__x86_64__)
  CheckSignalInfo(SIGTRAP, SI_KERNEL);
#else
  CheckSignalInfo(SIGTRAP, TRAP_BRKPT);
#endif
}

TEST_F(SoftwareBreakpointTest, Signalfd) {
  int sfd = CreateSignalFd(SIGCHLD);

  RunChildInForkedProcess();

  // Expect initial SIGSTOP via signalfd
  struct signalfd_siginfo ssi;
  ASSERT_EQ(SAFE_SYSCALL(read(sfd, &ssi, sizeof(ssi))), static_cast<ssize_t>(sizeof(ssi)));
  EXPECT_EQ(ssi.ssi_signo, static_cast<uint32_t>(SIGCHLD));
  EXPECT_EQ(ssi.ssi_pid, static_cast<uint32_t>(ChildPid()));
  EXPECT_EQ(ssi.ssi_code, CLD_TRAPPED);
  EXPECT_EQ(ssi.ssi_status, SIGSTOP);

  WaitForChildStop(SIGSTOP);
  CheckSignalInfo(SIGSTOP, SI_TKILL);

  SetBreakpointAndContinue();

  // Expect breakpoint SIGCHLD via signalfd
  ASSERT_EQ(SAFE_SYSCALL(read(sfd, &ssi, sizeof(ssi))), static_cast<ssize_t>(sizeof(ssi)));
  EXPECT_EQ(ssi.ssi_signo, static_cast<uint32_t>(SIGCHLD));
  EXPECT_EQ(ssi.ssi_pid, static_cast<uint32_t>(ChildPid()));
  EXPECT_EQ(ssi.ssi_code, CLD_TRAPPED);
  EXPECT_EQ(ssi.ssi_status, SIGTRAP);

  WaitForChildStop(SIGTRAP);
#if defined(__x86_64__)
  CheckSignalInfo(SIGTRAP, SI_KERNEL);
#else
  CheckSignalInfo(SIGTRAP, TRAP_BRKPT);
#endif

  close(sfd);
}

// Verifies single-stepping a tracee using PTRACE_SINGLESTEP.
class SingleStepTest : public ::testing::Test {
 protected:
  void SetUp() override {
    child_pid_ = helper_.RunInForkedProcess([] {
      SAFE_SYSCALL(ptrace(PTRACE_TRACEME, 0, 0, 0));
      raise(SIGSTOP);
      volatile int counter = 0;
      counter += 1;
      counter += 1;
      counter += 1;
      counter += 1;
      counter += 1;
      counter += 1;
      counter += 1;
      counter += 1;
      counter += 1;
      counter += 1;
      _exit(0);
    });
    ASSERT_NE(child_pid_, 0);
  }
  void TearDown() override {
    if (child_pid_ > 0) {
      // Detach to let the child finish executing and terminate cleanly if it was stopped.
      // Do not use SAFE_SYSCALL in case the child has already exited.
      ptrace(PTRACE_DETACH, child_pid_, 0, 0);
      EXPECT_TRUE(helper_.WaitForChildren());
    }
  }

  void WaitForChildStop(int expected_status) const {
    int status;
    ASSERT_EQ(SAFE_SYSCALL(waitpid(child_pid_, &status, 0)), child_pid_);
    ASSERT_TRUE(WIFSTOPPED(status));
    ASSERT_EQ(WSTOPSIG(status), expected_status);
  }

  void CheckSignalInfo(int signal, int code) const {
    siginfo_t info;
    SAFE_SYSCALL(ptrace(PTRACE_GETSIGINFO, child_pid_, nullptr, &info));
    EXPECT_EQ(info.si_signo, signal);
    EXPECT_EQ(info.si_code, code);
  }

  uintptr_t GetInstructionPointer() const {
    struct user_regs_struct regs;
    struct iovec iov = {
        .iov_base = &regs,
        .iov_len = sizeof(regs),
    };
    SAFE_SYSCALL(ptrace(PTRACE_GETREGSET, child_pid_, NT_PRSTATUS, &iov));
#if defined(__x86_64__)
    return regs.rip;
#elif defined(__aarch64__) || defined(__riscv)
    return regs.pc;
#else
#error "Unsupported architecture"
#endif
  }

  pid_t ChildPid() const { return child_pid_; }

 private:
  test_helper::ForkHelper helper_;
  pid_t child_pid_ = -1;
};

TEST_F(SingleStepTest, InstructionPointerAdvances) {
  // Wait for initial SIGSTOP.
  ASSERT_NO_FATAL_FAILURE(WaitForChildStop(SIGSTOP));
  CheckSignalInfo(SIGSTOP, SI_TKILL);

  uintptr_t pc_before = GetInstructionPointer();
  ASSERT_THAT(ptrace(PTRACE_SINGLESTEP, ChildPid(), 0, 0), SyscallSucceeds());

  // Wait for single-step trap.
  ASSERT_NO_FATAL_FAILURE(WaitForChildStop(SIGTRAP));
  CheckSignalInfo(SIGTRAP, TRAP_TRACE);

  uintptr_t pc_after = GetInstructionPointer();
  EXPECT_NE(pc_before, pc_after);
}

TEST_F(SingleStepTest, ConsecutiveSteps) {
  // Wait for initial SIGSTOP.
  ASSERT_NO_FATAL_FAILURE(WaitForChildStop(SIGSTOP));
  CheckSignalInfo(SIGSTOP, SI_TKILL);

  uintptr_t last_pc = GetInstructionPointer();
  constexpr int kNumSteps = 5;
  for (int i = 0; i < kNumSteps; ++i) {
    ASSERT_THAT(ptrace(PTRACE_SINGLESTEP, ChildPid(), 0, 0), SyscallSucceeds());
    ASSERT_NO_FATAL_FAILURE(WaitForChildStop(SIGTRAP));
    CheckSignalInfo(SIGTRAP, TRAP_TRACE);

    uintptr_t current_pc = GetInstructionPointer();
    EXPECT_NE(current_pc, last_pc);
    last_pc = current_pc;
  }
}

// Executing an undefined instruction (that is not the architecture's breakpoint instruction) should
// report SIGILL.
TEST(PtraceTest, UndefinedInstructionSignal) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();

  pid_t child_pid = helper.RunInForkedProcess([] {
#if defined(__aarch64__)
    // Execute a generic undefined instruction on ARM64 (not a breakpoint)
    asm volatile(".inst 0x00000000");
#elif defined(__x86_64__)
    // Execute a generic undefined instruction on x86_64 (ud2)
    asm volatile("ud2");
#elif defined(__riscv)
    // Execute a generic undefined instruction on RISC-V (0x00000000 is always illegal)
    asm volatile(".word 0x00000000");
#else
#error "Unsupported architecture"
#endif
    _exit(1);  // Should not be reached
  });

  ASSERT_NE(child_pid, 0);

  EXPECT_TRUE(helper.WaitForChild(child_pid, /*expected_exit_status=*/0, SIGILL).determined_result);
}

// Create 2 memory mappings next to each other, and poke to a memory address that spans both
// mappings. Use file-backed mapping so that they are guaranteed to be distinct VMOs.
//
// |--------- reserved memory region ---------|
// |----- mapping1 -----||----- mapping2 -----|
//                     [word]
TEST(PtraceTest, PokeAcrossMappings) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  void *memory_region = mmap(nullptr, 2 * page_size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(memory_region, MAP_FAILED) << strerror(errno);

  test_helper::ScopedTempFD tempfile1, tempfile2;
  SAFE_SYSCALL(ftruncate(tempfile1.fd(), page_size));
  SAFE_SYSCALL(ftruncate(tempfile2.fd(), page_size));

  void *mapping1 =
      mmap(memory_region, page_size, PROT_READ, MAP_PRIVATE | MAP_FIXED, tempfile1.fd(), 0);
  ASSERT_NE(mapping1, MAP_FAILED) << strerror(errno);

  uintptr_t mapping2_addr = reinterpret_cast<uintptr_t>(memory_region) + page_size;
  void *mapping2 = mmap(reinterpret_cast<void *>(mapping2_addr), page_size, PROT_READ,
                        MAP_PRIVATE | MAP_FIXED, tempfile2.fd(), 0);
  ASSERT_NE(mapping2, MAP_FAILED) << strerror(errno);

  // Set the poke address 1 byte before the start of the second mapping.
  void *poke_addr = reinterpret_cast<void *>(mapping2_addr - 1);

  test_helper::ForkHelper fork_helper;
  pid_t child_pid = fork_helper.RunInForkedProcess([&] {
    SAFE_SYSCALL(ptrace(PTRACE_TRACEME, 0, 0, 0));
    raise(SIGSTOP);
    unsigned long value;
    memcpy(&value, poke_addr, sizeof(unsigned long));
    ASSERT_EQ(value, 0xBEEFUL);
    _exit(0);
  });
  ASSERT_NE(child_pid, 0);

  // Wait for child process to hit SIGSTOP.
  int status = 0;
  SAFE_SYSCALL(waitpid(child_pid, &status, 0));
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP) << std::hex << status;

  EXPECT_THAT(ptrace(PTRACE_POKEDATA, child_pid, poke_addr, 0xBEEFUL), SyscallSucceeds());

  SAFE_SYSCALL(ptrace(PTRACE_DETACH, child_pid, 0, 0));
  ASSERT_TRUE(fork_helper.WaitForChildren());
}

enum class BackingType {
  ANONYMOUS,
  MEMFD,
  READ_ONLY_FILE,
  WRITABLE_FILE,
};

std::string BackingTypeName(const testing::TestParamInfo<BackingType> &info) {
  switch (info.param) {
    case BackingType::ANONYMOUS:
      return "Anonymous";
    case BackingType::MEMFD:
      return "Memfd";
    case BackingType::READ_ONLY_FILE:
      return "ReadOnlyFile";
    case BackingType::WRITABLE_FILE:
      return "WritableFile";
  }
}

template <int map_flags, int prot_flags>
class PokeInMappingTest : public testing::TestWithParam<BackingType> {
 public:
  void SetUp() override {
    const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
    len_ = 2 * page_size;
    int flags = map_flags;
    int fd = -1;
    switch (GetParam()) {
      case BackingType::ANONYMOUS:
        flags |= MAP_ANONYMOUS;
        break;
      case BackingType::MEMFD:
        fd = memfd_create("ptrace_test", 0);
        SAFE_SYSCALL(ftruncate(fd, len_));
        ASSERT_NE(fd, -1) << strerror(errno);
        break;
      case BackingType::READ_ONLY_FILE:
        fd = open("/proc/self/exe", O_RDONLY);
        ASSERT_NE(fd, -1) << strerror(errno);
        break;
      case BackingType::WRITABLE_FILE:
        fd = temp_file_.fd();
        ASSERT_NE(fd, -1) << "ScopedTempFD is -1";
        SAFE_SYSCALL(ftruncate(fd, len_));
        break;
    }
    mapping_ = mmap(nullptr, len_, prot_flags, flags, fd, 0);
    ASSERT_NE(mapping_, MAP_FAILED) << strerror(errno);

    if (fd != -1) {
      close(fd);
    }
  }

  void TearDown() override {
    SAFE_SYSCALL(ptrace(PTRACE_DETACH, child_pid_, 0, 0));
    ASSERT_TRUE(helper_.WaitForChildren());
  }

  // If `assert_memory_after_stop` is true, checks that the first byte of memory is modified by
  // ptrace_pokedata.
  void CreateChildProcess(bool assert_memory_after_stop) {
    helper_.OnlyWaitForForkedChildren();
    child_pid_ = helper_.RunInForkedProcess([&] {
      SAFE_SYSCALL(ptrace(PTRACE_TRACEME, 0, 0, 0));
      raise(SIGSTOP);
      if (assert_memory_after_stop) {
        SAFE_SYSCALL(mprotect(mapping_, len_, PROT_READ));
        ASSERT_EQ(static_cast<const volatile unsigned long *>(mapping_)[0], 0xBBUL);
      }
      _exit(0);
    });
    ASSERT_NE(child_pid_, 0);
  }

  // Wait for the child process to hit SIGSTOP.
  // After this call, the child process is stopped and ptrace is attached.
  void WaitForChildStop() {
    int status = 0;
    SAFE_SYSCALL(waitpid(child_pid_, &status, 0));
    ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP) << std::hex << status;
  }

 protected:
  test_helper::ForkHelper helper_;
  test_helper::ScopedTempFD temp_file_;
  pid_t child_pid_ = 0;
  void *mapping_ = nullptr;
  size_t len_ = 0;
};

// Poking in private memory should work, regardless of the backing and permissions.
using PokeInPrivateMappingTest = PokeInMappingTest<MAP_PRIVATE, PROT_NONE>;

TEST_P(PokeInPrivateMappingTest, Data) {
  CreateChildProcess(/*assert_memory_after_stop=*/true);
  WaitForChildStop();
  EXPECT_THAT(ptrace(PTRACE_POKEDATA, child_pid_, mapping_, 0xBB), SyscallSucceeds());
}

TEST_P(PokeInPrivateMappingTest, Text) {
  CreateChildProcess(/*assert_memory_after_stop=*/true);
  WaitForChildStop();
  EXPECT_THAT(ptrace(PTRACE_POKETEXT, child_pid_, mapping_, 0xBB), SyscallSucceeds());
}

INSTANTIATE_TEST_SUITE_P(PtracePokeMemory, PokeInPrivateMappingTest,
                         testing::Values(BackingType::ANONYMOUS, BackingType::MEMFD,
                                         BackingType::READ_ONLY_FILE, BackingType::WRITABLE_FILE),
                         &BackingTypeName);

using PokeInPrivateROMappingTest = PokeInMappingTest<MAP_PRIVATE, PROT_READ>;

TEST_P(PokeInPrivateROMappingTest, Data) {
  CreateChildProcess(/*assert_memory_after_stop=*/true);
  WaitForChildStop();
  EXPECT_THAT(ptrace(PTRACE_POKEDATA, child_pid_, mapping_, 0xBB), SyscallSucceeds());
}

TEST_P(PokeInPrivateROMappingTest, Text) {
  CreateChildProcess(/*assert_memory_after_stop=*/true);
  WaitForChildStop();
  EXPECT_THAT(ptrace(PTRACE_POKETEXT, child_pid_, mapping_, 0xBB), SyscallSucceeds());
}

INSTANTIATE_TEST_SUITE_P(PtracePokeMemory, PokeInPrivateROMappingTest,
                         testing::Values(BackingType::ANONYMOUS, BackingType::MEMFD,
                                         BackingType::READ_ONLY_FILE, BackingType::WRITABLE_FILE),
                         &BackingTypeName);

using PokeInPrivateRWMappingTest = PokeInMappingTest<MAP_PRIVATE, PROT_READ | PROT_WRITE>;

TEST_P(PokeInPrivateRWMappingTest, Data) {
  CreateChildProcess(/*assert_memory_after_stop=*/true);
  WaitForChildStop();
  EXPECT_THAT(ptrace(PTRACE_POKEDATA, child_pid_, mapping_, 0xBB), SyscallSucceeds());
}

TEST_P(PokeInPrivateRWMappingTest, Text) {
  CreateChildProcess(/*assert_memory_after_stop=*/true);
  WaitForChildStop();
  EXPECT_THAT(ptrace(PTRACE_POKETEXT, child_pid_, mapping_, 0xBB), SyscallSucceeds());
}

INSTANTIATE_TEST_SUITE_P(PtracePokeMemory, PokeInPrivateRWMappingTest,
                         testing::Values(BackingType::ANONYMOUS, BackingType::MEMFD,
                                         BackingType::READ_ONLY_FILE, BackingType::WRITABLE_FILE),
                         &BackingTypeName);

using PokeInPrivateRXMappingTest = PokeInMappingTest<MAP_PRIVATE, PROT_READ | PROT_EXEC>;

TEST_P(PokeInPrivateRXMappingTest, Data) {
  CreateChildProcess(/*assert_memory_after_stop=*/true);
  WaitForChildStop();
  EXPECT_THAT(ptrace(PTRACE_POKEDATA, child_pid_, mapping_, 0xBB), SyscallSucceeds());
}

TEST_P(PokeInPrivateRXMappingTest, Text) {
  CreateChildProcess(/*assert_memory_after_stop=*/true);
  WaitForChildStop();
  EXPECT_THAT(ptrace(PTRACE_POKETEXT, child_pid_, mapping_, 0xBB), SyscallSucceeds());
}

INSTANTIATE_TEST_SUITE_P(PtracePokeMemory, PokeInPrivateRXMappingTest,
                         testing::Values(BackingType::ANONYMOUS, BackingType::MEMFD,
                                         BackingType::READ_ONLY_FILE, BackingType::WRITABLE_FILE),
                         &BackingTypeName);

using PokeInPrivateRWXMappingTest =
    PokeInMappingTest<MAP_PRIVATE, PROT_READ | PROT_WRITE | PROT_EXEC>;

TEST_P(PokeInPrivateRWXMappingTest, Data) {
  CreateChildProcess(/*assert_memory_after_stop=*/true);
  WaitForChildStop();
  EXPECT_THAT(ptrace(PTRACE_POKEDATA, child_pid_, mapping_, 0xBB), SyscallSucceeds());
}

TEST_P(PokeInPrivateRWXMappingTest, Text) {
  CreateChildProcess(/*assert_memory_after_stop=*/true);
  WaitForChildStop();
  EXPECT_THAT(ptrace(PTRACE_POKETEXT, child_pid_, mapping_, 0xBB), SyscallSucceeds());
}

INSTANTIATE_TEST_SUITE_P(PtracePokeMemory, PokeInPrivateRWXMappingTest,
                         testing::Values(BackingType::ANONYMOUS, BackingType::MEMFD,
                                         BackingType::READ_ONLY_FILE, BackingType::WRITABLE_FILE),
                         &BackingTypeName);

// Poking in shared memory doesn't work, unless the process has writable permissions.
using PokeInSharedMappingTest = PokeInMappingTest<MAP_SHARED, PROT_NONE>;

TEST_P(PokeInSharedMappingTest, Data) {
  CreateChildProcess(/*assert_memory_after_stop=*/false);
  WaitForChildStop();
  EXPECT_THAT(ptrace(PTRACE_POKEDATA, child_pid_, mapping_, 0xBB), SyscallFailsWithErrno(EIO));
}

TEST_P(PokeInSharedMappingTest, Text) {
  CreateChildProcess(/*assert_memory_after_stop=*/false);
  WaitForChildStop();
  EXPECT_THAT(ptrace(PTRACE_POKETEXT, child_pid_, mapping_, 0xBB), SyscallFailsWithErrno(EIO));
}

INSTANTIATE_TEST_SUITE_P(PtracePokeMemory, PokeInSharedMappingTest,
                         testing::Values(BackingType::ANONYMOUS, BackingType::MEMFD,
                                         BackingType::READ_ONLY_FILE, BackingType::WRITABLE_FILE),
                         &BackingTypeName);

using PokeInSharedROMappingTest = PokeInMappingTest<MAP_SHARED, PROT_READ>;

TEST_P(PokeInSharedROMappingTest, Data) {
  CreateChildProcess(/*assert_memory_after_stop=*/false);
  WaitForChildStop();
  EXPECT_THAT(ptrace(PTRACE_POKEDATA, child_pid_, mapping_, 0xBB), SyscallFailsWithErrno(EIO));
}

TEST_P(PokeInSharedROMappingTest, Text) {
  CreateChildProcess(/*assert_memory_after_stop=*/false);
  WaitForChildStop();
  EXPECT_THAT(ptrace(PTRACE_POKETEXT, child_pid_, mapping_, 0xBB), SyscallFailsWithErrno(EIO));
}

INSTANTIATE_TEST_SUITE_P(PtracePokeMemory, PokeInSharedROMappingTest,
                         testing::Values(BackingType::ANONYMOUS, BackingType::MEMFD,
                                         BackingType::READ_ONLY_FILE, BackingType::WRITABLE_FILE),
                         &BackingTypeName);

using PokeInSharedRWMappingTest = PokeInMappingTest<MAP_SHARED, PROT_READ | PROT_WRITE>;

TEST_P(PokeInSharedRWMappingTest, Data) {
  CreateChildProcess(/*assert_memory_after_stop=*/true);
  WaitForChildStop();
  EXPECT_THAT(ptrace(PTRACE_POKEDATA, child_pid_, mapping_, 0xBB), SyscallSucceeds());
  EXPECT_EQ(static_cast<const volatile unsigned long *>(mapping_)[0], 0xBBUL);
}

TEST_P(PokeInSharedRWMappingTest, Text) {
  CreateChildProcess(/*assert_memory_after_stop=*/true);
  WaitForChildStop();
  EXPECT_THAT(ptrace(PTRACE_POKETEXT, child_pid_, mapping_, 0xBB), SyscallSucceeds());
  EXPECT_EQ(static_cast<const volatile unsigned long *>(mapping_)[0], 0xBBUL);
}

// Skip READ_ONLY_FILE because we cannot create writable memory from read-only file.
INSTANTIATE_TEST_SUITE_P(PtracePokeMemory, PokeInSharedRWMappingTest,
                         testing::Values(BackingType::ANONYMOUS, BackingType::MEMFD,
                                         BackingType::WRITABLE_FILE),
                         &BackingTypeName);

using PokeInSharedRXMappingTest = PokeInMappingTest<MAP_SHARED, PROT_READ | PROT_EXEC>;

TEST_P(PokeInSharedRXMappingTest, Data) {
  CreateChildProcess(/*assert_memory_after_stop=*/false);
  WaitForChildStop();
  EXPECT_THAT(ptrace(PTRACE_POKEDATA, child_pid_, mapping_, 0xBB), SyscallFailsWithErrno(EIO));
}

TEST_P(PokeInSharedRXMappingTest, Text) {
  CreateChildProcess(/*assert_memory_after_stop=*/false);
  WaitForChildStop();
  EXPECT_THAT(ptrace(PTRACE_POKETEXT, child_pid_, mapping_, 0xBB), SyscallFailsWithErrno(EIO));
}

INSTANTIATE_TEST_SUITE_P(PtracePokeMemory, PokeInSharedRXMappingTest,
                         testing::Values(BackingType::ANONYMOUS, BackingType::MEMFD,
                                         BackingType::READ_ONLY_FILE, BackingType::WRITABLE_FILE),
                         &BackingTypeName);

using PokeInSharedRWXMappingTest =
    PokeInMappingTest<MAP_SHARED, PROT_READ | PROT_WRITE | PROT_EXEC>;

TEST_P(PokeInSharedRWXMappingTest, Data) {
  CreateChildProcess(/*assert_memory_after_stop=*/true);
  WaitForChildStop();
  EXPECT_THAT(ptrace(PTRACE_POKEDATA, child_pid_, mapping_, 0xBB), SyscallSucceeds());
  EXPECT_EQ(static_cast<const volatile unsigned long *>(mapping_)[0], 0xBBUL);
}

TEST_P(PokeInSharedRWXMappingTest, Text) {
  CreateChildProcess(/*assert_memory_after_stop=*/true);
  WaitForChildStop();
  EXPECT_THAT(ptrace(PTRACE_POKETEXT, child_pid_, mapping_, 0xBB), SyscallSucceeds());
  EXPECT_EQ(static_cast<const volatile unsigned long *>(mapping_)[0], 0xBBUL);
}

// Skip READ_ONLY_FILE because we cannot create writable memory from read-only file.
INSTANTIATE_TEST_SUITE_P(PtracePokeMemory, PokeInSharedRWXMappingTest,
                         testing::Values(BackingType::ANONYMOUS, BackingType::MEMFD,
                                         BackingType::WRITABLE_FILE),
                         &BackingTypeName);

class PokeInKernelMappingTest : public testing::Test {
 public:
  void SetUp() override {
    fork_helper_.OnlyWaitForForkedChildren();
    fork_helper_.ExpectSignal(SIGKILL);
    child_pid_ = fork_helper_.RunInForkedProcess([&] {
      SAFE_SYSCALL(ptrace(PTRACE_TRACEME, 0, 0, 0));
      raise(SIGSTOP);
      _exit(0);
    });
    ASSERT_NE(child_pid_, 0);

    int status = 0;
    SAFE_SYSCALL(waitpid(child_pid_, &status, 0));
    ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP) << std::hex << status;
  }

  void TearDown() override {
    SAFE_SYSCALL(kill(child_pid_, SIGKILL));
    EXPECT_TRUE(fork_helper_.WaitForChildren());
  }

  // Read child process'es mappings to find the region with given mapping_name.
  std::optional<test_helper::MemoryMapping> GetChildMapping(const std::string &mapping_name) const {
    std::string child_maps;
    if (!files::ReadFileToString("/proc/" + std::to_string(child_pid_) + "/maps", &child_maps)) {
      return std::nullopt;
    }

    return test_helper::find_memory_mapping(
        [&](const test_helper::MemoryMapping &mapping) { return mapping.pathname == mapping_name; },
        child_maps);
  }

 protected:
  test_helper::ForkHelper fork_helper_;
  pid_t child_pid_;
};

TEST_F(PokeInKernelMappingTest, VDSO) {
  auto mapping = GetChildMapping("[vdso]");
  EXPECT_THAT(ptrace(PTRACE_POKEDATA, child_pid_, mapping->start, 0xBB), SyscallSucceeds());
}

TEST_F(PokeInKernelMappingTest, VVAR) {
  auto mapping = GetChildMapping("[vvar]");
  EXPECT_THAT(ptrace(PTRACE_POKEDATA, child_pid_, mapping->start, 0xBB),
              SyscallFailsWithErrno(EIO));
}

TEST(PtraceTest, MaskedSignalDelivery) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  pid_t pid = helper.RunInForkedProcess([] {
    sigset_t mask;
    sigemptyset(&mask);
    sigaddset(&mask, SIGSTOP);  // SIGSTOP cannot be blocked.
    sigaddset(&mask, SIGTRAP);  // SIGTRAP can be blocked.
    ASSERT_THAT(sigprocmask(SIG_BLOCK, &mask, nullptr), SyscallSucceeds());

    SAFE_SYSCALL(ptrace(PTRACE_TRACEME, 0, nullptr, nullptr));
    // Signal with SIGSTOP, expecting that it is not blocked.
    // This should stop this process.
    raise(SIGSTOP);

    // Signal with SIGTRAP, expecting that it is blocked.
    // This should not stop this process, and should remain in the signal queue.
    raise(SIGTRAP);

    sigset_t pending;
    sigemptyset(&pending);
    SAFE_SYSCALL(sigpending(&pending));
    ASSERT_FALSE(sigismember(&pending, SIGSTOP));
    ASSERT_TRUE(sigismember(&pending, SIGTRAP));
  });

  int status;
  ASSERT_EQ(waitpid(pid, &status, 0), pid);
  EXPECT_TRUE(WIFSTOPPED(status)) << "status: " << std::hex << status;
  EXPECT_EQ(WSTOPSIG(status), SIGSTOP) << "status: " << std::hex << status;

  SAFE_SYSCALL(ptrace(PTRACE_CONT, pid, nullptr, nullptr));

  // Child should exit, i.e. not stop at SIGTRAP.
  EXPECT_TRUE(helper.WaitForChild(pid).determined_result);
}

TEST(PtraceTest, PtraceEventStopWithMaskedSigtrap) {
  // Pipe for synchronization, so that the parent can seize the child.
  int pipefds[2];
  ASSERT_THAT(pipe2(pipefds, O_CLOEXEC), SyscallSucceeds());
  fbl::unique_fd pipe_read(pipefds[0]);
  fbl::unique_fd pipe_write(pipefds[1]);

  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  pid_t child_pid = helper.RunInForkedProcess([&] {
    pipe_write.reset();

    // Block SIGTRAP signal.
    sigset_t mask;
    sigemptyset(&mask);
    sigaddset(&mask, SIGTRAP);
    ASSERT_THAT(sigprocmask(SIG_BLOCK, &mask, nullptr), SyscallSucceeds());

    // Wait for parent to seize this process.
    char c;
    ASSERT_THAT(read(pipe_read.get(), &c, 1), SyscallSucceedsWithValue(1));

    // Fork a grandchild process.
    pid_t grandchild_pid = fork();
    ASSERT_GE(grandchild_pid, 0);

    // Exit immediately. The tracer (test process) will reap the grandchild.
    _exit(0);
  });

  pipe_read.reset();
  ASSERT_THAT(ptrace(PTRACE_SEIZE, child_pid, 0, PTRACE_O_TRACEFORK), SyscallSucceeds());
  ASSERT_THAT(write(pipe_write.get(), "a", 1), SyscallSucceedsWithValue(1));

  int status;
  ASSERT_EQ(HANDLE_EINTR(waitpid(child_pid, &status, 0)), child_pid);
  EXPECT_TRUE(WIFSTOPPED(status)) << "status: " << std::hex << status;
  EXPECT_EQ(status >> 8, (SIGTRAP | (PTRACE_EVENT_FORK << 8))) << "status: " << std::hex << status;

  pid_t grandchild_pid = 0;
  ASSERT_THAT(get_event_msg<pid_t>(child_pid, &grandchild_pid), SyscallSucceeds());
  ASSERT_GT(grandchild_pid, 0);

  ASSERT_EQ(HANDLE_EINTR(waitpid(grandchild_pid, &status, 0)), grandchild_pid);
  EXPECT_TRUE(WIFSTOPPED(status)) << "status: " << std::hex << status;
  EXPECT_EQ(status >> 8, (SIGTRAP | (PTRACE_EVENT_STOP << 8))) << "status: " << std::hex << status;

  ASSERT_THAT(ptrace(PTRACE_CONT, child_pid, 0, 0), SyscallSucceeds());
  ASSERT_THAT(ptrace(PTRACE_CONT, grandchild_pid, 0, 0), SyscallSucceeds());

  ASSERT_TRUE(helper.WaitForChild(child_pid).determined_result);
  ASSERT_TRUE(helper.WaitForChild(grandchild_pid).determined_result);

  ptrace(PTRACE_DETACH, grandchild_pid, 0, 0);
  ptrace(PTRACE_DETACH, child_pid, 0, 0);
}

TEST(PtraceTest, PtraceAttachesDuringPpoll) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  pid_t child_pid = helper.RunInForkedProcess([&] {
    sigset_t mask;
    sigemptyset(&mask);
    sigaddset(&mask, SIGUSR1);
    ASSERT_THAT(sigprocmask(SIG_BLOCK, &mask, nullptr), SyscallSucceeds());

    // Handle SIGUSR1.
    static volatile sig_atomic_t sigusr1_received = 0;
    struct sigaction sa = {};
    sa.sa_handler = [](int) { sigusr1_received = 1; };
    sigaction(SIGUSR1, &sa, nullptr);

    // Block on ppoll.
    sigset_t ppoll_mask;
    sigemptyset(&ppoll_mask);
    ASSERT_THAT(ppoll(nullptr, 0, nullptr, &ppoll_mask), SyscallFailsWithErrno(EINTR));

    EXPECT_TRUE(sigusr1_received);
  });
  ASSERT_NE(child_pid, 0);

  ASSERT_TRUE(test_helper::WaitUntilBlocked(child_pid, true));

  ASSERT_THAT(ptrace(PTRACE_ATTACH, child_pid, 0, 0), SyscallSucceeds());
  int status;
  ASSERT_EQ(child_pid, waitpid(child_pid, &status, 0));
  ASSERT_TRUE(WIFSTOPPED(status)) << "status: " << std::hex << status;
  EXPECT_EQ(WSTOPSIG(status), SIGSTOP);

  ASSERT_THAT(ptrace(PTRACE_DETACH, child_pid, 0, 0), SyscallSucceeds());

  // Check that child should go back to being blocked on ppoll.
  ASSERT_EQ(0, waitpid(child_pid, &status, WNOHANG));

  // Allow the child to return from ppoll and exit.
  kill(child_pid, SIGUSR1);
}

TEST(PtraceTest, PtraceAttachesDuringPpollAndSignal) {
  test_helper::ScopedPipe pipe;

  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  pid_t child_pid = helper.RunInForkedProcess([&pipe] {
    pipe.WriteSide().reset();

    sigset_t mask;
    sigemptyset(&mask);
    sigaddset(&mask, SIGUSR1);
    ASSERT_THAT(sigprocmask(SIG_BLOCK, &mask, nullptr), SyscallSucceeds());

    // Handle SIGUSR1.
    static volatile sig_atomic_t sigusr1_received = 0;
    struct sigaction sa = {};
    sa.sa_handler = [](int) { sigusr1_received = 1; };
    sigaction(SIGUSR1, &sa, nullptr);

    // Block on ppoll waiting for the pipe to become readable.
    sigset_t ppoll_mask;
    sigemptyset(&ppoll_mask);
    struct pollfd pfd = {.fd = pipe.ReadSide().get(), .events = POLLIN};
    struct timespec timeout = {.tv_sec = 10, .tv_nsec = 0};

    // While blocked on the first ppoll, the parent will ptrace-attach, and send a SIGUSR1 signal.
    // The parent will intercept this signal and suppress it, so that the signal is not delivered.
    // On Linux, this happens transparently and ppoll returns success once unblocked, but on Starnix
    // it returns EINTR after the signal is suppressed.
    // TODO(wintermelons): Fix this so that ppoll returns success.
    ppoll(&pfd, 1, &timeout, &ppoll_mask);

    // Block on ppoll again. By doing 2 ppolls in quick succession, this occasionally triggers a
    // race condition where the signal mask is not updated correctly.
    struct timespec zero_timeout = {};
    ASSERT_THAT(ppoll(nullptr, 0, &zero_timeout, &ppoll_mask), SyscallSucceeds());

    // Check if temporary signal mask leaked
    sigset_t current_mask;
    ASSERT_THAT(sigprocmask(SIG_BLOCK, nullptr, &current_mask), SyscallSucceeds());
    EXPECT_TRUE(sigismember(&current_mask, SIGUSR1));

    EXPECT_FALSE(sigusr1_received);
  });

  ASSERT_NE(child_pid, 0);
  pipe.ReadSide().reset();

  ASSERT_TRUE(test_helper::WaitUntilBlocked(child_pid, true));

  ASSERT_THAT(ptrace(PTRACE_ATTACH, child_pid, 0, 0), SyscallSucceeds());
  int status;
  ASSERT_EQ(child_pid, waitpid(child_pid, &status, 0));
  ASSERT_TRUE(WIFSTOPPED(status)) << "status: " << std::hex << status;
  EXPECT_EQ(WSTOPSIG(status), SIGSTOP);

  // Let child go back to blocking on ppoll.
  ASSERT_THAT(ptrace(PTRACE_CONT, child_pid, 0, 0), SyscallSucceeds());
  ASSERT_TRUE(test_helper::WaitUntilBlocked(child_pid, true));

  // Now that child is in ppoll and is ptraced, send a signal and check that the child goes into
  // signal-delivery-stop.
  kill(child_pid, SIGUSR1);

  ASSERT_EQ(child_pid, waitpid(child_pid, &status, 0));
  ASSERT_TRUE(WIFSTOPPED(status)) << "status: " << std::hex << status;
  EXPECT_EQ(WSTOPSIG(status), SIGUSR1);

  // Continue the child without delivering the captured signal.
  ASSERT_THAT(ptrace(PTRACE_CONT, child_pid, 0, 0), SyscallSucceeds());

  // Unblock the child if ppoll was restarted (as on Linux).
  pipe.WriteSide().reset();
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST(PtraceTest, AttachDeniedWithoutCapSysPtrace) {
  if (!test_helper::HasCapabilityPermitted(CAP_SYS_PTRACE)) {
    GTEST_SKIP() << "Needs the CAP_SYS_PTRACE capability.";
  }

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    pid_t parent_pid = getppid();

    // Drop all capabilities to ensure the child is less privileged than the parent.
    test_helper::DropAllCapabilities();

    // Verify that a less privileged process cannot attach without CAP_SYS_PTRACE.
    EXPECT_THAT(ptrace(PTRACE_ATTACH, parent_pid, nullptr, nullptr), SyscallFailsWithErrno(EPERM));
  });
}

TEST(PtraceTest, AttachAllowedWithCapSysPtrace) {
  if (!test_helper::HasCapabilityPermitted(CAP_SYS_PTRACE) ||
      !test_helper::HasCapabilityPermitted(CAP_SYSLOG)) {
    GTEST_SKIP() << "Needs CAP_SYS_PTRACE and CAP_SYSLOG capabilities.";
  }

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    pid_t parent_pid = getppid();

    // Drop a specific capability to make child's caps a non-superset of parent's.
    test_helper::UnsetCapabilityEffective(CAP_SYSLOG);
    test_helper::UnsetCapabilityPermitted(CAP_SYSLOG);

    // Verify that CAP_SYS_PTRACE allows attaching to a process with non-superset capabilities.
    ASSERT_THAT(ptrace(PTRACE_ATTACH, parent_pid, nullptr, nullptr), SyscallSucceeds());

    // Clean up: detach so parent can continue.
    int status;
    ASSERT_EQ(parent_pid, waitpid(parent_pid, &status, 0));
    ASSERT_TRUE(WIFSTOPPED(status));

    ASSERT_THAT(ptrace(PTRACE_DETACH, parent_pid, nullptr, nullptr), SyscallSucceeds());
  });
}

void VerifyTraceeWaitidUid(pid_t tid, uid_t expected_uid) {
  ASSERT_THAT(ptrace(PTRACE_SEIZE, tid, nullptr, nullptr), SyscallSucceeds());
  ASSERT_THAT(ptrace(PTRACE_INTERRUPT, tid, nullptr, nullptr), SyscallSucceeds());

  siginfo_t si = {};
  ASSERT_THAT(waitid(P_PID, tid, &si, WSTOPPED | __WALL), SyscallSucceeds());
  EXPECT_EQ(si.si_signo, SIGCHLD);
  EXPECT_EQ(si.si_pid, tid);
  EXPECT_EQ(si.si_uid, expected_uid);

  ASSERT_THAT(ptrace(PTRACE_DETACH, tid, nullptr, nullptr), SyscallSucceeds());
}

TEST(PtraceTest, WaitidReportsPerThreadTraceeRealUid) {
  if (!test_helper::HasCapability(CAP_SETUID) ||
      !test_helper::HasCapabilityPermitted(CAP_SYS_PTRACE)) {
    GTEST_SKIP() << "Needs CAP_SETUID and CAP_SYS_PTRACE capabilities.";
  }

  constexpr uid_t kLeaderUid = 1001;
  constexpr uid_t kWorkerUid = 1002;

  test_helper::ScopedPipe tid_pipe;
  test_helper::ScopedPipe exit_pipe;

  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.KillChildrenOnDestroy();
  pid_t child_pid = helper.RunInForkedProcess([&] {
    tid_pipe.ReadSide().reset();
    exit_pipe.WriteSide().reset();
    SAFE_SYSCALL(prctl(PR_SET_PTRACER, PR_SET_PTRACER_ANY, 0, 0, 0));

    test_helper::Rendezvous worker_ready = test_helper::MakeRendezvous();
    pid_t worker_tid = 0;
    std::thread worker([&, poker = std::move(worker_ready.poker)]() mutable {
      worker_tid = static_cast<pid_t>(SAFE_SYSCALL(syscall(SYS_gettid)));
      // Call the kernel syscall directly; libc's setuid() wrapper syncs UIDs across all threads.
      SAFE_SYSCALL(syscall(SYS_setuid, kWorkerUid));
      poker.poke();

      char c = 0;
      ASSERT_THAT(HANDLE_EINTR(read(exit_pipe.ReadSide().get(), &c, 1)),
                  SyscallSucceedsWithValue(0));
    });

    worker_ready.holder.hold();
    SAFE_SYSCALL(syscall(SYS_setuid, kLeaderUid));
    ASSERT_THAT(HANDLE_EINTR(write(tid_pipe.WriteSide().get(), &worker_tid, sizeof(worker_tid))),
                SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(worker_tid))));
    tid_pipe.WriteSide().reset();

    char c = 0;
    ASSERT_THAT(HANDLE_EINTR(read(exit_pipe.ReadSide().get(), &c, 1)), SyscallSucceedsWithValue(0));
    worker.join();
  });

  tid_pipe.WriteSide().reset();
  exit_pipe.ReadSide().reset();

  pid_t worker_tid = 0;
  ASSERT_THAT(HANDLE_EINTR(read(tid_pipe.ReadSide().get(), &worker_tid, sizeof(worker_tid))),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(worker_tid))));
  ASSERT_GT(worker_tid, 0);

  ASSERT_NO_FATAL_FAILURE(VerifyTraceeWaitidUid(child_pid, kLeaderUid));
  ASSERT_NO_FATAL_FAILURE(VerifyTraceeWaitidUid(worker_tid, kWorkerUid));

  exit_pipe.WriteSide().reset();
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST(PtraceTest, TracerPidIsTracerThreadId) {
  test_helper::ScopedPipe exit_pipe;

  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.KillChildrenOnDestroy();
  pid_t child_pid = helper.RunInForkedProcess([&exit_pipe] {
    exit_pipe.WriteSide().reset();
    char c = 0;
    ASSERT_THAT(HANDLE_EINTR(read(exit_pipe.ReadSide().get(), &c, 1)), SyscallSucceedsWithValue(0));
  });
  exit_pipe.ReadSide().reset();

  ASSERT_NO_FATAL_FAILURE(ExpectTracerPid(child_pid, 0));

  // Attach from a thread other than the main thread, so that the tracer's TID differs from its PID.
  std::thread tracer([child_pid] {
    pid_t tracer_tid = static_cast<pid_t>(SAFE_SYSCALL(syscall(SYS_gettid)));
    ASSERT_THAT(ptrace(PTRACE_SEIZE, child_pid, nullptr, nullptr), SyscallSucceeds());
    ASSERT_NO_FATAL_FAILURE(ExpectTracerPid(child_pid, tracer_tid));

    // Detach the tracee before this thread exits, rather than relying on the exit to detach it.
    ASSERT_THAT(ptrace(PTRACE_INTERRUPT, child_pid, nullptr, nullptr), SyscallSucceeds());
    int status = 0;
    ASSERT_THAT(waitpid(child_pid, &status, 0), SyscallSucceedsWithValue(child_pid));
    ASSERT_TRUE(WIFSTOPPED(status)) << "status " << status;
    ASSERT_EQ(status >> 8, SIGTRAP | (PTRACE_EVENT_STOP << 8)) << "status " << status;
    ASSERT_THAT(ptrace(PTRACE_DETACH, child_pid, nullptr, nullptr), SyscallSucceeds());
    ASSERT_NO_FATAL_FAILURE(ExpectTracerPid(child_pid, 0));
  });
  tracer.join();
  // If the tracer thread failed before detaching, the tracee may still be stopped. Let
  // `KillChildrenOnDestroy()` kill it instead of waiting for it to exit.
  if (HasFatalFailure()) {
    return;
  }

  exit_pipe.WriteSide().reset();
  EXPECT_TRUE(helper.WaitForChild(child_pid).determined_result);
}

TEST(PtraceTest, CommandsOnUntracedTask) {
  test_helper::ScopedPipe exit_pipe;

  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  pid_t child_pid = helper.RunInForkedProcess([&exit_pipe] {
    exit_pipe.WriteSide().reset();
    char c = 0;
    ASSERT_THAT(HANDLE_EINTR(read(exit_pipe.ReadSide().get(), &c, 1)), SyscallSucceedsWithValue(0));
  });
  exit_pipe.ReadSide().reset();

  // Every request requires the caller to be the tracer, including requests handled before the
  // stopped-tracee check.
  EXPECT_THAT(ptrace(PTRACE_KILL, child_pid, nullptr, nullptr), SyscallFailsWithErrno(ESRCH));
  EXPECT_THAT(ptrace(PTRACE_INTERRUPT, child_pid, nullptr, nullptr), SyscallFailsWithErrno(ESRCH));
  EXPECT_THAT(ptrace(PTRACE_LISTEN, child_pid, nullptr, nullptr), SyscallFailsWithErrno(ESRCH));
  EXPECT_THAT(ptrace(PTRACE_CONT, child_pid, nullptr, nullptr), SyscallFailsWithErrno(ESRCH));
  EXPECT_THAT(ptrace(PTRACE_SYSCALL, child_pid, nullptr, nullptr), SyscallFailsWithErrno(ESRCH));
  EXPECT_THAT(ptrace(PTRACE_DETACH, child_pid, nullptr, nullptr), SyscallFailsWithErrno(ESRCH));
  EXPECT_THAT(ptrace(PTRACE_SETOPTIONS, child_pid, nullptr, nullptr), SyscallFailsWithErrno(ESRCH));

  // The child must not have been killed.
  int status = 0;
  EXPECT_THAT(waitpid(child_pid, &status, WNOHANG), SyscallSucceedsWithValue(0));

  exit_pipe.WriteSide().reset();
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST(PtraceTest, CommandsOnTaskTracedByAnotherProcess) {
  test_helper::ScopedPipe exit_pipe;

  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.KillChildrenOnDestroy();
  pid_t tracee_pid = helper.RunInForkedProcess([&exit_pipe] {
    exit_pipe.WriteSide().reset();
    char c = 0;
    ASSERT_THAT(HANDLE_EINTR(read(exit_pipe.ReadSide().get(), &c, 1)), SyscallSucceedsWithValue(0));
  });
  exit_pipe.ReadSide().reset();

  // PTRACE_SEIZE attaches without stopping the tracee.
  ASSERT_THAT(ptrace(PTRACE_SEIZE, tracee_pid, nullptr, nullptr), SyscallSucceeds());

  // Requests handled before the stopped-tracee check fail for a process other than the tracer.
  pid_t non_tracer_pid = helper.RunInForkedProcess([tracee_pid] {
    EXPECT_THAT(ptrace(PTRACE_KILL, tracee_pid, nullptr, nullptr), SyscallFailsWithErrno(ESRCH));
    EXPECT_THAT(ptrace(PTRACE_INTERRUPT, tracee_pid, nullptr, nullptr),
                SyscallFailsWithErrno(ESRCH));
    EXPECT_THAT(ptrace(PTRACE_LISTEN, tracee_pid, nullptr, nullptr), SyscallFailsWithErrno(ESRCH));
  });
  EXPECT_TRUE(helper.WaitForChild(non_tracer_pid).determined_result);

  // The tracee must not have been killed or stopped.
  int status = 0;
  EXPECT_THAT(waitpid(tracee_pid, &status, WNOHANG), SyscallSucceedsWithValue(0));

  exit_pipe.WriteSide().reset();
  EXPECT_TRUE(helper.WaitForChildren());
}

// Forks a child that dies (via PR_SET_PDEATHSIG) after the kernel has detached the calling
// thread's tracees. `std::thread::join()` can return earlier, so callers wait for this child to
// die to know that the thread's tracees have been detached.
[[nodiscard]] bool ForkThreadExitSentinel(
    test_helper::ForkHelper &helper, std::initializer_list<test_helper::Poker *> pokers_to_close,
    pid_t *sentinel_pid) {
  test_helper::ScopedPipe sentinel_ready;
  *sentinel_pid = helper.RunInForkedProcess([pokers_to_close, &sentinel_ready] {
    // Only make async-signal-safe calls, since the parent process is multithreaded.
    for (test_helper::Poker *poker : pokers_to_close) {
      *poker = {};
    }
    sentinel_ready.ReadSide().reset();
    if (prctl(PR_SET_PDEATHSIG, SIGKILL, 0, 0, 0) != 0) {
      _exit(EXIT_FAILURE);
    }
    char byte = 0;
    if (HANDLE_EINTR(write(sentinel_ready.WriteSide().get(), &byte, 1)) != 1) {
      _exit(EXIT_FAILURE);
    }
    sentinel_ready.WriteSide().reset();
    while (true) {
      pause();
    }
  });
  sentinel_ready.WriteSide().reset();
  EXPECT_GT(*sentinel_pid, 0);
  if (*sentinel_pid <= 0) {
    return false;
  }
  char byte = 0;
  ssize_t n = HANDLE_EINTR(read(sentinel_ready.ReadSide().get(), &byte, 1));
  EXPECT_THAT(n, SyscallSucceedsWithValue(1));
  return n == 1;
}

class PtraceThreadTracerTest : public ::testing::Test {
 protected:
  PtraceThreadTracerTest() { helper_.KillChildrenOnDestroy(); }

  pid_t tracee_pid() const { return tracee_pid_; }
  test_helper::ForkHelper &helper() { return helper_; }

  // Starts the child tracee process. It sets up PR_SET_PTRACER, signals that the tracee is ready,
  // runs `body` if set, waits for the exit signal on `tracee_exit`, and exits.
  void StartTracee(fit::function<void()> body = nullptr) {
    ASSERT_EQ(tracee_pid_, 0);
    tracee_pid_ = helper_.RunInForkedProcess([tracee_ready = std::move(tracee_ready_.poker),
                                              tracee_exit = std::move(tracee_exit_.holder),
                                              body = std::move(body), this]() mutable {
      // Close child's inherited write-end so closing the parent's poker delivers POLLHUP.
      tracee_exit_.poker = {};
      SAFE_SYSCALL(prctl(PR_SET_PTRACER, PR_SET_PTRACER_ANY, 0, 0, 0));
      tracee_ready.poke();
      if (body) {
        body();
      }
      tracee_exit.hold();
    });
    ASSERT_GT(tracee_pid_, 0);
    tracee_ready_.holder.hold();
  }

  // Starts the tracer thread, which forks a sentinel that PR_SET_PDEATHSIG kills once the tracer
  // thread exits, attaches to the tracee, optionally waits for the initial SIGSTOP stop
  // notification if `wait_for_stop` is true, and then runs `action(tracee_pid_)`. Blocks until
  // setup (sentinel fork, attach, and optional initial stop) completes and returns whether setup
  // succeeded.
  [[nodiscard]] bool StartTracerThread(fit::function<void(pid_t tracee_pid)> action,
                                       bool wait_for_stop = true) {
    return StartTracerThreadWithRequest(PTRACE_ATTACH, std::move(action), wait_for_stop);
  }

  // Like `StartTracerThread()`, but attaches with PTRACE_SEIZE, which leaves the tracee running.
  [[nodiscard]] bool StartSeizingTracerThread(fit::function<void(pid_t tracee_pid)> action) {
    return StartTracerThreadWithRequest(PTRACE_SEIZE, std::move(action), /*wait_for_stop=*/false);
  }

  // Joins the tracer thread if running, and waits until the kernel has finished exiting it.
  void JoinTracerThread() {
    if (tracer_thread_) {
      tracer_thread_->join();
      tracer_thread_.reset();
    }
    tracer_ready_.reset();
    // Wait until the thread's tracees are detached (see `ForkThreadExitSentinel()`).
    if (sentinel_pid_ > 0) {
      EXPECT_TRUE(helper_.WaitForChild(sentinel_pid_, 0, SIGKILL).determined_result);
      sentinel_pid_ = 0;
    }
  }

  // Signals the tracee that it may exit and verifies all children.
  void FinishAndVerifyTracee() {
    JoinTracerThread();
    tracee_exit_.poker.poke();
    EXPECT_TRUE(helper_.WaitForChildren());
  }

  // Similar to `FinishAndVerifyTracee()` but releases the exit barrier without writing to the
  // rendezvous pipe and verifies all children.
  //
  // In tests where the tracee is expected to be terminated by the kernel (e.g. via SIGKILL),
  // the tracee's read end of the pipe is closed upon death. Calling poke() in that case would
  // fail with EPIPE (Broken pipe) on Linux. Resetting the poker closes the write end instead,
  // which avoids EPIPE while still sending POLLHUP to allow any surviving tracee to unblock
  // cleanly without hanging.
  void ReleaseAndVerifyTracee() {
    JoinTracerThread();
    tracee_exit_.poker = {};
    EXPECT_TRUE(helper_.WaitForChildren());
  }

  void TearDown() override { JoinTracerThread(); }

 private:
  // Starts the tracer thread, which forks a sentinel that PR_SET_PDEATHSIG kills once the tracer
  // thread exits, attaches to the tracee with `request`, optionally waits for the initial SIGSTOP
  // stop notification if `wait_for_stop` is true, and then runs `action(tracee_pid_)`. Blocks until
  // setup (sentinel fork, attach, and optional initial stop) completes and returns whether setup
  // succeeded.
  [[nodiscard]] bool StartTracerThreadWithRequest(enum __ptrace_request request,
                                                  fit::function<void(pid_t tracee_pid)> action,
                                                  bool wait_for_stop) {
    if (tracer_thread_.has_value()) {
      ADD_FAILURE() << "Tracer thread already started";
      return false;
    }
    if (!action) {
      ADD_FAILURE() << "Tracer action must not be empty";
      return false;
    }
    bool setup_ok = false;
    tracer_ready_.emplace(1);
    tracer_thread_.emplace([this, request, action = std::move(action), wait_for_stop, &setup_ok] {
      {
        auto notify_ready = fit::defer([this] { tracer_ready_->count_down(); });
        if (!ForkThreadExitSentinel(helper_, {&tracee_exit_.poker}, &sentinel_pid_)) {
          return;
        }

        ASSERT_THAT(ptrace(request, tracee_pid_, nullptr, nullptr), SyscallSucceeds());
        if (wait_for_stop) {
          int status = 0;
          ASSERT_THAT(HANDLE_EINTR(waitpid(tracee_pid_, &status, 0)),
                      SyscallSucceedsWithValue(tracee_pid_));
          ASSERT_TRUE(WIFSTOPPED(status));
          ASSERT_EQ(WSTOPSIG(status), SIGSTOP);
        }
        setup_ok = true;
      }

      action(tracee_pid_);
    });
    tracer_ready_->wait();
    return setup_ok;
  }

  test_helper::Rendezvous tracee_ready_ = test_helper::MakeRendezvous();
  test_helper::Rendezvous tracee_exit_ = test_helper::MakeRendezvous();
  // Declared after `tracee_exit_` so `~ForkHelper()` kills and reaps any leftover tracee while
  // `tracee_exit_.poker` is still open.
  test_helper::ForkHelper helper_;
  pid_t tracee_pid_ = 0;
  pid_t sentinel_pid_ = 0;
  std::optional<std::latch> tracer_ready_;
  std::optional<std::thread> tracer_thread_;
};

TEST_F(PtraceThreadTracerTest, SiblingThreadCannotIssuePtraceCommands) {
  ASSERT_NO_FATAL_FAILURE(StartTracee());

  std::latch sibling_done(1);
  auto release_tracer = fit::defer([&] {
    sibling_done.count_down();
    JoinTracerThread();
  });

  ASSERT_TRUE(StartTracerThread([&](pid_t pid) {
    // Wait for the sibling thread to attempt its ptrace command.
    sibling_done.wait();

    // Clean up the tracee by detaching it so it resumes.
    ASSERT_THAT(ptrace(PTRACE_DETACH, pid, nullptr, 0), SyscallSucceeds());
  }));

  // In Linux, the tracer is a specific thread (task), not the whole thread group.
  // A sibling thread in the tracer thread group cannot issue ptrace commands to the tracee,
  // including the requests that do not require the tracee to be stopped.
  EXPECT_THAT(ptrace(PTRACE_SETOPTIONS, tracee_pid(), nullptr, PTRACE_O_TRACESYSGOOD),
              SyscallFailsWithErrno(ESRCH));
  EXPECT_THAT(ptrace(PTRACE_INTERRUPT, tracee_pid(), nullptr, nullptr),
              SyscallFailsWithErrno(ESRCH));
  EXPECT_THAT(ptrace(PTRACE_DETACH, tracee_pid(), nullptr, 0), SyscallFailsWithErrno(ESRCH));
  // The tracee survives this PTRACE_KILL, so `FinishAndVerifyTracee()` sees it exit normally.
  EXPECT_THAT(ptrace(PTRACE_KILL, tracee_pid(), nullptr, nullptr), SyscallFailsWithErrno(ESRCH));

  release_tracer.call();
  FinishAndVerifyTracee();
}

TEST_F(PtraceThreadTracerTest, SiblingThreadCanWaitOnTracee) {
  ASSERT_NO_FATAL_FAILURE(StartTracee());

  std::latch waited(1);
  auto release_tracer = fit::defer([&] {
    waited.count_down();
    JoinTracerThread();
  });

  // The tracer thread only attaches (does not waitpid), allowing the sibling thread to wait on it.
  ASSERT_TRUE(StartTracerThread(
      [&](pid_t pid) {
        waited.wait();
        ASSERT_THAT(ptrace(PTRACE_DETACH, pid, nullptr, 0), SyscallSucceeds());
      },
      /*wait_for_stop=*/false));

  // In Linux, any thread in the tracer's thread group can wait on and reap ptrace
  // stop notifications for the tracee via waitpid().
  int status = 0;
  ASSERT_THAT(HANDLE_EINTR(waitpid(tracee_pid(), &status, WUNTRACED)),
              SyscallSucceedsWithValue(tracee_pid()));
  ASSERT_TRUE(WIFSTOPPED(status));
  EXPECT_EQ(WSTOPSIG(status), SIGSTOP);

  release_tracer.call();
  FinishAndVerifyTracee();
}

TEST_F(PtraceThreadTracerTest, TraceeDetachesWhenTracerThreadExits) {
  ASSERT_NO_FATAL_FAILURE(StartTracee());

  // Tracer thread attaches and immediately exits.
  ASSERT_TRUE(StartTracerThread([](pid_t) {}));

  JoinTracerThread();

  // In Linux, when the tracer thread exits, the tracee is automatically detached, so it can be
  // traced again. PTRACE_SEIZE fails with EPERM if the tracee is still attached; ASSERT_THAT
  // returns early so ~ForkHelper kills the still-stopped tracee instead of hanging in
  // FinishAndVerifyTracee().
  ASSERT_THAT(ptrace(PTRACE_SEIZE, tracee_pid(), nullptr, nullptr), SyscallSucceeds());

  FinishAndVerifyTracee();
}

TEST_F(PtraceThreadTracerTest, RunningTraceeDetachesWhenTracerThreadExits) {
  ASSERT_NO_FATAL_FAILURE(StartTracee());

  // PTRACE_SEIZE leaves the tracee running, so the tracer thread exits while the tracee is not
  // in a ptrace-stop.
  ASSERT_TRUE(StartSeizingTracerThread([](pid_t) {}));

  JoinTracerThread();

  ASSERT_THAT(ptrace(PTRACE_SEIZE, tracee_pid(), nullptr, nullptr), SyscallSucceeds());

  FinishAndVerifyTracee();
}

TEST_F(PtraceThreadTracerTest, ListeningTraceeDetachesWhenTracerThreadExits) {
  ASSERT_NO_FATAL_FAILURE(StartTracee());

  ASSERT_TRUE(StartSeizingTracerThread([](pid_t pid) {
    ASSERT_THAT(ptrace(PTRACE_INTERRUPT, pid, nullptr, nullptr), SyscallSucceeds());
    int status = 0;
    ASSERT_THAT(HANDLE_EINTR(waitpid(pid, &status, 0)), SyscallSucceedsWithValue(pid));
    ASSERT_TRUE(WIFSTOPPED(status));
    ASSERT_EQ(SIGTRAP | (PTRACE_EVENT_STOP << 8), status >> 8);
    // The tracer thread exits while the tracee is in PTRACE_LISTEN, which is not a ptrace-stop.
    ASSERT_THAT(ptrace(PTRACE_LISTEN, pid, nullptr, nullptr), SyscallSucceeds());
  }));

  JoinTracerThread();

  ASSERT_THAT(ptrace(PTRACE_SEIZE, tracee_pid(), nullptr, nullptr), SyscallSucceeds());

  FinishAndVerifyTracee();
}

TEST_F(PtraceThreadTracerTest, TraceeKilledWhenTracerThreadExitsWithExitKill) {
  ASSERT_NO_FATAL_FAILURE(StartTracee());

  ASSERT_TRUE(StartTracerThread([](pid_t pid) {
    // Set PTRACE_O_EXITKILL on the tracee.
    ASSERT_THAT(ptrace(PTRACE_SETOPTIONS, pid, nullptr, PTRACE_O_EXITKILL), SyscallSucceeds());
    // Tracer thread exits here.
  }));

  JoinTracerThread();

  // In Linux, when a tracer thread with PTRACE_O_EXITKILL exits, the tracee is sent SIGKILL.
  helper().ExpectSignal(SIGKILL);

  ReleaseAndVerifyTracee();
}

TEST_F(PtraceThreadTracerTest, AutoAttachedChildBelongsToTracerThread) {
  test_helper::Rendezvous fork_now = test_helper::MakeRendezvous();
  test_helper::ScopedPipe child_exit;
  // The tracee forks once the tracer thread has set PTRACE_O_TRACEFORK, so the kernel attaches the
  // child to the tracer thread.
  ASSERT_NO_FATAL_FAILURE(StartTracee([&fork_now, &child_exit] {
    fork_now.poker = {};
    child_exit.WriteSide().reset();
    fork_now.holder.hold();
    pid_t pid = fork();
    if (pid < 0) {
      ADD_FAILURE() << "fork() failed: " << strerror(errno);
      fflush(nullptr);
      _exit(EXIT_FAILURE);
    }
    if (pid == 0) {
      // The child only makes raw syscalls. It exits once every write end of `child_exit` is closed.
      char c;
      _exit(HANDLE_EINTR(read(child_exit.ReadSide().get(), &c, 1)) == 0 ? 0 : 1);
    }
  }));

  std::latch child_stopped(1);
  std::latch sibling_done(1);
  // Release and join the tracer thread even if an assertion below fails. These run in reverse
  // order: release the tracer thread, then join it.
  auto join_tracer = fit::defer([&]() { JoinTracerThread(); });
  auto release_tracer = fit::defer([&]() { sibling_done.count_down(); });
  pid_t child_pid = 0;

  // The tracer thread takes ownership of this, so that the main thread is released even if the
  // tracer thread fails, including before it runs the lambda below.
  auto release_stopped = fit::defer([&]() { child_stopped.count_down(); });
  ASSERT_TRUE(
      StartTracerThread([&, release_stopped = std::move(release_stopped)](pid_t pid) mutable {
        ASSERT_THAT(ptrace(PTRACE_SETOPTIONS, pid, nullptr, PTRACE_O_TRACEFORK), SyscallSucceeds());
        ASSERT_THAT(ptrace(PTRACE_CONT, pid, nullptr, 0), SyscallSucceeds());
        fork_now.poker.poke();

        // The tracee stops at PTRACE_EVENT_FORK, and the child, which the kernel attached to this
        // thread, stops for SIGSTOP.
        int status = 0;
        ASSERT_THAT(HANDLE_EINTR(waitpid(pid, &status, 0)), SyscallSucceedsWithValue(pid));
        ASSERT_EQ(status >> 8, SIGTRAP | (PTRACE_EVENT_FORK << 8)) << "status " << status;
        pid_t forked_pid = 0;
        ASSERT_THAT(get_event_msg<pid_t>(pid, &forked_pid), SyscallSucceeds());
        ASSERT_THAT(HANDLE_EINTR(waitpid(forked_pid, &status, 0)),
                    SyscallSucceedsWithValue(forked_pid));
        ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP) << "status " << status;
        child_pid = forked_pid;

        // This thread is the child's tracer, so it can issue ptrace commands to the child.
        EXPECT_THAT(ptrace(PTRACE_SETOPTIONS, child_pid, nullptr, PTRACE_O_TRACESYSGOOD),
                    SyscallSucceeds());

        release_stopped.call();
        sibling_done.wait();

        // Resume the child and the tracee, so that neither is in a ptrace-stop when this thread
        // exits without detaching them.
        ASSERT_THAT(ptrace(PTRACE_CONT, child_pid, nullptr, 0), SyscallSucceeds());
        ASSERT_THAT(ptrace(PTRACE_CONT, pid, nullptr, 0), SyscallSucceeds());
      }));

  child_stopped.wait();
  ASSERT_GT(child_pid, 0);

  // The child is traced by the tracer thread, not by its thread group, so a sibling thread cannot
  // issue ptrace commands to the child.
  EXPECT_THAT(ptrace(PTRACE_SETOPTIONS, child_pid, nullptr, PTRACE_O_TRACESYSGOOD),
              SyscallFailsWithErrno(ESRCH));

  release_tracer.call();
  join_tracer.call();

  // The tracer thread exiting detached the child, so it can be traced again. PTRACE_SEIZE fails
  // with EPERM if the child is still attached.
  ASSERT_THAT(ptrace(PTRACE_SEIZE, child_pid, nullptr, nullptr), SyscallSucceeds());

  // Let the child exit, so that waiting for all children does not block on it.
  child_exit.WriteSide().reset();
  FinishAndVerifyTracee();
}

TEST(PtraceTest, SigcontDoesNotWakePtraceEventStop) {
  test_helper::ForkHelper helper;

  pid_t tracee_pid = helper.RunInForkedProcess([]() {
    ASSERT_THAT(ptrace(PTRACE_TRACEME, 0, nullptr, nullptr), SyscallSucceeds());
    SAFE_SYSCALL(raise(SIGSTOP));
    _exit(42);
  });

  // Wait for the initial SIGSTOP.
  int status;
  SAFE_SYSCALL(waitpid(tracee_pid, &status, 0));
  ASSERT_TRUE(WIFSTOPPED(status));
  ASSERT_EQ(WSTOPSIG(status), SIGSTOP);

  // Enable PTRACE_O_TRACEEXIT and resume tracee.
  ASSERT_THAT(ptrace(PTRACE_SETOPTIONS, tracee_pid, nullptr, PTRACE_O_TRACEEXIT),
              SyscallSucceeds());
  ASSERT_THAT(ptrace(PTRACE_CONT, tracee_pid, nullptr, 0), SyscallSucceeds());

  // Wait for the PTRACE_EVENT_EXIT stop.
  SAFE_SYSCALL(waitpid(tracee_pid, &status, 0));
  ASSERT_TRUE(WIFSTOPPED(status));
  ASSERT_EQ(status >> 8, (SIGTRAP | (PTRACE_EVENT_EXIT << 8)));

  // Send SIGCONT to the tracee while it is stopped in PTRACE_EVENT_EXIT.
  SAFE_SYSCALL(kill(tracee_pid, SIGCONT));

  // In Linux, SIGCONT has no effect on a ptrace event stop.
  // The tracee must remain stopped in PTRACE_EVENT_EXIT and must NOT exit yet.
  int check_status;
  EXPECT_EQ(waitpid(tracee_pid, &check_status, WNOHANG), 0);

  // Resume the tracee properly with PTRACE_CONT.
  ASSERT_THAT(ptrace(PTRACE_CONT, tracee_pid, nullptr, 0), SyscallSucceeds());

  // Now wait for the tracee to actually exit with code 42.
  helper.ExpectExitValue(42);
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST(PtraceTest, SyscallExecutesSideEffectBeforeSigstop) {
  test_helper::ForkHelper helper;
  pid_t tracee_pid = helper.RunInForkedProcess([]() {
    ASSERT_THAT(ptrace(PTRACE_TRACEME, 0, nullptr, nullptr), SyscallSucceeds());
    SAFE_SYSCALL(raise(SIGSTOP));

    // Execute setpgid syscall with an observable side effect.
    SAFE_SYSCALL(syscall(__NR_setpgid, 0, 0));
    _exit(0);
  });

  // Wait for initial raise(SIGSTOP).
  int status;
  SAFE_SYSCALL(waitpid(tracee_pid, &status, 0));
  ASSERT_TRUE(WIFSTOPPED(status));
  ASSERT_EQ(WSTOPSIG(status), SIGSTOP);

  // Enable PTRACE_O_TRACESYSGOOD to distinguish syscall stops.
  ASSERT_THAT(ptrace(PTRACE_SETOPTIONS, tracee_pid, nullptr, PTRACE_O_TRACESYSGOOD),
              SyscallSucceeds());

  // Step tracee to the syscall-enter stop for __NR_setpgid.
  ASSERT_NO_FATAL_FAILURE(StepToSyscallEntry(tracee_pid, {__NR_setpgid}));

  // At syscall-enter stop, the setpgid syscall has not executed yet.
  // The tracee's PGID should still be the parent's PGID.
  pid_t parent_pgid = SAFE_SYSCALL(getpgid(0));
  EXPECT_EQ(SAFE_SYSCALL(getpgid(tracee_pid)), parent_pgid);
  EXPECT_NE(parent_pgid, tracee_pid);

  // Send SIGSTOP to the tracee while it is stopped in syscall-enter-stop.
  SAFE_SYSCALL(kill(tracee_pid, SIGSTOP));

  // Resume the tracee with PTRACE_CONT.
  ASSERT_THAT(ptrace(PTRACE_CONT, tracee_pid, nullptr, 0), SyscallSucceeds());

  // In Linux, the tracee executes the syscall body (changing its PGID to its own PID),
  // then reaches syscall exit where the pending SIGSTOP is intercepted in a signal-delivery-stop.
  SAFE_SYSCALL(waitpid(tracee_pid, &status, 0));
  ASSERT_TRUE(WIFSTOPPED(status));
  EXPECT_EQ(WSTOPSIG(status), SIGSTOP);

  // Verify that the syscall's side effect DID happen: PGID is now tracee_pid.
  EXPECT_EQ(SAFE_SYSCALL(getpgid(tracee_pid)), tracee_pid);

  // Resume tracee from signal-delivery-stop, delivering the SIGSTOP so it enters group-stop.
  ASSERT_THAT(ptrace(PTRACE_CONT, tracee_pid, nullptr, SIGSTOP), SyscallSucceeds());
  SAFE_SYSCALL(waitpid(tracee_pid, &status, 0));
  ASSERT_TRUE(WIFSTOPPED(status));
  EXPECT_EQ(WSTOPSIG(status), SIGSTOP);

  // Detach tracee and wake it from group-stop with SIGCONT so it exits cleanly.
  ASSERT_THAT(ptrace(PTRACE_DETACH, tracee_pid, nullptr, 0), SyscallSucceeds());
  SAFE_SYSCALL(kill(tracee_pid, SIGCONT));

  EXPECT_TRUE(helper.WaitForChildren());
}

// Verifies that replacing a forced hardware exception signal (SIGTRAP from a software breakpoint)
// with a blocked signal via PTRACE_CONT does not bypass the tracee's signal mask or reset its
// handler to SIG_DFL.
TEST(PtraceTest, ReplaceForcedSignalWithBlockedSignal) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.KillChildrenOnDestroy();

  pid_t child_pid = helper.RunInForkedProcess([] {
    static volatile sig_atomic_t sigusr1_delivered = 0;
    struct sigaction sa = {};
    sa.sa_handler = [](int) { sigusr1_delivered = 1; };
    SAFE_SYSCALL(sigaction(SIGUSR1, &sa, nullptr));

    sigset_t mask;
    sigemptyset(&mask);
    sigaddset(&mask, SIGUSR1);
    SAFE_SYSCALL(sigprocmask(SIG_BLOCK, &mask, nullptr));

    SAFE_SYSCALL(ptrace(PTRACE_TRACEME, 0, nullptr, nullptr));
    SAFE_SYSCALL(raise(SIGSTOP));

    FunctionToBreak();

    // SIGUSR1 is blocked, so the injected replacement signal must remain pending rather than
    // being force-delivered or resetting the handler to SIG_DFL.
    ASSERT_EQ(sigusr1_delivered, 0);
    sigset_t pending;
    sigemptyset(&pending);
    SAFE_SYSCALL(sigpending(&pending));
    ASSERT_TRUE(sigismember(&pending, SIGUSR1));

    SAFE_SYSCALL(sigprocmask(SIG_UNBLOCK, &mask, nullptr));
    ASSERT_EQ(sigusr1_delivered, 1);
  });

  int status = 0;
  ASSERT_EQ(SAFE_SYSCALL(waitpid(child_pid, &status, 0)), child_pid);
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP);

  const void *breakpoint_addr = reinterpret_cast<const void *>(&FunctionToBreak);
  long original_data = PokeBreakpoint(child_pid, breakpoint_addr);
  ASSERT_FALSE(::testing::Test::HasFailure());
  ASSERT_THAT(ptrace(PTRACE_CONT, child_pid, nullptr, 0), SyscallSucceeds());

  // Wait for the forced SIGTRAP from the breakpoint exception.
  ASSERT_EQ(SAFE_SYSCALL(waitpid(child_pid, &status, 0)), child_pid);
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGTRAP);

  // Restore original instruction and replace the forced SIGTRAP with SIGUSR1.
  ASSERT_THAT(ptrace(PTRACE_POKEDATA, child_pid, breakpoint_addr, original_data),
              SyscallSucceeds());
  ASSERT_THAT(ptrace(PTRACE_CONT, child_pid, nullptr, SIGUSR1), SyscallSucceeds());

  // When the child unblocks SIGUSR1 via sigprocmask(SIG_UNBLOCK), it enters signal-delivery-stop.
  ASSERT_EQ(SAFE_SYSCALL(waitpid(child_pid, &status, 0)), child_pid);
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGUSR1);
  ASSERT_THAT(ptrace(PTRACE_CONT, child_pid, nullptr, SIGUSR1), SyscallSucceeds());

  EXPECT_TRUE(helper.WaitForChildren());
}

// Verifies that replacing a forced hardware exception signal (SIGTRAP from a software breakpoint)
// with an ignored signal (SIG_IGN) via PTRACE_CONT does not reset its disposition to SIG_DFL.
TEST(PtraceTest, ReplaceForcedSignalWithIgnoredSignal) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.KillChildrenOnDestroy();

  pid_t child_pid = helper.RunInForkedProcess([] {
    struct sigaction sa = {};
    sa.sa_handler = SIG_IGN;
    SAFE_SYSCALL(sigaction(SIGUSR1, &sa, nullptr));

    SAFE_SYSCALL(ptrace(PTRACE_TRACEME, 0, nullptr, nullptr));
    SAFE_SYSCALL(raise(SIGSTOP));

    FunctionToBreak();

    // SIGUSR1 should have been ignored and its disposition must still be SIG_IGN.
    struct sigaction current_sa = {};
    SAFE_SYSCALL(sigaction(SIGUSR1, nullptr, &current_sa));
    ASSERT_EQ(current_sa.sa_handler, SIG_IGN);
    sigset_t pending;
    sigemptyset(&pending);
    SAFE_SYSCALL(sigpending(&pending));
    ASSERT_FALSE(sigismember(&pending, SIGUSR1));
  });

  int status = 0;
  ASSERT_EQ(SAFE_SYSCALL(waitpid(child_pid, &status, 0)), child_pid);
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP);

  const void *breakpoint_addr = reinterpret_cast<const void *>(&FunctionToBreak);
  long original_data = PokeBreakpoint(child_pid, breakpoint_addr);
  ASSERT_FALSE(::testing::Test::HasFailure());
  ASSERT_THAT(ptrace(PTRACE_CONT, child_pid, nullptr, 0), SyscallSucceeds());

  // Wait for the forced SIGTRAP from the breakpoint exception.
  ASSERT_EQ(SAFE_SYSCALL(waitpid(child_pid, &status, 0)), child_pid);
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGTRAP);

  // Restore original instruction and replace the forced SIGTRAP with SIGUSR1.
  ASSERT_THAT(ptrace(PTRACE_POKEDATA, child_pid, breakpoint_addr, original_data),
              SyscallSucceeds());
  ASSERT_THAT(ptrace(PTRACE_CONT, child_pid, nullptr, SIGUSR1), SyscallSucceeds());

  EXPECT_TRUE(helper.WaitForChildren());
}

// Verifies that a synchronous forced hardware exception signal (SIGTRAP from a software
// breakpoint) while blocked unmasks the signal and resets its handler to SIG_DFL (preserving other
// sigaction fields) before entering ptrace signal-delivery-stop.
TEST(PtraceTest, BlockedForcedSignalUnmasksAndResetsHandlerAtSendTime) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.KillChildrenOnDestroy();

  pid_t child_pid = helper.RunInForkedProcess([] {
    struct sigaction sa = {};
    sa.sa_handler = [](int) { _exit(1); };
    sa.sa_flags = SA_RESTART;
    SAFE_SYSCALL(sigaction(SIGTRAP, &sa, nullptr));

    sigset_t mask;
    sigemptyset(&mask);
    sigaddset(&mask, SIGTRAP);
    SAFE_SYSCALL(sigprocmask(SIG_BLOCK, &mask, nullptr));

    SAFE_SYSCALL(ptrace(PTRACE_TRACEME, 0, nullptr, nullptr));
    SAFE_SYSCALL(raise(SIGSTOP));

    FunctionToBreak();

    sigset_t current_mask = {};
    SAFE_SYSCALL(sigprocmask(SIG_SETMASK, nullptr, &current_mask));
    EXPECT_EQ(sigismember(&current_mask, SIGTRAP), 0);

    struct sigaction current_sa = {};
    SAFE_SYSCALL(sigaction(SIGTRAP, nullptr, &current_sa));
    EXPECT_EQ(current_sa.sa_handler, SIG_DFL);
    EXPECT_EQ(current_sa.sa_flags & SA_RESTART, SA_RESTART);
  });

  int status = 0;
  ASSERT_EQ(SAFE_SYSCALL(waitpid(child_pid, &status, 0)), child_pid);
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP);

  const void *breakpoint_addr = reinterpret_cast<const void *>(&FunctionToBreak);
  long original_data = PokeBreakpoint(child_pid, breakpoint_addr);
  ASSERT_FALSE(::testing::Test::HasFailure());
  ASSERT_THAT(ptrace(PTRACE_CONT, child_pid, nullptr, 0), SyscallSucceeds());

  // Wait for the forced SIGTRAP from the breakpoint exception.
  ASSERT_EQ(SAFE_SYSCALL(waitpid(child_pid, &status, 0)), child_pid);
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGTRAP);

  // Restore original instruction and suppress SIGTRAP so the child can inspect its post-exception
  // signal mask and disposition.
  ASSERT_THAT(ptrace(PTRACE_POKEDATA, child_pid, breakpoint_addr, original_data),
              SyscallSucceeds());
  ASSERT_THAT(ptrace(PTRACE_CONT, child_pid, nullptr, 0), SyscallSucceeds());

  EXPECT_TRUE(helper.WaitForChildren());
}

extern "C" void GetConstantFromCodeInsn();

__attribute__((noinline)) int GetConstantFromCode() {
#if defined(__x86_64__)
  int result = 0;
  asm volatile(
      ".globl GetConstantFromCodeInsn\n"
      "GetConstantFromCodeInsn:\n"
      ".byte 0xb8, 0x01, 0x00, 0x00, 0x00\n"  // movl $1, %eax
      "nop\n"
      "nop\n"
      "nop\n"
      : "=a"(result));
  return result;
#elif defined(__aarch64__)
  register int result asm("w0") = 0;
  asm volatile(
      ".globl GetConstantFromCodeInsn\n"
      "GetConstantFromCodeInsn:\n"
      "mov w0, #1\n"
      "nop\n"
      : "=r"(result));
  return result;
#elif defined(__riscv)
  register int result asm("a0") = 0;
  asm volatile(
      ".option push\n"
      ".option norvc\n"
      ".globl GetConstantFromCodeInsn\n"
      "GetConstantFromCodeInsn:\n"
      "addi a0, zero, 1\n"
      "nop\n"
      ".option pop\n"
      : "=r"(result));
  return result;
#else
#error "Unsupported architecture"
#endif
}

long EncodeConstantInsn(long original_data, uint8_t value) {
#if defined(__x86_64__)
  return (original_data & ~0xFF00L) | (static_cast<long>(value) << 8);
#elif defined(__aarch64__)
  return (original_data & ~0x1FFFE0L) | (static_cast<long>(value) << 5);
#elif defined(__riscv)
  return (original_data & ~0xFFF00000L) | (static_cast<long>(value) << 20);
#else
#error "Unsupported architecture"
#endif
}

// Verifies that modifying already-executed instructions via PTRACE_POKEDATA and PTRACE_POKETEXT
// synchronizes the data and instruction caches so the tracee never executes stale cached
// instructions.
TEST(PtraceTest, PokeInstructionCacheCoherency) {
  constexpr int kIterations = 50;

  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();

  pid_t child_pid = helper.RunInForkedProcess([] {
    SAFE_SYSCALL(ptrace(PTRACE_TRACEME, 0, nullptr, nullptr));
    // Warm the instruction cache with the initial constant-loading instruction (`1`).
    EXPECT_EQ(GetConstantFromCode(), 1);
    SAFE_SYSCALL(raise(SIGSTOP));

    for (int i = 0; i < kIterations; ++i) {
      EXPECT_EQ(GetConstantFromCode(), i + 2) << "iteration " << i;
      SAFE_SYSCALL(raise(SIGSTOP));
    }
  });

  int status = 0;
  ASSERT_EQ(SAFE_SYSCALL(waitpid(child_pid, &status, 0)), child_pid);
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP);

  const void *insn_addr = reinterpret_cast<const void *>(&GetConstantFromCodeInsn);
  errno = 0;
  long original_data = ptrace(PTRACE_PEEKDATA, child_pid, insn_addr, nullptr);
  ASSERT_FALSE(original_data == -1 && errno != 0) << strerror(errno);

  for (int i = 0; i < kIterations; ++i) {
    long patched_data = EncodeConstantInsn(original_data, static_cast<uint8_t>(i + 2));
    auto request = (i % 2 == 0) ? PTRACE_POKEDATA : PTRACE_POKETEXT;
    ASSERT_THAT(ptrace(request, child_pid, insn_addr, patched_data), SyscallSucceeds());
    ASSERT_THAT(ptrace(PTRACE_CONT, child_pid, nullptr, 0), SyscallSucceeds());

    ASSERT_EQ(SAFE_SYSCALL(waitpid(child_pid, &status, 0)), child_pid);
    ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP)
        << "iteration " << i << ", status=" << std::hex << status;
  }

  ASSERT_THAT(ptrace(PTRACE_CONT, child_pid, nullptr, 0), SyscallSucceeds());
  EXPECT_TRUE(helper.WaitForChildren());
}

// Verifies that modifying syscall argument registers at syscall-enter-stop affects the dispatched
// syscall.
TEST(PtraceTest, ModifySyscallArgumentAtSyscallEnterStop) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();

  pid_t child_pid = helper.RunInForkedProcess([] {
    int fd = SAFE_SYSCALL(open("/dev/null", O_WRONLY));
    SAFE_SYSCALL(ptrace(PTRACE_TRACEME, 0, nullptr, nullptr));
    SAFE_SYSCALL(raise(SIGSTOP));

    const char data[] = "hello";
    ssize_t ret = SAFE_SYSCALL(write(fd, data, 5));

    // Tracer modifies the syscall argument to only write 2 bytes.
    ASSERT_EQ(ret, 2);
    SAFE_SYSCALL(close(fd));
  });

  int status = 0;
  ASSERT_EQ(SAFE_SYSCALL(waitpid(child_pid, &status, 0)), child_pid);
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP);

  ASSERT_THAT(ptrace(PTRACE_SETOPTIONS, child_pid, nullptr, PTRACE_O_TRACESYSGOOD),
              SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(StepToSyscallEntry(child_pid, {__NR_write}));

  // Modifies the syscall argument to write 2 bytes instead of 5.
  struct user_regs_struct regs = {};
  struct iovec iov = {.iov_base = &regs, .iov_len = sizeof(regs)};
  ASSERT_THAT(ptrace(PTRACE_GETREGSET, child_pid, NT_PRSTATUS, &iov), SyscallSucceeds());

#if defined(__x86_64__)
  ASSERT_EQ(regs.rdx, 5u);
  regs.rdx = 2;
#elif defined(__aarch64__)
  ASSERT_EQ(regs.regs[2], 5u);
  regs.regs[2] = 2;
#elif defined(__riscv)
  ASSERT_EQ(regs.a2, 5u);
  regs.a2 = 2;
#else
#error "Unsupported architecture"
#endif

  ASSERT_THAT(ptrace(PTRACE_SETREGSET, child_pid, NT_PRSTATUS, &iov), SyscallSucceeds());
  ASSERT_THAT(ptrace(PTRACE_CONT, child_pid, nullptr, 0), SyscallSucceeds());

  helper.ExpectExitValue(0);
  EXPECT_TRUE(helper.WaitForChildren());
}

// Verifies that modifying the syscall number register at syscall-enter-stop affects the dispatched
// syscall.
TEST(PtraceTest, ModifySyscallNumberAtSyscallEnterStop) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();

  pid_t child_pid = helper.RunInForkedProcess([] {
    pid_t expected_pid = getpid();

    SAFE_SYSCALL(ptrace(PTRACE_TRACEME, 0, nullptr, nullptr));
    SAFE_SYSCALL(raise(SIGSTOP));

    pid_t ret = static_cast<pid_t>(SAFE_SYSCALL(syscall(__NR_getppid)));

    // Tracer modifies the syscall number to getpid instead of getppid.
    ASSERT_EQ(ret, expected_pid);
  });

  int status = 0;
  ASSERT_EQ(SAFE_SYSCALL(waitpid(child_pid, &status, 0)), child_pid);
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP);

  ASSERT_THAT(ptrace(PTRACE_SETOPTIONS, child_pid, nullptr, PTRACE_O_TRACESYSGOOD),
              SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(StepToSyscallEntry(child_pid, {__NR_getppid}));

  // Modifies the syscall number to getpid instead of getppid.
  struct user_regs_struct regs = {};
  struct iovec iov = {.iov_base = &regs, .iov_len = sizeof(regs)};
  ASSERT_THAT(ptrace(PTRACE_GETREGSET, child_pid, NT_PRSTATUS, &iov), SyscallSucceeds());

#if defined(__x86_64__)
  ASSERT_EQ(regs.orig_rax, static_cast<unsigned long>(__NR_getppid));
  regs.orig_rax = __NR_getpid;
#elif defined(__aarch64__)
  ASSERT_EQ(regs.regs[8], static_cast<uint64_t>(__NR_getppid));
  regs.regs[8] = __NR_getpid;
#elif defined(__riscv)
  ASSERT_EQ(regs.a7, static_cast<unsigned long>(__NR_getppid));
  regs.a7 = __NR_getpid;
#else
#error "Unsupported architecture"
#endif

  ASSERT_THAT(ptrace(PTRACE_SETREGSET, child_pid, NT_PRSTATUS, &iov), SyscallSucceeds());
  ASSERT_THAT(ptrace(PTRACE_CONT, child_pid, nullptr, 0), SyscallSucceeds());

  helper.ExpectExitValue(0);
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST(PtraceTest, SigkillAtSyscallEnterAbortsSyscall) {
  int pipefd[2];
  ASSERT_THAT(pipe2(pipefd, O_NONBLOCK), SyscallSucceeds());
  fbl::unique_fd read_fd(pipefd[0]);
  fbl::unique_fd write_fd(pipefd[1]);

  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  pid_t child_pid = helper.RunInForkedProcess([&] {
    read_fd.reset();
    SAFE_SYSCALL(ptrace(PTRACE_TRACEME, 0, nullptr, nullptr));
    raise(SIGSTOP);
    // The tracer sends SIGKILL while stopped in PTRACE_SYSCALL entry for this write(2).
    // The write(2) must not be executed.
    const char kByte = 'x';
    std::ignore = write(write_fd.get(), &kByte, 1);
    _exit(0);
  });
  write_fd.reset();

  int status = 0;
  ASSERT_THAT(waitpid(child_pid, &status, 0), SyscallSucceedsWithValue(child_pid));
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP);
  ASSERT_THAT(ptrace(PTRACE_SETOPTIONS, child_pid, nullptr, PTRACE_O_TRACESYSGOOD),
              SyscallSucceeds());

  // Step until the tracee enters the write(2) syscall-enter stop.
  for (;;) {
    ASSERT_THAT(ptrace(PTRACE_SYSCALL, child_pid, nullptr, 0), SyscallSucceeds());
    ASSERT_THAT(waitpid(child_pid, &status, 0), SyscallSucceedsWithValue(child_pid));
    ASSERT_TRUE(WIFSTOPPED(status));
    if (WSTOPSIG(status) != (SIGTRAP | 0x80)) {
      continue;
    }
    ptrace_syscall_info info = {};
    ASSERT_THAT(ptrace(PTRACE_GET_SYSCALL_INFO, child_pid, sizeof(info), &info), SyscallSucceeds());
    if (info.op == PTRACE_SYSCALL_INFO_ENTRY && info.entry.nr == SYS_write) {
      break;
    }
  }

  ASSERT_THAT(kill(child_pid, SIGKILL), SyscallSucceeds());
  helper.ExpectSignal(SIGKILL);
  ASSERT_TRUE(helper.WaitForChildren());

  char buf = 0;
  EXPECT_EQ(read(read_fd.get(), &buf, 1), 0);
}

TEST(PtraceTest, SeizeOptionsValidation) {
  int notify_pipe[2];
  ASSERT_THAT(pipe(notify_pipe), SyscallSucceeds());
  fbl::unique_fd read_fd(notify_pipe[0]);
  fbl::unique_fd write_fd(notify_pipe[1]);

  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.KillChildrenOnDestroy();
  pid_t child_pid = helper.RunInForkedProcess([&] {
    write_fd.reset();
    char c = 0;
    ASSERT_THAT(read(read_fd.get(), &c, 1), SyscallSucceedsWithValue(1));
    _exit(0);
  });
  read_fd.reset();

  // Option validation precedes the same-thread-group EPERM check.
  EXPECT_THAT(ptrace(PTRACE_SEIZE, getpid(), 0, ~0UL), SyscallFailsWithErrno(EIO));

  // Unknown option bits must be rejected with EIO before attaching to the tracee.
  EXPECT_THAT(ptrace(PTRACE_SEIZE, child_pid, 0, 0x80000000UL), SyscallFailsWithErrno(EIO));
  EXPECT_THAT(ptrace(PTRACE_SEIZE, child_pid, 0, ~0UL), SyscallFailsWithErrno(EIO));
  EXPECT_THAT(ptrace(PTRACE_DETACH, child_pid, 0, 0), SyscallFailsWithErrno(ESRCH));

#if defined(__LP64__)
  // Non-zero high bits must be rejected with EIO rather than truncated away.
  EXPECT_THAT(ptrace(PTRACE_SEIZE, child_pid, 0, 1UL << 32), SyscallFailsWithErrno(EIO));
  EXPECT_THAT(ptrace(PTRACE_DETACH, child_pid, 0, 0), SyscallFailsWithErrno(ESRCH));
#endif

  // A subsequent PTRACE_SEIZE with valid options must attach and apply the options.
  ASSERT_THAT(ptrace(PTRACE_SEIZE, child_pid, 0, PTRACE_O_TRACEEXIT), SyscallSucceeds());
  ASSERT_THAT(write(write_fd.get(), "x", 1), SyscallSucceedsWithValue(1));

  int status = 0;
  ASSERT_THAT(waitpid(child_pid, &status, 0), SyscallSucceedsWithValue(child_pid));
  ASSERT_TRUE(WIFSTOPPED(status));
  EXPECT_EQ(status >> 8, (SIGTRAP | (PTRACE_EVENT_EXIT << 8)));

  ASSERT_THAT(ptrace(PTRACE_CONT, child_pid, 0, 0), SyscallSucceeds());
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST(PtraceTest, WaitWakesOnConcurrentPtraceAttach) {
  test_helper::ScopedPipe tracee_exit_pipe;
  test_helper::Rendezvous tracee_ready = test_helper::MakeRendezvous();

  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.KillChildrenOnDestroy();

  // Unrelated process (sibling of the tracer, not its child) so its stop does not notify the
  // tracer through the parent-child relationship.
  pid_t tracee_pid =
      helper.RunInForkedProcess([&tracee_exit_pipe, poker = std::move(tracee_ready.poker)] mutable {
        tracee_exit_pipe.WriteSide().reset();
        SAFE_SYSCALL(prctl(PR_SET_PTRACER, PR_SET_PTRACER_ANY, 0, 0, 0));
        poker.poke();

        char c = 0;
        ASSERT_THAT(HANDLE_EINTR(read(tracee_exit_pipe.ReadSide().get(), &c, 1)),
                    SyscallSucceedsWithValue(0));
      });
  tracee_exit_pipe.ReadSide().reset();

  pid_t tracer_pid = helper.RunInForkedProcess(
      [&tracee_exit_pipe, holder = std::move(tracee_ready.holder), tracee_pid] mutable {
        tracee_exit_pipe.WriteSide().reset();
        holder.hold();

        // Keep a living child so waitpid(-1, ...) blocks instead of returning ECHILD.
        test_helper::ScopedPipe child_exit_pipe;
        test_helper::ForkHelper child_helper;
        child_helper.OnlyWaitForForkedChildren();
        child_helper.KillChildrenOnDestroy();
        pid_t child_pid = child_helper.RunInForkedProcess([&child_exit_pipe] {
          child_exit_pipe.WriteSide().reset();
          char c = 0;
          ASSERT_THAT(HANDLE_EINTR(read(child_exit_pipe.ReadSide().get(), &c, 1)),
                      SyscallSucceedsWithValue(0));
        });
        child_exit_pipe.ReadSide().reset();

        pid_t my_pid = getpid();
        std::latch entering_wait(1);
        std::latch wait_done(1);

        std::thread sibling([my_pid, tracee_pid, child_pid, &entering_wait, &wait_done] {
          entering_wait.wait();
          if (testing::AssertionResult res =
                  test_helper::WaitUntilBlocked(my_pid, /*ignore_tracer=*/true);
              !res) {
            ADD_FAILURE() << res.message();
            kill(child_pid, SIGKILL);
            return;
          }

          if (ptrace(PTRACE_ATTACH, tracee_pid, nullptr, nullptr) != 0) {
            ADD_FAILURE() << "PTRACE_ATTACH failed: " << strerror(errno);
            kill(child_pid, SIGKILL);
            return;
          }

          // Stay alive until waitpid() reaps the stop; exiting would detach the tracee.
          wait_done.wait();
          EXPECT_THAT(ptrace(PTRACE_DETACH, tracee_pid, nullptr, nullptr), SyscallSucceeds());
        });

        int status = 0;
        entering_wait.count_down();
        pid_t waited = HANDLE_EINTR(waitpid(-1, &status, 0));
        wait_done.count_down();
        sibling.join();

        ASSERT_THAT(waited, SyscallSucceedsWithValue(tracee_pid));
        ASSERT_TRUE(WIFSTOPPED(status)) << "status = " << status;
        EXPECT_EQ(WSTOPSIG(status), SIGSTOP);

        child_exit_pipe.WriteSide().reset();
        EXPECT_TRUE(child_helper.WaitForChildren());
      });

  ASSERT_TRUE(helper.WaitForChild(tracer_pid).determined_result);
  tracee_exit_pipe.WriteSide().reset();
  EXPECT_TRUE(helper.WaitForChild(tracee_pid).determined_result);
}

TEST(PtraceTest, TwoThreadsTraceDifferentTraceesIndependently) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.KillChildrenOnDestroy();

  test_helper::Rendezvous c1_ready = test_helper::MakeRendezvous();
  test_helper::Rendezvous c1_exit = test_helper::MakeRendezvous();
  pid_t c1_pid = helper.RunInForkedProcess([&c1_exit, ready = std::move(c1_ready.poker),
                                            exit_barrier = std::move(c1_exit.holder)]() mutable {
    // Close the inherited write end so that closing the parent's poker delivers POLLHUP.
    c1_exit.poker = {};
    SAFE_SYSCALL(prctl(PR_SET_PTRACER, PR_SET_PTRACER_ANY, 0, 0, 0));
    ready.poke();
    exit_barrier.hold();
  });
  ASSERT_GT(c1_pid, 0);
  c1_ready.holder.hold();

  // Create these only after forking c1_pid, so that c1_pid does not inherit them.
  test_helper::Rendezvous c2_ready = test_helper::MakeRendezvous();
  test_helper::Rendezvous c2_exit = test_helper::MakeRendezvous();
  pid_t c2_pid = helper.RunInForkedProcess([&c1_exit, &c2_exit, ready = std::move(c2_ready.poker),
                                            exit_barrier = std::move(c2_exit.holder)]() mutable {
    c1_exit.poker = {};
    c2_exit.poker = {};
    SAFE_SYSCALL(prctl(PR_SET_PTRACER, PR_SET_PTRACER_ANY, 0, 0, 0));
    ready.poke();
    exit_barrier.hold();
  });
  ASSERT_GT(c2_pid, 0);
  c2_ready.holder.hold();

  std::latch both_attached(2);
  std::latch commands_tested(2);
  std::latch t1_exited(1);
  std::latch sentinel_forked(1);
  pid_t t1_sentinel_pid = 0;

  std::thread t1([&] {
    // Release the main thread and T2 even if an assertion below fails.
    auto release_sentinel_forked = fit::defer([&] { sentinel_forked.count_down(); });
    auto release_attached = fit::defer([&] { both_attached.count_down(); });
    auto release_tested = fit::defer([&] { commands_tested.count_down(); });

    // PR_SET_PDEATHSIG kills the sentinel once T1, the thread that forked it, exits.
    if (!ForkThreadExitSentinel(helper, {&c1_exit.poker, &c2_exit.poker}, &t1_sentinel_pid)) {
      return;
    }
    release_sentinel_forked.call();

    ASSERT_THAT(ptrace(PTRACE_ATTACH, c1_pid, nullptr, nullptr), SyscallSucceeds());
    int status = 0;
    ASSERT_THAT(HANDLE_EINTR(waitpid(c1_pid, &status, 0)), SyscallSucceedsWithValue(c1_pid));
    ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP);
    release_attached.call();
    both_attached.wait();

    // T1 cannot issue ptrace commands to T2's tracee (c2_pid), but can control its own (c1_pid).
    EXPECT_THAT(ptrace(PTRACE_SETOPTIONS, c2_pid, nullptr, PTRACE_O_TRACESYSGOOD),
                SyscallFailsWithErrno(ESRCH));
    EXPECT_THAT(ptrace(PTRACE_SETOPTIONS, c1_pid, nullptr, PTRACE_O_TRACESYSGOOD),
                SyscallSucceeds());

    release_tested.call();
    commands_tested.wait();
    // T1 exits here without detaching c1_pid; the kernel must detach c1_pid automatically.
  });

  // ForkHelper::RunInForkedProcess() runs code that is not async-signal-safe after fork(), which
  // can deadlock if another thread holds a lock that it needs during fork(). Start T2 only after
  // T1 has forked the sentinel, so that the only other thread is this one, waiting on the latch.
  sentinel_forked.wait();

  std::thread t2([&] {
    auto release_attached = fit::defer([&] { both_attached.count_down(); });
    auto release_tested = fit::defer([&] { commands_tested.count_down(); });

    ASSERT_THAT(ptrace(PTRACE_ATTACH, c2_pid, nullptr, nullptr), SyscallSucceeds());
    int status = 0;
    ASSERT_THAT(HANDLE_EINTR(waitpid(c2_pid, &status, 0)), SyscallSucceedsWithValue(c2_pid));
    ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP);
    release_attached.call();
    both_attached.wait();

    // T2 cannot issue ptrace commands to T1's tracee (c1_pid), but can control its own (c2_pid).
    EXPECT_THAT(ptrace(PTRACE_SETOPTIONS, c1_pid, nullptr, PTRACE_O_TRACESYSGOOD),
                SyscallFailsWithErrno(ESRCH));
    EXPECT_THAT(ptrace(PTRACE_SETOPTIONS, c2_pid, nullptr, PTRACE_O_TRACESYSGOOD),
                SyscallSucceeds());

    release_tested.call();
    commands_tested.wait();

    t1_exited.wait();

    // After T1 has exited, T2 still owns c2_pid and can control and detach it.
    EXPECT_THAT(ptrace(PTRACE_SETOPTIONS, c2_pid, nullptr, 0), SyscallSucceeds());
    ASSERT_THAT(ptrace(PTRACE_DETACH, c2_pid, nullptr, 0), SyscallSucceeds());
  });

  // Destroying a joinable std::thread terminates the process, so join T2 even if an assertion
  // below fails. These run in reverse order: release T2, then join it.
  auto join_t2 = fit::defer([&]() { t2.join(); });
  auto release_t2 = fit::defer([&]() { t1_exited.count_down(); });

  t1.join();
  // std::thread::join() can return before the kernel finishes exiting T1, including detaching
  // c1_pid. PR_SET_PDEATHSIG kills T1's sentinel only after that.
  ASSERT_GT(t1_sentinel_pid, 0);
  ASSERT_TRUE(helper.WaitForChild(t1_sentinel_pid, 0, SIGKILL).determined_result);
  // T1 exiting must have detached c1_pid, so it can be traced again. PTRACE_SEIZE fails with EPERM
  // if c1_pid is still attached.
  ASSERT_THAT(ptrace(PTRACE_SEIZE, c1_pid, nullptr, nullptr), SyscallSucceeds());
  release_t2.call();
  join_t2.call();

  c1_exit.poker.poke();
  c2_exit.poker.poke();
  EXPECT_TRUE(helper.WaitForChildren());
}

}  // namespace
