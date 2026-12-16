// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <endian.h>
#include <fcntl.h>
#include <lib/fit/defer.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/sendfile.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <sys/xattr.h>
#include <unistd.h>

#include <cstring>
#include <initializer_list>
#include <utility>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>
#include <linux/capability.h>

#include "src/starnix/tests/selinux/userspace/util.h"
#include "src/starnix/tests/syscalls/cpp/capabilities_helper.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

extern std::string GetTestPolicyName() { return "fs_policy"; }

#ifndef F_SEAL_EXEC
#define F_SEAL_EXEC 0x0020
#endif

namespace {
constexpr char kDirLabel[] = "test_u:object_r:test_fs_readdir_dir_t:s0";
constexpr char kSendfileSrcLabel[] = "test_u:object_r:test_fs_sendfile_src_t:s0";

// Runs `action` in a forked child that drops `caps_to_drop` before transitioning to `label`
// (avoiding `process { getcap }` denials from reading capabilities in a restricted domain).
template <typename T>
::testing::AssertionResult RunSubprocessAsWithoutCaps(std::string_view label,
                                                      std::initializer_list<int> caps_to_drop,
                                                      T action) {
  test_helper::ForkHelper fork_helper;
  fork_helper.OnlyWaitForForkedChildren();
  fork_helper.RunInForkedProcess([&] {
    for (int cap : caps_to_drop) {
      test_helper::UnsetCapability(cap);
    }
    ASSERT_THAT(WriteTaskAttr("current", label), SyscallResultIsOk());
    action();
  });
  return fork_helper.WaitForChildren();
}

TEST(FsTest, ReaddirAllowed) {
  // Create a directory with the specific label.
  auto temp_dir = ScopedTempDirWithLabel(kDirLabel);

  // Open the directory.
  fbl::unique_fd unique_fd(open(temp_dir.path().c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(unique_fd.get(), SyscallSucceeds());

  auto enforcing = ScopedEnforcement::SetEnforcing();

  // Run as a domain that is allowed to read the directory.
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_t:s0", [&]() {
    char buf[1024];
    EXPECT_THAT(syscall(SYS_getdents64, unique_fd.get(), buf, sizeof(buf)), SyscallSucceeds());
  }));
}

TEST(FsTest, ReaddirDenied) {
  // Create a directory with the specific label.
  auto temp_dir = ScopedTempDirWithLabel(kDirLabel);

  // Open the directory.
  fbl::unique_fd unique_fd(open(temp_dir.path().c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(unique_fd.get(), SyscallSucceeds());

  auto enforcing = ScopedEnforcement::SetEnforcing();

  // Run as a domain that is NOT allowed to read the directory.
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_no_read_t:s0", [&]() {
    char buf[1024];
    EXPECT_THAT(syscall(SYS_getdents64, unique_fd.get(), buf, sizeof(buf)),
                SyscallFailsWithErrno(EACCES));
  }));
}

TEST(FsTest, ReadWriteOPathFdWithoutPermissionsReturnsEbadf) {
  auto temp_dir = ScopedTempDirWithLabel(kDirLabel);
  auto src_file = ScopedTempFDWithLabel(kSendfileSrcLabel);
  ASSERT_TRUE(src_file.is_valid());

  fbl::unique_fd dir_fd(open(temp_dir.path().c_str(), O_PATH | O_DIRECTORY));
  ASSERT_THAT(dir_fd.get(), SyscallSucceeds());
  fbl::unique_fd file_fd(open(src_file.name().c_str(), O_PATH));
  ASSERT_THAT(file_fd.get(), SyscallSucceeds());

  auto enforcing = ScopedEnforcement::SetEnforcing();

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_no_read_t:s0", [&]() {
    char buf[1024] = {};
    EXPECT_THAT(syscall(SYS_getdents64, dir_fd.get(), buf, sizeof(buf)),
                SyscallFailsWithErrno(EBADF));
    EXPECT_THAT(read(dir_fd.get(), buf, sizeof(buf)), SyscallFailsWithErrno(EBADF));
    EXPECT_THAT(write(dir_fd.get(), buf, sizeof(buf)), SyscallFailsWithErrno(EBADF));

    EXPECT_THAT(syscall(SYS_getdents64, file_fd.get(), buf, sizeof(buf)),
                SyscallFailsWithErrno(EBADF));
    EXPECT_THAT(read(file_fd.get(), buf, sizeof(buf)), SyscallFailsWithErrno(EBADF));
    EXPECT_THAT(write(file_fd.get(), buf, sizeof(buf)), SyscallFailsWithErrno(EBADF));
  }));
}

// Verify that readlink() on a directory fails with EINVAL, without checking the read permission
// needed to read symbolic links. `realpath()` relies on this when resolving paths through
// directories that a domain can search but not read.
TEST(FsTest, ReadlinkOnDirectoryFailsWithoutCheck) {
  // Create a directory with the specific label.
  auto temp_dir = ScopedTempDirWithLabel(kDirLabel);

  auto enforcing = ScopedEnforcement::SetEnforcing();

  // Run as a domain that can search, but not read, the directory.
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_no_read_t:s0", [&]() {
    char buf[1024];
    EXPECT_THAT(readlink(temp_dir.path().c_str(), buf, sizeof(buf)), SyscallFailsWithErrno(EINVAL));
  }));
}

constexpr char kFallocateFileLabel[] = "test_u:object_r:test_fs_fallocate_file_t:s0";
constexpr char kNoWriteFileLabel[] = "test_u:object_r:test_fs_test_no_write_file_t:s0";
constexpr char kTmpfileDirLabel[] = "test_u:object_r:test_fs_tmpfile_dir_t:s0";

// Verify that O_TMPFILE succeeds when the domain has both dir { write } and dir { search }
// (without requiring dir { add_name } or file { create }).
TEST(FsTest, TmpfileAllowedWithWriteAndSearch) {
  auto temp_dir = ScopedTempDirWithLabel(kTmpfileDirLabel);
  auto enforcing = ScopedEnforcement::SetEnforcing();

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_tmpfile_write_search_t:s0", [&]() {
    fbl::unique_fd fd(open(temp_dir.path().c_str(), O_TMPFILE | O_RDWR, 0600));
    EXPECT_THAT(fd.get(), SyscallSucceeds());
  }));
}

// Verify that O_TMPFILE fails with EACCES when the domain has dir { write } but lacks
// dir { search } on the target directory.
TEST(FsTest, TmpfileDeniedWithoutSearch) {
  auto temp_dir = ScopedTempDirWithLabel(kTmpfileDirLabel);
  auto enforcing = ScopedEnforcement::SetEnforcing();

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_tmpfile_write_only_t:s0", [&]() {
    fbl::unique_fd fd(open(temp_dir.path().c_str(), O_TMPFILE | O_RDWR, 0600));
    EXPECT_THAT(fd.get(), SyscallFailsWithErrno(EACCES));
  }));
}

// Verify that O_TMPFILE fails with EACCES when the domain has dir { search } but lacks
// dir { write } on the target directory.
TEST(FsTest, TmpfileDeniedWithoutWrite) {
  auto temp_dir = ScopedTempDirWithLabel(kTmpfileDirLabel);
  auto enforcing = ScopedEnforcement::SetEnforcing();

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_tmpfile_search_only_t:s0", [&]() {
    fbl::unique_fd fd(open(temp_dir.path().c_str(), O_TMPFILE | O_RDWR, 0600));
    EXPECT_THAT(fd.get(), SyscallFailsWithErrno(EACCES));
  }));
}

// Verify that unlink(2) and rmdir(2) check read-only mount status and parent `dir { write }`
// before entry-type mismatches and mountpoint `EBUSY` (except for a trailing slash on `unlink(2)`),
// while the unlink/rmdir LSM hooks (`dir { remove_name }`, `file { unlink }`, `dir { rmdir }`) run
// after `EBUSY`.
TEST(FsTest, UnlinkMountpointAccessOrdering) {
  if (!test_helper::HasSysAdmin()) {
    ASSERT_FALSE(test_helper::IsStarnix());
    GTEST_SKIP() << "Not running with sysadmin capabilities, skipping test.";
  }

  auto parent_dir = ScopedTempDirWithLabel(kTmpfileDirLabel);
  test_helper::ScopedTempDir tmpfs_parent;
  test_helper::ScopedTempDir ro_parent;
  test_helper::ScopedTempDir mount_src_dir;
  test_helper::ScopedTempFD mount_src_file;
  ASSERT_TRUE(mount_src_file.is_valid());

  struct DirEntries {
    std::string mounted_file;
    std::string mounted_dir;
    std::string plain_file;
    std::string plain_dir;
    test_helper::ScopedMount file_mount;
    test_helper::ScopedMount dir_mount;
  };
  auto setup_entries = [&](const std::string& base, bool create_plain, DirEntries& out) {
    out.mounted_file = base + "/mounted_file";
    out.mounted_dir = base + "/mounted_dir";
    ASSERT_THAT(fbl::unique_fd(open(out.mounted_file.c_str(), O_CREAT | O_RDWR, 0600)).get(),
                SyscallSucceeds());
    ASSERT_THAT(mkdir(out.mounted_dir.c_str(), 0700), SyscallSucceeds());
    if (create_plain) {
      out.plain_file = base + "/plain_file";
      out.plain_dir = base + "/plain_dir";
      ASSERT_THAT(fbl::unique_fd(open(out.plain_file.c_str(), O_CREAT | O_RDWR, 0600)).get(),
                  SyscallSucceeds());
      ASSERT_THAT(mkdir(out.plain_dir.c_str(), 0700), SyscallSucceeds());
    }
    out.file_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedMount::Mount(mount_src_file.name(), out.mounted_file, "", MS_BIND));
    out.dir_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedMount::Mount(mount_src_dir.path(), out.mounted_dir, "", MS_BIND));
  };

  DirEntries labeled;
  ASSERT_NO_FATAL_FAILURE(setup_entries(parent_dir.path(), /* create_plain = */ true, labeled));

  DirEntries tmpfs;
  ASSERT_NO_FATAL_FAILURE(setup_entries(tmpfs_parent.path(), /* create_plain = */ true, tmpfs));

  auto ro_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMount::Mount("", ro_parent.path(), "tmpfs"));
  DirEntries ro;
  ASSERT_NO_FATAL_FAILURE(setup_entries(ro_parent.path(), /* create_plain = */ false, ro));
  ASSERT_THAT(mount(nullptr, ro_parent.path().c_str(), nullptr, MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallSucceeds());

  auto enforcing = ScopedEnforcement::SetEnforcing();

  // Parent `dir { write }` denied (has `dir { search }` only): fails with EACCES before EBUSY,
  // entry-type mismatches, and `rmdir` trailing slash, but after `unlink` trailing slash.
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_tmpfile_search_only_t:s0", [&]() {
    EXPECT_THAT(unlink(labeled.mounted_file.c_str()), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(rmdir(labeled.mounted_dir.c_str()), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(unlink(labeled.mounted_dir.c_str()), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(rmdir(labeled.mounted_file.c_str()), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(rmdir((labeled.mounted_file + "/").c_str()), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(unlink((labeled.mounted_file + "/").c_str()), SyscallFailsWithErrno(ENOTDIR));
    EXPECT_THAT(unlink((labeled.mounted_dir + "/").c_str()), SyscallFailsWithErrno(EISDIR));
  }));

  // Parent has `dir { write search }`, lacks `dir { remove_name }`: mountpoints return EBUSY
  // (and type mismatches return EISDIR/ENOTDIR) without emitting a `remove_name` denial, while
  // unmounted entries fail with EACCES.
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_tmpfile_write_search_t:s0", [&]() {
    EXPECT_THAT(unlink(labeled.mounted_file.c_str()), SyscallFailsWithErrno(EBUSY));
    EXPECT_THAT(rmdir(labeled.mounted_dir.c_str()), SyscallFailsWithErrno(EBUSY));
    EXPECT_THAT(unlink(labeled.mounted_dir.c_str()), SyscallFailsWithErrno(EISDIR));
    EXPECT_THAT(rmdir(labeled.mounted_file.c_str()), SyscallFailsWithErrno(ENOTDIR));
    EXPECT_THAT(unlink(labeled.plain_file.c_str()), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(rmdir(labeled.plain_dir.c_str()), SyscallFailsWithErrno(EACCES));
  }));

  // Parent has `tmpfs_t:dir { search write remove_name }`, lacks `file { unlink }` and
  // `dir { rmdir }`: mountpoints return EBUSY without invoking the unlink/rmdir LSM hooks, while
  // unmounted entries fail with EACCES.
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_rename_no_reparent_t:s0", [&]() {
    EXPECT_THAT(unlink(tmpfs.mounted_file.c_str()), SyscallFailsWithErrno(EBUSY));
    EXPECT_THAT(rmdir(tmpfs.mounted_dir.c_str()), SyscallFailsWithErrno(EBUSY));
    EXPECT_THAT(unlink(tmpfs.plain_file.c_str()), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(rmdir(tmpfs.plain_dir.c_str()), SyscallFailsWithErrno(EACCES));
  }));

  // Read-only parent mount returns EROFS without checking parent `dir { write }`.
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_t:s0", [&]() {
    EXPECT_THAT(unlink(ro.mounted_file.c_str()), SyscallFailsWithErrno(EROFS));
    EXPECT_THAT(rmdir(ro.mounted_dir.c_str()), SyscallFailsWithErrno(EROFS));
  }));
}

// Verify that fallocate succeeds for a domain with write permission.
TEST(FsTest, FallocateAllowed) {
  auto test_file = ScopedTempFDWithLabel(kFallocateFileLabel);
  ASSERT_TRUE(test_file.is_valid());
  auto enforcing = ScopedEnforcement::SetEnforcing();

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_t:s0", [&]() {
    EXPECT_THAT(fallocate(test_file.fd(), 0, 0, 1024), SyscallSucceeds());
  }));
}

// Verify that fallocate fails for a domain without write permission.
TEST(FsTest, FallocateDenied) {
  auto test_file = ScopedTempFDWithLabel(kFallocateFileLabel);
  ASSERT_TRUE(test_file.is_valid());
  auto enforcing = ScopedEnforcement::SetEnforcing();

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_no_write_t:s0", [&]() {
    EXPECT_THAT(fallocate(test_file.fd(), 0, 0, 1024), SyscallFailsWithErrno(EACCES));
  }));
}

// Verify that ftruncate succeeds for a domain with write permission (and without setattr).
TEST(FsTest, FtruncateAllowed) {
  auto test_file = ScopedTempFDWithLabel(kFallocateFileLabel);
  ASSERT_TRUE(test_file.is_valid());
  constexpr char kInitial[] = "initial";
  ASSERT_THAT(write(test_file.fd(), kInitial, sizeof(kInitial) - 1),
              SyscallSucceedsWithValue(sizeof(kInitial) - 1));

  auto enforcing = ScopedEnforcement::SetEnforcing();

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_t:s0", [&]() {
    EXPECT_THAT(ftruncate(test_file.fd(), 0), SyscallSucceeds());
  }));

  struct stat file_stat{};
  ASSERT_THAT(fstat(test_file.fd(), &file_stat), SyscallSucceeds());
  EXPECT_EQ(file_stat.st_size, 0);
}

// Verify that ftruncate fails with EACCES for a domain without write permission, and preserves
// file contents, SUID/SGID mode bits, and `security.capability`.
TEST(FsTest, FtruncateDenied) {
  auto test_file = ScopedTempFDWithLabel(kFallocateFileLabel);
  ASSERT_TRUE(test_file.is_valid());
  constexpr char kInitial[] = "initial";
  constexpr off_t kInitialSize = sizeof(kInitial) - 1;
  ASSERT_THAT(write(test_file.fd(), kInitial, kInitialSize),
              SyscallSucceedsWithValue(kInitialSize));
  ASSERT_THAT(fchmod(test_file.fd(), S_ISUID | S_ISGID | S_IRWXU | S_IXGRP), SyscallSucceeds());

  vfs_cap_data cap_data{};
  cap_data.magic_etc = htole32(VFS_CAP_REVISION_2 | VFS_CAP_FLAGS_EFFECTIVE);
  cap_data.data[0].permitted = htole32(static_cast<uint32_t>(1ULL << CAP_NET_RAW));
  ASSERT_THAT(fsetxattr(test_file.fd(), "security.capability", &cap_data, XATTR_CAPS_SZ_2, 0),
              SyscallSucceeds());

  test_helper::UnsetCapability(CAP_FSETID);
  test_helper::UnsetCapability(CAP_SETFCAP);
  auto restore_caps = fit::defer([] {
    test_helper::SetCapabilityEffective(CAP_FSETID);
    test_helper::SetCapabilityEffective(CAP_SETFCAP);
  });

  auto enforcing = ScopedEnforcement::SetEnforcing();

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_no_write_t:s0", [&]() {
    EXPECT_THAT(ftruncate(test_file.fd(), 0), SyscallFailsWithErrno(EACCES));
  }));

  struct stat file_stat{};
  ASSERT_THAT(fstat(test_file.fd(), &file_stat), SyscallSucceeds());
  EXPECT_EQ(file_stat.st_size, kInitialSize);
  EXPECT_NE(file_stat.st_mode & S_ISUID, 0u);
  EXPECT_NE(file_stat.st_mode & S_ISGID, 0u);
  EXPECT_THAT(fgetxattr(test_file.fd(), "security.capability", nullptr, 0), SyscallSucceeds());
}

// Verify that ftruncate re-checks write permission against the file's current label after the file
// is relabeled, even on a writable FD opened by the calling task itself, and preserves file
// contents, SUID/SGID mode bits, and `security.capability` on denial.
TEST(FsTest, FtruncateDeniedAfterRelabel) {
  auto test_file = ScopedTempFDWithLabel(kFallocateFileLabel);
  ASSERT_TRUE(test_file.is_valid());
  constexpr char kInitial[] = "initial";
  constexpr off_t kInitialSize = sizeof(kInitial) - 1;
  ASSERT_THAT(write(test_file.fd(), kInitial, kInitialSize),
              SyscallSucceedsWithValue(kInitialSize));
  ASSERT_THAT(fchmod(test_file.fd(), S_ISUID | S_ISGID | S_IRWXU | S_IXGRP), SyscallSucceeds());

  vfs_cap_data cap_data{};
  cap_data.magic_etc = htole32(VFS_CAP_REVISION_2 | VFS_CAP_FLAGS_EFFECTIVE);
  cap_data.data[0].permitted = htole32(static_cast<uint32_t>(1ULL << CAP_NET_RAW));
  ASSERT_THAT(fsetxattr(test_file.fd(), "security.capability", &cap_data, XATTR_CAPS_SZ_2, 0),
              SyscallSucceeds());

  test_helper::UnsetCapability(CAP_FSETID);
  test_helper::UnsetCapability(CAP_SETFCAP);
  auto restore_caps = fit::defer([] {
    test_helper::SetCapabilityEffective(CAP_FSETID);
    test_helper::SetCapabilityEffective(CAP_SETFCAP);
  });

  int opened_pipe[2];
  int relabeled_pipe[2];
  ASSERT_THAT(pipe(opened_pipe), SyscallSucceeds());
  ASSERT_THAT(pipe(relabeled_pipe), SyscallSucceeds());
  fbl::unique_fd opened_read(opened_pipe[0]);
  fbl::unique_fd opened_write(opened_pipe[1]);
  fbl::unique_fd relabeled_read(relabeled_pipe[0]);
  fbl::unique_fd relabeled_write(relabeled_pipe[1]);

  auto enforcing = ScopedEnforcement::SetEnforcing();

  test_helper::ForkHelper fork_helper;
  fork_helper.KillChildrenOnDestroy();
  RunInForkedProcessWithLabel(fork_helper, "test_u:test_r:test_fs_t:s0", [&]() {
    opened_read.reset();
    relabeled_write.reset();

    fbl::unique_fd fd(open(test_file.name().c_str(), O_WRONLY));
    ASSERT_THAT(fd.get(), SyscallSucceeds());

    char token = '1';
    ASSERT_THAT(write(opened_write.get(), &token, 1), SyscallSucceedsWithValue(1));
    ASSERT_THAT(read(relabeled_read.get(), &token, 1), SyscallSucceedsWithValue(1));

    EXPECT_THAT(ftruncate(fd.get(), 0), SyscallFailsWithErrno(EACCES));
  });

  opened_write.reset();
  relabeled_read.reset();
  char token = 0;
  ASSERT_THAT(read(opened_read.get(), &token, 1), SyscallSucceedsWithValue(1));
  ASSERT_THAT(SetLabel(test_file.name(), kNoWriteFileLabel), SyscallResultIsOk());
  ASSERT_THAT(write(relabeled_write.get(), &token, 1), SyscallSucceedsWithValue(1));
  ASSERT_TRUE(fork_helper.WaitForChildren());

  struct stat file_stat{};
  ASSERT_THAT(fstat(test_file.fd(), &file_stat), SyscallSucceeds());
  EXPECT_EQ(file_stat.st_size, kInitialSize);
  EXPECT_NE(file_stat.st_mode & S_ISUID, 0u);
  EXPECT_NE(file_stat.st_mode & S_ISGID, 0u);
  EXPECT_THAT(fgetxattr(test_file.fd(), "security.capability", nullptr, 0), SyscallSucceeds());
}

// Verify that ftruncate on a read-only FD fails with EINVAL without triggering an SELinux denial.
TEST(FsTest, FtruncateReadOnlyFdReturnsEinvalWithoutCheck) {
  auto test_file = ScopedTempFDWithLabel(kFallocateFileLabel);
  ASSERT_TRUE(test_file.is_valid());
  fbl::unique_fd rdonly_fd(open(test_file.name().c_str(), O_RDONLY));
  ASSERT_THAT(rdonly_fd.get(), SyscallSucceeds());

  auto enforcing = ScopedEnforcement::SetEnforcing();

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_no_write_t:s0", [&]() {
    EXPECT_THAT(ftruncate(rdonly_fd.get(), 0), SyscallFailsWithErrno(EINVAL));
  }));
}

// Verify that attempting a write from a domain denied write access fails with EACCES and
// preserves the SUID and SGID bits on the file.
TEST(FsTest, WriteDeniedPreservesSuid) {
  auto test_file = ScopedTempFDWithLabel(kFallocateFileLabel);
  ASSERT_TRUE(test_file.is_valid());

  ASSERT_THAT(fchmod(test_file.fd(), S_ISUID | S_ISGID | S_IRWXU), SyscallSucceeds());

  struct stat file_stat;
  ASSERT_THAT(fstat(test_file.fd(), &file_stat), SyscallSucceeds());
  ASSERT_NE(file_stat.st_mode & S_ISUID, 0u);
  ASSERT_NE(file_stat.st_mode & S_ISGID, 0u);

  test_helper::UnsetCapability(CAP_FSETID);
  auto restore_cap = fit::defer([]() { test_helper::SetCapabilityEffective(CAP_FSETID); });

  auto enforcing = ScopedEnforcement::SetEnforcing();

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_no_write_t:s0", [&]() {
    char buf[] = "x";
    EXPECT_THAT(write(test_file.fd(), buf, sizeof(buf)), SyscallFailsWithErrno(EACCES));
  }));

  ASSERT_THAT(fstat(test_file.fd(), &file_stat), SyscallSucceeds());
  EXPECT_NE(file_stat.st_mode & S_ISUID, 0u);
  EXPECT_NE(file_stat.st_mode & S_ISGID, 0u);
}

// Verify that modifying a file from a domain with `write` permission (but without `setattr`,
// `fsetid`, or `setfcap` permissions) clears the S_ISUID and S_ISGID bits as well as
// `security.capability`.
// Regression test for https://fxbug.dev/584229686.
TEST(FsTest, WriteAllowedWithoutSetattrClearsPrivileges) {
  auto test_file = ScopedTempFDWithLabel(kFallocateFileLabel);
  ASSERT_TRUE(test_file.is_valid());

  ASSERT_THAT(fchmod(test_file.fd(), S_ISUID | S_ISGID | S_IRWXU | S_IXGRP), SyscallSucceeds());

  vfs_cap_data cap_data{};
  cap_data.magic_etc = htole32(VFS_CAP_REVISION_2 | VFS_CAP_FLAGS_EFFECTIVE);
  cap_data.data[0].permitted = htole32(static_cast<uint32_t>(1ULL << CAP_NET_RAW));
  ASSERT_THAT(fsetxattr(test_file.fd(), "security.capability", &cap_data, XATTR_CAPS_SZ_2, 0),
              SyscallSucceeds());

  test_helper::UnsetCapability(CAP_FSETID);
  test_helper::UnsetCapability(CAP_SETFCAP);
  auto restore_caps = fit::defer([] {
    test_helper::SetCapabilityEffective(CAP_FSETID);
    test_helper::SetCapabilityEffective(CAP_SETFCAP);
  });

  auto enforcing = ScopedEnforcement::SetEnforcing();

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_t:s0", [&] {
    char buf[] = "x";
    EXPECT_THAT(write(test_file.fd(), buf, sizeof(buf)), SyscallSucceedsWithValue(sizeof(buf)));
  }));

  struct stat file_stat{};
  ASSERT_THAT(fstat(test_file.fd(), &file_stat), SyscallSucceeds());
  EXPECT_EQ(file_stat.st_mode & static_cast<mode_t>(S_ISUID | S_ISGID), 0u);
  EXPECT_THAT(fgetxattr(test_file.fd(), "security.capability", nullptr, 0),
              SyscallFailsWithErrno(ENODATA));
}

// Verify that `fchown(fd, -1, -1)` by an unprivileged non-owner on a non-SUID/SGID file requires
// `file { write }` (not `file { setattr }`), preserving `security.capability` when denied and
// clearing it when allowed.
// Regression test for https://fxbug.dev/591938580.
TEST(FsTest, ChownNoOpRequiresWriteAndPreservesCapabilities) {
  auto test_file = ScopedTempFDWithLabel(kFallocateFileLabel);
  ASSERT_TRUE(test_file.is_valid());
  ASSERT_THAT(fchown(test_file.fd(), 1, 1), SyscallSucceeds());
  ASSERT_THAT(test_helper::SetFileCapabilitiesV2(test_file.name(), 1ULL << CAP_NET_RAW),
              SyscallSucceeds());

  test_helper::UnsetCapability(CAP_CHOWN);
  auto restore_chown = fit::defer([] { test_helper::SetCapabilityEffective(CAP_CHOWN); });

  auto enforcing = ScopedEnforcement::SetEnforcing();

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_test_setattr_only_t:s0", [&] {
    EXPECT_THAT(fchown(test_file.fd(), -1, -1), SyscallFailsWithErrno(EACCES));
  }));
  EXPECT_THAT(fgetxattr(test_file.fd(), "security.capability", nullptr, 0), SyscallSucceeds());

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_t:s0", [&] {
    EXPECT_THAT(fchown(test_file.fd(), -1, -1), SyscallSucceeds());
  }));
  EXPECT_THAT(fgetxattr(test_file.fd(), "security.capability", nullptr, 0),
              SyscallFailsWithErrno(ENODATA));
}

// Verify that `fchown(fd, -1, -1)` by an unprivileged owner on an SUID/SGID file requires
// `file { setattr }` (not just `file { write }`), preserving set-ID bits when denied and clearing
// them when allowed.
// Regression test for https://fxbug.dev/591938580.
TEST(FsTest, ChownNoOpOwnerOnSuidRequiresSetattr) {
  auto test_file = ScopedTempFDWithLabel(kFallocateFileLabel);
  ASSERT_TRUE(test_file.is_valid());
  ASSERT_THAT(fchmod(test_file.fd(), S_ISUID | S_ISGID | S_IRWXU | S_IXGRP), SyscallSucceeds());

  test_helper::UnsetCapability(CAP_CHOWN);
  auto restore_chown = fit::defer([] { test_helper::SetCapabilityEffective(CAP_CHOWN); });

  auto enforcing = ScopedEnforcement::SetEnforcing();

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_t:s0", [&] {
    EXPECT_THAT(fchown(test_file.fd(), -1, -1), SyscallFailsWithErrno(EACCES));
  }));
  struct stat st{};
  ASSERT_THAT(fstat(test_file.fd(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_mode & static_cast<mode_t>(S_ISUID | S_ISGID),
            static_cast<mode_t>(S_ISUID | S_ISGID));

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_test_setattr_only_t:s0", [&] {
    EXPECT_THAT(fchown(test_file.fd(), -1, -1), SyscallSucceeds());
  }));
  ASSERT_THAT(fstat(test_file.fd(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_mode & static_cast<mode_t>(S_ISUID | S_ISGID), 0u);
}

// Verify that same-UID/GID `fchown()` (both fields and each field individually) by an unprivileged
// owner on a non-SUID/SGID file requires `file { setattr }` (not `file { write }`), preserving
// `security.capability` when denied and clearing it when allowed.
// Regression test for https://fxbug.dev/591938580.
TEST(FsTest, ChownSameOwnerRequiresSetattrAndPreservesCapabilities) {
  auto test_file = ScopedTempFDWithLabel(kFallocateFileLabel);
  ASSERT_TRUE(test_file.is_valid());
  struct stat st{};
  ASSERT_THAT(fstat(test_file.fd(), &st), SyscallSucceeds());

  test_helper::UnsetCapability(CAP_CHOWN);
  auto restore_chown = fit::defer([] { test_helper::SetCapabilityEffective(CAP_CHOWN); });

  auto enforcing = ScopedEnforcement::SetEnforcing();

  const std::pair<uid_t, gid_t> kSameOwnerCases[] = {
      {st.st_uid, st.st_gid},
      {st.st_uid, static_cast<gid_t>(-1)},
      {static_cast<uid_t>(-1), st.st_gid},
  };
  for (const auto [uid, gid] : kSameOwnerCases) {
    ASSERT_THAT(test_helper::SetFileCapabilitiesV2(test_file.name(), 1ULL << CAP_NET_RAW),
                SyscallSucceeds());

    EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_t:s0", [&] {
      EXPECT_THAT(fchown(test_file.fd(), uid, gid), SyscallFailsWithErrno(EACCES));
    }));
    EXPECT_THAT(fgetxattr(test_file.fd(), "security.capability", nullptr, 0), SyscallSucceeds());

    EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_test_setattr_only_t:s0", [&] {
      EXPECT_THAT(fchown(test_file.fd(), uid, gid), SyscallSucceeds());
    }));
    EXPECT_THAT(fgetxattr(test_file.fd(), "security.capability", nullptr, 0),
                SyscallFailsWithErrno(ENODATA));
  }
}

// Verify that `fchmod()` to the file's existing mode still enforces `file { setattr }`.
// Regression test for https://fxbug.dev/591938580.
TEST(FsTest, ChmodSameModeRequiresSetattr) {
  auto test_file = ScopedTempFDWithLabel(kFallocateFileLabel);
  ASSERT_TRUE(test_file.is_valid());
  struct stat st{};
  ASSERT_THAT(fstat(test_file.fd(), &st), SyscallSucceeds());
  const mode_t mode = st.st_mode & static_cast<mode_t>(07777);

  auto enforcing = ScopedEnforcement::SetEnforcing();

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_t:s0", [&] {
    EXPECT_THAT(fchmod(test_file.fd(), mode), SyscallFailsWithErrno(EACCES));
  }));
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_test_setattr_only_t:s0", [&] {
    EXPECT_THAT(fchmod(test_file.fd(), mode), SyscallSucceeds());
  }));
}

// Verify that setting both timestamps to the current time (`times == nullptr` or
// `[UTIME_NOW, UTIME_NOW]`) via `utimensat()` or `futimens()` requires `file { write }` rather
// than `file { setattr }` even when the caller owns the file.
// Regression test for https://fxbug.dev/592579999.
TEST(FsTest, UtimensatNowRequiresWriteNotSetattr) {
  auto test_file = ScopedTempFDWithLabel(kFallocateFileLabel);
  ASSERT_TRUE(test_file.is_valid());
  const struct timespec now_times[2] = {
      {.tv_sec = 0, .tv_nsec = UTIME_NOW},
      {.tv_sec = 0, .tv_nsec = UTIME_NOW},
  };

  auto enforcing = ScopedEnforcement::SetEnforcing();

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_t:s0", [&] {
    EXPECT_THAT(utimensat(AT_FDCWD, test_file.name().c_str(), nullptr, 0), SyscallSucceeds());
    EXPECT_THAT(utimensat(AT_FDCWD, test_file.name().c_str(), now_times, 0), SyscallSucceeds());
    EXPECT_THAT(futimens(test_file.fd(), nullptr), SyscallSucceeds());
    EXPECT_THAT(futimens(test_file.fd(), now_times), SyscallSucceeds());
  }));

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_test_setattr_only_t:s0", [&] {
    EXPECT_THAT(utimensat(AT_FDCWD, test_file.name().c_str(), nullptr, 0),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(utimensat(AT_FDCWD, test_file.name().c_str(), now_times, 0),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(futimens(test_file.fd(), nullptr), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(futimens(test_file.fd(), now_times), SyscallFailsWithErrno(EACCES));
  }));
}

// Verify that setting explicit timestamps or setting only one of `atime`/`mtime` to `UTIME_NOW`
// (while omitting the other) requires `file { setattr }` rather than `file { write }`, including
// when repeating the file's existing timestamps.
TEST(FsTest, UtimensatExplicitAndSingleNowRequiresSetattrNotWrite) {
  auto test_file = ScopedTempFDWithLabel(kFallocateFileLabel);
  ASSERT_TRUE(test_file.is_valid());
  const struct timespec kTestCases[][2] = {
      {{.tv_sec = 3000, .tv_nsec = 0}, {.tv_sec = 0, .tv_nsec = UTIME_OMIT}},
      {{.tv_sec = 0, .tv_nsec = UTIME_OMIT}, {.tv_sec = 3000, .tv_nsec = 0}},
      {{.tv_sec = 0, .tv_nsec = UTIME_NOW}, {.tv_sec = 0, .tv_nsec = UTIME_OMIT}},
      {{.tv_sec = 0, .tv_nsec = UTIME_OMIT}, {.tv_sec = 0, .tv_nsec = UTIME_NOW}},
      {{.tv_sec = 4000, .tv_nsec = 0}, {.tv_sec = 0, .tv_nsec = UTIME_NOW}},
      {{.tv_sec = 0, .tv_nsec = UTIME_NOW}, {.tv_sec = 4000, .tv_nsec = 0}},
      // Leave both timestamps at `(2000, 2000)` at the end of the allowed pass so the denied
      // domain below genuinely exercises unchanged-timestamp calls (`{2000, 2000}`,
      // `{2000, UTIME_OMIT}`, and `{UTIME_OMIT, 2000}`).
      {{.tv_sec = 2000, .tv_nsec = 0}, {.tv_sec = 2000, .tv_nsec = 0}},
      {{.tv_sec = 2000, .tv_nsec = 0}, {.tv_sec = 0, .tv_nsec = UTIME_OMIT}},
      {{.tv_sec = 0, .tv_nsec = UTIME_OMIT}, {.tv_sec = 2000, .tv_nsec = 0}},
  };

  auto enforcing = ScopedEnforcement::SetEnforcing();

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_test_setattr_only_t:s0", [&] {
    for (const auto& times : kTestCases) {
      EXPECT_THAT(utimensat(AT_FDCWD, test_file.name().c_str(), times, 0), SyscallSucceeds());
    }
  }));

  struct stat st{};
  ASSERT_THAT(fstat(test_file.fd(), &st), SyscallSucceeds());
  ASSERT_EQ(st.st_atim.tv_sec, 2000);
  ASSERT_EQ(st.st_atim.tv_nsec, 0);
  ASSERT_EQ(st.st_mtim.tv_sec, 2000);
  ASSERT_EQ(st.st_mtim.tv_nsec, 0);

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_t:s0", [&] {
    for (const auto& times : kTestCases) {
      EXPECT_THAT(utimensat(AT_FDCWD, test_file.name().c_str(), times, 0),
                  SyscallFailsWithErrno(EACCES));
    }
  }));
}

// Verify that `fchmod()` enforces SELinux `file { setattr }` (`EACCES`) before DAC ownership and
// capability checks (`CAP_FOWNER`, `CAP_FSETID`) for mutating, same-mode, and `S_ISGID` updates.
// Regression test for https://fxbug.dev/592580871.
TEST(FsTest, ChmodChecksSetattrBeforeDacAndCapabilities) {
  auto test_file = ScopedTempFDWithLabel(kFallocateFileLabel);
  ASSERT_TRUE(test_file.is_valid());
  ASSERT_THAT(fchmod(test_file.fd(), 0644), SyscallSucceeds());
  ASSERT_THAT(fchown(test_file.fd(), 1, 1), SyscallSucceeds());

  auto owner_unmembered_gid_file = ScopedTempFDWithLabel(kFallocateFileLabel);
  ASSERT_TRUE(owner_unmembered_gid_file.is_valid());
  ASSERT_THAT(fchmod(owner_unmembered_gid_file.fd(), 0644), SyscallSucceeds());
  ASSERT_THAT(fchown(owner_unmembered_gid_file.fd(), 0, 1), SyscallSucceeds());

  auto enforcing = ScopedEnforcement::SetEnforcing();

  // Non-owner lacking `file { setattr }` gets `EACCES` without triggering `CAP_FOWNER` checks,
  // both when held (denied by SELinux) and when dropped.
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_t:s0", [&] {
    EXPECT_THAT(fchmod(test_file.fd(), 0600), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(fchmod(test_file.fd(), 0644), SyscallFailsWithErrno(EACCES));
  }));
  EXPECT_TRUE(RunSubprocessAsWithoutCaps(
      "test_u:test_r:test_fs_t:s0", {CAP_FOWNER},
      [&] { EXPECT_THAT(fchmod(test_file.fd(), 0600), SyscallFailsWithErrno(EACCES)); }));

  // Owner with an unmembered group (`0:1`) lacking `file { setattr }` gets `EACCES` on `S_ISGID`
  // without triggering `CAP_FSETID`.
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_t:s0", [&] {
    EXPECT_THAT(fchmod(owner_unmembered_gid_file.fd(), S_ISGID | 0644),
                SyscallFailsWithErrno(EACCES));
  }));

  // Control: with `file { setattr }` permitted, non-owner fails with `EPERM` from `CAP_FOWNER`.
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_test_setattr_only_t:s0", [&] {
    EXPECT_THAT(fchmod(test_file.fd(), 0600), SyscallFailsWithErrno(EPERM));
  }));

  struct stat st{};
  ASSERT_THAT(fstat(test_file.fd(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_mode & static_cast<mode_t>(07777), static_cast<mode_t>(0644));
  ASSERT_THAT(fstat(owner_unmembered_gid_file.fd(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_mode & static_cast<mode_t>(07777), static_cast<mode_t>(0644));
}

// Control for `ChmodChecksSetattrBeforeDacAndCapabilities`: with `file { setattr }` permitted, an
// owner setting `S_ISGID` with an unmembered group audits `CAP_FSETID` and strips `S_ISGID`.
// Split out because Linux emits duplicate `fsetid` audit logs for `fchmod(..., S_ISGID | ...)`.
TEST(FsTest, ChmodSgidWithSetattrAuditsFsetid) {
  auto owner_unmembered_gid_file = ScopedTempFDWithLabel(kFallocateFileLabel);
  ASSERT_TRUE(owner_unmembered_gid_file.is_valid());
  ASSERT_THAT(fchmod(owner_unmembered_gid_file.fd(), 0644), SyscallSucceeds());
  ASSERT_THAT(fchown(owner_unmembered_gid_file.fd(), 0, 1), SyscallSucceeds());

  auto enforcing = ScopedEnforcement::SetEnforcing();
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_test_setattr_only_t:s0", [&] {
    EXPECT_THAT(fchmod(owner_unmembered_gid_file.fd(), S_ISGID | 0644), SyscallSucceeds());
  }));

  struct stat st{};
  ASSERT_THAT(fstat(owner_unmembered_gid_file.fd(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_mode & static_cast<mode_t>(07777), static_cast<mode_t>(0644));
}

// Verify that `fchmod()` on a `F_SEAL_EXEC`-sealed memfd checks SELinux `file { setattr }` before
// `CAP_FOWNER` and checks both before `F_SEAL_EXEC`.
// Regression test for https://fxbug.dev/592580871.
TEST(FsTest, ChmodChecksSetattrAndDacBeforeExecSeal) {
  fbl::unique_fd fd(test_helper::MemFdCreate("exec_seal_setattr", MFD_ALLOW_SEALING));
  ASSERT_THAT(fd.get(), SyscallSucceeds());
  ASSERT_THAT(fchmod(fd.get(), 0644), SyscallSucceeds());
  ASSERT_THAT(
      fsetxattr(fd.get(), "security.selinux", kFallocateFileLabel, strlen(kFallocateFileLabel), 0),
      SyscallSucceeds());
  ASSERT_THAT(fcntl(fd.get(), F_ADD_SEALS, F_SEAL_EXEC), SyscallSucceeds());

  auto enforcing = ScopedEnforcement::SetEnforcing();

  // Owner lacking `file { setattr }` fails with `EACCES` before `F_SEAL_EXEC`.
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_t:s0", [&] {
    EXPECT_THAT(fchmod(fd.get(), 0755), SyscallFailsWithErrno(EACCES));
  }));
  // Owner with `file { setattr }` hits `F_SEAL_EXEC` (`EPERM`, no AVC).
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_test_setattr_only_t:s0", [&] {
    EXPECT_THAT(fchmod(fd.get(), 0755), SyscallFailsWithErrno(EPERM));
  }));

  // Make the caller a non-owner: `file { setattr }` still precedes `CAP_FOWNER`, and `CAP_FOWNER`
  // precedes `F_SEAL_EXEC`.
  ASSERT_THAT(fchown(fd.get(), 1, 1), SyscallSucceeds());
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_t:s0", [&] {
    EXPECT_THAT(fchmod(fd.get(), 0755), SyscallFailsWithErrno(EACCES));
  }));
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_test_setattr_only_t:s0", [&] {
    EXPECT_THAT(fchmod(fd.get(), 0755), SyscallFailsWithErrno(EPERM));
  }));
}

// Verify that `fchown()` enforces SELinux `file { setattr }` (`EACCES`) before DAC ownership and
// `CAP_CHOWN` checks, preserving ownership and `security.capability` on denial.
// Regression test for https://fxbug.dev/592580871.
TEST(FsTest, ChownChecksSetattrBeforeDacAndCapabilities) {
  auto test_file = ScopedTempFDWithLabel(kFallocateFileLabel);
  ASSERT_TRUE(test_file.is_valid());
  ASSERT_THAT(fchown(test_file.fd(), 1, 1), SyscallSucceeds());
  ASSERT_THAT(test_helper::SetFileCapabilitiesV2(test_file.name(), 1ULL << CAP_NET_RAW),
              SyscallSucceeds());

  auto enforcing = ScopedEnforcement::SetEnforcing();

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_t:s0", [&] {
    EXPECT_THAT(fchown(test_file.fd(), 2, -1), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(fchown(test_file.fd(), -1, 2), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(fchown(test_file.fd(), 1, 1), SyscallFailsWithErrno(EACCES));
  }));
  EXPECT_TRUE(RunSubprocessAsWithoutCaps("test_u:test_r:test_fs_t:s0", {CAP_CHOWN}, [&] {
    EXPECT_THAT(fchown(test_file.fd(), 2, 2), SyscallFailsWithErrno(EACCES));
  }));

  // Control: with `file { setattr }` permitted, non-owner fails with `EPERM` from `CAP_CHOWN`.
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_test_setattr_only_t:s0", [&] {
    EXPECT_THAT(fchown(test_file.fd(), 2, -1), SyscallFailsWithErrno(EPERM));
  }));

  struct stat st{};
  ASSERT_THAT(fstat(test_file.fd(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_uid, 1u);
  EXPECT_EQ(st.st_gid, 1u);
  EXPECT_THAT(fgetxattr(test_file.fd(), "security.capability", nullptr, 0), SyscallSucceeds());
}

// Verify that `fchown(fd, -1, -1)` on an `S_ISUID` regular file by a non-owner checks SELinux
// `file { setattr }` (not `file { write }`) before `CAP_FOWNER` and preserves `S_ISUID`.
// Regression test for https://fxbug.dev/592580871.
TEST(FsTest, ChownNoOpOnSuidFileChecksSetattrBeforeCapFowner) {
  auto test_file = ScopedTempFDWithLabel(kFallocateFileLabel);
  ASSERT_TRUE(test_file.is_valid());
  ASSERT_THAT(fchown(test_file.fd(), 1, 1), SyscallSucceeds());
  ASSERT_THAT(fchmod(test_file.fd(), S_ISUID | 0755), SyscallSucceeds());

  auto enforcing = ScopedEnforcement::SetEnforcing();

  // `test_fs_t` has `file { write }` but lacks `file { setattr }`: denied with `EACCES` before
  // `CAP_FOWNER`.
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_t:s0", [&] {
    EXPECT_THAT(fchown(test_file.fd(), -1, -1), SyscallFailsWithErrno(EACCES));
  }));
  // `test_fs_test_setattr_only_t` has `file { setattr }` without `CAP_FOWNER`: denied with `EPERM`.
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_test_setattr_only_t:s0", [&] {
    EXPECT_THAT(fchown(test_file.fd(), -1, -1), SyscallFailsWithErrno(EPERM));
  }));

  struct stat st{};
  ASSERT_THAT(fstat(test_file.fd(), &st), SyscallSucceeds());
  EXPECT_NE(st.st_mode & S_ISUID, 0u);
}

// Verify that explicit-timestamp (and single-`UTIME_NOW`) `utimensat()` by a non-owner enforces
// SELinux `file { setattr }` (`EACCES`) before `CAP_FOWNER` (`EPERM`).
// Regression test for https://fxbug.dev/592580871.
TEST(FsTest, UtimensatExplicitChecksSetattrBeforeCapFowner) {
  auto test_file = ScopedTempFDWithLabel(kFallocateFileLabel);
  ASSERT_TRUE(test_file.is_valid());
  ASSERT_THAT(fchown(test_file.fd(), 1, 1), SyscallSucceeds());

  const struct timespec explicit_times[2] = {
      {.tv_sec = 2000, .tv_nsec = 0},
      {.tv_sec = 2000, .tv_nsec = 0},
  };
  const struct timespec single_now_times[2] = {
      {.tv_sec = 0, .tv_nsec = UTIME_NOW},
      {.tv_sec = 0, .tv_nsec = UTIME_OMIT},
  };

  auto enforcing = ScopedEnforcement::SetEnforcing();

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_t:s0", [&] {
    EXPECT_THAT(utimensat(AT_FDCWD, test_file.name().c_str(), explicit_times, 0),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(utimensat(AT_FDCWD, test_file.name().c_str(), single_now_times, 0),
                SyscallFailsWithErrno(EACCES));
  }));
  EXPECT_TRUE(RunSubprocessAsWithoutCaps("test_u:test_r:test_fs_t:s0", {CAP_FOWNER}, [&] {
    EXPECT_THAT(utimensat(AT_FDCWD, test_file.name().c_str(), explicit_times, 0),
                SyscallFailsWithErrno(EACCES));
  }));

  auto auditallow_file =
      ScopedTempFDWithLabel("test_u:object_r:test_fs_auditallow_setattr_file_t:s0");
  ASSERT_TRUE(auditallow_file.is_valid());

  // Control: with `file { setattr }` permitted, non-owner fails with `EPERM` from `CAP_FOWNER`,
  // and an owner update on an `auditallow` file succeeds with a single granted `setattr` AVC.
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_test_setattr_only_t:s0", [&] {
    EXPECT_THAT(utimensat(AT_FDCWD, test_file.name().c_str(), explicit_times, 0),
                SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(utimensat(AT_FDCWD, auditallow_file.name().c_str(), explicit_times, 0),
                SyscallSucceeds());
  }));
}

// Verify non-owner `utimensat(..., nullptr, 0)` check ordering and AVC auditing across writable
// and read-only modes, held vs. dropped capabilities, and permissive mode (no duplicate `write`
// AVC).
// Regression test for https://fxbug.dev/592580871.
TEST(FsTest, UtimensatNowNonOwnerOrderingAndAuditing) {
  auto writable_file = ScopedTempFDWithLabel(kFallocateFileLabel);
  ASSERT_TRUE(writable_file.is_valid());
  ASSERT_THAT(fchmod(writable_file.fd(), 0666), SyscallSucceeds());
  ASSERT_THAT(fchown(writable_file.fd(), 1, 1), SyscallSucceeds());

  auto readonly_file = ScopedTempFDWithLabel(kFallocateFileLabel);
  ASSERT_TRUE(readonly_file.is_valid());
  ASSERT_THAT(fchmod(readonly_file.fd(), 0444), SyscallSucceeds());
  ASSERT_THAT(fchown(readonly_file.fd(), 1, 1), SyscallSucceeds());

  {
    auto enforcing = ScopedEnforcement::SetEnforcing();

    // Writable file with `CAP_FOWNER` held (denied by SELinux): falls back to DAC write, then
    // enforces SELinux `file { write }`.
    EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_t:s0", [&] {
      EXPECT_THAT(utimensat(AT_FDCWD, writable_file.name().c_str(), nullptr, 0), SyscallSucceeds());
    }));
    EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_test_setattr_only_t:s0", [&] {
      EXPECT_THAT(utimensat(AT_FDCWD, writable_file.name().c_str(), nullptr, 0),
                  SyscallFailsWithErrno(EACCES));
    }));

    // Writable file with `CAP_FOWNER` dropped: fails with `EACCES` and emits only `file { write }`.
    EXPECT_TRUE(RunSubprocessAsWithoutCaps(
        "test_u:test_r:test_fs_test_setattr_only_t:s0", {CAP_FOWNER}, [&] {
          EXPECT_THAT(utimensat(AT_FDCWD, writable_file.name().c_str(), nullptr, 0),
                      SyscallFailsWithErrno(EACCES));
        }));

    // Read-only file (`0444`): DAC fails before SELinux `file { write }` (no AVC when capabilities
    // are dropped; `fowner` then `dac_override` without `file { write }` when held).
    EXPECT_TRUE(RunSubprocessAsWithoutCaps(
        "test_u:test_r:test_fs_no_write_t:s0", {CAP_FOWNER, CAP_DAC_OVERRIDE}, [&] {
          EXPECT_THAT(utimensat(AT_FDCWD, readonly_file.name().c_str(), nullptr, 0),
                      SyscallFailsWithErrno(EACCES));
        }));
    EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_no_write_t:s0", [&] {
      EXPECT_THAT(utimensat(AT_FDCWD, readonly_file.name().c_str(), nullptr, 0),
                  SyscallFailsWithErrno(EACCES));
    }));
  }

  // Permissive mode: non-owner with `CAP_FOWNER` dropped emits a single `file { write }` AVC.
  auto permissive = ScopedEnforcement::SetPermissive();
  EXPECT_TRUE(
      RunSubprocessAsWithoutCaps("test_u:test_r:test_fs_test_setattr_only_t:s0", {CAP_FOWNER}, [&] {
        EXPECT_THAT(utimensat(AT_FDCWD, writable_file.name().c_str(), nullptr, 0),
                    SyscallSucceeds());
      }));
}

// Verify that read-only mounts return `EROFS` before SELinux `setattr` or capability checks for
// `chmod()` and `chown()`.
// Regression test for https://fxbug.dev/592580871.
TEST(FsTest, SetattrReadOnlyMountReturnsErofsBeforeSelinux) {
  test_helper::ScopedTempDir ro_dir;
  ASSERT_THAT(mount(ro_dir.path().c_str(), ro_dir.path().c_str(), nullptr, MS_BIND, nullptr),
              SyscallSucceeds());
  auto unmount_ro = fit::defer([&] { umount2(ro_dir.path().c_str(), MNT_DETACH); });

  std::string file_path = ro_dir.path() + "/file";
  {
    auto fscreate = ScopedTaskAttrResetter::SetTaskAttr("fscreate", kFallocateFileLabel);
    fbl::unique_fd fd(open(file_path.c_str(), O_CREAT | O_RDWR, 0644));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
    ASSERT_THAT(fchown(fd.get(), 1, 1), SyscallSucceeds());
  }

  ASSERT_THAT(
      mount(nullptr, ro_dir.path().c_str(), nullptr, MS_BIND | MS_REMOUNT | MS_RDONLY, nullptr),
      SyscallSucceeds());

  auto enforcing = ScopedEnforcement::SetEnforcing();

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_no_write_t:s0", [&] {
    EXPECT_THAT(chmod(file_path.c_str(), 0600), SyscallFailsWithErrno(EROFS));
    EXPECT_THAT(chown(file_path.c_str(), 2, 2), SyscallFailsWithErrno(EROFS));
  }));
}

// Verify that renaming a directory across parent directories checks `reparent` on the moving
// directory before checking `add_name` on the target parent directory.
TEST(FsTest, RenameChecksReparentBeforeAddName) {
  test_helper::ScopedTempDir old_dir;
  test_helper::ScopedTempDir new_dir;
  std::string moving_dir = old_dir.path() + "/sub";
  std::string target_dir = new_dir.path() + "/dst";

  ASSERT_THAT(mkdir(moving_dir.c_str(), 0700), SyscallSucceeds());

  auto enforcing = ScopedEnforcement::SetEnforcing();

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_rename_no_reparent_t:s0", [&]() {
    EXPECT_THAT(rename(moving_dir.c_str(), target_dir.c_str()), SyscallFailsWithErrno(EACCES));
  }));
}

// Verify that SELinux rename permission checks run before rejecting a bind-mounted source or
// destination with EBUSY.
TEST(FsTest, RenameChecksAccessBeforeMountpointBusy) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Not running with sysadmin capabilities, skipping test.";
  }

  test_helper::ScopedTempDir dir;
  test_helper::ScopedTempDir mount_src;
  std::string plain_dir = dir.path() + "/plain";
  std::string mounted_src = dir.path() + "/mounted_src";
  std::string mounted_dst = dir.path() + "/mounted_dst";
  ASSERT_THAT(mkdir(plain_dir.c_str(), 0700), SyscallSucceeds());
  ASSERT_THAT(mkdir(mounted_src.c_str(), 0700), SyscallSucceeds());
  ASSERT_THAT(mkdir(mounted_dst.c_str(), 0700), SyscallSucceeds());

  auto src_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMount::Mount(mount_src.path(), mounted_src, "", MS_BIND));
  auto dst_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMount::Mount(mount_src.path(), mounted_dst, "", MS_BIND));

  auto enforcing = ScopedEnforcement::SetEnforcing();
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_rename_no_reparent_t:s0", [&]() {
    EXPECT_THAT(rename(mounted_src.c_str(), plain_dir.c_str()), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(rename(plain_dir.c_str(), mounted_dst.c_str()), SyscallFailsWithErrno(EACCES));
  }));
}

constexpr char kSendfileDstLabel[] = "test_u:object_r:test_fs_sendfile_dst_t:s0";
constexpr char kPayload[] = "foo";
constexpr size_t kPayloadSize = sizeof(kPayload) - 1;

TEST(FsTest, GetdentsOnFileFdWithoutPermissionsReturnsEnotdir) {
  auto src_file = ScopedTempFDWithLabel(kSendfileSrcLabel);
  ASSERT_TRUE(src_file.is_valid());
  fbl::unique_fd wronly_fd(open(src_file.name().c_str(), O_WRONLY));
  ASSERT_THAT(wronly_fd.get(), SyscallSucceeds());

  auto enforcing = ScopedEnforcement::SetEnforcing();

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_no_read_t:s0", [&]() {
    char buf[1024] = {};
    EXPECT_THAT(syscall(SYS_getdents64, src_file.fd(), buf, sizeof(buf)),
                SyscallFailsWithErrno(ENOTDIR));
    EXPECT_THAT(syscall(SYS_getdents64, wronly_fd.get(), buf, sizeof(buf)),
                SyscallFailsWithErrno(ENOTDIR));
  }));
}

TEST(FsTest, ReadWriteOnlyFileFdWithoutPermissionsReturnsEbadf) {
  auto src_file = ScopedTempFDWithLabel(kSendfileSrcLabel);
  auto dst_file = ScopedTempFDWithLabel(kSendfileDstLabel);
  ASSERT_TRUE(src_file.is_valid());
  ASSERT_TRUE(dst_file.is_valid());
  ASSERT_THAT(write(src_file.fd(), kPayload, kPayloadSize), SyscallSucceedsWithValue(kPayloadSize));
  ASSERT_THAT(lseek(src_file.fd(), 0, SEEK_SET), SyscallSucceedsWithValue(0));

  fbl::unique_fd wronly_src_fd(open(src_file.name().c_str(), O_WRONLY));
  ASSERT_THAT(wronly_src_fd.get(), SyscallSucceeds());
  fbl::unique_fd rdonly_dst_fd(open(dst_file.name().c_str(), O_RDONLY));
  ASSERT_THAT(rdonly_dst_fd.get(), SyscallSucceeds());

  test_helper::ScopedPipe pipe;
  ASSERT_THAT(write(pipe.WriteSide().get(), kPayload, kPayloadSize),
              SyscallSucceedsWithValue(kPayloadSize));

  auto enforcing = ScopedEnforcement::SetEnforcing();

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_no_read_t:s0", [&]() {
    char buf[1024] = {};
    EXPECT_THAT(read(wronly_src_fd.get(), buf, sizeof(buf)), SyscallFailsWithErrno(EBADF));
    EXPECT_THAT(
        splice(wronly_src_fd.get(), nullptr, pipe.WriteSide().get(), nullptr, kPayloadSize, 0),
        SyscallFailsWithErrno(EBADF));
    EXPECT_THAT(splice(src_file.fd(), nullptr, pipe.ReadSide().get(), nullptr, kPayloadSize, 0),
                SyscallFailsWithErrno(EBADF));
  }));

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_fs_no_write_t:s0", [&]() {
    EXPECT_THAT(write(rdonly_dst_fd.get(), kPayload, kPayloadSize), SyscallFailsWithErrno(EBADF));
    EXPECT_THAT(
        splice(pipe.ReadSide().get(), nullptr, rdonly_dst_fd.get(), nullptr, kPayloadSize, 0),
        SyscallFailsWithErrno(EBADF));
    EXPECT_THAT(splice(pipe.WriteSide().get(), nullptr, dst_file.fd(), nullptr, kPayloadSize, 0),
                SyscallFailsWithErrno(EBADF));
  }));
}

struct FsSecurityTestParams {
  const char* test_domain;
  bool src_readable;
  bool dst_writable;
};

struct ScopedFifoWithLabel {
  test_helper::ScopedTempDir dir;
  fbl::unique_fd read_fd;
  fbl::unique_fd write_fd;

  static ScopedFifoWithLabel Create(std::string_view label) {
    ScopedFifoWithLabel fifo;
    std::string fifo_path = fifo.dir.path() + "/fifo";
    {
      auto fscreate = ScopedTaskAttrResetter::SetTaskAttr("fscreate", label);
      EXPECT_THAT(mkfifo(fifo_path.c_str(), 0600), SyscallSucceeds());
    }
    fifo.read_fd = fbl::unique_fd(open(fifo_path.c_str(), O_RDONLY | O_NONBLOCK));
    EXPECT_TRUE(fifo.read_fd.is_valid());
    fifo.write_fd = fbl::unique_fd(open(fifo_path.c_str(), O_WRONLY | O_NONBLOCK));
    EXPECT_TRUE(fifo.write_fd.is_valid());
    return fifo;
  }
};

class FsSecurityTest : public ::testing::TestWithParam<FsSecurityTestParams> {};

// Verify that sendfile enforces SELinux read/write permissions.
TEST_P(FsSecurityTest, Sendfile) {
  const auto& params = GetParam();
  auto src_file = ScopedTempFDWithLabel(kSendfileSrcLabel);
  auto dst_file = ScopedTempFDWithLabel(kSendfileDstLabel);
  ASSERT_TRUE(src_file.is_valid());
  ASSERT_TRUE(dst_file.is_valid());

  // Write some data to the src file.
  ASSERT_THAT(write(src_file.fd(), kPayload, kPayloadSize), SyscallSucceedsWithValue(kPayloadSize));
  ASSERT_THAT(lseek(src_file.fd(), 0, SEEK_SET), SyscallSucceedsWithValue(0));

  auto enforcing = ScopedEnforcement::SetEnforcing();
  std::string context = MakeTestSecurityContext(params.test_domain);

  EXPECT_TRUE(RunSubprocessAs(context, [&]() {
    EXPECT_THAT(
        sendfile(dst_file.fd(), src_file.fd(), nullptr, kPayloadSize),
        SyscallSucceedsOrFailsWithErrno(params.src_readable && params.dst_writable, EACCES));
  }));
}

// Verify that splice from a src file to a pipe enforces SELinux read permissions.
TEST_P(FsSecurityTest, SpliceFromSrc) {
  const auto& params = GetParam();
  auto src_file = ScopedTempFDWithLabel(kSendfileSrcLabel);
  ASSERT_TRUE(src_file.is_valid());
  ASSERT_THAT(write(src_file.fd(), kPayload, kPayloadSize), SyscallSucceedsWithValue(kPayloadSize));
  ASSERT_THAT(lseek(src_file.fd(), 0, SEEK_SET), SyscallSucceedsWithValue(0));

  test_helper::ScopedPipe pipe;

  auto enforcing = ScopedEnforcement::SetEnforcing();
  std::string context = MakeTestSecurityContext(params.test_domain);

  EXPECT_TRUE(RunSubprocessAs(context, [&]() {
    EXPECT_THAT(splice(src_file.fd(), nullptr, pipe.WriteSide().get(), nullptr, kPayloadSize, 0),
                SyscallSucceedsOrFailsWithErrno(params.src_readable, EACCES));
  }));
}

// Verify that splice from a pipe to a dst file enforces SELinux write permissions.
TEST_P(FsSecurityTest, SpliceToDst) {
  const auto& params = GetParam();
  auto dst_file = ScopedTempFDWithLabel(kSendfileDstLabel);
  ASSERT_TRUE(dst_file.is_valid());

  test_helper::ScopedPipe pipe;
  ASSERT_THAT(write(pipe.WriteSide().get(), kPayload, kPayloadSize),
              SyscallSucceedsWithValue(kPayloadSize));

  auto enforcing = ScopedEnforcement::SetEnforcing();
  std::string context = MakeTestSecurityContext(params.test_domain);

  EXPECT_TRUE(RunSubprocessAs(context, [&]() {
    EXPECT_THAT(splice(pipe.ReadSide().get(), nullptr, dst_file.fd(), nullptr, kPayloadSize, 0),
                SyscallSucceedsOrFailsWithErrno(params.dst_writable, EACCES));
  }));
}

// TODO(https://fxbug.dev/572276669): Verify whether pipe-to-pipe splice, tee, and vmsplice should
// check SELinux read/write permissions on the pipe endpoints.
TEST_P(FsSecurityTest, SplicePipeToPipe) {
  const auto& params = GetParam();
  auto src_fifo = ScopedFifoWithLabel::Create(kSendfileSrcLabel);
  auto dst_fifo = ScopedFifoWithLabel::Create(kSendfileDstLabel);
  ASSERT_TRUE(src_fifo.read_fd.is_valid() && src_fifo.write_fd.is_valid());
  ASSERT_TRUE(dst_fifo.read_fd.is_valid() && dst_fifo.write_fd.is_valid());

  ASSERT_THAT(write(src_fifo.write_fd.get(), kPayload, kPayloadSize),
              SyscallSucceedsWithValue(kPayloadSize));

  auto enforcing = ScopedEnforcement::SetEnforcing();
  std::string context = MakeTestSecurityContext(params.test_domain);

  EXPECT_TRUE(RunSubprocessAs(context, [&]() {
    EXPECT_THAT(
        splice(src_fifo.read_fd.get(), nullptr, dst_fifo.write_fd.get(), nullptr, kPayloadSize, 0),
        SyscallSucceedsWithValue(kPayloadSize));
  }));
}

// Verify that tee does not check SELinux read/write permissions on the pipe endpoints.
TEST_P(FsSecurityTest, Tee) {
  const auto& params = GetParam();
  auto src_fifo = ScopedFifoWithLabel::Create(kSendfileSrcLabel);
  auto dst_fifo = ScopedFifoWithLabel::Create(kSendfileDstLabel);
  ASSERT_TRUE(src_fifo.read_fd.is_valid() && src_fifo.write_fd.is_valid());
  ASSERT_TRUE(dst_fifo.read_fd.is_valid() && dst_fifo.write_fd.is_valid());

  ASSERT_THAT(write(src_fifo.write_fd.get(), kPayload, kPayloadSize),
              SyscallSucceedsWithValue(kPayloadSize));

  auto enforcing = ScopedEnforcement::SetEnforcing();
  std::string context = MakeTestSecurityContext(params.test_domain);

  EXPECT_TRUE(RunSubprocessAs(context, [&]() {
    EXPECT_THAT(tee(src_fifo.read_fd.get(), dst_fifo.write_fd.get(), kPayloadSize, 0),
                SyscallSucceedsWithValue(kPayloadSize));
  }));
}

// Verify that vmsplice writing into a pipe does not check SELinux write permission on the pipe.
TEST_P(FsSecurityTest, VmspliceToPipe) {
  const auto& params = GetParam();
  auto dst_fifo = ScopedFifoWithLabel::Create(kSendfileDstLabel);
  ASSERT_TRUE(dst_fifo.read_fd.is_valid() && dst_fifo.write_fd.is_valid());

  char buf[] = "foo";
  struct iovec iov = {.iov_base = buf, .iov_len = sizeof(buf) - 1};

  auto enforcing = ScopedEnforcement::SetEnforcing();
  std::string context = MakeTestSecurityContext(params.test_domain);

  EXPECT_TRUE(RunSubprocessAs(context, [&]() {
    EXPECT_THAT(vmsplice(dst_fifo.write_fd.get(), &iov, 1, 0),
                SyscallSucceedsWithValue(kPayloadSize));
  }));
}

// Verify that vmsplice reading from a pipe does not check SELinux read permission on the pipe.
TEST_P(FsSecurityTest, VmspliceFromPipe) {
  const auto& params = GetParam();
  auto src_fifo = ScopedFifoWithLabel::Create(kSendfileSrcLabel);
  ASSERT_TRUE(src_fifo.read_fd.is_valid() && src_fifo.write_fd.is_valid());

  ASSERT_THAT(write(src_fifo.write_fd.get(), kPayload, kPayloadSize),
              SyscallSucceedsWithValue(kPayloadSize));

  char buf[16] = {};
  struct iovec iov = {.iov_base = buf, .iov_len = kPayloadSize};

  auto enforcing = ScopedEnforcement::SetEnforcing();
  std::string context = MakeTestSecurityContext(params.test_domain);

  EXPECT_TRUE(RunSubprocessAs(context, [&]() {
    EXPECT_THAT(vmsplice(src_fifo.read_fd.get(), &iov, 1, 0),
                SyscallSucceedsWithValue(kPayloadSize));
  }));
}

INSTANTIATE_TEST_SUITE_P(FsSecurity, FsSecurityTest,
                         ::testing::Values(
                             FsSecurityTestParams{
                                 .test_domain = "test_fs_t",
                                 .src_readable = true,
                                 .dst_writable = true,
                             },
                             FsSecurityTestParams{
                                 .test_domain = "test_fs_no_read_t",
                                 .src_readable = false,
                                 .dst_writable = true,
                             },
                             FsSecurityTestParams{
                                 .test_domain = "test_fs_no_write_t",
                                 .src_readable = true,
                                 .dst_writable = false,
                             }),
                         [](const ::testing::TestParamInfo<FsSecurityTest::ParamType>& info) {
                           return info.param.test_domain;
                         });

}  // namespace
