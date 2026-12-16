// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fcntl.h>
#include <signal.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/time.h>

#include <array>
#include <optional>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>
#include <linux/audit.h>
#include <linux/capability.h>
#include <linux/netlink.h>

#include "src/lib/files/file.h"
#include "src/starnix/tests/selinux/userspace/audit_utils.h"
#include "src/starnix/tests/selinux/userspace/util.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

extern std::string GetTestPolicyName() { return "inherit_policy"; }

namespace {

fbl::unique_fd OpenNewTmpFile(const test_helper::ScopedTempDir& temp_dir, int flags = O_RDONLY) {
  std::string file_path = temp_dir.path() + "/inherit_test_file:XXXXXX";
  fbl::unique_fd create_fd(mkstemp(file_path.data()));
  if (!create_fd.is_valid()) {
    return fbl::unique_fd();
  }
  create_fd.reset();
  return fbl::unique_fd(open(file_path.c_str(), flags));
}

// Try to execute a binary in a situation where the post-exec domain does not
// have the `use` permission for file descriptors opened in the pre-exec domain.
// On Linux and Starnix, the executed program segfaults.
TEST(InheritTest, ExecutableFdRemappedToNull) {
  constexpr char kParentSecurityContext[] = "test_u:test_r:test_inherit_parent_t:s0";
  constexpr char kChildSecurityContext[] = "test_u:test_r:test_inherit_child_no_use_fd_t:s0";

  auto enforce = ScopedEnforcement::SetEnforcing();

  test_helper::ForkHelper fork_helper;
  fork_helper.ExpectSignal(SIGSEGV);

  RunInForkedProcessWithLabel(fork_helper, kParentSecurityContext, [&] {
    SAFE_SYSCALL(ExecTestBinary("true_bin", kChildSecurityContext));
  });

  ASSERT_TRUE(fork_helper.WaitForChildren());
}

// Execute a binary in a situation where the post-exec domain has the `use`
// permission for file descriptors opened by the pre-exec domain. The executed
// program should exit normally.
TEST(InheritTest, ExecutableFdUseAllowed) {
  constexpr char kParentSecurityContext[] = "test_u:test_r:test_inherit_parent_t:s0";
  constexpr char kChildSecurityContext[] = "test_u:test_r:test_inherit_child_allow_use_fd_t:s0";

  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs(kParentSecurityContext, [&] {
    SAFE_SYSCALL(ExecTestBinary("true_bin", kChildSecurityContext));
  }));
}

// Under the parent domain, open a test file such that the child domain does not have the
// `fd { use }` permission on the file descriptor. Then exec into the child domain via an
// intermediate domain. The child program checks that the test file descriptor was remapped
// to the null file.
TEST(InheritTest, FdUseDeniedFdRemappedToNull) {
  constexpr char kParentSecurityContext[] = "test_u:test_r:test_inherit_parent_t:s0";
  constexpr char kBridgeSecurityContext[] = "test_u:test_r:test_inherit_bridge_t:s0";
  constexpr char kChildSecurityContext[] = "test_u:test_r:test_inherit_child_no_use_fd_t:s0";

  test_helper::ScopedTempDir temp_dir;
  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs(kParentSecurityContext, [&] {
    fbl::unique_fd no_use_fd = OpenNewTmpFile(temp_dir);
    ASSERT_THAT(no_use_fd.get(), SyscallSucceeds());

    ASSERT_TRUE(RunSubprocessAs(kBridgeSecurityContext, [&] {
      // Exec the `is_selinux_null_inode` binary and expect that `no_use_fd` is remapped.
      SAFE_SYSCALL(ExecTestBinary("is_selinux_null_inode_bin", kChildSecurityContext,
                                  {std::to_string(no_use_fd.get()), std::to_string(int(true))}));
    }));
  }));
}

// Verifies that AVC denials emitted while revalidating inherited file descriptors during `execve`
// report the post-exec binary name in `comm=` rather than the pre-exec thread name.
TEST(InheritTest, UnauthorizedFdDenialLogsPostExecComm) {
  constexpr char kParentSecurityContext[] = "test_u:test_r:test_inherit_parent_t:s0";
  constexpr char kBridgeSecurityContext[] = "test_u:test_r:test_inherit_bridge_t:s0";
  constexpr char kChildSecurityContext[] = "test_u:test_r:test_inherit_child_no_use_fd_t:s0";

  test_helper::ScopedTempDir temp_dir;
  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs(kParentSecurityContext, [&] {
    fbl::unique_fd no_use_fd = OpenNewTmpFile(temp_dir);
    ASSERT_THAT(no_use_fd.get(), SyscallSucceeds());

    ASSERT_TRUE(RunSubprocessAs(kBridgeSecurityContext, [&] {
      SAFE_SYSCALL(ExecTestBinary("true_bin", kChildSecurityContext));
    }));
  }));

  fbl::unique_fd audit_fd = OpenNetlinkAuditSocket();
  ASSERT_TRUE(audit_fd.is_valid());
  ASSERT_TRUE(SendUserAuditMessage(audit_fd.get(), 1, "COMM_TEST_END").is_ok());
  auto daemon = ScopedAuditDaemon::Register(audit_fd.get());
  ASSERT_THAT(daemon, SyscallResultIsOk());

  bool found_fd_denial = false;
  alignas(struct nlmsghdr) char buf[4096];
  while (true) {
    auto recv_res = daemon->ReceiveMessage(buf, sizeof(buf));
    if (recv_res.is_error() && recv_res.error_value() == EINTR) {
      continue;
    }
    ASSERT_TRUE(recv_res.is_ok()) << strerror(recv_res.error_value());
    ASSERT_GE(recv_res.value(), static_cast<ssize_t>(NLMSG_LENGTH(0)));
    auto* header = reinterpret_cast<struct nlmsghdr*>(buf);
    std::string_view message = ExtractAuditMessage(header, recv_res.value());
    if (header->nlmsg_type == AUDIT_USER_AVC &&
        message.find("COMM_TEST_END") != std::string_view::npos) {
      break;
    }
    if (header->nlmsg_type == AUDIT_AVC && message.find("tclass=fd") != std::string_view::npos) {
      found_fd_denial = true;
      EXPECT_NE(message.find("comm=\"true_bin\""), std::string_view::npos) << message;
    }
  }
  EXPECT_TRUE(found_fd_denial);
}

// Under the parent domain, open two test files such that the child domain does not have the
// `fd { use }` permission on the file descriptor, so that the two open file descriptors should
// be remapped to the selinuxfs null node during exec. Then exec into the child domain via an
// intermediate domain. The child program checks that the two file descriptors are duplicates:
// they have independent file descriptor flag state, but refer to the same file description.
TEST(InheritTest, NullFileDescriptorIsDuplicated) {
  constexpr char kParentSecurityContext[] = "test_u:test_r:test_inherit_parent_t:s0";
  constexpr char kBridgeSecurityContext[] = "test_u:test_r:test_inherit_bridge_t:s0";
  constexpr char kChildSecurityContext[] = "test_u:test_r:test_inherit_child_no_use_fd_t:s0";

  test_helper::ScopedTempDir temp_dir;
  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs(kParentSecurityContext, [&] {
    fbl::unique_fd no_use_fd_1 = OpenNewTmpFile(temp_dir);
    ASSERT_THAT(no_use_fd_1.get(), SyscallSucceeds());

    fbl::unique_fd no_use_fd_2 = OpenNewTmpFile(temp_dir);
    ASSERT_THAT(no_use_fd_2.get(), SyscallSucceeds());

    ASSERT_TRUE(RunSubprocessAs(kBridgeSecurityContext, [&] {
      // Exec the `is_duplicated_fd` binary and expect that `no_use_fd_1` and
      // `no_use_fd_2` are remapped to the same file description (for the null node).
      SAFE_SYSCALL(
          ExecTestBinary("is_duplicated_fd_bin", kChildSecurityContext,
                         {std::to_string(no_use_fd_1.get()), std::to_string(no_use_fd_2.get())}));
    }));
  }));
}

// Under the parent domain, open a test file such that the child domain does have the `fd { use }`
// permission on the file descriptor, but does not have the `read` permission on the file. Then exec
// into the child domain. The child program checks that the test file descriptor was remapped to the
// null file.
TEST(InheritTest, FsNodePermissionDeniedFdRemappedToNull) {
  constexpr char kParentSecurityContext[] = "test_u:test_r:test_inherit_parent_t:s0";
  constexpr char kChildSecurityContext[] = "test_u:test_r:test_inherit_child_no_read_file_t:s0";

  test_helper::ScopedTempDir temp_dir;
  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs(kParentSecurityContext, [&] {
    fbl::unique_fd no_use_fd = OpenNewTmpFile(temp_dir);
    ASSERT_THAT(no_use_fd.get(), SyscallSucceeds());

    // Exec the `is_selinux_null_inode` binary and expect that `no_use_fd` is remapped.
    SAFE_SYSCALL(ExecTestBinary("is_selinux_null_inode_bin", kChildSecurityContext,
                                {std::to_string(no_use_fd.get()), std::to_string(int(true))}));
  }));
}

// Under the parent domain, open a test file such that the child domain has the `fd { use }`
// permission on the file descriptor and has the appropriate file class permissions on the file.
// Then exec into the child domain. The child program checks that the test file descriptor was
// not remapped to the null file.
TEST(InheritTest, FdUseAllowed) {
  constexpr char kParentSecurityContext[] = "test_u:test_r:test_inherit_parent_t:s0";
  constexpr char kChildSecurityContext[] = "test_u:test_r:test_inherit_child_allow_use_fd_t:s0";

  test_helper::ScopedTempDir temp_dir;
  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs(kParentSecurityContext, [&] {
    fbl::unique_fd allow_use_fd = OpenNewTmpFile(temp_dir);
    ASSERT_THAT(allow_use_fd.get(), SyscallSucceeds());

    // Exec the `is_selinux_null_inode` binary and expect that `allow_use_fd` is not remapped.
    SAFE_SYSCALL(ExecTestBinary("is_selinux_null_inode_bin", kChildSecurityContext,
                                {std::to_string(allow_use_fd.get()), std::to_string(int(false))}));
  }));
}

// Verify that a file-descriptor marked with `O_CLOEXEC` will be closed before the SELinux access
// checks are applied, and will therefore be invalid by the time the new program executes, rather
// than having been remapped to null, and will not have triggered any SELinux denial audit logs.
TEST(InheritTest, CloexecProcessedBeforeSelinuxCheck) {
  test_helper::ScopedTempDir temp_dir;
  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_inherit_parent_t:s0", [&] {
    const fbl::unique_fd fd = OpenNewTmpFile(temp_dir, O_RDONLY | O_CLOEXEC);
    ASSERT_TRUE(fd.is_valid());

    ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_inherit_bridge_t:s0", [&] {
      test_helper::ForkHelper fork_helper;
      fork_helper.ExpectExitValue(1);

      fork_helper.RunInForkedProcess([&] {
        SAFE_SYSCALL(ExecTestBinary("is_fd_valid_bin",
                                    "test_u:test_r:test_inherit_child_no_use_fd_t:s0",
                                    {std::to_string(fd.get())}));
        fflush(nullptr);
        _exit(2);
      });
      EXPECT_TRUE(fork_helper.WaitForChildren());
    }));
  }));
}

// Verify that dynamic transitions (those made without replacing the address-space with `exec()`)
// do not cause file-descriptors to be remapped to null if the new domain cannot use them.
TEST(InheritTest, DynamicTransitionFdRemainsValid) {
  test_helper::ScopedTempDir temp_dir;
  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_inherit_parent_t:s0", [&] {
    const fbl::unique_fd fd = OpenNewTmpFile(temp_dir);
    ASSERT_TRUE(fd.is_valid());

    // Attempt dynamic transition to child domain.
    // Note: This might fail if the policy does not allow dyntransition between these domains.
    auto transition_result =
        WriteTaskAttr("current", "test_u:test_r:test_inherit_child_no_use_fd_t:s0");
    ASSERT_TRUE(transition_result.is_ok()) << "Failed to transition dynamically";

    // Verify that the FD is still valid.
    EXPECT_THAT(fcntl(fd.get(), F_GETFD), SyscallSucceeds());

    // Verify that the FD was not remapped to the null inode.
    const fbl::unique_fd null_fd(open("/sys/fs/selinux/null", O_RDONLY));
    ASSERT_TRUE(null_fd.is_valid());
    EXPECT_THAT(IsSameInode(fd.get(), null_fd.get()), SyscallResultIsOk(false));

    // Verify that the FD is not accessible.
    // We try to read from it. If SELinux revalidates on use or Starnix revokes access, this should
    // fail.
    char buf[1];
    EXPECT_THAT(read(fd.get(), buf, 1), SyscallFailsWithErrno(EACCES));
  }));
}

void RunItimerRealTest(std::string_view child_context, bool expect_reset) {
  constexpr char kParentSecurityContext[] = "test_u:test_r:test_inherit_parent_t:s0";

  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs(kParentSecurityContext, [&] {
    struct itimerval parent_val = {};
    parent_val.it_value.tv_sec = 1000000;
    ASSERT_THAT(setitimer(ITIMER_REAL, &parent_val, nullptr), SyscallSucceeds());

    SAFE_SYSCALL(ExecTestBinary("is_itimer_real_reset_bin", child_context,
                                {std::to_string(int(expect_reset))}));
  }));
}

// When the `siginh` permission is denied, the parent's ITIMER_REAL is reset during `exec`.
TEST(InheritTest, SiginhDeniedItimerRealReset) {
  RunItimerRealTest("test_u:test_r:test_inherit_child_no_siginh_t:s0", /*expect_reset=*/true);
}

// When the `siginh` permission is allowed, the parent's ITIMER_REAL is preserved across `exec`.
TEST(InheritTest, SiginhAllowedItimerRealInherited) {
  RunItimerRealTest("test_u:test_r:test_inherit_child_allow_siginh_t:s0", /*expect_reset=*/false);
}

void RunPendingSignalsTest(std::string_view child_context, int signal, bool expect_inherited) {
  constexpr char kParentSecurityContext[] = "test_u:test_r:test_inherit_parent_t:s0";

  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs(kParentSecurityContext, [&] {
    sigset_t blocked_signals;
    sigemptyset(&blocked_signals);
    ASSERT_THAT(sigaddset(&blocked_signals, signal), SyscallSucceeds());
    ASSERT_THAT(sigprocmask(SIG_BLOCK, &blocked_signals, nullptr), SyscallSucceeds());
    ASSERT_THAT(raise(signal), SyscallSucceeds());

    if (expect_inherited) {
      SAFE_SYSCALL(
          ExecTestBinary("has_pending_signals_bin", child_context, {std::to_string(signal)}));
    } else {
      SAFE_SYSCALL(ExecTestBinary("has_pending_signals_bin", child_context));
    }
  }));
}

// When the `siginh` permission is denied, the parent's pending non-fatal signals are cleared during
// `exec`.
TEST(InheritTest, SiginhDeniedPendingNonFatalSignalsCleared) {
  RunPendingSignalsTest("test_u:test_r:test_inherit_child_no_siginh_t:s0", SIGCONT,
                        /*expect_inherited=*/false);
}

// When the `siginh` permission is denied, the parent's pending fatal signals are cleared during
// `exec`.
TEST(InheritTest, SiginhDeniedPendingFatalSignalsCleared) {
  RunPendingSignalsTest("test_u:test_r:test_inherit_child_no_siginh_t:s0", SIGABRT,
                        /*expect_inherited=*/false);
}

// When the `siginh` permission is allowed, the parent's pending signals are preserved across
// `exec`.
TEST(InheritTest, SiginhAllowedPendingSignalsInherited) {
  RunPendingSignalsTest("test_u:test_r:test_inherit_child_allow_siginh_t:s0", SIGCONT,
                        /*expect_inherited=*/true);
}

void RunBlockedSignalsTest(std::string_view child_context, bool expect_inherited) {
  constexpr char kParentSecurityContext[] = "test_u:test_r:test_inherit_parent_t:s0";

  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs(kParentSecurityContext, [&] {
    sigset_t blocked_signals;
    sigemptyset(&blocked_signals);
    ASSERT_THAT(sigaddset(&blocked_signals, SIGCONT), SyscallSucceeds());
    ASSERT_THAT(sigprocmask(SIG_BLOCK, &blocked_signals, nullptr), SyscallSucceeds());

    if (expect_inherited) {
      SAFE_SYSCALL(
          ExecTestBinary("has_blocked_signals_bin", child_context, {std::to_string(SIGCONT)}));
    } else {
      SAFE_SYSCALL(ExecTestBinary("has_blocked_signals_bin", child_context));
    }
  }));
}

// When the `siginh` permission is denied, the signal mask is cleared during `exec`.
TEST(InheritTest, SiginhDeniedSignalMaskReset) {
  RunBlockedSignalsTest("test_u:test_r:test_inherit_child_no_siginh_t:s0",
                        /*expect_inherited=*/false);
}

// When the `siginh` permission is allowed, the signal mask is inherited during `exec`.
TEST(InheritTest, SiginhAllowedSignalMaskInherited) {
  RunBlockedSignalsTest("test_u:test_r:test_inherit_child_allow_siginh_t:s0",
                        /*expect_inherited=*/true);
}

void RunIgnoredSignalsTest(std::string_view child_context, bool expect_inherited) {
  constexpr char kParentSecurityContext[] = "test_u:test_r:test_inherit_parent_t:s0";

  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs(kParentSecurityContext, [&] {
    struct sigaction action = {};
    action.sa_handler = SIG_IGN;
    ASSERT_THAT(sigaction(SIGCONT, &action, nullptr), SyscallSucceeds());

    if (expect_inherited) {
      SAFE_SYSCALL(
          ExecTestBinary("has_ignored_signals_bin", child_context, {std::to_string(SIGCONT)}));
    } else {
      SAFE_SYSCALL(ExecTestBinary("has_ignored_signals_bin", child_context));
    }
  }));
}

// When the `siginh` permission is denied, signal dispositions are reset to the default during
// `exec`.
TEST(InheritTest, SiginhDeniedSignalDispositionsReset) {
  RunIgnoredSignalsTest("test_u:test_r:test_inherit_child_no_siginh_t:s0",
                        /*expect_inherited=*/false);
}

// When the `siginh` permission is allowed, dispositions for ignored signals are inherited
// across `exec`. (Any dispositions other than `SIG_IGN` or `SIG_DFL` are assumed to have
// been reset to the default at an earlier point in `exec`.)
TEST(InheritTest, SiginhAllowedIgnoredSignalDispositionsInherited) {
  RunIgnoredSignalsTest("test_u:test_r:test_inherit_child_allow_siginh_t:s0",
                        /*expect_inherited=*/true);
}

void RunRlimitinhTest(std::string_view child_context, bool expect_reset) {
  constexpr char kParentSecurityContext[] = "test_u:test_r:test_inherit_parent_t:s0";
  constexpr rlim_t kParentSoftRlimitValue = 12345;
  constexpr rlim_t kParentHardRlimitValue = 67890;

  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs(kParentSecurityContext, [&] {
    struct rlimit prev_rlim = {};
    ASSERT_THAT(getrlimit(RLIMIT_FSIZE, &prev_rlim), SyscallSucceeds());
    ASSERT_GE(prev_rlim.rlim_max, kParentHardRlimitValue);

    struct rlimit rlim = {.rlim_cur = kParentSoftRlimitValue, .rlim_max = kParentHardRlimitValue};
    ASSERT_THAT(setrlimit(RLIMIT_FSIZE, &rlim), SyscallSucceeds());

    SAFE_SYSCALL(
        ExecTestBinary("is_soft_rlimit_reset_bin", child_context,
                       {std::to_string(int(expect_reset)), std::to_string(kParentSoftRlimitValue),
                        std::to_string(kParentHardRlimitValue)}));
  }));
}

// When the `rlimitinh` permission is denied, the parent's soft resource limits are reset during
// `exec`.
//
// Check this for `RLIMIT_FSIZE` as a representative example where there is some leeway to
// change the limits for testing purposes without interfering with the child program's execution.
TEST(InheritTest, RlimitinhDeniedSoftRlimitReset) {
  RunRlimitinhTest("test_u:test_r:test_inherit_child_no_rlimitinh_t:s0", /*expect_reset=*/true);
}

// When the `rlimitinh` permission is allowed, the parent's resource limits are preserved across
// `exec`.
//
// Check this for `RLIMIT_FSIZE` as a representative example where there is some leeway to
// change the limits for testing purposes without interfering with the child program's execution.
TEST(InheritTest, RlimitinhAllowedRlimitsInherited) {
  RunRlimitinhTest("test_u:test_r:test_inherit_child_allow_rlimitinh_t:s0",
                   /*expect_reset=*/false);
}

// When the `noatsecure` permission is denied and the security domain is changing
// during exec, the `AT_SECURE` entry is set in the executable's auxiliary vector and
// `pdeath_signal` is cleared.
TEST(InheritTest, NoAtSecureDenied) {
  constexpr char kParentSecurityContext[] = "test_u:test_r:test_inherit_parent_t:s0";
  constexpr char kChildSecurityContext[] = "test_u:test_r:test_inherit_child_deny_noatsecure_t:s0";

  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs(kParentSecurityContext, [&] {
    ASSERT_THAT(prctl(PR_SET_PDEATHSIG, SIGUSR1), SyscallSucceeds());
    SAFE_SYSCALL(ExecTestBinary("is_at_secure_set_bin", kChildSecurityContext,
                                {std::to_string(int(true)), std::to_string(0)}));
  }));
}

// When `noatsecure` is denied on a domain transition, `AT_SECURE` is set in the auxiliary vector,
// but ambient capabilities are preserved across `execve`.
TEST(InheritTest, NoAtSecureDeniedPreservesAmbientCapabilities) {
  constexpr char kParentSecurityContext[] = "test_u:test_r:test_inherit_parent_t:s0";
  constexpr char kChildSecurityContext[] = "test_u:test_r:test_inherit_child_deny_noatsecure_t:s0";

  auto enforce = ScopedEnforcement::SetEnforcing();

  test_helper::ForkHelper fork_helper;
  fork_helper.RunInForkedProcess([&] {
    __user_cap_header_struct header = {.version = _LINUX_CAPABILITY_VERSION_3, .pid = 0};
    std::array<__user_cap_data_struct, _LINUX_CAPABILITY_U32S_3> caps = {};
    SAFE_SYSCALL(syscall(SYS_capget, &header, caps.data()));
    caps[CAP_TO_INDEX(CAP_CHOWN)].inheritable |= CAP_TO_MASK(CAP_CHOWN);
    SAFE_SYSCALL(syscall(SYS_capset, &header, caps.data()));
    SAFE_SYSCALL(prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_RAISE, CAP_CHOWN, 0, 0));
    ASSERT_EQ(SAFE_SYSCALL(prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_IS_SET, CAP_CHOWN, 0, 0)), 1);

    ASSERT_TRUE(WriteTaskAttr("current", kParentSecurityContext).is_ok());
    SAFE_SYSCALL(ExecTestBinary("has_ambient_capabilities_bin", kChildSecurityContext,
                                {std::to_string(CAP_CHOWN)}));
  });
  ASSERT_TRUE(fork_helper.WaitForChildren());
}

// When the security domain does not change during exec, the `noatsecure` permission is not
// checked, the `AT_SECURE` entry is not set in the executable's auxiliary vector, and
// `pdeath_signal` is preserved.
TEST(InheritTest, NoAtSecureDeniedSameDomain) {
  constexpr char kConstantSecurityContext[] = "test_u:test_r:test_inherit_constant_t:s0";

  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs(kConstantSecurityContext, [&] {
    ASSERT_THAT(prctl(PR_SET_PDEATHSIG, SIGUSR1), SyscallSucceeds());
    SAFE_SYSCALL(ExecTestBinary("is_at_secure_set_bin", /*exec_context=*/std::nullopt,
                                {std::to_string(int(false)), std::to_string(SIGUSR1)}));
  }));
}

// When the `noatsecure` permission is allowed and the security domain is changing
// during exec, the AT_SECURE entry is not set in the executable's auxiliary vector,
// but `pdeath_signal` is still cleared.
TEST(InheritTest, NoAtSecureAllowed) {
  constexpr char kParentSecurityContext[] = "test_u:test_r:test_inherit_parent_t:s0";
  constexpr char kChildSecurityContext[] = "test_u:test_r:test_inherit_child_allow_noatsecure_t:s0";

  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs(kParentSecurityContext, [&] {
    ASSERT_THAT(prctl(PR_SET_PDEATHSIG, SIGUSR1), SyscallSucceeds());
    SAFE_SYSCALL(ExecTestBinary("is_at_secure_set_bin", kChildSecurityContext,
                                {std::to_string(int(false)), std::to_string(0)}));
  }));
}

class InheritShareTest : public testing::TestWithParam<bool> {};

// When a process shares filesystem context (via `CLONE_FS`), `exec` requires the `share`
// permission for the post-exec domain and fails with `EPERM` if denied.
TEST_P(InheritShareTest, ShareWithCloneFs) {
  constexpr char kParentSecurityContext[] = "test_u:test_r:test_inherit_parent_t:s0";
  const bool allow_share = GetParam();
  const char* child_context = allow_share ? "test_u:test_r:test_inherit_child_allow_share_t:s0"
                                          : "test_u:test_r:test_inherit_child_no_share_t:s0";

  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs(kParentSecurityContext, [&] {
    test_helper::CloneHelper clone_helper;
    test_helper::ForkHelper fork_helper;
    clone_helper.runInClonedChild(CLONE_FS | SIGCHLD, [&] {
      if (allow_share) {
        SAFE_SYSCALL(ExecTestBinary("true_bin", child_context));
      } else {
        EXPECT_THAT(ExecTestBinary("true_bin", child_context), SyscallFailsWithErrno(EPERM));
      }
    });
  }));
}

INSTANTIATE_TEST_SUITE_P(InheritTest, InheritShareTest, ::testing::Bool(),
                         [](const testing::TestParamInfo<bool>& info) {
                           return info.param ? "Allowed" : "Denied";
                         });

// Creates a temporary `#!` script and ELF interpreter labeled for script transition testing.
void PrepareScriptTest(const test_helper::ScopedTempDir& temp_dir, std::string* script_path) {
  constexpr char kInterpreterFileLabel[] = "test_u:object_r:test_inherit_interp_file_t:s0";
  constexpr char kScriptLabel[] = "test_u:object_r:test_inherit_script_file_t:s0";

  const std::string is_current_domain_bin_path = PathForExec("is_current_domain_bin");
  const std::string interpreter_path = temp_dir.path() + "/interpreter";
  std::string interpreter_content;
  ASSERT_TRUE(files::ReadFileToString(is_current_domain_bin_path, &interpreter_content));
  ASSERT_TRUE(files::WriteFile(interpreter_path, interpreter_content));
  ASSERT_THAT(chmod(interpreter_path.c_str(), 0755), SyscallSucceeds());
  ASSERT_TRUE(SetLabel(interpreter_path, kInterpreterFileLabel).is_ok());

  *script_path = temp_dir.path() + "/script.sh";
  std::string script_content = "#!" + interpreter_path + "\n";
  ASSERT_TRUE(files::WriteFile(*script_path, script_content));
  ASSERT_THAT(chmod(script_path->c_str(), 0755), SyscallSucceeds());
  ASSERT_TRUE(SetLabel(*script_path, kScriptLabel).is_ok());
}

// Verifies that executing a `#!` script transitions to the domain determined by the script's
// label rather than the interpreter's label.
TEST(InheritTest, ExecveScriptTransition) {
  constexpr char kInitialTaskContext[] = "test_u:test_r:test_inherit_parent_t:s0";
  constexpr char kExpectedPostExecContext[] = "test_u:test_r:test_inherit_script_target_t:s0";

  auto enforce = ScopedEnforcement::SetEnforcing();
  test_helper::ScopedTempDir temp_dir;

  std::string script_path;
  ASSERT_NO_FATAL_FAILURE(PrepareScriptTest(temp_dir, &script_path));

  ASSERT_TRUE(RunSubprocessAs(kInitialTaskContext, [&] {
    char* const argv[] = {const_cast<char*>(script_path.c_str()),
                          const_cast<char*>(kExpectedPostExecContext), nullptr};
    char* const envp[] = {nullptr};

    SAFE_SYSCALL(execve(script_path.c_str(), argv, envp));
  }));
}

void ExpectExecDeniedWithSigsegv(void (*prepare)(const test_helper::ScopedTempDir&, std::string*),
                                 std::string_view child_context) {
  constexpr char kInitialTaskContext[] = "test_u:test_r:test_inherit_parent_t:s0";

  auto enforce = ScopedEnforcement::SetEnforcing();
  test_helper::ScopedTempDir temp_dir;

  std::string executable_path;
  ASSERT_NO_FATAL_FAILURE(prepare(temp_dir, &executable_path));

  test_helper::ForkHelper fork_helper;
  fork_helper.ExpectSignal(SIGSEGV);

  RunInForkedProcessWithLabel(fork_helper, kInitialTaskContext, [&] {
    SAFE_SYSCALL(chdir(temp_dir.path().c_str()));
    ASSERT_THAT(WriteTaskAttr("exec", child_context), SyscallResultIsOk());
    char* const argv[] = {const_cast<char*>(executable_path.c_str()), nullptr};
    char* const envp[] = {nullptr};

    SAFE_SYSCALL(execve(executable_path.c_str(), argv, envp));
  });

  ASSERT_TRUE(fork_helper.WaitForChildren());
}

// Verifies that denying the target domain `file { execute }` on the script interpreter terminates
// the process with `SIGSEGV`.
TEST(InheritTest, ExecveScriptInterpreterExecuteDenied) {
  ExpectExecDeniedWithSigsegv(PrepareScriptTest,
                              "test_u:test_r:test_inherit_script_no_interp_exec_t:s0");
}

// Verifies that denying the target domain `file { read }` on the script interpreter terminates
// the process with `SIGSEGV`.
TEST(InheritTest, ExecveScriptInterpreterReadDenied) {
  ExpectExecDeniedWithSigsegv(PrepareScriptTest,
                              "test_u:test_r:test_inherit_script_no_interp_read_t:s0");
}

// Verifies that denying the target domain `file { map }` on the script interpreter terminates
// the process with `SIGSEGV`.
TEST(InheritTest, ExecveScriptInterpreterMapDenied) {
  ExpectExecDeniedWithSigsegv(PrepareScriptTest,
                              "test_u:test_r:test_inherit_script_no_interp_map_t:s0");
}

// Verifies that denying the calling domain `file { execute }` on the script interpreter causes
// `execve` to fail with `EACCES` before credentials commit.
TEST(InheritTest, ExecveScriptCallerExecuteDenied) {
  constexpr char kCallerTaskContext[] = "test_u:test_r:test_inherit_parent_no_interp_exec_t:s0";

  auto enforce = ScopedEnforcement::SetEnforcing();
  test_helper::ScopedTempDir temp_dir;

  std::string script_path;
  ASSERT_NO_FATAL_FAILURE(PrepareScriptTest(temp_dir, &script_path));

  ASSERT_TRUE(RunSubprocessAs(kCallerTaskContext, [&] {
    char* const argv[] = {const_cast<char*>(script_path.c_str()), nullptr};
    char* const envp[] = {nullptr};

    EXPECT_THAT(execve(script_path.c_str(), argv, envp), SyscallFailsWithErrno(EACCES));
  }));
}

// Creates a temporary ELF executable and custom PT_INTERP linker labeled for testing.
void PrepareCustomPtInterpTest(const test_helper::ScopedTempDir& temp_dir,
                               std::string* executable_path) {
  constexpr char kInterpreterFileLabel[] = "test_u:object_r:test_inherit_interp_file_t:s0";
  constexpr char kExecutableLabel[] = "test_u:object_r:test_inherit_custom_interp_exec_file_t:s0";

  const std::string dynamic_linker_path = test_helper::GetSystemDynamicLinkerPath();
  ASSERT_FALSE(dynamic_linker_path.empty());
  std::string dynamic_linker_content;
  ASSERT_TRUE(files::ReadFileToString(dynamic_linker_path, &dynamic_linker_content))
      << dynamic_linker_path;

  const std::string interp_path = temp_dir.path() + "/test_interp";
  ASSERT_TRUE(files::WriteFile(interp_path, dynamic_linker_content));
  ASSERT_THAT(chmod(interp_path.c_str(), 0755), SyscallSucceeds());
  ASSERT_TRUE(SetLabel(interp_path, kInterpreterFileLabel).is_ok());

  const std::string custom_bin_src = PathForExec("is_current_domain_custom_interp_bin");
  std::string custom_bin_content;
  ASSERT_TRUE(files::ReadFileToString(custom_bin_src, &custom_bin_content)) << custom_bin_src;

  *executable_path = temp_dir.path() + "/custom_bin";
  ASSERT_TRUE(files::WriteFile(*executable_path, custom_bin_content));
  ASSERT_THAT(chmod(executable_path->c_str(), 0755), SyscallSucceeds());
  ASSERT_TRUE(SetLabel(*executable_path, kExecutableLabel).is_ok());
}

// Verifies that executing an ELF binary with a custom `PT_INTERP` transitions to the domain
// determined by the main executable's label rather than the interpreter's label.
TEST(InheritTest, ExecvePtInterpTransition) {
  constexpr char kInitialTaskContext[] = "test_u:test_r:test_inherit_parent_t:s0";
  constexpr char kExpectedPostExecContext[] = "test_u:test_r:test_inherit_script_target_t:s0";

  auto enforce = ScopedEnforcement::SetEnforcing();
  test_helper::ScopedTempDir temp_dir;

  std::string executable_path;
  ASSERT_NO_FATAL_FAILURE(PrepareCustomPtInterpTest(temp_dir, &executable_path));

  ASSERT_TRUE(RunSubprocessAs(kInitialTaskContext, [&] {
    SAFE_SYSCALL(chdir(temp_dir.path().c_str()));
    char* const argv[] = {const_cast<char*>(executable_path.c_str()),
                          const_cast<char*>(kExpectedPostExecContext), nullptr};
    char* const envp[] = {nullptr};

    SAFE_SYSCALL(execve(executable_path.c_str(), argv, envp));
  }));
}

// Verifies that denying the calling domain `file { execute }` on `PT_INTERP` causes `execve` to
// fail with `EACCES` before credentials commit.
TEST(InheritTest, ExecvePtInterpCallerExecuteDenied) {
  constexpr char kCallerTaskContext[] = "test_u:test_r:test_inherit_parent_no_interp_exec_t:s0";

  auto enforce = ScopedEnforcement::SetEnforcing();
  test_helper::ScopedTempDir temp_dir;

  std::string executable_path;
  ASSERT_NO_FATAL_FAILURE(PrepareCustomPtInterpTest(temp_dir, &executable_path));

  ASSERT_TRUE(RunSubprocessAs(kCallerTaskContext, [&] {
    SAFE_SYSCALL(chdir(temp_dir.path().c_str()));
    char* const argv[] = {const_cast<char*>(executable_path.c_str()), nullptr};
    char* const envp[] = {nullptr};

    EXPECT_THAT(execve(executable_path.c_str(), argv, envp), SyscallFailsWithErrno(EACCES));
  }));
}

// Verifies that denying the target domain `file { execute }` on `PT_INTERP` terminates the
// process with `SIGSEGV`.
TEST(InheritTest, ExecvePtInterpTargetExecuteDenied) {
  ExpectExecDeniedWithSigsegv(PrepareCustomPtInterpTest,
                              "test_u:test_r:test_inherit_script_no_interp_exec_t:s0");
}

// Verifies that denying the target domain `file { read }` on `PT_INTERP` terminates the
// process with `SIGSEGV`.
TEST(InheritTest, ExecvePtInterpTargetReadDenied) {
  ExpectExecDeniedWithSigsegv(PrepareCustomPtInterpTest,
                              "test_u:test_r:test_inherit_script_no_interp_read_t:s0");
}

// Verifies that denying the target domain `file { map }` on `PT_INTERP` terminates the
// process with `SIGSEGV`.
TEST(InheritTest, ExecvePtInterpTargetMapDenied) {
  ExpectExecDeniedWithSigsegv(PrepareCustomPtInterpTest,
                              "test_u:test_r:test_inherit_script_no_interp_map_t:s0");
}

}  // namespace
