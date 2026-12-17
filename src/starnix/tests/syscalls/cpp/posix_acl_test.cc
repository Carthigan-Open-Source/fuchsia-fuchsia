// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <errno.h>
#include <fcntl.h>
#include <lib/fit/defer.h>
#include <stdio.h>
#include <sys/mount.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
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
#include <linux/memfd.h>
#include <linux/posix_acl_xattr.h>

// Must be included after <linux/*.h> to avoid conflicts between Bionic UAPI and glibc headers.
#include <fbl/unique_fd.h>
#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/lib/files/directory.h"
#include "src/lib/files/path.h"
#include "src/starnix/tests/syscalls/cpp/capabilities_helper.h"
#include "src/starnix/tests/syscalls/cpp/posix_acl_helper.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

#ifndef MFD_ALLOW_SEALING
#define MFD_ALLOW_SEALING 0x0002U
#endif

#ifndef MFD_NOEXEC_SEAL
#define MFD_NOEXEC_SEAL 0x0008U
#endif

#ifndef MFD_EXEC
#define MFD_EXEC 0x0010U
#endif

#ifndef F_ADD_SEALS
#define F_ADD_SEALS 1033
#endif

#ifndef F_GET_SEALS
#define F_GET_SEALS 1034
#endif

#ifndef F_SEAL_EXEC
#define F_SEAL_EXEC 0x0020
#endif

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

int ConnectUnixSocket(int fd, const std::string& socket_path) {
  return RunWithSocketAddr(socket_path, [&](const struct sockaddr_un& addr) {
    return connect(fd, reinterpret_cast<const struct sockaddr*>(&addr), sizeof(addr));
  });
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

    if (GetParam() == "fxfs" && !test_helper::IsStarnix()) {
      GTEST_SKIP() << "Fxfs is only available on Starnix.";
    }

    ASSERT_FALSE(temp_dir_.path().empty());
    ASSERT_THAT(chmod(temp_dir_.path().c_str(), 0755), SyscallSucceeds());

    std::string mount_dir = temp_dir_.path() + "/mount";
    auto mount_result = MountTestFs(mount_dir, "main");
    ASSERT_THAT(mount_result, SyscallResultIsOk()) << "Failed to mount " << GetParam();
    scoped_mount_ = std::move(mount_result.value());
    ASSERT_THAT(chmod(mount_dir.c_str(), 0755), SyscallSucceeds());
    base_dir_ = std::move(mount_dir);
  }

  // RAII mount wrapper that removes created files and subdirectories through `mount_dir_` before
  // unmounting (needed on `fxfs`/`remotefs`, whose Fuchsia component storage root is separate from
  // Linux `/data`).
  class ScopedTestMount {
   public:
    ScopedTestMount() = default;
    ScopedTestMount(test_helper::ScopedMount mount, std::string mount_dir)
        : mount_(std::move(mount)), mount_dir_(std::move(mount_dir)) {}
    ScopedTestMount(const ScopedTestMount&) = delete;
    ScopedTestMount& operator=(const ScopedTestMount&) = delete;
    ScopedTestMount(ScopedTestMount&& other) noexcept
        : mount_(std::move(other.mount_)), mount_dir_(std::move(other.mount_dir_)) {
      other.mount_dir_.clear();
    }
    ScopedTestMount& operator=(ScopedTestMount&& other) noexcept {
      if (this != &other) {
        Unmount();
        mount_ = std::move(other.mount_);
        mount_dir_ = std::move(other.mount_dir_);
        other.mount_dir_.clear();
      }
      return *this;
    }
    ~ScopedTestMount() { Unmount(); }

    void Unmount() {
      if (!mount_dir_.empty()) {
        std::vector<std::string> entries;
        if (files::ReadDirContents(mount_dir_, &entries)) {
          for (const std::string& entry : entries) {
            if (entry == "." || entry == "..") {
              continue;
            }
            const std::string child = mount_dir_ + "/" + entry;
            EXPECT_TRUE(files::DeletePath(child, /*recursive=*/true))
                << "Failed to clean up " << child << ": " << strerror(errno);
          }
        } else {
          ADD_FAILURE() << "Failed to read mount directory " << mount_dir_ << ": "
                        << strerror(errno);
        }
        mount_dir_.clear();
      }
      mount_.Unmount();
    }

   private:
    test_helper::ScopedMount mount_;
    std::string mount_dir_;
  };

  void TearDown() override { scoped_mount_.Unmount(); }

  fit::result<int, ScopedTestMount> MountTestFs(const std::string& mount_dir,
                                                std::string_view suffix) {
    std::string fs_type(GetParam());
    std::string source = "none";
    std::string mount_fs_type = fs_type;
    if (fs_type == "fxfs") {
      // Mount a per-test subdirectory under `/data` rather than bare `/data` so each test stays
      // isolated from bare storage roots and concurrent test batches.
      source =
          "/data/posix_acl_" + files::GetBaseName(temp_dir_.path()) + "_" + std::string(suffix);
      mount_fs_type = "remotefs";
    }
    auto result =
        test_helper::ScopedMount::CreateDirAndMount(source, mount_dir, mount_fs_type, 0, nullptr);
    if (result.is_error()) {
      return result.take_error();
    }
    return fit::ok(ScopedTestMount(std::move(result.value()), mount_dir));
  }

  const std::string& temp_dir() const { return temp_dir_.path(); }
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
  ScopedTestMount scoped_mount_;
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

  // 6b. When S_IRWXG is 0 (`chmod(0404)` -> Mask is None while Other is Read), Linux skips
  // `check_acl()` and evaluates owner/group(0)/other mode bits: a named user with ACL_USER(RW)
  // opens `O_RDONLY` via Other(Read) and fails `O_WRONLY` with `EACCES`, while a file-group
  // caller uses empty group bits (`EACCES`). Restoring any S_IRWXG bit (`chmod(0414)`, Mask(X))
  // re-enables ACL evaluation so the named user fails `O_RDONLY` with `EACCES`.
  ASSERT_THAT(SetAcl(file, kAccessXattr,
                     {
                         UserObj(kPermRW),
                         User(kNamedUserAllow, kPermRW),
                         GroupObj(kPermRead),
                         Mask(kPermRW),
                         Other(kPermNone),
                     }),
              SyscallSucceeds());
  ASSERT_THAT(chmod(file.c_str(), 0404), SyscallSucceeds());
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kNamedUserAllow, kUnrelatedGid));
    fbl::unique_fd rfd(open(file.c_str(), O_RDONLY));
    EXPECT_TRUE(rfd.is_valid()) << strerror(errno);
    EXPECT_THAT(open(file.c_str(), O_WRONLY), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kGroupCallerUid, kOwnerGid));
    EXPECT_THAT(open(file.c_str(), O_RDONLY), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  ASSERT_THAT(chmod(file.c_str(), 0414), SyscallSucceeds());
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kNamedUserAllow, kUnrelatedGid));
    EXPECT_THAT(open(file.c_str(), O_RDONLY), SyscallFailsWithErrno(EACCES));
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

TEST_P(PosixAclTest, AndroidWorkProfileDownloadManagerWorkflow) {
  constexpr uid_t kDownloadManagerUid = 10100;
  constexpr gid_t kDownloadManagerGid = 10100;
  constexpr uid_t kPersonalAppUid = 10200;
  constexpr gid_t kPersonalAppGid = 10200;
  constexpr uid_t kWorkProfileAppUid = 1010200;
  constexpr gid_t kWorkProfileAppGid = 1010200;
  constexpr gid_t kMediaRwGid = 1078;
  constexpr uid_t kUnrelatedAppUid = 10300;
  constexpr gid_t kUnrelatedAppGid = 10300;

  if (!CanSwitchUids(kWorkProfileAppUid) || !test_helper::HasCapabilityEffective(CAP_CHOWN) ||
      !test_helper::HasCapabilityEffective(CAP_FOWNER) ||
      !test_helper::HasCapabilityEffective(CAP_DAC_READ_SEARCH)) {
    ASSERT_FALSE(test_helper::IsStarnix())
        << "Starnix syscall test must support multi-UID switching and "
           "CHOWN/FOWNER/DAC_READ_SEARCH.";
    GTEST_SKIP() << "Requires multi-UID switching up to kWorkProfileAppUid and "
                    "CAP_CHOWN/CAP_FOWNER/CAP_DAC_READ_SEARCH.";
  }

  std::string downloads = Path("downloads");
  ASSERT_NO_FATAL_FAILURE(CreateDir(downloads, 0700));
  ASSERT_THAT(chown(downloads.c_str(), kDownloadManagerUid, kDownloadManagerGid),
              SyscallSucceeds());

  const std::vector<AclEntry> downloads_access_acl = {
      UserObj(kPermRWX),   User(kPersonalAppUid, kPermRWX),
      GroupObj(kPermNone), Group(kMediaRwGid, kPermRWX),
      Mask(kPermRWX),      Other(kPermExec),
  };
  const std::vector<AclEntry> shared_acl = {
      UserObj(kPermRWX),   User(kPersonalAppUid, kPermRWX),
      GroupObj(kPermNone), Group(kMediaRwGid, kPermRWX),
      Mask(kPermRWX),      Other(kPermNone),
  };
  ASSERT_THAT(SetAcl(downloads, kAccessXattr, downloads_access_acl), SyscallSucceeds());
  ASSERT_THAT(SetAcl(downloads, kDefaultXattr, shared_acl), SyscallSucceeds());

  std::string work_subdir = downloads + "/work";
  std::string report_file = work_subdir + "/report.pdf";

  // DownloadManager creates subdir and file under restrictive umask(0077); default ACL must
  // suppress umask and propagate cross-profile sharing automatically.
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kDownloadManagerUid, kDownloadManagerGid));
    ScopedUmask guard(0077);
    ASSERT_THAT(mkdir(work_subdir.c_str(), 0777), SyscallSucceeds());
    fbl::unique_fd fd(open(report_file.c_str(), O_CREAT | O_EXCL | O_RDWR, 0666));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);
    const char payload[] = "work-report";
    ASSERT_THAT(write(fd.get(), payload, sizeof(payload)),
                SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(payload))));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  EXPECT_EQ(GetFileMode(work_subdir), 0770u);
  EXPECT_EQ(GetFileMode(report_file), 0660u);
  EXPECT_THAT(GetAcl(work_subdir, kDefaultXattr), SyscallResultIsOk(shared_acl));
  EXPECT_THAT(GetAcl(report_file, kDefaultXattr), SyscallResultIsErrno(ENODATA));

  auto expect_open = [&](const char* phase, uid_t uid, gid_t gid, std::vector<gid_t> groups,
                         int flags, int expected_errno) {
    SCOPED_TRACE(phase);
    SCOPED_TRACE(uid);
    helper.RunInForkedProcess([&, uid, gid, groups = std::move(groups), flags, expected_errno] {
      ASSERT_TRUE(SwitchToUnprivilegedUser(uid, gid, /*keep_caps=*/false, groups));
      if (expected_errno == 0) {
        fbl::unique_fd fd(open(report_file.c_str(), flags));
        EXPECT_TRUE(fd.is_valid()) << strerror(errno);
      } else {
        EXPECT_THAT(open(report_file.c_str(), flags), SyscallFailsWithErrno(expected_errno));
      }
    });
    ASSERT_TRUE(helper.WaitForChildren());
  };

  // PersonalApp (named UID) and WorkProfileApp (supplementary media_rw GID) can read/write;
  // UnrelatedApp is denied.
  ASSERT_NO_FATAL_FAILURE(expect_open("initial", kPersonalAppUid, kPersonalAppGid, {}, O_RDWR, 0));
  ASSERT_NO_FATAL_FAILURE(
      expect_open("initial", kWorkProfileAppUid, kWorkProfileAppGid, {kMediaRwGid}, O_RDWR, 0));

  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kUnrelatedAppUid, kUnrelatedAppGid));
    EXPECT_THAT(access(work_subdir.c_str(), R_OK | X_OK), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(open(report_file.c_str(), O_RDONLY), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  // chmod 0600 masks off all named/group entries while preserving owner access; chmod 0660
  // restores access.
  ASSERT_THAT(chmod(report_file.c_str(), 0600), SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(
      expect_open("chmod_0600", kDownloadManagerUid, kDownloadManagerGid, {}, O_RDWR, 0));
  ASSERT_NO_FATAL_FAILURE(
      expect_open("chmod_0600", kPersonalAppUid, kPersonalAppGid, {}, O_RDONLY, EACCES));
  ASSERT_NO_FATAL_FAILURE(expect_open("chmod_0600", kWorkProfileAppUid, kWorkProfileAppGid,
                                      {kMediaRwGid}, O_RDONLY, EACCES));

  ASSERT_THAT(chmod(report_file.c_str(), 0660), SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(
      expect_open("chmod_0660", kPersonalAppUid, kPersonalAppGid, {}, O_RDWR, 0));
  ASSERT_NO_FATAL_FAILURE(
      expect_open("chmod_0660", kWorkProfileAppUid, kWorkProfileAppGid, {kMediaRwGid}, O_RDWR, 0));
}

TEST_P(PosixAclTest, OwnershipCapFownerAndSetgidClearing) {
  if (!CanSwitchUids() || !test_helper::HasCapabilityEffective(CAP_CHOWN) ||
      !test_helper::HasCapabilityEffective(CAP_FOWNER) ||
      !test_helper::HasCapabilityEffective(CAP_FSETID)) {
    ASSERT_FALSE(test_helper::IsStarnix())
        << "Starnix syscall test must support multi-UID switching and CAP_CHOWN/CAP_FOWNER/"
           "CAP_FSETID.";
    GTEST_SKIP() << "Requires multi-UID switching and CAP_CHOWN/CAP_FOWNER/CAP_FSETID.";
  }

  constexpr uid_t kOwnerUid = 2000;
  constexpr gid_t kFileGid = 3000;
  constexpr uid_t kOtherUid = 2001;
  constexpr gid_t kOtherGid = 3001;

  std::string file = Path("sgid_file");
  {
    fbl::unique_fd fd = CreateFile(file, 0660);
    ASSERT_TRUE(fd.is_valid());
  }
  ASSERT_THAT(chown(file.c_str(), kOwnerUid, kFileGid), SyscallSucceeds());
  ASSERT_THAT(chmod(file.c_str(), S_ISGID | 0660), SyscallSucceeds());
  ASSERT_EQ(GetFileMode(file), static_cast<mode_t>(S_ISGID | 0660));

  const std::vector<AclEntry> valid_acl = {
      UserObj(kPermRW), User(kOtherUid, kPermRead), GroupObj(kPermRW),
      Mask(kPermRW),    Other(kPermNone),
  };
  const std::vector<AclEntry> minimal_acl = {
      UserObj(kPermRW),
      GroupObj(kPermRW),
      Other(kPermNone),
  };
  const std::vector<AclEntry> valid_dir_acl = {
      UserObj(kPermRWX), User(kOtherUid, kPermRead), GroupObj(kPermRWX),
      Mask(kPermRWX),    Other(kPermNone),
  };
  const std::vector<uint8_t> header_only = EncodeAcl({});

  test_helper::ForkHelper helper;

  // Non-owner without CAP_FOWNER gets EPERM for access ACL, while on a non-directory Linux checks
  // `!S_ISDIR` before ownership (EACCES for non-empty default ACL, success for empty/header-only/
  // remove), and malformed payloads still fail with EINVAL first.
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kOtherUid, kOtherGid));
    EXPECT_THAT(SetAcl(file, kAccessXattr, valid_acl), SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(removexattr(file.c_str(), kAccessXattr), SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(SetAcl(file, kDefaultXattr, valid_acl), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(setxattr(file.c_str(), kDefaultXattr, header_only.data(), header_only.size(), 0),
                SyscallSucceeds());
    EXPECT_THAT(setxattr(file.c_str(), kDefaultXattr, "", 0, 0), SyscallSucceeds());
    EXPECT_THAT(removexattr(file.c_str(), kDefaultXattr), SyscallSucceeds());

    const uint8_t truncated[2] = {2, 0};
    EXPECT_THAT(setxattr(file.c_str(), kDefaultXattr, truncated, sizeof(truncated), 0),
                SyscallFailsWithErrno(EINVAL));
  });
  ASSERT_TRUE(helper.WaitForChildren());
  EXPECT_EQ(GetFileMode(file), static_cast<mode_t>(S_ISGID | 0660));

  // Non-owner WITH CAP_FOWNER (and without CAP_FSETID, not in kFileGid) succeeds and clears
  // S_ISGID.
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kOtherUid, kOtherGid, /*keep_caps=*/true));
    ASSERT_NO_FATAL_FAILURE(KeepOnlyCapability(CAP_FOWNER));
    ASSERT_THAT(SetAcl(file, kAccessXattr, valid_acl), SyscallSucceeds());
  });
  ASSERT_TRUE(helper.WaitForChildren());
  EXPECT_EQ(GetFileMode(file), 0660u);

  // Owner NOT in kFileGid and lacking CAP_FSETID clears S_ISGID on access ACL update.
  ASSERT_THAT(chmod(file.c_str(), S_ISGID | 0660), SyscallSucceeds());
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kOwnerUid, kOtherGid));
    ASSERT_THAT(SetAcl(file, kAccessXattr, valid_acl), SyscallSucceeds());
  });
  ASSERT_TRUE(helper.WaitForChildren());
  EXPECT_EQ(GetFileMode(file), 0660u);

  // Setting a minimal access ACL as owner outside kFileGid still clears S_ISGID (CVE-2016-7097).
  ASSERT_THAT(chmod(file.c_str(), S_ISGID | 0660), SyscallSucceeds());
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kOwnerUid, kOtherGid));
    ASSERT_THAT(SetAcl(file, kAccessXattr, minimal_acl), SyscallSucceeds());
  });
  ASSERT_TRUE(helper.WaitForChildren());
  EXPECT_EQ(GetFileMode(file), 0660u);
  EXPECT_THAT(GetAcl(file, kAccessXattr), SyscallResultIsErrno(ENODATA));

  // Owner IN supplementary group kFileGid preserves S_ISGID without CAP_FSETID.
  ASSERT_THAT(chmod(file.c_str(), S_ISGID | 0660), SyscallSucceeds());
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kOwnerUid, kOtherGid, /*keep_caps=*/false, {kFileGid}));
    ASSERT_THAT(SetAcl(file, kAccessXattr, valid_acl), SyscallSucceeds());
  });
  ASSERT_TRUE(helper.WaitForChildren());
  EXPECT_EQ(GetFileMode(file), static_cast<mode_t>(S_ISGID | 0660));

  // Owner NOT in kFileGid WITH CAP_FSETID preserves S_ISGID.
  ASSERT_THAT(chmod(file.c_str(), S_ISGID | 0660), SyscallSucceeds());
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kOwnerUid, kOtherGid, /*keep_caps=*/true));
    ASSERT_NO_FATAL_FAILURE(KeepOnlyCapability(CAP_FSETID));
    ASSERT_THAT(SetAcl(file, kAccessXattr, valid_acl), SyscallSucceeds());
  });
  ASSERT_TRUE(helper.WaitForChildren());
  EXPECT_EQ(GetFileMode(file), static_cast<mode_t>(S_ISGID | 0660));

  // Setting a default ACL on a setgid directory preserves S_ISGID even when owner is not in group.
  std::string sgid_dir = Path("sgid_dir");
  ASSERT_NO_FATAL_FAILURE(CreateDir(sgid_dir, 0770));
  ASSERT_THAT(chown(sgid_dir.c_str(), kOwnerUid, kFileGid), SyscallSucceeds());
  ASSERT_THAT(chmod(sgid_dir.c_str(), S_ISGID | 0770), SyscallSucceeds());
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kOwnerUid, kOtherGid));
    ASSERT_THAT(SetAcl(sgid_dir, kDefaultXattr, valid_acl), SyscallSucceeds());
  });
  ASSERT_TRUE(helper.WaitForChildren());
  EXPECT_EQ(GetFileMode(sgid_dir), static_cast<mode_t>(S_ISGID | 0770));

  // Non-owner without CAP_FOWNER gets EPERM setting or removing a directory's default ACL.
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kOtherUid, kOtherGid));
    EXPECT_THAT(SetAcl(sgid_dir, kDefaultXattr, valid_acl), SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(removexattr(sgid_dir.c_str(), kDefaultXattr), SyscallFailsWithErrno(EPERM));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  // Non-owner with CAP_FOWNER can set and remove a directory's default ACL while preserving
  // S_ISGID.
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kOtherUid, kOtherGid, /*keep_caps=*/true));
    ASSERT_NO_FATAL_FAILURE(KeepOnlyCapability(CAP_FOWNER));
    ASSERT_THAT(SetAcl(sgid_dir, kDefaultXattr, valid_acl), SyscallSucceeds());
    ASSERT_THAT(removexattr(sgid_dir.c_str(), kDefaultXattr), SyscallSucceeds());
  });
  ASSERT_TRUE(helper.WaitForChildren());
  EXPECT_EQ(GetFileMode(sgid_dir), static_cast<mode_t>(S_ISGID | 0770));
  EXPECT_THAT(GetAcl(sgid_dir, kDefaultXattr), SyscallResultIsErrno(ENODATA));

  // Setting an access ACL on a setgid directory as owner outside kFileGid clears S_ISGID,
  // contrasting with default ACL updates above.
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(SwitchToUnprivilegedUser(kOwnerUid, kOtherGid));
    ASSERT_THAT(SetAcl(sgid_dir, kAccessXattr, valid_dir_acl), SyscallSucceeds());
  });
  ASSERT_TRUE(helper.WaitForChildren());
  EXPECT_EQ(GetFileMode(sgid_dir), 0770u);
}

TEST_P(PosixAclTest, EnotsupBeforeEpermOnNonAclFsAndSymlinks) {
  std::string target = Path("link_target");
  {
    fbl::unique_fd fd = CreateFile(target, 0644);
    ASSERT_TRUE(fd.is_valid());
  }
  std::string link = Path("acl_symlink");
  ASSERT_THAT(symlink(target.c_str(), link.c_str()), SyscallSucceeds());

  const std::vector<AclEntry> minimal = {UserObj(kPermRW), GroupObj(kPermRead), Other(kPermRead)};
  const std::vector<uint8_t> encoded = EncodeAcl(minimal);

  auto verify_enotsup = [&](const std::string& path, bool use_l_variants) {
    char buf[64];
    for (const char* name : {kAccessXattr, kDefaultXattr}) {
      SCOPED_TRACE(path);
      SCOPED_TRACE(name);
      if (use_l_variants) {
        EXPECT_THAT(lgetxattr(path.c_str(), name, buf, sizeof(buf)),
                    SyscallFailsWithErrno(EOPNOTSUPP));
        EXPECT_THAT(lsetxattr(path.c_str(), name, encoded.data(), encoded.size(), 0),
                    SyscallFailsWithErrno(EOPNOTSUPP));
        EXPECT_THAT(lremovexattr(path.c_str(), name), SyscallFailsWithErrno(EOPNOTSUPP));
      } else {
        EXPECT_THAT(getxattr(path.c_str(), name, buf, sizeof(buf)),
                    SyscallFailsWithErrno(EOPNOTSUPP));
        EXPECT_THAT(setxattr(path.c_str(), name, encoded.data(), encoded.size(), 0),
                    SyscallFailsWithErrno(EOPNOTSUPP));
        EXPECT_THAT(removexattr(path.c_str(), name), SyscallFailsWithErrno(EOPNOTSUPP));
      }
    }
  };

  // Symlink in ACL-capable fs and node in non-ACL fs (/proc/version) return EOPNOTSUPP as root.
  verify_enotsup(link, /*use_l_variants=*/true);
  verify_enotsup("/proc/version", /*use_l_variants=*/false);

  // Even as an unprivileged non-owner without CAP_FOWNER, EOPNOTSUPP takes precedence over EPERM.
  if (CanSwitchUids()) {
    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([&] {
      ASSERT_TRUE(SwitchToUnprivilegedUser(2005, 2005));
      verify_enotsup(link, /*use_l_variants=*/true);
      verify_enotsup("/proc/version", /*use_l_variants=*/false);
    });
    ASSERT_TRUE(helper.WaitForChildren());
  } else {
    ASSERT_FALSE(test_helper::IsStarnix())
        << "Starnix syscall test must support multi-UID switching.";
  }
}

TEST_P(PosixAclTest, ReadOnlyMountReturnsErofs) {
  std::string rw_dir = temp_dir() + "/ro_backing";
  auto rw_mount = MountTestFs(rw_dir, "ro");
  ASSERT_THAT(rw_mount, SyscallResultIsOk());
  ASSERT_THAT(chmod(rw_dir.c_str(), 0755), SyscallSucceeds());

  std::string rw_file = rw_dir + "/file";
  {
    fbl::unique_fd fd = CreateFile(rw_file, 0600);
    ASSERT_TRUE(fd.is_valid());
  }
  std::string rw_sub = rw_dir + "/sub";
  ASSERT_NO_FATAL_FAILURE(CreateDir(rw_sub, 0700));

  const uid_t named_uid = TestNamedUid(2001);
  const std::vector<AclEntry> file_acl = {
      UserObj(kPermRW), User(named_uid, kPermRead), GroupObj(kPermNone),
      Mask(kPermRead),  Other(kPermNone),
  };
  const std::vector<AclEntry> dir_default = {
      UserObj(kPermRWX), User(named_uid, kPermRX), GroupObj(kPermNone),
      Mask(kPermRX),     Other(kPermNone),
  };
  ASSERT_THAT(SetAcl(rw_file, kAccessXattr, file_acl), SyscallSucceeds());
  ASSERT_THAT(SetAcl(rw_sub, kDefaultXattr, dir_default), SyscallSucceeds());

  // 1. Read-only bind mount rejects all ACL mutations with EROFS while reads and enforcement work.
  std::string bind_dir = temp_dir() + "/ro_bind";
  ASSERT_NO_FATAL_FAILURE(CreateDir(bind_dir, 0755));
  auto bind_mount = test_helper::ScopedMount::Mount(rw_dir, bind_dir, "", MS_BIND, nullptr);
  ASSERT_THAT(bind_mount, SyscallResultIsOk());
  ASSERT_THAT(mount(nullptr, bind_dir.c_str(), nullptr, MS_REMOUNT | MS_BIND | MS_RDONLY, nullptr),
              SyscallSucceeds());

  auto verify_ro_mount = [&](const std::string& mount_root) {
    SCOPED_TRACE(mount_root);
    std::string ro_file = mount_root + "/file";
    std::string ro_sub = mount_root + "/sub";
    fbl::unique_fd ro_fd(open(ro_file.c_str(), O_RDONLY));
    ASSERT_TRUE(ro_fd.is_valid()) << strerror(errno);

    // Reads continue to succeed.
    EXPECT_THAT(GetAcl(ro_file, kAccessXattr), SyscallResultIsOk(file_acl));
    EXPECT_THAT(GetAcl(ro_sub, kDefaultXattr), SyscallResultIsOk(dir_default));
    auto listed = FListXattrs(ro_fd.get());
    ASSERT_THAT(listed, SyscallResultIsOk());
    EXPECT_THAT(listed.value(), Contains(kAccessXattr));

    // All mutations (valid, header-only, empty, malformed, remove) fail with EROFS.
    const std::vector<uint8_t> header_only = EncodeAcl({});
    const uint8_t malformed[2] = {2, 0};
    for (const char* name : {kAccessXattr, kDefaultXattr}) {
      SCOPED_TRACE(name);
      EXPECT_THAT(SetAcl(ro_file, name, file_acl), SyscallFailsWithErrno(EROFS));
      EXPECT_THAT(FSetAcl(ro_fd.get(), name, file_acl), SyscallFailsWithErrno(EROFS));
      EXPECT_THAT(setxattr(ro_file.c_str(), name, header_only.data(), header_only.size(), 0),
                  SyscallFailsWithErrno(EROFS));
      EXPECT_THAT(setxattr(ro_file.c_str(), name, "", 0, 0), SyscallFailsWithErrno(EROFS));
      EXPECT_THAT(setxattr(ro_file.c_str(), name, malformed, sizeof(malformed), 0),
                  SyscallFailsWithErrno(EROFS));
      EXPECT_THAT(removexattr(ro_file.c_str(), name), SyscallFailsWithErrno(EROFS));
      EXPECT_THAT(fremovexattr(ro_fd.get(), name), SyscallFailsWithErrno(EROFS));
    }
    EXPECT_THAT(SetAcl(ro_sub, kDefaultXattr, dir_default), SyscallFailsWithErrno(EROFS));
    EXPECT_THAT(removexattr(ro_sub.c_str(), kDefaultXattr), SyscallFailsWithErrno(EROFS));

    // Enforcement still honors the ACL on the read-only mount.
    if (CanSwitchUids()) {
      test_helper::ForkHelper helper;
      helper.RunInForkedProcess([&] {
        ASSERT_TRUE(SwitchToUnprivilegedUser(named_uid, named_uid));
        fbl::unique_fd rfd(open(ro_file.c_str(), O_RDONLY));
        EXPECT_TRUE(rfd.is_valid()) << strerror(errno);
      });
      ASSERT_TRUE(helper.WaitForChildren());
      helper.RunInForkedProcess([&] {
        ASSERT_TRUE(SwitchToUnprivilegedUser(2002, 2002));
        EXPECT_THAT(open(ro_file.c_str(), O_RDONLY), SyscallFailsWithErrno(EACCES));
        // EROFS takes precedence over non-owner EPERM.
        EXPECT_THAT(SetAcl(ro_file, kAccessXattr, file_acl), SyscallFailsWithErrno(EROFS));
        EXPECT_THAT(removexattr(ro_file.c_str(), kAccessXattr), SyscallFailsWithErrno(EROFS));
        EXPECT_THAT(SetAcl(ro_sub, kDefaultXattr, dir_default), SyscallFailsWithErrno(EROFS));
        EXPECT_THAT(removexattr(ro_sub.c_str(), kDefaultXattr), SyscallFailsWithErrno(EROFS));
      });
      ASSERT_TRUE(helper.WaitForChildren());
    } else {
      ASSERT_FALSE(test_helper::IsStarnix())
          << "Starnix syscall test must support multi-UID switching.";
    }

    // Rejected mutations must leave stored ACLs intact.
    EXPECT_THAT(GetAcl(ro_file, kAccessXattr), SyscallResultIsOk(file_acl));
    EXPECT_THAT(GetAcl(ro_sub, kDefaultXattr), SyscallResultIsOk(dir_default));
  };

  ASSERT_NO_FATAL_FAILURE(verify_ro_mount(bind_dir));

  // Mutations through the original read-write mount still succeed while the bind mount is RO.
  const std::vector<AclEntry> updated_file_acl = {
      UserObj(kPermRW), User(named_uid, kPermRW), GroupObj(kPermNone),
      Mask(kPermRW),    Other(kPermNone),
  };
  ASSERT_THAT(SetAcl(rw_file, kAccessXattr, updated_file_acl), SyscallSucceeds());
  EXPECT_THAT(GetAcl(bind_dir + "/file", kAccessXattr), SyscallResultIsOk(updated_file_acl));
  ASSERT_THAT(SetAcl(rw_file, kAccessXattr, file_acl), SyscallSucceeds());
  EXPECT_THAT(GetAcl(bind_dir + "/file", kAccessXattr), SyscallResultIsOk(file_acl));

  // 2. Direct remount MS_REMOUNT | MS_RDONLY also rejects mutations with EROFS.
  bind_mount.value().Unmount();
  ASSERT_THAT(mount(nullptr, rw_dir.c_str(), nullptr, MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallSucceeds());
  // Remount read-write before `rw_mount` cleans up files through `rw_dir` on scope exit.
  auto remount_rw = fit::defer([&] {
    EXPECT_THAT(mount(nullptr, rw_dir.c_str(), nullptr, MS_REMOUNT, nullptr), SyscallSucceeds());
  });
  ASSERT_NO_FATAL_FAILURE(verify_ro_mount(rw_dir));
}

TEST_P(PosixAclTest, OpenUnlinkedDirectoryOperations) {
  std::string dir = Path("unlinked_dir");
  ASSERT_NO_FATAL_FAILURE(CreateDir(dir, 0700));

  const uid_t access_uid = TestNamedUid(2001);
  const uid_t default_uid = TestNamedUid(2002);
  const std::vector<AclEntry> access_acl = {
      UserObj(kPermRWX), User(access_uid, kPermRX), GroupObj(kPermNone),
      Mask(kPermRX),     Other(kPermNone),
  };
  const std::vector<AclEntry> default_acl = {
      UserObj(kPermRWX), User(default_uid, kPermRWX), GroupObj(kPermNone), Mask(kPermRWX),
      Other(kPermNone),
  };
  ASSERT_THAT(SetAcl(dir, kAccessXattr, access_acl), SyscallSucceeds());
  ASSERT_THAT(SetAcl(dir, kDefaultXattr, default_acl), SyscallSucceeds());
  ASSERT_THAT(setxattr(dir.c_str(), "user.tag", "ok", 2, 0), SyscallSucceeds());

  fbl::unique_fd dir_fd(open(dir.c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_TRUE(dir_fd.is_valid()) << strerror(errno);
  ASSERT_THAT(rmdir(dir.c_str()), SyscallSucceeds());

  // fgetxattr and flistxattr continue to work on the open unlinked directory.
  EXPECT_THAT(FGetAcl(dir_fd.get(), kAccessXattr), SyscallResultIsOk(access_acl));
  EXPECT_THAT(FGetAcl(dir_fd.get(), kDefaultXattr), SyscallResultIsOk(default_acl));
  auto listed = FListXattrs(dir_fd.get());
  ASSERT_THAT(listed, SyscallResultIsOk());
  EXPECT_THAT(listed.value(), Contains(kAccessXattr));
  EXPECT_THAT(listed.value(), Contains(kDefaultXattr));
  EXPECT_THAT(listed.value(), Contains("user.tag"));

  // faccessat on the unlinked directory enforces its access ACL.
  if (CanSwitchUids()) {
    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([&] {
      ASSERT_TRUE(SwitchToUnprivilegedUser(access_uid, access_uid));
      EXPECT_THAT(faccessat(dir_fd.get(), ".", R_OK | X_OK, 0), SyscallSucceeds());
      EXPECT_THAT(faccessat(dir_fd.get(), ".", W_OK, 0), SyscallFailsWithErrno(EACCES));
    });
    ASSERT_TRUE(helper.WaitForChildren());
  } else {
    ASSERT_FALSE(test_helper::IsStarnix())
        << "Starnix syscall test must support multi-UID switching.";
  }

  // fchmod and fsetxattr continue to update ACLs on the open unlinked directory.
  ASSERT_THAT(fchmod(dir_fd.get(), 0700), SyscallSucceeds());
  EXPECT_THAT(FGetAcl(dir_fd.get(), kAccessXattr), SyscallResultIsOk(std::vector<AclEntry>{
                                                       UserObj(kPermRWX),
                                                       User(access_uid, kPermRX),
                                                       GroupObj(kPermNone),
                                                       Mask(kPermNone),
                                                       Other(kPermNone),
                                                   }));
  if (CanSwitchUids()) {
    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([&] {
      ASSERT_TRUE(SwitchToUnprivilegedUser(access_uid, access_uid));
      EXPECT_THAT(faccessat(dir_fd.get(), ".", R_OK, 0), SyscallFailsWithErrno(EACCES));
    });
    ASSERT_TRUE(helper.WaitForChildren());
  } else {
    ASSERT_FALSE(test_helper::IsStarnix())
        << "Starnix syscall test must support multi-UID switching.";
  }

  ASSERT_THAT(FSetAcl(dir_fd.get(), kAccessXattr, access_acl), SyscallSucceeds());
  EXPECT_EQ(GetFdMode(dir_fd.get()), 0750u);
  EXPECT_THAT(FGetAcl(dir_fd.get(), kAccessXattr), SyscallResultIsOk(access_acl));
  ASSERT_THAT(fremovexattr(dir_fd.get(), kAccessXattr), SyscallSucceeds());
  EXPECT_THAT(FGetAcl(dir_fd.get(), kAccessXattr), SyscallResultIsErrno(ENODATA));

  // A rename-replaced open directory also keeps its original ACLs accessible via fd.
  std::string src_dir = Path("rename_src");
  std::string dst_dir = Path("rename_dst");
  ASSERT_NO_FATAL_FAILURE(CreateDir(src_dir, 0700));
  ASSERT_NO_FATAL_FAILURE(CreateDir(dst_dir, 0700));
  ASSERT_THAT(SetAcl(dst_dir, kAccessXattr, access_acl), SyscallSucceeds());
  fbl::unique_fd replaced_fd(open(dst_dir.c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_TRUE(replaced_fd.is_valid()) << strerror(errno);
  ASSERT_THAT(rename(src_dir.c_str(), dst_dir.c_str()), SyscallSucceeds());

  EXPECT_THAT(FGetAcl(replaced_fd.get(), kAccessXattr), SyscallResultIsOk(access_acl));
  EXPECT_THAT(GetAcl(dst_dir, kAccessXattr), SyscallResultIsErrno(ENODATA));
}

TEST_P(PosixAclTest, SpecialFileAcls) {
  const uid_t named_uid = TestNamedUid(2001);
  const std::vector<AclEntry> special_acl = {
      UserObj(kPermRW), User(named_uid, kPermRW), GroupObj(kPermNone),
      Mask(kPermRW),    Other(kPermNone),
  };

  // FIFO node ACLs.
  std::string fifo = Path("acl_fifo");
  {
    ScopedUmask guard(0);
    ASSERT_THAT(mkfifo(fifo.c_str(), 0600), SyscallSucceeds());
  }
  struct stat fifo_before{};
  ASSERT_THAT(stat(fifo.c_str(), &fifo_before), SyscallSucceeds());
  ASSERT_TRUE(WaitForCtimeTick(fifo_before.st_ctim));

  ASSERT_THAT(SetAcl(fifo, kAccessXattr, special_acl), SyscallSucceeds());
  struct stat fifo_after{};
  ASSERT_THAT(stat(fifo.c_str(), &fifo_after), SyscallSucceeds());
  EXPECT_TRUE(TimespecStrictlyAfter(fifo_after.st_ctim, fifo_before.st_ctim))
      << "expected FIFO ctime to advance after setxattr(" << kAccessXattr << ")";
  EXPECT_EQ(fifo_after.st_mode & 07777u, 0660u);
  EXPECT_THAT(GetAcl(fifo, kAccessXattr), SyscallResultIsOk(special_acl));
  auto fifo_list = ListXattrs(fifo);
  ASSERT_THAT(fifo_list, SyscallResultIsOk());
  EXPECT_THAT(fifo_list.value(), Contains(kAccessXattr));

  if (CanSwitchUids()) {
    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([&] {
      ASSERT_TRUE(SwitchToUnprivilegedUser(named_uid, named_uid));
      fbl::unique_fd fd(open(fifo.c_str(), O_RDONLY | O_NONBLOCK));
      EXPECT_TRUE(fd.is_valid()) << strerror(errno);
    });
    ASSERT_TRUE(helper.WaitForChildren());
    helper.RunInForkedProcess([&] {
      ASSERT_TRUE(SwitchToUnprivilegedUser(2002, 2002));
      EXPECT_THAT(open(fifo.c_str(), O_RDONLY | O_NONBLOCK), SyscallFailsWithErrno(EACCES));
    });
    ASSERT_TRUE(helper.WaitForChildren());
  } else {
    ASSERT_FALSE(test_helper::IsStarnix())
        << "Starnix syscall test must support multi-UID switching.";
  }

  ASSERT_THAT(chmod(fifo.c_str(), 0600), SyscallSucceeds());
  EXPECT_THAT(GetAcl(fifo, kAccessXattr), SyscallResultIsOk(std::vector<AclEntry>{
                                              UserObj(kPermRW),
                                              User(named_uid, kPermRW),
                                              GroupObj(kPermNone),
                                              Mask(kPermNone),
                                              Other(kPermNone),
                                          }));
  ASSERT_THAT(removexattr(fifo.c_str(), kAccessXattr), SyscallSucceeds());
  EXPECT_THAT(GetAcl(fifo, kAccessXattr), SyscallResultIsErrno(ENODATA));

  // UNIX domain socket node ACLs.
  std::string sock_path = Path("acl_sock");
  fbl::unique_fd server_sock;
  {
    ScopedUmask guard(0077);
    server_sock = BindUnixSocket(sock_path);
    ASSERT_TRUE(server_sock.is_valid()) << strerror(errno);
  }
  ASSERT_THAT(listen(server_sock.get(), 4), SyscallSucceeds());
  struct stat sock_before{};
  ASSERT_THAT(stat(sock_path.c_str(), &sock_before), SyscallSucceeds());
  ASSERT_TRUE(WaitForCtimeTick(sock_before.st_ctim));

  ASSERT_THAT(SetAcl(sock_path, kAccessXattr, special_acl), SyscallSucceeds());
  struct stat sock_after{};
  ASSERT_THAT(stat(sock_path.c_str(), &sock_after), SyscallSucceeds());
  EXPECT_TRUE(TimespecStrictlyAfter(sock_after.st_ctim, sock_before.st_ctim))
      << "expected UNIX socket ctime to advance after setxattr(" << kAccessXattr << ")";
  EXPECT_EQ(sock_after.st_mode & 07777u, 0660u);
  EXPECT_THAT(GetAcl(sock_path, kAccessXattr), SyscallResultIsOk(special_acl));

  auto expect_connect = [&](uid_t uid, int expected_errno) {
    SCOPED_TRACE(uid);
    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([&] {
      ASSERT_THAT(chdir(Path("").c_str()), SyscallSucceeds());
      ASSERT_TRUE(SwitchToUnprivilegedUser(uid, uid));
      fbl::unique_fd client(socket(AF_UNIX, SOCK_STREAM, 0));
      ASSERT_TRUE(client.is_valid()) << strerror(errno);
      int res = ConnectUnixSocket(client.get(), "acl_sock");
      if (expected_errno == 0) {
        EXPECT_THAT(res, SyscallSucceeds());
      } else {
        EXPECT_THAT(res, SyscallFailsWithErrno(expected_errno));
      }
    });
    ASSERT_TRUE(helper.WaitForChildren());
  };

  if (CanSwitchUids()) {
    ASSERT_NO_FATAL_FAILURE(expect_connect(named_uid, 0));
    ASSERT_NO_FATAL_FAILURE(expect_connect(2002, EACCES));
  } else {
    ASSERT_FALSE(test_helper::IsStarnix())
        << "Starnix syscall test must support multi-UID switching.";
  }

  ASSERT_THAT(chmod(sock_path.c_str(), 0600), SyscallSucceeds());
  EXPECT_THAT(GetAcl(sock_path, kAccessXattr), SyscallResultIsOk(std::vector<AclEntry>{
                                                   UserObj(kPermRW),
                                                   User(named_uid, kPermRW),
                                                   GroupObj(kPermNone),
                                                   Mask(kPermNone),
                                                   Other(kPermNone),
                                               }));
  if (CanSwitchUids()) {
    ASSERT_NO_FATAL_FAILURE(expect_connect(named_uid, EACCES));
  }
  ASSERT_THAT(removexattr(sock_path.c_str(), kAccessXattr), SyscallSucceeds());
  EXPECT_THAT(GetAcl(sock_path, kAccessXattr), SyscallResultIsErrno(ENODATA));
}

TEST_P(PosixAclTest, OverlayFsOverUpperBackendAcls) {
  if (!CanSwitchUids()) {
    ASSERT_FALSE(test_helper::IsStarnix())
        << "Starnix syscall test must support multi-UID switching.";
    GTEST_SKIP() << "Requires multi-UID switching.";
  }

  const std::string lower_dir = temp_dir() + "/ovl_lower";
  auto lower_mount = MountTestFs(lower_dir, "ovl_lower");
  ASSERT_THAT(lower_mount, SyscallResultIsOk());
  ASSERT_THAT(chmod(lower_dir.c_str(), 0755), SyscallSucceeds());

  const std::string upper_dir = Path("ovl_upper");
  const std::string work_dir = Path("ovl_work");
  ASSERT_NO_FATAL_FAILURE(CreateDir(upper_dir, 0755));
  ASSERT_NO_FATAL_FAILURE(CreateDir(work_dir, 0755));

  constexpr uid_t kUidA = 2001;
  constexpr uid_t kUidB = 2002;
  const std::vector<AclEntry> lower_acl = {
      UserObj(kPermRW), User(kUidA, kPermRW), GroupObj(kPermNone), Mask(kPermRW), Other(kPermNone),
  };
  const std::vector<AclEntry> mode_preserving_acl = {
      UserObj(kPermRW), User(kUidB, kPermRW), GroupObj(kPermNone), Mask(kPermRW), Other(kPermNone),
  };
  const std::vector<AclEntry> dir_default_acl = {
      UserObj(kPermRWX), User(kUidA, kPermRW), GroupObj(kPermRX), Mask(kPermRWX), Other(kPermNone),
  };

  const std::string lower_file = lower_dir + "/file";
  {
    fbl::unique_fd fd = CreateFile(lower_file, 0600);
    ASSERT_TRUE(fd.is_valid());
  }
  ASSERT_THAT(SetAcl(lower_file, kAccessXattr, lower_acl), SyscallSucceeds());

  const std::string lower_sub = lower_dir + "/dir";
  ASSERT_NO_FATAL_FAILURE(CreateDir(lower_sub, 0755));
  ASSERT_THAT(SetAcl(lower_sub, kDefaultXattr, dir_default_acl), SyscallSucceeds());

  const std::string merged_dir = temp_dir() + "/ovl_merged";
  const std::string opts =
      "lowerdir=" + lower_dir + ",upperdir=" + upper_dir + ",workdir=" + work_dir;
  auto ovl_mount = test_helper::ScopedMount::CreateDirAndMount("overlay", merged_dir, "overlay", 0,
                                                               opts.c_str());
  if (ovl_mount.is_error()) {
    ASSERT_FALSE(test_helper::IsStarnix())
        << "OverlayFS mount over " << GetParam()
        << " upper failed: " << strerror(ovl_mount.error_value());
    GTEST_SKIP() << "OverlayFS mount unavailable on host: " << strerror(ovl_mount.error_value());
  }
  ASSERT_THAT(chmod(merged_dir.c_str(), 0777), SyscallSucceeds());

  const std::string ovl_file = merged_dir + "/file";
  const std::string upper_file = upper_dir + "/file";

  auto expect_open_as = [](uid_t uid, const std::string& path, int flags, int expected_errno) {
    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([&] {
      ASSERT_TRUE(SwitchToUnprivilegedUser(uid, uid));
      int fd = open(path.c_str(), flags);
      if (expected_errno == 0) {
        ASSERT_THAT(fd, SyscallSucceeds());
        close(fd);
      } else {
        EXPECT_THAT(fd, SyscallFailsWithErrno(expected_errno));
      }
    });
    ASSERT_TRUE(helper.WaitForChildren());
  };

  // Lower ACL enforcement before copy-up, then write copy-up to upper backend preserves ACL.
  ASSERT_NO_FATAL_FAILURE(expect_open_as(kUidB, ovl_file, O_RDONLY, EACCES));
  ASSERT_NO_FATAL_FAILURE(expect_open_as(kUidA, ovl_file, O_RDWR, 0));
  EXPECT_THAT(GetAcl(ovl_file, kAccessXattr), SyscallResultIsOk(lower_acl));
  EXPECT_THAT(GetAcl(upper_file, kAccessXattr), SyscallResultIsOk(lower_acl));

  // Mode-preserving ACL update (0660 -> 0660) swaps granted user and advances ctime on both
  // overlay and upper backend (closing stale ctime / ABA windows).
  struct stat ovl_before{};
  struct stat upper_before{};
  ASSERT_THAT(stat(ovl_file.c_str(), &ovl_before), SyscallSucceeds());
  ASSERT_THAT(stat(upper_file.c_str(), &upper_before), SyscallSucceeds());
  ASSERT_TRUE(WaitForCtimeTick(ovl_before.st_ctim));
  ASSERT_TRUE(WaitForCtimeTick(upper_before.st_ctim));

  ASSERT_THAT(SetAcl(ovl_file, kAccessXattr, mode_preserving_acl), SyscallSucceeds());
  EXPECT_EQ(GetFileMode(ovl_file), 0660u);
  EXPECT_EQ(GetFileMode(upper_file), 0660u);
  EXPECT_THAT(GetAcl(ovl_file, kAccessXattr), SyscallResultIsOk(mode_preserving_acl));
  EXPECT_THAT(GetAcl(upper_file, kAccessXattr), SyscallResultIsOk(mode_preserving_acl));

  struct stat ovl_after{};
  struct stat upper_after{};
  ASSERT_THAT(stat(ovl_file.c_str(), &ovl_after), SyscallSucceeds());
  ASSERT_THAT(stat(upper_file.c_str(), &upper_after), SyscallSucceeds());
  EXPECT_TRUE(TimespecStrictlyAfter(ovl_after.st_ctim, ovl_before.st_ctim));
  EXPECT_TRUE(TimespecStrictlyAfter(upper_after.st_ctim, upper_before.st_ctim));

  ASSERT_NO_FATAL_FAILURE(expect_open_as(kUidA, ovl_file, O_RDONLY, EACCES));
  ASSERT_NO_FATAL_FAILURE(expect_open_as(kUidB, ovl_file, O_RDWR, 0));

  // Back-to-back mode-preserving SetAcl and removexattr without WaitForCtimeTick in between
  // must immediately update OverlayFS enforcement on rapid sub-tick ACL updates.
  ASSERT_THAT(SetAcl(ovl_file, kAccessXattr, lower_acl), SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(expect_open_as(kUidA, ovl_file, O_RDWR, 0));
  ASSERT_NO_FATAL_FAILURE(expect_open_as(kUidB, ovl_file, O_RDONLY, EACCES));

  ASSERT_THAT(removexattr(ovl_file.c_str(), kAccessXattr), SyscallSucceeds());
  EXPECT_THAT(GetAcl(ovl_file, kAccessXattr), SyscallResultIsErrno(ENODATA));
  EXPECT_THAT(GetAcl(upper_file, kAccessXattr), SyscallResultIsErrno(ENODATA));
  ASSERT_NO_FATAL_FAILURE(expect_open_as(kUidA, ovl_file, O_RDONLY, EACCES));
  ASSERT_NO_FATAL_FAILURE(expect_open_as(kUidB, ovl_file, O_RDONLY, EACCES));

  ASSERT_THAT(SetAcl(ovl_file, kAccessXattr, mode_preserving_acl), SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(expect_open_as(kUidA, ovl_file, O_RDONLY, EACCES));
  ASSERT_NO_FATAL_FAILURE(expect_open_as(kUidB, ovl_file, O_RDWR, 0));

  // `chmod(0600)` masks out `kUidB`, `chmod(0660)` restores access, and an immediate sub-tick
  // mode-preserving `SetAcl` right after `chmod(0660)` updates enforcement cleanly.
  ASSERT_THAT(chmod(ovl_file.c_str(), 0600), SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(expect_open_as(kUidB, ovl_file, O_RDONLY, EACCES));
  ASSERT_THAT(chmod(ovl_file.c_str(), 0660), SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(expect_open_as(kUidB, ovl_file, O_RDWR, 0));
  ASSERT_THAT(SetAcl(ovl_file, kAccessXattr, lower_acl), SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(expect_open_as(kUidA, ovl_file, O_RDWR, 0));
  ASSERT_NO_FATAL_FAILURE(expect_open_as(kUidB, ovl_file, O_RDONLY, EACCES));

  // An immediate sub-tick mode-preserving `SetAcl` followed by `utimensat` must not regress
  // cached (`AT_STATX_DONT_SYNC`) or refreshed `ctime`, and must preserve ACL enforcement.
  auto statx_ctime_to_timespec = [](const struct statx_timestamp& ts) {
    return timespec{
        .tv_sec = static_cast<time_t>(ts.tv_sec),
        .tv_nsec = static_cast<decltype(timespec::tv_nsec)>(ts.tv_nsec),
    };
  };
  ASSERT_THAT(SetAcl(ovl_file, kAccessXattr, mode_preserving_acl), SyscallSucceeds());
  struct statx ovl_stx_before_utimens = {};
  ASSERT_THAT(syscall(SYS_statx, AT_FDCWD, ovl_file.c_str(), AT_STATX_DONT_SYNC, STATX_CTIME,
                      &ovl_stx_before_utimens),
              SyscallSucceeds());
  const struct timespec ovl_ctime_before_utimens =
      statx_ctime_to_timespec(ovl_stx_before_utimens.stx_ctime);
  const struct timespec utimens_times[2] = {
      {.tv_sec = 0, .tv_nsec = UTIME_NOW},
      {.tv_sec = 0, .tv_nsec = UTIME_NOW},
  };
  ASSERT_THAT(utimensat(AT_FDCWD, ovl_file.c_str(), utimens_times, 0), SyscallSucceeds());
  struct statx ovl_stx_after_utimens = {};
  ASSERT_THAT(syscall(SYS_statx, AT_FDCWD, ovl_file.c_str(), AT_STATX_DONT_SYNC, STATX_CTIME,
                      &ovl_stx_after_utimens),
              SyscallSucceeds());
  const struct timespec ovl_ctime_after_utimens_cached =
      statx_ctime_to_timespec(ovl_stx_after_utimens.stx_ctime);
  EXPECT_FALSE(TimespecStrictlyAfter(ovl_ctime_before_utimens, ovl_ctime_after_utimens_cached));
  struct stat ovl_stat_after_utimens{};
  ASSERT_THAT(stat(ovl_file.c_str(), &ovl_stat_after_utimens), SyscallSucceeds());
  EXPECT_FALSE(
      TimespecStrictlyAfter(ovl_ctime_after_utimens_cached, ovl_stat_after_utimens.st_ctim));
  ASSERT_NO_FATAL_FAILURE(expect_open_as(kUidA, ovl_file, O_RDONLY, EACCES));
  ASSERT_NO_FATAL_FAILURE(expect_open_as(kUidB, ovl_file, O_RDWR, 0));

  // Default ACL inheritance through overlay onto upper backend.
  const std::string ovl_child = merged_dir + "/dir/child";
  {
    ScopedUmask guard(0077);
    fbl::unique_fd fd(open(ovl_child.c_str(), O_CREAT | O_RDWR, 0666));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);
  }
  const std::vector<AclEntry> expected_child_acl = {
      UserObj(kPermRW), User(kUidA, kPermRW), GroupObj(kPermRX), Mask(kPermRW), Other(kPermNone),
  };
  EXPECT_EQ(GetFileMode(ovl_child), 0660u);
  EXPECT_THAT(GetAcl(ovl_child, kAccessXattr), SyscallResultIsOk(expected_child_acl));
  EXPECT_THAT(GetAcl(upper_dir + "/dir/child", kAccessXattr),
              SyscallResultIsOk(expected_child_acl));
}

INSTANTIATE_TEST_SUITE_P(PosixAcl, PosixAclTest, ::testing::Values("tmpfs", "fxfs"),
                         [](const testing::TestParamInfo<std::string_view>& info) {
                           return std::string(info.param);
                         });

TEST(PosixAclMemfdTest, SealExecBlocksExecBitChangesViaAcl) {
  if (!test_helper::IsStarnix() && !test_helper::IsKernelVersionAtLeast(7, 4)) {
    GTEST_SKIP() << "Linux kernels prior to 7.4 may allow fsetxattr(system.posix_acl_access) "
                    "to bypass F_SEAL_EXEC without the CVE-2026-99579 fix.";
  }

  // 1. Non-executable memfd sealed with `MFD_NOEXEC_SEAL` rejects adding any execute bit.
  fbl::unique_fd fd(
      test_helper::MemFdCreate("posix_acl_noexec", MFD_ALLOW_SEALING | MFD_NOEXEC_SEAL));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);
  ASSERT_EQ(fcntl(fd.get(), F_GET_SEALS), F_SEAL_EXEC);

  // Initial mode has no execute bits (0666). Setting a non-exec access ACL succeeds.
  const uid_t named_uid = TestNamedUid(2001);
  const std::vector<AclEntry> non_exec_acl = {
      UserObj(kPermRW), User(named_uid, kPermRW), GroupObj(kPermRead),
      Mask(kPermRW),    Other(kPermNone),
  };
  ASSERT_THAT(FSetAcl(fd.get(), kAccessXattr, non_exec_acl), SyscallSucceeds());
  EXPECT_EQ(GetFdMode(fd.get()), 0660u);
  EXPECT_THAT(FGetAcl(fd.get(), kAccessXattr), SyscallResultIsOk(non_exec_acl));

  // Attempting to set any execute bit via access ACL fails with EPERM and preserves mode + ACL.
  const std::vector<std::pair<const char*, std::vector<AclEntry>>> exec_acls = {
      {
          "owner_exec",
          {
              UserObj(kPermRWX),
              User(named_uid, kPermRW),
              GroupObj(kPermRead),
              Mask(kPermRW),
              Other(kPermNone),
          },
      },
      {
          "mask_exec",
          {
              UserObj(kPermRW),
              User(named_uid, kPermRWX),
              GroupObj(kPermRead),
              Mask(kPermRWX),
              Other(kPermNone),
          },
      },
      {
          "other_exec",
          {
              UserObj(kPermRW),
              User(named_uid, kPermRW),
              GroupObj(kPermRead),
              Mask(kPermRW),
              Other(kPermExec),
          },
      },
      {"minimal_exec", {UserObj(kPermRWX), GroupObj(kPermRead), Other(kPermNone)}},
  };
  for (const auto& [label, acl] : exec_acls) {
    SCOPED_TRACE(label);
    EXPECT_THAT(FSetAcl(fd.get(), kAccessXattr, acl), SyscallFailsWithErrno(EPERM));
  }
  EXPECT_EQ(GetFdMode(fd.get()), 0660u);
  EXPECT_THAT(FGetAcl(fd.get(), kAccessXattr), SyscallResultIsOk(non_exec_acl));

  // Named-entry execute bits capped by a non-exec mask preserve mode 0660 and succeed.
  const std::vector<AclEntry> masked_exec_acl = {
      UserObj(kPermRW), User(named_uid, kPermRWX), GroupObj(kPermRead),
      Mask(kPermRW),    Other(kPermNone),
  };
  ASSERT_THAT(FSetAcl(fd.get(), kAccessXattr, masked_exec_acl), SyscallSucceeds());
  EXPECT_EQ(GetFdMode(fd.get()), 0660u);
  EXPECT_THAT(FGetAcl(fd.get(), kAccessXattr), SyscallResultIsOk(masked_exec_acl));

  // Removing the access ACL preserves mode 0660 and F_SEAL_EXEC.
  ASSERT_THAT(fremovexattr(fd.get(), kAccessXattr), SyscallSucceeds());
  EXPECT_THAT(FGetAcl(fd.get(), kAccessXattr), SyscallResultIsErrno(ENODATA));
  EXPECT_EQ(GetFdMode(fd.get()), 0660u);
  EXPECT_EQ(fcntl(fd.get(), F_GET_SEALS), F_SEAL_EXEC);

  // 2. Symmetric case: initially executable memfd sealed with `F_SEAL_EXEC` allows ACL updates
  // that preserve execute bits, and rejects removing any execute bit with EPERM.
  fbl::unique_fd exec_fd(test_helper::MemFdCreate("posix_acl_exec", MFD_EXEC | MFD_ALLOW_SEALING));
  ASSERT_TRUE(exec_fd.is_valid()) << strerror(errno);
  ASSERT_EQ(GetFdMode(exec_fd.get()), 0777u);
  ASSERT_THAT(fcntl(exec_fd.get(), F_ADD_SEALS, F_SEAL_EXEC), SyscallSucceeds());
  int seals = fcntl(exec_fd.get(), F_GET_SEALS);
  ASSERT_THAT(seals, SyscallSucceeds());
  ASSERT_NE(static_cast<unsigned int>(seals) & static_cast<unsigned int>(F_SEAL_EXEC), 0u);

  const std::vector<AclEntry> preserved_exec_acl = {
      UserObj(kPermRX), User(named_uid, kPermRead), GroupObj(kPermRead),
      Mask(kPermRX),    Other(kPermExec),
  };
  ASSERT_THAT(FSetAcl(exec_fd.get(), kAccessXattr, preserved_exec_acl), SyscallSucceeds());
  EXPECT_EQ(GetFdMode(exec_fd.get()), 0551u);
  EXPECT_THAT(FGetAcl(exec_fd.get(), kAccessXattr), SyscallResultIsOk(preserved_exec_acl));

  const std::vector<std::pair<const char*, std::vector<AclEntry>>> drop_exec_acls = {
      {
          "drop_owner_exec",
          {
              UserObj(kPermRW),
              User(named_uid, kPermRead),
              GroupObj(kPermRead),
              Mask(kPermRX),
              Other(kPermExec),
          },
      },
      {
          "drop_mask_exec",
          {
              UserObj(kPermRX),
              User(named_uid, kPermRead),
              GroupObj(kPermRead),
              Mask(kPermRead),
              Other(kPermExec),
          },
      },
      {
          "drop_other_exec",
          {
              UserObj(kPermRX),
              User(named_uid, kPermRead),
              GroupObj(kPermRead),
              Mask(kPermRX),
              Other(kPermRead),
          },
      },
      {"drop_minimal_exec", {UserObj(kPermRW), GroupObj(kPermRX), Other(kPermExec)}},
  };
  for (const auto& [label, acl] : drop_exec_acls) {
    SCOPED_TRACE(label);
    EXPECT_THAT(FSetAcl(exec_fd.get(), kAccessXattr, acl), SyscallFailsWithErrno(EPERM));
  }
  EXPECT_EQ(GetFdMode(exec_fd.get()), 0551u);
  EXPECT_THAT(FGetAcl(exec_fd.get(), kAccessXattr), SyscallResultIsOk(preserved_exec_acl));

  ASSERT_THAT(fremovexattr(exec_fd.get(), kAccessXattr), SyscallSucceeds());
  EXPECT_THAT(FGetAcl(exec_fd.get(), kAccessXattr), SyscallResultIsErrno(ENODATA));
  EXPECT_EQ(GetFdMode(exec_fd.get()), 0551u);
  int seals_after = fcntl(exec_fd.get(), F_GET_SEALS);
  ASSERT_THAT(seals_after, SyscallSucceeds());
  EXPECT_NE(static_cast<unsigned int>(seals_after) & static_cast<unsigned int>(F_SEAL_EXEC), 0u);
}

}  // namespace
