// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <signal.h>

#include <cstdlib>
#include <fstream>
#include <optional>
#include <string>

#include <gtest/gtest.h>

#include "src/lib/files/file.h"
#include "src/starnix/tests/syscalls/cpp/cgroup_test_base.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace {

constexpr char PROCS_FILE[] = "cgroup.procs";
constexpr char FREEZE_FILE[] = "cgroup.freeze";
constexpr char EVENTS_FILE[] = "cgroup.events";
constexpr char STAT_LOCAL_FILE[] = "cgroup.stat.local";

std::string procs_path(const std::string& cgroup_path) { return cgroup_path + "/" + PROCS_FILE; }
std::string freeze_path(const std::string& cgroup_path) { return cgroup_path + "/" + FREEZE_FILE; }
std::string events_path(const std::string& cgroup_path) { return cgroup_path + "/" + EVENTS_FILE; }
std::string stat_local_path(const std::string& cgroup_path) {
  return cgroup_path + "/" + STAT_LOCAL_FILE;
}

int64_t GetFrozenUsec(const std::string& cgroup_path) {
  std::ifstream stat_file(stat_local_path(cgroup_path));
  if (!stat_file.is_open()) {
    return -1;
  }

  std::string line;
  while (std::getline(stat_file, line)) {
    if (line.starts_with("frozen_usec ")) {
      char* endptr = nullptr;
      const char* start = line.c_str() + 12;
      int64_t val = std::strtoll(start, &endptr, 10);
      return (endptr != start) ? val : -1;
    }
  }
  return -1;
}

bool IsCgroupFrozen(const std::string& cgroup_path) {
  std::ifstream events_file(events_path(cgroup_path));
  if (!events_file.is_open()) {
    return false;
  }

  std::string line;
  while (std::getline(events_file, line)) {
    if (line.starts_with("frozen ")) {
      return !!std::atoi(line.substr(7).c_str());
    }
  }
  return false;
}

bool IsCgroupSelfFrozen(const std::string& cgroup_path) {
  std::string freeze_str;
  EXPECT_TRUE(files::ReadFileToString(freeze_path(cgroup_path), &freeze_str));
  return freeze_str == "1\n";
}

void FreezeCgroup(const std::string& cgroup_path) {
  EXPECT_TRUE(files::WriteFile(freeze_path(cgroup_path), "1"));
}

void ThawCgroup(const std::string& cgroup_path) {
  EXPECT_TRUE(files::WriteFile(freeze_path(cgroup_path), "0"));
}

void AddProcToCgroup(pid_t pid, const std::string& cgroup_path) {
  EXPECT_TRUE(files::WriteFile(procs_path(cgroup_path), std::to_string(pid)));
}

void ChildWaitSignal(int signal, int times, pid_t parent_pid) {
  // Set up a signal set to wait for `signal` which will be sent by the parent process
  test_helper::SignalMaskHelper mask_helper;
  mask_helper.blockSignal(signal);

  for (int i = 0; i < times; i++) {
    mask_helper.waitForSignal(signal);
    SAFE_SYSCALL(kill(parent_pid, signal));
  }
}

class CgroupFreezerTest : public CgroupTestBase {
 protected:
  void SetUp() override {
    ASSERT_NO_FATAL_FAILURE(CgroupTestBase::SetUp());
    if (IsSkipped()) {
      return;
    }
    fork_helper_.emplace();
    fork_helper_->KillChildrenOnDestroy();
    mask_helper_.blockSignal(SIGUSR1);
    ASSERT_TRUE(CreateCgroup(test_cgroup_path()));
  }

  void TearDown() override {
    // Kill and reap any remaining child processes before removing their cgroups.
    fork_helper_.reset();
    CgroupTestBase::TearDown();
  }

  pid_t SpawnSignalEchoChild(int sig, int times) {
    pid_t parent_pid = getpid();
    return fork_helper_->RunInForkedProcess(
        [parent_pid, sig, times] { ChildWaitSignal(sig, times, parent_pid); });
  }

  testing::AssertionResult ExpectSignalDelivered(pid_t child_pid, int sig = SIGUSR1) {
    if (kill(child_pid, sig) != 0) {
      return testing::AssertionFailure()
             << "kill(" << child_pid << ", " << sig << ") failed: " << strerror(errno);
    }
    mask_helper_.waitForSignal(sig);
    return testing::AssertionSuccess();
  }

  testing::AssertionResult ExpectSignalBlockedByFreeze(pid_t child_pid, int sig = SIGUSR1) {
    if (kill(child_pid, sig) != 0) {
      return testing::AssertionFailure()
             << "kill(" << child_pid << ", " << sig << ") failed: " << strerror(errno);
    }
    if (mask_helper_.timedWaitForSignal(sig, 100) != -1 || errno != EAGAIN) {
      return testing::AssertionFailure()
             << "expected signal " << sig << " to be blocked by freeze (EAGAIN)";
    }
    return testing::AssertionSuccess();
  }

  std::string test_cgroup_path() const { return root_path() + "/test"; }

  std::optional<test_helper::ForkHelper> fork_helper_;
  test_helper::SignalMaskHelper mask_helper_;
};

TEST_F(CgroupFreezerTest, FreezeFileAccess) {
  EXPECT_FALSE(IsCgroupSelfFrozen(test_cgroup_path()));
  FreezeCgroup(test_cgroup_path());
  EXPECT_TRUE(IsCgroupSelfFrozen(test_cgroup_path()));
  ThawCgroup(test_cgroup_path());
  EXPECT_FALSE(IsCgroupSelfFrozen(test_cgroup_path()));
}

TEST_F(CgroupFreezerTest, FreezeSingleProcess) {
  pid_t child_pid = SpawnSignalEchoChild(SIGUSR1, 2);
  ASSERT_THAT(child_pid, SyscallSucceeds());
  AddProcToCgroup(child_pid, test_cgroup_path());

  // Send signal; child should receive it.
  ASSERT_TRUE(ExpectSignalDelivered(child_pid));

  FreezeCgroup(test_cgroup_path());

  // Send signal; frozen child should *not* receive it.
  ASSERT_TRUE(ExpectSignalBlockedByFreeze(child_pid));

  ThawCgroup(test_cgroup_path());

  // Child will process the last signal after thawed.
  mask_helper_.waitForSignal(SIGUSR1);

  EXPECT_TRUE(fork_helper_->WaitForChildren());
}

TEST_F(CgroupFreezerTest, SIGKILLAfterFrozen) {
  pid_t child_pid = SpawnSignalEchoChild(SIGUSR1, 2);
  ASSERT_THAT(child_pid, SyscallSucceeds());

  // Make sure the child starts running.
  ASSERT_TRUE(ExpectSignalDelivered(child_pid));

  AddProcToCgroup(child_pid, test_cgroup_path());
  FreezeCgroup(test_cgroup_path());

  // Send signal; frozen child should *not* receive it.
  ASSERT_TRUE(ExpectSignalBlockedByFreeze(child_pid));

  // Kill the child process without thawing.
  EXPECT_THAT(kill(child_pid, SIGKILL), SyscallSucceeds());
  EXPECT_FALSE(fork_helper_->WaitForChildren());
}

TEST_F(CgroupFreezerTest, AddProcAfterFrozen) {
  FreezeCgroup(test_cgroup_path());

  pid_t child_pid = SpawnSignalEchoChild(SIGUSR1, 2);
  ASSERT_THAT(child_pid, SyscallSucceeds());

  // Make sure the child starts running.
  ASSERT_TRUE(ExpectSignalDelivered(child_pid));

  AddProcToCgroup(child_pid, test_cgroup_path());

  // Send signal; frozen child should *not* receive it.
  ASSERT_TRUE(ExpectSignalBlockedByFreeze(child_pid));

  ThawCgroup(test_cgroup_path());

  // Child will process the last signal after thawed.
  mask_helper_.waitForSignal(SIGUSR1);

  EXPECT_TRUE(fork_helper_->WaitForChildren());
}

TEST_F(CgroupFreezerTest, AddProcAfterThawed) {
  FreezeCgroup(test_cgroup_path());
  ThawCgroup(test_cgroup_path());

  pid_t child_pid = SpawnSignalEchoChild(SIGUSR1, 1);
  ASSERT_THAT(child_pid, SyscallSucceeds());
  AddProcToCgroup(child_pid, test_cgroup_path());

  // Send signal; child should receive it.
  ASSERT_TRUE(ExpectSignalDelivered(child_pid));

  EXPECT_TRUE(fork_helper_->WaitForChildren());
}

TEST_F(CgroupFreezerTest, FreezeNestedCgroups) {
  mask_helper_.blockSignal(SIGUSR2);

  // Freeze the parent.
  FreezeCgroup(test_cgroup_path());

  pid_t child_pid = SpawnSignalEchoChild(SIGUSR1, 1);
  ASSERT_THAT(child_pid, SyscallSucceeds());
  std::string child_cgroup = test_cgroup_path() + "/child";
  ASSERT_TRUE(CreateCgroup(child_cgroup));
  AddProcToCgroup(child_pid, child_cgroup);

  pid_t grand_child_pid = SpawnSignalEchoChild(SIGUSR2, 1);
  ASSERT_THAT(grand_child_pid, SyscallSucceeds());
  std::string grand_child_cgroup = child_cgroup + "/grandchild";
  ASSERT_TRUE(CreateCgroup(grand_child_cgroup));
  AddProcToCgroup(grand_child_pid, grand_child_cgroup);

  // Send signals; frozen child and grandchild should *not* receive them.
  ASSERT_TRUE(ExpectSignalBlockedByFreeze(child_pid, SIGUSR1));
  ASSERT_TRUE(ExpectSignalBlockedByFreeze(grand_child_pid, SIGUSR2));

  // Keep the child frozen, but thaw the parent.
  FreezeCgroup(child_cgroup);
  ThawCgroup(test_cgroup_path());
  EXPECT_THAT(mask_helper_.timedWaitForSignal(SIGUSR1, 100), SyscallFailsWithErrno(EAGAIN));
  EXPECT_THAT(mask_helper_.timedWaitForSignal(SIGUSR2, 100), SyscallFailsWithErrno(EAGAIN));

  // Thaw the child cgroup.
  ThawCgroup(child_cgroup);

  // Child and grandchild will process the last signal after thawed.
  mask_helper_.waitForSignal(SIGUSR1);
  mask_helper_.waitForSignal(SIGUSR2);

  EXPECT_TRUE(fork_helper_->WaitForChildren());
}

TEST_F(CgroupFreezerTest, CheckStateInEventsFile) {
  FreezeCgroup(test_cgroup_path());
  EXPECT_TRUE(IsCgroupFrozen(test_cgroup_path()));
  ThawCgroup(test_cgroup_path());
  EXPECT_FALSE(IsCgroupFrozen(test_cgroup_path()));
}

TEST_F(CgroupFreezerTest, FrozenTimeInStatLocalFile) {
  if (!test_helper::IsStarnix() && !test_helper::IsKernelVersionAtLeast(6, 18)) {
    GTEST_SKIP() << "cgroup.stat.local requires Linux 6.18+";
  }
  EXPECT_EQ(GetFrozenUsec(test_cgroup_path()), 0);

  FreezeCgroup(test_cgroup_path());
  usleep(20000);
  int64_t frozen_while_active = GetFrozenUsec(test_cgroup_path());
  EXPECT_GT(frozen_while_active, 0);

  ThawCgroup(test_cgroup_path());
  int64_t frozen_after_thaw = GetFrozenUsec(test_cgroup_path());
  EXPECT_GE(frozen_after_thaw, frozen_while_active);

  usleep(20000);
  EXPECT_EQ(GetFrozenUsec(test_cgroup_path()), frozen_after_thaw);
}

// A child inherits its parent's frozen state, and its frozen_usec must account for time spent
// frozen via an ancestor exactly like time spent frozen via its own cgroup.freeze.
TEST_F(CgroupFreezerTest, FrozenTimeInheritedFromParent) {
  if (!test_helper::IsStarnix() && !test_helper::IsKernelVersionAtLeast(6, 18)) {
    GTEST_SKIP() << "cgroup.stat.local requires Linux 6.18+";
  }
  std::string parent_cgroup = test_cgroup_path();
  std::string child_cgroup = parent_cgroup + "/child";
  ASSERT_TRUE(CreateCgroup(child_cgroup));
  EXPECT_EQ(GetFrozenUsec(child_cgroup), 0);

  // Freezing only the parent starts the child's clock.
  FreezeCgroup(parent_cgroup);
  usleep(20000);
  int64_t child_frozen_via_parent = GetFrozenUsec(child_cgroup);
  EXPECT_GT(child_frozen_via_parent, 0);

  // Writing 0 to the child's cgroup.freeze while the parent is frozen is a no-op: the child
  // remains effectively frozen and keeps accruing time.
  ThawCgroup(child_cgroup);
  EXPECT_TRUE(IsCgroupFrozen(child_cgroup));
  usleep(20000);
  EXPECT_GT(GetFrozenUsec(child_cgroup), child_frozen_via_parent);

  // Freezing the child itself while the parent is still frozen, then thawing the parent, must
  // not reset or split the child's interval: it stays frozen and the counter keeps growing.
  FreezeCgroup(child_cgroup);
  int64_t child_frozen_before_parent_thaw = GetFrozenUsec(child_cgroup);
  ThawCgroup(parent_cgroup);
  EXPECT_TRUE(IsCgroupFrozen(child_cgroup));
  usleep(20000);
  EXPECT_GT(GetFrozenUsec(child_cgroup), child_frozen_before_parent_thaw);

  // Thawing the child closes its interval; the counter then stops.
  ThawCgroup(child_cgroup);
  EXPECT_FALSE(IsCgroupFrozen(child_cgroup));
  int64_t child_frozen_after_thaw = GetFrozenUsec(child_cgroup);
  usleep(20000);
  EXPECT_EQ(GetFrozenUsec(child_cgroup), child_frozen_after_thaw);
}

TEST_F(CgroupFreezerTest, FreezerState) {
  std::string parent_cgroup = test_cgroup_path();
  std::string child_cgroup = parent_cgroup + "/child";
  std::string grand_child_cgroup = child_cgroup + "/grandchild";
  ASSERT_TRUE(CreateCgroup(child_cgroup));
  ASSERT_TRUE(CreateCgroup(grand_child_cgroup));

  FreezeCgroup(parent_cgroup);

  // Frozen parent shouldn't impact the child self state.
  EXPECT_TRUE(IsCgroupSelfFrozen(parent_cgroup));
  EXPECT_FALSE(IsCgroupSelfFrozen(child_cgroup));
  EXPECT_FALSE(IsCgroupSelfFrozen(grand_child_cgroup));

  // The frozen state in the descendants should be changed.
  EXPECT_TRUE(IsCgroupFrozen(parent_cgroup));
  EXPECT_TRUE(IsCgroupFrozen(child_cgroup));
  EXPECT_TRUE(IsCgroupFrozen(grand_child_cgroup));

  // Thaw the child cgroup while the parent is still frozen
  ThawCgroup(child_cgroup);
  EXPECT_TRUE(IsCgroupFrozen(child_cgroup));
  EXPECT_FALSE(IsCgroupSelfFrozen(child_cgroup));

  // Thaw the parent cgroup
  ThawCgroup(parent_cgroup);

  EXPECT_FALSE(IsCgroupFrozen(parent_cgroup));
  EXPECT_FALSE(IsCgroupFrozen(child_cgroup));
  EXPECT_FALSE(IsCgroupFrozen(grand_child_cgroup));

  // Freeze the parent and child cgroups and thaw the parent
  FreezeCgroup(parent_cgroup);
  FreezeCgroup(child_cgroup);
  ThawCgroup(parent_cgroup);
  EXPECT_FALSE(IsCgroupFrozen(parent_cgroup));
  EXPECT_TRUE(IsCgroupFrozen(child_cgroup));
  EXPECT_TRUE(IsCgroupFrozen(grand_child_cgroup));
  EXPECT_TRUE(IsCgroupSelfFrozen(child_cgroup));
  EXPECT_FALSE(IsCgroupSelfFrozen(grand_child_cgroup));
}

TEST_F(CgroupFreezerTest, MoveProcess) {
  // This test verifies that moving a process between frozen and thawed cgroups correctly affects
  // signal delivery.  It creates two frozen child cgroups and starts a child process in one of
  // them.  Signals sent to the child process should be blocked while it's in a frozen cgroup and
  // delivered once it's moved to a thawed cgroup.

  std::string frozen_child1_cgroup = test_cgroup_path() + "/frozen_child_1";
  ASSERT_TRUE(CreateCgroup(frozen_child1_cgroup));
  FreezeCgroup(frozen_child1_cgroup);
  std::string frozen_child2_cgroup = test_cgroup_path() + "/frozen_child_2";
  ASSERT_TRUE(CreateCgroup(frozen_child2_cgroup));
  FreezeCgroup(frozen_child2_cgroup);

  pid_t child_pid = SpawnSignalEchoChild(SIGUSR1, 2);
  ASSERT_THAT(child_pid, SyscallSucceeds());

  AddProcToCgroup(child_pid, frozen_child1_cgroup);
  ASSERT_TRUE(ExpectSignalBlockedByFreeze(child_pid));

  // Put the child proc into the root cgroup.
  AddProcToCgroup(child_pid, root_path());
  mask_helper_.waitForSignal(SIGUSR1);

  AddProcToCgroup(child_pid, frozen_child2_cgroup);
  ASSERT_TRUE(ExpectSignalBlockedByFreeze(child_pid));

  AddProcToCgroup(child_pid, test_cgroup_path());
  mask_helper_.waitForSignal(SIGUSR1);

  EXPECT_TRUE(fork_helper_->WaitForChildren());
}

}  // namespace
