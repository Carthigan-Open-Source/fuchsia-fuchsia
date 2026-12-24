// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <sys/fsuid.h>
#include <sys/ioctl.h>
#include <sys/prctl.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/sysmacros.h>
#include <termios.h>
#include <unistd.h>

#include <array>
#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <memory>
#include <mutex>
#include <set>
#include <string>
#include <thread>
#include <utility>
#include <vector>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>
#include <linux/capability.h>

#include "src/starnix/tests/syscalls/cpp/capabilities_helper.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace {

int g_received_signal[64] = {};

void RecordSignalHandler(int signo) { g_received_signal[signo]++; }

void IgnoreSignal(int signal) {
  struct sigaction action = {};
  action.sa_handler = SIG_IGN;
  SAFE_SYSCALL(sigaction(signal, &action, nullptr));
}

void RecordSignal(int signal) {
  g_received_signal[signal] = 0;
  struct sigaction action = {};
  action.sa_handler = RecordSignalHandler;
  SAFE_SYSCALL(sigaction(signal, &action, nullptr));
}

long SleepNs(uint64_t count) {
  const uint64_t NS_PER_SECONDS = 1000000000;
  struct timespec ts = {.tv_sec = static_cast<time_t>(count / NS_PER_SECONDS),
                        .tv_nsec = static_cast<long>(count % NS_PER_SECONDS)};
  // TODO(qsr): Use nanosleep when starnix implements clock_nanosleep
  return syscall(SYS_nanosleep, &ts, nullptr);
}

int OpenMainTerminal(int additional_flags = 0) {
  int fd = SAFE_SYSCALL(posix_openpt(O_RDWR | additional_flags));
  SAFE_SYSCALL(grantpt(fd));
  SAFE_SYSCALL(unlockpt(fd));
  return fd;
}

TEST(JobControl, BackgroundProcessGroupDoNotUpdateOnDeath) {
  // Assume starnix always has /dev/ptmx mapped in.
  // TODO(https://fxbug.dev/317285180) don't skip on baseline
  if (!test_helper::IsStarnix() && access("/dev/ptmx", F_OK) == -1) {
    GTEST_SKIP() << "Pseudoterminal not available, skipping...";
  }
  test_helper::ScopedSigAction scoped_sigttou(SIGTTOU, SIG_IGN);
  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([] {
    test_helper::ForkHelper helper;
    SAFE_SYSCALL(setsid());
    int main_terminal = OpenMainTerminal();
    int replica_terminal = SAFE_SYSCALL(open(ptsname(main_terminal), O_RDWR));

    ASSERT_EQ(SAFE_SYSCALL(tcgetpgrp(replica_terminal)), getpid());
    pid_t child_pid = helper.RunInForkedProcess([&] {
      SAFE_SYSCALL(setpgid(0, 0));
      SAFE_SYSCALL(tcsetpgrp(replica_terminal, getpid()));

      ASSERT_EQ(SAFE_SYSCALL(tcgetpgrp(replica_terminal)), getpid());
    });

    // Wait for the child to die.
    ASSERT_TRUE(helper.WaitForChildren());

    // The foreground process group should still be the one from the child.
    ASSERT_EQ(SAFE_SYSCALL(tcgetpgrp(replica_terminal)), child_pid);

    ASSERT_EQ(setpgid(0, child_pid), -1)
        << "Expected not being able to join a process group that has no member anymore";
    ASSERT_EQ(errno, EPERM);
  });
}

TEST(JobControl, OrphanedProcessGroupsReceivesSignal) {
  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([&] {
    // Create a new session here, and associate it with the new terminal.
    SAFE_SYSCALL(setsid());

    helper.RunInForkedProcess([&] {
      // Create a new, non leader, process group.
      SAFE_SYSCALL(setpgid(0, 0));
      pid_t pid = helper.RunInForkedProcess([&] {
        // Deepest child. Set a SIGHUP handler, stop ourself, and check that we
        // are restarted and received the expected SIGHUP when our immediate
        // parent dies
        RecordSignal(SIGHUP);
        SAFE_SYSCALL(kill(getpid(), SIGTSTP));
        // At this point, a SIGHUP should have been received.
        // TODO(qsr): Remove the syscall that is there only because starnix
        // currently doesn't handle signal outside of syscalls, and doesn't
        // handle multiple signals at once.
        SAFE_SYSCALL(getpid());
        EXPECT_EQ(g_received_signal[SIGHUP], 1);
      });
      // Wait for the child to have stopped.
      SAFE_SYSCALL(waitid(P_PID, pid, nullptr, WSTOPPED));
    });
    // Wait for the child to die.
    ASSERT_TRUE(helper.WaitForChildren());
  });
}

class Pty : public testing::Test {
  void SetUp() {
    // Assume starnix always has /dev/ptmx mapped in.
    // TODO(https://fxbug.dev/317285180) don't skip on baseline
    if (!test_helper::IsStarnix() && access("/dev/ptmx", F_OK) == -1) {
      GTEST_SKIP() << "Pseudoterminal not available, skipping...";
    }
  }
};

TEST_F(Pty, SIGWINCH) {
  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([] {
    test_helper::ForkHelper helper;
    // Create a new session here, and associate it with the new terminal.
    SAFE_SYSCALL(setsid());
    int main_terminal = OpenMainTerminal();
    SAFE_SYSCALL(ioctl(main_terminal, TIOCSCTTY, 0));

    // Register a signal handler for sigusr1.
    RecordSignal(SIGUSR1);
    IgnoreSignal(SIGTTOU);
    IgnoreSignal(SIGHUP);

    // fork a child, move it to its own process group and makes it the
    // foreground one.
    helper.RunInForkedProcess([&] {
      SAFE_SYSCALL(setpgid(0, 0));
      SAFE_SYSCALL(tcsetpgrp(main_terminal, getpid()));

      // Register a signal handler for sigwinch.
      IgnoreSignal(SIGUSR1);
      RecordSignal(SIGWINCH);

      // Send a SIGUSR1 to notify our parent.
      SAFE_SYSCALL(kill(getppid(), SIGUSR1));

      // Wait for a SIGWINCH
      while (g_received_signal[SIGWINCH] == 0) {
        SleepNs(10e7);
      }
    });
    // Wait for SIGUSR1
    while (g_received_signal[SIGUSR1] == 0) {
      SleepNs(10e7);
    }

    // Resize the window, which must generate a SIGWINCH for the children.
    struct winsize ws = {.ws_row = 10, .ws_col = 10};
    SAFE_SYSCALL(ioctl(main_terminal, TIOCSWINSZ, &ws));
  });
}

void ReadExact(int fd, char* buf, size_t count) {
  size_t total = 0;
  while (total < count) {
    struct pollfd pfd = {.fd = fd, .events = POLLIN};
    ASSERT_THAT(HANDLE_EINTR(poll(&pfd, 1, 5000)), SyscallSucceedsWithValue(1));
    ssize_t n = HANDLE_EINTR(read(fd, buf + total, count - total));
    ASSERT_THAT(n, SyscallSucceeds());
    ASSERT_GT(n, 0);
    total += static_cast<size_t>(n);
  }
}

TEST_F(Pty, OpenDevTTY) {
  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([&] {
    test_helper::ScopedSigAction ignore_sighup(SIGHUP, SIG_IGN);
    // Create a new session here, and associate it with the new terminal.
    SAFE_SYSCALL(setsid());

    fbl::unique_fd main_terminal(OpenMainTerminal(O_NONBLOCK));
    SAFE_SYSCALL(ioctl(main_terminal.get(), TIOCSCTTY, 0));

    fbl::unique_fd first_tty(SAFE_SYSCALL(open("/dev/tty", O_RDWR)));
    fbl::unique_fd other_terminal(SAFE_SYSCALL(open("/dev/tty", O_RDWR)));
    struct stat stats;
    SAFE_SYSCALL(fstat(other_terminal.get(), &stats));

    ASSERT_EQ(major(stats.st_rdev), 5u);
    ASSERT_EQ(minor(stats.st_rdev), 0u);

    // TIOCSCTTY on the main side selects the replica side as the controlling
    // terminal, so /dev/tty is a replica fd (TIOCGPTN fails with ENOTTY).
    unsigned int ptn = 0;
    EXPECT_THAT(ioctl(other_terminal.get(), TIOCGPTN, &ptn), SyscallFailsWithErrno(ENOTTY));

    // Writes to /dev/tty (replica) are readable from main_terminal.
    ASSERT_EQ(write(other_terminal.get(), "h\n", 2), 2);
    char buf[20] = {};
    ASSERT_NO_FATAL_FAILURE(ReadExact(main_terminal.get(), buf, 3));
    ASSERT_EQ(strncmp(buf, "h\r\n", 3), 0);

    // Writes to main_terminal are readable from /dev/tty (replica).
    ASSERT_EQ(write(main_terminal.get(), "in\n", 3), 3);
    char replica_buf[20] = {};
    ASSERT_NO_FATAL_FAILURE(ReadExact(other_terminal.get(), replica_buf, 3));
    ASSERT_EQ(strncmp(replica_buf, "in\n", 3), 0);
  });
}

TEST_F(Pty, RedundantTIOCSCTTY) {
  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([&] {
    test_helper::ScopedSigAction ignore_sighup(SIGHUP, SIG_IGN);
    // Create a new session here, and associate it with the new terminal.
    SAFE_SYSCALL(setsid());
    fbl::unique_fd main_terminal(OpenMainTerminal());
    fbl::unique_fd replica_terminal(
        SAFE_SYSCALL(open(ptsname(main_terminal.get()), O_RDWR | O_NOCTTY)));

    // First call to TIOCSCTTY on main should succeed.
    ASSERT_THAT(ioctl(main_terminal.get(), TIOCSCTTY, 0), SyscallSucceeds());

    // Redundant TIOCSCTTY on main and replica should succeed (no-op).
    ASSERT_THAT(ioctl(main_terminal.get(), TIOCSCTTY, 0), SyscallSucceeds());
    ASSERT_THAT(ioctl(replica_terminal.get(), TIOCSCTTY, 0), SyscallSucceeds());

    // Detach via replica and verify the reverse order (replica -> main).
    ASSERT_THAT(ioctl(replica_terminal.get(), TIOCNOTTY, 0), SyscallSucceeds());
    ASSERT_THAT(ioctl(replica_terminal.get(), TIOCSCTTY, 0), SyscallSucceeds());
    ASSERT_THAT(ioctl(replica_terminal.get(), TIOCSCTTY, 0), SyscallSucceeds());
    ASSERT_THAT(ioctl(main_terminal.get(), TIOCSCTTY, 0), SyscallSucceeds());
  });
}

TEST_F(Pty, MainCloseWithDevTtyOpen) {
  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([&] {
    test_helper::ScopedSigAction ignore_sighup(SIGHUP, SIG_IGN);
    SAFE_SYSCALL(setsid());

    fbl::unique_fd main_terminal(OpenMainTerminal());
    std::string replica_path = ptsname(main_terminal.get());
    ASSERT_THAT(ioctl(main_terminal.get(), TIOCSCTTY, 0), SyscallSucceeds());

    fbl::unique_fd tty_fd(SAFE_SYSCALL(open("/dev/tty", O_RDWR)));
    unsigned int ptn = 0;
    EXPECT_THAT(ioctl(tty_fd.get(), TIOCGPTN, &ptn), SyscallFailsWithErrno(ENOTTY));

    // Closing the main PTY while /dev/tty remains open must release the main
    // side: /dev/pts/<id> disappears, /dev/tty observes hangup/EIO, and
    // subsequent opens of /dev/tty fail with ENXIO.
    main_terminal.reset();

    struct stat st = {};
    EXPECT_THAT(stat(replica_path.c_str(), &st), SyscallFailsWithErrno(ENOENT));
    EXPECT_THAT(open(replica_path.c_str(), O_RDWR | O_NOCTTY), SyscallFailsWithErrno(ENOENT));

    struct pollfd pfd = {.fd = tty_fd.get(), .events = POLLIN | POLLOUT};
    ASSERT_EQ(SAFE_SYSCALL(poll(&pfd, 1, 0)), 1);
    EXPECT_NE(static_cast<unsigned int>(pfd.revents) & static_cast<unsigned int>(POLLHUP), 0u);

    pid_t pgid = 0;
    EXPECT_THAT(ioctl(tty_fd.get(), TIOCGPGRP, &pgid), SyscallFailsWithErrno(EIO));
    pid_t sid = 0;
    EXPECT_THAT(ioctl(tty_fd.get(), TIOCGSID, &sid), SyscallFailsWithErrno(EIO));
    EXPECT_THAT(ioctl(tty_fd.get(), TIOCNOTTY, 0), SyscallFailsWithErrno(EIO));
    pgid = getpid();
    EXPECT_THAT(ioctl(tty_fd.get(), TIOCSPGRP, &pgid), SyscallFailsWithErrno(ENOTTY));
    int available = 0;
    EXPECT_THAT(ioctl(tty_fd.get(), FIONREAD, &available), SyscallFailsWithErrno(EIO));
    struct termios termios = {};
    EXPECT_THAT(ioctl(tty_fd.get(), TCGETS, &termios), SyscallFailsWithErrno(EIO));
    struct winsize ws = {};
    EXPECT_THAT(ioctl(tty_fd.get(), TIOCGWINSZ, &ws), SyscallFailsWithErrno(EIO));
    EXPECT_THAT(open("/dev/tty", O_RDWR), SyscallFailsWithErrno(ENXIO));
  });
}

TEST_F(Pty, TIOCNOTTYRejectsMainFd) {
  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([&] {
    test_helper::ScopedSigAction ignore_sighup(SIGHUP, SIG_IGN);
    SAFE_SYSCALL(setsid());

    fbl::unique_fd main_terminal(OpenMainTerminal());
    fbl::unique_fd replica_terminal(
        SAFE_SYSCALL(open(ptsname(main_terminal.get()), O_RDWR | O_NOCTTY)));
    ASSERT_THAT(ioctl(main_terminal.get(), TIOCSCTTY, 0), SyscallSucceeds());

    // TIOCNOTTY on the main side fails with ENOTTY even when TIOCSCTTY was
    // invoked on main_terminal.
    EXPECT_THAT(ioctl(main_terminal.get(), TIOCNOTTY, 0), SyscallFailsWithErrno(ENOTTY));

    // Controlling terminal remains attached and can be detached via /dev/tty.
    fbl::unique_fd tty_fd(SAFE_SYSCALL(open("/dev/tty", O_RDWR)));
    ASSERT_THAT(ioctl(tty_fd.get(), TIOCNOTTY, 0), SyscallSucceeds());
    EXPECT_THAT(open("/dev/tty", O_RDWR), SyscallFailsWithErrno(ENXIO));
    tty_fd.reset();

    // Re-attach via replica; TIOCNOTTY still fails on main and succeeds on replica.
    ASSERT_THAT(ioctl(replica_terminal.get(), TIOCSCTTY, 0), SyscallSucceeds());
    EXPECT_THAT(ioctl(main_terminal.get(), TIOCNOTTY, 0), SyscallFailsWithErrno(ENOTTY));
    ASSERT_THAT(ioctl(replica_terminal.get(), TIOCNOTTY, 0), SyscallSucceeds());
    EXPECT_THAT(open("/dev/tty", O_RDWR), SyscallFailsWithErrno(ENXIO));
  });
}

TEST_F(Pty, LockedPtyDevTtyReturnsEIO) {
  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([&] {
    test_helper::ScopedSigAction ignore_sighup(SIGHUP, SIG_IGN);
    SAFE_SYSCALL(setsid());

    fbl::unique_fd main_terminal(SAFE_SYSCALL(posix_openpt(O_RDWR | O_NOCTTY)));
    ASSERT_THAT(ioctl(main_terminal.get(), TIOCSCTTY, 0), SyscallSucceeds());

    // Opening /dev/tty on a locked PTY fails with EIO until unlocked.
    EXPECT_THAT(open("/dev/tty", O_RDWR), SyscallFailsWithErrno(EIO));

    int unlock = 0;
    ASSERT_THAT(ioctl(main_terminal.get(), TIOCSPTLCK, &unlock), SyscallSucceeds());
    fbl::unique_fd tty_fd(SAFE_SYSCALL(open("/dev/tty", O_RDWR)));

    int lock = 1;
    ASSERT_THAT(ioctl(main_terminal.get(), TIOCSPTLCK, &lock), SyscallSucceeds());
    EXPECT_THAT(open("/dev/tty", O_RDWR), SyscallFailsWithErrno(EIO));
  });
}

TEST_F(Pty, StealTIOCSCTTY) {
  test_helper::ForkHelper helper;
  test_helper::Rendezvous acquired = test_helper::MakeRendezvous();
  test_helper::Rendezvous stolen = test_helper::MakeRendezvous();

  int main_terminal = OpenMainTerminal();
  std::string replica_path = ptsname(main_terminal);

  // Session 1 (The victim)
  helper.RunInForkedProcess([&] {
    // Close unused rendezvous sides.
    acquired.holder = {};
    stolen.poker = {};

    SAFE_SYSCALL(setsid());
    int replica_fd = SAFE_SYSCALL(open(replica_path.c_str(), O_RDWR));
    SAFE_SYSCALL(ioctl(replica_fd, TIOCSCTTY, 0));

    // Verify we have it.
    int tty_fd = SAFE_SYSCALL(open("/dev/tty", O_RDWR));
    close(tty_fd);

    // Notify Session 2 that we have acquired it.
    acquired.poker.poke();

    // Wait until Session 2 has stolen it (or tried to).
    stolen.holder.hold();

    if (test_helper::HasSysAdmin()) {
      // Verify we NO LONGER have it.
      // Opening /dev/tty should now fail with ENXIO.
      int ret = open("/dev/tty", O_RDWR);
      EXPECT_EQ(ret, -1);
      EXPECT_EQ(errno, ENXIO);
    } else {
      // Verify we STILL have it.
      int tty_fd = SAFE_SYSCALL(open("/dev/tty", O_RDWR));
      close(tty_fd);
    }
  });

  // Session 2 (The thief)
  helper.RunInForkedProcess([&] {
    // Close unused rendezvous sides.
    acquired.poker = {};
    stolen.holder = {};

    // Wait until Session 1 has acquired it.
    acquired.holder.hold();

    SAFE_SYSCALL(setsid());
    int replica_fd = SAFE_SYSCALL(open(replica_path.c_str(), O_RDWR));

    // Attempt to acquire without steal flag. Should fail with EPERM.
    int ret = ioctl(replica_fd, TIOCSCTTY, 0);
    EXPECT_EQ(ret, -1);
    EXPECT_EQ(errno, EPERM);

    if (test_helper::HasSysAdmin()) {
      // Attempt to steal with steal flag = 1. Should succeed.
      SAFE_SYSCALL(ioctl(replica_fd, TIOCSCTTY, 1));

      // Verify we now have it.
      int tty_fd = SAFE_SYSCALL(open("/dev/tty", O_RDWR));
      close(tty_fd);
    } else {
      // Attempt to steal without CAP_SYS_ADMIN. Should fail with EPERM.
      ret = ioctl(replica_fd, TIOCSCTTY, 1);
      EXPECT_EQ(ret, -1);
      EXPECT_EQ(errno, EPERM);
    }

    // Notify Session 1 that we are done.
    stolen.poker.poke();
  });

  ASSERT_TRUE(helper.WaitForChildren());
  close(main_terminal);
}

TEST_F(Pty, ioctl_TCSETSF) {
  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([&] {
    // Create a new session here, and associate it with the new terminal.
    SAFE_SYSCALL(setsid());
    int main_terminal = OpenMainTerminal();

    struct termios config;
    SAFE_SYSCALL(ioctl(main_terminal, TCGETS, &config));
    SAFE_SYSCALL(ioctl(main_terminal, TCSETSF, &config));
  });
}

void FullWrite(int fd, const char* buffer, ssize_t size) {
  ASSERT_EQ(write(fd, buffer, size), size);
}

TEST_F(Pty, EndOfFile) {
  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([&] {
    // Create a new session here.
    SAFE_SYSCALL(setsid());
    int main_terminal = OpenMainTerminal();
    int replica_terminal = SAFE_SYSCALL(open(ptsname(main_terminal), O_RDWR | O_NONBLOCK));

    char source_buffer[2];
    source_buffer[0] = 4;  // ^D
    source_buffer[1] = '\n';
    char target_buffer[2];

    FullWrite(main_terminal, source_buffer, 1);
    ASSERT_EQ(0, SAFE_SYSCALL(read(replica_terminal, target_buffer, 2)));
    ASSERT_EQ(-1, read(replica_terminal, target_buffer, 2));
    ASSERT_EQ(EAGAIN, errno);

    FullWrite(main_terminal, source_buffer, 2);
    ASSERT_EQ(0, SAFE_SYSCALL(read(replica_terminal, target_buffer, 2)));
    ASSERT_EQ(1, SAFE_SYSCALL(read(replica_terminal, target_buffer, 2)));
    ASSERT_EQ('\n', target_buffer[0]);

    FullWrite(main_terminal, source_buffer, 1);
    FullWrite(main_terminal, source_buffer + 1, 1);
    ASSERT_EQ(0, SAFE_SYSCALL(read(replica_terminal, target_buffer, 2)));
    ASSERT_EQ(1, SAFE_SYSCALL(read(replica_terminal, target_buffer, 2)));
    ASSERT_EQ('\n', target_buffer[0]);

    source_buffer[0] = 4;  // ^D
    source_buffer[1] = 4;  // ^D
    FullWrite(main_terminal, source_buffer, 2);
    ASSERT_EQ(0, SAFE_SYSCALL(read(replica_terminal, target_buffer, 2)));
    ASSERT_EQ(0, SAFE_SYSCALL(read(replica_terminal, target_buffer, 2)));
    ASSERT_EQ(-1, read(replica_terminal, target_buffer, 2));
    ASSERT_EQ(EAGAIN, errno);

    source_buffer[0] = ' ';
    source_buffer[1] = 4;  // ^D
    FullWrite(main_terminal, source_buffer, 2);
    ASSERT_EQ(1, SAFE_SYSCALL(read(replica_terminal, target_buffer, 2)));
    ASSERT_EQ(' ', target_buffer[0]);
  });
}

TEST_F(Pty, EchoModes) {
  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([&] {
    // Create a new session here.
    SAFE_SYSCALL(setsid());
    int main_terminal = OpenMainTerminal();
    int replica_terminal = SAFE_SYSCALL(open(ptsname(main_terminal), O_RDWR | O_NONBLOCK));

    unsigned default_lflags = ISIG | ICANON | ECHO | ECHOE | ECHOK | ECHOCTL | ECHOKE | IEXTEN;

    struct termios termios = {};
    ASSERT_EQ(0, SAFE_SYSCALL(tcgetattr(main_terminal, &termios)));
    ASSERT_EQ(default_lflags, termios.c_lflag);
    memset(&termios, 0, sizeof(termios));
    ASSERT_EQ(0, SAFE_SYSCALL(tcgetattr(replica_terminal, &termios)));
    ASSERT_EQ(default_lflags, termios.c_lflag);

    auto check_input = [main_terminal, replica_terminal](const char* input, const char* main_str,
                                                         const char* replicate_str) {
      char target_buffer[64] = {};

      FullWrite(main_terminal, input, strlen(input));
      ASSERT_EQ((ssize_t)strlen(main_str),
                SAFE_SYSCALL(read(main_terminal, target_buffer, sizeof(target_buffer) - 1)));
      ASSERT_STREQ(main_str, target_buffer);
      memset(target_buffer, 0, sizeof(target_buffer));
      ASSERT_EQ((ssize_t)strlen(replicate_str),
                SAFE_SYSCALL(read(replica_terminal, target_buffer, sizeof(target_buffer) - 1)));
      ASSERT_STREQ(replicate_str, target_buffer);
    };

    // clang-format off
    check_input("ab\x7F" "cd\n", "ab\b \bcd\r\n", "acd\n");
    check_input("ab\x01" "cd\n", "ab^Acd\r\n", "ab\x01" "cd\n");
    check_input("ab\x06" "cd\n", "ab^Fcd\r\n", "ab\x06" "cd\n");
    check_input("ab\x07" "cd\n", "ab^Gcd\r\n", "ab\x07" "cd\n");
    check_input("ab\x08" "cd\n", "ab^Hcd\r\n", "ab\x08" "cd\n");
    check_input("ab\x09" "cd\n", "ab\tcd\r\n", "ab\tcd\n");
    check_input("ab\x0E" "cd\n", "ab^Ncd\r\n", "ab\x0E" "cd\n");
    check_input("ab\x0F" "cd\n", "ab^Ocd\r\n", "ab\x0F" "cd\n");
    check_input("ab\x15" "cd\n", "ab\b \b\b \bcd\r\n", "cd\n");
    check_input("ab\x1B" "cd\n", "ab^[cd\r\n", "ab\x1B" "cd\n");
    // clang-format on
  });
}
TEST_F(Pty, EchoFlags) {
  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([&] {
    // Create a new session here.
    SAFE_SYSCALL(setsid());
    int main_terminal = OpenMainTerminal();
    int replica_terminal = SAFE_SYSCALL(open(ptsname(main_terminal), O_RDWR | O_NONBLOCK));

    struct termios termios = {};
    ASSERT_EQ(0, SAFE_SYSCALL(tcgetattr(main_terminal, &termios)));

    auto check_input = [main_terminal, replica_terminal](unsigned int lflags, const char* input,
                                                         const char* main_str,
                                                         const char* replicate_str) {
      char target_buffer[64] = {};

      // Set the flags
      struct termios termios = {};
      ASSERT_EQ(0, SAFE_SYSCALL(tcgetattr(main_terminal, &termios)));
      termios.c_lflag = lflags;
      ASSERT_EQ(0, SAFE_SYSCALL(tcsetattr(main_terminal, TCSANOW, &termios)));

      FullWrite(main_terminal, input, strlen(input));
      ASSERT_EQ((ssize_t)strlen(main_str),
                SAFE_SYSCALL(read(main_terminal, target_buffer, sizeof(target_buffer) - 1)));
      ASSERT_STREQ(main_str, target_buffer);
      memset(target_buffer, 0, sizeof(target_buffer));
      ASSERT_EQ((ssize_t)strlen(replicate_str),
                SAFE_SYSCALL(read(replica_terminal, target_buffer, sizeof(target_buffer) - 1)));
      ASSERT_STREQ(replicate_str, target_buffer);
    };

    // Test different combinations of echo flags
    unsigned base_lflags = ISIG | ICANON | ECHO | ECHOCTL | IEXTEN;

    // Just ECHO
    check_input(base_lflags, "abc\n", "abc\r\n", "abc\n");

    // ECHO + ECHOE (erase char)
    check_input(base_lflags | ECHOE,
                "ab\x7F"
                "c\n",
                "ab\b \bc\r\n", "ac\n");

    // ECHO + ECHOK (kill line)
    check_input(base_lflags | ECHOK,
                "ab\x15"
                "c\n",
                "ab^U\r\nc\r\n", "c\n");

    // ECHO + ECHOE + ECHOK (erase char + kill line)
    check_input(base_lflags | ECHOE | ECHOK,
                "ab\x7F\x15"
                "c\n",
                "ab\b \b^U\r\nc\r\n", "c\n");

    // ECHO + ECHOE + ECHOK + ECHOKE (erase char + kill line + kill line erase)
    check_input(base_lflags | ECHOE | ECHOK | ECHOKE,
                "abc\x7F\x15"
                "d\n",
                "abc\b \b\b \b\b \bd\r\n", "d\n");
  });
}

TEST_F(Pty, SendSignals) {
  test_helper::ForkHelper helper;

  std::map<int, char> signal_and_control_character;
  signal_and_control_character[SIGINT] = 3;
  signal_and_control_character[SIGQUIT] = 28;
  signal_and_control_character[SIGSTOP] = 26;

  for (auto [s, c] : signal_and_control_character) {
    auto signal = s;
    auto character = c;

    helper.RunInForkedProcess([signal, character] {
      test_helper::ForkHelper helper;
      // Create a new session here, and associate it with the new terminal.
      SAFE_SYSCALL(setsid());
      int main_terminal = OpenMainTerminal();
      SAFE_SYSCALL(ioctl(main_terminal, TIOCSCTTY, 0));

      // Register a signal handler for sigusr1.
      RecordSignal(SIGUSR1);
      IgnoreSignal(SIGTTOU);
      IgnoreSignal(SIGHUP);

      // fork a child, move it to its own process group and makes it the
      // foreground one.
      pid_t child_pid = helper.RunInForkedProcess([&] {
        SAFE_SYSCALL(setpgid(0, 0));
        SAFE_SYSCALL(tcsetpgrp(main_terminal, getpid()));

        // Send a SIGUSR1 to notify our parent.
        SAFE_SYSCALL(kill(getppid(), SIGUSR1));

        // Wait to be killed by our parent.
        for (;;) {
          SleepNs(10e8);
        }
      });
      // Wait for SIGUSR1
      while (g_received_signal[SIGUSR1] == 0) {
        SleepNs(10e7);
      }

      // Send control character.
      char buffer[1];
      buffer[0] = character;
      SAFE_SYSCALL(write(main_terminal, buffer, 1));

      int wstatus;
      pid_t received_pid = SAFE_SYSCALL(waitpid(child_pid, &wstatus, WUNTRACED));
      ASSERT_EQ(received_pid, child_pid);
      if (signal == SIGSTOP) {
        ASSERT_TRUE(WIFSTOPPED(wstatus));
        // Ensure the children is called, even when only stopped.
        SAFE_SYSCALL(kill(child_pid, SIGKILL));
        ASSERT_TRUE(
            helper.WaitForChild(child_pid, /*expected_exit_status=*/0, SIGKILL).determined_result);
      } else {
        ASSERT_TRUE(WIFSIGNALED(wstatus));
        ASSERT_EQ(WTERMSIG(wstatus), signal);
      }
    });
    ASSERT_TRUE(helper.WaitForChildren());
  }
}

TEST_F(Pty, CloseMainTerminal) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    IgnoreSignal(SIGHUP);
    // Create a new session here, and associate it with the new terminal.
    SAFE_SYSCALL(setsid());
    int main_terminal = OpenMainTerminal(O_NONBLOCK | O_NOCTTY);
    int replica_terminal =
        SAFE_SYSCALL(open(ptsname(main_terminal), O_RDWR | O_NONBLOCK | O_NOCTTY));
    ASSERT_EQ(open("/dev/tty", O_RDWR), -1);
    ASSERT_EQ(errno, ENXIO);
    close(main_terminal);
    char buffer[1];
    ASSERT_EQ(read(replica_terminal, buffer, 1), 0);
    ASSERT_EQ(write(replica_terminal, buffer, 1), -1);
    EXPECT_EQ(EIO, errno);

    short all_events = POLLIN | POLLPRI | POLLOUT | POLLRDHUP | POLLERR | POLLHUP | POLLNVAL;
    struct pollfd fds = {replica_terminal, all_events, 0};
    ASSERT_EQ(1, SAFE_SYSCALL(poll(&fds, 1, -1)));
    EXPECT_EQ(fds.revents, POLLIN | POLLOUT | POLLERR | POLLHUP);
  });
}

TEST_F(Pty, CloseReplicaTerminal) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    // Create a new session here, and associate it with the new terminal.
    SAFE_SYSCALL(setsid());
    int main_terminal = OpenMainTerminal(O_NONBLOCK | O_NOCTTY);
    int replica_terminal =
        SAFE_SYSCALL(open(ptsname(main_terminal), O_RDWR | O_NONBLOCK | O_NOCTTY));
    ASSERT_EQ(open("/dev/tty", O_RDWR), -1);
    ASSERT_EQ(errno, ENXIO);
    close(replica_terminal);

    char buffer[1];
    ASSERT_EQ(read(main_terminal, buffer, 1), -1);
    EXPECT_EQ(EIO, errno);

    short all_events = POLLIN | POLLPRI | POLLOUT | POLLRDHUP | POLLERR | POLLHUP | POLLNVAL;
    struct pollfd fds = {main_terminal, all_events, 0};
    ASSERT_EQ(1, SAFE_SYSCALL(poll(&fds, 1, -1)));
    ASSERT_EQ(fds.revents, POLLOUT | POLLHUP);

    ASSERT_EQ(write(main_terminal, buffer, 1), 1);
  });
}

TEST_F(Pty, DetectReplicaClosing) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([] {
    test_helper::ForkHelper helper;
    // Create a new session here, and associate it with the new terminal.
    SAFE_SYSCALL(setsid());
    int main_terminal = OpenMainTerminal(O_NOCTTY);
    int replica_terminal = SAFE_SYSCALL(open(ptsname(main_terminal), O_RDWR | O_NOCTTY));

    struct pollfd fds = {main_terminal, POLLIN, 0};

    RecordSignal(SIGUSR1);
    pid_t child_pid = helper.RunInForkedProcess([&] {
      close(main_terminal);
      RecordSignal(SIGUSR2);
      SAFE_SYSCALL(kill(getppid(), SIGUSR1));
      // Wait for SIGUSR2
      while (g_received_signal[SIGUSR2] == 0) {
        SleepNs(10e7);
      }
    });

    close(replica_terminal);
    // Wait for SIGUSR1
    while (g_received_signal[SIGUSR1] == 0) {
      SleepNs(10e7);
    }
    SAFE_SYSCALL(kill(child_pid, SIGUSR2));
    ASSERT_EQ(1, SAFE_SYSCALL(HANDLE_EINTR(poll(&fds, 1, 10000))));
    ASSERT_EQ(fds.revents, POLLHUP);
  });
}

TEST_F(Pty, NewInstance) {
  // TODO(https://fxbug.dev/317285180) don't skip on baseline
  if (getuid() != 0) {
    GTEST_SKIP() << "Can only be run as root.";
  }

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    test_helper::ScopedTempDir mount_point1, mount_point2;

    // Mount a default devpts instance.
    auto mount1 = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedMount::Mount("devpts", mount_point1.path(), "devpts", 0, nullptr));

    // Mount a new devpts instance.
    auto mount2 = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedMount::Mount("devpts", mount_point2.path(), "devpts", 0, "newinstance"));

    struct stat stat_buf;

    // Open ptmx in the first instance, which should create pts/<id>.
    std::string ptmx1_path = mount_point1.path() + "/ptmx";
    fbl::unique_fd ptmx1_fd(open(ptmx1_path.c_str(), O_RDWR));
    ASSERT_TRUE(ptmx1_fd.is_valid());

    int pty1_id = -1;
    ASSERT_EQ(0, ioctl(ptmx1_fd.get(), TIOCGPTN, &pty1_id));

    std::string pts1_id_path = mount_point1.path() + "/" + std::to_string(pty1_id);
    ASSERT_EQ(0, stat(pts1_id_path.c_str(), &stat_buf));

    // The two instances should be separate. Opening a pty in the first instance
    // should not create a new pty in the second one.
    std::string pts2_0_path = mount_point2.path() + "/0";
    ASSERT_EQ(-1, stat(pts2_0_path.c_str(), &stat_buf));
    ASSERT_EQ(ENOENT, errno);
    std::string pts2_id_path = mount_point2.path() + "/" + std::to_string(pty1_id);
    ASSERT_EQ(-1, stat(pts2_id_path.c_str(), &stat_buf));
    ASSERT_EQ(ENOENT, errno);

    // Open ptmx in the second instance, which should now create pts/0.
    std::string ptmx2_path = mount_point2.path() + "/ptmx";
    fbl::unique_fd ptmx2_fd(open(ptmx2_path.c_str(), O_RDWR));
    ASSERT_TRUE(ptmx2_fd.is_valid());

    int pty2_id = -1;
    ASSERT_EQ(0, ioctl(ptmx2_fd.get(), TIOCGPTN, &pty2_id));
    ASSERT_EQ(0, pty2_id);

    ASSERT_EQ(0, stat(pts2_0_path.c_str(), &stat_buf));
  });
}

class DevPtsCredsTest : public testing::Test {
 protected:
  struct MountedDevPts {
    // Declared so destruction closes dir_fd before unmounting, and unmounts
    // before removing mount_point.
    test_helper::ScopedTempDir mount_point;
    test_helper::ScopedMount mount;
    fbl::unique_fd dir_fd;

    const std::string& path() const { return mount_point.path(); }
    int fd() const { return dir_fd.get(); }
  };

  void SetUp() override {
    SKIP_UNLESS_PRIVILEGED(test_helper::HasSysAdmin());
    SKIP_UNLESS_PRIVILEGED(test_helper::CanSwitchUids());
  }

  static void MountDevPts(MountedDevPts* out, const char* options = "newinstance,ptmxmode=0666") {
    ASSERT_NE(out, nullptr);
    out->mount = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedMount::Mount("devpts", out->mount_point.path(), "devpts", 0, options));
    out->dir_fd.reset(open(out->mount_point.path().c_str(), O_RDONLY | O_DIRECTORY));
    ASSERT_THAT(out->dir_fd.get(), SyscallSucceeds());
  }

  static void OpenMainAndUnlock(int dir_fd, fbl::unique_fd* main_fd_out, int* pty_id_out) {
    fbl::unique_fd main_fd(openat(dir_fd, "ptmx", O_RDWR | O_NOCTTY));
    ASSERT_THAT(main_fd.get(), SyscallSucceeds());

    int unlock = 0;
    ASSERT_THAT(ioctl(main_fd.get(), TIOCSPTLCK, &unlock), SyscallSucceeds());

    int pty_id = -1;
    ASSERT_THAT(ioctl(main_fd.get(), TIOCGPTN, &pty_id), SyscallSucceeds());

    *main_fd_out = std::move(main_fd);
    *pty_id_out = pty_id;
  }

  static void OpenMainAndStatReplica(int dir_fd, fbl::unique_fd* main_fd_out,
                                     std::string* replica_name_out, struct stat* stat_out) {
    fbl::unique_fd main_fd(openat(dir_fd, "ptmx", O_RDWR | O_NOCTTY));
    ASSERT_THAT(main_fd.get(), SyscallSucceeds());

    int pty_id = -1;
    ASSERT_THAT(ioctl(main_fd.get(), TIOCGPTN, &pty_id), SyscallSucceeds());
    std::string replica_name = std::to_string(pty_id);
    ASSERT_THAT(fstatat(dir_fd, replica_name.c_str(), stat_out, 0), SyscallSucceeds());

    *main_fd_out = std::move(main_fd);
    *replica_name_out = std::move(replica_name);
  }

  static void StatNewReplica(int dir_fd, struct stat* stat_out) {
    fbl::unique_fd main_fd;
    std::string replica_name;
    OpenMainAndStatReplica(dir_fd, &main_fd, &replica_name, stat_out);
  }
};

// Verifies that a root caller creates a 0:0, mode 0600 replica.
TEST_F(DevPtsCredsTest, RootCreatesRootOwnedReplica) {
  MountedDevPts pts;
  ASSERT_NO_FATAL_FAILURE(MountDevPts(&pts));

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_THAT(setresgid(0, 0, 0), SyscallSucceeds());
    ASSERT_THAT(setresuid(0, 0, 0), SyscallSucceeds());

    struct stat st = {};
    ASSERT_NO_FATAL_FAILURE(StatNewReplica(pts.fd(), &st));
    EXPECT_TRUE(S_ISCHR(st.st_mode));
    EXPECT_EQ(st.st_uid, 0u);
    EXPECT_EQ(st.st_gid, 0u);
    EXPECT_EQ(st.st_mode & 07777u, 0600u);
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

// Verifies that explicit uid= and gid= mount options override task fsuid and
// fsgid, while unset options fall back to fsuid or fsgid.
TEST_F(DevPtsCredsTest, ExplicitUidGidMountOptionsOverrideCreds) {
  constexpr uid_t kFsUid = 2000;
  constexpr gid_t kFsGid = 2001;
  constexpr uid_t kMountUid = 1234;
  constexpr gid_t kMountGid = 5678;
  struct MountCase {
    const char* options;
    uid_t expected_uid;
    gid_t expected_gid;
  };
  constexpr MountCase kCases[] = {
      {
          .options = "newinstance,ptmxmode=0666,uid=1234,gid=5678",
          .expected_uid = kMountUid,
          .expected_gid = kMountGid,
      },
      {
          .options = "newinstance,ptmxmode=0666,uid=1234",
          .expected_uid = kMountUid,
          .expected_gid = kFsGid,
      },
      {
          .options = "newinstance,ptmxmode=0666,gid=5678",
          .expected_uid = kFsUid,
          .expected_gid = kMountGid,
      },
  };

  for (const auto& tc : kCases) {
    SCOPED_TRACE(tc.options);
    MountedDevPts pts;
    ASSERT_NO_FATAL_FAILURE(MountDevPts(&pts, tc.options));

    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([&] {
      ASSERT_THAT(setresgid(0, 0, 0), SyscallSucceeds());
      ASSERT_THAT(setresuid(0, 0, 0), SyscallSucceeds());
      ASSERT_EQ(setfsgid(kFsGid), 0);
      ASSERT_EQ(setfsgid(-1), static_cast<int>(kFsGid));
      ASSERT_EQ(setfsuid(kFsUid), 0);
      ASSERT_EQ(setfsuid(-1), static_cast<int>(kFsUid));

      struct stat st = {};
      ASSERT_NO_FATAL_FAILURE(StatNewReplica(pts.fd(), &st));
      EXPECT_EQ(st.st_uid, tc.expected_uid);
      EXPECT_EQ(st.st_gid, tc.expected_gid);
    });
    ASSERT_TRUE(helper.WaitForChildren());
  }
}

// Verifies that a privileged caller with non-root real IDs and root filesystem
// IDs creates a replica owned by fsuid:fsgid (0:0), not ruid:rgid (1000:1001).
TEST_F(DevPtsCredsTest, ReplicaOwnerUsesFsuidNotRuidWhenPrivileged) {
  MountedDevPts pts;
  ASSERT_NO_FATAL_FAILURE(MountDevPts(&pts));

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_THAT(setresgid(1001, 0, 0), SyscallSucceeds());
    ASSERT_THAT(setresuid(1000, 0, 0), SyscallSucceeds());
    ASSERT_TRUE(test_helper::CheckResGid(1001, 0, 0));
    ASSERT_TRUE(test_helper::CheckResUid(1000, 0, 0));
    ASSERT_EQ(setfsgid(-1), 0);
    ASSERT_EQ(setfsuid(-1), 0);

    struct stat st = {};
    ASSERT_NO_FATAL_FAILURE(StatNewReplica(pts.fd(), &st));
    EXPECT_EQ(st.st_uid, 0u);
    EXPECT_EQ(st.st_gid, 0u);
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

// Verifies that a root caller with non-root fsuid/fsgid creates a replica owned
// by fsuid:fsgid (2000:2001), not 0:0.
TEST_F(DevPtsCredsTest, ReplicaOwnerUsesSetfsuidWhenRoot) {
  MountedDevPts pts;
  ASSERT_NO_FATAL_FAILURE(MountDevPts(&pts));

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_THAT(setresgid(0, 0, 0), SyscallSucceeds());
    ASSERT_THAT(setresuid(0, 0, 0), SyscallSucceeds());
    ASSERT_EQ(setfsgid(2001), 0);
    ASSERT_EQ(setfsgid(-1), 2001);
    ASSERT_EQ(setfsuid(2000), 0);
    ASSERT_EQ(setfsuid(-1), 2000);

    struct stat st = {};
    ASSERT_NO_FATAL_FAILURE(StatNewReplica(pts.fd(), &st));
    EXPECT_EQ(st.st_uid, 2000u);
    EXPECT_EQ(st.st_gid, 2001u);
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

// Verifies that chmod and chown on a devpts replica persist across repeated
// lookups while the main file descriptor stays open.
TEST_F(DevPtsCredsTest, ReplicaChmodAndChownPersistAcrossLookups) {
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_CHOWN}));
  MountedDevPts pts;
  ASSERT_NO_FATAL_FAILURE(MountDevPts(&pts));

  fbl::unique_fd main_fd;
  std::string replica_name;
  struct stat st = {};
  ASSERT_NO_FATAL_FAILURE(OpenMainAndStatReplica(pts.fd(), &main_fd, &replica_name, &st));

  ASSERT_THAT(fchmodat(pts.fd(), replica_name.c_str(), 0620, 0), SyscallSucceeds());
  ASSERT_THAT(fchownat(pts.fd(), replica_name.c_str(), 1000, 2001, 0), SyscallSucceeds());

  struct stat updated = {};
  ASSERT_THAT(fstatat(pts.fd(), replica_name.c_str(), &updated, 0), SyscallSucceeds());
  EXPECT_EQ(updated.st_uid, 1000u);
  EXPECT_EQ(updated.st_gid, 2001u);
  EXPECT_EQ(updated.st_mode & 07777u, 0620u);

  const std::string replica_path = pts.path() + "/" + replica_name;
  struct stat updated_by_path = {};
  ASSERT_THAT(stat(replica_path.c_str(), &updated_by_path), SyscallSucceeds());
  EXPECT_EQ(updated_by_path.st_uid, 1000u);
  EXPECT_EQ(updated_by_path.st_gid, 2001u);
  EXPECT_EQ(updated_by_path.st_mode & 07777u, 0620u);
}

// Verifies that chmod and chown on devpts's ptmx node persist across repeated
// lookups without keeping an open file descriptor to ptmx.
TEST_F(DevPtsCredsTest, PtmxChmodAndChownPersistAcrossLookups) {
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_CHOWN}));
  MountedDevPts pts;
  ASSERT_NO_FATAL_FAILURE(MountDevPts(&pts));

  ASSERT_THAT(fchmodat(pts.fd(), "ptmx", 0620, 0), SyscallSucceeds());
  ASSERT_THAT(fchownat(pts.fd(), "ptmx", 1000, 2001, 0), SyscallSucceeds());

  struct stat st = {};
  ASSERT_THAT(fstatat(pts.fd(), "ptmx", &st, 0), SyscallSucceeds());
  EXPECT_EQ(st.st_mode & 07777u, 0620u);
  EXPECT_EQ(st.st_uid, 1000u);
  EXPECT_EQ(st.st_gid, 2001u);

  const std::string ptmx_path = pts.path() + "/ptmx";
  struct stat st_reopened = {};
  ASSERT_THAT(stat(ptmx_path.c_str(), &st_reopened), SyscallSucceeds());
  EXPECT_EQ(st_reopened.st_mode & 07777u, 0620u);
  EXPECT_EQ(st_reopened.st_uid, 1000u);
  EXPECT_EQ(st_reopened.st_gid, 2001u);
}

// Verifies that mounting a second devpts instance without `newinstance` stays
// isolated: it allocates PTY index 0 independently with default metadata, does
// not expose an existing replica with reset metadata, and closing its PTY
// leaves the primary mount's replica intact.
TEST_F(DevPtsCredsTest, SecondaryMountDoesNotResetReplicaPermissions) {
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_CHOWN}));
  MountedDevPts pts1;
  ASSERT_NO_FATAL_FAILURE(MountDevPts(&pts1, "ptmxmode=0666"));
  MountedDevPts pts2;
  ASSERT_NO_FATAL_FAILURE(MountDevPts(&pts2, "ptmxmode=0666"));

  fbl::unique_fd main_fd;
  std::string replica_name;
  struct stat st = {};
  ASSERT_NO_FATAL_FAILURE(OpenMainAndStatReplica(pts1.fd(), &main_fd, &replica_name, &st));
  ASSERT_EQ(replica_name, "0");

  ASSERT_THAT(fchmodat(pts1.fd(), replica_name.c_str(), 0640, 0), SyscallSucceeds());
  ASSERT_THAT(fchownat(pts1.fd(), replica_name.c_str(), 1000, 2001, 0), SyscallSucceeds());

  struct stat secondary_st = {};
  EXPECT_THAT(fstatat(pts2.fd(), replica_name.c_str(), &secondary_st, 0),
              SyscallFailsWithErrno(ENOENT));

  {
    fbl::unique_fd secondary_main_fd;
    std::string secondary_name;
    struct stat secondary_new_st = {};
    ASSERT_NO_FATAL_FAILURE(
        OpenMainAndStatReplica(pts2.fd(), &secondary_main_fd, &secondary_name, &secondary_new_st));
    EXPECT_EQ(secondary_name, "0");
    EXPECT_TRUE(S_ISCHR(secondary_new_st.st_mode));
    EXPECT_EQ(secondary_new_st.st_mode & 07777u, st.st_mode & 07777u);
    EXPECT_EQ(secondary_new_st.st_uid, st.st_uid);
    EXPECT_EQ(secondary_new_st.st_gid, st.st_gid);
  }
  EXPECT_THAT(fstatat(pts2.fd(), replica_name.c_str(), &secondary_st, 0),
              SyscallFailsWithErrno(ENOENT));

  struct stat primary_st = {};
  ASSERT_THAT(fstatat(pts1.fd(), replica_name.c_str(), &primary_st, 0), SyscallSucceeds());
  EXPECT_EQ(primary_st.st_mode & 07777u, 0640u);
  EXPECT_EQ(primary_st.st_uid, 1000u);
  EXPECT_EQ(primary_st.st_gid, 2001u);
}

// Verifies canonical PTY I/O works and that a stale canonical O_PATH handle
// cannot reopen a reused PTY index via /proc/self/fd/<fd>.
TEST_F(DevPtsCredsTest, CanonicalPtyIoAndStaleOPathReopenRejected) {
  MountedDevPts pts;
  ASSERT_NO_FATAL_FAILURE(MountDevPts(&pts));

  fbl::unique_fd main_fd;
  int pty_id = -1;
  ASSERT_NO_FATAL_FAILURE(OpenMainAndUnlock(pts.fd(), &main_fd, &pty_id));
  ASSERT_EQ(pty_id, 0);

  fbl::unique_fd replica_fd(openat(pts.fd(), "0", O_RDWR | O_NOCTTY));
  ASSERT_THAT(replica_fd.get(), SyscallSucceeds());

  struct termios tio = {};
  ASSERT_THAT(tcgetattr(replica_fd.get(), &tio), SyscallSucceeds());
  cfmakeraw(&tio);
  ASSERT_THAT(tcsetattr(replica_fd.get(), TCSANOW, &tio), SyscallSucceeds());

  constexpr char kMainToReplica[] = "ping";
  ASSERT_THAT(write(main_fd.get(), kMainToReplica, sizeof(kMainToReplica) - 1),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(kMainToReplica) - 1)));
  char replica_buf[sizeof(kMainToReplica) - 1] = {};
  ASSERT_NO_FATAL_FAILURE(ReadExact(replica_fd.get(), replica_buf, sizeof(replica_buf)));
  EXPECT_EQ(memcmp(replica_buf, kMainToReplica, sizeof(replica_buf)), 0);

  constexpr char kReplicaToMain[] = "pong";
  ASSERT_THAT(write(replica_fd.get(), kReplicaToMain, sizeof(kReplicaToMain) - 1),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(kReplicaToMain) - 1)));
  char main_buf[sizeof(kReplicaToMain) - 1] = {};
  ASSERT_NO_FATAL_FAILURE(ReadExact(main_fd.get(), main_buf, sizeof(main_buf)));
  EXPECT_EQ(memcmp(main_buf, kReplicaToMain, sizeof(main_buf)), 0);

  fbl::unique_fd stale_opath(openat(pts.fd(), "0", O_PATH | O_NOCTTY));
  ASSERT_THAT(stale_opath.get(), SyscallSucceeds());
  const std::string reopen_path = "/proc/self/fd/" + std::to_string(stale_opath.get());
  {
    fbl::unique_fd live_reopen(open(reopen_path.c_str(), O_RDWR | O_NOCTTY));
    ASSERT_THAT(live_reopen.get(), SyscallSucceeds());
  }

  replica_fd.reset();
  main_fd.reset();

  fbl::unique_fd reused_main_fd;
  int reused_pty_id = -1;
  ASSERT_NO_FATAL_FAILURE(OpenMainAndUnlock(pts.fd(), &reused_main_fd, &reused_pty_id));
  ASSERT_EQ(reused_pty_id, 0);

  fbl::unique_fd stale_reopen(open(reopen_path.c_str(), O_RDWR | O_NOCTTY));
  EXPECT_THAT(stale_reopen.get(), SyscallFailsWithErrno(EIO));

  fbl::unique_fd fresh_replica_fd(openat(pts.fd(), "0", O_RDWR | O_NOCTTY));
  EXPECT_THAT(fresh_replica_fd.get(), SyscallSucceeds());
}

// Verifies that non-canonical PTY replica names return ENOENT for stat/fstatat
// and openat (both O_PATH and O_RDWR) while live and after close and reuse.
TEST_F(DevPtsCredsTest, NonCanonicalReplicaAliasesReturnEnoent) {
  MountedDevPts pts;
  ASSERT_NO_FATAL_FAILURE(MountDevPts(&pts));

  auto expect_enoent = [&](const char* name) {
    SCOPED_TRACE(name);
    struct stat st = {};
    EXPECT_THAT(fstatat(pts.fd(), name, &st, 0), SyscallFailsWithErrno(ENOENT));

    std::string full_path = pts.path() + "/" + name;
    EXPECT_THAT(stat(full_path.c_str(), &st), SyscallFailsWithErrno(ENOENT));

    fbl::unique_fd opath_fd(openat(pts.fd(), name, O_PATH | O_NOCTTY));
    EXPECT_THAT(opath_fd.get(), SyscallFailsWithErrno(ENOENT));

    fbl::unique_fd rdwr_fd(openat(pts.fd(), name, O_RDWR | O_NOCTTY));
    EXPECT_THAT(rdwr_fd.get(), SyscallFailsWithErrno(ENOENT));
  };

  auto assert_aliases_enoent = [&] {
    constexpr const char* kAliases[] = {"00", "000", "+0", "-0", " 0"};
    for (const char* alias : kAliases) {
      expect_enoent(alias);
    }
  };

  auto assert_canonical_live = [&] {
    struct stat st = {};
    ASSERT_THAT(fstatat(pts.fd(), "0", &st, 0), SyscallSucceeds());
    EXPECT_TRUE(S_ISCHR(st.st_mode));

    std::string full_path = pts.path() + "/0";
    ASSERT_THAT(stat(full_path.c_str(), &st), SyscallSucceeds());

    fbl::unique_fd opath_fd(openat(pts.fd(), "0", O_PATH | O_NOCTTY));
    ASSERT_THAT(opath_fd.get(), SyscallSucceeds());

    fbl::unique_fd rdwr_fd(openat(pts.fd(), "0", O_RDWR | O_NOCTTY));
    ASSERT_THAT(rdwr_fd.get(), SyscallSucceeds());
  };

  fbl::unique_fd main_fd;
  int pty_id = -1;
  ASSERT_NO_FATAL_FAILURE(OpenMainAndUnlock(pts.fd(), &main_fd, &pty_id));
  ASSERT_EQ(pty_id, 0);

  ASSERT_NO_FATAL_FAILURE(assert_canonical_live());
  assert_aliases_enoent();

  main_fd.reset();

  expect_enoent("0");
  assert_aliases_enoent();

  fbl::unique_fd reused_main_fd;
  int reused_pty_id = -1;
  ASSERT_NO_FATAL_FAILURE(OpenMainAndUnlock(pts.fd(), &reused_main_fd, &reused_pty_id));
  ASSERT_EQ(reused_pty_id, 0);

  ASSERT_NO_FATAL_FAILURE(assert_canonical_live());
  assert_aliases_enoent();
}

// Verifies that an unprivileged user cannot open a non-canonical O_PATH alias
// or reuse an O_PATH handle to hijack another UID's reused 0600 PTY 0.
TEST_F(DevPtsCredsTest, UnprivilegedCrossUidOPathHijackPrevented) {
  constexpr uid_t kAttackerUid = 10001;
  constexpr gid_t kAttackerGid = 10001;
  constexpr uid_t kVictimUid = 10002;
  constexpr gid_t kVictimGid = 10002;
  constexpr auto kSyncTimeout = std::chrono::seconds(10);

  MountedDevPts pts;
  ASSERT_NO_FATAL_FAILURE(MountDevPts(&pts, "newinstance,ptmxmode=0666,mode=0600"));

  test_helper::ForkHelper helper;
  test_helper::Rendezvous attacker_closed = test_helper::MakeRendezvous();
  test_helper::Rendezvous victim_ready = test_helper::MakeRendezvous();
  test_helper::Rendezvous attacker_done = test_helper::MakeRendezvous();

  helper.RunInForkedProcess([&] {
    attacker_closed.holder = {};
    victim_ready.poker = {};
    attacker_done.holder = {};

    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(kAttackerUid, kAttackerGid));
    ASSERT_THAT(prctl(PR_SET_DUMPABLE, 1, 0, 0, 0), SyscallSucceeds());

    fbl::unique_fd main_fd;
    int pty_id = -1;
    ASSERT_NO_FATAL_FAILURE(OpenMainAndUnlock(pts.fd(), &main_fd, &pty_id));
    ASSERT_EQ(pty_id, 0);

    fbl::unique_fd alias_opath(openat(pts.fd(), "00", O_PATH | O_NOCTTY));
    EXPECT_THAT(alias_opath.get(), SyscallFailsWithErrno(ENOENT));

    fbl::unique_fd canonical_opath(openat(pts.fd(), "0", O_PATH | O_NOCTTY));
    ASSERT_THAT(canonical_opath.get(), SyscallSucceeds());
    const std::string reopen_path = "/proc/self/fd/" + std::to_string(canonical_opath.get());
    {
      fbl::unique_fd own_reopen(open(reopen_path.c_str(), O_RDWR | O_NOCTTY));
      ASSERT_THAT(own_reopen.get(), SyscallSucceeds());
    }

    main_fd.reset();
    attacker_closed.poker.poke();

    ASSERT_TRUE(victim_ready.holder.hold(kSyncTimeout));

    fbl::unique_fd reused_alias_opath(openat(pts.fd(), "00", O_PATH | O_NOCTTY));
    EXPECT_THAT(reused_alias_opath.get(), SyscallFailsWithErrno(ENOENT));

    fbl::unique_fd reused_alias_rdwr(openat(pts.fd(), "00", O_RDWR | O_NOCTTY));
    EXPECT_THAT(reused_alias_rdwr.get(), SyscallFailsWithErrno(ENOENT));

    fbl::unique_fd victim_canonical_rdwr(openat(pts.fd(), "0", O_RDWR | O_NOCTTY));
    EXPECT_THAT(victim_canonical_rdwr.get(), SyscallFailsWithErrno(EACCES));

    fbl::unique_fd hijack_reopen(open(reopen_path.c_str(), O_RDWR | O_NOCTTY));
    EXPECT_THAT(hijack_reopen.get(), SyscallFailsWithErrno(EIO));

    attacker_done.poker.poke();
  });

  attacker_closed.poker = {};
  attacker_done.poker = {};

  ASSERT_TRUE(attacker_closed.holder.hold(kSyncTimeout));

  helper.RunInForkedProcess([&] {
    victim_ready.holder = {};

    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(kVictimUid, kVictimGid));

    fbl::unique_fd main_fd;
    int pty_id = -1;
    ASSERT_NO_FATAL_FAILURE(OpenMainAndUnlock(pts.fd(), &main_fd, &pty_id));
    ASSERT_EQ(pty_id, 0);

    struct stat st = {};
    ASSERT_THAT(fstatat(pts.fd(), "0", &st, 0), SyscallSucceeds());
    EXPECT_EQ(st.st_uid, kVictimUid);
    EXPECT_EQ(st.st_gid, kVictimGid);
    EXPECT_EQ(st.st_mode & 07777u, 0600u);

    victim_ready.poker.poke();
    ASSERT_TRUE(attacker_done.holder.hold(kSyncTimeout));

    fbl::unique_fd victim_replica(openat(pts.fd(), "0", O_RDWR | O_NOCTTY));
    EXPECT_THAT(victim_replica.get(), SyscallSucceeds());
  });

  victim_ready.poker = {};
  victim_ready.holder = {};
  attacker_done.holder = {};

  ASSERT_TRUE(helper.WaitForChildren());
}

// Verifies that chmod(0000) on canonical "0" blocks canonical open with EACCES
// and cannot be bypassed via non-canonical aliases such as "+0".
TEST_F(DevPtsCredsTest, LiveChmodZeroNotBypassedByNonCanonicalAlias) {
  constexpr uid_t kOwnerUid = 10001;
  constexpr gid_t kOwnerGid = 10001;

  MountedDevPts pts;
  ASSERT_NO_FATAL_FAILURE(MountDevPts(&pts, "newinstance,ptmxmode=0666,mode=0600"));

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(kOwnerUid, kOwnerGid));

    fbl::unique_fd main_fd;
    int pty_id = -1;
    ASSERT_NO_FATAL_FAILURE(OpenMainAndUnlock(pts.fd(), &main_fd, &pty_id));
    ASSERT_EQ(pty_id, 0);

    {
      fbl::unique_fd initial_replica(openat(pts.fd(), "0", O_RDWR | O_NOCTTY));
      ASSERT_THAT(initial_replica.get(), SyscallSucceeds());
    }

    ASSERT_THAT(fchmodat(pts.fd(), "0", 0000, 0), SyscallSucceeds());
    struct stat st = {};
    ASSERT_THAT(fstatat(pts.fd(), "0", &st, 0), SyscallSucceeds());
    EXPECT_EQ(st.st_mode & 07777u, 0000u);

    fbl::unique_fd canonical_denied(openat(pts.fd(), "0", O_RDWR | O_NOCTTY));
    EXPECT_THAT(canonical_denied.get(), SyscallFailsWithErrno(EACCES));

    constexpr const char* kAliases[] = {"+0", "00", "000", "-0", " 0"};
    for (const char* alias : kAliases) {
      SCOPED_TRACE(alias);
      fbl::unique_fd alias_open(openat(pts.fd(), alias, O_RDWR | O_NOCTTY));
      EXPECT_THAT(alias_open.get(), SyscallFailsWithErrno(ENOENT));
    }

    ASSERT_THAT(fchmodat(pts.fd(), "0", 0600, 0), SyscallSucceeds());
    fbl::unique_fd restored_replica(openat(pts.fd(), "0", O_RDWR | O_NOCTTY));
    EXPECT_THAT(restored_replica.get(), SyscallSucceeds());
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

// Verifies that after unlocking the PTY, calling TIOCSCTTY on the main fd, and
// opening /dev/tty (which opens the replica side), modifying replica metadata
// persists while the main fd is open, closing the main fd removes the replica
// entry (ENOENT) and hangs up /dev/tty, and reusing the PTY index starts with
// fresh default metadata.
TEST_F(DevPtsCredsTest, ReplicaMetadataAndCleanupWithDevTtyOpen) {
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_CHOWN}));
  if (!test_helper::IsStarnix() && access("/dev/tty", F_OK) == -1) {
    GTEST_SKIP() << "/dev/tty not available, skipping...";
  }

  MountedDevPts pts;
  ASSERT_NO_FATAL_FAILURE(MountDevPts(&pts));

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_THAT(setresgid(0, 0, 0), SyscallSucceeds());
    ASSERT_THAT(setresuid(0, 0, 0), SyscallSucceeds());
    test_helper::ScopedSigAction ignore_sighup(SIGHUP, SIG_IGN);
    ASSERT_THAT(setsid(), SyscallSucceeds());

    fbl::unique_fd main_fd;
    std::string replica_name;
    struct stat initial_st = {};
    ASSERT_NO_FATAL_FAILURE(OpenMainAndStatReplica(pts.fd(), &main_fd, &replica_name, &initial_st));

    int unlock = 0;
    ASSERT_THAT(ioctl(main_fd.get(), TIOCSPTLCK, &unlock), SyscallSucceeds());
    ASSERT_THAT(ioctl(main_fd.get(), TIOCSCTTY, 0), SyscallSucceeds());
    fbl::unique_fd tty_fd(open("/dev/tty", O_RDWR));
    ASSERT_THAT(tty_fd.get(), SyscallSucceeds());
    unsigned int ptn = 0;
    EXPECT_THAT(ioctl(tty_fd.get(), TIOCGPTN, &ptn), SyscallFailsWithErrno(ENOTTY));

    ASSERT_THAT(fchmodat(pts.fd(), replica_name.c_str(), 0640, 0), SyscallSucceeds());
    ASSERT_THAT(fchownat(pts.fd(), replica_name.c_str(), 1000, 2001, 0), SyscallSucceeds());

    struct stat updated_st = {};
    ASSERT_THAT(fstatat(pts.fd(), replica_name.c_str(), &updated_st, 0), SyscallSucceeds());
    EXPECT_EQ(updated_st.st_mode & 07777u, 0640u);
    EXPECT_EQ(updated_st.st_uid, 1000u);
    EXPECT_EQ(updated_st.st_gid, 2001u);

    // Close the main fd while /dev/tty remains open. Because /dev/tty opens
    // the replica side, closing the main fd removes the replica entry, hangs up
    // /dev/tty, and disassociates the controlling terminal.
    main_fd.reset();
    struct stat after_main_close = {};
    EXPECT_THAT(fstatat(pts.fd(), replica_name.c_str(), &after_main_close, 0),
                SyscallFailsWithErrno(ENOENT));
    struct pollfd pfd = {.fd = tty_fd.get(), .events = POLLIN | POLLOUT};
    ASSERT_EQ(SAFE_SYSCALL(poll(&pfd, 1, 0)), 1);
    EXPECT_NE(static_cast<unsigned int>(pfd.revents) & static_cast<unsigned int>(POLLHUP), 0u);
    pid_t pgid = 0;
    EXPECT_THAT(ioctl(tty_fd.get(), TIOCGPGRP, &pgid), SyscallFailsWithErrno(EIO));
    EXPECT_THAT(open("/dev/tty", O_RDWR), SyscallFailsWithErrno(ENXIO));

    // Close /dev/tty; replica entry remains absent.
    tty_fd.reset();
    struct stat after_tty_close = {};
    EXPECT_THAT(fstatat(pts.fd(), replica_name.c_str(), &after_tty_close, 0),
                SyscallFailsWithErrno(ENOENT));

    // Reallocate on the same mount and confirm reused index gets fresh metadata.
    struct stat reused_st = {};
    std::string reused_name;
    fbl::unique_fd reused_main_fd;
    ASSERT_NO_FATAL_FAILURE(
        OpenMainAndStatReplica(pts.fd(), &reused_main_fd, &reused_name, &reused_st));
    EXPECT_EQ(reused_name, replica_name);
    EXPECT_EQ(reused_st.st_mode & 07777u, 0600u);
    EXPECT_EQ(reused_st.st_uid, 0u);
    EXPECT_EQ(reused_st.st_gid, 0u);
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

// Verifies that directory enumeration on a devpts mount lists ptmx immediately
// after mount, includes new replicas while their main fd is open, and drops
// closed replicas once the main fd closes.
TEST_F(DevPtsCredsTest, ReaddirListsPtmxAndLiveReplicas) {
  MountedDevPts pts;
  ASSERT_NO_FATAL_FAILURE(MountDevPts(&pts));

  auto list_entries = [&] {
    std::unique_ptr<DIR, decltype(&closedir)> dir(opendir(pts.path().c_str()), &closedir);
    EXPECT_NE(dir, nullptr);
    std::set<std::string> entries;
    if (!dir) {
      return entries;
    }
    errno = 0;
    while (struct dirent* entry = readdir(dir.get())) {
      entries.emplace(entry->d_name);
    }
    EXPECT_EQ(errno, 0);
    return entries;
  };

  EXPECT_EQ(list_entries(), (std::set<std::string>{".", "..", "ptmx"}));

  {
    fbl::unique_fd main_fd;
    std::string replica_name;
    struct stat st = {};
    ASSERT_NO_FATAL_FAILURE(OpenMainAndStatReplica(pts.fd(), &main_fd, &replica_name, &st));
    ASSERT_EQ(replica_name, "0");
    EXPECT_EQ(list_entries(), (std::set<std::string>{".", "..", "ptmx", "0"}));
  }

  EXPECT_EQ(list_entries(), (std::set<std::string>{".", "..", "ptmx"}));
}

TEST_F(Pty, SessionLeaderExitSendsSighup) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    test_helper::Rendezvous ready = test_helper::MakeRendezvous();

    SAFE_SYSCALL(setsid());
    int main_terminal = OpenMainTerminal();
    int replica_terminal = SAFE_SYSCALL(open(ptsname(main_terminal), O_RDWR));

    // Ignore SIGTTOU so the child inherits it ignored and doesn't stop on tcsetpgrp.
    IgnoreSignal(SIGTTOU);

    // Block SIGHUP in the session leader so the child inherits the mask.
    sigset_t mask;
    sigemptyset(&mask);
    sigaddset(&mask, SIGHUP);
    SAFE_SYSCALL(sigprocmask(SIG_BLOCK, &mask, nullptr));

    pid_t child_pid = SAFE_SYSCALL(fork());
    if (child_pid == 0) {
      ready.holder = {};

      SAFE_SYSCALL(setpgid(0, 0));
      SAFE_SYSCALL(tcsetpgrp(replica_terminal, getpid()));

      RecordSignal(SIGHUP);
      ready.poker.poke();

      sigset_t wait_mask;
      sigemptyset(&wait_mask);
      sigsuspend(&wait_mask);
      EXPECT_EQ(g_received_signal[SIGHUP], 1);
      fflush(nullptr);
      _exit(testing::Test::HasFailure());
    }

    ready.poker = {};

    ready.holder.hold();
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_F(Pty, SessionLeaderAndChildExitConcurrently) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    test_helper::Rendezvous ready = test_helper::MakeRendezvous();
    test_helper::Rendezvous finished = test_helper::MakeRendezvous();

    SAFE_SYSCALL(setsid());
    int main_terminal = OpenMainTerminal();
    int replica_terminal = SAFE_SYSCALL(open(ptsname(main_terminal), O_RDWR));

    // Ignore SIGTTOU so the child inherits it ignored and doesn't stop on tcsetpgrp.
    IgnoreSignal(SIGTTOU);

    pid_t child_pid = SAFE_SYSCALL(fork());
    if (child_pid == 0) {
      ready.holder = {};
      finished.poker = {};

      SAFE_SYSCALL(setpgid(0, 0));
      SAFE_SYSCALL(tcsetpgrp(replica_terminal, getpid()));

      IgnoreSignal(SIGHUP);
      ready.poker.poke();

      finished.holder.hold();
      fflush(nullptr);
      _exit(testing::Test::HasFailure());
    }

    ready.poker = {};
    finished.holder = {};

    ready.holder.hold();
    finished.poker.poke();
  });

  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_F(Pty, PacketMode) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    int main_fd = OpenMainTerminal();
    int replica_fd = SAFE_SYSCALL(open(ptsname(main_fd), O_RDWR | O_NOCTTY));

    // ioctl(replica, TIOCPKT) should fail with ENOTTY
    int on = 1;
    ASSERT_EQ(ioctl(replica_fd, TIOCPKT, &on), -1);
    EXPECT_EQ(errno, ENOTTY);

    // ioctl(main, TIOCPKT) should succeed
    ASSERT_EQ(ioctl(main_fd, TIOCPKT, &on), 0);

    // Write to replica, read from main (packet mode)
    const char* msg = "hello";
    ASSERT_EQ(write(replica_fd, msg, 5), 5);

    // Read 1 byte from main. It should be the control byte (0 for data).
    char c = -1;
    ASSERT_EQ(read(main_fd, &c, 1), 1);
    EXPECT_EQ(c, 0);  // TIOCPKT_DATA

    // Read again. Since we didn't consume any data, it should still have "hello", and 0 should be
    // prepended again.
    char buf[10];
    memset(buf, 0, sizeof(buf));
    ASSERT_EQ(read(main_fd, buf, sizeof(buf)), 6);  // 1 control byte + 5 data bytes
    EXPECT_EQ(buf[0], 0);
    EXPECT_STREQ(buf + 1, "hello");

    // Write again, read with enough space
    ASSERT_EQ(write(replica_fd, "world", 5), 5);
    memset(buf, 0, sizeof(buf));
    ASSERT_EQ(read(main_fd, buf, sizeof(buf)), 6);
    EXPECT_EQ(buf[0], 0);
    EXPECT_STREQ(buf + 1, "world");

    // Disable packet mode, write, read
    int off = 0;
    ASSERT_EQ(ioctl(main_fd, TIOCPKT, &off), 0);
    ASSERT_EQ(write(replica_fd, "test", 4), 4);

    memset(buf, 0, sizeof(buf));
    // Without packet mode, we should not get any control bytes.
    ASSERT_EQ(read(main_fd, buf, sizeof(buf)), 4);
    EXPECT_STREQ(buf, "test");

    close(replica_fd);
    close(main_fd);
  });
}

TEST_F(Pty, PacketModeEvents) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    // Open in non-blocking mode so we can easily check for no-event case.
    int master_fd = OpenMainTerminal(O_NONBLOCK);
    int replica_fd = SAFE_SYSCALL(open(ptsname(master_fd), O_RDWR | O_NOCTTY | O_NONBLOCK));

    int on = 1;
    ASSERT_EQ(ioctl(master_fd, TIOCPKT, &on), 0);

    // Verify no immediate event.
    char c = -1;
    ASSERT_EQ(read(master_fd, &c, 1), -1);
    EXPECT_EQ(errno, EAGAIN);

    // Ensure IXON is enabled initially to force a state change when we disable it.
    struct termios t;
    ASSERT_EQ(tcgetattr(replica_fd, &t), 0);
    t.c_iflag |= IXON;
    ASSERT_EQ(tcsetattr(replica_fd, TCSANOW, &t), 0);

    // Consume any pending events (like TIOCPKT_DOSTOP).
    while (read(master_fd, &c, 1) == 1) {
    }

    // Disable IXON.
    ASSERT_EQ(tcgetattr(replica_fd, &t), 0);
    t.c_iflag &= ~IXON;
    ASSERT_EQ(tcsetattr(replica_fd, TCSANOW, &t), 0);

    struct pollfd fds = {master_fd, POLLPRI | POLLIN, 0};
    ASSERT_EQ(poll(&fds, 1, 1000), 1);
    EXPECT_TRUE(fds.revents & (POLLPRI | POLLIN));

    ASSERT_EQ(read(master_fd, &c, 1), 1);
    EXPECT_EQ(c, TIOCPKT_NOSTOP);

    close(replica_fd);
    close(master_fd);
  });
}

TEST_F(Pty, IoctlTIOCGPTPEER) {
  int main_terminal = OpenMainTerminal();

  // Test basic functionality.
  int replica_terminal = ioctl(main_terminal, TIOCGPTPEER, O_RDWR | O_NOCTTY);
  ASSERT_GE(replica_terminal, 0);

  // Verify we can communicate.
  ASSERT_EQ(write(main_terminal, "hello\n", 6), 6);
  char buf[10];
  ASSERT_EQ(read(replica_terminal, buf, sizeof(buf)), 6);
  EXPECT_EQ(strncmp(buf, "hello\n", 6), 0);

  close(replica_terminal);

  // Test O_CLOEXEC.
  replica_terminal = ioctl(main_terminal, TIOCGPTPEER, O_RDWR | O_CLOEXEC | O_NOCTTY);
  ASSERT_GE(replica_terminal, 0);
  int fd_flags = fcntl(replica_terminal, F_GETFD);
  ASSERT_GE(fd_flags, 0);
  EXPECT_TRUE(fd_flags & FD_CLOEXEC);
  close(replica_terminal);

  // Test O_NONBLOCK.
  replica_terminal = ioctl(main_terminal, TIOCGPTPEER, O_RDWR | O_NONBLOCK | O_NOCTTY);
  ASSERT_GE(replica_terminal, 0);
  int file_flags = fcntl(replica_terminal, F_GETFL);
  ASSERT_GE(file_flags, 0);
  EXPECT_TRUE(file_flags & O_NONBLOCK);

  // Verify it is indeed non-blocking.
  ASSERT_EQ(read(replica_terminal, buf, sizeof(buf)), -1);
  EXPECT_EQ(errno, EAGAIN);

  close(replica_terminal);
  close(main_terminal);
}

// Check that if we flush, we don't drop data that has already been delivered.
TEST_F(Pty, TcoFlushPreservesProcessedInput) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    SAFE_SYSCALL(setsid());
    int main_terminal = OpenMainTerminal(O_NONBLOCK);
    int replica_terminal =
        SAFE_SYSCALL(open(ptsname(main_terminal), O_RDWR | O_NONBLOCK | O_NOCTTY));

    // Disable canonical mode and echo
    struct termios t = {};
    ASSERT_EQ(0, SAFE_SYSCALL(tcgetattr(replica_terminal, &t)));
    t.c_lflag &= ~(ICANON | ECHO);
    t.c_cc[VMIN] = 1;
    t.c_cc[VTIME] = 0;
    ASSERT_EQ(0, SAFE_SYSCALL(tcsetattr(replica_terminal, TCSANOW, &t)));

    // Write data to replica
    const char* data = "world";
    ASSERT_EQ(5, SAFE_SYSCALL(write(replica_terminal, data, 5)));

    // Wait for the data to be processed and put into the main terminal's read queue.
    int bytes_avail = 0;
    while (bytes_avail < 5) {
      SleepNs(10e6);  // 10 ms
      ASSERT_EQ(0, SAFE_SYSCALL(ioctl(main_terminal, FIONREAD, &bytes_avail)));
    }

    // Call TCOFLUSH on replica
    ASSERT_EQ(0, SAFE_SYSCALL(ioctl(replica_terminal, TCFLSH, TCOFLUSH)));

    // Verify FIONREAD still shows 5 bytes
    ASSERT_EQ(0, SAFE_SYSCALL(ioctl(main_terminal, FIONREAD, &bytes_avail)));
    ASSERT_EQ(5, bytes_avail);

    // Verify reading 5 bytes from main_terminal succeeds and returns the data
    char buf[10] = {};
    ASSERT_EQ(5, SAFE_SYSCALL(read(main_terminal, buf, 5)));
    ASSERT_STREQ("world", buf);

    close(replica_terminal);
    close(main_terminal);
  });
}

TEST_F(Pty, FlushPollEvents) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    SAFE_SYSCALL(setsid());
    int main_terminal = OpenMainTerminal(O_NONBLOCK);
    int replica_terminal =
        SAFE_SYSCALL(open(ptsname(main_terminal), O_RDWR | O_NONBLOCK | O_NOCTTY));

    // Disable canonical mode and echo
    struct termios t = {};
    ASSERT_EQ(0, SAFE_SYSCALL(tcgetattr(replica_terminal, &t)));
    t.c_lflag &= ~(ICANON | ECHO);
    t.c_cc[VMIN] = 1;
    t.c_cc[VTIME] = 0;
    ASSERT_EQ(0, SAFE_SYSCALL(tcsetattr(replica_terminal, TCSANOW, &t)));

    // Verify initial poll events: both terminals should be writable (POLLOUT)
    // and neither should have POLLIN or POLLHUP.
    struct pollfd pfd_main = {main_terminal, POLLIN | POLLOUT | POLLHUP | POLLERR, 0};
    struct pollfd pfd_replica = {replica_terminal, POLLIN | POLLOUT | POLLHUP | POLLERR, 0};

    ASSERT_EQ(1, SAFE_SYSCALL(poll(&pfd_main, 1, 0)));
    EXPECT_TRUE(pfd_main.revents & POLLOUT);
    EXPECT_FALSE(pfd_main.revents & POLLIN);
    EXPECT_FALSE(pfd_main.revents & POLLHUP);
    EXPECT_FALSE(pfd_main.revents & POLLERR);

    ASSERT_EQ(1, SAFE_SYSCALL(poll(&pfd_replica, 1, 0)));
    EXPECT_TRUE(pfd_replica.revents & POLLOUT);
    EXPECT_FALSE(pfd_replica.revents & POLLIN);
    EXPECT_FALSE(pfd_replica.revents & POLLHUP);
    EXPECT_FALSE(pfd_replica.revents & POLLERR);

    // Replica writes data to main
    const char* data = "hello";
    ASSERT_EQ(5, SAFE_SYSCALL(write(replica_terminal, data, 5)));

    // Wait for the data to be processed and put into main's read queue
    int bytes_avail = 0;
    while (bytes_avail < 5) {
      SleepNs(10e6);  // 10 ms
      ASSERT_EQ(0, SAFE_SYSCALL(ioctl(main_terminal, FIONREAD, &bytes_avail)));
    }

    // Check poll on main: should now be POLLIN | POLLOUT
    ASSERT_EQ(1, SAFE_SYSCALL(poll(&pfd_main, 1, 0)));
    EXPECT_TRUE(pfd_main.revents & POLLIN);
    EXPECT_TRUE(pfd_main.revents & POLLOUT);
    EXPECT_FALSE(pfd_main.revents & POLLHUP);
    EXPECT_FALSE(pfd_main.revents & POLLERR);

    // Now call TCIFLUSH on main to discard the unread bytes
    ASSERT_EQ(0, SAFE_SYSCALL(ioctl(main_terminal, TCFLSH, TCIFLUSH)));

    // Check FIONREAD on main: should be 0
    bytes_avail = 0;
    ASSERT_EQ(0, SAFE_SYSCALL(ioctl(main_terminal, FIONREAD, &bytes_avail)));
    EXPECT_EQ(0, bytes_avail);

    // Check poll on main after TCIFLUSH. We should no longer see POLLIN.
    ASSERT_EQ(1, SAFE_SYSCALL(poll(&pfd_main, 1, 0)));
    EXPECT_FALSE(pfd_main.revents & POLLIN);
    EXPECT_TRUE(pfd_main.revents & POLLOUT);
    EXPECT_FALSE(pfd_main.revents & POLLHUP);
    EXPECT_FALSE(pfd_main.revents & POLLERR);

    // Verify replica poll after TCOFLUSH: still writable (POLLOUT) and no POLLHUP/POLLIN
    ASSERT_EQ(0, SAFE_SYSCALL(ioctl(replica_terminal, TCFLSH, TCOFLUSH)));
    ASSERT_EQ(1, SAFE_SYSCALL(poll(&pfd_replica, 1, 0)));
    EXPECT_TRUE(pfd_replica.revents & POLLOUT);
    EXPECT_FALSE(pfd_replica.revents & POLLIN);
    EXPECT_FALSE(pfd_replica.revents & POLLHUP);
    EXPECT_FALSE(pfd_replica.revents & POLLERR);

    close(replica_terminal);
    close(main_terminal);
  });
}

TEST_F(Pty, FlushOutputPollEvents) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    SAFE_SYSCALL(setsid());
    int main_terminal = OpenMainTerminal(O_NONBLOCK);
    int replica_terminal =
        SAFE_SYSCALL(open(ptsname(main_terminal), O_RDWR | O_NONBLOCK | O_NOCTTY));

    // Disable canonical mode and echo
    struct termios t = {};
    ASSERT_EQ(0, SAFE_SYSCALL(tcgetattr(replica_terminal, &t)));
    t.c_lflag &= ~(ICANON | ECHO);
    t.c_cc[VMIN] = 1;
    t.c_cc[VTIME] = 0;
    ASSERT_EQ(0, SAFE_SYSCALL(tcsetattr(replica_terminal, TCSANOW, &t)));

    struct pollfd pfd_replica = {replica_terminal, POLLIN | POLLOUT | POLLHUP | POLLERR, 0};

    // Fill up the replica's output queue by writing in a loop until write returns EAGAIN.
    // First, 1024 bytes at a time, then 1 byte at a time to top it off.
    char buf[1024];
    memset(buf, 'x', sizeof(buf));
    while (true) {
      ssize_t written = write(replica_terminal, buf, sizeof(buf));
      if (written < 0) {
        if (errno == EAGAIN || errno == EWOULDBLOCK) {
          break;
        }
        FAIL() << "Unexpected error during write: " << strerror(errno);
      }
    }
    char c = 'x';
    while (true) {
      ssize_t written = write(replica_terminal, &c, 1);
      if (written < 0) {
        if (errno == EAGAIN || errno == EWOULDBLOCK) {
          break;
        }
        FAIL() << "Unexpected error during 1-byte write: " << strerror(errno);
      }
    }

    // Verify that replica is no longer writable (!POLLOUT)
    ASSERT_EQ(0, SAFE_SYSCALL(poll(&pfd_replica, 1, 0)));
    EXPECT_FALSE(pfd_replica.revents & POLLOUT);
    EXPECT_FALSE(pfd_replica.revents & POLLIN);
    EXPECT_FALSE(pfd_replica.revents & POLLHUP);
    EXPECT_FALSE(pfd_replica.revents & POLLERR);

    // Call TCOFLUSH on replica to discard unprocessed write buffers
    ASSERT_EQ(0, SAFE_SYSCALL(ioctl(replica_terminal, TCFLSH, TCOFLUSH)));

    // Verify that replica is writable again (POLLOUT) after TCOFLUSH and has no
    // POLLIN/POLLHUP/POLLERR!
    ASSERT_EQ(1, SAFE_SYSCALL(poll(&pfd_replica, 1, 0)));
    EXPECT_TRUE(pfd_replica.revents & POLLOUT);
    EXPECT_FALSE(pfd_replica.revents & POLLIN);
    EXPECT_FALSE(pfd_replica.revents & POLLHUP);
    EXPECT_FALSE(pfd_replica.revents & POLLERR);

    close(replica_terminal);
    close(main_terminal);
  });
}

TEST_F(Pty, CloseMainTerminalSendsSighup) {
  test_helper::ForkHelper helper;
  helper.ExpectExitValue(42);
  helper.RunInForkedProcess([&] {
    // Become session leader.
    SAFE_SYSCALL(setsid());

    // Open master PTY.
    int main_terminal = OpenMainTerminal(O_NOCTTY);

    // Open replica PTY and acquire as controlling terminal.
    int replica_terminal = SAFE_SYSCALL(open(ptsname(main_terminal), O_RDWR));

    // Verify it is indeed the controlling terminal.
    int tty_fd = open("/dev/tty", O_RDWR);
    if (tty_fd < 0) {
      _exit(99);  // Failed to acquire controlling terminal.
    }
    close(tty_fd);

    // Set up signal handler for SIGHUP.
    struct sigaction sa = {};
    sa.sa_handler = [](int sig) {
      _exit(42);  // Exit with 42 when SIGHUP is received.
    };
    if (sigaction(SIGHUP, &sa, nullptr) < 0) {
      _exit(98);  // Failed to set signal handler.
    }

    // Close the master PTY. This should trigger SIGHUP.
    close(main_terminal);

    // Wait for signal.
    sleep(2);

    close(replica_terminal);
    // Reaching this point means SIGHUP was not delivered.
    _exit(1);
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

// Verifies that an orphaned process group containing only running jobs does
// not receive SIGHUP or SIGCONT upon transition.
TEST(JobControl, OrphanedProcessGroupRunningDoesNotReceiveSignal) {
  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([&] {
    SAFE_SYSCALL(setsid());

    helper.RunInForkedProcess([&] {
      SAFE_SYSCALL(setpgid(0, 0));

      test_helper::Rendezvous child_ready = test_helper::MakeRendezvous();
      test_helper::Rendezvous parent_done = test_helper::MakeRendezvous();

      helper.RunInForkedProcess([child_ready = std::move(child_ready.poker),
                                 parent_done = std::move(parent_done.holder)]() mutable {
        RecordSignal(SIGHUP);
        child_ready.poke();

        // Wait until immediate parent exits, making this process group orphaned.
        parent_done.hold();

        // Give the kernel an opportunity to deliver signals, if any.
        SleepNs(50e6);
        SAFE_SYSCALL(getpid());

        // Since the process group had no stopped members, no SIGHUP is delivered.
        EXPECT_EQ(g_received_signal[SIGHUP], 0);
      });

      child_ready.holder.hold();
      // Parent exits while child remains running.
      parent_done.poker.poke();
    });

    ASSERT_TRUE(helper.WaitForChildren());
  });
}

// Verifies that session leader exit revokes /dev/tty across all process groups
// in the session.
TEST(JobControl, SessionLeaderExitRevokesDevTtyForEntireSession) {
  if (!test_helper::IsStarnix() && access("/dev/ptmx", F_OK) == -1) {
    GTEST_SKIP() << "Pseudoterminal not available, skipping...";
  }
  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([&] {
    SAFE_SYSCALL(setsid());
    int main_terminal = OpenMainTerminal();
    int replica_terminal = SAFE_SYSCALL(open(ptsname(main_terminal), O_RDWR));
    SAFE_SYSCALL(ioctl(replica_terminal, TIOCSCTTY, 0));

    // Verify /dev/tty can be opened while session leader is alive.
    int initial_tty = SAFE_SYSCALL(open("/dev/tty", O_RDWR));
    close(initial_tty);

    test_helper::Rendezvous child_ready = test_helper::MakeRendezvous();
    pid_t session_leader_pid = getpid();

    // Fork child into a separate process group in the same session.
    helper.RunInForkedProcess(
        [child_ready = std::move(child_ready.poker), session_leader_pid]() mutable {
          SAFE_SYSCALL(setpgid(0, 0));
          IgnoreSignal(SIGHUP);

          child_ready.poke();

          // Wait until the session leader exits.
          while (getppid() == session_leader_pid) {
            usleep(1000);
          }

          // After session leader exits, opening /dev/tty must fail with ENXIO.
          int ret = 0;
          for (int i = 0; i < 100; ++i) {
            ret = open("/dev/tty", O_RDWR);
            if (ret == -1 && errno == ENXIO) {
              break;
            }
            if (ret >= 0) {
              close(ret);
            }
            usleep(1000);
          }
          EXPECT_EQ(ret, -1);
          EXPECT_EQ(errno, ENXIO);
        });

    child_ready.holder.hold();
    // Session leader exits naturally.
  });

  ASSERT_TRUE(helper.WaitForChildren());
}

// Verifies job control signal broadcast across all members of a multi-process
// pipeline process group.
TEST(JobControl, MultiProcessPipelineSignalBroadcast) {
  if (!test_helper::IsStarnix() && access("/dev/ptmx", F_OK) == -1) {
    GTEST_SKIP() << "Pseudoterminal not available, skipping...";
  }
  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([&] {
    SAFE_SYSCALL(setsid());
    int main_terminal = OpenMainTerminal();
    int replica_terminal = SAFE_SYSCALL(open(ptsname(main_terminal), O_RDWR));
    SAFE_SYSCALL(ioctl(replica_terminal, TIOCSCTTY, 0));

    IgnoreSignal(SIGTTOU);

    test_helper::Rendezvous p1_ready = test_helper::MakeRendezvous();
    test_helper::Rendezvous p2_ready = test_helper::MakeRendezvous();
    test_helper::Rendezvous p1_resized = test_helper::MakeRendezvous();
    test_helper::Rendezvous p2_resized = test_helper::MakeRendezvous();

    pid_t p1_pid = helper.RunInForkedProcess([p1_ready = std::move(p1_ready.poker),
                                              p1_resized = std::move(p1_resized.holder)]() mutable {
      SAFE_SYSCALL(setpgid(0, 0));
      RecordSignal(SIGWINCH);
      p1_ready.poke();

      p1_resized.hold();
      while (g_received_signal[SIGWINCH] == 0) {
        SleepNs(10e6);
      }
      EXPECT_GE(g_received_signal[SIGWINCH], 1);
    });

    p1_ready.holder.hold();

    helper.RunInForkedProcess([p1_pid, p2_ready = std::move(p2_ready.poker),
                               p2_resized = std::move(p2_resized.holder)]() mutable {
      // Join p1's process group.
      SAFE_SYSCALL(setpgid(0, p1_pid));
      RecordSignal(SIGWINCH);
      p2_ready.poke();

      p2_resized.hold();
      while (g_received_signal[SIGWINCH] == 0) {
        SleepNs(10e6);
      }
      EXPECT_GE(g_received_signal[SIGWINCH], 1);
    });

    p2_ready.holder.hold();

    // Set p1's process group as the foreground group.
    SAFE_SYSCALL(tcsetpgrp(replica_terminal, p1_pid));
    EXPECT_EQ(SAFE_SYSCALL(tcgetpgrp(replica_terminal)), p1_pid);

    // Trigger window resize on main terminal.
    struct winsize ws = {.ws_row = 24, .ws_col = 80};
    SAFE_SYSCALL(ioctl(main_terminal, TIOCSWINSZ, &ws));

    p1_resized.poker.poke();
    p2_resized.poker.poke();
    ASSERT_TRUE(helper.WaitForChildren());
  });
}

// Verifies that setpgid cannot move a process into a process group belonging
// to a different session.
TEST(JobControl, SetpgidCannotCrossSessions) {
  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([&] {
    SAFE_SYSCALL(setsid());
    test_helper::Rendezvous child_in_new_session = test_helper::MakeRendezvous();
    test_helper::Rendezvous parent_tested = test_helper::MakeRendezvous();

    pid_t child_pid =
        helper.RunInForkedProcess([child_in_new_session = std::move(child_in_new_session.poker),
                                   parent_tested = std::move(parent_tested.holder)]() mutable {
          // Create a separate session in the child.
          SAFE_SYSCALL(setsid());
          child_in_new_session.poke();

          parent_tested.hold();
        });

    child_in_new_session.holder.hold();

    // Parent attempts cross-session move into parent's process group.
    int ret = setpgid(child_pid, getpid());
    EXPECT_EQ(ret, -1);
    EXPECT_EQ(errno, EPERM);

    parent_tested.poker.poke();
  });

  ASSERT_TRUE(helper.WaitForChildren());
}

// Verifies that when a multi-process process group becomes orphaned and at
// least one member is stopped, SIGHUP followed by SIGCONT is delivered to ALL
// members in the process group (both stopped and running processes).
TEST(JobControl, OrphanedMultiProcessGroupSignalsBothStoppedAndRunning) {
  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([&] {
    SAFE_SYSCALL(setsid());

    helper.RunInForkedProcess([&] {
      // Create new process group G.
      SAFE_SYSCALL(setpgid(0, 0));
      pid_t group_leader = getpid();

      test_helper::Rendezvous group_ready = test_helper::MakeRendezvous();
      test_helper::Rendezvous parent_done = test_helper::MakeRendezvous();

      // Fork running child in group G.
      helper.RunInForkedProcess([group_leader, group_ready = std::move(group_ready.poker),
                                 parent_done = std::move(parent_done.holder)]() mutable {
        SAFE_SYSCALL(setpgid(0, group_leader));

        RecordSignal(SIGHUP);
        group_ready.poke();

        parent_done.hold();

        // Wait for SIGHUP to be received.
        for (int i = 0; i < 100 && g_received_signal[SIGHUP] == 0; ++i) {
          SleepNs(10e6);
        }
        EXPECT_EQ(g_received_signal[SIGHUP], 1);
      });

      // Fork stopped child in group G.
      pid_t stopped_child = helper.RunInForkedProcess(
          [group_leader, group_ready = std::move(group_ready.holder)]() mutable {
            SAFE_SYSCALL(setpgid(0, group_leader));
            group_ready.hold();

            RecordSignal(SIGHUP);
            SAFE_SYSCALL(kill(getpid(), SIGTSTP));

            SAFE_SYSCALL(getpid());
            EXPECT_EQ(g_received_signal[SIGHUP], 1);
          });

      // Wait until stopped_child stops.
      SAFE_SYSCALL(waitid(P_PID, stopped_child, nullptr, WSTOPPED));

      // Parent exits while running_child and stopped_child remain in group G.
      parent_done.poker.poke();
    });

    ASSERT_TRUE(helper.WaitForChildren());
  });
}

// Verifies that concurrently opening `/dev/pts` while opening and closing `/dev/ptmx` batches
// across threads does not deadlock devpts terminal tracking.
TEST_F(Pty, ConcurrentDevPtsOpenAndPtmxClose) {
  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([] {
    constexpr int kPtmxThreads = 2;
    constexpr int kPtsThreads = 2;
    constexpr int kTotalThreads = kPtmxThreads + kPtsThreads;
    constexpr int kPtmxBatchSize = 8;
    constexpr int kPtmxIterationsPerThread = 200;
    constexpr auto kStallTimeout = std::chrono::seconds(5);
    constexpr auto kPollInterval = std::chrono::milliseconds(10);
    constexpr int kPtsOpenFlags = O_RDONLY | O_DIRECTORY | O_CLOEXEC;

    std::mutex start_mutex;
    std::condition_variable start_cv;
    int ready_threads = 0;
    bool go = false;

    std::atomic<bool> stop{false};
    std::atomic<int> ptmx_finished{0};
    std::atomic<int> pts_finished{0};
    std::atomic<uint64_t> ptmx_progress{0};
    std::atomic<uint64_t> pts_progress{0};
    std::atomic<int> worker_error{0};

    auto record_error = [&](int err) {
      int expected = 0;
      worker_error.compare_exchange_strong(expected, err, std::memory_order_acq_rel);
      stop.store(true, std::memory_order_release);
    };

    auto wait_for_start = [&] {
      std::unique_lock<std::mutex> lock(start_mutex);
      ++ready_threads;
      if (ready_threads == kTotalThreads) {
        start_cv.notify_all();
      }
      start_cv.wait(lock, [&] { return go; });
    };

    std::vector<std::thread> threads;
    threads.reserve(kTotalThreads);

    for (int i = 0; i < kPtmxThreads; ++i) {
      threads.emplace_back([&] {
        wait_for_start();
        for (int iter = 0; iter < kPtmxIterationsPerThread && !stop.load(std::memory_order_acquire);
             ++iter) {
          std::array<fbl::unique_fd, kPtmxBatchSize> fds;
          for (fbl::unique_fd& fd : fds) {
            fd.reset(open("/dev/ptmx", O_RDWR | O_NOCTTY | O_CLOEXEC));
            if (!fd.is_valid()) {
              record_error(errno);
              break;
            }
          }
          for (fbl::unique_fd& fd : fds) {
            fd.reset();
          }
          ptmx_progress.fetch_add(1, std::memory_order_release);
        }
        ptmx_finished.fetch_add(1, std::memory_order_release);
      });
    }

    for (int i = 0; i < kPtsThreads; ++i) {
      threads.emplace_back([&] {
        wait_for_start();
        do {
          fbl::unique_fd pts_fd(open("/dev/pts", kPtsOpenFlags));
          if (!pts_fd.is_valid()) {
            record_error(errno);
            break;
          }
          pts_progress.fetch_add(1, std::memory_order_release);
        } while (!stop.load(std::memory_order_acquire));
        pts_finished.fetch_add(1, std::memory_order_release);
      });
    }

    {
      std::unique_lock<std::mutex> lock(start_mutex);
      start_cv.wait(lock, [&] { return ready_threads == kTotalThreads; });
      go = true;
      start_cv.notify_all();
    }

    bool stalled = false;
    uint64_t last_ptmx = ptmx_progress.load(std::memory_order_acquire);
    uint64_t last_pts = pts_progress.load(std::memory_order_acquire);
    auto last_ptmx_time = std::chrono::steady_clock::now();
    auto last_pts_time = last_ptmx_time;

    while (ptmx_finished.load(std::memory_order_acquire) < kPtmxThreads) {
      std::this_thread::sleep_for(kPollInterval);
      const auto now = std::chrono::steady_clock::now();
      const uint64_t cur_ptmx = ptmx_progress.load(std::memory_order_acquire);
      const uint64_t cur_pts = pts_progress.load(std::memory_order_acquire);

      if (cur_ptmx != last_ptmx) {
        last_ptmx = cur_ptmx;
        last_ptmx_time = now;
      }
      if (cur_pts != last_pts) {
        last_pts = cur_pts;
        last_pts_time = now;
      }
      if (now - last_ptmx_time > kStallTimeout || now - last_pts_time > kStallTimeout) {
        stop.store(true, std::memory_order_release);
        stalled = true;
        break;
      }
    }

    stop.store(true, std::memory_order_release);
    if (!stalled) {
      const auto drain_deadline = std::chrono::steady_clock::now() + kStallTimeout;
      while (pts_finished.load(std::memory_order_acquire) < kPtsThreads &&
             std::chrono::steady_clock::now() < drain_deadline) {
        std::this_thread::sleep_for(kPollInterval);
      }
      if (pts_finished.load(std::memory_order_acquire) < kPtsThreads) {
        stalled = true;
      }
    }

    if (stalled) {
      ADD_FAILURE() << "Concurrent /dev/pts open and /dev/ptmx close stalled (ptmx_progress="
                    << ptmx_progress.load(std::memory_order_acquire)
                    << ", pts_progress=" << pts_progress.load(std::memory_order_acquire)
                    << ", ptmx_finished=" << ptmx_finished.load(std::memory_order_acquire)
                    << ", pts_finished=" << pts_finished.load(std::memory_order_acquire) << ")";
      fflush(nullptr);
      _exit(1);
    }

    for (std::thread& thread : threads) {
      thread.join();
    }

    const int err = worker_error.load(std::memory_order_acquire);
    ASSERT_EQ(err, 0) << "Worker syscall failed: " << strerror(err) << " (" << err << ")";
    EXPECT_GT(pts_progress.load(std::memory_order_acquire), 0u);

    // Probe `/dev/ptmx` open responsiveness afterward with a bounded timeout so a post-race
    // deadlock fails cleanly instead of hanging indefinitely.
    std::atomic<bool> probe_done{false};
    std::atomic<int> probe_err{0};
    std::thread probe_thread([&] {
      fbl::unique_fd ptmx_fd(open("/dev/ptmx", O_RDWR | O_NOCTTY | O_CLOEXEC));
      if (!ptmx_fd.is_valid()) {
        probe_err.store(errno, std::memory_order_release);
      }
      probe_done.store(true, std::memory_order_release);
    });

    const auto probe_deadline = std::chrono::steady_clock::now() + kStallTimeout;
    while (!probe_done.load(std::memory_order_acquire) &&
           std::chrono::steady_clock::now() < probe_deadline) {
      std::this_thread::sleep_for(kPollInterval);
    }
    if (!probe_done.load(std::memory_order_acquire)) {
      ADD_FAILURE() << "Post-race open(/dev/ptmx) probe timed out";
      fflush(nullptr);
      _exit(1);
    }
    probe_thread.join();

    const int post_err = probe_err.load(std::memory_order_acquire);
    ASSERT_EQ(post_err, 0) << "Post-race open(/dev/ptmx) failed: " << strerror(post_err) << " ("
                           << post_err << ")";
  });

  ASSERT_TRUE(helper.WaitForChildren());
}

}  // namespace
