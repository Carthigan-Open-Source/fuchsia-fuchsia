// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <endian.h>
#include <fcntl.h>
#include <sys/fsuid.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <sys/xattr.h>
#include <unistd.h>

#include <cstdint>
#include <cstring>
#include <functional>
#include <string>
#include <string_view>
#include <tuple>
#include <utility>
#include <vector>

#include <fbl/unique_fd.h>
#include <gmock/gmock.h>
#include <gtest/gtest.h>
#include <linux/capability.h>
#include <linux/limits.h>

#include "src/starnix/tests/syscalls/cpp/capabilities_helper.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace {

constexpr char kAttrName[] = "user.test";

bool IsSelinuxEnabled() {
  if (access("/sys/fs/selinux/enforce", F_OK) == 0) {
    return true;
  }
  test_helper::ScopedTempDir selinuxfs_dir;
  return test_helper::ScopedMount::Mount("none", selinuxfs_dir.path(), "selinuxfs", 0, nullptr)
      .is_ok();
}

class XattrTest : public ::testing::Test {
 protected:
  void SetUp() override {
    if (!test_helper::HasSysAdmin()) {
      GTEST_SKIP() << "Requires CAP_SYS_ADMIN to mount tmpfs.";
    }

    auto mount_result =
        test_helper::ScopedMount::Mount("none", temp_dir_.path(), "tmpfs", 0, nullptr);
    ASSERT_THAT(mount_result, SyscallResultIsOk()) << "Failed to mount tmpfs";
    mount_ = std::move(mount_result.value());

    test_file_path_ = temp_dir_.path() + "/xattr_test_file";
    fd_ = fbl::unique_fd(open(test_file_path_.c_str(), O_CREAT | O_RDWR, 0644));
    ASSERT_TRUE(fd_.is_valid()) << strerror(errno);
  }

  void TearDown() override {
    fd_.reset();
    if (!test_file_path_.empty()) {
      unlink(test_file_path_.c_str());
    }
    mount_ = test_helper::ScopedMount();
  }

  int fd() const { return fd_.get(); }
  const std::string& dir() const { return temp_dir_.path(); }
  const std::string& path() const { return test_file_path_; }

 private:
  test_helper::ScopedTempDir temp_dir_;
  test_helper::ScopedMount mount_;
  std::string test_file_path_;
  fbl::unique_fd fd_;
};

TEST_F(XattrTest, SetxattrValueLengthLimits) {
  // Value of size XATTR_SIZE_MAX (64 KiB = 65536 bytes):
  // Maximum allowed extended attribute value size.
  std::string val_64k(XATTR_SIZE_MAX, 'a');
  EXPECT_THAT(setxattr(path().c_str(), kAttrName, val_64k.data(), val_64k.size(), 0),
              SyscallSucceeds());

  std::vector<char> buf(XATTR_SIZE_MAX + 1);
  EXPECT_THAT(getxattr(path().c_str(), kAttrName, buf.data(), buf.size()),
              SyscallSucceedsWithValue(static_cast<ssize_t>(val_64k.size())));
  EXPECT_EQ(std::string(buf.data(), val_64k.size()), val_64k);

  // Value of size XATTR_SIZE_MAX + 1 (65537 bytes):
  // Exceeds XATTR_SIZE_MAX, so setxattr must fail with E2BIG.
  std::string val_too_big(XATTR_SIZE_MAX + 1, 'b');
  EXPECT_THAT(setxattr(path().c_str(), kAttrName, val_too_big.data(), val_too_big.size(), 0),
              SyscallFailsWithErrno(E2BIG));
}

TEST_F(XattrTest, FsetxattrValueLengthLimits) {
  // Value of size XATTR_SIZE_MAX (64 KiB) via fsetxattr.
  std::string val_64k(XATTR_SIZE_MAX, 'a');
  EXPECT_THAT(fsetxattr(fd(), kAttrName, val_64k.data(), val_64k.size(), 0), SyscallSucceeds());

  std::vector<char> buf(XATTR_SIZE_MAX + 1);
  EXPECT_THAT(fgetxattr(fd(), kAttrName, buf.data(), buf.size()),
              SyscallSucceedsWithValue(static_cast<ssize_t>(val_64k.size())));
  EXPECT_EQ(std::string(buf.data(), val_64k.size()), val_64k);

  // Value of size XATTR_SIZE_MAX + 1 via fsetxattr fails with E2BIG.
  std::string val_too_big(XATTR_SIZE_MAX + 1, 'b');
  EXPECT_THAT(fsetxattr(fd(), kAttrName, val_too_big.data(), val_too_big.size(), 0),
              SyscallFailsWithErrno(E2BIG));
}

TEST_F(XattrTest, LsetxattrValueLengthLimits) {
  // Value of size XATTR_SIZE_MAX (64 KiB) via lsetxattr.
  std::string val_64k(XATTR_SIZE_MAX, 'a');
  EXPECT_THAT(lsetxattr(path().c_str(), kAttrName, val_64k.data(), val_64k.size(), 0),
              SyscallSucceeds());

  std::vector<char> buf(XATTR_SIZE_MAX + 1);
  EXPECT_THAT(lgetxattr(path().c_str(), kAttrName, buf.data(), buf.size()),
              SyscallSucceedsWithValue(static_cast<ssize_t>(val_64k.size())));
  EXPECT_EQ(std::string(buf.data(), val_64k.size()), val_64k);

  // Value of size XATTR_SIZE_MAX + 1 via lsetxattr fails with E2BIG.
  std::string val_too_big(XATTR_SIZE_MAX + 1, 'b');
  EXPECT_THAT(lsetxattr(path().c_str(), kAttrName, val_too_big.data(), val_too_big.size(), 0),
              SyscallFailsWithErrno(E2BIG));
}

TEST_F(XattrTest, SetxattrNameLengthLimits) {
  // Name of length XATTR_NAME_MAX (255 bytes): "user." + 250 characters.
  std::string name_255 = "user." + std::string(XATTR_NAME_MAX - 5, 'c');
  ASSERT_EQ(name_255.size(), static_cast<size_t>(XATTR_NAME_MAX));
  EXPECT_THAT(setxattr(path().c_str(), name_255.c_str(), "val", 3, 0), SyscallSucceeds());

  // Name of length XATTR_NAME_MAX + 1 (256 bytes): "user." + 251 characters -> ERANGE.
  std::string name_256 = "user." + std::string(XATTR_NAME_MAX - 4, 'd');
  ASSERT_EQ(name_256.size(), static_cast<size_t>(XATTR_NAME_MAX + 1));
  EXPECT_THAT(setxattr(path().c_str(), name_256.c_str(), "val", 3, 0),
              SyscallFailsWithErrno(ERANGE));
}

TEST_F(XattrTest, SecuritySelinuxRequiresCapSysAdminWhenSelinuxDisabled) {
  if (IsSelinuxEnabled()) {
    GTEST_SKIP() << "Requires SELinux to be disabled in the kernel.";
  }

  constexpr char kSelinuxAttr[] = "security.selinux";
  constexpr char kVal[] = "u:object_r:unlabeled:s0";
  const bool can_test_cap_fowner =
      test_helper::IsStarnix() || test_helper::HasCapabilityEffective(CAP_FOWNER);

  // Without CAP_SYS_ADMIN, setting security.selinux must fail with EPERM even for the file owner
  // holding CAP_FOWNER.
  test_helper::ForkHelper helper;
  if (can_test_cap_fowner) {
    helper.RunInForkedProcess([this, kSelinuxAttr, kVal] {
      test_helper::UnsetCapabilityEffective(CAP_SYS_ADMIN);
      ASSERT_TRUE(test_helper::HasCapabilityEffective(CAP_FOWNER));
      EXPECT_THAT(setxattr(path().c_str(), kSelinuxAttr, kVal, sizeof(kVal), 0),
                  SyscallFailsWithErrno(EPERM));
      EXPECT_THAT(fsetxattr(fd(), kSelinuxAttr, kVal, sizeof(kVal), 0),
                  SyscallFailsWithErrno(EPERM));
      EXPECT_THAT(lsetxattr(path().c_str(), kSelinuxAttr, kVal, sizeof(kVal), 0),
                  SyscallFailsWithErrno(EPERM));
    });
    EXPECT_TRUE(helper.WaitForChildren());
  }

  // With CAP_SYS_ADMIN, setting security.selinux succeeds.
  ASSERT_THAT(setxattr(path().c_str(), kSelinuxAttr, kVal, sizeof(kVal), 0), SyscallSucceeds());

  // Reading security.selinux succeeds for an unprivileged non-owner without CAP_FOWNER or
  // CAP_SYS_ADMIN.
  helper.RunInForkedProcess([this, kSelinuxAttr, kVal] {
    ASSERT_THAT(chdir(dir().c_str()), SyscallSucceeds());
    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(1, 1, /*keep_caps=*/false));
    ASSERT_FALSE(test_helper::HasCapabilityEffective(CAP_FOWNER));
    ASSERT_FALSE(test_helper::HasCapabilityEffective(CAP_SYS_ADMIN));
    char buf[64]{};
    EXPECT_THAT(getxattr("xattr_test_file", kSelinuxAttr, buf, sizeof(buf)),
                SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(kVal))));
    EXPECT_EQ(std::string_view(kVal), buf);
  });
  EXPECT_TRUE(helper.WaitForChildren());

  // Without CAP_SYS_ADMIN, removing security.selinux must fail with EPERM even for the file owner
  // holding CAP_FOWNER.
  if (can_test_cap_fowner) {
    helper.RunInForkedProcess([this, kSelinuxAttr] {
      test_helper::UnsetCapabilityEffective(CAP_SYS_ADMIN);
      ASSERT_TRUE(test_helper::HasCapabilityEffective(CAP_FOWNER));
      EXPECT_THAT(removexattr(path().c_str(), kSelinuxAttr), SyscallFailsWithErrno(EPERM));
    });
    EXPECT_TRUE(helper.WaitForChildren());
  }

  // With CAP_SYS_ADMIN, removing security.selinux succeeds.
  EXPECT_THAT(removexattr(path().c_str(), kSelinuxAttr), SyscallSucceeds());
}

void ExpectSetAndRemoveFailWithErrno(int fd, const std::string& path, const char* name,
                                     int expected_errno) {
  SCOPED_TRACE(path);
  SCOPED_TRACE(name);
  EXPECT_THAT(setxattr(path.c_str(), name, "v", 1, 0), SyscallFailsWithErrno(expected_errno));
  EXPECT_THAT(fsetxattr(fd, name, "v", 1, 0), SyscallFailsWithErrno(expected_errno));
  EXPECT_THAT(lsetxattr(path.c_str(), name, "v", 1, 0), SyscallFailsWithErrno(expected_errno));

  EXPECT_THAT(removexattr(path.c_str(), name), SyscallFailsWithErrno(expected_errno));
  EXPECT_THAT(fremovexattr(fd, name), SyscallFailsWithErrno(expected_errno));
  EXPECT_THAT(lremovexattr(path.c_str(), name), SyscallFailsWithErrno(expected_errno));
}

TEST_F(XattrTest, NonSelinuxPrivilegedXattrsDoNotAcceptCapFowner) {
  const bool can_test_cap_fowner =
      test_helper::IsStarnix() || test_helper::HasCapabilityEffective(CAP_FOWNER);
  const bool can_test_cap_setfcap =
      test_helper::IsStarnix() || test_helper::HasCapabilityEffective(CAP_SETFCAP);
  if (!can_test_cap_fowner) {
    GTEST_SKIP() << "Requires CAP_FOWNER.";
  }

  constexpr char kSecurityAttr[] = "security.test";
  constexpr char kTrustedAttr[] = "trusted.test";
  constexpr char kCapabilityAttr[] = "security.capability";
  constexpr char kVal[] = "value";

  ASSERT_THAT(setxattr(path().c_str(), kSecurityAttr, kVal, sizeof(kVal), 0), SyscallSucceeds());
  ASSERT_THAT(setxattr(path().c_str(), kTrustedAttr, kVal, sizeof(kVal), 0), SyscallSucceeds());

  test_helper::ForkHelper helper;
  // File owner with CAP_FOWNER (but without CAP_SYS_ADMIN) cannot modify security.* or access
  // trusted.*.
  helper.RunInForkedProcess([this, kSecurityAttr, kTrustedAttr, kVal] {
    test_helper::UnsetCapabilityEffective(CAP_SYS_ADMIN);
    ASSERT_TRUE(test_helper::HasCapabilityEffective(CAP_FOWNER));
    EXPECT_THAT(setxattr(path().c_str(), kSecurityAttr, kVal, sizeof(kVal), 0),
                SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(removexattr(path().c_str(), kSecurityAttr), SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(setxattr(path().c_str(), kTrustedAttr, kVal, sizeof(kVal), 0),
                SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(removexattr(path().c_str(), kTrustedAttr), SyscallFailsWithErrno(EPERM));
    char buf[64]{};
    EXPECT_THAT(getxattr(path().c_str(), kTrustedAttr, buf, sizeof(buf)),
                SyscallFailsWithErrno(ENODATA));
  });
  if (can_test_cap_setfcap) {
    ASSERT_THAT(test_helper::SetFileCapabilitiesV2(path(), 1ULL << CAP_NET_RAW), SyscallSucceeds());
    // File owner with CAP_FOWNER (but without CAP_SETFCAP) cannot modify or remove
    // security.capability.
    helper.RunInForkedProcess([this, kCapabilityAttr] {
      test_helper::UnsetCapabilityEffective(CAP_SETFCAP);
      ASSERT_TRUE(test_helper::HasCapabilityEffective(CAP_FOWNER));
      EXPECT_THAT(test_helper::SetFileCapabilitiesV2(path(), 1ULL << CAP_NET_RAW),
                  SyscallFailsWithErrno(EPERM));
      EXPECT_THAT(removexattr(path().c_str(), kCapabilityAttr), SyscallFailsWithErrno(EPERM));
    });
  }
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(XattrTest, UserXattrOnStickyDirRequiresOwnerOrCapFowner) {
  constexpr char kVal[] = "sticky_val";
  const std::string sticky_dir = dir() + "/sticky_dir";
  const std::string user_sticky_dir = dir() + "/user_sticky_dir";
  const std::string non_writable_sticky_dir = dir() + "/non_writable_sticky_dir";

  ASSERT_THAT(mkdir(sticky_dir.c_str(), 0777), SyscallSucceeds());
  ASSERT_THAT(chmod(sticky_dir.c_str(), 01777), SyscallSucceeds());
  ASSERT_THAT(setxattr(sticky_dir.c_str(), kAttrName, kVal, sizeof(kVal), 0), SyscallSucceeds());

  ASSERT_THAT(mkdir(user_sticky_dir.c_str(), 0777), SyscallSucceeds());
  ASSERT_THAT(chown(user_sticky_dir.c_str(), 1, 1), SyscallSucceeds());
  ASSERT_THAT(chmod(user_sticky_dir.c_str(), 01777), SyscallSucceeds());

  ASSERT_THAT(mkdir(non_writable_sticky_dir.c_str(), 0777), SyscallSucceeds());
  ASSERT_THAT(chmod(non_writable_sticky_dir.c_str(), 01755), SyscallSucceeds());
  ASSERT_THAT(setxattr(non_writable_sticky_dir.c_str(), kAttrName, kVal, sizeof(kVal), 0),
              SyscallSucceeds());

  // Control: sticky bit on a regular file does not restrict user.* xattr writes.
  ASSERT_THAT(fchmod(fd(), 01666), SyscallSucceeds());

  test_helper::ForkHelper helper;
  // Non-owner without CAP_FOWNER can read, but cannot set or remove user.* on a sticky directory;
  // setting/removing user.* on a sticky regular file still succeeds.
  helper.RunInForkedProcess([this, kVal] {
    ASSERT_THAT(chdir(dir().c_str()), SyscallSucceeds());
    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(1, 1, /*keep_caps=*/false));
    ASSERT_FALSE(test_helper::HasCapabilityEffective(CAP_FOWNER));

    char buf[64]{};
    EXPECT_THAT(getxattr("sticky_dir", kAttrName, buf, sizeof(buf)),
                SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(kVal))));
    EXPECT_EQ(std::string_view(kVal), buf);
    EXPECT_THAT(setxattr("sticky_dir", kAttrName, kVal, sizeof(kVal), 0),
                SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(removexattr("sticky_dir", kAttrName), SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(setxattr("non_writable_sticky_dir", kAttrName, kVal, sizeof(kVal), 0),
                SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(removexattr("non_writable_sticky_dir", kAttrName), SyscallFailsWithErrno(EPERM));

    EXPECT_THAT(setxattr("xattr_test_file", kAttrName, kVal, sizeof(kVal), 0), SyscallSucceeds());
    EXPECT_THAT(removexattr("xattr_test_file", kAttrName), SyscallSucceeds());
  });
  EXPECT_TRUE(helper.WaitForChildren());

  // Ownership check uses `fsuid` rather than real `uid`.
  helper.RunInForkedProcess([this, kVal] {
    ASSERT_THAT(chdir(dir().c_str()), SyscallSucceeds());
    ASSERT_EQ(setfsuid(1), 0);
    ASSERT_EQ(setfsuid(-1), 1);
    ASSERT_FALSE(test_helper::HasCapabilityEffective(CAP_FOWNER));

    EXPECT_THAT(setxattr("sticky_dir", kAttrName, kVal, sizeof(kVal), 0),
                SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(removexattr("sticky_dir", kAttrName), SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(setxattr("user_sticky_dir", kAttrName, kVal, sizeof(kVal), 0), SyscallSucceeds());
    EXPECT_THAT(removexattr("user_sticky_dir", kAttrName), SyscallSucceeds());
  });
  EXPECT_TRUE(helper.WaitForChildren());

  // Non-owner with CAP_DAC_OVERRIDE (without CAP_FOWNER) still cannot bypass the sticky check.
  helper.RunInForkedProcess([this, kVal] {
    ASSERT_THAT(chdir(dir().c_str()), SyscallSucceeds());
    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(1, 1, /*keep_caps=*/true));
    test_helper::SetCapabilityEffective(CAP_DAC_OVERRIDE);
    ASSERT_FALSE(test_helper::HasCapabilityEffective(CAP_FOWNER));

    EXPECT_THAT(setxattr("sticky_dir", kAttrName, kVal, sizeof(kVal), 0),
                SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(removexattr("sticky_dir", kAttrName), SyscallFailsWithErrno(EPERM));
  });
  EXPECT_TRUE(helper.WaitForChildren());

  // Non-owner with only CAP_FOWNER (without CAP_DAC_OVERRIDE) can set and remove user.* on a
  // world-writable sticky directory, but cannot bypass missing write DAC permission on 01755.
  helper.RunInForkedProcess([this, kVal] {
    ASSERT_THAT(chdir(dir().c_str()), SyscallSucceeds());
    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(1, 1, /*keep_caps=*/true));
    test_helper::SetCapabilityEffective(CAP_FOWNER);
    ASSERT_FALSE(test_helper::HasCapabilityEffective(CAP_DAC_OVERRIDE));

    EXPECT_THAT(setxattr("sticky_dir", kAttrName, kVal, sizeof(kVal), 0), SyscallSucceeds());
    EXPECT_THAT(removexattr("sticky_dir", kAttrName), SyscallSucceeds());
    EXPECT_THAT(setxattr("non_writable_sticky_dir", kAttrName, kVal, sizeof(kVal), 0),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(removexattr("non_writable_sticky_dir", kAttrName), SyscallFailsWithErrno(EACCES));
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

void ExpectAllXattrOpsFailWithErrno(int fd, const std::string& path, const char* name,
                                    int expected_errno) {
  SCOPED_TRACE(name);
  char buf[16];
  EXPECT_THAT(getxattr(path.c_str(), name, buf, sizeof(buf)),
              SyscallFailsWithErrno(expected_errno));
  EXPECT_THAT(fgetxattr(fd, name, buf, sizeof(buf)), SyscallFailsWithErrno(expected_errno));
  EXPECT_THAT(lgetxattr(path.c_str(), name, buf, sizeof(buf)),
              SyscallFailsWithErrno(expected_errno));

  ExpectSetAndRemoveFailWithErrno(fd, path, name, expected_errno);
}

void DropXattrAccessCapabilities() {
  for (int cap : {CAP_DAC_OVERRIDE, CAP_DAC_READ_SEARCH, CAP_SYS_ADMIN}) {
    if (test_helper::HasCapabilityEffective(cap)) {
      test_helper::UnsetCapabilityEffective(cap);
    }
  }
}

TEST_F(XattrTest, EmptyNameReturnsErangeBeforeAccess) {
  ASSERT_THAT(fchmod(fd(), 0000), SyscallSucceeds());
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    DropXattrAccessCapabilities();
    ExpectAllXattrOpsFailWithErrno(fd(), path(), "", ERANGE);
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

struct XattrInvalidNameParam {
  const char* test_name;
  const char* name;
  int permitted_errno;
};

class XattrInvalidNameAccessTest : public XattrTest,
                                   public testing::WithParamInterface<XattrInvalidNameParam> {};

TEST_P(XattrInvalidNameAccessTest, ChecksPermissionsBeforePrefix) {
  const auto& param = GetParam();

  ASSERT_THAT(fchmod(fd(), 0000), SyscallSucceeds());
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    DropXattrAccessCapabilities();
    ExpectAllXattrOpsFailWithErrno(fd(), path(), param.name, EACCES);
  });
  ASSERT_TRUE(helper.WaitForChildren());

  ASSERT_THAT(fchmod(fd(), 0600), SyscallSucceeds());
  helper.RunInForkedProcess([&] {
    DropXattrAccessCapabilities();
    ExpectAllXattrOpsFailWithErrno(fd(), path(), param.name, param.permitted_errno);
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

INSTANTIATE_TEST_SUITE_P(
    XattrInvalidNames, XattrInvalidNameAccessTest,
    testing::Values(XattrInvalidNameParam{"UnknownPrefix", "unknown.attr", ENOTSUP},
                    XattrInvalidNameParam{"EmptySuffixUnknownPrefix", "foo.", ENOTSUP},
                    XattrInvalidNameParam{"NoDotPrefix", "noprefix", ENOTSUP},
                    XattrInvalidNameParam{"EmptySuffixUserPrefix", "user.", EINVAL}),
    [](const testing::TestParamInfo<XattrInvalidNameParam>& info) { return info.param.test_name; });

vfs_cap_data MakeV2FileCap(uint64_t permitted) {
  vfs_cap_data data{};
  data.magic_etc = htole32(static_cast<uint32_t>(VFS_CAP_REVISION_2) |
                           static_cast<uint32_t>(VFS_CAP_FLAGS_EFFECTIVE));
  data.data[0].permitted = htole32(static_cast<uint32_t>(permitted & 0xffffffffu));
  data.data[1].permitted = htole32(static_cast<uint32_t>(permitted >> 32u));
  return data;
}

void ExpectGetxattrEquals(const std::string& path, const char* name, const void* expected,
                          size_t expected_size) {
  SCOPED_TRACE(name);
  std::vector<char> buf(expected_size + 16);
  ASSERT_THAT(getxattr(path.c_str(), name, buf.data(), buf.size()),
              SyscallSucceedsWithValue(static_cast<ssize_t>(expected_size)));
  EXPECT_EQ(std::memcmp(buf.data(), expected, expected_size), 0);
}

void ExpectSetAndRemoveFailWithErofs(int fd, const std::string& path, const char* name,
                                     const void* value, size_t size) {
  SCOPED_TRACE(path);
  SCOPED_TRACE(name);
  EXPECT_THAT(setxattr(path.c_str(), name, value, size, 0), SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(setxattr(path.c_str(), name, value, size, XATTR_CREATE),
              SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(setxattr(path.c_str(), name, value, size, XATTR_REPLACE),
              SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(fsetxattr(fd, name, value, size, 0), SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(lsetxattr(path.c_str(), name, value, size, 0), SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(removexattr(path.c_str(), name), SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(fremovexattr(fd, name), SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(lremovexattr(path.c_str(), name), SyscallFailsWithErrno(EROFS));
}

TEST_F(XattrTest, SpecialFileXattrAccessAndErrorOrdering) {
  std::vector<std::pair<std::string, fbl::unique_fd>> special_files;

  std::string fifo_path = dir() + "/fifo";
  ASSERT_THAT(mkfifo(fifo_path.c_str(), 0644), SyscallSucceeds());
  fbl::unique_fd fifo_fd(open(fifo_path.c_str(), O_RDONLY | O_NONBLOCK));
  ASSERT_TRUE(fifo_fd.is_valid()) << strerror(errno);
  special_files.emplace_back(fifo_path, std::move(fifo_fd));

  std::string chr_path = dir() + "/chr";
  if (mknod(chr_path.c_str(), S_IFCHR | 0644, makedev(1, 3)) == 0) {
    fbl::unique_fd chr_fd(open(chr_path.c_str(), O_RDONLY));
    ASSERT_TRUE(chr_fd.is_valid()) << strerror(errno);
    special_files.emplace_back(chr_path, std::move(chr_fd));
  } else {
    ASSERT_FALSE(test_helper::IsStarnix())
        << "mknod(S_IFCHR) unexpectedly failed on Starnix: " << strerror(errno);
    ASSERT_EQ(errno, EPERM) << strerror(errno);
  }

  for (const auto& [special_path, special_fd] : special_files) {
    SCOPED_TRACE(special_path);

    // Empty name returns ERANGE before special-file user.* EPERM checks.
    ExpectSetAndRemoveFailWithErrno(special_fd.get(), special_path, "", ERANGE);

    // user.* is rejected with EPERM on special files per xattr(7).
    ExpectSetAndRemoveFailWithErrno(special_fd.get(), special_path, kAttrName, EPERM);

    // Non-user.* namespaces remain writable and removable on writable special files.
    for (const char* name : {"security.custom", "trusted.test"}) {
      SCOPED_TRACE(name);
      char buf[16];
      EXPECT_THAT(removexattr(special_path.c_str(), name), SyscallFailsWithErrno(ENODATA));
      EXPECT_THAT(fremovexattr(special_fd.get(), name), SyscallFailsWithErrno(ENODATA));
      EXPECT_THAT(lremovexattr(special_path.c_str(), name), SyscallFailsWithErrno(ENODATA));

      ASSERT_THAT(setxattr(special_path.c_str(), name, "v1", 2, 0), SyscallSucceeds());
      EXPECT_THAT(removexattr(special_path.c_str(), name), SyscallSucceeds());
      EXPECT_THAT(getxattr(special_path.c_str(), name, buf, sizeof(buf)),
                  SyscallFailsWithErrno(ENODATA));

      ASSERT_THAT(fsetxattr(special_fd.get(), name, "v2", 2, 0), SyscallSucceeds());
      EXPECT_THAT(fremovexattr(special_fd.get(), name), SyscallSucceeds());
      EXPECT_THAT(fgetxattr(special_fd.get(), name, buf, sizeof(buf)),
                  SyscallFailsWithErrno(ENODATA));

      ASSERT_THAT(lsetxattr(special_path.c_str(), name, "v3", 2, 0), SyscallSucceeds());
      EXPECT_THAT(lremovexattr(special_path.c_str(), name), SyscallSucceeds());
      EXPECT_THAT(lgetxattr(special_path.c_str(), name, buf, sizeof(buf)),
                  SyscallFailsWithErrno(ENODATA));

      EXPECT_THAT(removexattr(special_path.c_str(), name), SyscallFailsWithErrno(ENODATA));
    }
  }
}

enum class ReadOnlyMountKind : uint8_t {
  kRemountedTmpfs,
  kReadOnlyBindMount,
  kReadOnlyOverlayFs,
};

const char* ReadOnlyMountKindName(const testing::TestParamInfo<ReadOnlyMountKind>& info) {
  switch (info.param) {
    case ReadOnlyMountKind::kRemountedTmpfs:
      return "RemountedTmpfs";
    case ReadOnlyMountKind::kReadOnlyBindMount:
      return "ReadOnlyBindMount";
    case ReadOnlyMountKind::kReadOnlyOverlayFs:
      return "ReadOnlyOverlayFs";
  }
}

class XattrReadOnlyMountTest : public ::testing::TestWithParam<ReadOnlyMountKind> {
 protected:
  static constexpr uid_t kOwnerUid = 12345;
  static constexpr gid_t kOwnerGid = 12345;
  static constexpr char kUserAttr[] = "user.test";
  static constexpr char kTrustedAttr[] = "trusted.test";
  static constexpr char kSystemAttr[] = "system.test";
  static constexpr char kCapAttr[] = "security.capability";
  static constexpr char kSelinuxAttr[] = "security.selinux";
  static constexpr char kSecurityCustomAttr[] = "security.custom";
  static constexpr char kUserOrigVal[] = "user_orig";
  static constexpr char kTrustedOrigVal[] = "trusted_orig";
  static constexpr char kSecurityOrigVal[] = "security_orig";
  static constexpr char kSelinuxOrigVal[] = "u:object_r:unlabeled:s0";
  static constexpr char kSelinuxNewVal[] = "u:object_r:new_label:s0";

  void SetUp() override {
    if (!test_helper::HasSysAdmin()) {
      GTEST_SKIP() << "Requires CAP_SYS_ADMIN to mount filesystems.";
    }

    ASSERT_THAT(chmod(temp_dir_.path().c_str(), 0755), SyscallSucceeds());

    std::string base_dir = temp_dir_.path() + "/base";
    ASSERT_THAT(mkdir(base_dir.c_str(), 0755), SyscallSucceeds());
    auto base_mount = test_helper::ScopedMount::Mount("none", base_dir, "tmpfs", 0, nullptr);
    ASSERT_THAT(base_mount, SyscallResultIsOk()) << "Failed to mount tmpfs";
    base_mount_ = std::move(base_mount.value());
    ASSERT_THAT(chmod(base_dir.c_str(), 0755), SyscallSucceeds());

    std::string backing_dir = base_dir;
    if (GetParam() == ReadOnlyMountKind::kReadOnlyOverlayFs) {
      backing_dir = base_dir + "/lower";
      upper_dir_ = base_dir + "/upper";
      std::string work_dir = base_dir + "/work";
      ro_dir_ = base_dir + "/merged";
      ASSERT_THAT(mkdir(backing_dir.c_str(), 0755), SyscallSucceeds());
      ASSERT_THAT(mkdir(upper_dir_.c_str(), 0755), SyscallSucceeds());
      ASSERT_THAT(mkdir(work_dir.c_str(), 0755), SyscallSucceeds());
      ASSERT_THAT(mkdir(ro_dir_.c_str(), 0755), SyscallSucceeds());
    }

    std::string backing_file = backing_dir + "/file";
    std::string backing_owned_file = backing_dir + "/owned_file";
    std::string backing_fifo = backing_dir + "/fifo";
    std::string backing_chr = backing_dir + "/chr";
    std::string backing_symlink = backing_dir + "/symlink";

    {
      fbl::unique_fd f(open(backing_file.c_str(), O_CREAT | O_RDWR, 0644));
      ASSERT_TRUE(f.is_valid()) << strerror(errno);
      fbl::unique_fd owned_f(open(backing_owned_file.c_str(), O_CREAT | O_RDWR, 0644));
      ASSERT_TRUE(owned_f.is_valid()) << strerror(errno);
    }
    ASSERT_THAT(chown(backing_owned_file.c_str(), kOwnerUid, kOwnerGid), SyscallSucceeds());
    ASSERT_THAT(chmod(backing_owned_file.c_str(), 0644), SyscallSucceeds());
    ASSERT_THAT(mkfifo(backing_fifo.c_str(), 0644), SyscallSucceeds());
    if (mknod(backing_chr.c_str(), S_IFCHR | 0644, makedev(1, 3)) == 0) {
      has_chr_ = true;
    } else {
      ASSERT_FALSE(test_helper::IsStarnix())
          << "mknod(S_IFCHR) unexpectedly failed on Starnix: " << strerror(errno);
      ASSERT_EQ(errno, EPERM) << strerror(errno);
    }
    ASSERT_THAT(symlink("file", backing_symlink.c_str()), SyscallSucceeds());

    initial_cap_ = MakeV2FileCap(1ULL << CAP_NET_BIND_SERVICE);
    has_initial_cap_ = test_helper::HasCapabilityEffective(CAP_SETFCAP);
    has_initial_selinux_ = !IsSelinuxEnabled();

    for (const std::string& p : {backing_file, backing_owned_file}) {
      ASSERT_THAT(setxattr(p.c_str(), kUserAttr, kUserOrigVal, std::strlen(kUserOrigVal), 0),
                  SyscallSucceeds());
      ASSERT_THAT(
          setxattr(p.c_str(), kTrustedAttr, kTrustedOrigVal, std::strlen(kTrustedOrigVal), 0),
          SyscallSucceeds());
      ASSERT_THAT(setxattr(p.c_str(), kSecurityCustomAttr, kSecurityOrigVal,
                           std::strlen(kSecurityOrigVal), 0),
                  SyscallSucceeds());
      if (has_initial_cap_) {
        ASSERT_THAT(setxattr(p.c_str(), kCapAttr, &initial_cap_, sizeof(initial_cap_), 0),
                    SyscallSucceeds());
      }
      if (has_initial_selinux_) {
        ASSERT_THAT(setxattr(p.c_str(), kSelinuxAttr, kSelinuxOrigVal, sizeof(kSelinuxOrigVal), 0),
                    SyscallSucceeds());
      }
    }

    switch (GetParam()) {
      case ReadOnlyMountKind::kRemountedTmpfs: {
        ASSERT_THAT(mount(nullptr, base_dir.c_str(), nullptr, MS_REMOUNT | MS_RDONLY, nullptr),
                    SyscallSucceeds());
        ro_dir_ = base_dir;
        break;
      }
      case ReadOnlyMountKind::kReadOnlyBindMount: {
        ro_dir_ = temp_dir_.path() + "/ro_bind";
        ASSERT_THAT(mkdir(ro_dir_.c_str(), 0755), SyscallSucceeds());
        auto bind_mount = test_helper::ScopedMount::Mount(base_dir, ro_dir_, "", MS_BIND, nullptr);
        ASSERT_THAT(bind_mount, SyscallResultIsOk()) << "Failed to bind-mount tmpfs";
        ro_mount_ = std::move(bind_mount.value());
        ASSERT_THAT(
            mount(nullptr, ro_dir_.c_str(), nullptr, MS_REMOUNT | MS_BIND | MS_RDONLY, nullptr),
            SyscallSucceeds());
        break;
      }
      case ReadOnlyMountKind::kReadOnlyOverlayFs: {
        std::string options = "lowerdir=" + backing_dir + ",upperdir=" + upper_dir_ +
                              ",workdir=" + base_dir + "/work";
        auto overlay_mount = test_helper::ScopedMount::Mount("overlay", ro_dir_, "overlay",
                                                             MS_RDONLY, options.c_str());
        ASSERT_THAT(overlay_mount, SyscallResultIsOk()) << "Failed to mount read-only overlayfs";
        ro_mount_ = std::move(overlay_mount.value());
        break;
      }
    }

    ro_file_path_ = ro_dir_ + "/file";
    ro_owned_file_path_ = ro_dir_ + "/owned_file";
    ro_fifo_path_ = ro_dir_ + "/fifo";
    ro_chr_path_ = ro_dir_ + "/chr";
    ro_symlink_path_ = ro_dir_ + "/symlink";

    ro_fd_ = fbl::unique_fd(open(ro_file_path_.c_str(), O_RDONLY));
    ASSERT_TRUE(ro_fd_.is_valid()) << strerror(errno);
    ro_owned_fd_ = fbl::unique_fd(open(ro_owned_file_path_.c_str(), O_RDONLY));
    ASSERT_TRUE(ro_owned_fd_.is_valid()) << strerror(errno);
    ro_fifo_fd_ = fbl::unique_fd(open(ro_fifo_path_.c_str(), O_RDONLY | O_NONBLOCK));
    ASSERT_TRUE(ro_fifo_fd_.is_valid()) << strerror(errno);
    if (has_chr_) {
      ro_chr_fd_ = fbl::unique_fd(open(ro_chr_path_.c_str(), O_RDONLY));
      ASSERT_TRUE(ro_chr_fd_.is_valid()) << strerror(errno);
    }
  }

  void VerifyInitialXattrsUnchanged(const std::string& path) const {
    ExpectGetxattrEquals(path, kUserAttr, kUserOrigVal, std::strlen(kUserOrigVal));
    ExpectGetxattrEquals(path, kTrustedAttr, kTrustedOrigVal, std::strlen(kTrustedOrigVal));
    ExpectGetxattrEquals(path, kSecurityCustomAttr, kSecurityOrigVal,
                         std::strlen(kSecurityOrigVal));
    if (has_initial_cap_) {
      ExpectGetxattrEquals(path, kCapAttr, &initial_cap_, sizeof(initial_cap_));
    }
    if (has_initial_selinux_) {
      ExpectGetxattrEquals(path, kSelinuxAttr, kSelinuxOrigVal, sizeof(kSelinuxOrigVal));
    }
  }

  int ro_fd() const { return ro_fd_.get(); }
  int ro_owned_fd() const { return ro_owned_fd_.get(); }
  int ro_fifo_fd() const { return ro_fifo_fd_.get(); }
  int ro_chr_fd() const { return ro_chr_fd_.get(); }
  const std::string& ro_file_path() const { return ro_file_path_; }
  const std::string& ro_owned_file_path() const { return ro_owned_file_path_; }
  const std::string& ro_fifo_path() const { return ro_fifo_path_; }
  const std::string& ro_chr_path() const { return ro_chr_path_; }
  const std::string& ro_symlink_path() const { return ro_symlink_path_; }
  const std::string& upper_dir() const { return upper_dir_; }
  const vfs_cap_data& initial_cap() const { return initial_cap_; }
  bool has_initial_cap() const { return has_initial_cap_; }
  bool has_chr() const { return has_chr_; }

 private:
  test_helper::ScopedTempDir temp_dir_;
  test_helper::ScopedMount base_mount_;
  test_helper::ScopedMount ro_mount_;
  std::string ro_dir_;
  std::string upper_dir_;
  std::string ro_file_path_;
  std::string ro_owned_file_path_;
  std::string ro_fifo_path_;
  std::string ro_chr_path_;
  std::string ro_symlink_path_;
  fbl::unique_fd ro_fd_;
  fbl::unique_fd ro_owned_fd_;
  fbl::unique_fd ro_fifo_fd_;
  fbl::unique_fd ro_chr_fd_;
  vfs_cap_data initial_cap_{};
  bool has_initial_cap_ = false;
  bool has_initial_selinux_ = false;
  bool has_chr_ = false;
};

TEST_P(XattrReadOnlyMountTest, SetAndRemoveAllNamespacesFailWithErofs) {
  vfs_cap_data new_cap = MakeV2FileCap(1ULL << CAP_NET_RAW);

  ExpectSetAndRemoveFailWithErofs(ro_fd(), ro_file_path(), kUserAttr, "new_user", 8);
  ExpectSetAndRemoveFailWithErofs(ro_fd(), ro_file_path(), "user.created", "val", 3);
  ExpectSetAndRemoveFailWithErofs(ro_fd(), ro_file_path(), kTrustedAttr, "new_trusted", 11);
  ExpectSetAndRemoveFailWithErofs(ro_fd(), ro_file_path(), "trusted.created", "val", 3);
  ExpectSetAndRemoveFailWithErofs(ro_fd(), ro_file_path(), kSystemAttr, "new_system", 10);
  ExpectSetAndRemoveFailWithErofs(ro_fd(), ro_file_path(), kCapAttr, &new_cap, sizeof(new_cap));
  ExpectSetAndRemoveFailWithErofs(ro_fd(), ro_file_path(), kSelinuxAttr, kSelinuxNewVal,
                                  sizeof(kSelinuxNewVal));
  ExpectSetAndRemoveFailWithErofs(ro_fd(), ro_file_path(), kSecurityCustomAttr, "new_sec", 7);
  ExpectSetAndRemoveFailWithErofs(ro_fd(), ro_file_path(), "security.created", "val", 3);
  ExpectSetAndRemoveFailWithErofs(ro_fd(), ro_file_path(), "unknown.attr", "val", 3);
  ExpectSetAndRemoveFailWithErofs(ro_fd(), ro_file_path(), "user.", "val", 3);

  // Special files and symlinks on a read-only mount also fail with EROFS.
  ExpectSetAndRemoveFailWithErofs(ro_fifo_fd(), ro_fifo_path(), kUserAttr, "val", 3);
  ExpectSetAndRemoveFailWithErofs(ro_fifo_fd(), ro_fifo_path(), kSecurityCustomAttr, "val", 3);
  if (has_chr()) {
    ExpectSetAndRemoveFailWithErofs(ro_chr_fd(), ro_chr_path(), kUserAttr, "val", 3);
    ExpectSetAndRemoveFailWithErofs(ro_chr_fd(), ro_chr_path(), kSecurityCustomAttr, "val", 3);
  }
  EXPECT_THAT(lsetxattr(ro_symlink_path().c_str(), kSecurityCustomAttr, "val", 3, 0),
              SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(lremovexattr(ro_symlink_path().c_str(), kSecurityCustomAttr),
              SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(lsetxattr(ro_symlink_path().c_str(), kUserAttr, "val", 3, 0),
              SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(lremovexattr(ro_symlink_path().c_str(), kUserAttr), SyscallFailsWithErrno(EROFS));

  // Verify initial attributes remain readable and unchanged.
  VerifyInitialXattrsUnchanged(ro_file_path());
  char buf[32];
  EXPECT_THAT(lgetxattr(ro_file_path().c_str(), kUserAttr, buf, sizeof(buf)),
              SyscallSucceedsWithValue(static_cast<ssize_t>(std::strlen(kUserOrigVal))));

  // On a read-only overlayfs mount, rejected mutations must not trigger copy-up.
  if (GetParam() == ReadOnlyMountKind::kReadOnlyOverlayFs) {
    EXPECT_THAT(access((upper_dir() + "/file").c_str(), F_OK), SyscallFailsWithErrno(ENOENT));
  }
}

TEST_P(XattrReadOnlyMountTest, InvalidArgumentsFailBeforeErofs) {
  if (!test_helper::IsStarnix() && !test_helper::IsKernelVersionAtLeast(6, 13)) {
    GTEST_SKIP() << "Validating xattr arguments before EROFS requires Linux >= 6.13.";
  }

  constexpr int kInvalidFlags =
      static_cast<int>(~static_cast<unsigned int>(XATTR_CREATE | XATTR_REPLACE));
  std::string oversized_val(XATTR_SIZE_MAX + 1, 'x');
  std::string oversized_name = "user." + std::string(XATTR_NAME_MAX - 4, 'n');
  ASSERT_EQ(oversized_name.size(), static_cast<size_t>(XATTR_NAME_MAX + 1));

  // Empty name and oversized name fail with ERANGE before EROFS.
  for (const char* bad_name : {"", oversized_name.c_str()}) {
    ExpectSetAndRemoveFailWithErrno(ro_fd(), ro_file_path(), bad_name, ERANGE);
  }

  // Empty name also fails with ERANGE before EROFS on special files and symlinks.
  ExpectSetAndRemoveFailWithErrno(ro_fifo_fd(), ro_fifo_path(), "", ERANGE);
  if (has_chr()) {
    ExpectSetAndRemoveFailWithErrno(ro_chr_fd(), ro_chr_path(), "", ERANGE);
  }
  EXPECT_THAT(lsetxattr(ro_symlink_path().c_str(), "", "v", 1, 0), SyscallFailsWithErrno(ERANGE));
  EXPECT_THAT(lremovexattr(ro_symlink_path().c_str(), ""), SyscallFailsWithErrno(ERANGE));

  // Invalid flags fail with EINVAL before EROFS.
  EXPECT_THAT(setxattr(ro_file_path().c_str(), kUserAttr, "v", 1, kInvalidFlags),
              SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(fsetxattr(ro_fd(), kUserAttr, "v", 1, kInvalidFlags), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(lsetxattr(ro_file_path().c_str(), kUserAttr, "v", 1, kInvalidFlags),
              SyscallFailsWithErrno(EINVAL));

  // Oversized values fail with E2BIG before EROFS.
  EXPECT_THAT(
      setxattr(ro_file_path().c_str(), kUserAttr, oversized_val.data(), oversized_val.size(), 0),
      SyscallFailsWithErrno(E2BIG));
  EXPECT_THAT(fsetxattr(ro_fd(), kUserAttr, oversized_val.data(), oversized_val.size(), 0),
              SyscallFailsWithErrno(E2BIG));
  EXPECT_THAT(
      lsetxattr(ro_file_path().c_str(), kUserAttr, oversized_val.data(), oversized_val.size(), 0),
      SyscallFailsWithErrno(E2BIG));

  VerifyInitialXattrsUnchanged(ro_file_path());
}

TEST_P(XattrReadOnlyMountTest, SecurityCapabilityWithCapSetfcapWithoutCapSysAdminFailsWithErofs) {
  if (!has_initial_cap()) {
    GTEST_SKIP() << "Requires CAP_SETFCAP.";
  }

  vfs_cap_data new_cap = MakeV2FileCap(1ULL << CAP_NET_RAW);
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    test_helper::UnsetCapabilityEffective(CAP_SYS_ADMIN);
    ASSERT_TRUE(test_helper::HasCapabilityEffective(CAP_SETFCAP));
    ASSERT_FALSE(test_helper::HasCapabilityEffective(CAP_SYS_ADMIN));

    ExpectSetAndRemoveFailWithErofs(ro_fd(), ro_file_path(), kCapAttr, &new_cap, sizeof(new_cap));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  ExpectGetxattrEquals(ro_file_path(), kCapAttr, &initial_cap(), sizeof(initial_cap()));
}

TEST_P(XattrReadOnlyMountTest, UnprivilegedOwnerFailsWithErofsAcrossNamespaces) {
  vfs_cap_data new_cap = MakeV2FileCap(1ULL << CAP_NET_RAW);
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(kOwnerUid, kOwnerGid));

    ExpectSetAndRemoveFailWithErofs(ro_owned_fd(), ro_owned_file_path(), kUserAttr, "new_user", 8);
    ExpectSetAndRemoveFailWithErofs(ro_owned_fd(), ro_owned_file_path(), kTrustedAttr,
                                    "new_trusted", 11);
    ExpectSetAndRemoveFailWithErofs(ro_owned_fd(), ro_owned_file_path(), kSystemAttr, "new_system",
                                    10);
    ExpectSetAndRemoveFailWithErofs(ro_owned_fd(), ro_owned_file_path(), kCapAttr, &new_cap,
                                    sizeof(new_cap));
    ExpectSetAndRemoveFailWithErofs(ro_owned_fd(), ro_owned_file_path(), kSelinuxAttr,
                                    kSelinuxNewVal, sizeof(kSelinuxNewVal));
    ExpectSetAndRemoveFailWithErofs(ro_owned_fd(), ro_owned_file_path(), kSecurityCustomAttr,
                                    "new_sec", 7);
    ExpectSetAndRemoveFailWithErofs(ro_owned_fd(), ro_owned_file_path(), "unknown.attr", "val", 3);

    // EROFS also takes precedence over DAC EACCES for a non-owner on a root-owned 0644 file.
    ExpectSetAndRemoveFailWithErofs(ro_fd(), ro_file_path(), kUserAttr, "new_user", 8);

    // Reading user and security xattrs still succeeds as an unprivileged owner.
    ExpectGetxattrEquals(ro_owned_file_path(), kUserAttr, kUserOrigVal, std::strlen(kUserOrigVal));
    ExpectGetxattrEquals(ro_owned_file_path(), kSecurityCustomAttr, kSecurityOrigVal,
                         std::strlen(kSecurityOrigVal));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  VerifyInitialXattrsUnchanged(ro_owned_file_path());
  VerifyInitialXattrsUnchanged(ro_file_path());
}

INSTANTIATE_TEST_SUITE_P(XattrReadOnlyMounts, XattrReadOnlyMountTest,
                         testing::Values(ReadOnlyMountKind::kRemountedTmpfs,
                                         ReadOnlyMountKind::kReadOnlyBindMount,
                                         ReadOnlyMountKind::kReadOnlyOverlayFs),
                         ReadOnlyMountKindName);

TEST_F(XattrTest, ReadOnlyBindMountRejectsMutationsWhileWritableMountSucceeds) {
  test_helper::ScopedTempDir bind_dir;
  auto bind_mount = test_helper::ScopedMount::Mount(dir(), bind_dir.path(), "", MS_BIND, nullptr);
  ASSERT_THAT(bind_mount, SyscallResultIsOk()) << "Failed to bind-mount tmpfs";
  ASSERT_THAT(
      mount(nullptr, bind_dir.path().c_str(), nullptr, MS_REMOUNT | MS_BIND | MS_RDONLY, nullptr),
      SyscallSucceeds());

  std::string ro_path = bind_dir.path() + "/xattr_test_file";
  fbl::unique_fd ro_fd(open(ro_path.c_str(), O_RDONLY));
  ASSERT_TRUE(ro_fd.is_valid()) << strerror(errno);

  fbl::unique_fd rw_rdonly_fd(open(path().c_str(), O_RDONLY));
  ASSERT_TRUE(rw_rdonly_fd.is_valid()) << strerror(errno);

  // Mutations via the writable mount succeed and are visible through the read-only bind mount.
  ASSERT_THAT(setxattr(path().c_str(), "user.rw", "v1", 2, 0), SyscallSucceeds());
  ASSERT_THAT(fsetxattr(rw_rdonly_fd.get(), "trusted.rw", "v2", 2, 0), SyscallSucceeds());
  ASSERT_THAT(setxattr(path().c_str(), "security.custom", "v3", 2, 0), SyscallSucceeds());

  ExpectGetxattrEquals(ro_path, "user.rw", "v1", 2);
  ExpectGetxattrEquals(ro_path, "trusted.rw", "v2", 2);
  ExpectGetxattrEquals(ro_path, "security.custom", "v3", 2);

  // Mutations via the read-only bind mount path or fd fail with EROFS across namespaces.
  ExpectSetAndRemoveFailWithErofs(ro_fd.get(), ro_path, "user.rw", "bad", 3);
  ExpectSetAndRemoveFailWithErofs(ro_fd.get(), ro_path, "trusted.rw", "bad", 3);
  ExpectSetAndRemoveFailWithErofs(ro_fd.get(), ro_path, "security.custom", "bad", 3);

  // Removal via the writable mount still succeeds.
  EXPECT_THAT(removexattr(path().c_str(), "user.rw"), SyscallSucceeds());
  EXPECT_THAT(removexattr(path().c_str(), "trusted.rw"), SyscallSucceeds());
  EXPECT_THAT(removexattr(path().c_str(), "security.custom"), SyscallSucceeds());
}

TEST_F(XattrTest, SetAndRemoveXattrUpdateCtimeNotMtime) {
  auto expect_ctime_update = [&](const std::string& label, bool expect_advance, auto&& op) {
    SCOPED_TRACE(label);
    struct stat before{};
    ASSERT_THAT(stat(path().c_str(), &before), SyscallSucceeds());
    ASSERT_TRUE(test_helper::WaitForCtimeTick(before.st_ctim));
    op();
    struct stat after{};
    ASSERT_THAT(stat(path().c_str(), &after), SyscallSucceeds());
    if (expect_advance) {
      EXPECT_GT(std::tie(after.st_ctim.tv_sec, after.st_ctim.tv_nsec),
                std::tie(before.st_ctim.tv_sec, before.st_ctim.tv_nsec));
    } else {
      EXPECT_EQ(std::tie(after.st_ctim.tv_sec, after.st_ctim.tv_nsec),
                std::tie(before.st_ctim.tv_sec, before.st_ctim.tv_nsec));
    }
    EXPECT_EQ(std::tie(after.st_mtim.tv_sec, after.st_mtim.tv_nsec),
              std::tie(before.st_mtim.tv_sec, before.st_mtim.tv_nsec));
  };

  struct XattrSyscallVariant {
    const char* name;
    std::function<int(const char*, const void*, size_t, int)> set_fn;
    std::function<int(const char*)> remove_fn;
  };
  const XattrSyscallVariant variants[] = {
      {
          .name = "setxattr",
          .set_fn = [&](const char* name, const void* value, size_t size, int flags) {
            return setxattr(path().c_str(), name, value, size, flags);
          },
          .remove_fn = [&](const char* name) { return removexattr(path().c_str(), name); },
      },
      {
          .name = "fsetxattr",
          .set_fn = [&](const char* name, const void* value, size_t size, int flags) {
            return fsetxattr(fd(), name, value, size, flags);
          },
          .remove_fn = [&](const char* name) { return fremovexattr(fd(), name); },
      },
      {
          .name = "lsetxattr",
          .set_fn = [&](const char* name, const void* value, size_t size, int flags) {
            return lsetxattr(path().c_str(), name, value, size, flags);
          },
          .remove_fn = [&](const char* name) { return lremovexattr(path().c_str(), name); },
      },
  };

  for (const auto& variant : variants) {
    expect_ctime_update(std::string(variant.name) + " XATTR_REPLACE missing", false, [&] {
      EXPECT_THAT(variant.set_fn(kAttrName, "v1", 2, XATTR_REPLACE),
                  SyscallFailsWithErrno(ENODATA));
    });
    expect_ctime_update(std::string(variant.name) + " remove missing", false, [&] {
      EXPECT_THAT(variant.remove_fn(kAttrName), SyscallFailsWithErrno(ENODATA));
    });
    expect_ctime_update(std::string(variant.name) + " create", true, [&] {
      ASSERT_THAT(variant.set_fn(kAttrName, "v1", 2, XATTR_CREATE), SyscallSucceeds());
    });
    expect_ctime_update(std::string(variant.name) + " XATTR_CREATE existing", false, [&] {
      EXPECT_THAT(variant.set_fn(kAttrName, "v2", 2, XATTR_CREATE), SyscallFailsWithErrno(EEXIST));
    });
    expect_ctime_update(std::string(variant.name) + " replace", true, [&] {
      ASSERT_THAT(variant.set_fn(kAttrName, "v2", 2, XATTR_REPLACE), SyscallSucceeds());
    });
    expect_ctime_update(std::string(variant.name) + " remove", true,
                        [&] { ASSERT_THAT(variant.remove_fn(kAttrName), SyscallSucceeds()); });
  }

  if (test_helper::IsStarnix() || test_helper::HasCapabilityEffective(CAP_SETFCAP)) {
    expect_ctime_update("invalid security.capability", false, [&] {
      EXPECT_THAT(setxattr(path().c_str(), "security.capability", "bad", 3, 0),
                  SyscallFailsWithErrno(EINVAL));
    });
    expect_ctime_update("setxattr security.capability", true, [&] {
      ASSERT_THAT(test_helper::SetFileCapabilitiesV2(path(), 1ULL << CAP_NET_RAW),
                  SyscallSucceeds());
    });
    expect_ctime_update("removexattr security.capability", true, [&] {
      ASSERT_THAT(removexattr(path().c_str(), "security.capability"), SyscallSucceeds());
    });
  }

  // lsetxattr / lremovexattr on a real symlink update the symlink's own st_ctim (leaving its
  // st_mtim and its target's st_ctim/st_mtim unchanged), and failing calls leave both unchanged.
  std::string symlink_path = dir() + "/xattr_test_symlink";
  ASSERT_THAT(symlink(path().c_str(), symlink_path.c_str()), SyscallSucceeds());
  auto expect_symlink_ctime_update = [&](const char* label, bool expect_advance, auto&& op) {
    SCOPED_TRACE(label);
    struct stat link_before{};
    struct stat target_before{};
    ASSERT_THAT(lstat(symlink_path.c_str(), &link_before), SyscallSucceeds());
    ASSERT_THAT(stat(path().c_str(), &target_before), SyscallSucceeds());
    ASSERT_TRUE(test_helper::WaitForCtimeTick(link_before.st_ctim));
    op();
    struct stat link_after{};
    struct stat target_after{};
    ASSERT_THAT(lstat(symlink_path.c_str(), &link_after), SyscallSucceeds());
    ASSERT_THAT(stat(path().c_str(), &target_after), SyscallSucceeds());
    if (expect_advance) {
      EXPECT_GT(std::tie(link_after.st_ctim.tv_sec, link_after.st_ctim.tv_nsec),
                std::tie(link_before.st_ctim.tv_sec, link_before.st_ctim.tv_nsec));
    } else {
      EXPECT_EQ(std::tie(link_after.st_ctim.tv_sec, link_after.st_ctim.tv_nsec),
                std::tie(link_before.st_ctim.tv_sec, link_before.st_ctim.tv_nsec));
    }
    EXPECT_EQ(std::tie(link_after.st_mtim.tv_sec, link_after.st_mtim.tv_nsec),
              std::tie(link_before.st_mtim.tv_sec, link_before.st_mtim.tv_nsec));
    EXPECT_EQ(std::tie(target_after.st_ctim.tv_sec, target_after.st_ctim.tv_nsec),
              std::tie(target_before.st_ctim.tv_sec, target_before.st_ctim.tv_nsec));
    EXPECT_EQ(std::tie(target_after.st_mtim.tv_sec, target_after.st_mtim.tv_nsec),
              std::tie(target_before.st_mtim.tv_sec, target_before.st_mtim.tv_nsec));
  };
  for (const char* attr : {"trusted.symlink_ctime", "security.custom"}) {
    expect_symlink_ctime_update(attr, true, [&] {
      ASSERT_THAT(lsetxattr(symlink_path.c_str(), attr, "sv1", 3, XATTR_CREATE), SyscallSucceeds());
    });
    expect_symlink_ctime_update(attr, true, [&] {
      ASSERT_THAT(lsetxattr(symlink_path.c_str(), attr, "sv2", 3, XATTR_REPLACE),
                  SyscallSucceeds());
    });
    expect_symlink_ctime_update(attr, true, [&] {
      ASSERT_THAT(lremovexattr(symlink_path.c_str(), attr), SyscallSucceeds());
    });
  }
  expect_symlink_ctime_update("lremovexattr missing", false, [&] {
    EXPECT_THAT(lremovexattr(symlink_path.c_str(), "trusted.symlink_ctime"),
                SyscallFailsWithErrno(ENODATA));
  });
  ASSERT_THAT(unlink(symlink_path.c_str()), SyscallSucceeds());
}

}  // namespace
