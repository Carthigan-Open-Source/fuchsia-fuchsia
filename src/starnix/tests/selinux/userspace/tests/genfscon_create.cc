// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fcntl.h>
#include <lib/fit/defer.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <sys/sysmacros.h>
#include <syscall.h>
#include <unistd.h>

#include <string>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>

#include "src/starnix/tests/selinux/userspace/util.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace {

// The FUSE implementation will write to this fd to signal readiness.
constexpr int kFuseReadyFd = 3;

// Returns the path to a binary under the test package's `data` directory.
std::string PathForExec(std::string_view binary_name) {
  return "data/bin/" + std::string(binary_name);
}

class GenfsconCreateTest : public ::testing::Test {
 protected:
  static void SetUpTestSuite() {
    ASSERT_THAT(EnsureDeviceNode("/dev/fuse", S_IFCHR | 0666, makedev(10, 229)),
                SyscallResultIsOk());
    ASSERT_THAT(mkdir("/fuse", 0755),
                testing::AnyOf(SyscallSucceeds(), SyscallFailsWithErrno(EEXIST)));
  }
};

TEST_F(GenfsconCreateTest, Create) {
  // Pipe used to confirm that the filesystem is ready.
  int pipe_ends[2];
  SAFE_SYSCALL(pipe(pipe_ends));
  fbl::unique_fd pipe_in(pipe_ends[1]);
  fbl::unique_fd pipe_out(pipe_ends[0]);

  test_helper::ForkHelper fork_helper;
  fork_helper.RunInForkedProcess([&] {
    std::string binary_name = "fuse_memfs_bin";
    std::string path_for_exec = PathForExec(binary_name);
    std::string fuse_dev = "/dev/fuse";
    std::string path = "/fuse";

    // The fuse_memfs program writes to fd 3 to signal that the fs is ready.
    SAFE_SYSCALL(dup2(pipe_in.get(), kFuseReadyFd));
    char* const args[] = {binary_name.data(), fuse_dev.data(), path.data(), nullptr};
    SAFE_SYSCALL(execv(path_for_exec.c_str(), args));
  });

  char buf;
  ASSERT_THAT(read(pipe_out.get(), &buf, 1), SyscallSucceedsWithValue(1));

  auto enforce = ScopedEnforcement::SetEnforcing();
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:genfscon_create_t:s0", [&] {
    int fd;
    EXPECT_THAT((fd = open("/fuse/test", O_WRONLY | O_CREAT, 0755)), SyscallSucceeds());
    EXPECT_THAT(GetLabel(fd), "system_u:object_r:fuse_t:s0");
    close(fd);
    EXPECT_THAT(GetLabel("/fuse/test"), "system_u:object_r:fuse_t:s0");
  }));

  // The child process serving the FUSE filesystem will exit on umount.
  SAFE_SYSCALL(umount("/fuse"));
}

TEST_F(GenfsconCreateTest, FsCreateCon) {
  // Pipe used to confirm that the filesystem is ready.
  int pipe_ends[2];
  SAFE_SYSCALL(pipe(pipe_ends));
  fbl::unique_fd pipe_in(pipe_ends[1]);
  fbl::unique_fd pipe_out(pipe_ends[0]);

  test_helper::ForkHelper fork_helper;
  fork_helper.RunInForkedProcess([&] {
    std::string binary_name = "fuse_memfs_bin";
    std::string path_for_exec = PathForExec(binary_name);
    std::string fuse_dev = "/dev/fuse";
    std::string path = "/fuse";

    // The fuse_memfs program writes to fd 3 to signal that the fs is ready.
    SAFE_SYSCALL(dup2(pipe_in.get(), kFuseReadyFd));
    char* const args[] = {binary_name.data(), fuse_dev.data(), path.data(), nullptr};
    SAFE_SYSCALL(execv(path_for_exec.c_str(), args));
  });

  char buf;
  ASSERT_THAT(read(pipe_out.get(), &buf, 1), SyscallSucceedsWithValue(1));

  auto enforce = ScopedEnforcement::SetEnforcing();
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:genfscon_create_t:s0", [&] {
    auto fscreate = ScopedTaskAttrResetter::SetTaskAttr(
        "fscreate", "test_u:object_r:genfscon_fscreate_file_t:s0");
    int fd;
    EXPECT_THAT((fd = open("/fuse/test", O_WRONLY | O_CREAT, 0755)), SyscallSucceeds());
    EXPECT_THAT(GetLabel(fd), "system_u:object_r:fuse_t:s0");
    close(fd);
    EXPECT_THAT(GetLabel("/fuse/test"), "system_u:object_r:fuse_t:s0");
  }));

  // The child process serving the FUSE filesystem will exit on umount.
  SAFE_SYSCALL(umount("/fuse"));
}

TEST(GenfsconRootRuleTest, ClassSpecificRootRuleLabelsSuperblock) {
  test_helper::ScopedTempDir temp_dir;
  auto mount = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMount::Mount("none", temp_dir.path(), "ramfs", 0, ""));

  auto enforce = ScopedEnforcement::SetEnforcing();
  EXPECT_THAT(GetLabel(temp_dir.path()),
              SyscallResultIsOk("system_u:object_r:test_genfscon_create_ramfs_dir_t:s0"));

  // `test_genfscon_create_ramfs_statfs_t` is only allowed `filesystem { getattr }` on
  // `test_genfscon_create_ramfs_dir_t`, confirming the superblock matches the `-d` root rule rather
  // than `--` or `unlabeled_t`.
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_genfscon_create_ramfs_statfs_t:s0", [&] {
    struct statfs fs_info;
    EXPECT_THAT(statfs(temp_dir.path().c_str(), &fs_info), SyscallSucceeds());
  }));
}

TEST_F(IsolatedMountNamespaceTest, GenfsconUnmatchedClassFallsBackToUnlabeled) {
  test_helper::ScopedTempDir temp_dir;
  std::string root_path = temp_dir.path() + "/cgroup2_mnt";
  ASSERT_THAT(mkdir(root_path.c_str(), 0755), SyscallSucceeds());
  auto mount = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMount::Mount("none", root_path, "cgroup2", 0, ""));

  std::string child = root_path + "/unmatched_child";
  ASSERT_THAT(mkdir(child.c_str(), 0755), SyscallSucceeds());
  auto cleanup = fit::defer([&] { EXPECT_THAT(rmdir(child.c_str()), SyscallSucceeds()); });

  auto enforce = ScopedEnforcement::SetEnforcing();
  // Directories match the `-d` root rule.
  EXPECT_THAT(GetLabel(root_path),
              SyscallResultIsOk("system_u:object_r:test_genfscon_create_cgroup2_dir_t:s0"));
  EXPECT_THAT(GetLabel(child),
              SyscallResultIsOk("system_u:object_r:test_genfscon_create_cgroup2_dir_t:s0"));

  // Regular files (`cgroup.procs`) have no matching rule under `-d`-only `genfscon cgroup2`
  // statements, so they fall back to the `unlabeled` initial SID rather than failing.
  EXPECT_THAT(GetLabel(root_path + "/cgroup.procs"),
              SyscallResultIsOk("unlabeled_u:unlabeled_r:unlabeled_t:s0"));
  EXPECT_THAT(GetLabel(child + "/cgroup.procs"),
              SyscallResultIsOk("unlabeled_u:unlabeled_r:unlabeled_t:s0"));
}

TEST_F(IsolatedMountNamespaceTest, GenfsconWildcardDisabledMatchesLiterally) {
  constexpr char kPolicyCap[] = "genfs_seclabel_wildcard";
  // `genfs_seclabel_wildcard` was introduced in Linux 6.16.
  // TODO(https://fxbug.dev/515346567): Assert `IsPolicyCapSupported` unconditionally once the
  // Linux host tests run on a kernel >= 6.16.
  if (test_helper::IsStarnix() || test_helper::IsKernelVersionAtLeast(6, 16)) {
    ASSERT_TRUE(IsPolicyCapSupported(kPolicyCap));
  }
  ASSERT_FALSE(IsPolicyCapEnabled(kPolicyCap));

  test_helper::ScopedTempDir temp_dir;
  std::string root_path = temp_dir.path() + "/cgroup2_mnt";
  ASSERT_THAT(mkdir(root_path.c_str(), 0755), SyscallSucceeds());
  auto mount = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMount::Mount("none", root_path, "cgroup2", 0, ""));

  std::string lit_star = root_path + "/a*b";
  ASSERT_THAT(mkdir(lit_star.c_str(), 0755), SyscallSucceeds());
  auto cleanup_lit_star =
      fit::defer([&] { EXPECT_THAT(rmdir(lit_star.c_str()), SyscallSucceeds()); });

  std::string non_star = root_path + "/axb";
  ASSERT_THAT(mkdir(non_star.c_str(), 0755), SyscallSucceeds());
  auto cleanup_non_star =
      fit::defer([&] { EXPECT_THAT(rmdir(non_star.c_str()), SyscallSucceeds()); });

  std::string lit_qmark = root_path + "/c?d";
  ASSERT_THAT(mkdir(lit_qmark.c_str(), 0755), SyscallSucceeds());
  auto cleanup_lit_qmark =
      fit::defer([&] { EXPECT_THAT(rmdir(lit_qmark.c_str()), SyscallSucceeds()); });

  std::string non_qmark = root_path + "/cxd";
  ASSERT_THAT(mkdir(non_qmark.c_str(), 0755), SyscallSucceeds());
  auto cleanup_non_qmark =
      fit::defer([&] { EXPECT_THAT(rmdir(non_qmark.c_str()), SyscallSucceeds()); });

  auto enforce = ScopedEnforcement::SetEnforcing();
  EXPECT_THAT(GetLabel(lit_star),
              SyscallResultIsOk("system_u:object_r:test_genfscon_create_cgroup2_star_t:s0"));
  EXPECT_THAT(GetLabel(non_star),
              SyscallResultIsOk("system_u:object_r:test_genfscon_create_cgroup2_dir_t:s0"));
  EXPECT_THAT(GetLabel(lit_qmark),
              SyscallResultIsOk("system_u:object_r:test_genfscon_create_cgroup2_qmark_t:s0"));
  EXPECT_THAT(GetLabel(non_qmark),
              SyscallResultIsOk("system_u:object_r:test_genfscon_create_cgroup2_dir_t:s0"));
}

}  // namespace

extern std::string GetTestPolicyName() { return "genfscon_create_policy"; }
