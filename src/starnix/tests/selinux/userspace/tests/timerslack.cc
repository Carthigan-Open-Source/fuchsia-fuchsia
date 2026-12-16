// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <sys/mman.h>
#include <sys/xattr.h>

#include <string>

#include <gtest/gtest.h>

#include "src/lib/files/file.h"
#include "src/starnix/tests/selinux/userspace/util.h"

extern std::string GetTestPolicyName() { return "timerslack_policy"; }

namespace {

TEST(TimerslackNsTest, ReadWriteSelfNoPermRequired) {
  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_timerslack_no_perms_t:s0", [&] {
    std::string contents;
    ASSERT_TRUE(files::ReadFileToString("/proc/self/timerslack_ns", &contents));
    ASSERT_TRUE(files::WriteFile("/proc/self/timerslack_ns", "0"));
  }));
}

struct TestCase {
  const char* label;
  bool read_succeeds;
  bool write_succeeds;
};

class TimerslackNsTestWithParam : public ::testing::TestWithParam<TestCase> {};

TEST_P(TimerslackNsTestWithParam, Read) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ScopedTargetProcess target_process("test_u:test_r:test_timerslack_target_t:s0");

  ASSERT_TRUE(RunSubprocessAs(std::string("test_u:test_r:") + GetParam().label + ":s0", [&] {
    std::string path =
        std::string("/proc/") + std::to_string(target_process.pid()) + "/timerslack_ns";
    std::string contents;
    ASSERT_EQ(files::ReadFileToString(path, &contents), GetParam().read_succeeds);
  }));
}

TEST_P(TimerslackNsTestWithParam, Write) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ScopedTargetProcess target_process("test_u:test_r:test_timerslack_target_t:s0");

  ASSERT_TRUE(RunSubprocessAs(std::string("test_u:test_r:") + GetParam().label + ":s0", [&] {
    std::string path =
        std::string("/proc/") + std::to_string(target_process.pid()) + "/timerslack_ns";
    ASSERT_EQ(files::WriteFile(path, "0"), GetParam().write_succeeds);
  }));
}

constexpr TestCase kTests[] = {
    {.label = "test_timerslack_no_perms_t", .read_succeeds = false, .write_succeeds = false},
    {.label = "test_timerslack_getsched_nice_perms_t",
     .read_succeeds = true,
     .write_succeeds = false},
    {.label = "test_timerslack_setsched_nice_perms_t",
     .read_succeeds = false,
     .write_succeeds = true},
    {.label = "test_timerslack_getsched_perm_t", .read_succeeds = false, .write_succeeds = false},
    {.label = "test_timerslack_setsched_perm_t", .read_succeeds = false, .write_succeeds = false},
    {.label = "test_timerslack_nice_perm_t", .read_succeeds = false, .write_succeeds = false},
};

INSTANTIATE_TEST_SUITE_P(TimerslackNsPermsTest, TimerslackNsTestWithParam,
                         ::testing::ValuesIn(kTests));

}  // namespace
