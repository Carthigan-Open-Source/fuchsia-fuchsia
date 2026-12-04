// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <gtest/gtest.h>

#include "src/starnix/tests/selinux/userspace/util.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"

extern std::string GetTestPolicyName() { return "userspace_initial_context_policy"; }

namespace {

class UserspaceInitialContextTest : public ::testing::Test {
 protected:
  void SetUp() override {
    constexpr char kPolicyCap[] = "userspace_initial_context";
    ASSERT_TRUE(IsPolicyCapSupported(kPolicyCap));
    ASSERT_TRUE(IsPolicyCapEnabled(kPolicyCap));
  }
};

TEST_F(UserspaceInitialContextTest, InitSidMapped) {
  auto result = ReadFile("/sys/fs/selinux/initial_contexts/init");
  ASSERT_THAT(result, SyscallResultIsOk());
  EXPECT_THAT(RemoveTrailingNul(result.value()),
              SyscallResultIsOk("system_u:unconfined_r:test_userspace_initial_context_init_t:s0"));
}

}  // namespace
