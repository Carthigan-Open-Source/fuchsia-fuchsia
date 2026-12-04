// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fcntl.h>
#include <lib/fit/defer.h>
#include <sys/stat.h>
#include <unistd.h>

#include <string_view>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>
#include <linux/capability.h>

#include "src/starnix/tests/selinux/userspace/util.h"
#include "src/starnix/tests/syscalls/cpp/capabilities_helper.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"

extern std::string GetTestPolicyName() { return "open_perms_policy"; }

namespace {
constexpr char kOpenPermsPolicyCap[] = "open_perms";
constexpr char kFileLabel[] = "test_u:object_r:test_open_perms_file_t:s0";
constexpr std::string_view kTestPayload = "0123456789abcdef";

void WriteTestPayload(int fd) {
  ASSERT_THAT(write(fd, kTestPayload.data(), kTestPayload.size()),
              SyscallSucceedsWithValue(static_cast<ssize_t>(kTestPayload.size())));
}

void CheckOpenPermission(std::string_view domain, int flags,
                         testing::Matcher<int> expected_result) {
  ASSERT_TRUE(IsPolicyCapSupported(kOpenPermsPolicyCap));
  auto test_file = ScopedTempFDWithLabel(kFileLabel);
  auto enforcing = ScopedEnforcement::SetEnforcing();

  EXPECT_TRUE(RunSubprocessAs(domain, [&]() {
    fbl::unique_fd fd(open(test_file.name().c_str(), flags));
    EXPECT_THAT(fd.get(), expected_result);
  }));
}

// Verify that open for read succeeds for a context with read and open permissions
// when the open_perms policy capability is enabled.
TEST(OpenPermsTest, ReadAllowed) {
  CheckOpenPermission("test_u:test_r:test_open_perms_allow_read_open_t:s0", O_RDONLY,
                      SyscallSucceeds());
}

// Verify that open for write succeeds for a context with write and open permissions
// when the open_perms policy capability is enabled.
TEST(OpenPermsTest, WriteAllowed) {
  CheckOpenPermission("test_u:test_r:test_open_perms_allow_write_open_t:s0", O_WRONLY,
                      SyscallSucceeds());
}

// Verify that open for read fails for a context with read permission, but without open
// permission, when the open_perms policy capability is enabled.
TEST(OpenPermsTest, ReadDenied) {
  CheckOpenPermission("test_u:test_r:test_open_perms_allow_read_deny_open_t:s0", O_RDONLY,
                      SyscallFailsWithErrno(EACCES));
}

// Verify that open for write fails for a context with write permission, but without open
// permission, when the open_perms policy capability is enabled.
TEST(OpenPermsTest, WriteDenied) {
  CheckOpenPermission("test_u:test_r:test_open_perms_allow_write_deny_open_t:s0", O_WRONLY,
                      SyscallFailsWithErrno(EACCES));
}

// Verify that open for read and write fails for a context with neither read nor write permission,
// and that both permissions are reported as denied.
TEST(OpenPermsTest, ReadWriteDenied) {
  CheckOpenPermission("test_u:test_r:test_open_perms_deny_read_write_t:s0", O_RDWR,
                      SyscallFailsWithErrno(EACCES));
}

// Verify that open with O_TRUNC fails with EACCES and leaves file size, contents, and SUID/SGID
// bits intact when write is granted but open is denied.
TEST(OpenPermsTest, OpenTruncDenied) {
  ASSERT_TRUE(IsPolicyCapSupported(kOpenPermsPolicyCap));
  auto test_file = ScopedTempFDWithLabel(kFileLabel);
  auto enforcing = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(test_file.is_valid());
  ASSERT_NO_FATAL_FAILURE(WriteTestPayload(test_file.fd()));
  ASSERT_THAT(fchmod(test_file.fd(), S_ISUID | S_ISGID | S_IRWXU | S_IXGRP), SyscallSucceeds());

  test_helper::UnsetCapability(CAP_FSETID);
  auto restore_cap = fit::defer([]() { test_helper::SetCapabilityEffective(CAP_FSETID); });

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_open_perms_allow_write_deny_open_t:s0", [&]() {
    EXPECT_THAT(open(test_file.name().c_str(), O_WRONLY | O_TRUNC), SyscallFailsWithErrno(EACCES));
  }));

  struct stat st{};
  ASSERT_THAT(fstat(test_file.fd(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_size, static_cast<off_t>(kTestPayload.size()));
  EXPECT_EQ(st.st_mode & static_cast<mode_t>(S_ISUID | S_ISGID),
            static_cast<mode_t>(S_ISUID | S_ISGID));
  EXPECT_EQ(ReadFile(test_file.name()), std::string(kTestPayload));
}

// Verify that path-based truncate() requires open permission when open_perms is enabled, leaving
// file size, contents, and SUID/SGID bits intact when open is denied.
TEST(OpenPermsTest, TruncateDenied) {
  ASSERT_TRUE(IsPolicyCapSupported(kOpenPermsPolicyCap));
  auto test_file = ScopedTempFDWithLabel(kFileLabel);
  auto enforcing = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(test_file.is_valid());
  ASSERT_NO_FATAL_FAILURE(WriteTestPayload(test_file.fd()));
  ASSERT_THAT(fchmod(test_file.fd(), S_ISUID | S_ISGID | S_IRWXU | S_IXGRP), SyscallSucceeds());

  test_helper::UnsetCapability(CAP_FSETID);
  auto restore_cap = fit::defer([]() { test_helper::SetCapabilityEffective(CAP_FSETID); });

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_open_perms_allow_write_deny_open_t:s0", [&]() {
    EXPECT_THAT(truncate(test_file.name().c_str(), 0), SyscallFailsWithErrno(EACCES));
  }));

  struct stat st{};
  ASSERT_THAT(fstat(test_file.fd(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_size, static_cast<off_t>(kTestPayload.size()));
  EXPECT_EQ(st.st_mode & static_cast<mode_t>(S_ISUID | S_ISGID),
            static_cast<mode_t>(S_ISUID | S_ISGID));
  EXPECT_EQ(ReadFile(test_file.name()), std::string(kTestPayload));
}

// Verify that ftruncate() on an already-open writable FD succeeds without open permission.
TEST(OpenPermsTest, FtruncateAllowedWithoutOpen) {
  ASSERT_TRUE(IsPolicyCapSupported(kOpenPermsPolicyCap));
  auto test_file = ScopedTempFDWithLabel(kFileLabel);
  auto enforcing = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(test_file.is_valid());
  ASSERT_NO_FATAL_FAILURE(WriteTestPayload(test_file.fd()));

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_open_perms_allow_write_deny_open_t:s0", [&]() {
    EXPECT_THAT(ftruncate(test_file.fd(), 0), SyscallSucceeds());
  }));

  struct stat st{};
  ASSERT_THAT(fstat(test_file.fd(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_size, 0);
}

}  // namespace
