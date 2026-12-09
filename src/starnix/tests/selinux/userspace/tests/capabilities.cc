// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fcntl.h>
#include <grp.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <unistd.h>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>
#include <linux/capability.h>
#include <linux/securebits.h>

#include "src/starnix/tests/selinux/userspace/util.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

extern std::string GetTestPolicyName() { return "capabilities_policy"; }

namespace {

/// Returns a header and data struct of the type required by `capget` and `capset`
/// populated with the Linux capability version preferred by Starnix.
/// The caps are properly zeroed out.
std::pair<__user_cap_header_struct, std::array<__user_cap_data_struct, _LINUX_CAPABILITY_U32S_3>>
NewCapStructs() {
  __user_cap_header_struct header = {.version = _LINUX_CAPABILITY_VERSION_3};
  std::array<__user_cap_data_struct, _LINUX_CAPABILITY_U32S_3> caps = {};
  return {header, caps};
}

/// When the `getcap` process class permission is granted, the `capget` syscall succeeds
/// when the header is valid and the user data argument is non-null.
TEST(CapabilitiesTest, GetCapAllowed) {
  constexpr char kTestSecurityContext[] = "test_u:test_r:test_capabilities_allow_getcap_self_t:s0";

  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs(kTestSecurityContext, [&] {
    auto [header, caps] = NewCapStructs();
    EXPECT_THAT(syscall(SYS_capget, &header, caps.data()), SyscallSucceeds());
  }));
}

/// When the `getcap` process class permission is denied, the `capget` syscall fails
/// with `EACCES` when the header is valid and the user data argument is non-null.
TEST(CapabilitiesTest, GetCapDenied) {
  constexpr char kTestSecurityContext[] = "test_u:test_r:test_capabilities_deny_getcap_self_t:s0";

  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs(kTestSecurityContext, [&] {
    auto [header, caps] = NewCapStructs();
    EXPECT_THAT(syscall(SYS_capget, &header, caps.data()), SyscallFailsWithErrno(EACCES));
  }));
}

/// When the `getcap` process class permission is denied, the `capget` syscall succeeds
/// when the header is valid and the user data argument is null. The syscall returns
/// without checking the `getcap` permission.
TEST(CapabilitiesTest, GetCapDeniedNullData) {
  constexpr char kTestSecurityContext[] = "test_u:test_r:test_capabilities_deny_getcap_self_t:s0";

  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs(kTestSecurityContext, [&] {
    auto [header, _] = NewCapStructs();
    EXPECT_THAT(syscall(SYS_capget, &header, NULL), SyscallSucceeds());
  }));
}

/// When the `getcap` process class permission is denied, the `capget` syscall fails
/// with `EINVAL` when the provided header struct contains an invalid capability version
/// and the user data argument is non-null. The syscall returns without checking the
/// `getcap` permission.
TEST(CapabilitiesTest, GetCapDeniedInvalidVersion) {
  constexpr char kTestSecurityContext[] = "test_u:test_r:test_capabilities_deny_getcap_self_t:s0";

  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs(kTestSecurityContext, [&] {
    auto [header, caps] = NewCapStructs();
    header.version = 0;
    EXPECT_THAT(syscall(SYS_capget, &header, caps.data()), SyscallFailsWithErrno(EINVAL));
  }));
}

/// When the `getcap` process class permission is denied, the `capget` syscall fails
/// with `EINVAL` when the provided header struct contains an invalid PID and the
/// arguments are otherwise valid. The syscall returns without checking the `getcap`
/// permission.
TEST(CapabilitiesTest, GetCapDeniedInvalidPid) {
  constexpr char kTestSecurityContext[] = "test_u:test_r:test_capabilities_deny_getcap_self_t:s0";

  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs(kTestSecurityContext, [&] {
    auto [header, caps] = NewCapStructs();
    header.pid = -1;
    EXPECT_THAT(syscall(SYS_capget, &header, caps.data()), SyscallFailsWithErrno(EINVAL));
  }));
}

/// When the `setcap` process class permission is granted, the `capset` syscall succeeds.
TEST(CapabilitiesTest, SetCapAllowed) {
  constexpr char kTestSecurityContext[] = "test_u:test_r:test_capabilities_allow_setcap_self_t:s0";

  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs(kTestSecurityContext, [&] {
    auto [header, caps] = NewCapStructs();
    // Attempt to drop all capabilities.
    caps.fill({0, 0, 0});
    EXPECT_THAT(syscall(SYS_capset, &header, caps.data()), SyscallSucceeds());
  }));
}

/// When the `setcap` process class permission is denied, the `capset` syscall fails
/// with `EACCES` when the provided arguments are valid.
TEST(CapabilitiesTest, SetCapDenied) {
  constexpr char kTestSecurityContext[] = "test_u:test_r:test_capabilities_deny_setcap_self_t:s0";

  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs(kTestSecurityContext, [&] {
    auto [header, caps] = NewCapStructs();
    // Attempt to drop all capabilities.
    EXPECT_THAT(syscall(SYS_capset, &header, caps.data()), SyscallFailsWithErrno(EACCES));
  }));
}

/// When the `setcap` process class permission is denied, the `capset` syscall fails
/// with `EFAULT` when the user data argument is null and the header is valid. The
/// syscall returns without checking the `setcap` permission.
TEST(CapabilitiesTest, SetCapDeniedNullData) {
  constexpr char kTestSecurityContext[] = "test_u:test_r:test_capabilities_deny_setcap_self_t:s0";

  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs(kTestSecurityContext, [&] {
    auto [header, _] = NewCapStructs();
    EXPECT_THAT(syscall(SYS_capset, &header, NULL), SyscallFailsWithErrno(EFAULT));
  }));
}

/// When the `setcap` process class permission is denied, the `capset` syscall fails
/// with `EINVAL` when the provided header struct contains an invalid capability version.
/// The syscall returns without checking the `setcap` permission.
TEST(CapabilitiesTest, SetCapDeniedInvalidVersion) {
  constexpr char kTestSecurityContext[] = "test_u:test_r:test_capabilities_deny_setcap_self_t:s0";

  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs(kTestSecurityContext, [&] {
    auto [header, caps] = NewCapStructs();
    header.version = 0;
    // Attempt to drop all capabilities.
    EXPECT_THAT(syscall(SYS_capset, &header, caps.data()), SyscallFailsWithErrno(EINVAL));
  }));
}

/// When the `setcap` process class permission is denied, the `capset` syscall fails
/// with EPERM when the target PID is different from the caller's PID. The syscall
/// returns without checking the `setcap` permission.
TEST(CapabilitiesTest, SetCapDeniedDifferentPid) {
  constexpr char kTestSecurityContext[] = "test_u:test_r:test_capabilities_deny_setcap_self_t:s0";

  auto enforce = ScopedEnforcement::SetEnforcing();

  pid_t test_pid = getpid();

  ASSERT_TRUE(RunSubprocessAs(kTestSecurityContext, [&] {
    // Attempt to drop all capabilities for the parent process.
    auto [header, caps] = NewCapStructs();
    header.pid = test_pid;
    EXPECT_THAT(syscall(SYS_capset, &header, caps.data()), SyscallFailsWithErrno(EPERM));
  }));
}

/// When the `setcap` process class permission is denied, the `capset` syscall fails
/// with `EPERM` when the header is valid and the request attempts to add a capability
/// to the target's permitted set. The syscall returns without checking the `setcap`
/// permission.
TEST(CapabilitiesTest, SetCapDeniedExpandPermittedSet) {
  constexpr char kTestSecurityContext[] = "test_u:test_r:test_capabilities_deny_setcap_self_t:s0";

  ASSERT_TRUE(RunSubprocessAs(kTestSecurityContext, [&] {
    // Prepare for the test by dropping the `CAP_SYS_ADMIN` capability from the
    // effective and permitted sets while running SELinux in permissive mode.
    auto [header, caps] = NewCapStructs();
    ASSERT_THAT(syscall(SYS_capget, &header, caps.data()), SyscallSucceeds());
    caps[CAP_TO_INDEX(CAP_SYS_ADMIN)].effective &= ~CAP_TO_MASK(CAP_SYS_ADMIN);
    caps[CAP_TO_INDEX(CAP_SYS_ADMIN)].permitted &= ~CAP_TO_MASK(CAP_SYS_ADMIN);
    ASSERT_THAT(syscall(SYS_capset, &header, caps.data()), SyscallSucceeds());

    // Start enforcing SELinux permission checks.
    auto enforce = ScopedEnforcement::SetEnforcing();

    // Attempt to add the `CAP_SYS_ADMIN` capability back to the permitted set.
    caps[CAP_TO_INDEX(CAP_SYS_ADMIN)].effective |= CAP_TO_MASK(CAP_SYS_ADMIN);
    EXPECT_THAT(syscall(SYS_capset, &header, caps.data()), SyscallFailsWithErrno(EPERM));
  }));
}

constexpr char kFsetidFileLabel[] = "test_u:object_r:test_capabilities_fsetid_file_t:s0";
constexpr char kFownerWithFsetidContext[] =
    "test_u:test_r:test_capabilities_fowner_with_fsetid_t:s0";
constexpr char kFownerWithoutFsetidContext[] =
    "test_u:test_r:test_capabilities_fowner_without_fsetid_t:s0";

TEST(CapabilitiesTest, ChmodSgidSameOwnerDifferentGroup) {
  auto test_file = ScopedTempFDWithLabel(kFsetidFileLabel);
  ASSERT_THAT(fchown(test_file.fd(), 0, 1), SyscallSucceeds());

  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs(kFownerWithoutFsetidContext, [&] {
    ASSERT_THAT(fchmod(test_file.fd(), S_ISGID | S_IRWXU), SyscallSucceeds());
    struct stat st;
    ASSERT_THAT(fstat(test_file.fd(), &st), SyscallSucceeds());
    EXPECT_EQ(st.st_mode & S_ISGID, 0u);
  }));
  ASSERT_TRUE(RunSubprocessAs(kFownerWithFsetidContext, [&] {
    ASSERT_THAT(fchmod(test_file.fd(), S_ISGID | S_IRWXU), SyscallSucceeds());
    struct stat st;
    ASSERT_THAT(fstat(test_file.fd(), &st), SyscallSucceeds());
    EXPECT_EQ(st.st_mode & S_ISGID, static_cast<mode_t>(S_ISGID));
  }));
}

TEST(CapabilitiesTest, ChmodSgidDifferentOwnerAndGroup) {
  auto test_file = ScopedTempFDWithLabel(kFsetidFileLabel);
  ASSERT_THAT(fchown(test_file.fd(), 1, 1), SyscallSucceeds());

  auto enforce = ScopedEnforcement::SetEnforcing();

  // Caller (uid 0, gid 0) has CAP_FOWNER to chmod a file owned by uid 1,
  // but lacks CAP_FSETID while file gid is 1. chmod succeeds and clears S_ISGID.
  ASSERT_TRUE(RunSubprocessAs(kFownerWithoutFsetidContext, [&] {
    ASSERT_THAT(fchmod(test_file.fd(), S_ISGID | S_IRWXU), SyscallSucceeds());
    struct stat st;
    ASSERT_THAT(fstat(test_file.fd(), &st), SyscallSucceeds());
    EXPECT_EQ(st.st_mode & S_ISGID, 0u);
  }));

  // With both CAP_FOWNER and CAP_FSETID, S_ISGID is preserved.
  ASSERT_TRUE(RunSubprocessAs(kFownerWithFsetidContext, [&] {
    ASSERT_THAT(fchmod(test_file.fd(), S_ISGID | S_IRWXU), SyscallSucceeds());
    struct stat st;
    ASSERT_THAT(fstat(test_file.fd(), &st), SyscallSucceeds());
    EXPECT_EQ(st.st_mode & S_ISGID, static_cast<mode_t>(S_ISGID));
  }));
}

TEST(CapabilitiesTest, ChmodSgidChecksFsgid) {
  auto test_file = ScopedTempFDWithLabel(kFsetidFileLabel);
  ASSERT_THAT(fchown(test_file.fd(), 0, 1), SyscallSucceeds());

  auto enforce = ScopedEnforcement::SetEnforcing();

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    // Set fsgid to 1 while egid remains 0 before transitioning to the restricted domain.
    ASSERT_THAT(syscall(SYS_setfsgid, 1), SyscallSucceedsWithValue(0));
    ASSERT_EQ(getegid(), 0u);
    ASSERT_THAT(WriteTaskAttr("current", kFownerWithoutFsetidContext), SyscallResultIsOk());

    ASSERT_THAT(fchmod(test_file.fd(), S_ISGID | S_IRWXU), SyscallSucceeds());
    struct stat st;
    ASSERT_THAT(fstat(test_file.fd(), &st), SyscallSucceeds());
    EXPECT_EQ(st.st_mode & S_ISGID, static_cast<mode_t>(S_ISGID));
  });
  EXPECT_TRUE(helper.WaitForChildren());

  // The egid is not considered: with egid matching the file gid, but fsgid not matching it and no
  // supplementary groups, S_ISGID is stripped without CAP_FSETID.
  auto egid_test_file = ScopedTempFDWithLabel(kFsetidFileLabel);
  ASSERT_THAT(fchown(egid_test_file.fd(), 0, 0), SyscallSucceeds());

  helper.RunInForkedProcess([&] {
    ASSERT_THAT(setgroups(0, nullptr), SyscallSucceeds());
    ASSERT_THAT(syscall(SYS_setfsgid, 1), SyscallSucceedsWithValue(0));
    ASSERT_EQ(getegid(), 0u);
    ASSERT_THAT(WriteTaskAttr("current", kFownerWithoutFsetidContext), SyscallResultIsOk());

    // The fchmod call succeeds, but S_ISGID is stripped. The `fsetid` denial is also confirmed by
    // the audit log expectations.
    ASSERT_THAT(fchmod(egid_test_file.fd(), S_ISGID | S_IRWXU), SyscallSucceeds());
    struct stat st;
    ASSERT_THAT(fstat(egid_test_file.fd(), &st), SyscallSucceeds());
    EXPECT_EQ(st.st_mode & S_ISGID, 0u);
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST(CapabilitiesTest, CreateFileInSgidDirRequiresFsetid) {
  test_helper::ScopedTempDir temp_dir;
  ASSERT_FALSE(temp_dir.path().empty());
  ASSERT_THAT(chown(temp_dir.path().c_str(), 0, 1), SyscallSucceeds());
  ASSERT_THAT(chmod(temp_dir.path().c_str(), S_ISGID | S_IRWXU | S_IRWXG | S_IRWXO),
              SyscallSucceeds());

  auto enforce = ScopedEnforcement::SetEnforcing();

  auto check_create = [&](std::string_view context, std::string_view name, mode_t mode,
                          bool expect_sgid) {
    SCOPED_TRACE(name);
    ASSERT_TRUE(RunSubprocessAs(context, [&] {
      umask(0);
      std::string file_path = temp_dir.path() + "/" + std::string(name);
      fbl::unique_fd fd(open(file_path.c_str(), O_CREAT | O_RDWR, mode));
      ASSERT_THAT(fd.get(), SyscallSucceeds());
      struct stat st;
      ASSERT_THAT(fstat(fd.get(), &st), SyscallSucceeds());
      EXPECT_EQ(st.st_gid, 1u);
      EXPECT_EQ(st.st_mode & S_ISGID, expect_sgid ? static_cast<mode_t>(S_ISGID) : 0u);
    }));
  };

  // Creating a file with S_ISGID but without S_IXGRP (group execute) does not require CAP_FSETID.
  check_create(kFownerWithoutFsetidContext, "without_ixgrp", S_ISGID | S_IRWXU,
               /* expect_sgid = */ true);
  check_create(kFownerWithoutFsetidContext, "without_fsetid", S_ISGID | S_IRWXU | S_IXGRP,
               /* expect_sgid = */ false);
  check_create(kFownerWithFsetidContext, "with_fsetid", S_ISGID | S_IRWXU | S_IXGRP,
               /* expect_sgid = */ true);
}

/// Modifying a file with `S_ISUID` or `S_ISGID` (with `S_IXGRP`) checks and audits `CAP_FSETID`
/// before clearing the bits; modifying a file without them (including `S_ISGID` without `S_IXGRP`)
/// does not check `CAP_FSETID`.
TEST(CapabilitiesTest, ModifySuidFileAuditsFsetid) {
  auto test_file = ScopedTempFDWithLabel(kFsetidFileLabel);
  constexpr mode_t kSuidMode = S_ISUID | S_IRWXU;
  constexpr mode_t kSgidMode = S_ISGID | S_IRWXU | S_IXGRP;
  constexpr mode_t kNonExecSgidMode = S_ISGID | 0644;

  // Toggle `S_ISUID` on and off to clear any eager `HAS_NO_PRIVILEGES` fast-path flag so the
  // non-SUID/SGID modification below reaches the `has_suid_or_sgid_bits()` guard directly.
  ASSERT_THAT(fchmod(test_file.fd(), kSuidMode), SyscallSucceeds());
  ASSERT_THAT(fchmod(test_file.fd(), kNonExecSgidMode), SyscallSucceeds());

  auto enforce = ScopedEnforcement::SetEnforcing();

  // Modifying a file with `S_ISGID` without `S_IXGRP` must not check `CAP_FSETID` or clear
  // `S_ISGID`.
  ASSERT_TRUE(RunSubprocessAs(kFownerWithoutFsetidContext, [&] {
    EXPECT_THAT(write(test_file.fd(), "a", 1), SyscallSucceedsWithValue(1));
    EXPECT_THAT(ftruncate(test_file.fd(), 0), SyscallSucceeds());
  }));
  struct stat st{};
  ASSERT_THAT(fstat(test_file.fd(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_mode & static_cast<mode_t>(S_ISUID | S_ISGID), static_cast<mode_t>(S_ISGID));

  // `write()` retains `S_ISUID` with `CAP_FSETID` and clears it (auditing `fsetid`) without it.
  ASSERT_THAT(fchmod(test_file.fd(), kSuidMode), SyscallSucceeds());
  ASSERT_TRUE(RunSubprocessAs(kFownerWithFsetidContext, [&] {
    EXPECT_THAT(write(test_file.fd(), "b", 1), SyscallSucceedsWithValue(1));
  }));
  ASSERT_THAT(fstat(test_file.fd(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_mode & static_cast<mode_t>(S_ISUID), static_cast<mode_t>(S_ISUID));

  ASSERT_TRUE(RunSubprocessAs(kFownerWithoutFsetidContext, [&] {
    EXPECT_THAT(write(test_file.fd(), "c", 1), SyscallSucceedsWithValue(1));
  }));
  ASSERT_THAT(fstat(test_file.fd(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_mode & static_cast<mode_t>(S_ISUID), 0u);

  // `ftruncate()` retains `S_ISGID` (with `S_IXGRP`) with `CAP_FSETID` and clears it (auditing
  // `fsetid`) without it.
  ASSERT_THAT(fchmod(test_file.fd(), kSgidMode), SyscallSucceeds());
  ASSERT_TRUE(RunSubprocessAs(kFownerWithFsetidContext, [&] {
    EXPECT_THAT(ftruncate(test_file.fd(), 1), SyscallSucceeds());
  }));
  ASSERT_THAT(fstat(test_file.fd(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_mode & static_cast<mode_t>(S_ISGID), static_cast<mode_t>(S_ISGID));

  ASSERT_TRUE(RunSubprocessAs(kFownerWithoutFsetidContext, [&] {
    EXPECT_THAT(ftruncate(test_file.fd(), 0), SyscallSucceeds());
  }));
  ASSERT_THAT(fstat(test_file.fd(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_mode & static_cast<mode_t>(S_ISGID), 0u);
}

/// `PR_SET_SECUREBITS` checks `CAP_SETPCAP` directly without invoking SELinux `capability { setpcap
/// }`.
TEST(CapabilitiesTest, PrctlSetSecurebitsDoesNotCheckSetpcap) {
  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_capabilities_deny_setpcap_t:s0", [&] {
    EXPECT_THAT(prctl(PR_SET_SECUREBITS, SECBIT_KEEP_CAPS, 0, 0, 0), SyscallSucceeds());
  }));
}

class PrctlCapbsetDropTest : public ::testing::TestWithParam<bool> {};

/// When `capability { setpcap }` is granted, `PR_CAPBSET_DROP` succeeds; when denied, it fails
/// with `EPERM`.
TEST_P(PrctlCapbsetDropTest, Drop) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  const bool allowed = GetParam();
  const char* domain = allowed ? "test_u:test_r:test_capabilities_allow_setpcap_t:s0"
                               : "test_u:test_r:test_capabilities_deny_setpcap_t:s0";

  ASSERT_TRUE(RunSubprocessAs(domain, [allowed] {
    EXPECT_THAT(prctl(PR_CAPBSET_DROP, CAP_CHOWN, 0, 0, 0),
                SyscallSucceedsOrFailsWithErrno(allowed, EPERM));
  }));
}

INSTANTIATE_TEST_SUITE_P(CapabilitiesTest, PrctlCapbsetDropTest, ::testing::Bool(),
                         [](const ::testing::TestParamInfo<bool>& info) {
                           return info.param ? "Allowed" : "Denied";
                         });

class SetTimeOfDayTest : public ::testing::TestWithParam<bool> {};

/// When `capability { sys_time }` is granted, `settimeofday` passes capability checks and fails
/// with `EINVAL` on out-of-range timezone bounds; when denied, it fails with `EPERM` before
/// timezone bounds validation.
TEST_P(SetTimeOfDayTest, InvalidTimezone) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  const bool allowed = GetParam();
  const char* domain = allowed ? "test_u:test_r:test_capabilities_allow_sys_time_t:s0"
                               : "test_u:test_r:test_capabilities_deny_sys_time_t:s0";

  ASSERT_TRUE(RunSubprocessAs(domain, [allowed] {
    struct timezone bad_tz = {15 * 60 + 1, 0};
    EXPECT_THAT(syscall(SYS_settimeofday, nullptr, &bad_tz),
                SyscallFailsWithErrno(allowed ? EINVAL : EPERM));
  }));
}

INSTANTIATE_TEST_SUITE_P(CapabilitiesTest, SetTimeOfDayTest, ::testing::Bool(),
                         [](const ::testing::TestParamInfo<bool>& info) {
                           return info.param ? "Allowed" : "Denied";
                         });

/// `chown()` checks owner and group DAC permissions before falling back to audited `CAP_CHOWN`.
TEST(CapabilitiesTest, ChownAuditsCapChownOnlyWhenNeeded) {
  auto test_file = ScopedTempFDWithLabel(kFsetidFileLabel);
  ASSERT_THAT(fchown(test_file.fd(), 0, 1), SyscallSucceeds());

  auto enforce = ScopedEnforcement::SetEnforcing();

  // File owner specifying the file's existing UID/GID (even without membership in that group) or
  // changing GID to a group they belong to succeeds without checking `CAP_CHOWN`, while changing
  // GID to a non-member group requires `CAP_CHOWN` and emits a `chown` denial.
  test_helper::ForkHelper helper;
  helper.KillChildrenOnDestroy();
  helper.RunInForkedProcess([&] {
    ASSERT_THAT(setgroups(0, nullptr), SyscallSucceeds());
    ASSERT_THAT(WriteTaskAttr("current", "test_u:test_r:test_capabilities_deny_chown_t:s0"),
                SyscallResultIsOk());
    EXPECT_THAT(fchown(test_file.fd(), 0, 1), SyscallSucceeds());
    EXPECT_THAT(fchown(test_file.fd(), -1, 0), SyscallSucceeds());
    EXPECT_THAT(fchown(test_file.fd(), -1, 2), SyscallFailsWithErrno(EPERM));
  });
  EXPECT_TRUE(helper.WaitForChildren());

  // Changing the owner requires `CAP_CHOWN`; denying it fails with `EPERM` and emits a `chown`
  // denial (verified by audit expectations).
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_capabilities_deny_chown_t:s0", [&] {
    EXPECT_THAT(fchown(test_file.fd(), 1, -1), SyscallFailsWithErrno(EPERM));
  }));

  // With `capability { chown }` granted, changing the owner succeeds.
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_capabilities_allow_chown_t:s0", [&] {
    EXPECT_THAT(fchown(test_file.fd(), 1, -1), SyscallSucceeds());
  }));

  // On an ordinary (non-SUID/SGID) file owned by UID 1, a non-owner can call `fchown(-1, -1)`
  // without `CAP_CHOWN` or `CAP_FOWNER`, and can change UID with only `CAP_CHOWN` (no `CAP_FOWNER`
  // check or denial).
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_capabilities_deny_chown_t:s0", [&] {
    EXPECT_THAT(fchown(test_file.fd(), -1, -1), SyscallSucceeds());
  }));
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_capabilities_allow_chown_t:s0", [&] {
    EXPECT_THAT(fchown(test_file.fd(), 2, -1), SyscallSucceeds());
  }));
}

/// Clearing `S_ISUID` during `chown()` by a non-owner checks and audits `CAP_FOWNER` rather than
/// `CAP_CHOWN`.
TEST(CapabilitiesTest, ChownSuidFileAuditsCapFowner) {
  auto test_file = ScopedTempFDWithLabel(kFsetidFileLabel);
  ASSERT_THAT(fchown(test_file.fd(), 1, 0), SyscallSucceeds());
  ASSERT_THAT(fchmod(test_file.fd(), S_ISUID | S_IRWXU), SyscallSucceeds());

  auto enforce = ScopedEnforcement::SetEnforcing();

  // Without either `CAP_CHOWN` or `CAP_FOWNER`, specifying an explicit UID fails on `CAP_CHOWN`
  // first (emitting only a `chown` denial).
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_capabilities_deny_chown_t:s0", [&] {
    EXPECT_THAT(fchown(test_file.fd(), 2, -1), SyscallFailsWithErrno(EPERM));
  }));

  // `CAP_CHOWN` alone is insufficient for a non-owner to clear `S_ISUID`, for both `(-1, -1)` and
  // an explicit UID change; both fail with `EPERM` and emit an `fowner` denial.
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_capabilities_allow_chown_t:s0", [&] {
    EXPECT_THAT(fchown(test_file.fd(), -1, -1), SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(fchown(test_file.fd(), 2, -1), SyscallFailsWithErrno(EPERM));
  }));

  struct stat st{};
  ASSERT_THAT(fstat(test_file.fd(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_uid, 1u);
  EXPECT_NE(st.st_mode & S_ISUID, 0u);

  // `CAP_FOWNER` alone fails when specifying an explicit UID with `EPERM` (emitting a `chown`
  // denial), but allows `chown(-1, -1)` and clears `S_ISUID`.
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_capabilities_allow_fowner_t:s0", [&] {
    EXPECT_THAT(fchown(test_file.fd(), 1, -1), SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(fchown(test_file.fd(), -1, -1), SyscallSucceeds());
  }));

  ASSERT_THAT(fstat(test_file.fd(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_uid, 1u);
  EXPECT_EQ(st.st_mode & S_ISUID, 0u);

  // With both `CAP_CHOWN` and `CAP_FOWNER`, changing the owner of a SUID file succeeds and clears
  // `S_ISUID`.
  ASSERT_THAT(fchmod(test_file.fd(), S_ISUID | S_IRWXU), SyscallSucceeds());
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_capabilities_allow_chown_and_fowner_t:s0", [&] {
    EXPECT_THAT(fchown(test_file.fd(), 2, -1), SyscallSucceeds());
  }));

  ASSERT_THAT(fstat(test_file.fd(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_uid, 2u);
  EXPECT_EQ(st.st_mode & S_ISUID, 0u);
}

class MremapLockedIpcLockTest : public ::testing::TestWithParam<bool> {};

/// When growing a locked mapping exceeds `RLIMIT_MEMLOCK`, `mremap()` checks `CAP_IPC_LOCK`
/// (SELinux `capability { ipc_lock }`), succeeding when allowed and failing with `EAGAIN` when
/// denied.
TEST_P(MremapLockedIpcLockTest, ExceedsRlimit) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  const bool allowed = GetParam();
  const char* domain = allowed ? "test_u:test_r:test_capabilities_allow_ipc_lock_t:s0"
                               : "test_u:test_r:test_capabilities_deny_ipc_lock_t:s0";
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  ASSERT_TRUE(RunSubprocessAs(domain, [allowed, page_size] {
    struct rlimit rlim;
    ASSERT_THAT(getrlimit(RLIMIT_MEMLOCK, &rlim), SyscallSucceeds());
    ASSERT_GE(rlim.rlim_max, page_size);
    rlim.rlim_cur = page_size;
    ASSERT_THAT(setrlimit(RLIMIT_MEMLOCK, &rlim), SyscallSucceeds());

    auto mapping = test_helper::ScopedMMap::MMapAnon(page_size);
    ASSERT_THAT(mapping, SyscallResultIsOk());
    ASSERT_THAT(mlock(mapping->mapping(), page_size), SyscallSucceeds());

    void* remapped = mremap(mapping->mapping(), page_size, 2 * page_size, MREMAP_MAYMOVE);
    if (allowed) {
      ASSERT_NE(remapped, MAP_FAILED) << strerror(errno);
      EXPECT_THAT(munmap(remapped, 2 * page_size), SyscallSucceeds());
    } else {
      EXPECT_EQ(remapped, MAP_FAILED);
      EXPECT_EQ(errno, EAGAIN);
    }
  }));
}

INSTANTIATE_TEST_SUITE_P(CapabilitiesTest, MremapLockedIpcLockTest, ::testing::Bool(),
                         [](const ::testing::TestParamInfo<bool>& info) {
                           return info.param ? "Allowed" : "Denied";
                         });

// Growing a locked mapping within `RLIMIT_MEMLOCK` succeeds even when SELinux denies
// `capability { ipc_lock }`. Because Linux checks `CAP_IPC_LOCK` before falling back to
// `RLIMIT_MEMLOCK` in `mremap(2)`, Linux still emits an `ipc_lock` audit denial when the task
// holds `CAP_IPC_LOCK` in its effective capability set.
TEST(CapabilitiesTest, MremapLockedWithinRlimitSucceedsWithoutIpcLock) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_capabilities_deny_ipc_lock_t:s0", [page_size] {
    struct rlimit rlim;
    ASSERT_THAT(getrlimit(RLIMIT_MEMLOCK, &rlim), SyscallSucceeds());
    ASSERT_GE(rlim.rlim_max, 2 * page_size);
    rlim.rlim_cur = 2 * page_size;
    ASSERT_THAT(setrlimit(RLIMIT_MEMLOCK, &rlim), SyscallSucceeds());

    auto mapping = test_helper::ScopedMMap::MMapAnon(page_size);
    ASSERT_THAT(mapping, SyscallResultIsOk());
    ASSERT_THAT(mlock(mapping->mapping(), page_size), SyscallSucceeds());

    void* remapped = mremap(mapping->mapping(), page_size, 2 * page_size, MREMAP_MAYMOVE);
    ASSERT_NE(remapped, MAP_FAILED) << strerror(errno);
    EXPECT_THAT(munmap(remapped, 2 * page_size), SyscallSucceeds());
  }));
}

}  // namespace
