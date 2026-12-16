// Copyright 2025 The Fuchsia Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fcntl.h>
#include <sys/klog.h>
#include <sys/sysmacros.h>
#include <unistd.h>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>

#include "src/starnix/tests/selinux/userspace/util.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

extern std::string GetTestPolicyName() { return "syslog_policy"; }

namespace {

constexpr char kDevKmsgPath[] = "/dev/kmsg";
constexpr char kHasSyslogModLabel[] = "test_u:test_r:test_syslog_has_syslog_mod_t:s0";
constexpr char kHasSyslogReadLabel[] = "test_u:test_r:test_syslog_has_syslog_read_t:s0";
constexpr char kHasSyslogConsoleLabel[] = "test_u:test_r:test_syslog_has_syslog_console_t:s0";
constexpr char kNoSyslogPermLabel[] = "test_u:test_r:test_syslog_no_syslog_perm_t:s0";

// See "The symbolic names are defined in the kernel source, but are
// not exported to user space; you will either need to use the numbers,
// or define the names yourself" at syslog(2).
constexpr int SYSLOG_ACTION_CLOSE = 0;
constexpr int SYSLOG_ACTION_OPEN = 1;
constexpr int SYSLOG_ACTION_READ = 2;
constexpr int SYSLOG_ACTION_READ_ALL = 3;
constexpr int SYSLOG_ACTION_READ_CLEAR = 4;
constexpr int SYSLOG_ACTION_CLEAR = 5;
constexpr int SYSLOG_ACTION_CONSOLE_OFF = 6;
constexpr int SYSLOG_ACTION_CONSOLE_ON = 7;
constexpr int SYSLOG_ACTION_CONSOLE_LEVEL = 8;
constexpr int SYSLOG_ACTION_SIZE_UNREAD = 9;
constexpr int SYSLOG_ACTION_SIZE_BUFFER = 10;

void CheckKlogctlPermission(std::string_view label, int type, testing::Matcher<int> expected_result,
                            int len = 0) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs(label, [&] {
    char read_buf[4096];
    char* bufp = nullptr;
    int call_len = len;
    if (type == SYSLOG_ACTION_READ || type == SYSLOG_ACTION_READ_ALL ||
        type == SYSLOG_ACTION_READ_CLEAR) {
      bufp = read_buf;
      call_len = sizeof(read_buf);
    }
    EXPECT_THAT(klogctl(type, bufp, call_len), expected_result);
  }));
}

class SyslogTest : public ::testing::Test {
 protected:
  static void SetUpTestSuite() {
    ASSERT_THAT(EnsureDeviceNode(kDevKmsgPath, S_IFCHR | 0600, makedev(1, 11)),
                SyscallResultIsOk());
  }
};

TEST_F(SyslogTest, ProcKmsgAllowed) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs(kHasSyslogModLabel, [&] {
    fbl::unique_fd proc_kmsg(open("/proc/kmsg", O_RDONLY | O_NONBLOCK));
    ASSERT_TRUE(proc_kmsg) << strerror(errno);
    char buf;
    EXPECT_THAT(read(proc_kmsg.get(), &buf, 1),
                ::testing::AnyOf(SyscallSucceeds(), SyscallFailsWithErrno(EAGAIN)));
  }));
}

TEST_F(SyslogTest, ProcKmsgDenied) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs(kNoSyslogPermLabel, [&] {
    fbl::unique_fd fd(open("/proc/kmsg", O_RDONLY | O_NONBLOCK));
    EXPECT_THAT(fd.get(), SyscallFailsWithErrno(EACCES));
  }));
}

TEST_F(SyslogTest, ProcKmsgReadDeniedIfDroppedPermission) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs(kHasSyslogModLabel, [&] {
    fbl::unique_fd proc_kmsg(open("/proc/kmsg", O_RDONLY | O_NONBLOCK));
    ASSERT_TRUE(proc_kmsg) << strerror(errno);
    ASSERT_THAT(WriteTaskAttr("current", kNoSyslogPermLabel), SyscallResultIsOk());
    char buf;
    EXPECT_THAT(read(proc_kmsg.get(), &buf, 1), SyscallFailsWithErrno(EACCES));
  }));
}

TEST_F(SyslogTest, DevKmsgReadAllowed) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs(kHasSyslogReadLabel, [&] {
    fbl::unique_fd dev_kmsg(open(kDevKmsgPath, O_RDONLY | O_NONBLOCK));
    ASSERT_TRUE(dev_kmsg) << strerror(errno);
    char buf[4096];
    EXPECT_THAT(read(dev_kmsg.get(), buf, sizeof(buf)),
                ::testing::AnyOf(SyscallSucceeds(), SyscallFailsWithErrno(EAGAIN)));
  }));
}

TEST_F(SyslogTest, DevKmsgReadDenied) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs(kNoSyslogPermLabel, [&] {
    fbl::unique_fd fd(open(kDevKmsgPath, O_RDONLY | O_NONBLOCK));
    EXPECT_THAT(fd.get(), SyscallFailsWithErrno(EACCES));
  }));
}

TEST_F(SyslogTest, DevKmsgReadAllowedIfDroppedPermission) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs(kHasSyslogReadLabel, [&] {
    fbl::unique_fd dev_kmsg(open(kDevKmsgPath, O_RDONLY | O_NONBLOCK));
    ASSERT_TRUE(dev_kmsg) << strerror(errno);

    // Permissions are not re-checked after opening.
    ASSERT_THAT(WriteTaskAttr("current", kNoSyslogPermLabel), SyscallResultIsOk());
    char buf[4096];
    EXPECT_THAT(read(dev_kmsg.get(), buf, sizeof(buf)),
                ::testing::AnyOf(SyscallSucceeds(), SyscallFailsWithErrno(EAGAIN)));
  }));
}

TEST_F(SyslogTest, DevKmsgWriteAllowed) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs(kNoSyslogPermLabel, [&] {
    fbl::unique_fd dev_kmsg(open(kDevKmsgPath, O_WRONLY | O_NONBLOCK));
    ASSERT_TRUE(dev_kmsg) << strerror(errno);
    char buf[] = "hello, world\n";
    EXPECT_THAT(write(dev_kmsg.get(), buf, sizeof(buf)), SyscallSucceeds());
  }));
}

TEST_F(SyslogTest, SyslogActionCloseDenied) {
  CheckKlogctlPermission(kNoSyslogPermLabel, SYSLOG_ACTION_CLOSE, SyscallFailsWithErrno(EACCES));
}

TEST_F(SyslogTest, SyslogActionCloseAllowed) {
  CheckKlogctlPermission(kHasSyslogModLabel, SYSLOG_ACTION_CLOSE, SyscallSucceeds());
}

TEST_F(SyslogTest, SyslogActionOpenDenied) {
  CheckKlogctlPermission(kNoSyslogPermLabel, SYSLOG_ACTION_OPEN, SyscallFailsWithErrno(EACCES));
}

TEST_F(SyslogTest, SyslogActionOpenAllowed) {
  CheckKlogctlPermission(kHasSyslogModLabel, SYSLOG_ACTION_OPEN, SyscallSucceeds());
}

TEST_F(SyslogTest, SyslogActionReadDenied) {
  CheckKlogctlPermission(kNoSyslogPermLabel, SYSLOG_ACTION_READ, SyscallFailsWithErrno(EACCES));
}

TEST_F(SyslogTest, SyslogActionReadAllowed) {
  fbl::unique_fd dev_kmsg(open(kDevKmsgPath, O_WRONLY));
  ASSERT_TRUE(dev_kmsg);

  test_helper::ForkHelper fork_helper;
  fork_helper.OnlyWaitForForkedChildren();
  fork_helper.KillChildrenOnDestroy();

  // In some cases, our messages get removed from the buffer before we can read them. We fork to
  // ensure we get a steady supply of log messages we can read, with at most a 100ms wait.
  ASSERT_GT(fork_helper.RunInForkedProcess([&dev_kmsg] {
    do {
      char write_buf[] = "hello, world!\n";
      EXPECT_THAT(write(dev_kmsg.get(), write_buf, strlen(write_buf)), SyscallSucceeds());
    } while (usleep(100000) == 0);
  }),
            0);

  CheckKlogctlPermission(kHasSyslogModLabel, SYSLOG_ACTION_READ, SyscallSucceeds());
}

TEST_F(SyslogTest, SyslogActionReadAllDenied) {
  CheckKlogctlPermission(kNoSyslogPermLabel, SYSLOG_ACTION_READ_ALL, SyscallFailsWithErrno(EACCES));
}

TEST_F(SyslogTest, SyslogActionReadAllAllowed) {
  CheckKlogctlPermission(kHasSyslogReadLabel, SYSLOG_ACTION_READ_ALL, SyscallSucceeds());
}

TEST_F(SyslogTest, SyslogActionReadClearDenied) {
  CheckKlogctlPermission(kNoSyslogPermLabel, SYSLOG_ACTION_READ_CLEAR,
                         SyscallFailsWithErrno(EACCES));
}

TEST_F(SyslogTest, SyslogActionReadClearAllowed) {
  CheckKlogctlPermission(kHasSyslogModLabel, SYSLOG_ACTION_READ_CLEAR, SyscallSucceeds());
}

TEST_F(SyslogTest, SyslogActionClearDenied) {
  CheckKlogctlPermission(kNoSyslogPermLabel, SYSLOG_ACTION_CLEAR, SyscallFailsWithErrno(EACCES));
}

TEST_F(SyslogTest, SyslogActionClearAllowed) {
  CheckKlogctlPermission(kHasSyslogModLabel, SYSLOG_ACTION_CLEAR, SyscallSucceeds());
}

TEST_F(SyslogTest, SyslogActionConsoleOffDenied) {
  CheckKlogctlPermission(kNoSyslogPermLabel, SYSLOG_ACTION_CONSOLE_OFF,
                         SyscallFailsWithErrno(EACCES));
}

TEST_F(SyslogTest, SyslogActionConsoleOffAllowed) {
  CheckKlogctlPermission(kHasSyslogConsoleLabel, SYSLOG_ACTION_CONSOLE_OFF, SyscallSucceeds());
}

TEST_F(SyslogTest, SyslogActionConsoleOnDenied) {
  CheckKlogctlPermission(kNoSyslogPermLabel, SYSLOG_ACTION_CONSOLE_ON,
                         SyscallFailsWithErrno(EACCES));
}

TEST_F(SyslogTest, SyslogActionConsoleOnAllowed) {
  CheckKlogctlPermission(kHasSyslogConsoleLabel, SYSLOG_ACTION_CONSOLE_ON, SyscallSucceeds());
}

TEST_F(SyslogTest, SyslogActionConsoleLevelDenied) {
  CheckKlogctlPermission(kNoSyslogPermLabel, SYSLOG_ACTION_CONSOLE_LEVEL,
                         SyscallFailsWithErrno(EACCES), /*len=*/7);
}

TEST_F(SyslogTest, SyslogActionConsoleLevelAllowed) {
  CheckKlogctlPermission(kHasSyslogConsoleLabel, SYSLOG_ACTION_CONSOLE_LEVEL, SyscallSucceeds(),
                         /*len=*/7);
}

TEST_F(SyslogTest, SyslogActionSizeUnreadDenied) {
  CheckKlogctlPermission(kNoSyslogPermLabel, SYSLOG_ACTION_SIZE_UNREAD,
                         SyscallFailsWithErrno(EACCES));
}

TEST_F(SyslogTest, SyslogActionSizeUnreadAllowed) {
  CheckKlogctlPermission(kHasSyslogModLabel, SYSLOG_ACTION_SIZE_UNREAD, SyscallSucceeds());
}

TEST_F(SyslogTest, SyslogActionSizeBufferDenied) {
  CheckKlogctlPermission(kNoSyslogPermLabel, SYSLOG_ACTION_SIZE_BUFFER,
                         SyscallFailsWithErrno(EACCES));
}

TEST_F(SyslogTest, SyslogActionSizeBufferAllowed) {
  CheckKlogctlPermission(kHasSyslogReadLabel, SYSLOG_ACTION_SIZE_BUFFER, SyscallSucceeds());
}

}  // namespace
