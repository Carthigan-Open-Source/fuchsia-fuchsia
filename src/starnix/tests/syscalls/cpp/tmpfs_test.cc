// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fcntl.h>
#include <sched.h>
#include <stdlib.h>
#include <string.h>
#include <sys/fsuid.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/prctl.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

#include <fbl/unique_fd.h>
#include <gmock/gmock.h>
#include <gtest/gtest.h>
#include <linux/capability.h>

#include "fault_test.h"
#include "fault_test_suite.h"
#include "src/lib/fxl/strings/split_string.h"
#include "src/lib/fxl/strings/string_printf.h"
#include "src/starnix/tests/syscalls/cpp/capabilities_helper.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace {

int CreateTempFile() {
  char tmpl[] = "/tmp/tmpfile.XXXXXX";
  return mkstemp(tmpl);
}

INSTANTIATE_TEST_SUITE_P(TmpfsFaultTest, FaultFileTest, ::testing::Values(CreateTempFile));

TEST(TmpfsTest, DefaultStickyBit) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "need CAP_SYS_ADMIN to mount tmpfs";
  }

  test_helper::ScopedTempDir temp_dir;

  auto mount_result = test_helper::ScopedMount::Mount("none", temp_dir.path(), "tmpfs", 0, nullptr);
  ASSERT_THAT(mount_result, SyscallResultIsOk()) << "mount(tmpfs) failed";

  struct stat stat_buf;
  ASSERT_EQ(stat(temp_dir.path().c_str(), &stat_buf), 0);
  EXPECT_EQ(stat_buf.st_mode & 07777, 01777u) << "Sticky bit should be set on tmpfs root";
}

TEST(TmpfsTest, CasefoldDisabledByDefault) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "need CAP_SYS_ADMIN to mount tmpfs";
  }

  test_helper::ScopedTempDir temp_dir;

  ASSERT_THAT(test_helper::ScopedMount::Mount("none", temp_dir.path(), "tmpfs", 0, nullptr),
              SyscallResultIsOk());

  std::string dir_path = temp_dir.path() + "/dir";
  ASSERT_THAT(mkdir(dir_path.c_str(), 0777), SyscallSucceeds());

  EXPECT_THAT(test_helper::SetCasefold(dir_path, true), SyscallResultIsErrno(EOPNOTSUPP));
}

// tmpfs rejects invalid `casefold=` values with EINVAL on both Linux and Starnix (whereas upstream
// Linux tmpfs accepts encoding values such as `casefold=utf8-12.1.0`).
TEST(TmpfsTest, CasefoldRejectsInvalidValue) {
  SKIP_UNLESS_PRIVILEGED(test_helper::HasSysAdmin())
      << "need CAP_SYS_ADMIN to mount tmpfs with casefold";

  test_helper::ScopedTempDir temp_dir;
  for (const char* opt : {"casefold=0", "casefold=1", "casefold=invalid"}) {
    EXPECT_THAT(test_helper::ScopedMount::Mount("none", temp_dir.path(), "tmpfs", 0, opt),
                SyscallResultIsErrno(EINVAL))
        << "option: " << opt;
  }
}

TEST(TmpfsTest, DefaultUidAndGidUseCallerFsCred) {
  if (!test_helper::HasSysAdmin() || !test_helper::HasCapability(CAP_SETUID) ||
      !test_helper::HasCapability(CAP_SETGID)) {
    GTEST_SKIP() << "need CAP_SYS_ADMIN, CAP_SETUID, and CAP_SETGID";
  }

  test_helper::ScopedTempDir temp_dir;

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_THAT(unshare(CLONE_NEWNS), SyscallSucceeds());
    ASSERT_THAT(mount(nullptr, "/", nullptr, MS_PRIVATE | MS_REC, nullptr), SyscallSucceeds());

    constexpr uid_t kTestUid = 1082;
    constexpr gid_t kTestGid = 1082;
    ASSERT_THAT(prctl(PR_SET_KEEPCAPS, 1), SyscallSucceeds());
    ASSERT_THAT(setresgid(kTestGid, kTestGid, kTestGid), SyscallSucceeds());
    ASSERT_THAT(setresuid(kTestUid, kTestUid, kTestUid), SyscallSucceeds());

    test_helper::SetCapabilityEffective(CAP_SYS_ADMIN);
    test_helper::UnsetCapabilityEffective(CAP_DAC_OVERRIDE);

    ASSERT_THAT(mount("tmpfs", temp_dir.path().c_str(), "tmpfs", 0, "mode=0755"),
                SyscallSucceeds());

    struct stat stat_buf;
    ASSERT_THAT(stat(temp_dir.path().c_str(), &stat_buf), SyscallSucceeds());
    EXPECT_EQ(stat_buf.st_uid, kTestUid);
    EXPECT_EQ(stat_buf.st_gid, kTestGid);
    EXPECT_EQ(stat_buf.st_mode & 07777, 0755u);

    std::string subdir_path = temp_dir.path() + "/subdir";
    EXPECT_THAT(mkdir(subdir_path.c_str(), 0755), SyscallSucceeds());
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST(TmpfsTest, NoswapMountAndFileOperations) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "need CAP_SYS_ADMIN to mount tmpfs with noswap";
  }
  if (!test_helper::IsStarnix() && !test_helper::IsKernelVersionAtLeast(6, 4)) {
    GTEST_SKIP() << "tmpfs noswap mount option requires Linux 6.4+";
  }

  test_helper::ScopedTempDir temp_dir;

  auto mount_result =
      test_helper::ScopedMount::Mount("none", temp_dir.path(), "tmpfs", 0, "noswap");
  ASSERT_THAT(mount_result, SyscallResultIsOk()) << "mount(tmpfs, noswap) failed";

  auto mount_info = test_helper::ReadMountInfoLine(temp_dir.path());
  ASSERT_TRUE(mount_info.has_value());
  auto super_options =
      fxl::SplitString(mount_info->super_options, ",", fxl::kKeepWhitespace, fxl::kSplitWantAll);
  EXPECT_THAT(super_options, ::testing::Contains("noswap")) << mount_info->super_options;

  std::string file_path = temp_dir.path() + "/pinned_file";
  fbl::unique_fd fd(open(file_path.c_str(), O_CREAT | O_RDWR, 0600));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);

  constexpr char kWriteData[] = "hello noswap";
  ASSERT_THAT(write(fd.get(), kWriteData, sizeof(kWriteData)),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(kWriteData))));

  char read_buf[sizeof(kWriteData)] = {};
  ASSERT_THAT(pread(fd.get(), read_buf, sizeof(read_buf), 0),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(read_buf))));
  EXPECT_STREQ(read_buf, kWriteData);

  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  ASSERT_THAT(ftruncate(fd.get(), static_cast<off_t>(page_size)), SyscallSucceeds());

  auto mapping = test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ | PROT_WRITE,
                                               MAP_SHARED, fd.get(), 0);
  ASSERT_THAT(mapping, SyscallResultIsOk());
  static_cast<char*>(mapping->mapping())[0] = 'H';

  ASSERT_THAT(pread(fd.get(), read_buf, sizeof(read_buf), 0),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(read_buf))));
  EXPECT_STREQ(read_buf, "Hello noswap");

  mapping->Unmap();
  fd.reset();
  EXPECT_THAT(unlink(file_path.c_str()), SyscallSucceeds());

  fbl::unique_fd tmpfile_fd(open(temp_dir.path().c_str(), O_TMPFILE | O_RDWR, 0600));
  ASSERT_TRUE(tmpfile_fd.is_valid()) << strerror(errno);
  ASSERT_THAT(write(tmpfile_fd.get(), kWriteData, sizeof(kWriteData)),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(kWriteData))));
  memset(read_buf, 0, sizeof(read_buf));
  ASSERT_THAT(pread(tmpfile_fd.get(), read_buf, sizeof(read_buf), 0),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(read_buf))));
  EXPECT_STREQ(read_buf, kWriteData);
}

TEST(TmpfsTest, NoswapRejectsValueArgument) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "need CAP_SYS_ADMIN to mount tmpfs with noswap";
  }
  if (!test_helper::IsStarnix() && !test_helper::IsKernelVersionAtLeast(6, 4)) {
    GTEST_SKIP() << "tmpfs noswap mount option requires Linux 6.4+";
  }

  test_helper::ScopedTempDir temp_dir;

  EXPECT_THAT(mount("none", temp_dir.path().c_str(), "tmpfs", 0, "noswap=1"),
              SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(mount("none", temp_dir.path().c_str(), "tmpfs", 0, "noswap=0"),
              SyscallFailsWithErrno(EINVAL));
}

TEST(TmpfsTest, NoswapDoesNotRequireCapIpcLock) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "need CAP_SYS_ADMIN to mount tmpfs with noswap";
  }
  if (!test_helper::IsStarnix() && !test_helper::IsKernelVersionAtLeast(6, 4)) {
    GTEST_SKIP() << "tmpfs noswap mount option requires Linux 6.4+";
  }

  test_helper::ScopedTempDir temp_dir;

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    test_helper::UnsetCapabilityEffective(CAP_IPC_LOCK);
    ASSERT_TRUE(test_helper::HasCapabilityEffective(CAP_SYS_ADMIN));
    ASSERT_FALSE(test_helper::HasCapabilityEffective(CAP_IPC_LOCK));

    auto mount_result =
        test_helper::ScopedMount::Mount("none", temp_dir.path(), "tmpfs", 0, "noswap");
    ASSERT_THAT(mount_result, SyscallResultIsOk());

    std::string file_path = temp_dir.path() + "/pinned_file";
    fbl::unique_fd fd(open(file_path.c_str(), O_CREAT | O_RDWR, 0600));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);

    constexpr char kWriteData[] = "hello noswap";
    ASSERT_THAT(write(fd.get(), kWriteData, sizeof(kWriteData)),
                SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(kWriteData))));
    fd.reset();
    EXPECT_THAT(unlink(file_path.c_str()), SyscallSucceeds());
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST(TmpfsTest, SizeMountOptionValidation) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "need CAP_SYS_ADMIN to mount tmpfs";
  }

  test_helper::ScopedTempDir temp_dir;

  const char* kValidOptions[] = {
      "size=0",      "size=65536",  "size=0x1000",
      "size=01000",  "size=0xe",    "size=0x10e",
      "size=0x10ee", "size=0x10g",  "size=64k",
      "size=64K",    "size=16m",    "size=16M",
      "size=9g",     "size=9G",     "size=1t",
      "size=1T",     "size=1p",     "size=1P",
      "size=1e",     "size=1E",     "size=50%",
      "size=G",      "size=%",      "size=k%",
      "size=10k%",   "size=0x10g%", "size=18446744073709551616",
      "size=16E",
  };

  for (const char* option : kValidOptions) {
    auto mount_result =
        test_helper::ScopedMount::Mount("none", temp_dir.path(), "tmpfs", 0, option);
    ASSERT_THAT(mount_result, SyscallResultIsOk()) << "mount(tmpfs, " << option << ") failed";
  }

  const char* kInvalidOptions[] = {
      "size",     "size=",     "size=invalid", "size=08",   "size=0x",    "size=0X",   "size=0xk",
      "size=0x%", "size=0xg",  "size=0x10ge",  "size=+100", "size=-1",    "size= 100", "size=100 ",
      "size=9z",  "size=50%%", "size=10%k",    "size=10kk", "size=100k1", "size=k1",   "size=%1",
  };

  for (const char* option : kInvalidOptions) {
    EXPECT_THAT(test_helper::ScopedMount::Mount("none", temp_dir.path(), "tmpfs", 0, option),
                SyscallResultIsErrno(EINVAL))
        << "mount(tmpfs, " << option << ") unexpectedly succeeded";
  }
}

// Linux tmpfs `uid=` and `gid=` mount options accept a single leading `'+'` and reject double
// `'+'` or negative values with EINVAL.
TEST(TmpfsTest, UidAndGidAcceptLeadingPlus) {
  SKIP_UNLESS_PRIVILEGED(test_helper::HasSysAdmin()) << "need CAP_SYS_ADMIN to mount tmpfs";

  test_helper::ScopedTempDir temp_dir;

  struct ValidCase {
    const char* options;
    uid_t expected_uid;
    gid_t expected_gid;
  };
  constexpr ValidCase kValidCases[] = {
      {.options = "uid=+0,gid=+0", .expected_uid = 0, .expected_gid = 0},
      {.options = "uid=+1082,gid=+1083", .expected_uid = 1082, .expected_gid = 1083},
  };
  for (const auto& test_case : kValidCases) {
    auto mount_result =
        test_helper::ScopedMount::Mount("none", temp_dir.path(), "tmpfs", 0, test_case.options);
    ASSERT_THAT(mount_result, SyscallResultIsOk()) << "options: " << test_case.options;
    struct stat stat_buf = {};
    ASSERT_THAT(stat(temp_dir.path().c_str(), &stat_buf), SyscallSucceeds());
    EXPECT_EQ(stat_buf.st_uid, test_case.expected_uid) << "options: " << test_case.options;
    EXPECT_EQ(stat_buf.st_gid, test_case.expected_gid) << "options: " << test_case.options;
  }

  for (const char* invalid : {"uid=++0", "gid=++0", "uid=-1", "gid=-1"}) {
    EXPECT_THAT(test_helper::ScopedMount::Mount("none", temp_dir.path(), "tmpfs", 0, invalid),
                SyscallResultIsErrno(EINVAL))
        << "option: " << invalid;
  }
}

TEST(TmpfsTest, OpenTmpfileInRemovedDirSucceedsAndLinksIntoLiveDir) {
  if (!test_helper::IsStarnix() && !test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "need CAP_SYS_ADMIN to mount tmpfs";
  }

  test_helper::ScopedTempDir temp_dir;
  auto mount_result = test_helper::ScopedMount::Mount("none", temp_dir.path(), "tmpfs", 0, "");
  ASSERT_THAT(mount_result, SyscallResultIsOk());

  const std::string live_path = temp_dir.path() + "/live";
  const std::string dead_path = temp_dir.path() + "/dead";
  ASSERT_THAT(mkdir(live_path.c_str(), 0755), SyscallSucceeds());
  ASSERT_THAT(mkdir(dead_path.c_str(), 0755), SyscallSucceeds());

  fbl::unique_fd live_fd(open(live_path.c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(live_fd.get(), SyscallSucceeds());
  fbl::unique_fd dead_fd(open(dead_path.c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(dead_fd.get(), SyscallSucceeds());
  ASSERT_THAT(rmdir(dead_path.c_str()), SyscallSucceeds());

  // Creating an unnamed O_TMPFILE via "." in the removed tmpfs directory succeeds and can be
  // linked into a live directory on the same mount.
  fbl::unique_fd tmpfile_fd(openat(dead_fd.get(), ".", O_TMPFILE | O_RDWR, 0600));
  ASSERT_THAT(tmpfile_fd.get(), SyscallSucceeds());

  const std::string proc_fd_path = fxl::StringPrintf("/proc/self/fd/%d", tmpfile_fd.get());
  EXPECT_THAT(linkat(AT_FDCWD, proc_fd_path.c_str(), live_fd.get(), "live_link", AT_SYMLINK_FOLLOW),
              SyscallSucceeds());
}

void ExpectFdLinkCount(int fd, uint32_t expected) {
  struct stat st = {};
  ASSERT_THAT(fstat(fd, &st), SyscallSucceeds());
  EXPECT_EQ(st.st_nlink, expected);

  struct statx stx = {};
  ASSERT_THAT(syscall(SYS_statx, fd, "", AT_EMPTY_PATH, STATX_NLINK, &stx), SyscallSucceeds());
  EXPECT_NE(stx.stx_mask & STATX_NLINK, 0u);
  EXPECT_EQ(stx.stx_nlink, expected);
}

TEST(TmpfsTest, TmpfileLinkCount) {
  SKIP_UNLESS_PRIVILEGED(test_helper::HasSysAdmin()) << "need CAP_SYS_ADMIN to mount tmpfs";

  test_helper::ScopedTempDir temp_dir;
  auto mount_result = test_helper::ScopedMount::Mount("none", temp_dir.path(), "tmpfs", 0, nullptr);
  ASSERT_THAT(mount_result, SyscallResultIsOk());

  fbl::unique_fd tmpfile_fd(open(temp_dir.path().c_str(), O_TMPFILE | O_RDWR, 0600));
  ASSERT_THAT(tmpfile_fd.get(), SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(ExpectFdLinkCount(tmpfile_fd.get(), 0u));

  const std::string proc_fd_path = fxl::StringPrintf("/proc/self/fd/%d", tmpfile_fd.get());
  const std::string link1 = temp_dir.path() + "/link1";
  const std::string link2 = temp_dir.path() + "/link2";

  ASSERT_THAT(linkat(AT_FDCWD, proc_fd_path.c_str(), AT_FDCWD, link1.c_str(), AT_SYMLINK_FOLLOW),
              SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(ExpectFdLinkCount(tmpfile_fd.get(), 1u));

  ASSERT_THAT(linkat(AT_FDCWD, proc_fd_path.c_str(), AT_FDCWD, link2.c_str(), AT_SYMLINK_FOLLOW),
              SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(ExpectFdLinkCount(tmpfile_fd.get(), 2u));

  ASSERT_THAT(unlink(link1.c_str()), SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(ExpectFdLinkCount(tmpfile_fd.get(), 1u));

  ASSERT_THAT(unlink(link2.c_str()), SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(ExpectFdLinkCount(tmpfile_fd.get(), 0u));
}

TEST(TmpfsTest, TmpfileLinkCountWithEmptyPath) {
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_SYS_ADMIN, CAP_DAC_READ_SEARCH}))
      << "need CAP_SYS_ADMIN and CAP_DAC_READ_SEARCH";

  test_helper::ScopedTempDir temp_dir;
  auto mount_result = test_helper::ScopedMount::Mount("none", temp_dir.path(), "tmpfs", 0, nullptr);
  ASSERT_THAT(mount_result, SyscallResultIsOk());

  fbl::unique_fd tmpfile_fd(open(temp_dir.path().c_str(), O_TMPFILE | O_RDWR, 0600));
  ASSERT_THAT(tmpfile_fd.get(), SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(ExpectFdLinkCount(tmpfile_fd.get(), 0u));

  const std::string link_path = temp_dir.path() + "/empty_path_link";
  ASSERT_THAT(linkat(tmpfile_fd.get(), "", AT_FDCWD, link_path.c_str(), AT_EMPTY_PATH),
              SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(ExpectFdLinkCount(tmpfile_fd.get(), 1u));

  ASSERT_THAT(unlink(link_path.c_str()), SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(ExpectFdLinkCount(tmpfile_fd.get(), 0u));
}

TEST(TmpfsTest, TmpfileExclLinkCount) {
  SKIP_UNLESS_PRIVILEGED(test_helper::HasSysAdmin()) << "need CAP_SYS_ADMIN to mount tmpfs";

  test_helper::ScopedTempDir temp_dir;
  auto mount_result = test_helper::ScopedMount::Mount("none", temp_dir.path(), "tmpfs", 0, nullptr);
  ASSERT_THAT(mount_result, SyscallResultIsOk());

  fbl::unique_fd tmpfile_fd(open(temp_dir.path().c_str(), O_TMPFILE | O_EXCL | O_RDWR, 0600));
  ASSERT_THAT(tmpfile_fd.get(), SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(ExpectFdLinkCount(tmpfile_fd.get(), 0u));

  const std::string proc_fd_path = fxl::StringPrintf("/proc/self/fd/%d", tmpfile_fd.get());
  const std::string link_path = temp_dir.path() + "/cannot_link";
  EXPECT_THAT(
      linkat(AT_FDCWD, proc_fd_path.c_str(), AT_FDCWD, link_path.c_str(), AT_SYMLINK_FOLLOW),
      SyscallFailsWithErrno(ENOENT));
  ASSERT_NO_FATAL_FAILURE(ExpectFdLinkCount(tmpfile_fd.get(), 0u));
}

}  // namespace
