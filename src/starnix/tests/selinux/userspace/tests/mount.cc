// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fcntl.h>
#include <lib/fit/defer.h>
#include <lib/stdcompat/string_view.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <sys/syscall.h>
#include <unistd.h>

#include <string>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>
#include <linux/magic.h>

#include "src/starnix/tests/selinux/userspace/util.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace {

const char* kSelinuxMountOptions[] = {"context", "fscontext", "defcontext", "rootcontext"};

class MountOptionValidationTest : public ::testing::TestWithParam<const char*> {};

TEST_P(MountOptionValidationTest, RejectedWhenInvalid) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Not running with sysadmin capabilities, skipping suite.";
  }

  const char* option_name = GetParam();
  test_helper::ScopedTempDir mount_dir;

  // Providing a security context that is not valid in the loaded policy should result in EINVAL.
  std::string options = std::string(option_name) + "=test_u:object_r:invalid_context_t:s0";
  EXPECT_THAT(mount("tmpfs", mount_dir.path().c_str(), "tmpfs", 0, options.c_str()),
              SyscallFailsWithErrno(EINVAL));
}

INSTANTIATE_TEST_SUITE_P(MountTests, MountOptionValidationTest,
                         ::testing::ValuesIn(kSelinuxMountOptions),
                         [](const testing::TestParamInfo<const char*>& info) {
                           return info.param;
                         });

constexpr char kConflictingMountOptions[] =
    "context=test_u:object_r:test_mount_fscontext_t:s0,"
    "defcontext=test_u:object_r:test_mount_fscontext_t:s0";

class ConflictingMountOptionsTest : public ::testing::TestWithParam<const char*> {};

TEST_P(ConflictingMountOptionsTest, RejectedWithEINVAL) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Not running with sysadmin capabilities, skipping suite.";
  }

  const char* fs_type = GetParam();
  test_helper::ScopedTempDir mount_dir;

  EXPECT_THAT(test_helper::ScopedMount::Mount(fs_type, mount_dir.path(), fs_type,
                                              /* mountflags = */ 0, kConflictingMountOptions),
              SyscallResultIsErrno(EINVAL));
}

INSTANTIATE_TEST_SUITE_P(MountTests, ConflictingMountOptionsTest,
                         ::testing::Values("tmpfs", "devpts"),
                         [](const testing::TestParamInfo<const char*>& info) {
                           return info.param;
                         });

TEST(MountTest, TracefsInvalidMountOptionsRejected) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Not running with sysadmin capabilities, skipping suite.";
  }

  constexpr char kInvalidContextOpt[] = "context=test_u:object_r:invalid_context_t:s0";
  constexpr char kMismatchedValidContextOpt[] = "context=test_u:object_r:test_mount_fscontext_t:s0";

  // Verify conflicting options and invalid contexts are rejected before any valid `tracefs` mount
  // (and do not panic or poison subsequent mounts).
  test_helper::ScopedTempDir initial_bad_mount_dir;
  EXPECT_THAT(test_helper::ScopedMount::Mount("tracefs", initial_bad_mount_dir.path(), "tracefs",
                                              /* mountflags = */ 0, kConflictingMountOptions),
              SyscallResultIsErrno(EINVAL));
  EXPECT_THAT(test_helper::ScopedMount::Mount("tracefs", initial_bad_mount_dir.path(), "tracefs",
                                              /* mountflags = */ 0, kInvalidContextOpt),
              SyscallResultIsErrno(EINVAL));

  {
    test_helper::ScopedTempDir valid_mount_dir;
    auto mounted = test_helper::ScopedMount::Mount("tracefs", valid_mount_dir.path(), "tracefs");
    ASSERT_THAT(mounted, SyscallResultIsOk());

    // Verify conflicting, invalid, and mismatched SELinux options are still rejected on a
    // subsequent `tracefs` mount while the singleton `tracefs` instance is cached.
    test_helper::ScopedTempDir second_bad_mount_dir;
    EXPECT_THAT(test_helper::ScopedMount::Mount("tracefs", second_bad_mount_dir.path(), "tracefs",
                                                /* mountflags = */ 0, kConflictingMountOptions),
                SyscallResultIsErrno(EINVAL));
    EXPECT_THAT(test_helper::ScopedMount::Mount("tracefs", second_bad_mount_dir.path(), "tracefs",
                                                /* mountflags = */ 0, kInvalidContextOpt),
                SyscallResultIsErrno(EINVAL));
    EXPECT_THAT(test_helper::ScopedMount::Mount("tracefs", second_bad_mount_dir.path(), "tracefs",
                                                /* mountflags = */ 0, kMismatchedValidContextOpt),
                SyscallResultIsErrno(EINVAL));
  }

  // On Starnix, `tracefs` is unpinned when unmounted so the weak singleton cache drops the
  // superblock and a subsequent mount with SELinux options succeeds with the requested context.
  // Linux keeps an internal in-kernel `tracefs` reference across user unmounts, rejecting
  // `context=`.
  if (test_helper::IsStarnix()) {
    test_helper::ScopedTempDir remount_dir;
    auto remounted = test_helper::ScopedMount::Mount(
        "tracefs", remount_dir.path(), "tracefs", /* mountflags = */ 0, kMismatchedValidContextOpt);
    ASSERT_THAT(remounted, SyscallResultIsOk());
    EXPECT_THAT(GetLabel(remount_dir.path()),
                SyscallResultIsOk("test_u:object_r:test_mount_fscontext_t:s0"));
  }
}

TEST(MountTest, NoSelinuxMountOptions) {
  test_helper::ScopedTempDir mount_dir;
  ASSERT_THAT(
      mount("tmpfs", mount_dir.path().c_str(), "tmpfs", MS_NOEXEC | MS_NOSUID | MS_NODEV, 0),
      SyscallSucceeds());

  std::string mount_options = MountOptionsFor(mount_dir.path());

  EXPECT_TRUE(cpp23::contains(mount_options, "nosuid"));
  EXPECT_TRUE(cpp23::contains(mount_options, "noexec"));
  EXPECT_TRUE(cpp23::contains(mount_options, "nodev"));
}

TEST(MountTest, WithContextOption) {
  test_helper::ScopedTempDir mount_dir;
  ASSERT_THAT(mount("tmpfs", mount_dir.path().c_str(), "tmpfs", MS_NOEXEC | MS_NOSUID | MS_NODEV,
                    "context=test_u:object_r:test_mount_fscontext_t:s0"),
              SyscallSucceeds());

  std::string mount_options = MountOptionsFor(mount_dir.path());

  EXPECT_FALSE(cpp23::contains(mount_options, "seclabel"));
  EXPECT_TRUE(cpp23::contains(mount_options, "context="));
}

TEST(MountTest, WithSeclabel) {
  // Base policy uses "fs_use_trans" labeling scheme for "tmpfs", which should report "seclabel".
  test_helper::ScopedTempDir mount_dir;
  ASSERT_THAT(
      mount("tmpfs", mount_dir.path().c_str(), "tmpfs", MS_NOEXEC | MS_NOSUID | MS_NODEV, 0),
      SyscallSucceeds());

  std::string mount_options = MountOptionsFor(mount_dir.path());

  EXPECT_TRUE(cpp23::contains(mount_options, "seclabel"));
}

TEST(MountTest, WithoutSeclabel) {
  // Base policy uses "genfscon" labeling scheme for "proc", which should not report "seclabel".
  test_helper::ScopedTempDir mount_dir;
  ASSERT_THAT(mount("selinuxfs", mount_dir.path().c_str(), "selinuxfs",
                    MS_NOEXEC | MS_NOSUID | MS_NODEV, 0),
              SyscallSucceeds());

  std::string mount_options = MountOptionsFor(mount_dir.path());

  EXPECT_FALSE(cpp23::contains(mount_options, "seclabel"));
}

TEST(MountTest, SelinuxfsRejectsMountOptions) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Not running with sysadmin capabilities, skipping suite.";
  }

  test_helper::ScopedTempDir mount_dir;
  for (const char* opt_name : kSelinuxMountOptions) {
    std::string option = std::string(opt_name) + "=test_u:object_r:test_mount_fscontext_t:s0";
    EXPECT_THAT(test_helper::ScopedMount::Mount("selinuxfs", mount_dir.path(), "selinuxfs",
                                                /* mountflags = */ 0, option.c_str()),
                SyscallResultIsErrno(EINVAL))
        << option;
  }

  EXPECT_THAT(test_helper::ScopedMount::Mount("selinuxfs", mount_dir.path(), "selinuxfs",
                                              /* mountflags = */ 0,
                                              "context=test_u:object_r:invalid_context_t:s0"),
              SyscallResultIsErrno(EINVAL));

  auto mounted = test_helper::ScopedMount::Mount("selinuxfs", mount_dir.path(), "selinuxfs");
  EXPECT_THAT(mounted, SyscallResultIsOk());
}

// Verifies that the relabelfrom and relabelto checks are applied when mounting a filesystem and
// overriding the policy default security label for that filesystem type.
TEST(MountTest, FsContextRequiresRelabelFromAndTo) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Not running with sysadmin capabilities, skipping suite.";
  }

  const char* fscontext = "fscontext=test_u:object_r:test_mount_fscontext_t:s0";
  test_helper::ScopedTempDir mount_dir;

  auto enforce = ScopedEnforcement::SetEnforcing();

  // 1. Verify that mounting fails when 'relabelto' is denied.
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_mount_relabelto_denied_t:s0", [&] {
    EXPECT_THAT(mount("tmpfs", mount_dir.path().c_str(), "tmpfs", 0, fscontext),
                SyscallFailsWithErrno(EACCES));
  }));

  // 2. Verify that mounting fails when 'relabelfrom' is denied.
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_mount_relabelfrom_denied_t:s0", [&] {
    EXPECT_THAT(mount("tmpfs", mount_dir.path().c_str(), "tmpfs", 0, fscontext),
                SyscallFailsWithErrno(EACCES));
  }));

  // 3. Verify that mounting succeeds when both 'relabelfrom' and 'relabelto' are allowed.
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_mount_relabel_allowed_t:s0", [&] {
    EXPECT_THAT(mount("tmpfs", mount_dir.path().c_str(), "tmpfs", 0, fscontext), SyscallSucceeds());
  }));
}

// Verifies that the relabelfrom and relabelto checks are applied even when "fscontext=" names the
// label that the filesystem would have been given anyway.
TEST(MountTest, FsContextToSameLabelStillRequiresRelabel) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Not running with sysadmin capabilities, skipping suite.";
  }

  // "tmpfs_t" is the label the policy already assigns to "tmpfs" mounts, so this relabels the
  // filesystem to itself.
  const char* fscontext = "fscontext=system_u:object_r:tmpfs_t:s0";
  test_helper::ScopedTempDir mount_dir;

  auto enforce = ScopedEnforcement::SetEnforcing();

  // 1. Verify that mounting fails when 'relabelfrom' is denied.
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_mount_relabelfrom_denied_t:s0", [&] {
    EXPECT_THAT(mount("tmpfs", mount_dir.path().c_str(), "tmpfs", 0, fscontext),
                SyscallFailsWithErrno(EACCES));
  }));

  // 2. Verify that mounting fails when 'relabelto' is denied.
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_mount_relabelto_denied_t:s0", [&] {
    EXPECT_THAT(mount("tmpfs", mount_dir.path().c_str(), "tmpfs", 0, fscontext),
                SyscallFailsWithErrno(EACCES));
  }));

  // 3. Verify that mounting succeeds when both 'relabelfrom' and 'relabelto' are allowed.
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_mount_relabel_self_allowed_t:s0", [&] {
    EXPECT_THAT(mount("tmpfs", mount_dir.path().c_str(), "tmpfs", 0, fscontext), SyscallSucceeds());
  }));
}

// Verifies that overriding the label of the root node with "rootcontext=" is gated on the caller
// having "relabelfrom" to the filesystem, and on the overriding label being allowed to "associate"
// with it. "rootcontext=" does not change the filesystem's own label, so no "relabelto" to the
// filesystem is required, and the checks are made against the "filesystem" class rather than the
// class of the node being labeled.
TEST(MountTest, RootContextRequiresRelabelFromAndAssociate) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Not running with sysadmin capabilities, skipping suite.";
  }

  const char* rootcontext = "rootcontext=test_u:object_r:test_mount_rootcontext_t:s0";
  test_helper::ScopedTempDir mount_dir;

  auto enforce = ScopedEnforcement::SetEnforcing();

  // 1. Verify that mounting fails when 'relabelfrom' to the filesystem is denied, even though
  //    "rootcontext=" leaves the filesystem's own label untouched.
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_mount_relabelfrom_denied_t:s0", [&] {
    EXPECT_THAT(mount("tmpfs", mount_dir.path().c_str(), "tmpfs", 0, rootcontext),
                SyscallFailsWithErrno(EACCES));
  }));

  // 2. Verify that mounting fails when the overriding label is not allowed to 'associate' with
  //    the filesystem. "test_mount_fscontext_t" cannot associate with "tmpfs_t".
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_mount_rootcontext_allowed_t:s0", [&] {
    EXPECT_THAT(mount("tmpfs", mount_dir.path().c_str(), "tmpfs", 0,
                      "rootcontext=test_u:object_r:test_mount_fscontext_t:s0"),
                SyscallFailsWithErrno(EACCES));
  }));

  // 3. Verify that mounting succeeds when both 'relabelfrom' and 'associate' are allowed, that the
  //    root node takes the requested label, and that the filesystem keeps its policy-defined one.
  //    The domain holds no "dir" class relabel permissions, confirming that they are not consulted.
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_mount_rootcontext_allowed_t:s0", [&] {
    ASSERT_THAT(mount("tmpfs", mount_dir.path().c_str(), "tmpfs", 0, rootcontext),
                SyscallSucceeds());
    EXPECT_THAT(GetLabel(mount_dir.path()),
                SyscallResultIsOk("test_u:object_r:test_mount_rootcontext_t:s0"));
    EXPECT_THAT(umount(mount_dir.path().c_str()), SyscallSucceeds());
  }));
}

// Verifies the checks applied when "fscontext=" and "context=" are combined, giving the filesystem
// and the nodes it contains different labels.
TEST(MountTest, ContextWithFsContextRequiresRelabelFromAndAssociate) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Not running with sysadmin capabilities, skipping suite.";
  }

  const char* fscontext = "fscontext=test_u:object_r:test_mount_fscontext_t:s0";
  std::string options = std::string(fscontext) + ",context=test_u:object_r:test_mount_context_t:s0";
  test_helper::ScopedTempDir mount_dir;

  auto enforce = ScopedEnforcement::SetEnforcing();

  // 1. Overriding the node labels requires 'relabelfrom' to the filesystem's new label, which
  //    "test_mount_relabel_allowed_t" does not hold.
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_mount_relabel_allowed_t:s0", [&] {
    EXPECT_THAT(mount("tmpfs", mount_dir.path().c_str(), "tmpfs", 0, options.c_str()),
                SyscallFailsWithErrno(EACCES));
  }));

  // 2. Verify that the 'associate' check is made against the new label: "test_mount_rootcontext_t"
  //    may associate with "tmpfs_t", but not with "test_mount_fscontext_t".
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_mount_context_and_fscontext_t:s0", [&] {
    std::string bad_options =
        std::string(fscontext) + ",context=test_u:object_r:test_mount_rootcontext_t:s0";
    EXPECT_THAT(mount("tmpfs", mount_dir.path().c_str(), "tmpfs", 0, bad_options.c_str()),
                SyscallFailsWithErrno(EACCES));
  }));

  // 3. Verify that the nodes take the "context=" label, rather than the "fscontext=" one.
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_mount_context_and_fscontext_t:s0", [&] {
    ASSERT_THAT(mount("tmpfs", mount_dir.path().c_str(), "tmpfs", 0, options.c_str()),
                SyscallSucceeds());
    EXPECT_THAT(GetLabel(mount_dir.path()),
                SyscallResultIsOk("test_u:object_r:test_mount_context_t:s0"));
    EXPECT_THAT(umount(mount_dir.path().c_str()), SyscallSucceeds());
  }));
}

TEST(MountTest, BindRemountWithContext) {
  test_helper::ScopedTempDir source_dir;
  test_helper::ScopedTempDir target_dir;
  const char* ctx1 = "context=test_u:object_r:test_mount_fscontext_t:s0";
  const char* ctx2 = "context=test_u:object_r:test_mount_relabel_allowed_t:s0";

  auto enforce = ScopedEnforcement::SetEnforcing();

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_mount_permissive_t:s0", [&] {
    // 1. Initial mount of tmpfs with ctx1
    ASSERT_THAT(mount("tmpfs", source_dir.path().c_str(), "tmpfs", 0, ctx1), SyscallSucceeds());

    // 2. Bind mount source to target
    ASSERT_THAT(mount(source_dir.path().c_str(), target_dir.path().c_str(), nullptr, MS_BIND, 0),
                SyscallSucceeds());

    // 3. Remount the bind mount with SAME context - should succeed
    EXPECT_THAT(mount(nullptr, target_dir.path().c_str(), nullptr, MS_BIND | MS_REMOUNT, ctx1),
                SyscallSucceeds());

    // 4. Remount the bind mount with DIFFERENT context - Linux allows this (options are
    // ignored/no-op)
    EXPECT_THAT(mount(nullptr, target_dir.path().c_str(), nullptr, MS_BIND | MS_REMOUNT, ctx2),
                SyscallSucceeds());

    // 5. Verify the context is still ctx1 (it was not changed by the remount)
    EXPECT_TRUE(cpp23::contains(MountOptionsFor(target_dir.path()), "test_mount_fscontext_t"));
  }));
}

// Verify that mounting on a socket node, reached via "/proc/self/fd/", fails.
TEST(MountTest, MountSocketDenied) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Not running with sysadmin capabilities, skipping suite.";
  }

  auto enforce = ScopedEnforcement::SetEnforcing();

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_mount_relabel_self_allowed_t:s0", [&] {
    fbl::unique_fd sock(socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0));
    ASSERT_TRUE(sock.is_valid()) << "errno: " << errno;
    std::string sock_path = "/proc/self/fd/" + std::to_string(sock.get());

    // On Linux, SELinux checks an unrelated permission of the socket class ("setopt") and denies
    // the mount with EACCES. On Starnix, `sb_mount` allows the operation because "mounton" is only
    // defined for file-like classes, and the VFS subsequently rejects the mount with ENOENT.
    int expected_errno = test_helper::IsStarnix() ? ENOENT : EACCES;
    EXPECT_THAT(mount("tmpfs", sock_path.c_str(), "tmpfs", 0, nullptr),
                SyscallFailsWithErrno(expected_errno));
  }));
}

// See https://fxbug.dev/398696694: Starnix doesn't support POSIX message queues (`mq_*` syscalls
// and the `mqueue` filesystem). Must pass if/when implemented.
TEST(MountTest, MqueueNotSupported) {
  EXPECT_THAT(
      syscall(SYS_mq_open, "test_mq", O_CREAT | O_RDWR, /* mode = */ 0600, /* attr = */ nullptr),
      SyscallFailsWithErrno(ENOSYS));

  test_helper::ScopedTempDir mount_dir;
  EXPECT_THAT(mount("mqueue", mount_dir.path().c_str(), "mqueue", /* mountflags = */ 0,
                    /* data = */ nullptr),
              SyscallFailsWithErrno(ENODEV));
}

// See https://fxbug.dev/398707799: Starnix doesn't support NFS filesystems (`nfs`, `nfs4`). Must
// pass if/when implemented.
TEST(MountTest, NfsNotSupported) {
  auto filesystems = ReadFile("/proc/filesystems");
  ASSERT_THAT(filesystems, SyscallResultIsOk());
  EXPECT_FALSE(cpp23::contains(filesystems.value(), "\tnfs\n"));
  EXPECT_FALSE(cpp23::contains(filesystems.value(), "\tnfs4\n"));

  test_helper::ScopedTempDir mount_dir;
  EXPECT_THAT(
      mount("none", mount_dir.path().c_str(), "nfs", /* mountflags = */ 0, /* data = */ nullptr),
      SyscallFailsWithErrno(ENODEV));
}

// Verifies that `umount2(".")` with `cwd` pinned to an underlying permitted mount root still
// checks `filesystem { unmount }` against the stacked overmount (`selinuxfs`).
TEST(MountTest, UnmountOvermountDeniedViaDot) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Not running with sysadmin capabilities, skipping suite.";
  }

  test_helper::ScopedTempDir mount_dir;
  ASSERT_THAT(mount("tmpfs", mount_dir.path().c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  auto cleanup_under = fit::defer([&] { umount2(mount_dir.path().c_str(), MNT_DETACH); });

  fbl::unique_fd under_fd(open(mount_dir.path().c_str(), O_RDONLY | O_DIRECTORY | O_CLOEXEC));
  ASSERT_TRUE(under_fd.is_valid()) << "errno: " << errno;

  ASSERT_THAT(mount("selinuxfs", mount_dir.path().c_str(), "selinuxfs", 0, nullptr),
              SyscallSucceeds());
  auto cleanup_over = fit::defer([&] { umount2(mount_dir.path().c_str(), MNT_DETACH); });

  auto enforce = ScopedEnforcement::SetEnforcing();
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_mount_unmount_tmpfs_only_t:s0", [&] {
    ASSERT_THAT(fchdir(under_fd.get()), SyscallSucceeds());
    EXPECT_THAT(umount2(".", MNT_DETACH), SyscallFailsWithErrno(EACCES));
  }));

  struct statfs st{};
  ASSERT_THAT(statfs(mount_dir.path().c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(static_cast<unsigned long>(st.f_type), static_cast<unsigned long>(SELINUX_MAGIC));
}

// Verifies that `umount2(".")` with `cwd` pinned to a non-root directory that was subsequently
// overmounted succeeds when unmounting the overmounted filesystem is allowed.
TEST(MountTest, UnmountOvermountedNonRootCwdAllowed) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Not running with sysadmin capabilities, skipping suite.";
  }

  test_helper::ScopedTempDir mount_dir;
  fbl::unique_fd dir_fd(open(mount_dir.path().c_str(), O_RDONLY | O_DIRECTORY | O_CLOEXEC));
  ASSERT_TRUE(dir_fd.is_valid()) << "errno: " << errno;

  ASSERT_THAT(mount("tmpfs", mount_dir.path().c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  auto cleanup = fit::defer([&] { umount2(mount_dir.path().c_str(), MNT_DETACH); });

  auto enforce = ScopedEnforcement::SetEnforcing();
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_mount_unmount_tmpfs_only_t:s0", [&] {
    ASSERT_THAT(fchdir(dir_fd.get()), SyscallSucceeds());
    EXPECT_THAT(umount2(".", MNT_DETACH), SyscallSucceeds());
  }));

  EXPECT_TRUE(MountOptionsFor(mount_dir.path()).empty());
}

// Verifies that when the loaded policy defines an explicit rule for Starnix's `remotefs`, it
// takes precedence over the `ext4` fallback (`unconfined_t` in `filesystems.conf`).
TEST(MountTest, RemotefsExplicitPolicyRuleOverridesExt4Fallback) {
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "remotefs is Starnix-specific";
  }

  test_helper::ScopedTempDir mount_dir;
  auto enforce = ScopedEnforcement::SetEnforcing();

  // `test_mount_remotefs_allowed_t` holds `mount` on `test_mount_remotefs_t` and is `neverallow`ed
  // `mount` on `unconfined_t` (`ext4`).
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_mount_remotefs_allowed_t:s0", [&] {
    ASSERT_THAT(mount("/pkg/data/bin", mount_dir.path().c_str(), "remotefs", MS_RDONLY,
                      /* data = */ nullptr),
                SyscallSucceeds());
  }));

  EXPECT_TRUE(cpp23::contains(MountOptionsFor(mount_dir.path()), "seclabel"));
  EXPECT_THAT(GetLabel(mount_dir.path()), SyscallResultIsOk("system_u:file_r:file_t:s0"));
}

// Verifies that when the loaded policy has no explicit rule for `remotefs` (`minimal_policy`), it
// falls back to `ext4`'s `fs_use_xattr` configuration.
TEST(MountTest, RemotefsFallsBackToExt4WhenUnspecified) {
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "remotefs is Starnix-specific";
  }

  test_helper::ScopedTempDir mount_dir;
  auto mount_policy = ReadFile("data/policies/mount_policy");
  ASSERT_THAT(mount_policy, SyscallResultIsOk());
  auto minimal_policy = ReadFile("data/policies/minimal_policy");
  ASSERT_THAT(minimal_policy, SyscallResultIsOk());

  auto restore_policy = fit::defer([&] {
    EXPECT_THAT(WriteExistingFile("/sys/fs/selinux/load", mount_policy.value()),
                SyscallResultIsOk());
  });
  ASSERT_THAT(WriteExistingFile("/sys/fs/selinux/load", minimal_policy.value()),
              SyscallResultIsOk());

  ASSERT_THAT(mount("/pkg/data/bin", mount_dir.path().c_str(), "remotefs", MS_RDONLY,
                    /* data = */ nullptr),
              SyscallSucceeds());
  EXPECT_TRUE(cpp23::contains(MountOptionsFor(mount_dir.path()), "seclabel"));
  EXPECT_THAT(GetLabel(mount_dir.path()), SyscallResultIsOk("system_u:file_r:file_t:s0"));
}

// Verifies that `rootcontext=` overrides the in-memory root label of a read-only `remotefs` mount
// without attempting to write an on-disk xattr.
TEST(MountTest, RemotefsRootContextOnReadOnlyMount) {
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "remotefs is Starnix-specific";
  }

  test_helper::ScopedTempDir mount_dir;
  auto enforce = ScopedEnforcement::SetEnforcing();

  auto mounted =
      test_helper::ScopedMount::Mount("/pkg/data/bin", mount_dir.path(), "remotefs", MS_RDONLY,
                                      "rootcontext=system_u:object_r:unconfined_t:s0");
  ASSERT_THAT(mounted, SyscallResultIsOk());

  EXPECT_THAT(GetLabel(mount_dir.path()), SyscallResultIsOk("system_u:object_r:unconfined_t:s0"));
}

// Verifies that devpts instantiates and labels the root and ptmx at mount time
// while ignoring caller fscreate during both mount and subsequent lookup.
TEST(MountTest, DevPtsPtmxLabeledAtMountTimeIgnoresCallerFscreate) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Not running with sysadmin capabilities, skipping suite.";
  }

  auto enforce = ScopedEnforcement::SetEnforcing();
  constexpr char kFscreateLabel[] = "test_u:object_r:test_mount_rootcontext_t:s0";
  test_helper::ScopedTempDir baseline_dir;
  auto baseline_mount = test_helper::ScopedMount::Mount("devpts", baseline_dir.path(), "devpts", 0,
                                                        "newinstance,ptmxmode=0666");
  ASSERT_THAT(baseline_mount, SyscallResultIsOk());
  auto baseline_root_label = GetLabel(baseline_dir.path());
  ASSERT_THAT(baseline_root_label, SyscallResultIsOk());
  ASSERT_NE(baseline_root_label.value(), kFscreateLabel);
  auto baseline_label = GetLabel(baseline_dir.path() + "/ptmx");
  ASSERT_THAT(baseline_label, SyscallResultIsOk());
  ASSERT_NE(baseline_label.value(), kFscreateLabel);

  test_helper::ScopedTempDir test_dir;
  test_helper::ScopedMount test_mount;
  {
    auto reset_fscreate = ScopedTaskAttrResetter::SetTaskAttr("fscreate", kFscreateLabel);
    auto mount_result = test_helper::ScopedMount::Mount("devpts", test_dir.path(), "devpts", 0,
                                                        "newinstance,ptmxmode=0666");
    ASSERT_THAT(mount_result, SyscallResultIsOk());
    test_mount = std::move(mount_result).value();
    struct stat st = {};
    ASSERT_THAT(stat((test_dir.path() + "/ptmx").c_str(), &st), SyscallSucceeds());
  }

  EXPECT_THAT(GetLabel(test_dir.path()), SyscallResultIsOk(baseline_root_label.value()));
  EXPECT_THAT(GetLabel(test_dir.path() + "/ptmx"), SyscallResultIsOk(baseline_label.value()));
}

// Verifies that devpts instantiates and labels a PTY replica when ptmx is
// opened while ignoring caller fscreate during both open and subsequent lookup.
TEST(MountTest, DevPtsReplicaLabeledAtOpenIgnoresCallerFscreate) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Not running with sysadmin capabilities, skipping suite.";
  }

  auto enforce = ScopedEnforcement::SetEnforcing();
  constexpr char kFscreateLabel[] = "test_u:object_r:test_mount_rootcontext_t:s0";
  test_helper::ScopedTempDir pts_dir;
  auto pts_mount = test_helper::ScopedMount::Mount("devpts", pts_dir.path(), "devpts", 0,
                                                   "newinstance,ptmxmode=0666");
  ASSERT_THAT(pts_mount, SyscallResultIsOk());

  fbl::unique_fd baseline_main(open((pts_dir.path() + "/ptmx").c_str(), O_RDWR | O_NOCTTY));
  ASSERT_THAT(baseline_main.get(), SyscallSucceeds());
  int baseline_id = -1;
  ASSERT_THAT(ioctl(baseline_main.get(), TIOCGPTN, &baseline_id), SyscallSucceeds());
  auto baseline_label = GetLabel(pts_dir.path() + "/" + std::to_string(baseline_id));
  ASSERT_THAT(baseline_label, SyscallResultIsOk());
  ASSERT_NE(baseline_label.value(), kFscreateLabel);

  fbl::unique_fd test_main;
  std::string replica_path;
  {
    auto reset_fscreate = ScopedTaskAttrResetter::SetTaskAttr("fscreate", kFscreateLabel);
    test_main.reset(open((pts_dir.path() + "/ptmx").c_str(), O_RDWR | O_NOCTTY));
    ASSERT_THAT(test_main.get(), SyscallSucceeds());
    int test_id = -1;
    ASSERT_THAT(ioctl(test_main.get(), TIOCGPTN, &test_id), SyscallSucceeds());
    replica_path = pts_dir.path() + "/" + std::to_string(test_id);
    struct stat st = {};
    ASSERT_THAT(stat(replica_path.c_str(), &st), SyscallSucceeds());
  }

  EXPECT_THAT(GetLabel(replica_path), SyscallResultIsOk(baseline_label.value()));
}

// Verifies that `rootcontext=` on a writable Fxfs `remotefs` mount overrides the in-memory root
// label without writing or overwriting the on-disk `security.selinux` xattr.
TEST(MountTest, RemotefsRootContextOnWritableMountDoesNotWriteXattr) {
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "remotefs is Starnix-specific";
  }

  // Create an unlabeled subdirectory under `/fxfs_data` by mounting `/fxfs_data` with `context=`
  // (which suppresses on-disk `security.selinux` xattr writes on creation), then unmount
  // `/fxfs_data` before mounting the subdirectory (Starnix rejects overlapping `remotefs` mounts
  // with `EBUSY`).
  std::string subdir_name;
  {
    test_helper::ScopedTempDir fxfs_root;
    auto fxfs_mount = test_helper::ScopedMount::Mount("/fxfs_data", fxfs_root.path(), "remotefs",
                                                      /* mountflags = */ 0,
                                                      "context=system_u:object_r:unconfined_t:s0");
    ASSERT_THAT(fxfs_mount, SyscallResultIsOk());
    std::string tmpl = fxfs_root.path() + "/rootcontextXXXXXX";
    ASSERT_NE(mkdtemp(tmpl.data()), nullptr) << strerror(errno);
    subdir_name = tmpl.substr(fxfs_root.path().size() + 1);
  }
  auto cleanup_subdir = fit::defer([subdir_name] {
    test_helper::ScopedTempDir fxfs_root;
    auto fxfs_mount = test_helper::ScopedMount::Mount("/fxfs_data", fxfs_root.path(), "remotefs");
    EXPECT_THAT(fxfs_mount, SyscallResultIsOk());
    if (fxfs_mount.is_ok()) {
      EXPECT_THAT(rmdir((fxfs_root.path() + "/" + subdir_name).c_str()), SyscallSucceeds());
    }
  });
  std::string source = "/fxfs_data/" + subdir_name;

  auto enforce = ScopedEnforcement::SetEnforcing();

  // Mounting a blank directory with `rootcontext=` overrides only the in-memory label.
  {
    test_helper::ScopedTempDir mount_dir;
    auto mounted = test_helper::ScopedMount::Mount(source, mount_dir.path(), "remotefs",
                                                   /* mountflags = */ 0,
                                                   "rootcontext=system_u:object_r:unconfined_t:s0");
    ASSERT_THAT(mounted, SyscallResultIsOk());
    EXPECT_THAT(GetLabel(mount_dir.path()), SyscallResultIsOk("system_u:object_r:unconfined_t:s0"));
  }

  // Remounting without `rootcontext=` sees the unlabeled `file` initial SID, proving no xattr was
  // written to disk. Then explicitly set an on-disk xattr.
  {
    test_helper::ScopedTempDir mount_dir;
    auto mounted = test_helper::ScopedMount::Mount(source, mount_dir.path(), "remotefs");
    ASSERT_THAT(mounted, SyscallResultIsOk());
    EXPECT_THAT(GetLabel(mount_dir.path()), SyscallResultIsOk("system_u:file_r:file_t:s0"));
    ASSERT_THAT(SetLabel(mount_dir.path(), "system_u:object_r:unconfined_t:s0"),
                SyscallResultIsOk());
  }

  // Mounting the already-labeled directory with a different `rootcontext=` overrides the in-memory
  // label without overwriting the on-disk xattr.
  {
    test_helper::ScopedTempDir mount_dir;
    auto mounted =
        test_helper::ScopedMount::Mount(source, mount_dir.path(), "remotefs", /* mountflags = */ 0,
                                        "rootcontext=unconfined_u:object_r:unconfined_t:s0");
    ASSERT_THAT(mounted, SyscallResultIsOk());
    EXPECT_THAT(GetLabel(mount_dir.path()),
                SyscallResultIsOk("unconfined_u:object_r:unconfined_t:s0"));
  }
  {
    test_helper::ScopedTempDir mount_dir;
    auto mounted = test_helper::ScopedMount::Mount(source, mount_dir.path(), "remotefs");
    ASSERT_THAT(mounted, SyscallResultIsOk());
    EXPECT_THAT(GetLabel(mount_dir.path()), SyscallResultIsOk("system_u:object_r:unconfined_t:s0"));
  }
}

}  // namespace

extern std::string GetTestPolicyName() { return "mount_policy"; }
