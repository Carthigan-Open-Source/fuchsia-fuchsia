// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <dirent.h>
#include <fcntl.h>
#include <lib/fit/defer.h>
#include <poll.h>
#include <sched.h>
#include <signal.h>
#include <sys/mount.h>
#include <sys/prctl.h>
#include <sys/wait.h>
#include <unistd.h>

#include <atomic>
#include <cerrno>
#include <cstring>
#include <filesystem>
#include <fstream>
#include <sstream>
#include <string>
#include <thread>
#include <vector>

#include <gtest/gtest.h>

#include "src/lib/files/file.h"
#include "src/starnix/tests/syscalls/cpp/capabilities_helper.h"
#include "src/starnix/tests/syscalls/cpp/cgroup_test_base.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace {

constexpr char CONTROLLERS_FILE[] = "cgroup.controllers";
constexpr char SUBTREE_CONTROL_FILE[] = "cgroup.subtree_control";
constexpr char TYPE_FILE[] = "cgroup.type";
constexpr char PROCS_FILE[] = "cgroup.procs";
constexpr char FREEZE_FILE[] = "cgroup.freeze";
constexpr char EVENTS_FILE[] = "cgroup.events";
constexpr char STAT_LOCAL_FILE[] = "cgroup.stat.local";
constexpr char KILL_FILE[] = "cgroup.kill";
constexpr char EVENTS_POPULATED[] = "populated 1";
constexpr char EVENTS_NOT_POPULATED[] = "populated 0";
constexpr char PROC_CGROUP_PREFIX[] = "0::";

class CgroupTest : public CgroupTestBase {
 protected:
  static void CheckInterfaceFilesExist(const std::string& path, bool is_root) {
    std::string controllers_path = path + "/" + CONTROLLERS_FILE;
    std::string subtree_control_path = path + "/" + SUBTREE_CONTROL_FILE;
    std::string type_path = path + "/" + TYPE_FILE;
    std::string procs_path = path + "/" + PROCS_FILE;
    std::string freeze_path = path + "/" + FREEZE_FILE;
    std::string events_path = path + "/" + EVENTS_FILE;
    std::string stat_local_path = path + "/" + STAT_LOCAL_FILE;

    struct stat buffer;
    ASSERT_THAT(stat(controllers_path.c_str(), &buffer), SyscallSucceeds());
    ASSERT_THAT(stat(subtree_control_path.c_str(), &buffer), SyscallSucceeds());
    ASSERT_THAT(stat(procs_path.c_str(), &buffer), SyscallSucceeds());
    if (is_root) {
      ASSERT_THAT(stat(freeze_path.c_str(), &buffer), SyscallFailsWithErrno(ENOENT));
      ASSERT_THAT(stat(events_path.c_str(), &buffer), SyscallFailsWithErrno(ENOENT));
      ASSERT_THAT(stat(stat_local_path.c_str(), &buffer), SyscallFailsWithErrno(ENOENT));
      ASSERT_THAT(stat(type_path.c_str(), &buffer), SyscallFailsWithErrno(ENOENT));
    } else {
      ASSERT_THAT(stat(freeze_path.c_str(), &buffer), SyscallSucceeds());
      ASSERT_THAT(stat(events_path.c_str(), &buffer), SyscallSucceeds());
      if (test_helper::IsStarnix() || test_helper::IsKernelVersionAtLeast(6, 18)) {
        ASSERT_THAT(stat(stat_local_path.c_str(), &buffer), SyscallSucceeds());
      }
      ASSERT_THAT(stat(type_path.c_str(), &buffer), SyscallSucceeds());
    }
  }

  struct ExpectedEntry {
    std::string name;
    unsigned char type;
  };
  static void CheckDirectoryIncludes(const std::string& path,
                                     const std::vector<ExpectedEntry>& expected) {
    DIR* dir = opendir(path.c_str());
    ASSERT_TRUE(dir);

    std::unordered_map<std::string, unsigned char> entry_types;
    while (struct dirent* entry = readdir(dir)) {
      entry_types.emplace(std::string(entry->d_name), entry->d_type);
    }
    closedir(dir);

    for (const ExpectedEntry& entry : expected) {
      auto found = entry_types.find(entry.name);
      ASSERT_NE(found, entry_types.end()) << entry.name << " not found in directory";
      EXPECT_EQ(found->second, entry.type);
    }
  }

  static testing::AssertionResult CheckFileForLine(const std::string& path, const std::string& line,
                                                   const bool should_exist) {
    std::ifstream file(path);
    if (!file.is_open()) {
      return testing::AssertionFailure() << "Unable to open " << path;
    }

    std::string file_line;
    while (std::getline(file, file_line)) {
      if (line == file_line) {
        if (should_exist) {
          return testing::AssertionSuccess();
        }
        return testing::AssertionFailure() << "Unexpectedly found " << line << " in " << path;
      }
    }

    if (should_exist) {
      return testing::AssertionFailure() << "Could not find " << line << " in " << path;
    }
    return testing::AssertionSuccess();
  }

  static testing::AssertionResult CheckFileHasLine(const std::string& path,
                                                   const std::string& line) {
    return CheckFileForLine(path, line, true);
  }

  static testing::AssertionResult CheckFileDoesNotHaveLine(const std::string& path,
                                                           const std::string& line) {
    return CheckFileForLine(path, line, false);
  }
  static testing::AssertionResult MoveProcToCgroup(const std::string& cgroup_path,
                                                   pid_t pid = getpid()) {
    if (!files::WriteFile(cgroup_path + "/" + PROCS_FILE, std::to_string(pid))) {
      return testing::AssertionFailure()
             << "Failed to move pid " << pid << " to " << cgroup_path << ": " << strerror(errno);
    }
    return testing::AssertionSuccess();
  }

  static testing::AssertionResult KillCgroup(const std::string& cgroup_path) {
    if (!files::WriteFile(cgroup_path + "/" + KILL_FILE, "1")) {
      return testing::AssertionFailure()
             << "Failed to kill cgroup " << cgroup_path << ": " << strerror(errno);
    }
    return testing::AssertionSuccess();
  }
};

TEST_F(CgroupTest, InterfaceFilesForRoot) { CheckInterfaceFilesExist(root_path(), true); }

// This test checks that nodes created as part of cgroups have the same inode each time it is
// accessed, which is seen on Linux.
TEST_F(CgroupTest, InodeNumbersAreConsistent) {
  std::string controllers_path = root_path() + "/" + CONTROLLERS_FILE;
  struct stat buffer1, buffer2;
  ASSERT_THAT(stat(controllers_path.c_str(), &buffer1), SyscallSucceeds());
  ASSERT_THAT(stat(controllers_path.c_str(), &buffer2), SyscallSucceeds());
  EXPECT_EQ(buffer1.st_ino, buffer2.st_ino);
}

TEST_F(CgroupTest, ReadDir) {
  CheckDirectoryIncludes(root_path(), {
                                          {.name = PROCS_FILE, .type = DT_REG},
                                          {.name = CONTROLLERS_FILE, .type = DT_REG},
                                          {.name = SUBTREE_CONTROL_FILE, .type = DT_REG},
                                      });

  std::string child1 = "child1";
  ASSERT_TRUE(CreateCgroup(root_path() + "/" + child1));
  CheckDirectoryIncludes(root_path(), {
                                          {.name = PROCS_FILE, .type = DT_REG},
                                          {.name = CONTROLLERS_FILE, .type = DT_REG},
                                          {.name = SUBTREE_CONTROL_FILE, .type = DT_REG},
                                          {.name = child1, .type = DT_DIR},
                                      });

  std::string child2 = "child2";
  ASSERT_TRUE(CreateCgroup(root_path() + "/" + child2));
  CheckDirectoryIncludes(root_path(), {
                                          {.name = PROCS_FILE, .type = DT_REG},
                                          {.name = CONTROLLERS_FILE, .type = DT_REG},
                                          {.name = SUBTREE_CONTROL_FILE, .type = DT_REG},
                                          {.name = child1, .type = DT_DIR},
                                          {.name = child2, .type = DT_DIR},
                                      });
}

TEST_F(CgroupTest, CreateSubgroups) {
  std::string child1_path = root_path() + "/child1";
  ASSERT_TRUE(CreateCgroup(child1_path));
  CheckInterfaceFilesExist(child1_path, false);

  std::string child2_path = root_path() + "/child2";
  ASSERT_TRUE(CreateCgroup(child2_path));
  CheckInterfaceFilesExist(child2_path, false);

  std::string grandchild_path = root_path() + "/child2/grandchild";
  ASSERT_TRUE(CreateCgroup(grandchild_path));
  CheckInterfaceFilesExist(grandchild_path, false);
}

TEST_F(CgroupTest, CreateSubgroupAlreadyExists) {
  std::string child_path = root_path() + "/child";
  ASSERT_TRUE(CreateCgroup(child_path));
  ASSERT_THAT(mkdir(child_path.c_str(), 0777), SyscallFailsWithErrno(EEXIST));
}

TEST_F(CgroupTest, WriteToInterfaceFileAfterCgroupIsDeleted) {
  std::string child_path = root_path() + "/child";
  std::string child_procs_path = child_path + "/" + PROCS_FILE;

  ASSERT_TRUE(CreateCgroup(child_path));

  fbl::unique_fd child_procs_fd(open(child_procs_path.c_str(), O_WRONLY));
  ASSERT_TRUE(child_procs_fd.is_valid());

  ASSERT_TRUE(DeleteCgroup(child_path));

  std::string pid_string = std::to_string(getpid());
  EXPECT_THAT(write(child_procs_fd.get(), pid_string.c_str(), pid_string.length()),
              SyscallFailsWithErrno(ENODEV));
}

TEST_F(CgroupTest, MoveProcessToCgroup) {
  std::string root_procs_path = root_path() + "/" + PROCS_FILE;
  std::string child_path = root_path() + "/child";
  std::string child_procs_path = child_path + "/" + PROCS_FILE;
  std::string child_events_path = child_path + "/" + EVENTS_FILE;
  std::string pid_string = std::to_string(getpid());

  ASSERT_TRUE(CreateCgroup(child_path));
  ASSERT_TRUE(CheckFileHasLine(child_events_path, EVENTS_NOT_POPULATED));

  ASSERT_TRUE(MoveProcToCgroup(child_path));

  ASSERT_TRUE(CheckFileDoesNotHaveLine(root_procs_path, pid_string));
  ASSERT_TRUE(CheckFileHasLine(child_procs_path, pid_string));
  ASSERT_TRUE(CheckFileHasLine(child_events_path, EVENTS_POPULATED));

  ASSERT_TRUE(MoveProcToCgroup(root_path()));

  ASSERT_TRUE(CheckFileDoesNotHaveLine(child_procs_path, pid_string));
  ASSERT_TRUE(CheckFileHasLine(root_procs_path, pid_string));
  ASSERT_TRUE(CheckFileHasLine(child_events_path, EVENTS_NOT_POPULATED));
}

TEST_F(CgroupTest, EventsWithPopulatedChild) {
  std::string child_path = root_path() + "/child";
  std::string child_events_path = child_path + "/" + EVENTS_FILE;
  std::string grandchild_path = child_path + "/grandchild";
  std::string grandchild_events_path = grandchild_path + "/" + EVENTS_FILE;

  ASSERT_TRUE(CreateCgroup(child_path));
  ASSERT_TRUE(CreateCgroup(grandchild_path));

  ASSERT_TRUE(CheckFileHasLine(child_events_path, EVENTS_NOT_POPULATED));
  ASSERT_TRUE(CheckFileHasLine(grandchild_events_path, EVENTS_NOT_POPULATED));

  ASSERT_TRUE(MoveProcToCgroup(grandchild_path));

  ASSERT_TRUE(CheckFileHasLine(child_events_path, EVENTS_POPULATED));
  ASSERT_TRUE(CheckFileHasLine(grandchild_events_path, EVENTS_POPULATED));

  ASSERT_TRUE(MoveProcToCgroup(root_path()));

  ASSERT_TRUE(CheckFileHasLine(child_events_path, EVENTS_NOT_POPULATED));
  ASSERT_TRUE(CheckFileHasLine(grandchild_events_path, EVENTS_NOT_POPULATED));
}

TEST_F(CgroupTest, PollEvents) {
  std::string child_path = root_path() + "/child";
  std::string child_events_path = child_path + "/" + EVENTS_FILE;

  ASSERT_TRUE(CreateCgroup(child_path));

  fbl::unique_fd events_fd(open(child_events_path.c_str(), O_RDONLY));
  ASSERT_TRUE(events_fd.is_valid());

  // Initially, the cgroup should not be populated.
  ASSERT_TRUE(CheckFileHasLine(child_events_path, EVENTS_NOT_POPULATED));

  struct pollfd pfd = {.fd = events_fd.get(), .events = POLLPRI};
  ASSERT_TRUE(MoveProcToCgroup(child_path));

  // After adding the process, poll should return with POLLPRI as populated changes to true.
  EXPECT_THAT(poll(&pfd, 1, -1), SyscallSucceedsWithValue(1));
  EXPECT_TRUE(pfd.revents & (POLLPRI | POLLERR));

  // Verify the populated state has changed.
  ASSERT_TRUE(CheckFileHasLine(child_events_path, EVENTS_POPULATED));

  // Now remove the process from the cgroup.
  ASSERT_TRUE(MoveProcToCgroup(root_path()));

  // Poll should return with POLLPRI as populated changes back to false.
  EXPECT_THAT(poll(&pfd, 1, -1), SyscallSucceedsWithValue(1));
  EXPECT_TRUE(pfd.revents & (POLLPRI | POLLERR));

  // Verify the populated state has changed.
  ASSERT_TRUE(CheckFileHasLine(child_events_path, EVENTS_NOT_POPULATED));
}

TEST_F(CgroupTest, UnlinkCgroupWithProcess) {
  std::string child_path = root_path() + "/child";

  ASSERT_TRUE(CreateCgroup(child_path));
  ASSERT_TRUE(MoveProcToCgroup(child_path));

  ASSERT_THAT(rmdir(child_path.c_str()), SyscallFailsWithErrno(EBUSY));

  ASSERT_TRUE(MoveProcToCgroup(root_path()));
}

TEST_F(CgroupTest, UnlinkCgroupWithChildren) {
  std::string child_path = root_path() + "/child";
  std::string grandchild_path = child_path + "/grandchild";

  ASSERT_TRUE(CreateCgroup(child_path));
  ASSERT_TRUE(CreateCgroup(grandchild_path));

  ASSERT_THAT(rmdir(child_path.c_str()), SyscallFailsWithErrno(EBUSY));
}

TEST_F(CgroupTest, EventsFileSeekable) {
  std::string child_path = root_path() + "/child";
  std::string events_path = child_path + "/" + EVENTS_FILE;

  ASSERT_TRUE(CreateCgroup(child_path));
  fbl::unique_fd events_fd(open(events_path.c_str(), O_RDONLY));
  ASSERT_TRUE(events_fd.is_valid());
  // Seek exactly 10 bytes over, skipping "populated ". The next byte read should be 1 or 0
  // indicating whether the cgroup is populated or not, respectively.
  EXPECT_THAT(lseek(events_fd.get(), 10, SEEK_SET), SyscallSucceeds());

  char buffer;
  EXPECT_THAT(read(events_fd.get(), &buffer, 1), SyscallSucceeds());
  EXPECT_EQ(buffer, '0');
}

TEST_F(CgroupTest, KillEmptyCgroup) {
  std::string child_path = root_path() + "/child";

  ASSERT_TRUE(CreateCgroup(child_path));
  ASSERT_TRUE(KillCgroup(child_path));
}

TEST_F(CgroupTest, KillCgroupWithProcess) {
  std::string child_path = root_path() + "/child";
  std::string child_events_path = child_path + "/" + EVENTS_FILE;

  ASSERT_TRUE(CreateCgroup(child_path));

  test_helper::ForkHelper fork_helper;
  fork_helper.OnlyWaitForForkedChildren();
  fork_helper.KillChildrenOnDestroy();
  fork_helper.ExpectSignal(SIGKILL);

  pid_t child_pid = fork_helper.RunInForkedProcess([]() {
    // Child process blocks forever.
    while (true) {
      pause();
    }
  });

  ASSERT_TRUE(MoveProcToCgroup(child_path, child_pid));
  ASSERT_TRUE(CheckFileHasLine(child_events_path, EVENTS_POPULATED));

  ASSERT_TRUE(KillCgroup(child_path));

  EXPECT_TRUE(fork_helper.WaitForChildren());
  ASSERT_TRUE(CheckFileHasLine(child_events_path, EVENTS_NOT_POPULATED));
}

TEST_F(CgroupTest, KillCgroupWithDescendant) {
  std::string child_path = root_path() + "/child";
  std::string grandchild_path = child_path + "/grandchild";
  std::string grandchild_events_path = grandchild_path + "/" + EVENTS_FILE;

  ASSERT_TRUE(CreateCgroup(child_path));
  ASSERT_TRUE(CreateCgroup(grandchild_path));

  test_helper::ForkHelper fork_helper;
  fork_helper.OnlyWaitForForkedChildren();
  fork_helper.KillChildrenOnDestroy();
  fork_helper.ExpectSignal(SIGKILL);

  pid_t child_pid = fork_helper.RunInForkedProcess([]() {
    // Child process blocks forever.
    while (true) {
      pause();
    }
  });

  ASSERT_TRUE(MoveProcToCgroup(grandchild_path, child_pid));
  ASSERT_TRUE(CheckFileHasLine(grandchild_events_path, EVENTS_POPULATED));

  ASSERT_TRUE(KillCgroup(grandchild_path));

  EXPECT_TRUE(fork_helper.WaitForChildren());
  ASSERT_TRUE(CheckFileHasLine(grandchild_events_path, EVENTS_NOT_POPULATED));
}

TEST_F(CgroupTest, ProcfsCgroup) {
  std::string child_path_from_root = "/child";
  std::string child_path = root_path() + child_path_from_root;
  std::string grandchild_path_from_root = child_path_from_root + "/grandchild";
  std::string grandchild_path = root_path() + grandchild_path_from_root;
  std::string procfs_cgroup_path = "/proc/self/cgroup";

  ASSERT_TRUE(CheckFileHasLine(procfs_cgroup_path, PROC_CGROUP_PREFIX + std::string("/")));

  ASSERT_TRUE(CreateCgroup(child_path));
  ASSERT_TRUE(CreateCgroup(grandchild_path));

  ASSERT_TRUE(MoveProcToCgroup(child_path));
  ASSERT_TRUE(CheckFileHasLine(procfs_cgroup_path, PROC_CGROUP_PREFIX + child_path_from_root));

  ASSERT_TRUE(MoveProcToCgroup(grandchild_path));
  ASSERT_TRUE(CheckFileHasLine(procfs_cgroup_path, PROC_CGROUP_PREFIX + grandchild_path_from_root));

  ASSERT_TRUE(MoveProcToCgroup(root_path()));
}

// `CgroupTest` mounts a cgroup2 during `SetUp()`. This test case mounts cgroup2 filesystem again at
// another mountpoint, and expects that operations are reflected in both mounts.
TEST_F(CgroupTest, MountCgroup2Twice) {
  const std::string mountpoint = MountCgroup2();

  CheckInterfaceFilesExist(mountpoint, true);

  // Create /child in the first mount and observe from second mount.
  const std::string child = "child";
  const std::string child_path = root_path() + "/" + child;
  const std::string child_path_mirrored = mountpoint + "/" + child;

  ASSERT_TRUE(CreateCgroup(child_path));
  CheckDirectoryIncludes(mountpoint, {{.name = child, .type = DT_DIR}});
  CheckInterfaceFilesExist(child_path_mirrored, false);

  // Create /child/grandchild in the second mount and observe from first mount.
  const std::string grandchild = "grandchild";
  const std::string grandchild_path = child_path + "/" + grandchild;
  const std::string grandchild_path_mirrored = child_path_mirrored + "/" + grandchild;

  ASSERT_TRUE(CreateCgroup(grandchild_path_mirrored));
  CheckDirectoryIncludes(child_path, {{.name = grandchild, .type = DT_DIR}});
  CheckInterfaceFilesExist(grandchild_path, false);
}

TEST_F(CgroupTest, ForkedProcessInheritsCgroup) {
  // Create child cgroup and put the current pid into it. Fork a new process which should be
  // automatically added the cgroup
  std::string child_str = "/child";
  std::string child_path = root_path() + child_str;
  std::string procfs_cgroup_path = "/proc/self/cgroup";
  std::string procfs_cgroup_str = PROC_CGROUP_PREFIX + child_str;

  ASSERT_TRUE(CreateCgroup(child_path));

  // Move current process to the child cgroup.
  ASSERT_TRUE(MoveProcToCgroup(child_path));
  ASSERT_TRUE(CheckFileHasLine(procfs_cgroup_path, procfs_cgroup_str));

  test_helper::ForkHelper fork_helper;

  fork_helper.RunInForkedProcess([procfs_cgroup_path, procfs_cgroup_str]() {
    // Child process should be in same cgroup as parent.
    EXPECT_TRUE(CheckFileHasLine(procfs_cgroup_path, procfs_cgroup_str));
  });
  EXPECT_TRUE(fork_helper.WaitForChildren());

  // Move current process back to the root cgroup.
  ASSERT_TRUE(MoveProcToCgroup(root_path()));
}

TEST_F(CgroupTest, NewDirectoryOwnedByCreator) {
  std::string parent_path = root_path() + "/delegate_parent";
  std::string child_path = parent_path + "/child_owner";

  // Create the parent delegation cgroup (automatically cleaned up by TearDown).
  ASSERT_TRUE(CreateCgroup(parent_path));

  // Make the parent cgroup writable by others so user 1000:1000 can mkdir inside it.
  ASSERT_THAT(chmod(parent_path.c_str(), 0777), SyscallSucceeds());

  test_helper::ForkHelper fork_helper;
  fork_helper.OnlyWaitForForkedChildren();

  fork_helper.RunInForkedProcess([child_path]() {
    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(1000, 1000));
    ASSERT_THAT(mkdir(child_path.c_str(), 0777), SyscallSucceeds());
  });

  ASSERT_TRUE(fork_helper.WaitForChildren());
  auto cleanup_child =
      fit::defer([&]() { EXPECT_THAT(rmdir(child_path.c_str()), SyscallSucceeds()); });

  // Verify that the new directory inherited the child creator's ownership.
  EXPECT_THAT(child_path, HasUidAndGid(1000u, 1000u));

  // Verify that the prepopulated cgroup.procs also inherited the ownership.
  std::string procs_path = child_path + "/" + PROCS_FILE;
  EXPECT_THAT(procs_path, HasUidAndGid(1000u, 1000u));
}

TEST_F(CgroupTest, ChownDirectoryDoesNotPropagate) {
  std::string child_path = root_path() + "/child_chown";
  ASSERT_TRUE(CreateCgroup(child_path));

  // Initially created by root (0:0).
  EXPECT_THAT(child_path, HasUidAndGid(0u, 0u));

  std::string procs_path = child_path + "/" + PROCS_FILE;
  EXPECT_THAT(procs_path, HasUidAndGid(0u, 0u));

  // Perform a non-recursive chown on the directory.
  ASSERT_THAT(chown(child_path.c_str(), 1000, 1000), SyscallSucceeds());

  // The directory ownership must change.
  EXPECT_THAT(child_path, HasUidAndGid(1000u, 1000u));

  // The prepopulated interface files inside must STILL be owned by root (0:0).
  EXPECT_THAT(procs_path, HasUidAndGid(0u, 0u));
}

TEST_F(CgroupTest, RootDirectoryPermissions) {
  struct stat st;
  ASSERT_THAT(stat(root_path().c_str(), &st), SyscallSucceeds());
  EXPECT_TRUE(S_ISDIR(st.st_mode));
  EXPECT_EQ(st.st_mode & 0777, 0555u);
}

TEST_F(CgroupTest, MkdirWithPermissions) {
  mode_t old_umask = umask(0);
  auto restore_umask = fit::defer([old_umask]() { umask(old_umask); });

  std::string child_path = root_path() + "/child_mode";
  ASSERT_TRUE(CreateCgroup(child_path, 0700));

  struct stat st;
  ASSERT_THAT(stat(child_path.c_str(), &st), SyscallSucceeds());
  EXPECT_TRUE(S_ISDIR(st.st_mode));
  EXPECT_EQ(st.st_mode & 0777, 0700u);
}

TEST_F(CgroupTest, SubtreeControlPropagation) {
  std::string root_controllers_path = root_path() + "/" + CONTROLLERS_FILE;
  std::string root_subtree_path = root_path() + "/" + SUBTREE_CONTROL_FILE;
  ASSERT_TRUE(FileContainsToken(root_controllers_path, "memory"));

  ASSERT_TRUE(EnableRootController("memory"));
  EXPECT_TRUE(FileContainsToken(root_subtree_path, "memory"));

  std::string child_path = root_path() + "/child";
  std::string child_controllers_path = child_path + "/" + CONTROLLERS_FILE;
  std::string child_subtree_path = child_path + "/" + SUBTREE_CONTROL_FILE;
  std::string grandchild_path = child_path + "/grandchild";
  std::string grandchild_controllers_path = grandchild_path + "/" + CONTROLLERS_FILE;

  ASSERT_TRUE(CreateCgroup(child_path));
  ASSERT_TRUE(CreateCgroup(grandchild_path));

  EXPECT_TRUE(FileContainsToken(child_controllers_path, "memory"));
  EXPECT_EQ(ReadFile(child_subtree_path), "");
  EXPECT_EQ(ReadFile(grandchild_controllers_path), "");

  fbl::unique_fd fd(open(child_subtree_path.c_str(), O_WRONLY));
  ASSERT_TRUE(fd.is_valid());

  // If a controller appears more than once in a write, the last operation wins.
  ASSERT_THAT(write(fd.get(), "+memory -memory", 15), SyscallSucceeds());
  EXPECT_EQ(ReadFile(child_subtree_path), "");
  EXPECT_EQ(ReadFile(grandchild_controllers_path), "");

  ASSERT_THAT(write(fd.get(), "-memory +memory", 15), SyscallSucceeds());
  EXPECT_EQ(ReadFile(child_subtree_path), "memory\n");
  EXPECT_EQ(ReadFile(grandchild_controllers_path), "memory\n");

  // Newly created child cgroups also inherit the parent's enabled subtree_control controllers.
  std::string grandchild2_path = child_path + "/grandchild2";
  std::string grandchild2_controllers_path = grandchild2_path + "/" + CONTROLLERS_FILE;
  ASSERT_TRUE(CreateCgroup(grandchild2_path));
  EXPECT_EQ(ReadFile(grandchild2_controllers_path), "memory\n");

  ASSERT_THAT(write(fd.get(), "-memory +memory", 15), SyscallSucceeds());
  EXPECT_EQ(ReadFile(child_subtree_path), "memory\n");
  EXPECT_EQ(ReadFile(grandchild_controllers_path), "memory\n");
  EXPECT_EQ(ReadFile(grandchild2_controllers_path), "memory\n");

  ASSERT_THAT(write(fd.get(), "+memory -memory", 15), SyscallSucceeds());
  EXPECT_EQ(ReadFile(child_subtree_path), "");
  EXPECT_EQ(ReadFile(grandchild_controllers_path), "");
  EXPECT_EQ(ReadFile(grandchild2_controllers_path), "");
}

TEST_F(CgroupTest, SubtreeControlErrors) {
  ASSERT_TRUE(EnableRootController("memory"));

  std::string child_path = root_path() + "/child";
  std::string child_subtree_path = child_path + "/" + SUBTREE_CONTROL_FILE;
  std::string grandchild_path = child_path + "/grandchild";
  std::string grandchild_subtree_path = grandchild_path + "/" + SUBTREE_CONTROL_FILE;

  ASSERT_TRUE(CreateCgroup(child_path));
  ASSERT_TRUE(CreateCgroup(grandchild_path));

  fbl::unique_fd child_fd(open(child_subtree_path.c_str(), O_WRONLY));
  ASSERT_TRUE(child_fd.is_valid());

  // Tokens without '+' or '-' prefix or naming an unknown controller fail with EINVAL.
  EXPECT_THAT(write(child_fd.get(), "memory", 6), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(write(child_fd.get(), "+nonexistent", 12), SyscallFailsWithErrno(EINVAL));

  // Enabling a controller in grandchild before it is enabled in child fails with ENOENT, while
  // disabling an already-disabled (and unavailable) controller is a no-op.
  fbl::unique_fd grandchild_fd(open(grandchild_subtree_path.c_str(), O_WRONLY));
  ASSERT_TRUE(grandchild_fd.is_valid());
  EXPECT_THAT(write(grandchild_fd.get(), "+memory", 7), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(write(grandchild_fd.get(), "-memory", 7), SyscallSucceeds());

  // Enable memory on both child and grandchild.
  ASSERT_THAT(write(child_fd.get(), "+memory", 7), SyscallSucceeds());
  ASSERT_THAT(write(grandchild_fd.get(), "+memory", 7), SyscallSucceeds());

  // Disabling memory on child while grandchild still has it enabled fails with EBUSY.
  EXPECT_THAT(write(child_fd.get(), "-memory", 7), SyscallFailsWithErrno(EBUSY));
  EXPECT_EQ(ReadFile(child_subtree_path), "memory\n");

  // Once disabled on grandchild, disabling on child succeeds.
  ASSERT_THAT(write(grandchild_fd.get(), "-memory", 7), SyscallSucceeds());
  ASSERT_THAT(write(child_fd.get(), "-memory", 7), SyscallSucceeds());
}

TEST_F(CgroupTest, SubtreeControlNoInternalProcessConstraint) {
  RestoreSelfToRootOnTearDown();
  ASSERT_TRUE(EnableRootController("memory"));

  std::string child_path = root_path() + "/child";
  std::string child_procs_path = child_path + "/" + PROCS_FILE;
  std::string child_subtree_path = child_path + "/" + SUBTREE_CONTROL_FILE;
  std::string grandchild_path = child_path + "/grandchild";

  ASSERT_TRUE(CreateCgroup(child_path));
  ASSERT_TRUE(CreateCgroup(grandchild_path));

  // Move current process into child.
  ASSERT_TRUE(MoveProcToCgroup(child_path));

  // Enabling subtree_control on a non-root cgroup with processes fails with EBUSY.
  fbl::unique_fd child_subtree_fd(open(child_subtree_path.c_str(), O_WRONLY));
  ASSERT_TRUE(child_subtree_fd.is_valid());
  EXPECT_THAT(write(child_subtree_fd.get(), "+memory", 7), SyscallFailsWithErrno(EBUSY));

  // Move current process back to root, then enable +memory on child.
  ASSERT_TRUE(MoveProcToCgroup(root_path()));
  ASSERT_THAT(write(child_subtree_fd.get(), "+memory", 7), SyscallSucceeds());

  // Moving a process into a non-root cgroup with active subtree_control fails with EBUSY.
  std::string pid_string = std::to_string(getpid());
  fbl::unique_fd child_procs_fd(open(child_procs_path.c_str(), O_WRONLY));
  ASSERT_TRUE(child_procs_fd.is_valid());
  EXPECT_THAT(write(child_procs_fd.get(), pid_string.c_str(), pid_string.length()),
              SyscallFailsWithErrno(EBUSY));

  // Moving the process into the leaf grandchild cgroup succeeds.
  ASSERT_TRUE(MoveProcToCgroup(grandchild_path));
  ASSERT_TRUE(MoveProcToCgroup(root_path()));
}

namespace {

// Kills every PID currently listed in `procs_path` (other than `self_pid`).
void KillCgroupProcs(const std::string& procs_path, pid_t self_pid) {
  std::ifstream procs_file(procs_path);
  pid_t pid = 0;
  while (procs_file >> pid) {
    if (pid > 0 && pid != self_pid) {
      kill(pid, SIGKILL);
    }
  }
}

// Reaps all available non-blocking children, setting `worker_reaped` if `worker_pid` was reaped.
void ReapAvailableChildren(pid_t worker_pid, bool& worker_reaped) {
  while (true) {
    pid_t reaped = HANDLE_EINTR(waitpid(-1, nullptr, WNOHANG));
    if (reaped <= 0) {
      break;
    }
    if (reaped == worker_pid) {
      worker_reaped = true;
    }
  }
}

}  // namespace

TEST_F(CgroupTest, ConcurrentForkKillAndEnableSubtreeControl) {
  ASSERT_TRUE(EnableRootController("memory"));

  test_helper::ForkHelper supervisor_helper;
  supervisor_helper.RunInForkedProcess([&] {
    ASSERT_THAT(prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0), SyscallSucceeds());

    constexpr int kRounds = 20;
    constexpr int kForkerThreads = 2;
    constexpr int kForksPerThread = 16;

    for (int round = 0; round < kRounds; ++round) {
      std::string round_dir = root_path() + "/race_domain_" + std::to_string(round);
      std::string round_procs = round_dir + "/" + PROCS_FILE;
      std::string round_subtree = round_dir + "/" + SUBTREE_CONTROL_FILE;
      ASSERT_THAT(mkdir(round_dir.c_str(), 0777), SyscallSucceeds());

      test_helper::ScopedPipe release_pipe;
      test_helper::EventFdSem ready_sem(0);
      auto start_rv = test_helper::MakeRendezvous();

      pid_t worker_pid = fork();
      ASSERT_GE(worker_pid, 0);
      if (worker_pid == 0) {
        release_pipe.WriteSide().reset();
        start_rv.poker = test_helper::Poker();
        start_rv.holder.hold();

        std::atomic<int> started{0};
        std::vector<std::thread> threads;
        threads.reserve(kForkerThreads);
        for (int t = 0; t < kForkerThreads; ++t) {
          threads.emplace_back([&] {
            if (started.fetch_add(1, std::memory_order_acq_rel) == 0) {
              ready_sem.Notify(1);
            }
            for (int f = 0; f < kForksPerThread; ++f) {
              pid_t child = fork();
              if (child == 0) {
                char buf = 0;
                HANDLE_EINTR(read(release_pipe.ReadSide().get(), &buf, 1));
                _exit(0);
              }
            }
          });
        }
        for (auto& t : threads) {
          t.join();
        }
        _exit(0);
      }

      release_pipe.ReadSide().reset();
      start_rv.holder = test_helper::Holder();

      {
        std::string pid_str = std::to_string(worker_pid);
        fbl::unique_fd procs_fd(open(round_procs.c_str(), O_WRONLY));
        ASSERT_TRUE(procs_fd.is_valid());
        ASSERT_THAT(write(procs_fd.get(), pid_str.c_str(), pid_str.size()), SyscallSucceeds());
      }
      start_rv.poker.poke();

      ASSERT_EQ(ready_sem.Wait(), 0);
      kill(worker_pid, SIGKILL);

      fbl::unique_fd subtree_fd(open(round_subtree.c_str(), O_WRONLY));
      ASSERT_TRUE(subtree_fd.is_valid());

      bool worker_reaped = false;
      while (true) {
        ssize_t res = write(subtree_fd.get(), "+memory", 7);
        if (res == 7) {
          break;
        }
        ASSERT_EQ(errno, EBUSY);
        KillCgroupProcs(round_procs, getpid());
        ReapAvailableChildren(worker_pid, worker_reaped);
        sched_yield();
      }

      if (!worker_reaped) {
        ASSERT_EQ(HANDLE_EINTR(waitpid(worker_pid, nullptr, 0)), worker_pid);
      }

      // Once `+memory` succeeded, no surviving forked grandchild may have been added to `round_dir`
      // (cgroup v2 no-internal-process constraint).
      EXPECT_EQ(ReadFile(round_procs), "")
          << "Process inherited into domain cgroup with active subtree_control (round " << round
          << ")";

      release_pipe.WriteSide().reset();
      while (HANDLE_EINTR(waitpid(-1, nullptr, 0)) > 0) {
      }

      ASSERT_THAT(write(subtree_fd.get(), "-memory", 7), SyscallSucceeds());
      subtree_fd.reset();
      ASSERT_THAT(rmdir(round_dir.c_str()), SyscallSucceeds());
    }
  });
  EXPECT_TRUE(supervisor_helper.WaitForChildren());
}

TEST_F(CgroupTest, ConcurrentForkKillAndRmdir) {
  test_helper::ForkHelper supervisor_helper;
  supervisor_helper.RunInForkedProcess([&] {
    ASSERT_THAT(prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0), SyscallSucceeds());

    constexpr int kRounds = 20;
    constexpr int kForkerThreads = 2;
    constexpr int kForksPerThread = 16;

    for (int round = 0; round < kRounds; ++round) {
      std::string rel_name = "/race_rmdir_" + std::to_string(round);
      std::string round_dir = root_path() + rel_name;
      std::string round_procs = round_dir + "/" + PROCS_FILE;
      ASSERT_THAT(mkdir(round_dir.c_str(), 0777), SyscallSucceeds());

      test_helper::ScopedPipe release_pipe;
      test_helper::EventFdSem ready_sem(0);
      auto start_rv = test_helper::MakeRendezvous();

      const char* rel_name_cstr = rel_name.c_str();
      const size_t rel_name_len = rel_name.size();

      pid_t worker_pid = fork();
      ASSERT_GE(worker_pid, 0);
      if (worker_pid == 0) {
        release_pipe.WriteSide().reset();
        start_rv.poker = test_helper::Poker();
        start_rv.holder.hold();

        std::atomic<int> started{0};
        std::vector<std::thread> threads;
        threads.reserve(kForkerThreads);
        for (int t = 0; t < kForkerThreads; ++t) {
          threads.emplace_back([&] {
            if (started.fetch_add(1, std::memory_order_acq_rel) == 0) {
              ready_sem.Notify(1);
            }
            for (int f = 0; f < kForksPerThread; ++f) {
              pid_t child = fork();
              if (child == 0) {
                char buf = 0;
                HANDLE_EINTR(read(release_pipe.ReadSide().get(), &buf, 1));
                // Async-signal-safe check that this surviving child is not attached to the deleted
                // cgroup.
                int fd = open("/proc/self/cgroup", O_RDONLY);
                if (fd < 0) {
                  _exit(3);
                }
                char cg_buf[256];
                ssize_t n = HANDLE_EINTR(read(fd, cg_buf, sizeof(cg_buf) - 1));
                close(fd);
                if (n < 0) {
                  _exit(3);
                }
                cg_buf[n] = '\0';
                if (memmem(cg_buf, static_cast<size_t>(n), rel_name_cstr, rel_name_len) !=
                    nullptr) {
                  _exit(2);
                }
                _exit(0);
              }
            }
          });
        }
        for (auto& t : threads) {
          t.join();
        }
        _exit(0);
      }

      release_pipe.ReadSide().reset();
      start_rv.holder = test_helper::Holder();

      {
        std::string pid_str = std::to_string(worker_pid);
        fbl::unique_fd procs_fd(open(round_procs.c_str(), O_WRONLY));
        ASSERT_TRUE(procs_fd.is_valid());
        ASSERT_THAT(write(procs_fd.get(), pid_str.c_str(), pid_str.size()), SyscallSucceeds());
      }
      start_rv.poker.poke();

      ASSERT_EQ(ready_sem.Wait(), 0);
      kill(worker_pid, SIGKILL);

      bool worker_reaped = false;
      while (rmdir(round_dir.c_str()) != 0) {
        ASSERT_EQ(errno, EBUSY);
        KillCgroupProcs(round_procs, getpid());
        ReapAvailableChildren(worker_pid, worker_reaped);
        sched_yield();
      }

      if (!worker_reaped) {
        ASSERT_EQ(HANDLE_EINTR(waitpid(worker_pid, nullptr, 0)), worker_pid);
      }

      // Release any surviving grandchildren so they verify `/proc/self/cgroup` does not refer to
      // the deleted cgroup.
      release_pipe.WriteSide().reset();
      while (true) {
        int status = 0;
        pid_t reaped = HANDLE_EINTR(waitpid(-1, &status, 0));
        if (reaped <= 0) {
          break;
        }
        if (WIFEXITED(status)) {
          EXPECT_EQ(WEXITSTATUS(status), 0) << "Surviving child observed deleted cgroup "
                                            << rel_name << " (round " << round << ")";
        }
      }
    }
  });
  EXPECT_TRUE(supervisor_helper.WaitForChildren());
}

class CgroupV1Test : public ::testing::Test {
 public:
  void SetUp() override {
    if (!test_helper::HasSysAdmin()) {
      GTEST_SKIP() << "requires CAP_SYS_ADMIN to mount cgroup";
    }
  }

  void TearDown() override {
    if (!test_helper::HasSysAdmin()) {
      return;
    }
    // If we moved tasks into our sub-cgroups, move ourselves back to the top-level root
    // so that our sub-cgroups can be cleanly deleted.
    std::string pid_str = std::to_string(getpid());
    if (!system_cgroup_root_.empty()) {
      if (!files::WriteFile(system_cgroup_root_ + "/tasks", pid_str)) {
        files::WriteFile(system_cgroup_root_ + "/cgroup.procs", pid_str);
      }
    }
    for (const auto& mountpoint : cgroup_mountpoints_) {
      if (!files::WriteFile(mountpoint.path() + "/tasks", pid_str)) {
        files::WriteFile(mountpoint.path() + "/cgroup.procs", pid_str);
      }
    }

    for (auto path = cgroup_paths_.rbegin(); path != cgroup_paths_.rend(); path++) {
      EXPECT_THAT(rmdir(path->c_str()), SyscallSucceeds()) << "Could not delete " << *path << "";
    }
    for (auto mountpoint = cgroup_mountpoints_.rbegin(); mountpoint != cgroup_mountpoints_.rend();
         mountpoint++) {
      EXPECT_THAT(umount((mountpoint->path()).c_str()), SyscallSucceeds());
    }
  }

  std::string MountCgroupV1(const std::string& options) {
    auto& mountpoint = cgroup_mountpoints_.emplace_back();
    if (mount("none", mountpoint.path().c_str(), "cgroup", 0, options.c_str()) == -1) {
      if (errno == EBUSY) {
        // The controller is already mounted by the system. Let's discover where it is mounted.
        std::ifstream mounts("/proc/mounts");
        std::string line;
        std::string existing_mount;
        while (std::getline(mounts, line)) {
          std::istringstream iss(line);
          std::string spec, path, type, opts;
          if (iss >> spec >> path >> type >> opts) {
            if (type == "cgroup") {
              std::istringstream opts_stream(opts);
              std::string opt;
              while (std::getline(opts_stream, opt, ',')) {
                if (opt == options) {
                  existing_mount = path;
                  break;
                }
              }
            }
          }
          if (!existing_mount.empty())
            break;
        }

        if (existing_mount.empty()) {
          if (options == "cpu" && std::filesystem::exists("/sys/fs/cgroup/cpu")) {
            existing_mount = "/sys/fs/cgroup/cpu";
          }
        }

        if (existing_mount.empty()) {
          cgroup_mountpoints_.pop_back();
          return "";
        }

        if (!existing_mount.empty()) {
          // We found the system's mount point. Remove our ScopedTempDir since we won't use it.
          cgroup_mountpoints_.pop_back();
          system_cgroup_root_ = existing_mount;

          // Create a dedicated sub-cgroup inside the system's mount to serve as our isolated test
          // root.
          std::string test_root = existing_mount + "/starnix_test_" + std::to_string(getpid());
          if (mkdir(test_root.c_str(), 0777) == -1 && errno != EEXIST) {
            ADD_FAILURE() << "Could not create sub-cgroup " << test_root << ": " << strerror(errno);
          } else {
            cgroup_paths_.push_back(test_root);
            return test_root;
          }
        }
      }
      ADD_FAILURE() << "mount failed with " << strerror(errno);
      return mountpoint.path();
    }
    return mountpoint.path();
  }

  void CreateCgroup(std::string path, mode_t mode = 0777) {
    ASSERT_THAT(mkdir(path.c_str(), mode), SyscallSucceeds()) << "Could not create " << path;
    cgroup_paths_.push_back(std::move(path));
  }

 private:
  std::vector<std::string> cgroup_paths_;
  std::vector<test_helper::ScopedTempDir> cgroup_mountpoints_;
  std::string system_cgroup_root_;
};

TEST_F(CgroupV1Test, MountAndBasicFiles) {
  std::string root = MountCgroupV1("none,name=starnix_test");
  if (root.empty()) {
    GTEST_SKIP() << "cgroup v1 is unavailable on this Linux system";
    return;
  }

  struct stat buffer;
  ASSERT_THAT(stat((root + "/tasks").c_str(), &buffer), SyscallSucceeds());
  ASSERT_THAT(stat((root + "/cgroup.procs").c_str(), &buffer), SyscallSucceeds());

  // Create child cgroup.
  std::string child = root + "/child";
  CreateCgroup(child);

  ASSERT_THAT(stat((child + "/tasks").c_str(), &buffer), SyscallSucceeds());
  ASSERT_THAT(stat((child + "/cgroup.procs").c_str(), &buffer), SyscallSucceeds());
}

TEST_F(CgroupV1Test, MoveTaskAndProcfs) {
  std::string root = MountCgroupV1("none,name=starnix_test");
  if (root.empty()) {
    GTEST_SKIP() << "cgroup v1 is unavailable on this Linux system";
  }
  std::string child = root + "/child";
  CreateCgroup(child);

  std::string pid_str = std::to_string(getpid());

  // Move self to child cgroup.
  ASSERT_TRUE(files::WriteFile(child + "/tasks", pid_str));

  // Check /proc/self/cgroup.
  std::string cgroup_contents;
  ASSERT_TRUE(files::ReadFileToString("/proc/self/cgroup", &cgroup_contents));
  EXPECT_NE(cgroup_contents.find("/child"), std::string::npos)
      << "Could not find /child cgroup entry in /proc/self/cgroup:\n"
      << cgroup_contents;

  // Move self back to root cgroup.
  ASSERT_TRUE(files::WriteFile(root + "/tasks", pid_str));
}

TEST_F(CgroupV1Test, InvalidPidFails) {
  std::string root = MountCgroupV1("none,name=starnix_test");
  if (root.empty()) {
    GTEST_SKIP() << "cgroup v1 is unavailable on this Linux system";
  }

  fbl::unique_fd tasks_fd(open((root + "/tasks").c_str(), O_WRONLY));
  ASSERT_TRUE(tasks_fd.is_valid()) << strerror(errno);
  EXPECT_THAT(write(tasks_fd.get(), "99999999\n", 9), SyscallFailsWithErrno(ESRCH));

  fbl::unique_fd procs_fd(open((root + "/cgroup.procs").c_str(), O_WRONLY));
  ASSERT_TRUE(procs_fd.is_valid()) << strerror(errno);
  EXPECT_THAT(write(procs_fd.get(), "99999999\n", 9), SyscallFailsWithErrno(ESRCH));
}

TEST_F(CgroupV1Test, RmdirWithTasksFails) {
  std::string root = MountCgroupV1("none,name=starnix_test");
  if (root.empty()) {
    GTEST_SKIP() << "cgroup v1 is unavailable on this Linux system";
  }
  std::string child = root + "/child";
  CreateCgroup(child);

  std::string pid_str = std::to_string(getpid());
  ASSERT_TRUE(files::WriteFile(child + "/tasks", pid_str));

  EXPECT_THAT(rmdir(child.c_str()), SyscallFailsWithErrno(EBUSY));

  // Move back to root so teardown can succeed.
  ASSERT_TRUE(files::WriteFile(root + "/tasks", pid_str));
}

TEST_F(CgroupV1Test, MultiMountsWithDifferentNaming) {
  test_helper::ScopedTempDir mnt_foo;
  test_helper::ScopedTempDir mnt_bar;

  // 1. Mount hierarchy_foo.
  auto mount_foo = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMount::Mount(
      "none", mnt_foo.path(), "cgroup", 0, "none,name=hierarchy_foo"));

  // 2. Mount hierarchy_bar.
  auto mount_bar = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMount::Mount(
      "none", mnt_bar.path(), "cgroup", 0, "none,name=hierarchy_bar"));

  // 3. Verify distinctness: create a group in foo, ensure it does not appear in bar.
  std::string subgroup_foo = mnt_foo.path() + "/subgroup_only_in_foo";
  ASSERT_THAT(mkdir(subgroup_foo.c_str(), 0777), SyscallSucceeds());
  auto cleanup_subgroup =
      fit::defer([&]() { EXPECT_THAT(rmdir(subgroup_foo.c_str()), SyscallSucceeds()); });

  struct stat st;
  std::string should_not_exist_in_bar = mnt_bar.path() + "/subgroup_only_in_foo";
  EXPECT_THAT(stat(should_not_exist_in_bar.c_str(), &st), SyscallFailsWithErrno(ENOENT));
}

TEST_F(CgroupV1Test, CpusetController) {
  std::string root = MountCgroupV1("cpuset");
  if (root.empty()) {
    GTEST_SKIP() << "cgroup v1 cpuset is unavailable on this Linux system";
  }

  std::string cpuset_suffix = "/cpus";
  struct stat buffer;
  if (stat((root + "/cpus").c_str(), &buffer) != 0) {
    if (stat((root + "/cpuset.cpus").c_str(), &buffer) == 0) {
      cpuset_suffix = "/cpuset.cpus";
    } else {
      FAIL() << "Neither cpus nor cpuset.cpus exists in " << root;
    }
  }

  ASSERT_THAT(stat((root + cpuset_suffix).c_str(), &buffer), SyscallSucceeds());

  // Read default CPUs. It should not be empty.
  std::ifstream cpus_file(root + cpuset_suffix);
  std::string cpus_str;
  std::getline(cpus_file, cpus_str);
  cpus_file.close();
  EXPECT_FALSE(cpus_str.empty());

  // Create child cgroup.
  std::string child = root + "/child";
  CreateCgroup(child);
  ASSERT_THAT(stat((child + cpuset_suffix).c_str(), &buffer), SyscallSucceeds());

  // Write to child cpus and read back.
  ASSERT_TRUE(files::WriteFile(child + cpuset_suffix, "0"));
  std::string child_cpus_str;
  ASSERT_TRUE(files::ReadFileToString(child + cpuset_suffix, &child_cpus_str));
  EXPECT_EQ(child_cpus_str, "0\n");

  // Write invalid CPU (assuming we don't have 9999 CPUs).
  fbl::unique_fd fd(open((child + cpuset_suffix).c_str(), O_WRONLY));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);
  EXPECT_THAT(write(fd.get(), "9999\n", 5), SyscallFailsWithErrno(ERANGE));

  // Write invalid CPU range where start > end.
  EXPECT_THAT(write(fd.get(), "2-1\n", 4), SyscallFailsWithErrno(EINVAL));

  // Write invalid CPU range where end is out of range.
  EXPECT_THAT(write(fd.get(), "0-9999\n", 7), SyscallFailsWithErrno(ERANGE));
  fd.reset();

  // Write valid range "0-0".
  ASSERT_TRUE(files::WriteFile(child + cpuset_suffix, "0-0\n"));
  ASSERT_TRUE(files::ReadFileToString(child + cpuset_suffix, &child_cpus_str));
  EXPECT_EQ(child_cpus_str, "0\n");

  // Write valid multi-CPU range if system has multiple CPUs.
  long num_cpus = sysconf(_SC_NPROCESSORS_CONF);
  if (num_cpus >= 2) {
    ASSERT_TRUE(files::WriteFile(child + cpuset_suffix, "0-1\n"));
    ASSERT_TRUE(files::ReadFileToString(child + cpuset_suffix, &child_cpus_str));
    EXPECT_EQ(child_cpus_str, "0-1\n");
  }
}

TEST_F(CgroupV1Test, RootDirectoryPermissions) {
  std::string root = MountCgroupV1("none,name=starnix_test");
  if (root.empty()) {
    GTEST_SKIP() << "cgroup v1 is unavailable on this Linux system";
    return;
  }
  struct stat st;
  ASSERT_THAT(stat(root.c_str(), &st), SyscallSucceeds());
  EXPECT_TRUE(S_ISDIR(st.st_mode));
  EXPECT_EQ(st.st_mode & 0777, 0555u);
}

TEST_F(CgroupV1Test, MkdirWithPermissions) {
  std::string root = MountCgroupV1("none,name=starnix_test");
  if (root.empty()) {
    GTEST_SKIP() << "cgroup v1 is unavailable on this Linux system";
    return;
  }
  mode_t old_umask = umask(0);
  auto restore_umask = fit::defer([old_umask]() { umask(old_umask); });

  std::string child = root + "/child_mode";
  CreateCgroup(child, 0700);

  struct stat st;
  ASSERT_THAT(stat(child.c_str(), &st), SyscallSucceeds());
  EXPECT_TRUE(S_ISDIR(st.st_mode));
  EXPECT_EQ(st.st_mode & 0777, 0700u);
}

}  // namespace
