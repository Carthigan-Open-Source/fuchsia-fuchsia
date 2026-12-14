// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_STARNIX_TESTS_SYSCALLS_CPP_CGROUP_TEST_BASE_H_
#define SRC_STARNIX_TESTS_SYSCALLS_CPP_CGROUP_TEST_BASE_H_

#include <fcntl.h>
#include <sys/stat.h>
#include <unistd.h>

#include <algorithm>
#include <cerrno>
#include <cstring>
#include <sstream>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

#include <fbl/unique_fd.h>
#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/lib/files/file.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

// Defines a 2-parameter GMock matcher for `EXPECT_THAT(path, HasUidAndGid(uid, gid))`.
// Calls `stat()` on the matched path (`arg`), checks `st_uid`/`st_gid`, and reports the actual
// owner (or `errno`) on mismatch.
MATCHER_P2(HasUidAndGid, expected_uid, expected_gid, "") {
  struct stat st;
  if (stat(arg.c_str(), &st) != 0) {
    const int err = errno;
    *result_listener << "stat failed with errno " << err << " (" << strerror(err) << ")";
    return false;
  }
  *result_listener << "actual UID is " << st.st_uid << ", GID is " << st.st_gid;
  return st.st_uid == expected_uid && st.st_gid == expected_gid;
}

// Base GTest fixture for cgroup v2 tests. Mounts cgroup2 in a temporary directory during `SetUp`,
// removes cgroups created via `CreateCgroup` in reverse creation order during `TearDown`, and
// unmounts all cgroup2 mountpoints on destruction.
class CgroupTestBase : public ::testing::Test {
 protected:
  static constexpr char kProcsFile[] = "cgroup.procs";
  static constexpr char kSubtreeControlFile[] = "cgroup.subtree_control";

  void SetUp() override {
    if (!test_helper::IsStarnix() && !test_helper::HasSysAdmin()) {
      // From https://docs.kernel.org/admin-guide/cgroup-v2.html#interaction-with-other-namespaces
      // mounting cgroup requires CAP_SYS_ADMIN.
      GTEST_SKIP() << "requires CAP_SYS_ADMIN to mount cgroup";
    }
    ASSERT_TRUE(test_helper::HasSysAdmin()) << "requires CAP_SYS_ADMIN to mount cgroup";
    MountCgroup2();
    ASSERT_FALSE(cgroup_mounts_.empty());
  }

  void TearDown() override {
    if (restore_self_to_root_procs_ && !cgroup_mounts_.empty()) {
      std::string root_procs_path = root_path() + "/" + kProcsFile;
      std::string pid_string = std::to_string(getpid());
      fbl::unique_fd procs_fd(open(root_procs_path.c_str(), O_WRONLY));
      EXPECT_THAT(procs_fd.get(), SyscallSucceeds());
      if (procs_fd.is_valid()) {
        EXPECT_THAT(write(procs_fd.get(), pid_string.c_str(), pid_string.length()),
                    SyscallSucceeds());
      }
    }

    // Remove paths created by the test in reverse creation order.
    // cgroup2 filesystem persists on the system after umounting, and lingering subdirectories can
    // cause subsequent tests to fail.
    for (auto path = cgroup_paths_.rbegin(); path != cgroup_paths_.rend(); ++path) {
      EXPECT_THAT(rmdir(path->c_str()), SyscallSucceeds()) << "Could not delete " << *path;
    }
  }

  // Returns the path of the first mountpoint.
  std::string root_path() const { return cgroup_mountpoints_[0].path(); }

  // Creates a temp directory and mounts cgroup2 on it. Returns the mountpoint path.
  std::string MountCgroup2() {
    auto& mountpoint = cgroup_mountpoints_.emplace_back();
    auto mount_res = test_helper::ScopedMount::Mount("", mountpoint.path(), "cgroup2");
    EXPECT_THAT(mount_res, SyscallResultIsOk()) << "mount(cgroup2) failed";
    if (mount_res.is_ok()) {
      cgroup_mounts_.push_back(std::move(mount_res.value()));
    }
    return mountpoint.path();
  }

  [[nodiscard]] testing::AssertionResult CreateCgroup(std::string path, mode_t mode = 0777) {
    if (mkdir(path.c_str(), mode) != 0) {
      const int err = errno;
      return testing::AssertionFailure()
             << "mkdir(" << path << ") failed: " << strerror(err) << " (" << err << ")";
    }
    cgroup_paths_.push_back(std::move(path));
    return testing::AssertionSuccess();
  }

  [[nodiscard]] testing::AssertionResult DeleteCgroup(const std::string& path) {
    auto it = std::ranges::find(cgroup_paths_, path);
    if (it == cgroup_paths_.end()) {
      return testing::AssertionFailure() << path << " not found in tracked cgroups";
    }
    if (rmdir(path.c_str()) != 0) {
      const int err = errno;
      return testing::AssertionFailure()
             << "rmdir(" << path << ") failed: " << strerror(err) << " (" << err << ")";
    }
    cgroup_paths_.erase(it);
    return testing::AssertionSuccess();
  }

  static std::string ReadFile(const std::string& path) {
    fbl::unique_fd fd(open(path.c_str(), O_RDONLY));
    EXPECT_THAT(fd.get(), SyscallSucceeds()) << "Unable to open " << path;
    if (!fd.is_valid()) {
      return {};
    }
    std::string contents;
    EXPECT_TRUE(files::ReadFileDescriptorToString(fd.get(), &contents))
        << "Unable to read " << path;
    return contents;
  }

  static bool FileContainsToken(const std::string& path, std::string_view token) {
    std::istringstream iss(ReadFile(path));
    std::string word;
    while (iss >> word) {
      if (word == token) {
        return true;
      }
    }
    return false;
  }

  [[nodiscard]] static testing::AssertionResult WriteSubtreeControl(const std::string& cgroup_path,
                                                                    std::string_view value) {
    std::string subtree_path = cgroup_path + "/" + kSubtreeControlFile;
    fbl::unique_fd fd(open(subtree_path.c_str(), O_WRONLY));
    if (!fd.is_valid()) {
      const int err = errno;
      return testing::AssertionFailure()
             << "open(" << subtree_path << ") failed: " << strerror(err) << " (" << err << ")";
    }
    ssize_t written = write(fd.get(), value.data(), value.size());
    if (written < 0) {
      const int err = errno;
      return testing::AssertionFailure() << "write(" << subtree_path << ", \"" << value
                                         << "\") failed: " << strerror(err) << " (" << err << ")";
    }
    if (std::cmp_not_equal(written, value.size())) {
      return testing::AssertionFailure() << "short write to " << subtree_path << ": wrote "
                                         << written << " of " << value.size() << " bytes";
    }
    return testing::AssertionSuccess();
  }

  [[nodiscard]] testing::AssertionResult EnableRootController(std::string_view controller) const {
    std::string root_subtree_path = root_path() + "/" + kSubtreeControlFile;
    if (FileContainsToken(root_subtree_path, controller)) {
      return testing::AssertionSuccess();
    }
    std::string cmd = "+";
    cmd.append(controller);
    return WriteSubtreeControl(root_path(), cmd);
  }

  void RestoreSelfToRootOnTearDown() { restore_self_to_root_procs_ = true; }

 private:
  // `cgroup_mounts_` must be declared after `cgroup_mountpoints_` so mounts are unmounted before
  // their temporary mountpoint directories are removed.
  std::vector<test_helper::ScopedTempDir> cgroup_mountpoints_;
  std::vector<test_helper::ScopedMount> cgroup_mounts_;

  // Paths to be removed after a test has completed.
  std::vector<std::string> cgroup_paths_;

  // Whether `TearDown` should move `getpid()` back to the root cgroup before removing sub-cgroups.
  bool restore_self_to_root_procs_ = false;
};

#endif  // SRC_STARNIX_TESTS_SYSCALLS_CPP_CGROUP_TEST_BASE_H_
