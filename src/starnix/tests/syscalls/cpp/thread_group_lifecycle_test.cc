// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fcntl.h>
#include <sys/syscall.h>
#include <unistd.h>

#include <gtest/gtest.h>
#include <linux/sched.h>

#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

TEST(ThreadGroupLifeCycleTest, ErroneousClone) {
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "This is testing for a starnix bug. The behavior is different on Linux.";
  }
  struct clone_args ca = {};
  ca.flags = CLONE_CHILD_SETTID;
  ASSERT_THAT(syscall(__NR_clone3, &ca, sizeof(struct clone_args)), SyscallFailsWithErrno(EFAULT));

  // Fork to ensure starnix iterates over current children.
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([] {});
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST(ThreadGroupLifeCycleTest, EndMainThreadFirst) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([] {
    pthread_t tid;
    pthread_attr_t attr = {};
    pthread_create(
        &tid, &attr,
        [](void* args) -> void* {
          auto tid = gettid();
          auto pid = getpid();
          EXPECT_NE(tid, pid);
          EXPECT_TRUE(test_helper::WaitUntilZombie(pid));
          EXPECT_EQ(tid, gettid());
          // Test that the task for the leader is still alive even after the
          // leader task called SYS_exit
          {
            std::string leader_proc =
                "/proc/" + std::to_string(pid) + "/task/" + std::to_string(pid);
            fbl::unique_fd fd(open(leader_proc.c_str(), O_RDONLY));
            EXPECT_TRUE(fd.is_valid());
          }

          // Test that the task for the current thread is still alive even after the
          // leader task called SYS_exit
          {
            std::string leader_proc =
                "/proc/" + std::to_string(pid) + "/task/" + std::to_string(tid);
            fbl::unique_fd fd(open(leader_proc.c_str(), O_RDONLY));
            EXPECT_TRUE(fd.is_valid());
          }

          _exit(testing::Test::HasFailure());
        },
        nullptr);
    syscall(SYS_exit, 1);
  });
  EXPECT_TRUE(helper.WaitForChildren());
}
