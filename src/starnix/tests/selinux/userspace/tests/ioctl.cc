// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fcntl.h>
#include <net/if.h>
#include <netinet/in.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <unistd.h>

#include <string>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>
#include <linux/fs.h>

#include "src/starnix/tests/selinux/userspace/util.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"

extern std::string GetTestPolicyName() { return "ioctl_policy"; }

namespace {

constexpr char kTestFileSecurityContext[] = "test_u:object_r:test_ioctl_file_t:s0";

void CheckFileIoctl(std::string_view context, uint32_t request,
                    testing::Matcher<int> expected_result) {
  auto test_file = ScopedTempFDWithLabel(kTestFileSecurityContext);
  ASSERT_THAT(test_file.fd(), SyscallSucceeds());
  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs(context, [&] {
    size_t value = 0;
    EXPECT_THAT(ioctl(test_file.fd(), request, &value), expected_result);
  }));
}

/// Check that the `ioctl` permission is granted when it is allowed by the policy,
/// and ioctl extended permissions are not filtered.
TEST(IoctlTest, BasicCommandAllowed) {
  CheckFileIoctl("test_u:test_r:test_ioctl_allowed_t:s0", 0xabcd,
                 ::testing::Not(SyscallFailsWithErrno(EACCES)));
}

/// Check that the `ioctl` permission is denied when it is disallowed by the policy.
TEST(IoctlTest, BasicCommandDenied) {
  CheckFileIoctl("test_u:test_r:test_ioctl_denied_t:s0", 0xabcd, SyscallFailsWithErrno(EACCES));
}

/// Check that the `getattr` permission is granted when it is invoked by a special-cased
/// ioctl command, and is allowed by the policy.
TEST(IoctlTest, GetAttrCommandAllowed) {
  CheckFileIoctl("test_u:test_r:test_ioctl_figetbsz_allowed_t:s0", FIGETBSZ, SyscallSucceeds());
}

/// Check that the `getattr` permission is denied when it is invoked by a special-cased
/// ioctl command, and is disallowed by the policy.
TEST(IoctlTest, GetAttrCommandDenied) {
  CheckFileIoctl("test_u:test_r:test_ioctl_figetbsz_denied_t:s0", FIGETBSZ,
                 SyscallFailsWithErrno(EACCES));
}

/// Check that the `ioctl` permission is granted when it is allowed by the policy,
/// in the case where ioctl commands are filtered and the specified command is
/// allowed by the filter.
TEST(IoctlTest, FilteredCommandAllowed) {
  CheckFileIoctl("test_u:test_r:test_ioctl_xperms_filtered_t:s0", 0xabcd,
                 ::testing::Not(SyscallFailsWithErrno(EACCES)));
}

/// Check that the `ioctl` permission is denied when the `ioctl` permission is allowed
/// by the policy but the specified ioctl command is disallowed by extended permission
/// filtering.
TEST(IoctlTest, FilteredCommandDenied) {
  CheckFileIoctl("test_u:test_r:test_ioctl_xperms_filtered_t:s0", 0xabcc,
                 SyscallFailsWithErrno(EACCES));
}

/// Check that the `ioctl` permission is denied in the case where ioctl commands
/// are filtered and the specified command is allowed by the filter, but the `ioctl`
/// permission itself is disallowed by the policy.
TEST(IoctlTest, FilteredCommandDeniedByPermission) {
  CheckFileIoctl("test_u:test_r:test_ioctl_xperms_only_t:s0", 0xabcd,
                 SyscallFailsWithErrno(EACCES));
}

/// Check that a socket ioctl (e.g. SIOCGIFADDR, SIOCGIFFLAGS, SIOCGIFINDEX) is granted when `ioctl`
/// on the socket is allowed by the policy, and that internal kernel emulation (such as Netlink
/// queries) does not require netlink permissions from the calling user task.
TEST(IoctlTest, SocketIoctlAllowedWithoutNetlinkPermission) {
  auto enforce = ScopedEnforcement::SetEnforcing();

  constexpr char kTestSecurityContext[] = "test_u:test_r:test_ioctl_socket_allowed_t:s0";
  ASSERT_TRUE(RunSubprocessAs(kTestSecurityContext, [&] {
    fbl::unique_fd sock(socket(AF_INET, SOCK_DGRAM, 0));
    ASSERT_TRUE(sock.is_valid()) << strerror(errno);

    ifreq ifr = {};
    ifr.ifr_addr.sa_family = AF_INET;
    strncpy(ifr.ifr_name, "lo", IFNAMSIZ);

    EXPECT_THAT(ioctl(sock.get(), SIOCGIFADDR, &ifr), SyscallSucceeds());
    EXPECT_THAT(ioctl(sock.get(), SIOCGIFFLAGS, &ifr), SyscallSucceeds());
    EXPECT_THAT(ioctl(sock.get(), SIOCGIFINDEX, &ifr), SyscallSucceeds());
  }));
}

/// Check that a socket ioctl is denied when `ioctl` permission on the socket is disallowed by
/// policy.
TEST(IoctlTest, SocketIoctlDeniedWithoutIoctlPermission) {
  auto enforce = ScopedEnforcement::SetEnforcing();

  constexpr char kTestSecurityContext[] = "test_u:test_r:test_ioctl_socket_denied_t:s0";
  ASSERT_TRUE(RunSubprocessAs(kTestSecurityContext, [&] {
    fbl::unique_fd sock(socket(AF_INET, SOCK_DGRAM, 0));
    ASSERT_TRUE(sock.is_valid()) << strerror(errno);

    ifreq ifr = {};
    ifr.ifr_addr.sa_family = AF_INET;
    strncpy(ifr.ifr_name, "lo", IFNAMSIZ);

    EXPECT_THAT(ioctl(sock.get(), SIOCGIFADDR, &ifr), SyscallFailsWithErrno(EACCES));
  }));
}

}  // namespace
