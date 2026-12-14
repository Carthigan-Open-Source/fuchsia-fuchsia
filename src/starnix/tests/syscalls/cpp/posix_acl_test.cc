// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <errno.h>
#include <fcntl.h>
#include <lib/fit/defer.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <sys/xattr.h>
#include <time.h>
#include <unistd.h>

#include <algorithm>
#include <cstdint>
#include <cstring>
#include <functional>
#include <string>
#include <string_view>
#include <tuple>
#include <utility>
#include <vector>

#include <linux/capability.h>
#include <linux/posix_acl_xattr.h>

// Must be included after <linux/*.h> to avoid conflicts between Bionic UAPI and glibc headers.
#include <fbl/unique_fd.h>
#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/starnix/tests/syscalls/cpp/capabilities_helper.h"
#include "src/starnix/tests/syscalls/cpp/posix_acl_helper.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace {

using ::posix_acl_helper::AclEntry;
using ::posix_acl_helper::DecodeAcl;
using ::posix_acl_helper::EncodeAcl;
using ::posix_acl_helper::FGetAcl;
using ::posix_acl_helper::FSetAcl;
using ::posix_acl_helper::GetAcl;
using ::posix_acl_helper::Group;
using ::posix_acl_helper::GroupObj;
using ::posix_acl_helper::kAccessXattr;
using ::posix_acl_helper::kDefaultXattr;
using ::posix_acl_helper::kPermExec;
using ::posix_acl_helper::kPermNone;
using ::posix_acl_helper::kPermRead;
using ::posix_acl_helper::kPermRW;
using ::posix_acl_helper::kPermRWX;
using ::posix_acl_helper::kPermRX;
using ::posix_acl_helper::kPermWrite;
using ::posix_acl_helper::kPermWX;
using ::posix_acl_helper::kTagGroup;
using ::posix_acl_helper::kTagUser;
using ::posix_acl_helper::kUndefinedId;
using ::posix_acl_helper::Mask;
using ::posix_acl_helper::Other;
using ::posix_acl_helper::SetAcl;
using ::posix_acl_helper::User;
using ::posix_acl_helper::UserObj;
using ::test_helper::CanSwitchUids;
using ::test_helper::FListXattrs;
using ::test_helper::KeepOnlyCapability;
using ::test_helper::ListXattrs;
using ::test_helper::LListXattrs;
using ::test_helper::ScopedUmask;
using ::test_helper::SwitchToUnprivilegedUser;
using ::test_helper::WaitForCtimeTick;
using ::testing::Contains;
using ::testing::Not;

mode_t GetFileMode(const std::string& path) {
  struct stat st{};
  EXPECT_THAT(lstat(path.c_str(), &st), SyscallSucceeds());
  return st.st_mode & 07777u;
}

mode_t GetFdMode(int fd) {
  struct stat st{};
  EXPECT_THAT(fstat(fd, &st), SyscallSucceeds());
  return st.st_mode & 07777u;
}

bool TimespecStrictlyAfter(const struct timespec& after, const struct timespec& before) {
  return std::tie(after.tv_sec, after.tv_nsec) > std::tie(before.tv_sec, before.tv_nsec);
}

int RunWithSocketAddr(const std::string& socket_path,
                      const std::function<int(const struct sockaddr_un&)>& op) {
  struct sockaddr_un addr{};
  addr.sun_family = AF_UNIX;
  size_t slash = socket_path.rfind('/');
  if (slash == std::string::npos) {
    if (socket_path.size() >= sizeof(addr.sun_path)) {
      errno = ENAMETOOLONG;
      return -1;
    }
    std::memcpy(addr.sun_path, socket_path.c_str(), socket_path.size() + 1);
    return op(addr);
  }

  std::string dir_path = slash == 0 ? "/" : socket_path.substr(0, slash);
  std::string base_name = socket_path.substr(slash + 1);
  if (base_name.size() >= sizeof(addr.sun_path)) {
    errno = ENAMETOOLONG;
    return -1;
  }

  fbl::unique_fd orig_cwd(open(".", O_PATH | O_DIRECTORY));
  if (!orig_cwd.is_valid()) {
    return -1;
  }
  auto restore_cwd = fit::defer([&] {
    int saved_errno = errno;
    EXPECT_THAT(fchdir(orig_cwd.get()), SyscallSucceeds());
    errno = saved_errno;
  });

  if (chdir(dir_path.c_str()) != 0) {
    return -1;
  }
  std::memcpy(addr.sun_path, base_name.c_str(), base_name.size() + 1);
  return op(addr);
}

fbl::unique_fd BindUnixSocket(const std::string& socket_path, int type = SOCK_STREAM) {
  fbl::unique_fd sock(socket(AF_UNIX, type, 0));
  if (!sock.is_valid()) {
    return sock;
  }
  int res = RunWithSocketAddr(socket_path, [&](const struct sockaddr_un& addr) {
    return bind(sock.get(), reinterpret_cast<const struct sockaddr*>(&addr), sizeof(addr));
  });
  if (res != 0) {
    const int saved_errno = errno;
    sock.reset();
    errno = saved_errno;
    return fbl::unique_fd();
  }
  return sock;
}

// Returns `preferred` when the process can map arbitrary UIDs/GIDs (Starnix or root Linux), or
// falls back to the caller's mapped UID/GID inside single-UID user namespaces (`unshare -Ur`).
uid_t TestNamedUid(uid_t preferred) { return CanSwitchUids(preferred) ? preferred : geteuid(); }
gid_t TestNamedGid(gid_t preferred) { return CanSwitchUids(preferred) ? preferred : getegid(); }

class PosixAclTest : public ::testing::TestWithParam<std::string_view> {
 protected:
  void SetUp() override {
    if (!test_helper::HasSysAdmin()) {
      ASSERT_FALSE(test_helper::IsStarnix()) << "Starnix syscall test must run with CAP_SYS_ADMIN.";
      GTEST_SKIP() << "Requires CAP_SYS_ADMIN to mount test filesystem.";
    }

    ASSERT_FALSE(temp_dir_.path().empty());
    ASSERT_THAT(chmod(temp_dir_.path().c_str(), 0755), SyscallSucceeds());

    std::string mount_dir = temp_dir_.path() + "/mount";
    std::string fs_type(GetParam());
    auto mount_result =
        test_helper::ScopedMount::CreateDirAndMount("none", mount_dir, fs_type, 0, nullptr);
    ASSERT_THAT(mount_result, SyscallResultIsOk()) << "Failed to mount " << fs_type;
    scoped_mount_ = std::move(mount_result.value());
    ASSERT_THAT(chmod(mount_dir.c_str(), 0755), SyscallSucceeds());
    base_dir_ = std::move(mount_dir);
  }

  std::string Path(std::string_view rel) const { return base_dir_ + "/" + std::string(rel); }

  static fbl::unique_fd CreateFile(const std::string& path, mode_t mode) {
    ScopedUmask guard(0);
    fbl::unique_fd fd(open(path.c_str(), O_CREAT | O_EXCL | O_RDWR, mode));
    EXPECT_TRUE(fd.is_valid()) << "open(" << path << ") failed: " << strerror(errno);
    return fd;
  }

  static void CreateDir(const std::string& path, mode_t mode) {
    ScopedUmask guard(0);
    ASSERT_THAT(mkdir(path.c_str(), mode), SyscallSucceeds()) << path;
  }

  struct DirAclFixture {
    std::string dir;
    std::string existing;
  };

  void SetupDirectoryAccessFixture(std::string_view dir_name, uid_t owner_uid, gid_t owner_gid,
                                   const std::vector<AclEntry>& dir_acl, DirAclFixture* out) {
    if (!CanSwitchUids() || !test_helper::HasCapabilityEffective(CAP_CHOWN) ||
        !test_helper::HasCapabilityEffective(CAP_DAC_READ_SEARCH)) {
      ASSERT_FALSE(test_helper::IsStarnix())
          << "Starnix syscall test must support multi-UID switching and CHOWN/DAC_READ_SEARCH.";
      GTEST_SKIP() << "Requires multi-UID switching and CAP_CHOWN/CAP_DAC_READ_SEARCH.";
    }

    out->dir = Path(dir_name);
    ASSERT_NO_FATAL_FAILURE(CreateDir(out->dir, 0700));
    out->existing = out->dir + "/existing";
    {
      fbl::unique_fd fd = CreateFile(out->existing, 0644);
      ASSERT_TRUE(fd.is_valid());
    }
    ASSERT_THAT(chown(out->existing.c_str(), owner_uid, owner_gid), SyscallSucceeds());
    ASSERT_THAT(SetAcl(out->dir, kAccessXattr, dir_acl), SyscallSucceeds());
    ASSERT_THAT(chown(out->dir.c_str(), owner_uid, owner_gid), SyscallSucceeds());
  }

 private:
  test_helper::ScopedTempDir temp_dir_;
  test_helper::ScopedMount scoped_mount_;
  std::string base_dir_;
};

TEST_P(PosixAclTest, SetGetRemoveAndListAccessAcl) {
  std::string file = Path("access_file");
  fbl::unique_fd fd = CreateFile(file, 0640);
  ASSERT_TRUE(fd.is_valid());

  // Fresh node has no ACL xattrs.
  EXPECT_THAT(GetAcl(file, kAccessXattr), SyscallResultIsErrno(ENODATA));
  EXPECT_THAT(GetAcl(file, kDefaultXattr), SyscallResultIsErrno(ENODATA));
  auto initial_list = ListXattrs(file);
  ASSERT_THAT(initial_list, SyscallResultIsOk());
  EXPECT_THAT(initial_list.value(), Not(Contains(kAccessXattr)));
  EXPECT_THAT(initial_list.value(), Not(Contains(kDefaultXattr)));

  // Set a regular user.* xattr to confirm listxattr merges ACL and non-ACL attributes.
  ASSERT_THAT(setxattr(file.c_str(), "user.test", "val", 3, 0), SyscallSucceeds());

  const uid_t named_uid = TestNamedUid(2000);
  const std::vector<AclEntry> extended = {
      UserObj(kPermRW), User(named_uid, kPermRead), GroupObj(kPermRead),
      Mask(kPermRW),    Other(kPermNone),
  };

  struct stat before_st{};
  ASSERT_THAT(stat(file.c_str(), &before_st), SyscallSucceeds());
  ASSERT_TRUE(WaitForCtimeTick(before_st.st_ctim));

  ASSERT_THAT(SetAcl(file, kAccessXattr, extended), SyscallSucceeds());

  struct stat after_st{};
  ASSERT_THAT(stat(file.c_str(), &after_st), SyscallSucceeds());
  EXPECT_TRUE(TimespecStrictlyAfter(after_st.st_ctim, before_st.st_ctim))
      << "expected ctime to advance after setxattr(" << kAccessXattr << ")";
  // Group permission bits must mirror Mask (rw-), not GroupObj (r--).
  EXPECT_EQ(after_st.st_mode & 0777u, 0660u);

  // Size query and ERANGE checks.
  const ssize_t expected_size = static_cast<ssize_t>(
      sizeof(posix_acl_xattr_header) + (extended.size() * sizeof(posix_acl_xattr_entry)));
  EXPECT_THAT(getxattr(file.c_str(), kAccessXattr, nullptr, 0),
              SyscallSucceedsWithValue(expected_size));
  std::vector<uint8_t> small_buf(static_cast<size_t>(expected_size - 1));
  EXPECT_THAT(getxattr(file.c_str(), kAccessXattr, small_buf.data(), small_buf.size()),
              SyscallFailsWithErrno(ERANGE));

  // Verify getxattr, fgetxattr, and lgetxattr return identical entries.
  EXPECT_THAT(GetAcl(file, kAccessXattr), SyscallResultIsOk(extended));
  EXPECT_THAT(FGetAcl(fd.get(), kAccessXattr), SyscallResultIsOk(extended));

  std::vector<uint8_t> lbuf(static_cast<size_t>(expected_size));
  ASSERT_THAT(lgetxattr(file.c_str(), kAccessXattr, lbuf.data(), lbuf.size()),
              SyscallSucceedsWithValue(expected_size));
  EXPECT_THAT(DecodeAcl(lbuf), SyscallResultIsOk(extended));

  // listxattr and flistxattr synthesize system.posix_acl_access alongside user.test without
  // duplicates, and reject short buffers with ERANGE.
  for (const auto& list_res : {ListXattrs(file), FListXattrs(fd.get())}) {
    ASSERT_THAT(list_res, SyscallResultIsOk());
    EXPECT_THAT(list_res.value(), Contains(kAccessXattr));
    EXPECT_THAT(list_res.value(), Contains("user.test"));
    EXPECT_THAT(list_res.value(), Not(Contains(kDefaultXattr)));
    EXPECT_EQ(std::count(list_res.value().begin(), list_res.value().end(), kAccessXattr), 1);
  }
  const ssize_t list_size = listxattr(file.c_str(), nullptr, 0);
  ASSERT_GT(list_size, 0);
  EXPECT_THAT(flistxattr(fd.get(), nullptr, 0), SyscallSucceedsWithValue(list_size));
  std::vector<char> small_list_buf(static_cast<size_t>(list_size - 1));
  EXPECT_THAT(listxattr(file.c_str(), small_list_buf.data(), small_list_buf.size()),
              SyscallFailsWithErrno(ERANGE));
  EXPECT_THAT(flistxattr(fd.get(), small_list_buf.data(), small_list_buf.size()),
              SyscallFailsWithErrno(ERANGE));

  // Linux ignores XATTR_CREATE and XATTR_REPLACE for POSIX ACLs, but rejects unknown flag bits.
  EXPECT_THAT(SetAcl(file, kAccessXattr, extended, XATTR_CREATE), SyscallSucceeds());
  EXPECT_THAT(SetAcl(file, kAccessXattr, extended, XATTR_REPLACE), SyscallSucceeds());
  constexpr int kInvalidFlags =
      static_cast<int>(~static_cast<unsigned int>(XATTR_CREATE | XATTR_REPLACE));
  EXPECT_THAT(SetAcl(file, kAccessXattr, extended, kInvalidFlags), SyscallFailsWithErrno(EINVAL));

  // Unlike a 3-entry minimal ACL, a 4-entry Mask-only ACL is treated as extended: it retains
  // system.posix_acl_access in getxattr/listxattr and mirrors Mask in the group mode bits.
  const std::vector<AclEntry> mask_only = {
      UserObj(kPermRW),
      GroupObj(kPermRW),
      Mask(kPermRead),
      Other(kPermNone),
  };
  ASSERT_THAT(SetAcl(file, kAccessXattr, mask_only), SyscallSucceeds());
  EXPECT_EQ(GetFileMode(file), 0640u);
  EXPECT_THAT(GetAcl(file, kAccessXattr), SyscallResultIsOk(mask_only));
  EXPECT_THAT(FGetAcl(fd.get(), kAccessXattr), SyscallResultIsOk(mask_only));
  auto after_mask_only_list = ListXattrs(file);
  ASSERT_THAT(after_mask_only_list, SyscallResultIsOk());
  EXPECT_THAT(after_mask_only_list.value(), Contains(kAccessXattr));

  // Setting a minimal access ACL updates mode bits and removes the xattr representation.
  const std::vector<AclEntry> minimal = {
      UserObj(kPermRWX),
      GroupObj(kPermRX),
      Other(kPermRead),
  };
  ASSERT_THAT(FSetAcl(fd.get(), kAccessXattr, minimal), SyscallSucceeds());
  EXPECT_EQ(GetFdMode(fd.get()), 0754u);
  EXPECT_THAT(GetAcl(file, kAccessXattr), SyscallResultIsErrno(ENODATA));
  auto after_minimal_list = ListXattrs(file);
  ASSERT_THAT(after_minimal_list, SyscallResultIsOk());
  EXPECT_THAT(after_minimal_list.value(), Not(Contains(kAccessXattr)));
  EXPECT_THAT(after_minimal_list.value(), Contains("user.test"));

  // XATTR_REPLACE still succeeds even when no access ACL is currently stored.
  ASSERT_THAT(SetAcl(file, kAccessXattr, extended, XATTR_REPLACE), SyscallSucceeds());
  EXPECT_EQ(GetFileMode(file), 0660u);

  // Header-only v2 payload removes the access ACL while preserving mode bits.
  std::vector<uint8_t> header_only = EncodeAcl({});
  ASSERT_EQ(header_only.size(), sizeof(posix_acl_xattr_header));
  ASSERT_THAT(setxattr(file.c_str(), kAccessXattr, header_only.data(), header_only.size(), 0),
              SyscallSucceeds());
  EXPECT_THAT(GetAcl(file, kAccessXattr), SyscallResultIsErrno(ENODATA));
  EXPECT_EQ(GetFileMode(file), 0660u);

  // Empty (zero-length) payload also removes the access ACL while preserving mode bits.
  ASSERT_THAT(SetAcl(file, kAccessXattr, extended), SyscallSucceeds());
  ASSERT_THAT(setxattr(file.c_str(), kAccessXattr, "", 0, 0), SyscallSucceeds());
  EXPECT_THAT(GetAcl(file, kAccessXattr), SyscallResultIsErrno(ENODATA));
  EXPECT_EQ(GetFileMode(file), 0660u);

  // removexattr / fremovexattr remove an existing ACL preserving mode, and succeed when absent.
  ASSERT_THAT(SetAcl(file, kAccessXattr, extended), SyscallSucceeds());
  ASSERT_THAT(removexattr(file.c_str(), kAccessXattr), SyscallSucceeds());
  EXPECT_THAT(GetAcl(file, kAccessXattr), SyscallResultIsErrno(ENODATA));
  EXPECT_EQ(GetFileMode(file), 0660u);
  EXPECT_THAT(removexattr(file.c_str(), kAccessXattr), SyscallSucceeds());

  ASSERT_THAT(FSetAcl(fd.get(), kAccessXattr, extended), SyscallSucceeds());
  ASSERT_THAT(fremovexattr(fd.get(), kAccessXattr), SyscallSucceeds());
  EXPECT_THAT(FGetAcl(fd.get(), kAccessXattr), SyscallResultIsErrno(ENODATA));
  EXPECT_EQ(GetFdMode(fd.get()), 0660u);
  EXPECT_THAT(fremovexattr(fd.get(), kAccessXattr), SyscallSucceeds());
}

TEST_P(PosixAclTest, CtimeAdvancesOnAclXattrMutations) {
  std::string file = Path("ctime_file");
  ASSERT_TRUE(CreateFile(file, 0660).is_valid());

  std::string dir = Path("ctime_dir");
  ASSERT_NO_FATAL_FAILURE(CreateDir(dir, 0750));

  const uid_t named_uid = TestNamedUid(2000);
  const std::vector<AclEntry> access_v1 = {
      UserObj(kPermRW), User(named_uid, kPermRead), GroupObj(kPermRead),
      Mask(kPermRW),    Other(kPermNone),
  };
  const std::vector<AclEntry> access_v2 = {
      UserObj(kPermRW), User(named_uid, kPermRW), GroupObj(kPermRead),
      Mask(kPermRW),    Other(kPermNone),
  };
  const std::vector<AclEntry> default_acl = {
      UserObj(kPermRWX), User(named_uid, kPermRX), GroupObj(kPermRX),
      Mask(kPermRWX),    Other(kPermNone),
  };

  auto expect_ctime_advances = [](const std::string& path, const std::function<void()>& op) {
    struct stat before_st{};
    ASSERT_THAT(stat(path.c_str(), &before_st), SyscallSucceeds());
    ASSERT_TRUE(WaitForCtimeTick(before_st.st_ctim));
    ASSERT_NO_FATAL_FAILURE(op());
    struct stat after_st{};
    ASSERT_THAT(stat(path.c_str(), &after_st), SyscallSucceeds());
    EXPECT_TRUE(TimespecStrictlyAfter(after_st.st_ctim, before_st.st_ctim));
  };

  // Mode-preserving access ACL set (0660 -> 0660) advances ctime.
  {
    SCOPED_TRACE("mode-preserving setxattr(access) initial");
    ASSERT_NO_FATAL_FAILURE(expect_ctime_advances(
        file, [&] { ASSERT_THAT(SetAcl(file, kAccessXattr, access_v1), SyscallSucceeds()); }));
    EXPECT_EQ(GetFileMode(file), 0660u);
  }
  {
    SCOPED_TRACE("mode-preserving setxattr(access) update");
    ASSERT_NO_FATAL_FAILURE(expect_ctime_advances(
        file, [&] { ASSERT_THAT(SetAcl(file, kAccessXattr, access_v2), SyscallSucceeds()); }));
    EXPECT_EQ(GetFileMode(file), 0660u);
  }
  // Access ACL removal advances ctime without changing mode.
  {
    SCOPED_TRACE("removexattr(access)");
    ASSERT_NO_FATAL_FAILURE(expect_ctime_advances(
        file, [&] { ASSERT_THAT(removexattr(file.c_str(), kAccessXattr), SyscallSucceeds()); }));
    EXPECT_EQ(GetFileMode(file), 0660u);
  }

  // Default ACL set and removal advance ctime without changing directory mode.
  {
    SCOPED_TRACE("setxattr(default)");
    ASSERT_NO_FATAL_FAILURE(expect_ctime_advances(
        dir, [&] { ASSERT_THAT(SetAcl(dir, kDefaultXattr, default_acl), SyscallSucceeds()); }));
    EXPECT_EQ(GetFileMode(dir), 0750u);
  }
  {
    SCOPED_TRACE("removexattr(default)");
    ASSERT_NO_FATAL_FAILURE(expect_ctime_advances(
        dir, [&] { ASSERT_THAT(removexattr(dir.c_str(), kDefaultXattr), SyscallSucceeds()); }));
    EXPECT_EQ(GetFileMode(dir), 0750u);
  }
}

TEST_P(PosixAclTest, DefaultAclOnDirectoryAndNonDirectory) {
  std::string dir = Path("default_dir");
  ASSERT_NO_FATAL_FAILURE(CreateDir(dir, 0750));
  fbl::unique_fd dir_fd(open(dir.c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_TRUE(dir_fd.is_valid()) << strerror(errno);

  EXPECT_THAT(GetAcl(dir, kDefaultXattr), SyscallResultIsErrno(ENODATA));

  // Unlike access ACLs, a minimal default ACL IS stored on directories and does not alter mode.
  const std::vector<AclEntry> minimal_default = {
      UserObj(kPermRW),
      GroupObj(kPermRead),
      Other(kPermRead),
  };
  ASSERT_THAT(SetAcl(dir, kDefaultXattr, minimal_default), SyscallSucceeds());
  EXPECT_EQ(GetFileMode(dir), 0750u);
  EXPECT_THAT(FGetAcl(dir_fd.get(), kDefaultXattr), SyscallResultIsOk(minimal_default));
  auto list_min = FListXattrs(dir_fd.get());
  ASSERT_THAT(list_min, SyscallResultIsOk());
  EXPECT_THAT(list_min.value(), Contains(kDefaultXattr));
  EXPECT_THAT(list_min.value(), Not(Contains(kAccessXattr)));

  // Extended default ACL also preserves directory mode.
  const uid_t named_uid = TestNamedUid(3000);
  const std::vector<AclEntry> extended_default = {
      UserObj(kPermRWX), User(named_uid, kPermRWX), GroupObj(kPermRX),
      Mask(kPermRWX),    Other(kPermNone),
  };
  ASSERT_THAT(FSetAcl(dir_fd.get(), kDefaultXattr, extended_default), SyscallSucceeds());
  EXPECT_EQ(GetFileMode(dir), 0750u);
  EXPECT_THAT(GetAcl(dir, kDefaultXattr), SyscallResultIsOk(extended_default));

  // Header-only, empty, and removexattr all clear default ACL; redundant removexattr returns 0.
  std::vector<uint8_t> header_only = EncodeAcl({});
  ASSERT_THAT(setxattr(dir.c_str(), kDefaultXattr, header_only.data(), header_only.size(), 0),
              SyscallSucceeds());
  EXPECT_THAT(GetAcl(dir, kDefaultXattr), SyscallResultIsErrno(ENODATA));

  ASSERT_THAT(SetAcl(dir, kDefaultXattr, extended_default), SyscallSucceeds());
  ASSERT_THAT(setxattr(dir.c_str(), kDefaultXattr, "", 0, 0), SyscallSucceeds());
  EXPECT_THAT(GetAcl(dir, kDefaultXattr), SyscallResultIsErrno(ENODATA));

  ASSERT_THAT(SetAcl(dir, kDefaultXattr, extended_default), SyscallSucceeds());
  ASSERT_THAT(removexattr(dir.c_str(), kDefaultXattr), SyscallSucceeds());
  EXPECT_THAT(GetAcl(dir, kDefaultXattr), SyscallResultIsErrno(ENODATA));
  EXPECT_THAT(removexattr(dir.c_str(), kDefaultXattr), SyscallSucceeds());

  // Non-directory default ACL semantics.
  std::string file = Path("regular_file");
  ASSERT_TRUE(CreateFile(file, 0644).is_valid());

  EXPECT_THAT(GetAcl(file, kDefaultXattr), SyscallResultIsErrno(ENODATA));
  EXPECT_THAT(SetAcl(file, kDefaultXattr, minimal_default), SyscallFailsWithErrno(EACCES));
  EXPECT_THAT(SetAcl(file, kDefaultXattr, extended_default), SyscallFailsWithErrno(EACCES));

  // Clearing a default ACL on a non-directory succeeds as owner.
  EXPECT_THAT(setxattr(file.c_str(), kDefaultXattr, header_only.data(), header_only.size(), 0),
              SyscallSucceeds());
  EXPECT_THAT(setxattr(file.c_str(), kDefaultXattr, "", 0, 0), SyscallSucceeds());
  EXPECT_THAT(removexattr(file.c_str(), kDefaultXattr), SyscallSucceeds());

  // Wire-malformed payloads fail with EINVAL / EOPNOTSUPP before the non-directory EACCES check,
  // whereas wire-valid but semantically invalid ACLs fail with EACCES on non-directories because
  // semantic validation runs after directory-type and ownership checks (matching Linux).
  std::vector<uint8_t> bad_version = EncodeAcl(minimal_default, /*version=*/3);
  EXPECT_THAT(setxattr(file.c_str(), kDefaultXattr, bad_version.data(), bad_version.size(), 0),
              SyscallFailsWithErrno(EOPNOTSUPP));
  std::vector<uint8_t> unknown_tag =
      EncodeAcl({AclEntry{.tag = 0x99, .perm = kPermRead, .id = kUndefinedId}});
  EXPECT_THAT(setxattr(file.c_str(), kDefaultXattr, unknown_tag.data(), unknown_tag.size(), 0),
              SyscallFailsWithErrno(EINVAL));
  const uint8_t truncated[3] = {2, 0, 0};
  EXPECT_THAT(setxattr(file.c_str(), kDefaultXattr, truncated, sizeof(truncated), 0),
              SyscallFailsWithErrno(EINVAL));

  const std::vector<AclEntry> missing_mask = {
      UserObj(kPermRWX),
      User(TestNamedUid(2000), kPermRead),
      GroupObj(kPermRX),
      Other(kPermNone),
  };
  const std::vector<AclEntry> invalid_perm = {
      UserObj(0x08),
      GroupObj(kPermRead),
      Other(kPermNone),
  };
  EXPECT_THAT(SetAcl(file, kDefaultXattr, missing_mask), SyscallFailsWithErrno(EACCES));
  EXPECT_THAT(SetAcl(file, kDefaultXattr, invalid_perm), SyscallFailsWithErrno(EACCES));
  EXPECT_THAT(SetAcl(dir, kDefaultXattr, missing_mask), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(SetAcl(dir, kDefaultXattr, invalid_perm), SyscallFailsWithErrno(EINVAL));
}

TEST_P(PosixAclTest, MalformedPayloadsAndValidation) {
  std::string file = Path("validate_file");
  ASSERT_TRUE(CreateFile(file, 0644).is_valid());

  // Truncated headers (1, 2, 3 bytes) -> EINVAL.
  const uint8_t raw_hdr[4] = {2, 0, 0, 0};
  for (size_t len : {1u, 2u, 3u}) {
    EXPECT_THAT(setxattr(file.c_str(), kAccessXattr, raw_hdr, len, 0),
                SyscallFailsWithErrno(EINVAL));
  }

  // Unsupported versions -> EOPNOTSUPP.
  const std::vector<AclEntry> minimal = {UserObj(kPermRW), GroupObj(kPermRead), Other(kPermRead)};
  for (uint32_t bad_ver : {0u, 1u, 3u, 0xffffu}) {
    std::vector<uint8_t> payload = EncodeAcl(minimal, bad_ver);
    EXPECT_THAT(setxattr(file.c_str(), kAccessXattr, payload.data(), payload.size(), 0),
                SyscallFailsWithErrno(EOPNOTSUPP));
  }

  // Trailing non-multiple-of-8 bytes -> EINVAL.
  std::vector<uint8_t> trailing = EncodeAcl(minimal);
  trailing.push_back(0);
  EXPECT_THAT(setxattr(file.c_str(), kAccessXattr, trailing.data(), trailing.size(), 0),
              SyscallFailsWithErrno(EINVAL));

  const uid_t named_uid = TestNamedUid(2000);
  const gid_t named_gid = TestNamedGid(3000);

  // Invalid semantic combinations -> EINVAL.
  const std::vector<std::pair<const char*, std::vector<AclEntry>>> invalid_cases = {
      {"unknown_tag", {AclEntry{.tag = 0x99, .perm = kPermRead, .id = kUndefinedId}}},
      {"invalid_perm_bit", {UserObj(0x08), GroupObj(kPermRead), Other(kPermNone)}},
      {"invalid_perm_all_ones", {UserObj(0xffff), GroupObj(kPermRead), Other(kPermNone)}},
      {"missing_user_obj", {GroupObj(kPermRead), Other(kPermNone)}},
      {"missing_group_obj", {UserObj(kPermRW), Other(kPermNone)}},
      {"missing_other", {UserObj(kPermRW), GroupObj(kPermRead)}},
      {
          "named_user_without_mask",
          {UserObj(kPermRW), User(named_uid, kPermRead), GroupObj(kPermRead), Other(kPermNone)},
      },
      {
          "named_group_without_mask",
          {UserObj(kPermRW), GroupObj(kPermRead), Group(named_gid, kPermRead), Other(kPermNone)},
      },
      {
          "named_user_undefined_id",
          {
              UserObj(kPermRW),
              AclEntry{.tag = kTagUser, .perm = kPermRead, .id = kUndefinedId},
              GroupObj(kPermRead),
              Mask(kPermRead),
              Other(kPermNone),
          },
      },
      {
          "named_group_undefined_id",
          {
              UserObj(kPermRW),
              GroupObj(kPermRead),
              AclEntry{.tag = kTagGroup, .perm = kPermRead, .id = kUndefinedId},
              Mask(kPermRead),
              Other(kPermNone),
          },
      },
      {
          "duplicate_user_obj",
          {UserObj(kPermRW), UserObj(kPermRead), GroupObj(kPermRead), Other(kPermNone)},
      },
      {
          "duplicate_group_obj",
          {UserObj(kPermRW), GroupObj(kPermRead), GroupObj(kPermRead), Other(kPermNone)},
      },
      {
          "duplicate_mask",
          {UserObj(kPermRW), GroupObj(kPermRead), Mask(kPermRead), Mask(kPermRW), Other(kPermNone)},
      },
      {
          "duplicate_other",
          {UserObj(kPermRW), GroupObj(kPermRead), Other(kPermNone), Other(kPermRead)},
      },
      {"out_of_order_other_first", {Other(kPermNone), UserObj(kPermRW), GroupObj(kPermRead)}},
      {
          "out_of_order_group_before_group_obj",
          {
              UserObj(kPermRW),
              Group(named_gid, kPermRead),
              GroupObj(kPermRead),
              Mask(kPermRead),
              Other(kPermNone),
          },
      },
      {
          "out_of_order_mask_before_group_obj",
          {UserObj(kPermRW), Mask(kPermRead), GroupObj(kPermRead), Other(kPermNone)},
      },
      {
          "out_of_order_user_after_group_obj",
          {
              UserObj(kPermRW),
              GroupObj(kPermRead),
              User(named_uid, kPermRead),
              Mask(kPermRead),
              Other(kPermNone),
          },
      },
  };

  for (const auto& [label, entries] : invalid_cases) {
    SCOPED_TRACE(label);
    EXPECT_THAT(SetAcl(file, kAccessXattr, entries), SyscallFailsWithErrno(EINVAL));
  }

  // Original mode and absent ACL must be untouched.
  EXPECT_EQ(GetFileMode(file), 0644u);
  EXPECT_THAT(GetAcl(file, kAccessXattr), SyscallResultIsErrno(ENODATA));
}

TEST_P(PosixAclTest, AccessEnforcementAndPrecedence) {
  if (!CanSwitchUids() || !test_helper::HasCapabilityEffective(CAP_CHOWN) ||
      !test_helper::HasCapabilityEffective(CAP_FOWNER) ||
      !test_helper::HasCapabilityEffective(CAP_DAC_READ_SEARCH) ||
      !test_helper::HasCapabilityEffective(CAP_DAC_OVERRIDE)) {
    ASSERT_FALSE(test_helper::IsStarnix()) << "Starnix syscall test must support multi-UID "
                                              "switching and CHOWN/DAC/FOWNER capabilities.";
    GTEST_SKIP() << "Requires multi-UID switching and "
                    "CAP_CHOWN/CAP_FOWNER/CAP_DAC_READ_SEARCH/CAP_DAC_OVERRIDE.";
  }

  constexpr uid_t kOwnerUid = 2000;
  constexpr gid_t kOwnerGid = 2000;
  constexpr uid_t kNamedUserAllow = 2001;
  constexpr uid_t kNamedUserDeny = 2002;
  constexpr uid_t kGroupCallerUid = 2099;
  constexpr gid_t kGroupReadOnly = 3001;
  constexpr gid_t kGroupWriteOnly = 3002;
  constexpr gid_t kUnrelatedGid = 9999;

  std::string file = Path("enforce_file");
  {
    fbl::unique_fd fd = CreateFile(file, 0600);
    ASSERT_TRUE(fd.is_valid());
  }
  ASSERT_THAT(chown(file.c_str(), kOwnerUid, kOwnerGid), SyscallSucceeds());

  // Set ACL with Mask(R):
  // - Owner gets UserObj(W) only (unmasked, terminal; ignores User(kOwnerUid, RWX) and Other(RWX)).
  // - kNamedUserAllow gets RW & Mask(R) == R (terminal; ignores Other(RWX)).
  // - kNamedUserDeny gets None (terminal; ignores GroupObj and Other(RWX)).
  // - kOwnerGid gets RW & Mask(R) == R (no fallthrough to Other(RWX)).
  ASSERT_THAT(SetAcl(file, kAccessXattr,
                     {
                         UserObj(kPermWrite),
                         User(kOwnerUid, kPermRWX),
                         User(kNamedUserAllow, kPermRW),
                         User(kNamedUserDeny, kPermNone),
                         GroupObj(kPermRW),
                         Group(kGroupReadOnly, kPermRead),
                         Group(kGroupWriteOnly, kPermWrite),
                         Mask(kPermRead),
                         Other(kPermRWX),
                     }),
              SyscallSucceeds());

  test_helper::ForkHelper helper;

  // 1. Owner matches UserObj(W) terminally (exceeding Mask(R) and taking precedence over
  // User(owner, RWX) and Other(RWX)).
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kOwnerUid, kUnrelatedGid));
    EXPECT_THAT(access(file.c_str(), W_OK), SyscallSucceeds());
    EXPECT_THAT(access(file.c_str(), R_OK), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(access(file.c_str(), X_OK), SyscallFailsWithErrno(EACCES));
    fbl::unique_fd wfd(open(file.c_str(), O_WRONLY));
    EXPECT_TRUE(wfd.is_valid()) << strerror(errno);
    EXPECT_THAT(open(file.c_str(), O_RDONLY), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  // 2. Named user kNamedUserAllow is masked by Mask(R) and does not fall through to Other(RWX).
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kNamedUserAllow, kUnrelatedGid));
    EXPECT_THAT(access(file.c_str(), R_OK), SyscallSucceeds());
    EXPECT_THAT(access(file.c_str(), W_OK), SyscallFailsWithErrno(EACCES));
    fbl::unique_fd rfd(open(file.c_str(), O_RDONLY));
    EXPECT_TRUE(rfd.is_valid()) << strerror(errno);
    EXPECT_THAT(open(file.c_str(), O_WRONLY), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  // 3. Named user kNamedUserDeny is terminal even when belonging to GroupObj(RW) and Other(RWX).
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(
        SwitchToUnprivilegedUser(kNamedUserDeny, kOwnerGid, /*keep_caps=*/false, {kGroupReadOnly}));
    EXPECT_THAT(access(file.c_str(), R_OK), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(open(file.c_str(), O_RDONLY), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  // 4. GroupObj is masked by Mask(R) and does not fall through to Other(RWX).
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kGroupCallerUid, kOwnerGid));
    EXPECT_THAT(access(file.c_str(), R_OK), SyscallSucceeds());
    EXPECT_THAT(access(file.c_str(), W_OK), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(open(file.c_str(), O_WRONLY), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  // 5. Raise Mask to RW and verify non-unioning group semantics across supplementary groups.
  ASSERT_THAT(chmod(file.c_str(), 0467), SyscallSucceeds());
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kGroupCallerUid, kUnrelatedGid, /*keep_caps=*/false,
                                         {kGroupReadOnly, kGroupWriteOnly}));
    EXPECT_THAT(access(file.c_str(), R_OK), SyscallSucceeds());
    EXPECT_THAT(access(file.c_str(), W_OK), SyscallSucceeds());
    // Neither Group(3001, R) nor Group(3002, W) alone grants RW, and must not union or fall
    // through to Other(RWX).
    EXPECT_THAT(access(file.c_str(), R_OK | W_OK), SyscallFailsWithErrno(EACCES));
    fbl::unique_fd rfd(open(file.c_str(), O_RDONLY));
    EXPECT_TRUE(rfd.is_valid()) << strerror(errno);
    fbl::unique_fd wfd(open(file.c_str(), O_WRONLY));
    EXPECT_TRUE(wfd.is_valid()) << strerror(errno);
    EXPECT_THAT(open(file.c_str(), O_RDWR), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  // 5b. Matching GroupObj(None) on primary GID does not terminate group evaluation when a
  // supplementary Group entry grants the requested right, and still does not fall through to
  // Other(RWX) for rights no matching group entry grants.
  ASSERT_THAT(SetAcl(file, kAccessXattr,
                     {
                         UserObj(kPermRead),
                         GroupObj(kPermNone),
                         Group(kGroupReadOnly, kPermRead),
                         Mask(kPermRW),
                         Other(kPermRWX),
                     }),
              SyscallSucceeds());
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kGroupCallerUid, kOwnerGid, /*keep_caps=*/false,
                                         {kGroupReadOnly}));
    EXPECT_THAT(access(file.c_str(), R_OK), SyscallSucceeds());
    fbl::unique_fd rfd(open(file.c_str(), O_RDONLY));
    EXPECT_TRUE(rfd.is_valid()) << strerror(errno);
    EXPECT_THAT(access(file.c_str(), W_OK), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(open(file.c_str(), O_WRONLY), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  // 6. Unmatched caller uses Other(RWX) unmasked even when Mask is cleared to None.
  ASSERT_THAT(chmod(file.c_str(), 0407), SyscallSucceeds());
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kGroupCallerUid, kUnrelatedGid));
    EXPECT_THAT(access(file.c_str(), R_OK | W_OK | X_OK), SyscallSucceeds());
    fbl::unique_fd rwfd(open(file.c_str(), O_RDWR));
    EXPECT_TRUE(rwfd.is_valid()) << strerror(errno);
  });
  ASSERT_TRUE(helper.WaitForChildren());

  // 7. CAP_DAC_READ_SEARCH only bypasses read-only regular-file requests (`O_RDONLY`) and does not
  // combine with a partial ACL write grant, so `O_RDWR` fails with `EACCES`.
  ASSERT_THAT(SetAcl(file, kAccessXattr,
                     {
                         UserObj(kPermNone),
                         User(kNamedUserAllow, kPermWrite),
                         GroupObj(kPermNone),
                         Mask(kPermWrite),
                         Other(kPermNone),
                     }),
              SyscallSucceeds());
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kNamedUserAllow, kUnrelatedGid, /*keep_caps=*/true));
    ASSERT_NO_FATAL_FAILURE(KeepOnlyCapability(CAP_DAC_READ_SEARCH));
    ASSERT_TRUE(test_helper::HasCapabilityEffective(CAP_DAC_READ_SEARCH));
    ASSERT_FALSE(test_helper::HasCapabilityEffective(CAP_DAC_OVERRIDE));

    fbl::unique_fd rfd(open(file.c_str(), O_RDONLY));
    EXPECT_TRUE(rfd.is_valid()) << strerror(errno);
    fbl::unique_fd wfd(open(file.c_str(), O_WRONLY));
    EXPECT_TRUE(wfd.is_valid()) << strerror(errno);
    EXPECT_THAT(open(file.c_str(), O_RDWR), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  // Same CAP_DAC_READ_SEARCH for caller without write ACL grant: R ok, W/RW denied.
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kNamedUserDeny, kUnrelatedGid, /*keep_caps=*/true));
    ASSERT_NO_FATAL_FAILURE(KeepOnlyCapability(CAP_DAC_READ_SEARCH));
    fbl::unique_fd rfd(open(file.c_str(), O_RDONLY));
    EXPECT_TRUE(rfd.is_valid()) << strerror(errno);
    EXPECT_THAT(open(file.c_str(), O_WRONLY), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(open(file.c_str(), O_RDWR), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  // 8. CAP_DAC_OVERRIDE bypasses R/W on 0000 regular file, but X_OK still requires an exec bit.
  // Use `AT_EACCESS` because `access(2)` without `AT_EACCESS` drops capabilities for non-root ruid.
  ASSERT_THAT(chmod(file.c_str(), 0000), SyscallSucceeds());
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kNamedUserDeny, kUnrelatedGid, /*keep_caps=*/true));
    ASSERT_NO_FATAL_FAILURE(KeepOnlyCapability(CAP_DAC_OVERRIDE));
    fbl::unique_fd rwfd(open(file.c_str(), O_RDWR));
    EXPECT_TRUE(rwfd.is_valid()) << strerror(errno);
    EXPECT_THAT(faccessat(AT_FDCWD, file.c_str(), R_OK | W_OK, AT_EACCESS), SyscallSucceeds());
    EXPECT_THAT(faccessat(AT_FDCWD, file.c_str(), X_OK, AT_EACCESS), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  ASSERT_THAT(chmod(file.c_str(), 0100), SyscallSucceeds());
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kNamedUserDeny, kUnrelatedGid, /*keep_caps=*/true));
    ASSERT_NO_FATAL_FAILURE(KeepOnlyCapability(CAP_DAC_OVERRIDE));
    EXPECT_THAT(faccessat(AT_FDCWD, file.c_str(), X_OK, AT_EACCESS), SyscallSucceeds());
  });
  ASSERT_TRUE(helper.WaitForChildren());

  // 9. chown() dynamically rebinds UserObj and GroupObj to the new UID/GID while leaving named
  // User and Group entries tied to their explicit IDs.
  ASSERT_THAT(SetAcl(file, kAccessXattr,
                     {
                         UserObj(kPermRW),
                         User(kOwnerUid, kPermRead),
                         GroupObj(kPermRW),
                         Group(kGroupReadOnly, kPermRead),
                         Mask(kPermRead),
                         Other(kPermNone),
                     }),
              SyscallSucceeds());
  constexpr uid_t kNewOwnerUid = kNamedUserAllow;
  ASSERT_THAT(chown(file.c_str(), kNewOwnerUid, kOwnerGid), SyscallSucceeds());
  // New owner now receives UserObj(RW) unmasked even while Mask is R.
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kNewOwnerUid, kUnrelatedGid));
    EXPECT_THAT(access(file.c_str(), R_OK | W_OK), SyscallSucceeds());
  });
  ASSERT_TRUE(helper.WaitForChildren());
  // Former owner now matches User(kOwnerUid, R) & Mask(R) == R only.
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kOwnerUid, kUnrelatedGid));
    EXPECT_THAT(access(file.c_str(), R_OK), SyscallSucceeds());
    EXPECT_THAT(access(file.c_str(), W_OK), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  // Raise Mask to RW and rebind the owning GID: kNewOwnerGid gains GroupObj(RW), kGroupReadOnly
  // remains bound to Group(kGroupReadOnly, R), and former kOwnerGid falls through to Other(None).
  constexpr gid_t kNewOwnerGid = 3099;
  ASSERT_THAT(chmod(file.c_str(), 0660), SyscallSucceeds());
  ASSERT_THAT(chown(file.c_str(), static_cast<uid_t>(-1), kNewOwnerGid), SyscallSucceeds());
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kGroupCallerUid, kNewOwnerGid));
    EXPECT_THAT(access(file.c_str(), R_OK | W_OK), SyscallSucceeds());
  });
  ASSERT_TRUE(helper.WaitForChildren());
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kGroupCallerUid, kGroupReadOnly));
    EXPECT_THAT(access(file.c_str(), R_OK), SyscallSucceeds());
    EXPECT_THAT(access(file.c_str(), W_OK), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kGroupCallerUid, kOwnerGid));
    EXPECT_THAT(access(file.c_str(), R_OK), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(access(file.c_str(), W_OK), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_P(PosixAclTest, DirectoryAccessEnforcementAndCapDacReadSearch) {
  constexpr uid_t kOwnerUid = 2000;
  constexpr gid_t kOwnerGid = 2000;
  constexpr uid_t kDirListUid = 2010;
  constexpr uid_t kDirTraverseUid = 2011;
  constexpr uid_t kDirWriteTraverseUid = 2012;
  constexpr uid_t kDirWriteOnlyUid = 2013;
  constexpr gid_t kUnrelatedGid = 9999;

  DirAclFixture fixture;
  ASSERT_NO_FATAL_FAILURE(SetupDirectoryAccessFixture("enforce_dir", kOwnerUid, kOwnerGid,
                                                      {
                                                          UserObj(kPermNone),
                                                          User(kDirListUid, kPermRead),
                                                          User(kDirTraverseUid, kPermExec),
                                                          User(kDirWriteTraverseUid, kPermWX),
                                                          User(kDirWriteOnlyUid, kPermWrite),
                                                          GroupObj(kPermNone),
                                                          Mask(kPermRWX),
                                                          Other(kPermNone),
                                                      },
                                                      &fixture));
  if (IsSkipped()) {
    return;
  }

  const std::string& dir = fixture.dir;
  const std::string& existing = fixture.existing;
  test_helper::ForkHelper helper;

  // R_OK only: listing succeeds, lookup/traversal and entry creation fail.
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kDirListUid, kUnrelatedGid));
    EXPECT_THAT(access(dir.c_str(), R_OK), SyscallSucceeds());
    EXPECT_THAT(access(dir.c_str(), X_OK), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(access(dir.c_str(), W_OK), SyscallFailsWithErrno(EACCES));
    fbl::unique_fd dirfd(open(dir.c_str(), O_RDONLY | O_DIRECTORY));
    EXPECT_TRUE(dirfd.is_valid()) << strerror(errno);
    struct stat st{};
    EXPECT_THAT(stat(existing.c_str(), &st), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(open((dir + "/r_only_create").c_str(), O_CREAT | O_RDWR, 0600),
                SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  // X_OK only: lookup/traversal succeeds, listing and entry creation/unlink fail.
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kDirTraverseUid, kUnrelatedGid));
    EXPECT_THAT(access(dir.c_str(), X_OK), SyscallSucceeds());
    EXPECT_THAT(access(dir.c_str(), R_OK), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(access(dir.c_str(), W_OK), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(open(dir.c_str(), O_RDONLY | O_DIRECTORY), SyscallFailsWithErrno(EACCES));
    struct stat st{};
    EXPECT_THAT(stat(existing.c_str(), &st), SyscallSucceeds());
    EXPECT_THAT(open((dir + "/x_only_create").c_str(), O_CREAT | O_RDWR, 0600),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(unlink(existing.c_str()), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  // W_OK | X_OK: lookup/traversal and entry creation/unlink succeed, listing fails.
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kDirWriteTraverseUid, kUnrelatedGid));
    EXPECT_THAT(access(dir.c_str(), W_OK | X_OK), SyscallSucceeds());
    EXPECT_THAT(access(dir.c_str(), R_OK), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(open(dir.c_str(), O_RDONLY | O_DIRECTORY), SyscallFailsWithErrno(EACCES));
    struct stat st{};
    EXPECT_THAT(stat(existing.c_str(), &st), SyscallSucceeds());
    std::string created = dir + "/wx_created";
    fbl::unique_fd cfd(open(created.c_str(), O_CREAT | O_RDWR, 0600));
    ASSERT_TRUE(cfd.is_valid()) << strerror(errno);
    EXPECT_THAT(unlink(created.c_str()), SyscallSucceeds());
  });
  ASSERT_TRUE(helper.WaitForChildren());

  // CAP_DAC_READ_SEARCH with partial R-only ACL grant: bypasses R_OK and X_OK (listing and
  // lookup), while still rejecting W_OK, combined R_OK | W_OK, entry creation, and unlink.
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kDirListUid, kUnrelatedGid, /*keep_caps=*/true));
    ASSERT_NO_FATAL_FAILURE(KeepOnlyCapability(CAP_DAC_READ_SEARCH));
    EXPECT_THAT(faccessat(AT_FDCWD, dir.c_str(), R_OK, AT_EACCESS), SyscallSucceeds());
    EXPECT_THAT(faccessat(AT_FDCWD, dir.c_str(), X_OK, AT_EACCESS), SyscallSucceeds());
    EXPECT_THAT(faccessat(AT_FDCWD, dir.c_str(), R_OK | X_OK, AT_EACCESS), SyscallSucceeds());
    fbl::unique_fd dirfd(open(dir.c_str(), O_RDONLY | O_DIRECTORY));
    EXPECT_TRUE(dirfd.is_valid()) << strerror(errno);
    struct stat st{};
    EXPECT_THAT(stat(existing.c_str(), &st), SyscallSucceeds());
    EXPECT_THAT(faccessat(AT_FDCWD, dir.c_str(), W_OK, AT_EACCESS), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(faccessat(AT_FDCWD, dir.c_str(), R_OK | W_OK, AT_EACCESS),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(open((dir + "/cap_r_create").c_str(), O_CREAT | O_RDWR, 0600),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(unlink(existing.c_str()), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  // CAP_DAC_READ_SEARCH with partial W-only ACL grant: bypasses R_OK and X_OK, allows W_OK via
  // the ACL, and rejects combined R_OK | W_OK and W_OK | X_OK instead of combining partial ACL
  // bits with CAP_DAC_READ_SEARCH.
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kDirWriteOnlyUid, kUnrelatedGid, /*keep_caps=*/true));
    ASSERT_NO_FATAL_FAILURE(KeepOnlyCapability(CAP_DAC_READ_SEARCH));
    EXPECT_THAT(faccessat(AT_FDCWD, dir.c_str(), R_OK, AT_EACCESS), SyscallSucceeds());
    EXPECT_THAT(faccessat(AT_FDCWD, dir.c_str(), X_OK, AT_EACCESS), SyscallSucceeds());
    EXPECT_THAT(faccessat(AT_FDCWD, dir.c_str(), R_OK | X_OK, AT_EACCESS), SyscallSucceeds());
    EXPECT_THAT(faccessat(AT_FDCWD, dir.c_str(), W_OK, AT_EACCESS), SyscallSucceeds());
    fbl::unique_fd dirfd(open(dir.c_str(), O_RDONLY | O_DIRECTORY));
    EXPECT_TRUE(dirfd.is_valid()) << strerror(errno);
    struct stat st{};
    EXPECT_THAT(stat(existing.c_str(), &st), SyscallSucceeds());
    EXPECT_THAT(faccessat(AT_FDCWD, dir.c_str(), R_OK | W_OK, AT_EACCESS),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(faccessat(AT_FDCWD, dir.c_str(), W_OK | X_OK, AT_EACCESS),
                SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_P(PosixAclTest, DirectoryCreateUnlinkWriteOnlyWithCapDacReadSearch) {
  constexpr uid_t kOwnerUid = 2000;
  constexpr gid_t kOwnerGid = 2000;
  constexpr uid_t kDirWriteOnlyUid = 2013;
  constexpr gid_t kUnrelatedGid = 9999;

  DirAclFixture fixture;
  ASSERT_NO_FATAL_FAILURE(SetupDirectoryAccessFixture("write_only_cap_dir", kOwnerUid, kOwnerGid,
                                                      {
                                                          UserObj(kPermNone),
                                                          User(kDirWriteOnlyUid, kPermWrite),
                                                          GroupObj(kPermNone),
                                                          Mask(kPermRWX),
                                                          Other(kPermNone),
                                                      },
                                                      &fixture));
  if (IsSkipped()) {
    return;
  }

  // Under path_resolution(7) and capabilities(7), `open(..., O_CREAT)` and `unlink(...)` require
  // combined `W_OK | X_OK` permission on the parent directory, so a write-only ACL grant cannot
  // combine with `CAP_DAC_READ_SEARCH` to create or unlink entries.
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kDirWriteOnlyUid, kUnrelatedGid, /*keep_caps=*/true));
    ASSERT_NO_FATAL_FAILURE(KeepOnlyCapability(CAP_DAC_READ_SEARCH));
    EXPECT_THAT(open((fixture.dir + "/cap_w_create").c_str(), O_CREAT | O_RDWR, 0600),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(unlink(fixture.existing.c_str()), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_P(PosixAclTest, ChmodSyncsMaskAndPreservesNamedAndDefaultEntries) {
  std::string file = Path("chmod_file");
  fbl::unique_fd fd = CreateFile(file, 0644);
  ASSERT_TRUE(fd.is_valid());

  // chmod on a file without an ACL does not synthesize an ACL xattr.
  ASSERT_THAT(chmod(file.c_str(), 0600), SyscallSucceeds());
  EXPECT_THAT(GetAcl(file, kAccessXattr), SyscallResultIsErrno(ENODATA));

  const uid_t named_uid = TestNamedUid(2001);
  const gid_t named_gid = TestNamedGid(3001);
  const std::vector<AclEntry> initial_acl = {
      UserObj(kPermRWX), User(named_uid, kPermRWX), GroupObj(kPermRead), Group(named_gid, kPermRW),
      Mask(kPermRWX),    Other(kPermRead),
  };
  ASSERT_THAT(SetAcl(file, kAccessXattr, initial_acl), SyscallSucceeds());

  // chmod updates UserObj, Mask, Other while preserving User, GroupObj, and Group.
  ASSERT_THAT(chmod(file.c_str(), 0640), SyscallSucceeds());
  EXPECT_THAT(GetAcl(file, kAccessXattr), SyscallResultIsOk(std::vector<AclEntry>{
                                              UserObj(kPermRW),
                                              User(named_uid, kPermRWX),
                                              GroupObj(kPermRead),
                                              Group(named_gid, kPermRW),
                                              Mask(kPermRead),
                                              Other(kPermNone),
                                          }));

  ASSERT_THAT(fchmod(fd.get(), 0751), SyscallSucceeds());
  EXPECT_THAT(FGetAcl(fd.get(), kAccessXattr), SyscallResultIsOk(std::vector<AclEntry>{
                                                   UserObj(kPermRWX),
                                                   User(named_uid, kPermRWX),
                                                   GroupObj(kPermRead),
                                                   Group(named_gid, kPermRW),
                                                   Mask(kPermRX),
                                                   Other(kPermExec),
                                               }));

  // On a directory, chmod updates the access ACL and leaves the default ACL untouched.
  std::string dir = Path("chmod_dir");
  ASSERT_NO_FATAL_FAILURE(CreateDir(dir, 0755));
  ASSERT_THAT(SetAcl(dir, kAccessXattr, initial_acl), SyscallSucceeds());
  ASSERT_THAT(SetAcl(dir, kDefaultXattr, initial_acl), SyscallSucceeds());

  ASSERT_THAT(chmod(dir.c_str(), 0700), SyscallSucceeds());
  EXPECT_THAT(GetAcl(dir, kAccessXattr), SyscallResultIsOk(std::vector<AclEntry>{
                                             UserObj(kPermRWX),
                                             User(named_uid, kPermRWX),
                                             GroupObj(kPermRead),
                                             Group(named_gid, kPermRW),
                                             Mask(kPermNone),
                                             Other(kPermNone),
                                         }));
  EXPECT_THAT(GetAcl(dir, kDefaultXattr), SyscallResultIsOk(initial_acl));
}

TEST_P(PosixAclTest, DefaultAclInheritanceAllCreatePathsAndBindOrdering) {
  std::string ext_dir = Path("inherit_ext_dir");
  ASSERT_NO_FATAL_FAILURE(CreateDir(ext_dir, 0777));

  const uid_t named_uid = TestNamedUid(2001);
  const std::vector<AclEntry> ext_default = {
      UserObj(kPermRWX), User(named_uid, kPermRWX), GroupObj(kPermRX),
      Mask(kPermRWX),    Other(kPermNone),
  };
  ASSERT_THAT(SetAcl(ext_dir, kDefaultXattr, ext_default), SyscallSucceeds());

  // 1. Extended default ACL suppresses umask(0077) for open(O_CREAT), mkdir, mkfifo, and
  // O_TMPFILE.
  {
    ScopedUmask guard(0077);

    std::string reg = ext_dir + "/reg";
    fbl::unique_fd reg_fd(open(reg.c_str(), O_CREAT | O_EXCL | O_RDWR, 0666));
    ASSERT_TRUE(reg_fd.is_valid()) << strerror(errno);
    EXPECT_EQ(GetFdMode(reg_fd.get()), 0660u);
    const std::vector<AclEntry> expected_reg_acl = {
        UserObj(kPermRW), User(named_uid, kPermRWX), GroupObj(kPermRX),
        Mask(kPermRW),    Other(kPermNone),
    };
    EXPECT_THAT(FGetAcl(reg_fd.get(), kAccessXattr), SyscallResultIsOk(expected_reg_acl));
    EXPECT_THAT(FGetAcl(reg_fd.get(), kDefaultXattr), SyscallResultIsErrno(ENODATA));

    std::string sub = ext_dir + "/sub";
    ASSERT_THAT(mkdir(sub.c_str(), 0777), SyscallSucceeds());
    EXPECT_EQ(GetFileMode(sub), 0770u);
    EXPECT_THAT(GetAcl(sub, kAccessXattr), SyscallResultIsOk(ext_default));
    EXPECT_THAT(GetAcl(sub, kDefaultXattr), SyscallResultIsOk(ext_default));

    // Narrower creation mode (0700) restricts the child's mode and access ACL Mask to None while
    // copying ext_default verbatim into the child's default ACL without intersecting 0700.
    std::string sub_narrow = ext_dir + "/sub_narrow";
    ASSERT_THAT(mkdir(sub_narrow.c_str(), 0700), SyscallSucceeds());
    EXPECT_EQ(GetFileMode(sub_narrow), 0700u);
    EXPECT_THAT(GetAcl(sub_narrow, kAccessXattr), SyscallResultIsOk(std::vector<AclEntry>{
                                                      UserObj(kPermRWX),
                                                      User(named_uid, kPermRWX),
                                                      GroupObj(kPermRX),
                                                      Mask(kPermNone),
                                                      Other(kPermNone),
                                                  }));
    EXPECT_THAT(GetAcl(sub_narrow, kDefaultXattr), SyscallResultIsOk(ext_default));

    std::string fifo = ext_dir + "/fifo";
    ASSERT_THAT(mkfifo(fifo.c_str(), 0666), SyscallSucceeds());
    EXPECT_EQ(GetFileMode(fifo), 0660u);
    EXPECT_THAT(GetAcl(fifo, kAccessXattr), SyscallResultIsOk(expected_reg_acl));
    EXPECT_THAT(GetAcl(fifo, kDefaultXattr), SyscallResultIsErrno(ENODATA));

    fbl::unique_fd tmp_fd(open(ext_dir.c_str(), O_TMPFILE | O_RDWR, 0666));
    ASSERT_TRUE(tmp_fd.is_valid()) << strerror(errno);
    EXPECT_EQ(GetFdMode(tmp_fd.get()), 0660u);
    EXPECT_THAT(FGetAcl(tmp_fd.get(), kAccessXattr), SyscallResultIsOk(expected_reg_acl));
    EXPECT_THAT(FGetAcl(tmp_fd.get(), kDefaultXattr), SyscallResultIsErrno(ENODATA));

    std::string sym = ext_dir + "/sym";
    ASSERT_THAT(symlink("reg", sym.c_str()), SyscallSucceeds());
    EXPECT_EQ(GetFileMode(sym), 0777u);
    char buf[32];
    EXPECT_THAT(lgetxattr(sym.c_str(), kAccessXattr, buf, sizeof(buf)),
                SyscallFailsWithErrno(EOPNOTSUPP));
    auto sym_xattrs = LListXattrs(sym);
    ASSERT_THAT(sym_xattrs, SyscallResultIsOk());
    EXPECT_THAT(sym_xattrs.value(), Not(Contains(kAccessXattr)));
    EXPECT_THAT(sym_xattrs.value(), Not(Contains(kDefaultXattr)));
  }

  // 2. Unlike open(O_CREAT)/mkdir/mkfifo, Linux `bind(2)` for AF_UNIX sockets applies the process
  // umask to the socket's initial mode (0777) before inheriting the parent's default ACL.
  std::string sock_dir = Path("inherit_sock_dir");
  ASSERT_NO_FATAL_FAILURE(CreateDir(sock_dir, 0777));
  const std::vector<AclEntry> sock_default = {
      UserObj(kPermRWX), User(named_uid, kPermRWX), GroupObj(kPermRWX),
      Mask(kPermRWX),    Other(kPermNone),
  };
  ASSERT_THAT(SetAcl(sock_dir, kDefaultXattr, sock_default), SyscallSucceeds());

  {
    ScopedUmask guard(0077);
    std::string sock_path = sock_dir + "/s077";
    fbl::unique_fd sock = BindUnixSocket(sock_path);
    ASSERT_TRUE(sock.is_valid()) << strerror(errno);
    // 0777 & ~0077 == 0700, intersected with default ACL -> Mask becomes None, mode 0700.
    EXPECT_EQ(GetFileMode(sock_path), 0700u);
    EXPECT_THAT(GetAcl(sock_path, kAccessXattr), SyscallResultIsOk(std::vector<AclEntry>{
                                                     UserObj(kPermRWX),
                                                     User(named_uid, kPermRWX),
                                                     GroupObj(kPermRWX),
                                                     Mask(kPermNone),
                                                     Other(kPermNone),
                                                 }));
  }

  {
    ScopedUmask guard(0022);
    std::string sock_path = sock_dir + "/s022";
    fbl::unique_fd sock = BindUnixSocket(sock_path);
    ASSERT_TRUE(sock.is_valid()) << strerror(errno);
    // 0777 & ~0022 == 0755, intersected with default ACL (Other=None) -> Mask=RX, mode 0750.
    EXPECT_EQ(GetFileMode(sock_path), 0750u);
    EXPECT_THAT(GetAcl(sock_path, kAccessXattr), SyscallResultIsOk(std::vector<AclEntry>{
                                                     UserObj(kPermRWX),
                                                     User(named_uid, kPermRWX),
                                                     GroupObj(kPermRWX),
                                                     Mask(kPermRX),
                                                     Other(kPermNone),
                                                 }));
  }

  // 3. Minimal default ACL suppresses umask, stores NO access ACL xattr, and still propagates
  // default ACL to child directories.
  std::string min_dir = Path("inherit_min_dir");
  ASSERT_NO_FATAL_FAILURE(CreateDir(min_dir, 0777));
  const std::vector<AclEntry> min_default = {
      UserObj(kPermRWX),
      GroupObj(kPermRX),
      Other(kPermNone),
  };
  ASSERT_THAT(SetAcl(min_dir, kDefaultXattr, min_default), SyscallSucceeds());
  {
    ScopedUmask guard(0077);
    std::string reg = min_dir + "/reg";
    fbl::unique_fd fd(open(reg.c_str(), O_CREAT | O_EXCL | O_RDWR, 0666));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);
    EXPECT_EQ(GetFdMode(fd.get()), 0640u);
    EXPECT_THAT(FGetAcl(fd.get(), kAccessXattr), SyscallResultIsErrno(ENODATA));
    EXPECT_THAT(FGetAcl(fd.get(), kDefaultXattr), SyscallResultIsErrno(ENODATA));

    std::string sub = min_dir + "/sub";
    ASSERT_THAT(mkdir(sub.c_str(), 0777), SyscallSucceeds());
    EXPECT_EQ(GetFileMode(sub), 0750u);
    EXPECT_THAT(GetAcl(sub, kAccessXattr), SyscallResultIsErrno(ENODATA));
    EXPECT_THAT(GetAcl(sub, kDefaultXattr), SyscallResultIsOk(min_default));

    std::string sub_narrow = min_dir + "/sub_narrow";
    ASSERT_THAT(mkdir(sub_narrow.c_str(), 0700), SyscallSucceeds());
    EXPECT_EQ(GetFileMode(sub_narrow), 0700u);
    EXPECT_THAT(GetAcl(sub_narrow, kAccessXattr), SyscallResultIsErrno(ENODATA));
    EXPECT_THAT(GetAcl(sub_narrow, kDefaultXattr), SyscallResultIsOk(min_default));
  }

  // 4. Parent with no default ACL applies umask normally and leaves ACLs absent.
  std::string plain_dir = Path("inherit_plain_dir");
  ASSERT_NO_FATAL_FAILURE(CreateDir(plain_dir, 0777));
  {
    ScopedUmask guard(0027);
    std::string reg = plain_dir + "/reg";
    fbl::unique_fd fd(open(reg.c_str(), O_CREAT | O_EXCL | O_RDWR, 0666));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);
    EXPECT_EQ(GetFdMode(fd.get()), 0640u);
    EXPECT_THAT(FGetAcl(fd.get(), kAccessXattr), SyscallResultIsErrno(ENODATA));
  }
}

TEST(TmpfsPosixAclMountTest, RejectsAclAndNoaclMountOptions) {
  if (!test_helper::HasSysAdmin()) {
    ASSERT_FALSE(test_helper::IsStarnix()) << "Starnix syscall test must run with CAP_SYS_ADMIN.";
    GTEST_SKIP() << "Requires CAP_SYS_ADMIN to mount tmpfs.";
  }

  test_helper::ScopedTempDir temp_dir;
  ASSERT_FALSE(temp_dir.path().empty());
  std::string mount_dir = temp_dir.path() + "/mount";
  ASSERT_THAT(mkdir(mount_dir.c_str(), 0755), SyscallSucceeds());

  for (const char* opt : {"acl", "noacl", "acl=1", "noacl=1", "acl,noacl"}) {
    SCOPED_TRACE(opt);
    auto res = test_helper::ScopedMount::Mount("none", mount_dir, "tmpfs", 0, opt);
    EXPECT_THAT(res, SyscallResultIsErrno(EINVAL));
  }
}

INSTANTIATE_TEST_SUITE_P(PosixAcl, PosixAclTest, ::testing::Values("tmpfs"),
                         [](const testing::TestParamInfo<std::string_view>& info) {
                           return std::string(info.param);
                         });

}  // namespace
