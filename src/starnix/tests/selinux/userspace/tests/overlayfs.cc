// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fcntl.h>
#include <lib/fit/defer.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <sys/xattr.h>

#include <string>
#include <string_view>
#include <vector>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>
#include <linux/capability.h>

#include "src/lib/files/file.h"
#include "src/lib/fxl/strings/string_printf.h"
#include "src/starnix/tests/selinux/userspace/util.h"
#include "src/starnix/tests/syscalls/cpp/capabilities_helper.h"
#include "src/starnix/tests/syscalls/cpp/posix_acl_helper.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

extern std::string GetTestPolicyName() { return "overlayfs_policy"; }

namespace {

class OverlayFsTest : public IsolatedMountNamespaceTest {
 protected:
  void SetUp() override {
    ASSERT_TRUE(test_helper::HasSysAdmin());

    ASSERT_FALSE(temp_dir_.path().empty());

    overlay_ = temp_dir_.path() + "/overlay";
    ASSERT_THAT(mkdir(overlay_.c_str(), 0700), SyscallSucceeds());

    lower_ = temp_dir_.path() + "/lower";
    upper_base_ = temp_dir_.path() + "/upper_base";

    upper_ = upper_base_ + "/upper";
    work_ = upper_base_ + "/work";

    // Create the underlying directories with the appropriate labels.
    {
      auto resetter = ScopedTaskAttrResetter::SetTaskAttr(
          "fscreate", "test_u:object_r:test_overlayfs_file_t:s0");
      ASSERT_THAT(mkdir(lower_.c_str(), 0700), SyscallSucceeds());
      ASSERT_THAT(mkdir(upper_base_.c_str(), 0700), SyscallSucceeds());
      ASSERT_THAT(mkdir(upper_.c_str(), 0700), SyscallSucceeds());
      ASSERT_THAT(mkdir(work_.c_str(), 0700), SyscallSucceeds());
    }
  }

  void TearDown() override {
    // TODO: https://fxbug.dev/493818838 - This can flakily fail with EBUSY if a test, or subprocess
    // does not explicitly close all FDs it has opened on the overlay filesystem before completing.
    ASSERT_THAT(umount(overlay_.c_str()), SyscallSucceeds());
  }

  void Mount() { MountWith("test_u:test_r:test_overlayfs_mounter_t:s0"); }

  void MountWith(const char* mounter_label) {
    std::string options = fxl::StringPrintf("lowerdir=%s,upperdir=%s,workdir=%s", lower_.c_str(),
                                            upper_.c_str(), work_.c_str());
    ASSERT_TRUE(RunSubprocessAs(mounter_label, [&] {
      ASSERT_THAT(
          mount(nullptr, overlay_.c_str(), "overlay", MS_NOATIME | MS_NOSUID, options.c_str()),
          SyscallSucceeds());
    }));
  }

  void CreateLabeledLowerFile(std::string_view content, std::string_view label) {
    ASSERT_TRUE(files::WriteFile(lower_ + "/file", content));
    ASSERT_THAT(SetLabel(lower_ + "/file", label), SyscallResultIsOk());
  }

  static void CreateLabeledFileWithAcl(const std::string& path, std::string_view content,
                                       const std::vector<posix_acl_helper::AclEntry>& acl,
                                       std::string_view label) {
    ASSERT_TRUE(files::WriteFile(path, content));
    ASSERT_THAT(posix_acl_helper::SetAcl(path, posix_acl_helper::kAccessXattr, acl),
                SyscallSucceeds());
    ASSERT_THAT(SetLabel(path, label), SyscallResultIsOk());
  }

  test_helper::ScopedTempDir temp_dir_;

  std::string lower_;
  std::string upper_;
  std::string upper_base_;
  std::string work_;
  std::string overlay_;
};

// Generate an audit log of the checks that should be performed when mounting the overlay FS.
TEST_F(OverlayFsTest, PermissiveMountChecks) { ASSERT_NO_FATAL_FAILURE(Mount()); }

// Verify that the overlay FS root node uses the upper directory's root node xattrs.
TEST_F(OverlayFsTest, RootLabelMatchesUpper) {
  auto enforce = ScopedEnforcement::SetEnforcing();

  // Re-label the upper directory to a more specific label for this test.
  ASSERT_THAT(SetLabel(upper_, "test_u:object_r:test_overlayfs_upper_file_t:s0"),
              SyscallResultIsOk());

  ASSERT_NO_FATAL_FAILURE(Mount());

  EXPECT_EQ(GetLabel(overlay_), GetLabel(upper_));
}

// Verify that mounting an overlay when an empty `workdir/work` directory already exists only
// requires `dir { rmdir }` (not `read` or `open`) on that directory, and recreates it with the
// parent `workdir` label.
// Regression test for https://fxbug.dev/593173200.
TEST_F(OverlayFsTest, MountRemovesEmptyWorkSubdirWithoutReadPermission) {
  std::string stale_work = work_ + "/work";
  ASSERT_THAT(mkdir(stale_work.c_str(), 0000), SyscallSucceeds());
  ASSERT_THAT(SetLabel(stale_work, "test_u:object_r:test_overlayfs_rmdir_only_dir_t:s0"),
              SyscallResultIsOk());

  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_NO_FATAL_FAILURE(Mount());

  EXPECT_THAT(GetLabel(stale_work), SyscallResultIsOk("test_u:object_r:test_overlayfs_file_t:s0"));
}

// Verify that a file can be read from the lower FS if both caller and mounter can read it.
TEST_F(OverlayFsTest, ReadSucceedsWithPermissions) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_NO_FATAL_FAILURE(
      CreateLabeledLowerFile("lower_data", "test_u:object_r:test_overlayfs_file_t:s0"));
  ASSERT_NO_FATAL_FAILURE(Mount());

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
    std::string content;
    EXPECT_TRUE(files::ReadFileToString(overlay_ + "/file", &content));
    EXPECT_EQ(content, "lower_data");
  }));
}

// Verify that if the caller cannot write to a file then it won't be copied-up.
TEST_F(OverlayFsTest, CopyUpOnlyAfterAccessCheck) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_NO_FATAL_FAILURE(
      CreateLabeledLowerFile("lower_data", "test_u:object_r:test_overlayfs_read_only_file_t:s0"));
  ASSERT_NO_FATAL_FAILURE(Mount());

  // Attempt to write to the read-only labeled file, which neither mounter nor caller can write.
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
    fbl::unique_fd fd(open((overlay_ + "/file").c_str(), O_WRONLY));
    EXPECT_THAT(fd.get(), SyscallFailsWithErrno(EACCES));
  }));

  // Verify that the file was not promoted to the upper layer.
  EXPECT_FALSE(files::IsFile(upper_ + "/file"));
}

// Verify that opening a file to read requires both caller and mounter read access checks.
TEST_F(OverlayFsTest, OpenReadDeniedIfMounterCannotRead) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_NO_FATAL_FAILURE(CreateLabeledLowerFile(
      "lower_data", "test_u:object_r:test_overlayfs_mounter_no_read_file_t:s0"));

  ASSERT_NO_FATAL_FAILURE(Mount());

  // Even if the caller has read access, the read should fail because the mounter does not.
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
    fbl::unique_fd fd(open((overlay_ + "/file").c_str(), O_RDONLY));
    EXPECT_THAT(fd.get(), SyscallFailsWithErrno(EACCES));
  }));
}

// Verify that the write permission is not re-checked for the mounter if the caller switches an
// O_APPEND file to be non-append.
TEST_F(OverlayFsTest, ClearAppendNotDeniedIfMounterLacksWrite) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(files::WriteFile(upper_ + "/file", "upper_data"));
  ASSERT_THAT(
      SetLabel(upper_ + "/file", "test_u:object_r:test_overlayfs_mounter_append_only_file_t:s0"),
      SyscallResultIsOk());

  ASSERT_NO_FATAL_FAILURE(Mount());

  // Open the file with O_APPEND. This should succeed because both caller and mounter have 'append'.
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
    fbl::unique_fd fd(open((overlay_ + "/file").c_str(), O_WRONLY | O_APPEND));
    ASSERT_THAT(fd.get(), SyscallSucceeds());

    // Attempt to clear the O_APPEND flag. This requires 'write' permission on the underlying file,
    // but once the file has been opened the lack of mounter `write` permission is not relevant.
    int flags = SAFE_SYSCALL(fcntl(fd.get(), F_GETFL));
    ASSERT_THAT(flags, SyscallSucceeds());
    EXPECT_THAT(fcntl(fd.get(), F_SETFL, flags & ~O_APPEND), SyscallSucceeds());

    EXPECT_THAT(lseek(fd.get(), 0, SEEK_SET), SyscallSucceeds());
    EXPECT_THAT(write(fd.get(), "X", 1), SyscallSucceeds());
  }));
}

// Verify that if caller and mounter have write rights then a file will be copied up.
TEST_F(OverlayFsTest, CopyUpSucceedsWithPermissions) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_NO_FATAL_FAILURE(
      CreateLabeledLowerFile("lower_data", "test_u:object_r:test_overlayfs_file_t:s0"));
  ASSERT_NO_FATAL_FAILURE(Mount());

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
    EXPECT_TRUE(files::WriteFile(overlay_ + "/file", "new_data"));
  }));

  // Verify that the file was actually promoted to the upper layer.
  EXPECT_TRUE(files::IsFile(upper_ + "/file"));
}

// Verify that if the mounter only has append permission to a file then it cannot be copied-up for
// non-append writing by the caller, even if the caller can write to it.
TEST_F(OverlayFsTest, CopyUpDeniedIfMounterLacksWrite) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_NO_FATAL_FAILURE(CreateLabeledLowerFile(
      "upper_data", "test_u:object_r:test_overlayfs_mounter_append_only_file_t:s0"));

  ASSERT_NO_FATAL_FAILURE(Mount());

  // Open the file for writing and without O_APPEND. This should fail because the mounter lacks
  // `write` permission to the file's domain.
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
    fbl::unique_fd fd(open((overlay_ + "/file").c_str(), O_WRONLY));
    EXPECT_THAT(fd.get(), SyscallFailsWithErrno(EACCES));
  }));
}

// Verify that if the mounter only has append permission to a file then it cannot be copied-up even
// if the caller is only requesting append access.
TEST_F(OverlayFsTest, CopyUpDeniedForAppendIfMounterLacksWrite) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_NO_FATAL_FAILURE(CreateLabeledLowerFile(
      "upper_data", "test_u:object_r:test_overlayfs_mounter_append_only_file_t:s0"));

  ASSERT_NO_FATAL_FAILURE(Mount());

  // Open the file for writing with O_APPEND. This should fail because copy-up requires mounter
  // `write` permission.
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
    fbl::unique_fd fd(open((overlay_ + "/file").c_str(), O_WRONLY | O_APPEND));
    EXPECT_THAT(fd.get(), SyscallFailsWithErrno(EACCES));
  }));
}

// Verify the set of checks that are made when a file is opened and written by the caller, by
// running in permissive mode and accessing a file that neither caller nor mounter can access.
TEST_F(OverlayFsTest, AuditChecksFileOpenAndWrite) {
  ASSERT_NO_FATAL_FAILURE(
      CreateLabeledLowerFile("upper_data", "test_u:object_r:test_overlayfs_no_access_file_t:s0"));

  ASSERT_NO_FATAL_FAILURE(Mount());

  // Open the file for writing and write to it, to trigger audit logs describing the access checks.
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
    fbl::unique_fd fd(open((overlay_ + "/file").c_str(), O_WRONLY));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
    ASSERT_THAT(write(fd.get(), "test", 4), SyscallSucceeds());
  }));
}

// Verify the set of checks that are made when a file in the lower filesystem is opened and read by
// the caller, by running in permissive mode and accessing a file that neither caller nor mounter
// can access.
TEST_F(OverlayFsTest, AuditChecksFileOpenAndRead) {
  ASSERT_NO_FATAL_FAILURE(
      CreateLabeledLowerFile("upper_data", "test_u:object_r:test_overlayfs_no_access_file_t:s0"));

  ASSERT_NO_FATAL_FAILURE(Mount());

  // Open the file for reading and read from it, to trigger audit logs describing the access checks.
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
    fbl::unique_fd fd(open((overlay_ + "/file").c_str(), O_RDONLY));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
    char buf[1];
    ASSERT_THAT(read(fd.get(), &buf, sizeof(buf)), SyscallSucceeds());
  }));
}

// Verify that the mounter must have 'capability { mknod }' for the caller to be able to create a
// device node in the overlay.
TEST_F(OverlayFsTest, MknodRequiresMounterCapability) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_NO_FATAL_FAILURE(MountWith("test_u:test_r:test_overlayfs_mounter_no_mknod_t:s0"));

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
    ASSERT_TRUE(test_helper::HasCapability(CAP_MKNOD));
    EXPECT_THAT(mknod((overlay_ + "/devnode").c_str(), S_IFCHR | 0666, makedev(1, 3)),
                SyscallFailsWithErrno(EPERM));
  }));
}

// Verify that the caller must have 'capability { mknod }' to create a device node in the overlay.
TEST_F(OverlayFsTest, MknodRequiresCallerCapability) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_NO_FATAL_FAILURE(Mount());

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_no_mknod_t:s0", [&] {
    ASSERT_TRUE(test_helper::HasCapability(CAP_MKNOD));
    EXPECT_THAT(mknod((overlay_ + "/devnode").c_str(), S_IFCHR | 0666, makedev(1, 3)),
                SyscallFailsWithErrno(EPERM));
  }));
}

// Verify that a device node can be created in the overlay if both mounter and caller have
// 'capability { mknod }'.
TEST_F(OverlayFsTest, MknodSucceedsWithPermissions) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_NO_FATAL_FAILURE(Mount());

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
    ASSERT_TRUE(test_helper::HasCapability(CAP_MKNOD));
    EXPECT_THAT(mknod((overlay_ + "/devnode").c_str(), S_IFCHR | 0666, makedev(1, 3)),
                SyscallSucceeds());
  }));
}

// Verify that the mounter does not require 'capability { mknod }' in order for "overlay" FS to
// create a whiteout node when the caller removes a file that exists in the lower layer.
TEST_F(OverlayFsTest, UnlinkLowerDoesNotRequireMounterMknodCapability) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_NO_FATAL_FAILURE(
      CreateLabeledLowerFile("data", "test_u:object_r:test_overlayfs_file_t:s0"));

  ASSERT_NO_FATAL_FAILURE(MountWith("test_u:test_r:test_overlayfs_mounter_no_mknod_t:s0"));

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
    EXPECT_THAT(unlink((overlay_ + "/file").c_str()), SyscallSucceeds());
  }));
}

// Verify that retrieving a file's security label through OverlayFS is denied if the mounter lacks
// the 'getattr' permission, even if the caller has it.
TEST_F(OverlayFsTest, SecurityLabelAccessDeniedIfMounterGetattrDenied) {
  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_NO_FATAL_FAILURE(CreateLabeledLowerFile(
      "lower_data", "test_u:object_r:test_overlayfs_mounter_no_getattr_file_t:s0"));

  ASSERT_NO_FATAL_FAILURE(Mount());

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
    // Verify that retrieving the SELinux label (getxattr) fails.
    EXPECT_THAT(GetLabel(overlay_ + "/file"), SyscallResultIsErrno(EACCES));

    // Verify that stat() also fails.
    struct stat st;
    EXPECT_THAT(stat((overlay_ + "/file").c_str(), &st), SyscallFailsWithErrno(EACCES));
  }));
}

// Verify that the file is inaccessible when the mounter cannot perform 'getattr' to allow the
// security label to be determined. Audit log expectations verify that the denial is directly the
// result of the `getattr` denial, rather than arising due to an effective "unlabeled" label.
TEST_F(OverlayFsTest, FileIsInaccessibleIfMounterGetattrDenied) {
  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_NO_FATAL_FAILURE(CreateLabeledLowerFile(
      "lower_data", "test_u:object_r:test_overlayfs_mounter_no_getattr_file_t:s0"));

  ASSERT_NO_FATAL_FAILURE(Mount());

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
    fbl::unique_fd fd(open((overlay_ + "/file").c_str(), O_RDONLY));
    ASSERT_THAT(fd.get(), SyscallFailsWithErrno(EACCES));
  }));
}

// Verify that `chmod()` on an upper file enforces `file { setattr }` against the mounter (`force`
// is `false`), while privilege clearing on `write()` (`FORCE`) succeeds without mounter `setattr`.
// Regression test for https://fxbug.dev/584299369 and https://fxbug.dev/584229686.
TEST_F(OverlayFsTest, UpperSetattrChecksRespectForce) {
  ASSERT_TRUE(files::WriteFile(upper_ + "/file", "upper_data"));
  ASSERT_THAT(chmod((upper_ + "/file").c_str(), S_ISUID | S_ISGID | 0777), SyscallSucceeds());
  ASSERT_THAT(
      SetLabel(upper_ + "/file", "test_u:object_r:test_overlayfs_mounter_no_setattr_file_t:s0"),
      SyscallResultIsOk());

  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_NO_FATAL_FAILURE(Mount());

  // `chmod()` propagates `force = false`, so the mounter's lack of `setattr` denies it.
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
    EXPECT_THAT(chmod((overlay_ + "/file").c_str(), 0755), SyscallFailsWithErrno(EACCES));

    struct stat st{};
    ASSERT_THAT(stat((overlay_ + "/file").c_str(), &st), SyscallSucceeds());
    EXPECT_EQ(st.st_mode & static_cast<mode_t>(S_ISUID | S_ISGID | 0777),
              static_cast<mode_t>(S_ISUID | S_ISGID | 0777));
  }));

  // Clearing `S_ISUID`/`S_ISGID` propagates `FORCE`, bypassing mounter `setattr` checks.
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    test_helper::UnsetCapability(CAP_FSETID);
    EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
      fbl::unique_fd fd(open((overlay_ + "/file").c_str(), O_WRONLY));
      ASSERT_THAT(fd.get(), SyscallSucceeds());
      EXPECT_THAT(write(fd.get(), "X", 1), SyscallSucceedsWithValue(1));
    }));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  struct stat st{};
  ASSERT_THAT(stat((upper_ + "/file").c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_mode & static_cast<mode_t>(S_ISUID | S_ISGID), 0u);
}

// Verify that appending to an upper file clears S_ISUID, S_ISGID, and `security.capability` even
// when the caller domain lacks `file { setattr }` and `capability { fsetid setfcap }` and the
// mounter domain lacks `capability { fsetid }`.
// Regression test for https://fxbug.dev/584229686 and https://fxbug.dev/584299369.
TEST_F(OverlayFsTest, AppendClearsPrivilegesWithoutSetattrOrSetfcap) {
  ASSERT_TRUE(files::WriteFile(upper_ + "/file", "upper_data"));
  ASSERT_THAT(chmod((upper_ + "/file").c_str(), S_ISUID | S_ISGID | 0777), SyscallSucceeds());
  ASSERT_THAT(test_helper::SetFileCapabilitiesV2(upper_ + "/file", 1ULL << CAP_NET_RAW),
              SyscallSucceeds());
  ASSERT_THAT(
      SetLabel(upper_ + "/file", "test_u:object_r:test_overlayfs_mounter_append_only_file_t:s0"),
      SyscallResultIsOk());

  test_helper::UnsetCapability(CAP_FSETID);
  auto restore_fsetid = fit::defer([] { test_helper::SetCapabilityEffective(CAP_FSETID); });

  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_NO_FATAL_FAILURE(Mount());

  test_helper::UnsetCapability(CAP_SETFCAP);
  auto restore_setfcap = fit::defer([] { test_helper::SetCapabilityEffective(CAP_SETFCAP); });

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
    fbl::unique_fd fd(open((overlay_ + "/file").c_str(), O_WRONLY | O_APPEND));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
    EXPECT_THAT(write(fd.get(), "X", 1), SyscallSucceedsWithValue(1));
  }));

  struct stat st{};
  ASSERT_THAT(stat((upper_ + "/file").c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_mode & static_cast<mode_t>(S_ISUID | S_ISGID), 0u);
  EXPECT_THAT(getxattr((upper_ + "/file").c_str(), "security.capability", nullptr, 0),
              SyscallFailsWithErrno(ENODATA));
}

// Verify that copying up and modifying a lower file clears S_ISUID, S_ISGID, and
// `security.capability` even when the caller domain lacks `capability { fsetid setfcap }` and the
// mounter domain lacks `capability { fsetid }`.
// Regression test for https://fxbug.dev/584299369.
TEST_F(OverlayFsTest, CopyUpAndModifyClearsPrivilegesWithoutSetfcap) {
  ASSERT_TRUE(files::WriteFile(lower_ + "/file", "lower_data"));
  ASSERT_THAT(chmod((lower_ + "/file").c_str(), S_ISUID | S_ISGID | 0777), SyscallSucceeds());
  ASSERT_THAT(test_helper::SetFileCapabilitiesV2(lower_ + "/file", 1ULL << CAP_NET_RAW),
              SyscallSucceeds());
  ASSERT_THAT(SetLabel(lower_ + "/file", "test_u:object_r:test_overlayfs_file_t:s0"),
              SyscallResultIsOk());

  test_helper::UnsetCapability(CAP_FSETID);
  auto restore_fsetid = fit::defer([] { test_helper::SetCapabilityEffective(CAP_FSETID); });

  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_NO_FATAL_FAILURE(Mount());

  test_helper::UnsetCapability(CAP_SETFCAP);
  auto restore_setfcap = fit::defer([] { test_helper::SetCapabilityEffective(CAP_SETFCAP); });

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
    EXPECT_TRUE(files::WriteFile(overlay_ + "/file", "new_data"));
  }));

  for (const std::string& base : {overlay_, upper_}) {
    std::string path = base + "/file";
    struct stat st{};
    ASSERT_THAT(stat(path.c_str(), &st), SyscallSucceeds());
    EXPECT_EQ(st.st_mode & static_cast<mode_t>(S_ISUID | S_ISGID), 0u);
    EXPECT_THAT(getxattr(path.c_str(), "security.capability", nullptr, 0),
                SyscallFailsWithErrno(ENODATA));
  }
}

// Verify that modifying an upper file carrying `security.capability` fails with `EPERM` when the
// mounter lacks SELinux `capability { setfcap }`, even if the caller holds it.
TEST_F(OverlayFsTest, KillprivDeniedIfMounterLacksSetfcap) {
  ASSERT_TRUE(files::WriteFile(upper_ + "/file", "upper_data"));
  ASSERT_THAT(chmod((upper_ + "/file").c_str(), 0755), SyscallSucceeds());
  ASSERT_THAT(test_helper::SetFileCapabilitiesV2(upper_ + "/file", 1ULL << CAP_NET_RAW),
              SyscallSucceeds());
  ASSERT_THAT(SetLabel(upper_ + "/file", "test_u:object_r:test_overlayfs_file_t:s0"),
              SyscallResultIsOk());

  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_NO_FATAL_FAILURE(MountWith("test_u:test_r:test_overlayfs_mounter_no_setfcap_t:s0"));

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
    EXPECT_THAT(truncate((overlay_ + "/file").c_str(), 2), SyscallFailsWithErrno(EPERM));
  }));

  struct stat st{};
  ASSERT_THAT(stat((upper_ + "/file").c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_size, 10);
  EXPECT_THAT(getxattr((upper_ + "/file").c_str(), "security.capability", nullptr, 0),
              SyscallSucceeds());
}

// Verify that writing to an upper file carrying `security.capability` fails with `EACCES` when
// the mounter lacks `file { setattr }`, even if the caller has `file { write setattr }`.
TEST_F(OverlayFsTest, KillprivDeniedIfMounterLacksSetattr) {
  ASSERT_TRUE(files::WriteFile(upper_ + "/file", "upper_data"));
  ASSERT_THAT(chmod((upper_ + "/file").c_str(), 0777), SyscallSucceeds());
  ASSERT_THAT(test_helper::SetFileCapabilitiesV2(upper_ + "/file", 1ULL << CAP_NET_RAW),
              SyscallSucceeds());
  ASSERT_THAT(
      SetLabel(upper_ + "/file", "test_u:object_r:test_overlayfs_mounter_no_setattr_file_t:s0"),
      SyscallResultIsOk());

  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_NO_FATAL_FAILURE(Mount());

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
    fbl::unique_fd fd(open((overlay_ + "/file").c_str(), O_WRONLY));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
    EXPECT_THAT(write(fd.get(), "X", 1), SyscallFailsWithErrno(EACCES));
  }));

  std::string contents;
  ASSERT_TRUE(files::ReadFileToString(upper_ + "/file", &contents));
  EXPECT_EQ(contents, "upper_data");
  EXPECT_THAT(getxattr((upper_ + "/file").c_str(), "security.capability", nullptr, 0),
              SyscallSucceeds());
}

// Verify that `ftruncate()` on an upper file opened with `O_WRONLY | O_APPEND` fails with `EACCES`
// when the mounter has `append` (but not `write`) permission on the upper file, and preserves file
// contents and `S_ISUID`/`S_ISGID`.
TEST_F(OverlayFsTest, FtruncateDeniedIfMounterLacksWrite) {
  ASSERT_TRUE(files::WriteFile(upper_ + "/file", "upper_data"));
  ASSERT_THAT(chmod((upper_ + "/file").c_str(), S_ISUID | S_ISGID | 0777), SyscallSucceeds());
  ASSERT_THAT(
      SetLabel(upper_ + "/file", "test_u:object_r:test_overlayfs_mounter_append_only_file_t:s0"),
      SyscallResultIsOk());

  test_helper::UnsetCapability(CAP_FSETID);
  auto restore_fsetid = fit::defer([] { test_helper::SetCapabilityEffective(CAP_FSETID); });

  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_NO_FATAL_FAILURE(Mount());

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
    fbl::unique_fd fd(open((overlay_ + "/file").c_str(), O_WRONLY | O_APPEND));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
    EXPECT_THAT(ftruncate(fd.get(), 0), SyscallFailsWithErrno(EACCES));
  }));

  std::string contents;
  ASSERT_TRUE(files::ReadFileToString(upper_ + "/file", &contents));
  EXPECT_EQ(contents, "upper_data");
  struct stat st{};
  ASSERT_THAT(stat((upper_ + "/file").c_str(), &st), SyscallSucceeds());
  EXPECT_NE(st.st_mode & S_ISUID, 0u);
  EXPECT_NE(st.st_mode & S_ISGID, 0u);
}

// Verify that no-op `chown()` (`(-1, -1)` and same UID/GID) on a lower file carrying
// `security.capability` is denied before copy-up or capability stripping when the caller lacks
// `file { write }` and `file { setattr }`.
// Regression test for https://fxbug.dev/591938580.
TEST_F(OverlayFsTest, ChownNoOpDeniedBeforeCopyUp) {
  ASSERT_TRUE(files::WriteFile(lower_ + "/file", "lower_data"));
  ASSERT_THAT(chmod((lower_ + "/file").c_str(), 0755), SyscallSucceeds());
  ASSERT_THAT(test_helper::SetFileCapabilitiesV2(lower_ + "/file", 1ULL << CAP_NET_RAW),
              SyscallSucceeds());
  ASSERT_THAT(
      SetLabel(lower_ + "/file", "test_u:object_r:test_overlayfs_caller_read_only_file_t:s0"),
      SyscallResultIsOk());

  struct stat lower_st{};
  ASSERT_THAT(stat((lower_ + "/file").c_str(), &lower_st), SyscallSucceeds());

  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_NO_FATAL_FAILURE(Mount());

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
    EXPECT_THAT(chown((overlay_ + "/file").c_str(), -1, -1), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(chown((overlay_ + "/file").c_str(), lower_st.st_uid, lower_st.st_gid),
                SyscallFailsWithErrno(EACCES));
  }));

  EXPECT_FALSE(files::IsFile(upper_ + "/file"));
  EXPECT_THAT(getxattr((lower_ + "/file").c_str(), "security.capability", nullptr, 0),
              SyscallSucceeds());
}

// Verify that no-op `chown()` on an upper file enforces the mounter's `file { setattr }` (for
// same-UID/GID `chown` or `chown(-1, -1)` that clears SUID/SGID) and `file { write }` (for
// `chown(-1, -1)` without mode changes) checks even when the file has no `security.capability`.
// Regression test for https://fxbug.dev/591938580.
TEST_F(OverlayFsTest, ChownNoOpEnforcesMounterAccessOnUpper) {
  ASSERT_TRUE(files::WriteFile(upper_ + "/no_setattr", "upper_data"));
  ASSERT_THAT(SetLabel(upper_ + "/no_setattr",
                       "test_u:object_r:test_overlayfs_mounter_no_setattr_file_t:s0"),
              SyscallResultIsOk());
  ASSERT_TRUE(files::WriteFile(upper_ + "/no_setattr_suid", "upper_data"));
  ASSERT_THAT(chmod((upper_ + "/no_setattr_suid").c_str(), S_ISUID | S_ISGID | 0755),
              SyscallSucceeds());
  ASSERT_THAT(SetLabel(upper_ + "/no_setattr_suid",
                       "test_u:object_r:test_overlayfs_mounter_no_setattr_file_t:s0"),
              SyscallResultIsOk());
  ASSERT_TRUE(files::WriteFile(upper_ + "/no_write", "upper_data"));
  ASSERT_THAT(SetLabel(upper_ + "/no_write",
                       "test_u:object_r:test_overlayfs_mounter_append_only_file_t:s0"),
              SyscallResultIsOk());

  struct stat no_setattr_st{};
  ASSERT_THAT(stat((upper_ + "/no_setattr").c_str(), &no_setattr_st), SyscallSucceeds());

  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_NO_FATAL_FAILURE(Mount());

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
    EXPECT_THAT(
        chown((overlay_ + "/no_setattr").c_str(), no_setattr_st.st_uid, no_setattr_st.st_gid),
        SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(chown((overlay_ + "/no_setattr_suid").c_str(), -1, -1),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(chown((overlay_ + "/no_write").c_str(), -1, -1), SyscallFailsWithErrno(EACCES));
  }));

  struct stat suid_st{};
  ASSERT_THAT(stat((upper_ + "/no_setattr_suid").c_str(), &suid_st), SyscallSucceeds());
  EXPECT_EQ(suid_st.st_mode & static_cast<mode_t>(S_ISUID | S_ISGID),
            static_cast<mode_t>(S_ISUID | S_ISGID));
}

// Verify that `chown()` on an upper file carrying `security.capability` fails with `EPERM` when
// the mounter lacks SELinux `capability { setfcap }`, leaving both ownership and
// `security.capability` unchanged.
// Regression test for https://fxbug.dev/591938580.
TEST_F(OverlayFsTest, ChownUpperWithCapsDeniedIfMounterLacksSetfcap) {
  ASSERT_TRUE(files::WriteFile(upper_ + "/file", "upper_data"));
  ASSERT_THAT(chown((upper_ + "/file").c_str(), 0, 1), SyscallSucceeds());
  ASSERT_THAT(chmod((upper_ + "/file").c_str(), 0755), SyscallSucceeds());
  ASSERT_THAT(test_helper::SetFileCapabilitiesV2(upper_ + "/file", 1ULL << CAP_NET_RAW),
              SyscallSucceeds());
  ASSERT_THAT(SetLabel(upper_ + "/file", "test_u:object_r:test_overlayfs_file_t:s0"),
              SyscallResultIsOk());

  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_NO_FATAL_FAILURE(MountWith("test_u:test_r:test_overlayfs_mounter_no_setfcap_t:s0"));

  // Caller (uid 0, gid 0) owns the file and belongs to gid 0, so changing the group to 0 does not
  // require `CAP_CHOWN`, isolating the mounter `capability { setfcap }` check during privilege
  // revocation.
  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
    EXPECT_THAT(chown((overlay_ + "/file").c_str(), -1, 0), SyscallFailsWithErrno(EPERM));
  }));

  for (const std::string& base : {overlay_, upper_}) {
    std::string path = base + "/file";
    struct stat st{};
    ASSERT_THAT(stat(path.c_str(), &st), SyscallSucceeds());
    EXPECT_EQ(st.st_uid, 0u);
    EXPECT_EQ(st.st_gid, 1u);
    EXPECT_THAT(getxattr(path.c_str(), "security.capability", nullptr, 0), SyscallSucceeds());
  }
}

// Verify that `fallocate()` on an upper file carrying `security.capability` fails with `EPERM`
// when the mounter lacks SELinux `capability { setfcap }`, even if the caller holds it.
TEST_F(OverlayFsTest, KillprivFallocateDeniedIfMounterLacksSetfcap) {
  ASSERT_TRUE(files::WriteFile(upper_ + "/file", "upper_data"));
  ASSERT_THAT(chmod((upper_ + "/file").c_str(), 0755), SyscallSucceeds());
  ASSERT_THAT(test_helper::SetFileCapabilitiesV2(upper_ + "/file", 1ULL << CAP_NET_RAW),
              SyscallSucceeds());
  ASSERT_THAT(SetLabel(upper_ + "/file", "test_u:object_r:test_overlayfs_file_t:s0"),
              SyscallResultIsOk());

  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_NO_FATAL_FAILURE(MountWith("test_u:test_r:test_overlayfs_mounter_no_setfcap_t:s0"));

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
    fbl::unique_fd fd(open((overlay_ + "/file").c_str(), O_RDWR));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
    EXPECT_THAT(fallocate(fd.get(), 0, 0, 16), SyscallFailsWithErrno(EPERM));
  }));

  struct stat st{};
  ASSERT_THAT(stat((upper_ + "/file").c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_size, 10);
  EXPECT_THAT(getxattr((upper_ + "/file").c_str(), "security.capability", nullptr, 0),
              SyscallSucceeds());
}

// Verify that `fallocate()` on an upper file carrying `security.capability` fails with `EACCES`
// when the mounter lacks `file { setattr }`, even if the caller has `file { write setattr }`.
TEST_F(OverlayFsTest, KillprivFallocateDeniedIfMounterLacksSetattr) {
  ASSERT_TRUE(files::WriteFile(upper_ + "/file", "upper_data"));
  ASSERT_THAT(chmod((upper_ + "/file").c_str(), 0777), SyscallSucceeds());
  ASSERT_THAT(test_helper::SetFileCapabilitiesV2(upper_ + "/file", 1ULL << CAP_NET_RAW),
              SyscallSucceeds());
  ASSERT_THAT(
      SetLabel(upper_ + "/file", "test_u:object_r:test_overlayfs_mounter_no_setattr_file_t:s0"),
      SyscallResultIsOk());

  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_NO_FATAL_FAILURE(Mount());

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
    fbl::unique_fd fd(open((overlay_ + "/file").c_str(), O_RDWR));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
    EXPECT_THAT(fallocate(fd.get(), 0, 0, 16), SyscallFailsWithErrno(EACCES));
  }));

  struct stat st{};
  ASSERT_THAT(stat((upper_ + "/file").c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_size, 10);
  std::string contents;
  ASSERT_TRUE(files::ReadFileToString(upper_ + "/file", &contents));
  EXPECT_EQ(contents, "upper_data");
  EXPECT_THAT(getxattr((upper_ + "/file").c_str(), "security.capability", nullptr, 0),
              SyscallSucceeds());
}

// Verify that `utimensat(..., nullptr, 0)` on an upper file checks the mounter's `file { write }`
// permission rather than `file { setattr }`, while explicit timestamps still check the mounter's
// `file { setattr }` permission.
// Regression test for https://fxbug.dev/592579999.
TEST_F(OverlayFsTest, UtimensatNowChecksMounterWriteNotSetattr) {
  ASSERT_TRUE(files::WriteFile(upper_ + "/no_setattr", "upper_data"));
  ASSERT_THAT(SetLabel(upper_ + "/no_setattr",
                       "test_u:object_r:test_overlayfs_mounter_no_setattr_file_t:s0"),
              SyscallResultIsOk());
  ASSERT_TRUE(files::WriteFile(upper_ + "/no_write", "upper_data"));
  ASSERT_THAT(SetLabel(upper_ + "/no_write",
                       "test_u:object_r:test_overlayfs_mounter_append_only_file_t:s0"),
              SyscallResultIsOk());

  const struct timespec explicit_times[2] = {
      {.tv_sec = 2000, .tv_nsec = 0},
      {.tv_sec = 2000, .tv_nsec = 0},
  };

  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_NO_FATAL_FAILURE(Mount());

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
    EXPECT_THAT(utimensat(AT_FDCWD, (overlay_ + "/no_setattr").c_str(), nullptr, 0),
                SyscallSucceeds());
    EXPECT_THAT(utimensat(AT_FDCWD, (overlay_ + "/no_setattr").c_str(), explicit_times, 0),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(utimensat(AT_FDCWD, (overlay_ + "/no_write").c_str(), nullptr, 0),
                SyscallFailsWithErrno(EACCES));
  }));
}

// Verify that `utimensat(..., nullptr, 0)` on non-owner upper files audits both caller and mounter
// `CAP_FOWNER` checks before enforcing mounter `file { write }` (not `setattr`), and on lower-only
// files enforces mounter `file { write }` without copying up on denial.
// Regression test for https://fxbug.dev/592580871.
TEST_F(OverlayFsTest, UtimensatNowNonOwnerOnLowerAndUpper) {
  ASSERT_TRUE(files::WriteFile(upper_ + "/upper_other_owner", "upper_data"));
  ASSERT_THAT(chmod((upper_ + "/upper_other_owner").c_str(), 0666), SyscallSucceeds());
  ASSERT_THAT(chown((upper_ + "/upper_other_owner").c_str(), 1, 1), SyscallSucceeds());
  ASSERT_THAT(SetLabel(upper_ + "/upper_other_owner",
                       "test_u:object_r:test_overlayfs_mounter_no_setattr_file_t:s0"),
              SyscallResultIsOk());

  ASSERT_TRUE(files::WriteFile(lower_ + "/lower_owner", "lower_data"));
  ASSERT_THAT(chmod((lower_ + "/lower_owner").c_str(), 0666), SyscallSucceeds());
  ASSERT_THAT(SetLabel(lower_ + "/lower_owner", "test_u:object_r:test_overlayfs_file_t:s0"),
              SyscallResultIsOk());

  ASSERT_TRUE(files::WriteFile(lower_ + "/lower_no_write", "lower_data"));
  ASSERT_THAT(chmod((lower_ + "/lower_no_write").c_str(), 0666), SyscallSucceeds());
  ASSERT_THAT(chown((lower_ + "/lower_no_write").c_str(), 1, 1), SyscallSucceeds());
  ASSERT_THAT(SetLabel(lower_ + "/lower_no_write",
                       "test_u:object_r:test_overlayfs_mounter_append_only_file_t:s0"),
              SyscallResultIsOk());

  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_NO_FATAL_FAILURE(Mount());

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
    EXPECT_THAT(utimensat(AT_FDCWD, (overlay_ + "/upper_other_owner").c_str(), nullptr, 0),
                SyscallSucceeds());
    EXPECT_THAT(utimensat(AT_FDCWD, (overlay_ + "/lower_owner").c_str(), nullptr, 0),
                SyscallSucceeds());
    EXPECT_THAT(utimensat(AT_FDCWD, (overlay_ + "/lower_no_write").c_str(), nullptr, 0),
                SyscallFailsWithErrno(EACCES));
  }));

  EXPECT_TRUE(files::IsFile(upper_ + "/lower_owner"));
  EXPECT_FALSE(files::IsFile(upper_ + "/lower_no_write"));
}

// Verify that explicit-timestamp `utimensat` on lower-only files enforces the mounter's
// `file { setattr }` permission before copy-up: it copies up when allowed and fails with `EACCES`
// without copying up when denied.
// Regression test for https://fxbug.dev/592580871.
TEST_F(OverlayFsTest, UtimensatExplicitOnLowerOnly) {
  ASSERT_TRUE(files::WriteFile(lower_ + "/lower_allowed", "lower_data"));
  ASSERT_THAT(SetLabel(lower_ + "/lower_allowed", "test_u:object_r:test_overlayfs_file_t:s0"),
              SyscallResultIsOk());

  ASSERT_TRUE(files::WriteFile(lower_ + "/lower_no_setattr", "lower_data"));
  ASSERT_THAT(SetLabel(lower_ + "/lower_no_setattr",
                       "test_u:object_r:test_overlayfs_mounter_no_setattr_file_t:s0"),
              SyscallResultIsOk());

  const struct timespec explicit_times[2] = {
      {.tv_sec = 2000, .tv_nsec = 0},
      {.tv_sec = 2000, .tv_nsec = 0},
  };

  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_NO_FATAL_FAILURE(Mount());

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
    EXPECT_THAT(utimensat(AT_FDCWD, (overlay_ + "/lower_allowed").c_str(), explicit_times, 0),
                SyscallSucceeds());
    EXPECT_THAT(utimensat(AT_FDCWD, (overlay_ + "/lower_no_setattr").c_str(), explicit_times, 0),
                SyscallFailsWithErrno(EACCES));
  }));

  EXPECT_TRUE(files::IsFile(upper_ + "/lower_allowed"));
  EXPECT_FALSE(files::IsFile(upper_ + "/lower_no_setattr"));
}

// Verify that under enforcing SELinux, when both caller and mounter have full file permissions,
// `getxattr(2)`/`fgetxattr(2)`/`setxattr(2)`/`fsetxattr(2)`/`removexattr(2)`/`fremovexattr(2)`
// succeed on lower and upper files and copy-up preserves the lower ACL.
TEST_F(OverlayFsTest, PosixAclAllowedWithMounterPermissions) {
  namespace acl = posix_acl_helper;
  const std::vector<acl::AclEntry> initial_acl = {
      acl::UserObj(acl::kPermRW), acl::User(2000, acl::kPermRead), acl::GroupObj(acl::kPermNone),
      acl::Mask(acl::kPermRead),  acl::Other(acl::kPermNone),
  };
  const std::vector<acl::AclEntry> updated_acl = {
      acl::UserObj(acl::kPermRW), acl::User(2000, acl::kPermRW), acl::GroupObj(acl::kPermNone),
      acl::Mask(acl::kPermRW),    acl::Other(acl::kPermNone),
  };
  constexpr std::string_view kAllowedLabel = "test_u:object_r:test_overlayfs_file_t:s0";

  ASSERT_NO_FATAL_FAILURE(CreateLabeledFileWithAcl(lower_ + "/copy_up_file", "copy_up_data",
                                                   initial_acl, kAllowedLabel));
  ASSERT_NO_FATAL_FAILURE(
      CreateLabeledFileWithAcl(lower_ + "/lower_file", "lower_data", initial_acl, kAllowedLabel));
  ASSERT_NO_FATAL_FAILURE(
      CreateLabeledFileWithAcl(upper_ + "/upper_file", "upper_data", initial_acl, kAllowedLabel));

  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_NO_FATAL_FAILURE(Mount());

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
    // Opening a lower-only file read-write copies it up and preserves its lower POSIX ACL.
    {
      const std::string copy_up_path = overlay_ + "/copy_up_file";
      fbl::unique_fd copy_up_fd(open(copy_up_path.c_str(), O_RDWR));
      ASSERT_THAT(copy_up_fd.get(), SyscallSucceeds());
      EXPECT_THAT(acl::GetAcl(copy_up_path, acl::kAccessXattr), SyscallResultIsOk(initial_acl));
      EXPECT_THAT(acl::FGetAcl(copy_up_fd.get(), acl::kAccessXattr),
                  SyscallResultIsOk(initial_acl));
    }

    // Path and FD ACL read, set, and remove operations succeed on both lower-only and upper nodes.
    for (const std::string& path : {overlay_ + "/lower_file", overlay_ + "/upper_file"}) {
      SCOPED_TRACE(path);
      fbl::unique_fd caller_fd(open(path.c_str(), O_RDONLY));
      ASSERT_THAT(caller_fd.get(), SyscallSucceeds());
      EXPECT_THAT(acl::GetAcl(path, acl::kAccessXattr), SyscallResultIsOk(initial_acl));
      EXPECT_THAT(acl::FGetAcl(caller_fd.get(), acl::kAccessXattr), SyscallResultIsOk(initial_acl));

      EXPECT_THAT(acl::SetAcl(path, acl::kAccessXattr, updated_acl), SyscallSucceeds());
      EXPECT_THAT(acl::GetAcl(path, acl::kAccessXattr), SyscallResultIsOk(updated_acl));
      EXPECT_THAT(acl::FGetAcl(caller_fd.get(), acl::kAccessXattr), SyscallResultIsOk(updated_acl));

      EXPECT_THAT(removexattr(path.c_str(), acl::kAccessXattr), SyscallSucceeds());
      EXPECT_THAT(acl::GetAcl(path, acl::kAccessXattr), SyscallResultIsErrno(ENODATA));

      EXPECT_THAT(acl::FSetAcl(caller_fd.get(), acl::kAccessXattr, updated_acl), SyscallSucceeds());
      EXPECT_THAT(acl::FGetAcl(caller_fd.get(), acl::kAccessXattr), SyscallResultIsOk(updated_acl));

      EXPECT_THAT(fremovexattr(caller_fd.get(), acl::kAccessXattr), SyscallSucceeds());
      EXPECT_THAT(acl::GetAcl(path, acl::kAccessXattr), SyscallResultIsErrno(ENODATA));
      EXPECT_THAT(acl::FGetAcl(caller_fd.get(), acl::kAccessXattr), SyscallResultIsErrno(ENODATA));
    }
  }));

  EXPECT_TRUE(files::IsFile(upper_ + "/copy_up_file"));
  EXPECT_THAT(acl::GetAcl(upper_ + "/copy_up_file", acl::kAccessXattr),
              SyscallResultIsOk(initial_acl));
  EXPECT_TRUE(files::IsFile(upper_ + "/lower_file"));
  EXPECT_THAT(acl::GetAcl(lower_ + "/lower_file", acl::kAccessXattr),
              SyscallResultIsOk(initial_acl));
  EXPECT_THAT(acl::GetAcl(upper_ + "/lower_file", acl::kAccessXattr),
              SyscallResultIsErrno(ENODATA));
  EXPECT_THAT(acl::GetAcl(upper_ + "/upper_file", acl::kAccessXattr),
              SyscallResultIsErrno(ENODATA));
}

// Verify that `getxattr(2)` and `fgetxattr(2)` on `system.posix_acl_{access,default}` through
// OverlayFS enforce the mounter's `file { getattr }` permission on both lower-only and upper
// backing nodes.
TEST_F(OverlayFsTest, PosixAclGetxattrDeniedIfMounterLacksGetattr) {
  namespace acl = posix_acl_helper;
  const std::vector<acl::AclEntry> file_acl = {
      acl::UserObj(acl::kPermRW), acl::User(2000, acl::kPermRead), acl::GroupObj(acl::kPermNone),
      acl::Mask(acl::kPermRead),  acl::Other(acl::kPermNone),
  };
  constexpr std::string_view kNoGetattrLabel =
      "test_u:object_r:test_overlayfs_mounter_no_getattr_file_t:s0";
  ASSERT_NO_FATAL_FAILURE(
      CreateLabeledFileWithAcl(lower_ + "/lower_file", "lower_data", file_acl, kNoGetattrLabel));
  ASSERT_NO_FATAL_FAILURE(
      CreateLabeledFileWithAcl(upper_ + "/upper_file", "upper_data", file_acl, kNoGetattrLabel));

  // Mount and instantiate/pin both overlay nodes while still permissive so enforcing `getxattr(2)`
  // reaches POSIX ACL lookup instead of failing while resolving `security.selinux` during lookup.
  ASSERT_NO_FATAL_FAILURE(Mount());
  fbl::unique_fd pinned_lower_fd(open((overlay_ + "/lower_file").c_str(), O_RDONLY));
  ASSERT_THAT(pinned_lower_fd.get(), SyscallSucceeds());
  fbl::unique_fd pinned_upper_fd(open((overlay_ + "/upper_file").c_str(), O_RDONLY));
  ASSERT_THAT(pinned_upper_fd.get(), SyscallSucceeds());

  auto enforce = ScopedEnforcement::SetEnforcing();

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
    for (const std::string& path : {overlay_ + "/lower_file", overlay_ + "/upper_file"}) {
      SCOPED_TRACE(path);
      fbl::unique_fd caller_fd(open(path.c_str(), O_RDONLY));
      ASSERT_THAT(caller_fd.get(), SyscallSucceeds());
      EXPECT_THAT(acl::GetAcl(path, acl::kAccessXattr), SyscallResultIsErrno(EACCES));
      EXPECT_THAT(acl::GetAcl(path, acl::kDefaultXattr), SyscallResultIsErrno(EACCES));
      EXPECT_THAT(acl::FGetAcl(caller_fd.get(), acl::kAccessXattr), SyscallResultIsErrno(EACCES));
      EXPECT_THAT(acl::FGetAcl(caller_fd.get(), acl::kDefaultXattr), SyscallResultIsErrno(EACCES));
    }
  }));
  pinned_lower_fd.reset();
  pinned_upper_fd.reset();
  EXPECT_FALSE(files::IsFile(upper_ + "/lower_file"));
}

// Verify that `setxattr(2)`, `fsetxattr(2)`, `removexattr(2)`, and `fremovexattr(2)` on
// `system.posix_acl_access` enforce the mounter's `file { setattr }` permission on lower-only
// nodes (without promoting them to the upper layer) and on upper nodes.
TEST_F(OverlayFsTest, PosixAclSetAndRemoveDeniedIfMounterLacksSetattr) {
  namespace acl = posix_acl_helper;
  const std::vector<acl::AclEntry> initial_acl = {
      acl::UserObj(acl::kPermRW), acl::User(2000, acl::kPermRead), acl::GroupObj(acl::kPermNone),
      acl::Mask(acl::kPermRead),  acl::Other(acl::kPermNone),
  };
  const std::vector<acl::AclEntry> updated_acl = {
      acl::UserObj(acl::kPermRW), acl::User(2000, acl::kPermRW), acl::GroupObj(acl::kPermNone),
      acl::Mask(acl::kPermRW),    acl::Other(acl::kPermNone),
  };
  constexpr std::string_view kNoSetattrLabel =
      "test_u:object_r:test_overlayfs_mounter_no_setattr_file_t:s0";

  ASSERT_NO_FATAL_FAILURE(
      CreateLabeledFileWithAcl(lower_ + "/lower_file", "lower_data", initial_acl, kNoSetattrLabel));
  ASSERT_NO_FATAL_FAILURE(
      CreateLabeledFileWithAcl(upper_ + "/upper_file", "upper_data", initial_acl, kNoSetattrLabel));

  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_NO_FATAL_FAILURE(Mount());

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
    for (const std::string& path : {overlay_ + "/lower_file", overlay_ + "/upper_file"}) {
      SCOPED_TRACE(path);
      fbl::unique_fd caller_fd(open(path.c_str(), O_RDONLY));
      ASSERT_THAT(caller_fd.get(), SyscallSucceeds());
      EXPECT_THAT(acl::SetAcl(path, acl::kAccessXattr, updated_acl), SyscallFailsWithErrno(EACCES));
      EXPECT_THAT(acl::FSetAcl(caller_fd.get(), acl::kAccessXattr, updated_acl),
                  SyscallFailsWithErrno(EACCES));
      EXPECT_THAT(removexattr(path.c_str(), acl::kAccessXattr), SyscallFailsWithErrno(EACCES));
      EXPECT_THAT(fremovexattr(caller_fd.get(), acl::kAccessXattr), SyscallFailsWithErrno(EACCES));
    }
  }));

  EXPECT_FALSE(files::IsFile(upper_ + "/lower_file"));
  EXPECT_THAT(acl::GetAcl(lower_ + "/lower_file", acl::kAccessXattr),
              SyscallResultIsOk(initial_acl));
  EXPECT_THAT(acl::GetAcl(upper_ + "/upper_file", acl::kAccessXattr),
              SyscallResultIsOk(initial_acl));
}

// Verify that `chmod()`, `chown()`, and explicit-timestamp `utimensat()` on a lower file owned by
// another UID enforce the caller's SELinux `file { setattr }` (`EACCES`) before DAC/capability
// checks and without copying the file up.
// Regression test for https://fxbug.dev/592580871.
TEST_F(OverlayFsTest, SetattrChecksCallerSetattrBeforeDacAndCopyUp) {
  ASSERT_TRUE(files::WriteFile(lower_ + "/file", "lower_data"));
  ASSERT_THAT(chmod((lower_ + "/file").c_str(), 0644), SyscallSucceeds());
  ASSERT_THAT(chown((lower_ + "/file").c_str(), 1, 1), SyscallSucceeds());
  ASSERT_THAT(
      SetLabel(lower_ + "/file", "test_u:object_r:test_overlayfs_caller_read_only_file_t:s0"),
      SyscallResultIsOk());

  const struct timespec explicit_times[2] = {
      {.tv_sec = 2000, .tv_nsec = 0},
      {.tv_sec = 2000, .tv_nsec = 0},
  };

  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_NO_FATAL_FAILURE(Mount());

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
    EXPECT_THAT(chmod((overlay_ + "/file").c_str(), 0600), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(chown((overlay_ + "/file").c_str(), 2, 2), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(utimensat(AT_FDCWD, (overlay_ + "/file").c_str(), explicit_times, 0),
                SyscallFailsWithErrno(EACCES));
  }));

  EXPECT_FALSE(files::IsFile(upper_ + "/file"));
}

// Verify that `chmod()`, `chown()`, and explicit-timestamp `utimensat()` check caller DAC
// ownership/capabilities before mounter `file { setattr }`, and check mounter `file { setattr }`
// before copying up a lower file when caller checks succeed.
// Regression test for https://fxbug.dev/592580871.
TEST_F(OverlayFsTest, SetattrChecksCallerDacBeforeMounterSetattrAndCopyUp) {
  ASSERT_TRUE(files::WriteFile(upper_ + "/upper_other_owner", "upper_data"));
  ASSERT_THAT(chmod((upper_ + "/upper_other_owner").c_str(), 0644), SyscallSucceeds());
  ASSERT_THAT(chown((upper_ + "/upper_other_owner").c_str(), 1, 1), SyscallSucceeds());
  ASSERT_THAT(SetLabel(upper_ + "/upper_other_owner",
                       "test_u:object_r:test_overlayfs_mounter_no_setattr_file_t:s0"),
              SyscallResultIsOk());

  ASSERT_TRUE(files::WriteFile(lower_ + "/lower_owned", "lower_data"));
  ASSERT_THAT(chmod((lower_ + "/lower_owned").c_str(), 0644), SyscallSucceeds());
  ASSERT_THAT(SetLabel(lower_ + "/lower_owned",
                       "test_u:object_r:test_overlayfs_mounter_no_setattr_file_t:s0"),
              SyscallResultIsOk());

  ASSERT_TRUE(files::WriteFile(lower_ + "/lower_owned_gid", "lower_data"));
  ASSERT_THAT(chown((lower_ + "/lower_owned_gid").c_str(), 0, 1), SyscallSucceeds());
  ASSERT_THAT(chmod((lower_ + "/lower_owned_gid").c_str(), 0644), SyscallSucceeds());
  ASSERT_THAT(SetLabel(lower_ + "/lower_owned_gid",
                       "test_u:object_r:test_overlayfs_mounter_no_setattr_file_t:s0"),
              SyscallResultIsOk());

  const struct timespec explicit_times[2] = {
      {.tv_sec = 2000, .tv_nsec = 0},
      {.tv_sec = 2000, .tv_nsec = 0},
  };

  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_NO_FATAL_FAILURE(Mount());

  EXPECT_TRUE(RunSubprocessAs("test_u:test_r:test_overlayfs_caller_t:s0", [&] {
    // Caller has `file { setattr }` on `upper_other_owner` but is not the owner and lacks
    // `CAP_FOWNER`/`CAP_CHOWN`: caller DAC fails with `EPERM` before mounter `file { setattr }`.
    EXPECT_THAT(chmod((overlay_ + "/upper_other_owner").c_str(), 0600),
                SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(chown((overlay_ + "/upper_other_owner").c_str(), 2, 2),
                SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(utimensat(AT_FDCWD, (overlay_ + "/upper_other_owner").c_str(), explicit_times, 0),
                SyscallFailsWithErrno(EPERM));

    // Caller (uid 0, gid 0) owns `lower_owned` (uid 0, gid 0) and `lower_owned_gid` (uid 0, gid 1)
    // and has `file { setattr }`, while mounter lacks `file { setattr }`: mounter
    // `file { setattr }` fails with `EACCES` before copy-up.
    EXPECT_THAT(chmod((overlay_ + "/lower_owned").c_str(), 0600), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(chown((overlay_ + "/lower_owned_gid").c_str(), -1, 0),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(utimensat(AT_FDCWD, (overlay_ + "/lower_owned").c_str(), explicit_times, 0),
                SyscallFailsWithErrno(EACCES));
  }));

  EXPECT_FALSE(files::IsFile(upper_ + "/lower_owned"));
  EXPECT_FALSE(files::IsFile(upper_ + "/lower_owned_gid"));
}

}  // namespace
