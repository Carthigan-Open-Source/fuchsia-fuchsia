// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <sys/xattr.h>
#include <unistd.h>

#include <string>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>

#include "src/starnix/tests/selinux/userspace/util.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"

namespace {

int g_before_policy_fd = -1;

class MemFdTest : public ::testing::Test {
 protected:
  void SetUp() override {
    constexpr char kMemfdClassPolicyCap[] = "memfd_class";
    ASSERT_TRUE(IsPolicyCapSupported(kMemfdClassPolicyCap));
    ASSERT_FALSE(IsPolicyCapEnabled(kMemfdClassPolicyCap));
  }
};

TEST_F(MemFdTest, MemFdTransitionRetrospectivelyAppliedOnPolicyLoad) {
  EXPECT_THAT(GetLabel(g_before_policy_fd),
              SyscallResultIsOk("system_u:object_r:test_memfd_transition_file_t:s0"));
}

TEST_F(MemFdTest, MemFdTransition) {
  fbl::unique_fd fd(test_helper::MemFdCreate("test", 0));
  ASSERT_THAT(fd.get(), SyscallSucceeds());
  EXPECT_THAT(GetLabel(fd.get()),
              SyscallResultIsOk("system_u:object_r:test_memfd_transition_file_t:s0"));
}

TEST_F(MemFdTest, MemFdNoTransitionInheritsTmpFsDomain) {
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_memfd_transition_no_transition_t:s0", []() {
    fbl::unique_fd fd(test_helper::MemFdCreate("test", 0));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
    EXPECT_THAT(GetLabel(fd.get()), SyscallResultIsOk("test_u:object_r:tmpfs_t:s0"));
  }));
}

TEST_F(MemFdTest, MemFdReadWriteDeniedWithoutPermissions) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_memfd_transition_no_transition_t:s0", []() {
    fbl::unique_fd fd(test_helper::MemFdCreate("test", 0));
    ASSERT_THAT(fd.get(), SyscallSucceeds());

    char buf = 'a';
    EXPECT_THAT(write(fd.get(), &buf, sizeof(buf)), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(read(fd.get(), &buf, sizeof(buf)), SyscallFailsWithErrno(EACCES));
  }));
}

}  // namespace

extern std::string GetTestPolicyName() { return "memfd_transition_policy"; }

extern void DoPrePolicyLoadWork() {
  // Create a memfd prior to policy load, to allow the test to validate the post-policy label.
  EXPECT_THAT((g_before_policy_fd = test_helper::MemFdCreate("test", 0)), SyscallSucceeds());

  // Until a policy is loaded, no file label is provided.
  EXPECT_THAT(GetLabel(g_before_policy_fd), SyscallResultIsErrno(ENODATA));
}
