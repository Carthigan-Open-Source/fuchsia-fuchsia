// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <sys/syscall.h>
#include <unistd.h>

#include <format>
#include <thread>

#include <gtest/gtest.h>

#include "src/lib/files/file.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace {

TEST(ExitTest, SysExitSimple) {
  test_helper::ForkHelper fork_helper;
  fork_helper.ExpectExitValue(42);

  fork_helper.RunInForkedProcess([] { syscall(SYS_exit, 42); });
}

TEST(ExitTest, SysExitGroupSimple) {
  test_helper::ForkHelper fork_helper;
  fork_helper.ExpectExitValue(42);

  fork_helper.RunInForkedProcess([] { syscall(SYS_exit_group, 42); });
}

TEST(ExitTest, SysExitMultipleThread) {
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "The behavior on Linux seems to change from version to version.";
  }

  test_helper::ForkHelper fork_helper;
  fork_helper.ExpectExitValue(42);

  fork_helper.RunInForkedProcess([] {
    for (int i = 0; i < 10; ++i) {
      std::thread t([] { syscall(SYS_exit, 24); });
      t.join();
    }
    const pid_t pid = getpid();
    std::thread t([pid] {
      // TODO(https://fxbug.dev/365540067): Wait for `/proc/<pid>/task/<pid>/stat` to disappear
      // because Starnix removes the exited leader from procfs instead of reporting it as `'Z'`.
      const std::string leader_stat_path = std::format("/proc/{}/task/{}/stat", pid, pid);
      bool leader_exited = false;
      for (int i = 0; i < 10000; ++i) {
        if (!files::IsFile(leader_stat_path)) {
          leader_exited = true;
          break;
        }
        usleep(1000);
      }
      if (!leader_exited) {
        ADD_FAILURE() << "Timed out waiting for leader thread " << pid << " to exit";
        fflush(nullptr);
        syscall(SYS_exit, 1);
      }
      syscall(SYS_exit, 42);
    });
    t.detach();
    syscall(SYS_exit, 24);
  });
}

TEST(ExitTest, SysExitGroupMultipleThread) {
  test_helper::ForkHelper fork_helper;
  fork_helper.ExpectExitValue(42);

  fork_helper.RunInForkedProcess([] {
    for (int i = 0; i < 10; ++i) {
      std::thread t([] { syscall(SYS_exit, 24); });
      t.join();
    }
    std::thread t([] { syscall(SYS_exit_group, 42); });
    t.detach();
    syscall(SYS_exit, 24);
  });
}

}  // namespace
