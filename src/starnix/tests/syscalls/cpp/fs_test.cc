// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <dirent.h>
#include <fcntl.h>
#include <grp.h>
#include <lib/fit/defer.h>
#include <sys/fsuid.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>

#include <linux/fs.h>

#ifndef FS_CASEFOLD_FL
#define FS_CASEFOLD_FL 0x40000000
#endif

#include <sys/sysmacros.h>
#include <sys/types.h>
#include <sys/uio.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

#include <algorithm>
#include <atomic>
#include <climits>
#include <cstdint>
#include <cstring>
#include <optional>
#include <string>
#include <thread>
#include <tuple>
#include <utility>
#include <vector>

#include <fbl/unique_fd.h>
#include <gmock/gmock.h>
#include <gtest/gtest.h>
#include <linux/capability.h>

#include "src/lib/files/directory.h"
#include "src/lib/files/file.h"
#include "src/lib/files/path.h"
#include "src/lib/fxl/strings/string_printf.h"
#include "src/starnix/tests/syscalls/cpp/capabilities_helper.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"
#include "third_party/android/platform/bionic/libc/kernel/uapi/linux/openat2.h"

#ifndef SYS_openat2
#define SYS_openat2 437
#endif

namespace {

std::vector<std::string> GetEntries(DIR *d) {
  std::vector<std::string> entries;

  errno = 0;
  struct dirent *entry;
  while ((entry = readdir(d)) != nullptr) {
    entries.push_back(entry->d_name);
  }
  EXPECT_EQ(errno, 0) << "readdir failed: " << strerror(errno);
  return entries;
}

TEST(FsTest, NoDuplicatedDoDirectories) {
  DIR *root_dir = opendir("/");
  std::vector<std::string> entries = GetEntries(root_dir);
  std::vector<std::string> dot_entries;
  std::copy_if(entries.begin(), entries.end(), std::back_inserter(dot_entries),
               [](const std::string &filename) { return filename == "." || filename == ".."; });
  closedir(root_dir);

  ASSERT_EQ(2u, dot_entries.size());
  ASSERT_NE(dot_entries[0], dot_entries[1]);
}

TEST(FsTest, ReadDirRespectsSeek) {
  DIR *root_dir = opendir("/");
  std::vector<std::string> entries = GetEntries(root_dir);
  closedir(root_dir);

  root_dir = opendir("/");
  readdir(root_dir);
  long position = telldir(root_dir);
  closedir(root_dir);
  root_dir = opendir("/");
  seekdir(root_dir, position);
  std::vector<std::string> next_entries = GetEntries(root_dir);
  closedir(root_dir);

  EXPECT_NE(next_entries[0], entries[0]);
  EXPECT_LT(next_entries.size(), entries.size());
  // Remove the first elements from entries
  entries.erase(entries.begin(), entries.begin() + (entries.size() - next_entries.size()));
  EXPECT_EQ(entries, next_entries);
}

TEST(FsTest, FchmodTest) {
  char *tmp = getenv("TEST_TMPDIR");
  std::string path = tmp == nullptr ? "/tmp/fchmodtest" : std::string(tmp) + "/fchmodtest";
  int fd = open(path.c_str(), O_WRONLY | O_CREAT | O_TRUNC, 0777);
  ASSERT_GE(fd, 0);
  ASSERT_EQ(fchmod(fd, S_IRWXU | S_IRWXG), 0);
  ASSERT_EQ(fchmod(fd, S_IRWXU | S_IRWXG | S_IFCHR), 0);
}

TEST(FsTest, DevTmpFsInitialDirectoryLinkCount) {
  auto mount_info = test_helper::ReadMountInfoLine("/dev");
  if (!mount_info || mount_info->fs_type != "devtmpfs") {
    GTEST_SKIP() << "/dev is not a devtmpfs mount, skipping test.";
  }

  struct stat st = {};
  ASSERT_THAT(stat("/dev", &st), SyscallSucceeds());
  // /dev is a devtmpfs instance containing initial subdirectories (e.g., /dev/shm, /dev/pts).
  // Under POSIX, each child subdirectory increments the parent's link count for its ".." entry,
  // so /dev must have at least 2 + 2 = 4 links.
  EXPECT_GE(st.st_nlink, 4u);
}

TEST(FsTest, RootAndStandardMountPermissions) {
  struct stat st = {};
  ASSERT_THAT(stat("/", &st), SyscallSucceeds());
  EXPECT_TRUE(S_ISDIR(st.st_mode));
  EXPECT_EQ(st.st_mode & 07777u, 0755u);

  ASSERT_THAT(stat("/dev", &st), SyscallSucceeds());
  EXPECT_TRUE(S_ISDIR(st.st_mode));
  EXPECT_EQ(st.st_mode & 07777u, 0755u);

  ASSERT_THAT(stat("/proc", &st), SyscallSucceeds());
  EXPECT_TRUE(S_ISDIR(st.st_mode));
  EXPECT_EQ(st.st_mode & 07777u, 0555u);

  ASSERT_THAT(stat("/sys", &st), SyscallSucceeds());
  EXPECT_TRUE(S_ISDIR(st.st_mode));
  EXPECT_EQ(st.st_mode & static_cast<mode_t>(S_IWGRP | S_IWOTH), 0u);
}

TEST(FsTest, DirectoryLinkCountAndRmdirEmptiness) {
  test_helper::ScopedTempDir temp_dir;
  std::string parent = temp_dir.path();

  struct stat parent_stat = {};
  ASSERT_THAT(stat(parent.c_str(), &parent_stat), SyscallSucceeds());
  nlink_t initial_nlink = parent_stat.st_nlink;

  std::string sub = parent + "/sub";
  ASSERT_THAT(mkdir(sub.c_str(), 0755), SyscallSucceeds());

  ASSERT_THAT(stat(parent.c_str(), &parent_stat), SyscallSucceeds());
  EXPECT_EQ(parent_stat.st_nlink, initial_nlink + 1);

  struct stat sub_stat = {};
  ASSERT_THAT(stat(sub.c_str(), &sub_stat), SyscallSucceeds());
  EXPECT_EQ(sub_stat.st_nlink, 2u);

  std::string file = sub + "/file.txt";
  int fd = open(file.c_str(), O_CREAT | O_WRONLY | O_EXCL, 0644);
  ASSERT_GE(fd, 0);
  close(fd);

  // Attempting to rmdir a non-empty directory must fail with ENOTEMPTY.
  EXPECT_THAT(rmdir(sub.c_str()), SyscallFailsWithErrno(ENOTEMPTY));

  // Unlink the file.
  ASSERT_THAT(unlink(file.c_str()), SyscallSucceeds());

  // Now rmdir on the empty directory succeeds and decrements parent link count.
  EXPECT_THAT(rmdir(sub.c_str()), SyscallSucceeds());
  ASSERT_THAT(stat(parent.c_str(), &parent_stat), SyscallSucceeds());
  EXPECT_EQ(parent_stat.st_nlink, initial_nlink);
}

TEST(FsTest, RenameDirectoryLinkCounts) {
  test_helper::ScopedTempDir temp_dir;
  std::string root = temp_dir.path();

  std::string parent1 = root + "/parent1";
  std::string parent2 = root + "/parent2";
  ASSERT_THAT(mkdir(parent1.c_str(), 0755), SyscallSucceeds());
  ASSERT_THAT(mkdir(parent2.c_str(), 0755), SyscallSucceeds());

  struct stat st = {};
  ASSERT_THAT(stat(parent1.c_str(), &st), SyscallSucceeds());
  nlink_t p1_initial = st.st_nlink;
  ASSERT_THAT(stat(parent2.c_str(), &st), SyscallSucceeds());
  nlink_t p2_initial = st.st_nlink;

  // 1. Move directory across parents to a new name.
  // parent1/dirA -> parent2/dirA
  std::string dir_a = parent1 + "/dirA";
  ASSERT_THAT(mkdir(dir_a.c_str(), 0755), SyscallSucceeds());
  ASSERT_THAT(stat(parent1.c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_nlink, p1_initial + 1);

  std::string p2_dir_a = parent2 + "/dirA";
  ASSERT_THAT(rename(dir_a.c_str(), p2_dir_a.c_str()), SyscallSucceeds());
  ASSERT_THAT(stat(parent1.c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_nlink, p1_initial);
  ASSERT_THAT(stat(parent2.c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_nlink, p2_initial + 1);

  // 2. Move directory across parents replacing an existing empty directory.
  // parent1/dirB -> parent2/dirA
  std::string dir_b = parent1 + "/dirB";
  ASSERT_THAT(mkdir(dir_b.c_str(), 0755), SyscallSucceeds());
  ASSERT_THAT(stat(parent1.c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_nlink, p1_initial + 1);

  ASSERT_THAT(rename(dir_b.c_str(), p2_dir_a.c_str()), SyscallSucceeds());
  ASSERT_THAT(stat(parent1.c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_nlink, p1_initial);
  ASSERT_THAT(stat(parent2.c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_nlink, p2_initial + 1);

  // 3. Rename directory within the same parent to a new name.
  // parent2/dirA -> parent2/dirC
  std::string p2_dir_c = parent2 + "/dirC";
  ASSERT_THAT(rename(p2_dir_a.c_str(), p2_dir_c.c_str()), SyscallSucceeds());
  ASSERT_THAT(stat(parent2.c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_nlink, p2_initial + 1);

  // 4. Rename directory within the same parent replacing an existing empty directory.
  // parent2/dirD -> parent2/dirC
  std::string p2_dir_d = parent2 + "/dirD";
  ASSERT_THAT(mkdir(p2_dir_d.c_str(), 0755), SyscallSucceeds());
  ASSERT_THAT(stat(parent2.c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_nlink, p2_initial + 2);

  ASSERT_THAT(rename(p2_dir_d.c_str(), p2_dir_c.c_str()), SyscallSucceeds());
  ASSERT_THAT(stat(parent2.c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_nlink, p2_initial + 1);
}

// This test passes non-null arguments and has other quirks that fail under sanitizers.
#if (!__has_feature(address_sanitizer))
TEST(FsTest, DevZeroAndNullQuirks) {
  // TODO(https://fxbug.dev/317285180) these fail on hosts > kernel 6.1 (e.g. Debian 13+)
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Not running with sysadmin capabilities, skipping suite.";
  }

  size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGESIZE));

  for (const auto path : {"/dev/zero", "/dev/null"}) {
    SCOPED_TRACE(path);
    int fd = open(path, O_RDWR);

    // Attempting to write with an invalid buffer pointer still successfully "writes" the specified
    // number of bytes.
    EXPECT_EQ(write(fd, nullptr, page_size), static_cast<ssize_t>(page_size));

    // write will report success up to the maximum number of bytes.
    ssize_t max_rw_count = 0x8000'0000 - page_size;
    EXPECT_EQ(write(fd, nullptr, max_rw_count), max_rw_count);

    // Attempting to write more than this reports a short write.
    EXPECT_EQ(write(fd, nullptr, max_rw_count + 1), max_rw_count);

    // Producing a range that goes outside the userspace accessible range does produce EFAULT.
    ssize_t implausibly_large_len = (1ll << 48);

    EXPECT_EQ(write(fd, nullptr, implausibly_large_len), -1);
    EXPECT_EQ(errno, EFAULT);

    // A pointer unlikely to be backed by real memory is successful.
    void *plausible_pointer = reinterpret_cast<void *>(1ll << 30);
    EXPECT_EQ(write(fd, plausible_pointer, 1), 1);

    // An implausible pointer is unsuccessful.
    void *implausible_pointer = reinterpret_cast<void *>(implausibly_large_len);
    EXPECT_EQ(write(fd, implausible_pointer, 1), -1);
    EXPECT_EQ(errno, EFAULT);

    // Passing an invalid iov pointer produces EFAULT.
    EXPECT_EQ(writev(fd, nullptr, 1), -1);
    EXPECT_EQ(errno, EFAULT);

    struct iovec iov_null_base_valid_length[] = {{
        .iov_base = nullptr,
        .iov_len = 1,
    }};

    // Passing a valid iov pointer with null base pointers "successfully" writes the number of bytes
    // specified in the entry.
    EXPECT_EQ(writev(fd, iov_null_base_valid_length, 1), 1);

    struct iovec iov_null_base_max_rw_count_length[] = {{
        .iov_base = nullptr,
        .iov_len = static_cast<size_t>(max_rw_count),
    }};
    EXPECT_EQ(writev(fd, iov_null_base_max_rw_count_length, 1), max_rw_count);

    struct iovec iov_null_base_max_rw_count_in_two_entries[] = {
        {
            .iov_base = nullptr,
            .iov_len = static_cast<size_t>(max_rw_count - 100),
        },
        {
            .iov_base = nullptr,
            .iov_len = 100,
        },
    };
    EXPECT_EQ(writev(fd, iov_null_base_max_rw_count_in_two_entries, 2), max_rw_count);

    struct iovec iov_null_base_max_rwcount_length_plus_one[] = {{
        .iov_base = nullptr,
        .iov_len = static_cast<size_t>(max_rw_count + 1),
    }};
    EXPECT_EQ(writev(fd, iov_null_base_max_rwcount_length_plus_one, 1), max_rw_count);

    struct iovec iov_null_base_max_rwcount_length_plus_one_in_two_entries[] = {
        {
            .iov_base = nullptr,
            .iov_len = static_cast<size_t>(max_rw_count - 100),
        },
        {
            .iov_base = nullptr,
            .iov_len = 101,
        },
    };
    EXPECT_EQ(writev(fd, iov_null_base_max_rwcount_length_plus_one_in_two_entries, 2),
              max_rw_count);

    // Implausibly large iov_len values still generate EFAULT.
    struct iovec iov_null_base_implausible_length[] = {{
        .iov_base = nullptr,
        .iov_len = static_cast<size_t>(implausibly_large_len),
    }};
    EXPECT_EQ(writev(fd, iov_null_base_implausible_length, 1), -1);
    EXPECT_EQ(errno, EFAULT);

    struct iovec iov_null_base_implausible_length_behind_max_rw_count[] = {
        {
            .iov_base = nullptr,
            .iov_len = static_cast<size_t>(max_rw_count),
        },
        {
            .iov_base = nullptr,
            .iov_len = static_cast<size_t>(implausibly_large_len),
        },
    };

    EXPECT_EQ(writev(fd, iov_null_base_implausible_length_behind_max_rw_count, 2), -1);
    EXPECT_EQ(errno, EFAULT);

    if (std::string(path) == "/dev/null") {
      // Reading any plausible number of bytes from an invalid buffer pointer into /dev/null
      // will successfully read 0 bytes.
      EXPECT_EQ(read(fd, nullptr, 1), 0);
      EXPECT_EQ(read(fd, nullptr, max_rw_count), 0);
      EXPECT_EQ(read(fd, nullptr, max_rw_count + 1), 0);
    }

    // Reading an implausibly large number of bytes from /dev/zero or /dev/null will fail with
    // EFAULT.
    EXPECT_EQ(read(fd, nullptr, implausibly_large_len), -1);
    EXPECT_EQ(errno, EFAULT);

    close(fd);
  }
}
#endif

TEST(FsTest, CreateExistingFileInReadonlyFilesystemReturnsEEXIST) {
  // This test requires that / is readonly.
  ASSERT_EQ(mkdir("/asdfasdf", 0777), -1);
  ASSERT_EQ(errno, EROFS);

  EXPECT_EQ(mkdir("/tmp", 0777), -1);
  EXPECT_EQ(errno, EEXIST);
}

constexpr uid_t kOwnerUid = 65534;
constexpr uid_t kNonOwnerUid = 65533;
constexpr gid_t kOwnerGid = 65534;
constexpr gid_t kNonOwnerGid = 65533;

constexpr uid_t kUser1Uid = 65532;
constexpr uid_t kUser2Uid = 65531;
constexpr gid_t kUser1Gid = 65532;
constexpr gid_t kUser2Gid = 65531;

class UtimensatTest : public ::testing::Test {
 protected:
  void SetUp() {
    if (!test_helper::HasSysAdmin()) {
      GTEST_SKIP() << "Not running with sysadmin capabilities, skipping.";
    }

    char dir_template[] = "/tmp/XXXXXX";
    ASSERT_NE(mkdtemp(dir_template), nullptr)
        << "failed to create test folder: " << std::strerror(errno);
    test_folder_ = std::string(dir_template);

    test_file_ = test_folder_ + "/testfile";
    int fd = open(test_file_.c_str(), O_RDWR | O_CREAT, 0666);
    ASSERT_NE(fd, -1) << "failed to create test file: " << std::strerror(errno);
    close(fd);

    ASSERT_EQ(chown(test_folder_.c_str(), kOwnerUid, kOwnerGid), 0);
    ASSERT_EQ(chmod(test_folder_.c_str(), 0777), 0);
    ASSERT_EQ(chmod(test_file_.c_str(), 0666), 0);
    ASSERT_EQ(chown(test_file_.c_str(), kOwnerUid, kOwnerGid), 0);
  }

  void TearDown() {
    if (test_file_.length() != 0) {
      ASSERT_EQ(remove(test_file_.c_str()), 0);
    }
    if (test_folder_.length() != 0) {
      ASSERT_EQ(remove(test_folder_.c_str()), 0);
    }
  }

  // test folder owned by kOwnerUid, perms 0o777
  std::string test_folder_;

  // test file owned by kOwnerUid, perms 0o666
  std::string test_file_;
};

bool change_ids(uid_t user, gid_t group) {
  return (setresgid(group, group, group) == 0) && (setresuid(user, user, user) == 0);
}

TEST_F(UtimensatTest, OwnerCanAlwaysSetTime) {
  ASSERT_EQ(chmod(test_file_.c_str(), 0), 0);

  // File owner can change time to now even without write perms.
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([this] {
    ASSERT_TRUE(change_ids(kOwnerUid, kOwnerGid));
    EXPECT_EQ(0, utimensat(-1, test_file_.c_str(), nullptr, 0))
        << "utimensat failed: " << std::strerror(errno);
  });

  EXPECT_TRUE(helper.WaitForChildren());

  // File owner can change time to any time without write perms.
  helper.RunInForkedProcess([this] {
    ASSERT_TRUE(change_ids(kOwnerUid, kOwnerGid));
    struct timespec times[2] = {{0, 0}};
    EXPECT_EQ(0, utimensat(-1, test_file_.c_str(), times, 0))
        << "utimensat failed: " << std::strerror(errno);
  });

  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(UtimensatTest, NonOwnerWithWriteAccessCanOnlySetTimeToNow) {
  ASSERT_EQ(chmod(test_file_.c_str(), 0), 0);

  // Non file owner cannot change time to now without write perms.
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([this] {
    ASSERT_TRUE(change_ids(kNonOwnerUid, kNonOwnerGid));
    EXPECT_NE(0, utimensat(-1, test_file_.c_str(), nullptr, 0));
  });
  EXPECT_TRUE(helper.WaitForChildren());

  // Non file owner can change time to now with write perms.
  ASSERT_EQ(chmod(test_file_.c_str(), 0006), 0);
  helper.RunInForkedProcess([this] {
    ASSERT_TRUE(change_ids(kNonOwnerUid, kNonOwnerGid));
    EXPECT_EQ(0, utimensat(-1, test_file_.c_str(), nullptr, 0))
        << "utimensat failed: " << std::strerror(errno);
  });
  EXPECT_TRUE(helper.WaitForChildren());

  // Non file owner cannot change time to some other value, even with write
  // perms.
  helper.RunInForkedProcess([this] {
    ASSERT_TRUE(change_ids(kNonOwnerUid, kNonOwnerGid));
    struct timespec times[2] = {{0, 0}};
    EXPECT_NE(0, utimensat(-1, test_file_.c_str(), times, 0));
  });

  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(UtimensatTest, NonOwnerWithCapabilitiesCanSetTime) {
  ASSERT_EQ(chmod(test_file_.c_str(), 0), 0);

  // Non file owner without write permissions can set the time to now with
  // either CAP_DAC_OVERRIDE or CAP_FOWNER capability.
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([this] {
    ASSERT_TRUE(test_helper::HasCapability(CAP_DAC_OVERRIDE));
    ASSERT_TRUE(test_helper::HasCapability(CAP_FOWNER));
    EXPECT_EQ(0, utimensat(-1, test_file_.c_str(), nullptr, 0))
        << "utimensat failed: " << std::strerror(errno);
  });
  EXPECT_TRUE(helper.WaitForChildren());

  helper.RunInForkedProcess([this] {
    test_helper::UnsetCapability(CAP_DAC_OVERRIDE);
    ASSERT_FALSE(test_helper::HasCapability(CAP_DAC_OVERRIDE));
    ASSERT_TRUE(test_helper::HasCapability(CAP_FOWNER));
    EXPECT_EQ(0, utimensat(-1, test_file_.c_str(), nullptr, 0))
        << "utimensat failed: " << std::strerror(errno);
  });
  EXPECT_TRUE(helper.WaitForChildren());

  helper.RunInForkedProcess([this] {
    test_helper::UnsetCapability(CAP_FOWNER);
    ASSERT_TRUE(test_helper::HasCapability(CAP_DAC_OVERRIDE));
    ASSERT_FALSE(test_helper::HasCapability(CAP_FOWNER));
    EXPECT_EQ(0, utimensat(-1, test_file_.c_str(), nullptr, 0))
        << "utimensat failed: " << std::strerror(errno);
  });
  EXPECT_TRUE(helper.WaitForChildren());

  helper.RunInForkedProcess([this] {
    test_helper::UnsetCapability(CAP_DAC_OVERRIDE);
    test_helper::UnsetCapability(CAP_FOWNER);
    ASSERT_FALSE(test_helper::HasCapability(CAP_DAC_OVERRIDE));
    ASSERT_FALSE(test_helper::HasCapability(CAP_FOWNER));
    EXPECT_NE(0, utimensat(-1, test_file_.c_str(), nullptr, 0));
  });
  EXPECT_TRUE(helper.WaitForChildren());

  // Non file owner without write permissions can set the time to some other
  // value with the CAP_FOWNER capability.
  helper.RunInForkedProcess([this] {
    test_helper::UnsetCapability(CAP_DAC_OVERRIDE);
    ASSERT_FALSE(test_helper::HasCapability(CAP_DAC_OVERRIDE));
    ASSERT_TRUE(test_helper::HasCapability(CAP_FOWNER));
    struct timespec times[2] = {{0, 0}};
    EXPECT_EQ(0, utimensat(-1, test_file_.c_str(), times, 0))
        << "utimensat failed: " << std::strerror(errno);
  });
  EXPECT_TRUE(helper.WaitForChildren());

  helper.RunInForkedProcess([this] {
    test_helper::UnsetCapability(CAP_DAC_OVERRIDE);
    test_helper::UnsetCapability(CAP_FOWNER);
    ASSERT_FALSE(test_helper::HasCapability(CAP_DAC_OVERRIDE));
    ASSERT_FALSE(test_helper::HasCapability(CAP_FOWNER));
    struct timespec times[2] = {{0, 0}};
    EXPECT_NE(0, utimensat(-1, test_file_.c_str(), times, 0));
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(UtimensatTest, CanSetOmitTimestampsWithoutPermissions) {
  // Non file owner without write permissions and without the CAP_DAC_OVERRIDE or
  // CAP_FOWNER capability can set the timestamps to UTIME_OMIT.
  ASSERT_EQ(chmod(test_file_.c_str(), 0), 0);
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([this] {
    test_helper::UnsetCapability(CAP_DAC_OVERRIDE);
    test_helper::UnsetCapability(CAP_FOWNER);
    ASSERT_FALSE(test_helper::HasCapability(CAP_DAC_OVERRIDE));
    ASSERT_FALSE(test_helper::HasCapability(CAP_FOWNER));
    struct timespec times[2] = {{0, UTIME_OMIT}, {0, UTIME_OMIT}};
    EXPECT_EQ(0, utimensat(-1, test_file_.c_str(), times, 0))
        << "utimensat failed: " << std::strerror(errno);
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(UtimensatTest, ReturnsEFAULTOnNullPathAndCWDDirFd) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([] {
    struct timespec times[2] = {{0, 0}};
    EXPECT_NE(0, syscall(SYS_utimensat, AT_FDCWD, nullptr, times, 0));
    EXPECT_EQ(errno, EFAULT);
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(UtimensatTest, ReturnsENOENTOnEmptyPath) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([] {
    EXPECT_NE(0, utimensat(-1, "", nullptr, 0));
    EXPECT_EQ(errno, ENOENT);
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

class CapDacTest : public ::testing::Test {
 protected:
  void SetUp() {
    if (!test_helper::HasSysAdmin()) {
      GTEST_SKIP() << "Not running with sysadmin capabilities, skipping.";
    }

    char dir_template[] = "/tmp/XXXXXX";
    ASSERT_NE(mkdtemp(dir_template), nullptr)
        << "failed to create test folder: " << std::strerror(errno);
    test_folder_ = std::string(dir_template);

    test_file_ = test_folder_ + "/testfile";
    int fd = open(test_file_.c_str(), O_RDWR | O_CREAT, 0666);
    ASSERT_NE(fd, -1) << "failed to create test file: " << std::strerror(errno);
    close(fd);

    ASSERT_EQ(chown(test_folder_.c_str(), kOwnerUid, kOwnerGid), 0);
    ASSERT_EQ(chmod(test_folder_.c_str(), 0777), 0);
    ASSERT_EQ(chmod(test_file_.c_str(), 0666), 0);
    ASSERT_EQ(chown(test_file_.c_str(), kOwnerUid, kOwnerGid), 0);
  }

  void TearDown() {
    if (test_file_.length() != 0) {
      ASSERT_EQ(remove(test_file_.c_str()), 0);
    }
    if (test_folder_.length() != 0) {
      ASSERT_EQ(remove(test_folder_.c_str()), 0);
    }
  }

  // test folder owned by kOwnerUid, perms 0o777
  std::string test_folder_;

  // test file owned by kOwnerUid, perms 0o666
  std::string test_file_;
};

TEST_F(CapDacTest, NonOwnerCanReadAndTraverseDirectoryWithDacOverrideOrReadSearch) {
  ASSERT_EQ(chmod(test_folder_.c_str(), 0), 0);

  // Unreadable directory is unreadable without CAP_DAC_* capabilities.
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([this] {
    test_helper::UnsetCapability(CAP_DAC_OVERRIDE);
    test_helper::UnsetCapability(CAP_DAC_READ_SEARCH);

    fbl::unique_fd fd(open(test_folder_.c_str(), O_RDONLY));
    EXPECT_FALSE(fd.is_valid()) << "open(O_RDONLY)";

    fd.reset(open(test_file_.c_str(), O_RDONLY));
    EXPECT_FALSE(fd.is_valid()) << "open(O_RDONLY)";
  });
  EXPECT_TRUE(helper.WaitForChildren());

  // Unreadable directory can be read and traversed with only CAP_DAC_READ_SEARCH.
  helper.RunInForkedProcess([this] {
    test_helper::UnsetCapability(CAP_DAC_OVERRIDE);
    ASSERT_TRUE(test_helper::HasCapability(CAP_DAC_READ_SEARCH));

    fbl::unique_fd fd(open(test_folder_.c_str(), O_RDONLY));
    EXPECT_TRUE(fd.is_valid()) << "open(O_RDONLY): " << std::strerror(errno);
    fd.reset(open(test_folder_.c_str(), O_RDWR));
    EXPECT_FALSE(fd.is_valid()) << "open(O_RDWR)";

    fd.reset(open(test_file_.c_str(), O_RDONLY));
    EXPECT_TRUE(fd.is_valid()) << "open(O_RDONLY): " << std::strerror(errno);
    // The file can also be written, since the caller still has write permission to it.
    fd.reset(open(test_file_.c_str(), O_RDWR));
    EXPECT_TRUE(fd.is_valid()) << "open(O_RDWR): " << std::strerror(errno);
  });
  EXPECT_TRUE(helper.WaitForChildren());

  // Unreadable directory can be read and traversed with only CAP_DAC_OVERRIDE.
  helper.RunInForkedProcess([this] {
    test_helper::UnsetCapability(CAP_DAC_READ_SEARCH);
    ASSERT_TRUE(test_helper::HasCapability(CAP_DAC_OVERRIDE));

    fbl::unique_fd fd(open(test_folder_.c_str(), O_RDONLY));
    EXPECT_TRUE(fd.is_valid()) << "open(O_RDONLY): " << std::strerror(errno);
    fd.reset(open(test_folder_.c_str(), O_RDWR));
    EXPECT_FALSE(fd.is_valid()) << "open(O_RDWR)";

    fd.reset(open(test_file_.c_str(), O_RDONLY));
    EXPECT_TRUE(fd.is_valid()) << "open(O_RDONLY): " << std::strerror(errno);
    // The file can also be written, since the caller still has write permission to it.
    fd.reset(open(test_file_.c_str(), O_RDWR));
    EXPECT_TRUE(fd.is_valid()) << "open(O_RDWR): " << std::strerror(errno);
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(CapDacTest, NonOwnerCanWriteDirectoryWithDacOverride) {
  ASSERT_EQ(chmod(test_folder_.c_str(), 0), 0);

  // Unwritable directory is unwritable without CAP_DAC_OVERRIDE capability.
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([this] {
    test_helper::UnsetCapability(CAP_DAC_OVERRIDE);
    test_helper::UnsetCapability(CAP_DAC_READ_SEARCH);
    std::string write_test_file = test_folder_ + "/testfile_without_dac_caps";
    fbl::unique_fd fd(open(write_test_file.c_str(), O_RDWR | O_CREAT, 0666));
    EXPECT_FALSE(fd.is_valid()) << "open(O_RDWR|O_CREAT) inside dir";
  });
  EXPECT_TRUE(helper.WaitForChildren());

  // Unwritable directory cannot be written with only CAP_DAC_READ_SEARCH.
  helper.RunInForkedProcess([this] {
    test_helper::UnsetCapability(CAP_DAC_OVERRIDE);
    ASSERT_TRUE(test_helper::HasCapability(CAP_DAC_READ_SEARCH));
    std::string write_test_file = test_folder_ + "/testfile_with_dac_read_search";
    fbl::unique_fd fd(open(write_test_file.c_str(), O_RDWR | O_CREAT, 0666));
    EXPECT_FALSE(fd.is_valid()) << "open(O_RDWR|O_CREAT) inside dir";
  });
  EXPECT_TRUE(helper.WaitForChildren());

  // Unwritable directory can be written with only CAP_DAC_OVERRIDE.
  helper.RunInForkedProcess([this] {
    test_helper::UnsetCapability(CAP_DAC_READ_SEARCH);
    ASSERT_TRUE(test_helper::HasCapability(CAP_DAC_OVERRIDE));

    std::string write_test_file = test_folder_ + "/testfile_with_dac_override";
    fbl::unique_fd fd(open(write_test_file.c_str(), O_RDWR | O_CREAT, 0666));
    EXPECT_TRUE(fd.is_valid()) << "open(O_RDWR|O_CREAT) inside dir: " << std::strerror(errno);
    ASSERT_EQ(remove(write_test_file.c_str()), 0) << "remove() test file: " << std::strerror(errno);
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(CapDacTest, NonOwnerCanReadFileWithDacOverrideOrReadSearch) {
  ASSERT_EQ(chmod(test_file_.c_str(), 0), 0);

  // Unreadable file is unreadable without CAP_DAC_* capabilities.
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([this] {
    test_helper::UnsetCapability(CAP_DAC_OVERRIDE);
    test_helper::UnsetCapability(CAP_DAC_READ_SEARCH);
    fbl::unique_fd fd(open(test_file_.c_str(), O_RDONLY));
    EXPECT_FALSE(fd.is_valid()) << "open(O_RDONLY)";
  });
  EXPECT_TRUE(helper.WaitForChildren());

  // Unreadable file can be read with only CAP_DAC_READ_SEARCH.
  helper.RunInForkedProcess([this] {
    test_helper::UnsetCapability(CAP_DAC_OVERRIDE);
    ASSERT_TRUE(test_helper::HasCapability(CAP_DAC_READ_SEARCH));
    fbl::unique_fd fd(open(test_file_.c_str(), O_RDONLY));
    EXPECT_TRUE(fd.is_valid()) << "open(O_RDONLY): " << std::strerror(errno);
    fd.reset(open(test_file_.c_str(), O_RDWR));
    EXPECT_FALSE(fd.is_valid()) << "open(O_RDWR)";
  });
  EXPECT_TRUE(helper.WaitForChildren());

  // Unreadable file can be read with only CAP_DAC_OVERRIDE.
  helper.RunInForkedProcess([this] {
    test_helper::UnsetCapability(CAP_DAC_READ_SEARCH);
    ASSERT_TRUE(test_helper::HasCapability(CAP_DAC_OVERRIDE));
    fbl::unique_fd fd(open(test_file_.c_str(), O_RDONLY));
    EXPECT_TRUE(fd.is_valid()) << "open(O_RDONLY): " << std::strerror(errno);
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(CapDacTest, NonOwnerCanWriteFileWithDacOverride) {
  ASSERT_EQ(chmod(test_file_.c_str(), 0), 0);

  // Unwritable file is unwritable without CAP_DAC_OVERRIDE capability.
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([this] {
    test_helper::UnsetCapability(CAP_DAC_OVERRIDE);
    fbl::unique_fd fd(open(test_file_.c_str(), O_WRONLY));
    EXPECT_FALSE(fd.is_valid()) << "open(O_WRONLY)";
  });
  EXPECT_TRUE(helper.WaitForChildren());

  // Unwritable file cannot be written with only CAP_DAC_READ_SEARCH.
  helper.RunInForkedProcess([this] {
    test_helper::UnsetCapability(CAP_DAC_OVERRIDE);
    ASSERT_TRUE(test_helper::HasCapability(CAP_DAC_READ_SEARCH));
    fbl::unique_fd fd(open(test_file_.c_str(), O_WRONLY));
    EXPECT_FALSE(fd.is_valid()) << "open(O_WRONLY)";
  });
  EXPECT_TRUE(helper.WaitForChildren());

  // Unwritable file can be written with only CAP_DAC_OVERRIDE.
  helper.RunInForkedProcess([this] {
    test_helper::UnsetCapability(CAP_DAC_READ_SEARCH);
    ASSERT_TRUE(test_helper::HasCapability(CAP_DAC_OVERRIDE));
    fbl::unique_fd fd(open(test_file_.c_str(), O_WRONLY));
    EXPECT_TRUE(fd.is_valid()) << "open(O_WRONLY): " << std::strerror(errno);
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(CapDacTest, CapDacReadSearchDoesNotPartiallySatisfyCombinedFileAccess) {
  // Write-only file for non-owner: granted is WRITE, missing READ.
  ASSERT_THAT(chmod(test_file_.c_str(), 0002), SyscallSucceeds());

  test_helper::ForkHelper helper;
  helper.KillChildrenOnDestroy();
  helper.RunInForkedProcess([this] {
    test_helper::UnsetCapability(CAP_DAC_OVERRIDE);
    ASSERT_TRUE(test_helper::HasCapability(CAP_DAC_READ_SEARCH));

    fbl::unique_fd rd_fd(open(test_file_.c_str(), O_RDONLY));
    EXPECT_THAT(rd_fd.get(), SyscallSucceeds());

    fbl::unique_fd wr_fd(open(test_file_.c_str(), O_WRONLY));
    EXPECT_THAT(wr_fd.get(), SyscallSucceeds());

    fbl::unique_fd rw_fd(open(test_file_.c_str(), O_RDWR));
    EXPECT_THAT(rw_fd.get(), SyscallFailsWithErrno(EACCES));
  });
  EXPECT_TRUE(helper.WaitForChildren());

  // Execute-only file for non-owner: granted is EXEC, missing READ.
  ASSERT_THAT(chmod(test_file_.c_str(), 0001), SyscallSucceeds());

  helper.RunInForkedProcess([this] {
    test_helper::UnsetCapability(CAP_DAC_OVERRIDE);
    ASSERT_TRUE(test_helper::HasCapability(CAP_DAC_READ_SEARCH));

    EXPECT_THAT(faccessat(AT_FDCWD, test_file_.c_str(), R_OK, AT_EACCESS), SyscallSucceeds());
    EXPECT_THAT(faccessat(AT_FDCWD, test_file_.c_str(), X_OK, AT_EACCESS), SyscallSucceeds());
    EXPECT_THAT(faccessat(AT_FDCWD, test_file_.c_str(), R_OK | X_OK, AT_EACCESS),
                SyscallFailsWithErrno(EACCES));
  });
  EXPECT_TRUE(helper.WaitForChildren());

  // Write-only directory for non-owner: granted is WRITE, missing READ.
  ASSERT_THAT(chmod(test_folder_.c_str(), 0002), SyscallSucceeds());

  helper.RunInForkedProcess([this] {
    test_helper::UnsetCapability(CAP_DAC_OVERRIDE);
    ASSERT_TRUE(test_helper::HasCapability(CAP_DAC_READ_SEARCH));

    EXPECT_THAT(faccessat(AT_FDCWD, test_folder_.c_str(), R_OK | W_OK, AT_EACCESS),
                SyscallFailsWithErrno(EACCES));
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(CapDacTest, PartialModeGrantCapabilitySemantics) {
  ASSERT_THAT(chown(test_folder_.c_str(), geteuid(), getegid()), SyscallSucceeds());
  ASSERT_THAT(chown(test_file_.c_str(), geteuid(), getegid()), SyscallSucceeds());

  test_helper::ForkHelper helper;
  auto run_with_cap = [&](int kept_cap, int dropped_cap, auto &&check) {
    helper.RunInForkedProcess([&] {
      test_helper::UnsetCapability(dropped_cap);
      ASSERT_TRUE(test_helper::HasCapability(kept_cap));
      check();
    });
    EXPECT_TRUE(helper.WaitForChildren());
  };

  // 1. Write-only file (0o200) owned by caller: CAP_DAC_READ_SEARCH allows O_RDONLY and mode
  // grants O_WRONLY, but O_RDWR and combined R_OK|W_OK or W_OK|X_OK must fail with EACCES.
  ASSERT_THAT(chmod(test_file_.c_str(), 0200), SyscallSucceeds());
  run_with_cap(CAP_DAC_READ_SEARCH, CAP_DAC_OVERRIDE, [this] {
    fbl::unique_fd rfd(open(test_file_.c_str(), O_RDONLY));
    EXPECT_THAT(rfd.get(), SyscallSucceeds());
    fbl::unique_fd wfd(open(test_file_.c_str(), O_WRONLY));
    EXPECT_THAT(wfd.get(), SyscallSucceeds());
    fbl::unique_fd rwfd(open(test_file_.c_str(), O_RDWR));
    EXPECT_THAT(rwfd.get(), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(faccessat(AT_FDCWD, test_file_.c_str(), R_OK | W_OK, AT_EACCESS),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(faccessat(AT_FDCWD, test_file_.c_str(), W_OK | X_OK, AT_EACCESS),
                SyscallFailsWithErrno(EACCES));
  });

  // With only CAP_DAC_OVERRIDE on 0o200 file: O_RDWR succeeds, but X_OK and W_OK|X_OK fail because
  // no execute bit is set on the file.
  run_with_cap(CAP_DAC_OVERRIDE, CAP_DAC_READ_SEARCH, [this] {
    fbl::unique_fd rwfd(open(test_file_.c_str(), O_RDWR));
    EXPECT_THAT(rwfd.get(), SyscallSucceeds());
    EXPECT_THAT(faccessat(AT_FDCWD, test_file_.c_str(), X_OK, AT_EACCESS),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(faccessat(AT_FDCWD, test_file_.c_str(), W_OK | X_OK, AT_EACCESS),
                SyscallFailsWithErrno(EACCES));
  });

  // 2. Exec-only file (0o100) owned by caller: CAP_DAC_READ_SEARCH allows R_OK and mode grants
  // X_OK, but R_OK|X_OK fails with EACCES; CAP_DAC_OVERRIDE allows R_OK|X_OK.
  ASSERT_THAT(chmod(test_file_.c_str(), 0100), SyscallSucceeds());
  run_with_cap(CAP_DAC_READ_SEARCH, CAP_DAC_OVERRIDE, [this] {
    EXPECT_THAT(faccessat(AT_FDCWD, test_file_.c_str(), R_OK, AT_EACCESS), SyscallSucceeds());
    EXPECT_THAT(faccessat(AT_FDCWD, test_file_.c_str(), X_OK, AT_EACCESS), SyscallSucceeds());
    EXPECT_THAT(faccessat(AT_FDCWD, test_file_.c_str(), R_OK | X_OK, AT_EACCESS),
                SyscallFailsWithErrno(EACCES));
  });

  run_with_cap(CAP_DAC_OVERRIDE, CAP_DAC_READ_SEARCH, [this] {
    EXPECT_THAT(faccessat(AT_FDCWD, test_file_.c_str(), R_OK | X_OK, AT_EACCESS),
                SyscallSucceeds());
  });

  // Non-owner execute bit (0o001) also satisfies CAP_DAC_OVERRIDE for R_OK|X_OK.
  ASSERT_THAT(chmod(test_file_.c_str(), 0001), SyscallSucceeds());
  run_with_cap(CAP_DAC_OVERRIDE, CAP_DAC_READ_SEARCH, [this] {
    EXPECT_THAT(faccessat(AT_FDCWD, test_file_.c_str(), X_OK, AT_EACCESS), SyscallSucceeds());
    EXPECT_THAT(faccessat(AT_FDCWD, test_file_.c_str(), R_OK | X_OK, AT_EACCESS),
                SyscallSucceeds());
  });

  // 3. Write-only directory (0o200) owned by caller: CAP_DAC_READ_SEARCH allows R_OK|X_OK and mode
  // grants W_OK, but combined R_OK|W_OK and W_OK|X_OK fail with EACCES; CAP_DAC_OVERRIDE allows
  // R_OK|W_OK|X_OK.
  ASSERT_THAT(chmod(test_folder_.c_str(), 0200), SyscallSucceeds());
  run_with_cap(CAP_DAC_READ_SEARCH, CAP_DAC_OVERRIDE, [this] {
    EXPECT_THAT(faccessat(AT_FDCWD, test_folder_.c_str(), R_OK | X_OK, AT_EACCESS),
                SyscallSucceeds());
    EXPECT_THAT(faccessat(AT_FDCWD, test_folder_.c_str(), W_OK, AT_EACCESS), SyscallSucceeds());
    EXPECT_THAT(faccessat(AT_FDCWD, test_folder_.c_str(), R_OK | W_OK, AT_EACCESS),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(faccessat(AT_FDCWD, test_folder_.c_str(), W_OK | X_OK, AT_EACCESS),
                SyscallFailsWithErrno(EACCES));
  });

  run_with_cap(CAP_DAC_OVERRIDE, CAP_DAC_READ_SEARCH, [this] {
    EXPECT_THAT(faccessat(AT_FDCWD, test_folder_.c_str(), R_OK | W_OK | X_OK, AT_EACCESS),
                SyscallSucceeds());
  });
}

class AccessTest : public ::testing::Test {
 protected:
  void SetUp() {
    SKIP_UNLESS_PRIVILEGED(getuid() == 0);

    ASSERT_THAT(chmod(test_folder_.path().c_str(), 0777), SyscallSucceeds());

    ASSERT_TRUE(CreateFile("only_user", 0700, kOwnerUid, kOwnerGid, only_user_file_));
    ASSERT_TRUE(CreateFile("everyone", 0777, kOwnerUid, kOwnerGid, everyone_file_));
  }

  bool CreateFile(const char *name, int mode, uid_t uid, gid_t gid, std::string &path) {
    path = test_folder_.path() + "/" + name;
    auto fd = fbl::unique_fd(open(path.c_str(), O_WRONLY | O_CREAT | O_TRUNC, mode));
    return fd.is_valid() && (chown(path.c_str(), uid, gid) == 0);
  }

  // World readable & writable test folder.
  test_helper::ScopedTempDir test_folder_;

  // File owned by kOwnerUid/Gid with permissions only granting owning user access.
  std::string only_user_file_;

  // File owned by kOwnerUid/Gid with permissions only granting everyone access.
  std::string everyone_file_;
};

TEST_F(AccessTest, ChecksAgainstRealCredsNonOwner) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_THAT(setresgid(kNonOwnerGid, kOwnerGid, 0), SyscallSucceeds());
    ASSERT_THAT(setresuid(kNonOwnerUid, kOwnerUid, 0), SyscallSucceeds());

    EXPECT_THAT(access(only_user_file_.c_str(), R_OK), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(access(everyone_file_.c_str(), R_OK), SyscallSucceeds());
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_F(AccessTest, ChecksAgainstRealCredsOwner) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_THAT(setresgid(kOwnerGid, kNonOwnerGid, 0), SyscallSucceeds());
    ASSERT_THAT(setresuid(kOwnerUid, kNonOwnerUid, 0), SyscallSucceeds());

    EXPECT_THAT(access(only_user_file_.c_str(), R_OK), SyscallSucceeds());
    EXPECT_THAT(access(everyone_file_.c_str(), R_OK), SyscallSucceeds());
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(AccessTest, X_OK) {
  test_helper::ForkHelper helper;

  std::string user_exec_file;
  ASSERT_TRUE(CreateFile("user_exec", 0100, kOwnerUid, kOwnerGid, user_exec_file));

  std::string everyone_exec_file;
  ASSERT_TRUE(CreateFile("everyone_exec", 0111, kOwnerUid, kOwnerGid, everyone_exec_file));

  std::string no_exec_file;
  ASSERT_TRUE(CreateFile("no_exec", 0600, kOwnerUid, kOwnerGid, no_exec_file));

  helper.RunInForkedProcess([&] {
    ASSERT_THAT(setresgid(kNonOwnerGid, kNonOwnerGid, 0), SyscallSucceeds());
    ASSERT_THAT(setresuid(kNonOwnerUid, kNonOwnerUid, 0), SyscallSucceeds());

    EXPECT_THAT(access(user_exec_file.c_str(), X_OK), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(access(everyone_exec_file.c_str(), X_OK), SyscallSucceeds());
    EXPECT_THAT(access(no_exec_file.c_str(), X_OK), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  helper.RunInForkedProcess([&] {
    ASSERT_THAT(setresgid(kOwnerGid, kOwnerGid, 0), SyscallSucceeds());
    ASSERT_THAT(setresuid(kOwnerUid, kOwnerUid, 0), SyscallSucceeds());

    EXPECT_THAT(access(user_exec_file.c_str(), X_OK), SyscallSucceeds());
    EXPECT_THAT(access(everyone_exec_file.c_str(), X_OK), SyscallSucceeds());
    EXPECT_THAT(access(no_exec_file.c_str(), X_OK), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  helper.RunInForkedProcess([&] {
    ASSERT_THAT(setresgid(0, 0, 0), SyscallSucceeds());
    ASSERT_THAT(setresuid(0, 0, 0), SyscallSucceeds());

    EXPECT_THAT(access(user_exec_file.c_str(), X_OK), SyscallSucceeds());
    EXPECT_THAT(access(everyone_exec_file.c_str(), X_OK), SyscallSucceeds());
    EXPECT_THAT(access(no_exec_file.c_str(), X_OK), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  helper.RunInForkedProcess([&] {
    ASSERT_THAT(setresuid(0, kNonOwnerUid, 0), SyscallSucceeds());
    test_helper::SetCapabilityEffective(CAP_DAC_OVERRIDE);

    EXPECT_THAT(faccessat(AT_FDCWD, user_exec_file.c_str(), X_OK, AT_EACCESS), SyscallSucceeds());
    EXPECT_THAT(faccessat(AT_FDCWD, everyone_exec_file.c_str(), X_OK, AT_EACCESS),
                SyscallSucceeds());
    EXPECT_THAT(faccessat(AT_FDCWD, no_exec_file.c_str(), X_OK, AT_EACCESS),
                SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  EXPECT_EQ(unlink(user_exec_file.c_str()), 0);
  EXPECT_EQ(unlink(everyone_exec_file.c_str()), 0);
  EXPECT_EQ(unlink(no_exec_file.c_str()), 0);
}

TEST_F(AccessTest, EaccessChecksAgainstEffectiveCredsNonOwner) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_THAT(setresgid(kOwnerGid, kNonOwnerGid, 0), SyscallSucceeds());
    ASSERT_THAT(setresuid(kOwnerUid, kNonOwnerUid, 0), SyscallSucceeds());

    EXPECT_THAT(faccessat(AT_FDCWD, only_user_file_.c_str(), R_OK, AT_EACCESS),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(faccessat(AT_FDCWD, everyone_file_.c_str(), R_OK, AT_EACCESS), SyscallSucceeds());
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(AccessTest, EaccessChecksAgainstEffectiveCredsOwner) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_THAT(setresgid(kNonOwnerGid, kOwnerGid, 0), SyscallSucceeds());
    ASSERT_THAT(setresuid(kNonOwnerUid, kOwnerUid, 0), SyscallSucceeds());

    EXPECT_THAT(faccessat(AT_FDCWD, only_user_file_.c_str(), R_OK, AT_EACCESS), SyscallSucceeds());
    EXPECT_THAT(faccessat(AT_FDCWD, everyone_file_.c_str(), R_OK, AT_EACCESS), SyscallSucceeds());
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_F(AccessTest, FsUidIgnoredUnlessEaccess) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_THAT(setresgid(kNonOwnerGid, kNonOwnerGid, kOwnerUid), SyscallSucceeds());
    ASSERT_THAT(setresuid(kNonOwnerUid, kNonOwnerUid, kOwnerUid), SyscallSucceeds());

    ASSERT_THAT(faccessat(AT_FDCWD, only_user_file_.c_str(), R_OK, AT_EACCESS),
                SyscallFailsWithErrno(EACCES));
    ASSERT_THAT(faccessat(AT_FDCWD, everyone_file_.c_str(), R_OK, AT_EACCESS), SyscallSucceeds());

    ASSERT_EQ(setfsuid(kOwnerUid), static_cast<int>(kNonOwnerUid));
    ASSERT_EQ(setfsuid(-1), static_cast<int>(kOwnerUid));

    // Even though the "fsuid" is the owning UID, access to the only-user access file is denied.
    EXPECT_THAT(faccessat(AT_FDCWD, only_user_file_.c_str(), R_OK, AT_EACCESS), SyscallSucceeds());
    EXPECT_THAT(faccessat(AT_FDCWD, only_user_file_.c_str(), R_OK, 0),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(access(only_user_file_.c_str(), R_OK), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(faccessat(AT_FDCWD, everyone_file_.c_str(), R_OK, AT_EACCESS), SyscallSucceeds());
  });
  EXPECT_TRUE(helper.WaitForChildren());

  helper.RunInForkedProcess([&] {
    ASSERT_THAT(setresgid(kOwnerGid, kOwnerGid, kNonOwnerUid), SyscallSucceeds());
    ASSERT_THAT(setresuid(kOwnerUid, kOwnerUid, kNonOwnerUid), SyscallSucceeds());

    ASSERT_THAT(faccessat(AT_FDCWD, only_user_file_.c_str(), R_OK, AT_EACCESS), SyscallSucceeds());
    ASSERT_THAT(faccessat(AT_FDCWD, everyone_file_.c_str(), R_OK, AT_EACCESS), SyscallSucceeds());

    ASSERT_EQ(setfsuid(kNonOwnerUid), static_cast<int>(kOwnerUid));
    ASSERT_EQ(setfsuid(-1), static_cast<int>(kNonOwnerUid));

    // Even though the "fsuid" is the owning UID, access to the only-user access file is denied.
    EXPECT_THAT(faccessat(AT_FDCWD, only_user_file_.c_str(), R_OK, AT_EACCESS),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(faccessat(AT_FDCWD, only_user_file_.c_str(), R_OK, 0), SyscallSucceeds());
    EXPECT_THAT(access(only_user_file_.c_str(), R_OK), SyscallSucceeds());
    EXPECT_THAT(faccessat(AT_FDCWD, everyone_file_.c_str(), R_OK, AT_EACCESS), SyscallSucceeds());
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

// Group permission checks use the filesystem GID, which access() sets to the real GID and
// AT_EACCESS leaves at the effective GID.
TEST_F(AccessTest, ChecksGroupAgainstFsGid) {
  std::string only_group_file;
  ASSERT_TRUE(CreateFile("only_group", 0040, kOwnerUid, kOwnerGid, only_group_file));

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_THAT(setgroups(0, nullptr), SyscallSucceeds());
    ASSERT_THAT(setresgid(kOwnerGid, kNonOwnerGid, 0), SyscallSucceeds());
    ASSERT_THAT(setresuid(kNonOwnerUid, kNonOwnerUid, 0), SyscallSucceeds());

    EXPECT_THAT(access(only_group_file.c_str(), R_OK), SyscallSucceeds());
    EXPECT_THAT(faccessat(AT_FDCWD, only_group_file.c_str(), R_OK, AT_EACCESS),
                SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  helper.RunInForkedProcess([&] {
    ASSERT_THAT(setgroups(0, nullptr), SyscallSucceeds());
    ASSERT_THAT(setresgid(kNonOwnerGid, kOwnerGid, 0), SyscallSucceeds());
    ASSERT_THAT(setresuid(kNonOwnerUid, kNonOwnerUid, 0), SyscallSucceeds());

    EXPECT_THAT(access(only_group_file.c_str(), R_OK), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(faccessat(AT_FDCWD, only_group_file.c_str(), R_OK, AT_EACCESS), SyscallSucceeds());
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

// setfsgid(2) changes the group used for file permission checks, but not for access().
TEST_F(AccessTest, FsGidIgnoredUnlessEaccess) {
  std::string only_group_file;
  ASSERT_TRUE(CreateFile("only_group", 0040, kOwnerUid, kOwnerGid, only_group_file));

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_THAT(setgroups(0, nullptr), SyscallSucceeds());
    ASSERT_THAT(setresgid(kNonOwnerGid, kNonOwnerGid, kOwnerGid), SyscallSucceeds());
    ASSERT_THAT(setresuid(kNonOwnerUid, kNonOwnerUid, 0), SyscallSucceeds());
    ASSERT_THAT(faccessat(AT_FDCWD, only_group_file.c_str(), R_OK, AT_EACCESS),
                SyscallFailsWithErrno(EACCES));

    ASSERT_EQ(setfsgid(kOwnerGid), static_cast<int>(kNonOwnerGid));
    ASSERT_EQ(setfsgid(-1), static_cast<int>(kOwnerGid));

    EXPECT_THAT(faccessat(AT_FDCWD, only_group_file.c_str(), R_OK, AT_EACCESS), SyscallSucceeds());
    EXPECT_THAT(access(only_group_file.c_str(), R_OK), SyscallFailsWithErrno(EACCES));
    fbl::unique_fd fd(open(only_group_file.c_str(), O_RDONLY));
    EXPECT_TRUE(fd.is_valid()) << "open(O_RDONLY): " << std::strerror(errno);
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

// access() for root users should use permitted capabilities instead of effective capabilities.
TEST_F(AccessTest, RootAccessCheckUsesPermittedCaps) {
  SKIP_UNLESS_PRIVILEGED(geteuid() == 0);
  SKIP_UNLESS_PRIVILEGED(test_helper::HasPermittedCapabilities({CAP_DAC_OVERRIDE}));

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    test_helper::UnsetCapabilityEffective(CAP_DAC_OVERRIDE);
    ASSERT_FALSE(test_helper::HasCapabilityEffective(CAP_DAC_OVERRIDE));
    EXPECT_THAT(access(only_user_file_.c_str(), W_OK), SyscallSucceeds());
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

// faccessat() with AT_EACCESS for root users should check against the effective capability set.
TEST_F(AccessTest, RootAccessCheckWithAtEaccessUsesEffectiveCaps) {
  SKIP_UNLESS_PRIVILEGED(geteuid() == 0);
  SKIP_UNLESS_PRIVILEGED(test_helper::HasPermittedCapabilities({CAP_DAC_OVERRIDE}));

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    test_helper::UnsetCapabilityEffective(CAP_DAC_OVERRIDE);
    ASSERT_FALSE(test_helper::HasCapabilityEffective(CAP_DAC_OVERRIDE));
    EXPECT_THAT(faccessat(AT_FDCWD, only_user_file_.c_str(), W_OK, AT_EACCESS),
                SyscallFailsWithErrno(EACCES));
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

// access() for non-root users should use an empty set of capabilities.
TEST_F(AccessTest, NonRootAccessCheckUsesEmptyCaps) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_THAT(setresuid(kNonOwnerUid, 0, 0), SyscallSucceeds());
    test_helper::SetCapabilityEffective(CAP_DAC_OVERRIDE);
    ASSERT_TRUE(test_helper::HasCapabilityEffective(CAP_DAC_OVERRIDE));
    EXPECT_THAT(access(only_user_file_.c_str(), R_OK), SyscallFailsWithErrno(EACCES));
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

// faccessat() with AT_EACCESS for non-root users should check against the effective capability set.
TEST_F(AccessTest, NonRootAccessCheckWithAtEaccessUsesEffectiveCaps) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_THAT(setresuid(0, kNonOwnerUid, 0), SyscallSucceeds());
    test_helper::SetCapabilityEffective(CAP_DAC_OVERRIDE);
    ASSERT_TRUE(test_helper::HasCapabilityEffective(CAP_DAC_OVERRIDE));
    EXPECT_THAT(faccessat(AT_FDCWD, only_user_file_.c_str(), R_OK, AT_EACCESS), SyscallSucceeds());
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

std::optional<std::string> MountOverlayFs(const std::string &temp_dir) {
  EXPECT_FALSE(temp_dir.empty());

  std::string overlay = temp_dir + "/overlay";
  EXPECT_THAT(mkdir(overlay.c_str(), S_IRWXU), SyscallSucceeds());

  std::string lower = temp_dir + "/lower";
  EXPECT_THAT(mkdir(lower.c_str(), S_IRWXU), SyscallSucceeds());

  std::string upper = temp_dir + "/upper";
  EXPECT_THAT(mkdir(upper.c_str(), S_IRWXU), SyscallSucceeds());

  std::string work = temp_dir + "/work";
  EXPECT_THAT(mkdir(work.c_str(), S_IRWXU), SyscallSucceeds());

  std::string options = fxl::StringPrintf("lowerdir=%s,upperdir=%s,workdir=%s", lower.c_str(),
                                          upper.c_str(), work.c_str());

  int res = mount(nullptr, overlay.c_str(), "overlay", 0, options.c_str());
  EXPECT_EQ(res, 0) << "mount: " << std::strerror(errno);

  if (res != 0) {
    return std::nullopt;
  }

  return overlay;
}

std::optional<std::string> MountTmpFs(const std::string &temp_dir) {
  std::string temp = temp_dir + "/tmp";
  EXPECT_THAT(mkdir(temp.c_str(), S_IRWXU), SyscallSucceeds());

  int res = mount(nullptr, temp.c_str(), "tmpfs", 0, "");
  EXPECT_EQ(res, 0) << "mount: " << std::strerror(errno);

  if (res != 0) {
    return std::nullopt;
  }

  return temp;
}

class FsMountTest
    : public testing::TestWithParam<std::optional<std::string> (*)(const std::string &)> {
 protected:
  void SetUp() override {
    // TODO(https://fxbug.dev/317285180) don't skip on baseline
    if (!test_helper::HasSysAdmin()) {
      GTEST_SKIP() << "Not running with sysadmin capabilities, skipping suite.";
    }
    auto mounter = GetParam();
    auto mounted = mounter(temp_dir_.path());
    ASSERT_TRUE(mounted.has_value()) << "failed to mount fs";
    mount_path_ = mounted.value();

    // Directory Permissions: owner can do everything, user and other can search.
    constexpr int kDirPerms = S_IRWXU | S_IXGRP | S_IXOTH;

    ASSERT_THAT(chmod(mount_path_.c_str(), kDirPerms), SyscallSucceeds());
    ASSERT_THAT(chmod(temp_dir_.path().c_str(), kDirPerms), SyscallSucceeds());
  }

  test_helper::ScopedTempDir temp_dir_;
  std::string mount_path_;
};

INSTANTIATE_TEST_SUITE_P(TmpFs, FsMountTest, ::testing::Values(MountTmpFs));
INSTANTIATE_TEST_SUITE_P(OverlayFs, FsMountTest, ::testing::Values(MountOverlayFs));

TEST_P(FsMountTest, CantBypassDirectoryPermissions) {
  std::string user1_folder = mount_path_ + "/user1";
  ASSERT_THAT(mkdir(user1_folder.c_str(), S_IRWXU), SyscallSucceeds());
  ASSERT_THAT(chown(user1_folder.c_str(), kUser1Uid, kUser1Gid), SyscallSucceeds());

  std::string user2_folder = mount_path_ + "/user2";
  ASSERT_THAT(mkdir(user2_folder.c_str(), S_IRWXU), SyscallSucceeds());
  ASSERT_THAT(chown(user2_folder.c_str(), kUser2Uid, kUser2Gid), SyscallSucceeds());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(change_ids(kUser2Uid, kUser2Gid));
    test_helper::DropAllCapabilities();

    // We should be able to create files in user2's directory.
    std::string file_path = user2_folder + "/test_file";
    int fd = open(file_path.c_str(), O_RDWR | O_CREAT | O_EXCL, S_IRUSR | S_IWUSR);
    EXPECT_NE(fd, -1) << "open " << file_path << ": " << std::strerror(errno);
    if (fd != -1) {
      close(fd);
      EXPECT_EQ(unlink(file_path.c_str()), 0);
    }

    // We shouldn't be able to create files in user1's directory.
    file_path = user1_folder + "/test_file";
    fd = open(file_path.c_str(), O_RDWR | O_CREAT | O_EXCL, S_IRUSR | S_IWUSR);
    EXPECT_EQ(fd, -1);
    EXPECT_EQ(errno, EACCES);
    if (fd != -1) {
      close(fd);
      EXPECT_EQ(unlink(file_path.c_str()), 0);
    }
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_P(FsMountTest, UnlinkAndRenameRequireDirectorySearchPermission) {
  std::string user1_folder = mount_path_ + "/user1";
  ASSERT_THAT(mkdir(user1_folder.c_str(), S_IRWXU), SyscallSucceeds());
  ASSERT_THAT(chown(user1_folder.c_str(), kUser1Uid, kUser1Gid), SyscallSucceeds());

  std::string other_folder = mount_path_ + "/other";
  ASSERT_THAT(mkdir(other_folder.c_str(), S_IRWXU), SyscallSucceeds());
  ASSERT_THAT(chown(other_folder.c_str(), kUser1Uid, kUser1Gid), SyscallSucceeds());

  std::string cached_file = user1_folder + "/file";
  {
    fbl::unique_fd fd(open(cached_file.c_str(), O_RDWR | O_CREAT | O_EXCL, S_IRWXU));
    ASSERT_TRUE(fd.is_valid()) << "open: " << std::strerror(errno);
  }
  ASSERT_THAT(chown(cached_file.c_str(), kUser1Uid, kUser1Gid), SyscallSucceeds());

  std::string cached_subdir = user1_folder + "/subdir";
  ASSERT_THAT(mkdir(cached_subdir.c_str(), S_IRWXU), SyscallSucceeds());
  ASSERT_THAT(chown(cached_subdir.c_str(), kUser1Uid, kUser1Gid), SyscallSucceeds());

  std::string other_file = other_folder + "/other_file";
  {
    fbl::unique_fd fd(open(other_file.c_str(), O_RDWR | O_CREAT | O_EXCL, S_IRWXU));
    ASSERT_TRUE(fd.is_valid()) << "open: " << std::strerror(errno);
  }
  ASSERT_THAT(chown(other_file.c_str(), kUser1Uid, kUser1Gid), SyscallSucceeds());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_TRUE(change_ids(kUser1Uid, kUser1Gid));
    test_helper::DropAllCapabilities();

    // Populate the directory entry cache before removing search permission.
    struct stat st{};
    ASSERT_THAT(stat(cached_file.c_str(), &st), SyscallSucceeds());
    ASSERT_THAT(stat(cached_subdir.c_str(), &st), SyscallSucceeds());
    ASSERT_THAT(stat(other_file.c_str(), &st), SyscallSucceeds());

    // Make user1_folder write-only (no S_IXUSR search permission).
    ASSERT_THAT(chmod(user1_folder.c_str(), S_IWUSR), SyscallSucceeds());

    // Unlink and rmdir must fail with EACCES even when the target entry is cached, and must not
    // leak file type errors (EISDIR / ENOTDIR) or existence (ENOENT).
    EXPECT_THAT(unlink(cached_file.c_str()), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(unlink(cached_subdir.c_str()), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(unlink((user1_folder + "/nonexistent").c_str()), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(rmdir(cached_subdir.c_str()), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(rmdir(cached_file.c_str()), SyscallFailsWithErrno(EACCES));

    // Rename out of or into the write-only directory must fail with EACCES even when the source
    // or replaced target entry is cached.
    EXPECT_THAT(rename(cached_file.c_str(), (other_folder + "/moved").c_str()),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(rename(other_file.c_str(), cached_file.c_str()), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(rename(other_file.c_str(), (user1_folder + "/new_target").c_str()),
                SyscallFailsWithErrno(EACCES));

    ASSERT_THAT(chmod(user1_folder.c_str(), S_IRWXU), SyscallSucceeds());
    EXPECT_THAT(unlink(cached_file.c_str()), SyscallSucceeds());
    EXPECT_THAT(rmdir(cached_subdir.c_str()), SyscallSucceeds());
    EXPECT_THAT(unlink(other_file.c_str()), SyscallSucceeds());
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_P(FsMountTest, CreateWithDifferentModes) {
  std::string user1_folder = mount_path_ + "/user1";
  ASSERT_THAT(mkdir(user1_folder.c_str(), S_IRWXU), SyscallSucceeds());
  ASSERT_THAT(chown(user1_folder.c_str(), kUser1Uid, kUser1Gid), SyscallSucceeds());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([user1_folder] {
    ASSERT_TRUE(change_ids(kUser1Uid, kUser1Gid));
    test_helper::DropAllCapabilities();

    const mode_t old_umask = umask(0);
    constexpr mode_t kModeMask = 0777;
    auto clean_umask = fit::defer([old_umask]() { umask(old_umask); });

    for (mode_t mode = 0000; mode <= 0777; mode++) {
      SCOPED_TRACE(fxl::StringPrintf("Mode: %o", mode));

      std::string file_path = fxl::StringPrintf("%s/create.%o", user1_folder.c_str(), mode);
      {
        fbl::unique_fd fd(open(file_path.c_str(), O_RDWR | O_CREAT | O_EXCL, mode));
        EXPECT_TRUE(fd.is_valid()) << "open: " << std::strerror(errno);
      }

      auto cleanup =
          fit::defer([file_path]() { EXPECT_THAT(unlink(file_path.c_str()), SyscallSucceeds()); });

      struct stat file_stat;
      EXPECT_THAT(stat(file_path.c_str(), &file_stat), SyscallSucceeds());
      EXPECT_TRUE(file_stat.st_mode & S_IFREG) << "not a regular file";
      EXPECT_EQ(file_stat.st_mode & kModeMask, mode) << "wrong permissions";
    }
  });
}

TEST_P(FsMountTest, ChmodWithDifferentModes) {
  std::string user1_folder = mount_path_ + "/user1";
  ASSERT_THAT(mkdir(user1_folder.c_str(), S_IRWXU), SyscallSucceeds());
  ASSERT_THAT(chown(user1_folder.c_str(), kUser1Uid, kUser1Gid), SyscallSucceeds());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([user1_folder] {
    ASSERT_TRUE(change_ids(kUser1Uid, kUser1Gid));
    test_helper::DropAllCapabilities();
    const mode_t old_umask = umask(0);
    constexpr mode_t kModeMask = 0777;
    auto clean_umask = fit::defer([old_umask]() { umask(old_umask); });

    for (mode_t mode = 0000; mode <= 0777; mode++) {
      SCOPED_TRACE(fxl::StringPrintf("Mode: %o", mode));

      std::string file_path = fxl::StringPrintf("%s/chmod.%o", user1_folder.c_str(), mode);
      {
        fbl::unique_fd fd(open(file_path.c_str(), O_RDWR | O_CREAT | O_EXCL, S_IRUSR | S_IWUSR));
        EXPECT_TRUE(fd.is_valid()) << "open: " << std::strerror(errno);
      }
      auto cleanup =
          fit::defer([file_path]() { EXPECT_THAT(unlink(file_path.c_str()), SyscallSucceeds()); });

      EXPECT_THAT(chmod(file_path.c_str(), mode), SyscallSucceeds());

      struct stat file_stat;
      EXPECT_THAT(stat(file_path.c_str(), &file_stat), SyscallSucceeds());
      EXPECT_TRUE(file_stat.st_mode & S_IFREG) << "not a regular file";
      EXPECT_EQ(file_stat.st_mode & kModeMask, mode) << "wrong permissions";
    }
  });
}

TEST_P(FsMountTest, ChownMinusOneSucceeds) {
  // Executing chown(file, -1, -1) should almost always work.
  std::string user1_file = files::JoinPath(mount_path_, "user1_file");
  close(SAFE_SYSCALL(creat(user1_file.c_str(), S_IRWXU)));
  SAFE_SYSCALL(chown(user1_file.c_str(), kUser1Uid, kUser1Gid));

  test_helper::ForkHelper helper;

  // Running as the same user.
  helper.RunInForkedProcess([user1_file] {
    ASSERT_TRUE(change_ids(kUser1Uid, kUser1Gid));
    test_helper::DropAllCapabilities();

    EXPECT_THAT(chown(user1_file.c_str(), -1, -1), SyscallSucceeds());
  });
  EXPECT_TRUE(helper.WaitForChildren());

  // Running as a different user.
  helper.RunInForkedProcess([user1_file] {
    ASSERT_TRUE(change_ids(kUser2Uid, kUser2Gid));
    test_helper::DropAllCapabilities();

    EXPECT_THAT(chown(user1_file.c_str(), -1, -1), SyscallSucceeds());
  });
  EXPECT_TRUE(helper.WaitForChildren());

  SAFE_SYSCALL(unlink(user1_file.c_str()));
}

TEST_P(FsMountTest, ChownMinusOneNoPathAccessFails) {
  // Executing chown(file, -1, -1) fails if we can't resolve the path.
  std::string user1_folder = files::JoinPath(mount_path_, "user1_folder");
  std::string user1_file = files::JoinPath(user1_folder, "user1_file");
  SAFE_SYSCALL(mkdir(user1_folder.c_str(), S_IRWXU));  // user2 can't access.

  SAFE_SYSCALL(chown(user1_folder.c_str(), kUser1Uid, kUser1Gid));
  close(SAFE_SYSCALL(creat(user1_file.c_str(), S_IRWXU)));
  SAFE_SYSCALL(chown(user1_file.c_str(), kUser1Uid, kUser1Gid));

  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([user1_folder, user1_file] {
    ASSERT_TRUE(change_ids(kUser2Uid, kUser2Gid));
    test_helper::DropAllCapabilities();

    EXPECT_THAT(chown(user1_folder.c_str(), -1, -1), SyscallSucceeds());
    EXPECT_THAT(chown(user1_file.c_str(), -1, -1), SyscallFailsWithErrno(EACCES));
  });
  EXPECT_TRUE(helper.WaitForChildren());

  SAFE_SYSCALL(unlink(user1_file.c_str()));
}

TEST_P(FsMountTest, ChownMinusOneOnSIDFileFails) {
  // Executing chown(file, -1, -1) fails if the file is set-ID.
  std::string user1_file = files::JoinPath(mount_path_, "user1_file");
  close(SAFE_SYSCALL(creat(user1_file.c_str(), 0)));
  SAFE_SYSCALL(chown(user1_file.c_str(), kUser1Uid, kUser1Gid));

  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([user1_file] {
    SAFE_SYSCALL(chmod(user1_file.c_str(), S_ISUID));
    ASSERT_TRUE(change_ids(kUser2Uid, kUser2Gid));
    test_helper::DropAllCapabilities();

    EXPECT_THAT(chown(user1_file.c_str(), -1, -1), SyscallFailsWithErrno(EPERM));
  });
  EXPECT_TRUE(helper.WaitForChildren());

  // The file should still be set-user-ID even after failure.
  struct stat file_stat{};
  SAFE_SYSCALL(stat(user1_file.c_str(), &file_stat));
  EXPECT_NE(file_stat.st_mode & S_ISUID, 0U);

  helper.RunInForkedProcess([user1_file] {
    SAFE_SYSCALL(chmod(user1_file.c_str(), S_ISGID | S_IXGRP));
    ASSERT_TRUE(change_ids(kUser2Uid, kUser2Gid));
    test_helper::DropAllCapabilities();

    EXPECT_THAT(chown(user1_file.c_str(), -1, -1), SyscallFailsWithErrno(EPERM));
  });
  EXPECT_TRUE(helper.WaitForChildren());

  // The file should still be set-group-ID even after failure.
  SAFE_SYSCALL(stat(user1_file.c_str(), &file_stat));
  EXPECT_EQ(file_stat.st_mode & (S_ISGID | S_IXGRP), (unsigned int)(S_ISGID | S_IXGRP));

  // But not if we are the owners.
  helper.RunInForkedProcess([user1_file] {
    ASSERT_TRUE(change_ids(kUser1Uid, kUser1Gid));
    test_helper::DropAllCapabilities();

    EXPECT_THAT(chown(user1_file.c_str(), -1, -1), SyscallSucceeds());
  });
  EXPECT_TRUE(helper.WaitForChildren());

  // Doing a successful chown should have dropped the set-user-ID bit of the file.
  SAFE_SYSCALL(stat(user1_file.c_str(), &file_stat));
  EXPECT_EQ(file_stat.st_mode & S_ISUID, 0U);

  SAFE_SYSCALL(unlink(user1_file.c_str()));
}

TEST_P(FsMountTest, ChownSameOwnerAndGroupFails) {
  // Executing chown explicitly specifying owner and gid (instead of -1), fails
  // if we are not owners.
  std::string user1_file = files::JoinPath(mount_path_, "user1_file");
  close(SAFE_SYSCALL(creat(user1_file.c_str(), S_IRWXU)));
  SAFE_SYSCALL(chmod(user1_file.c_str(), S_IRWXU));
  SAFE_SYSCALL(chown(user1_file.c_str(), kUser1Uid, kUser1Gid));

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([user1_file] {
    ASSERT_TRUE(change_ids(kUser2Uid, kUser2Gid));
    test_helper::DropAllCapabilities();

    EXPECT_THAT(chown(user1_file.c_str(), kUser1Uid, kUser1Gid), SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(chown(user1_file.c_str(), -1, kUser1Gid), SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(chown(user1_file.c_str(), kUser1Uid, -1), SyscallFailsWithErrno(EPERM));
  });
  EXPECT_TRUE(helper.WaitForChildren());

  SAFE_SYSCALL(unlink(user1_file.c_str()));
}

// The owner of a file may change its group to a group that it is a member of, as determined by the
// filesystem GID and the supplementary groups, not by the effective GID.
TEST_P(FsMountTest, OwnerChownChecksGroupAgainstFsGid) {
  std::string user1_file = files::JoinPath(mount_path_, "user1_file");
  close(SAFE_SYSCALL(creat(user1_file.c_str(), S_IRWXU)));
  SAFE_SYSCALL(chown(user1_file.c_str(), kUser1Uid, kUser1Gid));

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([user1_file] {
    ASSERT_THAT(setgroups(0, nullptr), SyscallSucceeds());
    ASSERT_THAT(setresgid(kUser2Gid, kUser1Gid, kUser1Gid), SyscallSucceeds());
    ASSERT_EQ(setfsgid(kUser2Gid), static_cast<int>(kUser1Gid));
    ASSERT_THAT(setresuid(kUser1Uid, kUser1Uid, kUser1Uid), SyscallSucceeds());
    test_helper::DropAllCapabilities();
    ASSERT_EQ(setfsgid(-1), static_cast<int>(kUser2Gid));

    // The filesystem GID is a member of kUser2Gid, but not of the effective GID kUser1Gid.
    EXPECT_THAT(chown(user1_file.c_str(), -1, kUser2Gid), SyscallSucceeds());
    EXPECT_THAT(chown(user1_file.c_str(), -1, kUser1Gid), SyscallFailsWithErrno(EPERM));
  });
  EXPECT_TRUE(helper.WaitForChildren());

  struct stat file_stat;
  SAFE_SYSCALL(stat(user1_file.c_str(), &file_stat));
  EXPECT_EQ(file_stat.st_gid, kUser2Gid);

  SAFE_SYSCALL(unlink(user1_file.c_str()));
}

// Only the owner of a file, as determined by the filesystem UID, may change its group.
TEST_P(FsMountTest, OwnerChownChecksOwnerAgainstFsUid) {
  std::string user1_file = files::JoinPath(mount_path_, "user1_file");
  close(SAFE_SYSCALL(creat(user1_file.c_str(), S_IRWXU)));
  SAFE_SYSCALL(chown(user1_file.c_str(), kUser1Uid, kUser1Gid));

  test_helper::ForkHelper helper;
  // The effective UID owns the file, but the filesystem UID does not.
  helper.RunInForkedProcess([user1_file] {
    ASSERT_THAT(setgroups(0, nullptr), SyscallSucceeds());
    ASSERT_THAT(setresgid(kUser1Gid, kUser1Gid, kUser1Gid), SyscallSucceeds());
    ASSERT_THAT(setresuid(kUser2Uid, kUser1Uid, kUser1Uid), SyscallSucceeds());
    ASSERT_EQ(setfsuid(kUser2Uid), static_cast<int>(kUser1Uid));
    test_helper::DropAllCapabilities();
    ASSERT_EQ(setfsuid(-1), static_cast<int>(kUser2Uid));

    EXPECT_THAT(chown(user1_file.c_str(), -1, kUser1Gid), SyscallFailsWithErrno(EPERM));
  });
  EXPECT_TRUE(helper.WaitForChildren());

  // The filesystem UID owns the file, but the effective UID does not.
  helper.RunInForkedProcess([user1_file] {
    ASSERT_THAT(setgroups(0, nullptr), SyscallSucceeds());
    ASSERT_THAT(setresgid(kUser1Gid, kUser1Gid, kUser1Gid), SyscallSucceeds());
    ASSERT_THAT(setresuid(kUser1Uid, kUser2Uid, kUser2Uid), SyscallSucceeds());
    ASSERT_EQ(setfsuid(kUser1Uid), static_cast<int>(kUser2Uid));
    test_helper::DropAllCapabilities();
    ASSERT_EQ(setfsuid(-1), static_cast<int>(kUser1Uid));

    EXPECT_THAT(chown(user1_file.c_str(), -1, kUser1Gid), SyscallSucceeds());
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

// Runs `fn` in a forked child switched to `(uid, gid)` with only `effective_caps` raised in the
// effective capability set (or all capabilities dropped when empty).
template <typename Fn>
void RunAsUserWithCaps(test_helper::ForkHelper &helper, uid_t uid, gid_t gid,
                       const std::vector<int> &effective_caps, Fn &&fn) {
  helper.RunInForkedProcess([uid, gid, effective_caps, fn = std::forward<Fn>(fn)]() mutable {
    ASSERT_TRUE(
        test_helper::SwitchToUnprivilegedUser(uid, gid, /*keep_caps=*/!effective_caps.empty()));
    if (effective_caps.empty()) {
      test_helper::DropAllCapabilities();
    } else {
      for (int cap : effective_caps) {
        test_helper::SetCapabilityEffective(cap);
      }
    }
    for (int cap : {CAP_CHOWN, CAP_FOWNER, CAP_FSETID}) {
      const bool expected =
          std::find(effective_caps.begin(), effective_caps.end(), cap) != effective_caps.end();
      ASSERT_EQ(test_helper::HasCapabilityEffective(cap), expected);
    }
    fn();
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

void ExpectFileStat(const std::string &path, uid_t expected_uid, gid_t expected_gid,
                    mode_t mode_mask, mode_t expected_mode_bits) {
  struct stat file_stat{};
  ASSERT_THAT(stat(path.c_str(), &file_stat), SyscallSucceeds());
  EXPECT_EQ(file_stat.st_uid, expected_uid);
  EXPECT_EQ(file_stat.st_gid, expected_gid);
  EXPECT_EQ(file_stat.st_mode & mode_mask, expected_mode_bits);
}

// The owner of a file may pass the file's existing GID to `chown()` even when not a member of that
// group, while changing to another group they do not belong to still fails with `EPERM`.
TEST_P(FsMountTest, OwnerChownExistingGroupWithoutMembershipSucceeds) {
  std::string user1_file = files::JoinPath(mount_path_, "user1_file");
  fbl::unique_fd fd(creat(user1_file.c_str(), S_IRWXU));
  ASSERT_THAT(fd.get(), SyscallSucceeds());
  fd.reset();
  auto cleanup = fit::defer([&] { unlink(user1_file.c_str()); });
  ASSERT_THAT(chown(user1_file.c_str(), kUser1Uid, kUser2Gid), SyscallSucceeds());
  ASSERT_THAT(chmod(user1_file.c_str(), S_ISUID | S_IRWXU), SyscallSucceeds());

  test_helper::ForkHelper helper;
  helper.KillChildrenOnDestroy();
  RunAsUserWithCaps(helper, kUser1Uid, kUser1Gid, {}, [user1_file] {
    EXPECT_THAT(chown(user1_file.c_str(), -1, kUser2Gid), SyscallSucceeds());
    EXPECT_THAT(chown(user1_file.c_str(), kUser1Uid, kUser2Gid), SyscallSucceeds());
    EXPECT_THAT(chown(user1_file.c_str(), -1, kOwnerGid), SyscallFailsWithErrno(EPERM));
  });

  ASSERT_NO_FATAL_FAILURE(ExpectFileStat(user1_file, kUser1Uid, kUser2Gid, S_ISUID, 0U));
}

// Clearing `S_ISUID` or `S_ISGID` (with `S_IXGRP`) during `chown()` requires either file ownership
// or `CAP_FOWNER`, not `CAP_CHOWN`.
TEST_P(FsMountTest, ChownSuidFileCapabilityRequirements) {
  if (!test_helper::IsStarnix() &&
      (!test_helper::HasCapability(CAP_SETUID) || !test_helper::HasCapability(CAP_SETGID) ||
       !test_helper::HasCapability(CAP_CHOWN) || !test_helper::HasCapability(CAP_FOWNER))) {
    GTEST_SKIP() << "Requires CAP_SETUID, CAP_SETGID, CAP_CHOWN, and CAP_FOWNER";
  }

  std::string user1_file = files::JoinPath(mount_path_, "user1_suid_file");
  fbl::unique_fd fd(creat(user1_file.c_str(), 0));
  ASSERT_THAT(fd.get(), SyscallSucceeds());
  fd.reset();
  auto cleanup = fit::defer([&] { unlink(user1_file.c_str()); });
  auto reset_file = [&](mode_t mode) {
    ASSERT_THAT(chown(user1_file.c_str(), kUser1Uid, kUser1Gid), SyscallSucceeds());
    ASSERT_THAT(chmod(user1_file.c_str(), mode), SyscallSucceeds());
  };

  test_helper::ForkHelper helper;
  helper.KillChildrenOnDestroy();

  constexpr mode_t kSidMask = S_ISUID | S_ISGID;
  const mode_t kSidModes[] = {
      static_cast<mode_t>(S_ISUID | S_IRWXU),
      static_cast<mode_t>(S_ISGID | S_IRWXU | S_IXGRP),
  };

  // Non-owner with only `CAP_CHOWN` cannot `chown()` a SUID/SGID file, even with `(-1, -1)` or
  // when changing ownership to themselves.
  for (const mode_t sid_mode : kSidModes) {
    SCOPED_TRACE(fxl::StringPrintf("Mode: %o", sid_mode));
    ASSERT_NO_FATAL_FAILURE(reset_file(sid_mode));
    RunAsUserWithCaps(helper, kUser2Uid, kUser2Gid, {CAP_CHOWN}, [user1_file] {
      EXPECT_THAT(chown(user1_file.c_str(), -1, -1), SyscallFailsWithErrno(EPERM));
      EXPECT_THAT(chown(user1_file.c_str(), kUser2Uid, -1), SyscallFailsWithErrno(EPERM));
      EXPECT_THAT(chown(user1_file.c_str(), -1, kUser2Gid), SyscallFailsWithErrno(EPERM));
    });
    ASSERT_NO_FATAL_FAILURE(
        ExpectFileStat(user1_file, kUser1Uid, kUser1Gid, kSidMask, sid_mode & kSidMask));
  }

  // Non-owner with only `CAP_FOWNER` fails when specifying an explicit UID (requires `CAP_CHOWN`),
  // but succeeds on `chown(-1, -1)` and clears `S_ISUID` / `S_ISGID`.
  for (const mode_t sid_mode : kSidModes) {
    SCOPED_TRACE(fxl::StringPrintf("Mode: %o", sid_mode));
    ASSERT_NO_FATAL_FAILURE(reset_file(sid_mode));
    RunAsUserWithCaps(helper, kUser2Uid, kUser2Gid, {CAP_FOWNER}, [user1_file] {
      EXPECT_THAT(chown(user1_file.c_str(), kUser1Uid, -1), SyscallFailsWithErrno(EPERM));
      EXPECT_THAT(chown(user1_file.c_str(), -1, -1), SyscallSucceeds());
    });
    ASSERT_NO_FATAL_FAILURE(ExpectFileStat(user1_file, kUser1Uid, kUser1Gid, kSidMask, 0U));
  }

  // Non-owner with both `CAP_CHOWN` and `CAP_FOWNER` can change ownership and clear `S_ISUID`.
  ASSERT_NO_FATAL_FAILURE(reset_file(S_ISUID | S_IRWXU));
  RunAsUserWithCaps(helper, kUser2Uid, kUser2Gid, {CAP_CHOWN, CAP_FOWNER}, [user1_file] {
    EXPECT_THAT(chown(user1_file.c_str(), kUser2Uid, -1), SyscallSucceeds());
  });
  ASSERT_NO_FATAL_FAILURE(ExpectFileStat(user1_file, kUser2Uid, kUser1Gid, S_ISUID, 0U));

  // File owner with only `CAP_CHOWN` (no `CAP_FOWNER`) can change ownership and clear `S_ISUID`.
  ASSERT_NO_FATAL_FAILURE(reset_file(S_ISUID | S_IRWXU));
  RunAsUserWithCaps(helper, kUser1Uid, kUser1Gid, {CAP_CHOWN}, [user1_file] {
    EXPECT_THAT(chown(user1_file.c_str(), kUser2Uid, -1), SyscallSucceeds());
  });
  ASSERT_NO_FATAL_FAILURE(ExpectFileStat(user1_file, kUser2Uid, kUser1Gid, S_ISUID, 0U));
}

// `S_ISGID` without `S_IXGRP` indicates mandatory locking rather than set-group-ID: non-owner
// `chown()` still requires `CAP_FOWNER`, and `S_ISGID` is only preserved if the caller is in the
// file's original group or holds `CAP_FSETID`.
TEST_P(FsMountTest, ChownMandatoryLockingSgidCapabilityRequirements) {
  if (!test_helper::IsStarnix() &&
      (!test_helper::HasCapability(CAP_SETUID) || !test_helper::HasCapability(CAP_SETGID) ||
       !test_helper::HasCapability(CAP_CHOWN) || !test_helper::HasCapability(CAP_FOWNER) ||
       !test_helper::HasCapability(CAP_FSETID))) {
    GTEST_SKIP() << "Requires CAP_SETUID, CAP_SETGID, CAP_CHOWN, CAP_FOWNER, and CAP_FSETID";
  }

  std::string user1_file = files::JoinPath(mount_path_, "user1_mandatory_lock_file");
  fbl::unique_fd fd(creat(user1_file.c_str(), 0));
  ASSERT_THAT(fd.get(), SyscallSucceeds());
  fd.reset();
  auto cleanup = fit::defer([&] { unlink(user1_file.c_str()); });

  struct TestCase {
    const char *name;
    std::vector<int> caps;
    uid_t target_uid;
    gid_t target_gid;
    int expected_errno;
    uid_t expected_uid;
    gid_t expected_gid;
    bool expect_sgid_preserved;
  };

  constexpr mode_t kMandatoryLockMode = S_ISGID | S_IRUSR | S_IWUSR | S_IRGRP | S_IROTH;
  const std::vector<TestCase> kCases = {
      {
          .name = "non_owner_no_caps",
          .caps = {},
          .target_uid = static_cast<uid_t>(-1),
          .target_gid = static_cast<gid_t>(-1),
          .expected_errno = EPERM,
          .expected_uid = kUser1Uid,
          .expected_gid = kUser1Gid,
          .expect_sgid_preserved = true,
      },
      {
          .name = "non_owner_cap_chown_only",
          .caps = {CAP_CHOWN},
          .target_uid = kUser2Uid,
          .target_gid = static_cast<gid_t>(-1),
          .expected_errno = EPERM,
          .expected_uid = kUser1Uid,
          .expected_gid = kUser1Gid,
          .expect_sgid_preserved = true,
      },
      {
          .name = "non_owner_cap_fowner_only",
          .caps = {CAP_FOWNER},
          .target_uid = static_cast<uid_t>(-1),
          .target_gid = static_cast<gid_t>(-1),
          .expected_errno = 0,
          .expected_uid = kUser1Uid,
          .expected_gid = kUser1Gid,
          .expect_sgid_preserved = false,
      },
      {
          .name = "non_owner_cap_fowner_and_fsetid",
          .caps = {CAP_FOWNER, CAP_FSETID},
          .target_uid = static_cast<uid_t>(-1),
          .target_gid = static_cast<gid_t>(-1),
          .expected_errno = 0,
          .expected_uid = kUser1Uid,
          .expected_gid = kUser1Gid,
          .expect_sgid_preserved = true,
      },
      {
          // Clears `S_ISGID` even when changing the file's group to the caller's own GID.
          .name = "non_owner_cap_chown_and_fowner_to_own_gid",
          .caps = {CAP_CHOWN, CAP_FOWNER},
          .target_uid = kUser2Uid,
          .target_gid = kUser2Gid,
          .expected_errno = 0,
          .expected_uid = kUser2Uid,
          .expected_gid = kUser2Gid,
          .expect_sgid_preserved = false,
      },
      {
          .name = "non_owner_cap_chown_fowner_fsetid",
          .caps = {CAP_CHOWN, CAP_FOWNER, CAP_FSETID},
          .target_uid = kUser2Uid,
          .target_gid = static_cast<gid_t>(-1),
          .expected_errno = 0,
          .expected_uid = kUser2Uid,
          .expected_gid = kUser1Gid,
          .expect_sgid_preserved = true,
      },
  };

  test_helper::ForkHelper helper;
  helper.KillChildrenOnDestroy();

  for (const TestCase &tc : kCases) {
    SCOPED_TRACE(tc.name);
    ASSERT_THAT(chown(user1_file.c_str(), kUser1Uid, kUser1Gid), SyscallSucceeds());
    ASSERT_THAT(chmod(user1_file.c_str(), kMandatoryLockMode), SyscallSucceeds());

    RunAsUserWithCaps(helper, kUser2Uid, kUser2Gid, tc.caps, [user1_file, &tc] {
      if (tc.expected_errno == 0) {
        EXPECT_THAT(chown(user1_file.c_str(), tc.target_uid, tc.target_gid), SyscallSucceeds());
      } else {
        EXPECT_THAT(chown(user1_file.c_str(), tc.target_uid, tc.target_gid),
                    SyscallFailsWithErrno(tc.expected_errno));
      }
    });

    ASSERT_NO_FATAL_FAILURE(ExpectFileStat(user1_file, tc.expected_uid, tc.expected_gid, S_ISGID,
                                           tc.expect_sgid_preserved ? S_ISGID : 0U));
  }
}

TEST_P(FsMountTest, ChownOnSUIDFileDropsSUIDBit) {
  std::string user1_file = files::JoinPath(mount_path_, "user1_file");
  close(SAFE_SYSCALL(creat(user1_file.c_str(), 0)));
  SAFE_SYSCALL(chown(user1_file.c_str(), kUser1Uid, kUser1Gid));

  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([user1_file] {
    ASSERT_TRUE(change_ids(kUser1Uid, kUser1Gid));
    test_helper::DropAllCapabilities();

    for (mode_t mode = 0000; mode <= 0777; mode++) {
      SCOPED_TRACE(fxl::StringPrintf("Mode: %o", mode));
      SAFE_SYSCALL(chmod(user1_file.c_str(), S_ISUID | mode));
      SAFE_SYSCALL(chown(user1_file.c_str(), -1, -1));

      struct stat file_stat{};
      SAFE_SYSCALL(stat(user1_file.c_str(), &file_stat));
      EXPECT_EQ(file_stat.st_mode & S_ISUID, 0U);
    }
  });

  EXPECT_TRUE(helper.WaitForChildren());
}
TEST_P(FsMountTest, ChownOnSGIDFileDropsSGIDBit) {
  std::string user1_file = files::JoinPath(mount_path_, "user1_file");
  close(SAFE_SYSCALL(creat(user1_file.c_str(), 0)));
  SAFE_SYSCALL(chown(user1_file.c_str(), kUser1Uid, kUser1Gid));

  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([user1_file] {
    ASSERT_TRUE(change_ids(kUser1Uid, kUser1Gid));
    test_helper::DropAllCapabilities();

    for (mode_t mode = 0000; mode <= 0777; mode++) {
      SCOPED_TRACE(fxl::StringPrintf("Mode: %o", mode));
      SAFE_SYSCALL(chmod(user1_file.c_str(), S_ISGID | mode));
      SAFE_SYSCALL(chown(user1_file.c_str(), -1, -1));

      struct stat file_stat{};
      SAFE_SYSCALL(stat(user1_file.c_str(), &file_stat));
      if (mode & S_IXGRP) {
        // The set-group-ID bit only takes effect if the file is
        // group-executable. Otherwise it has other meaning and should not drop
        // that bit upon chown.
        EXPECT_EQ(file_stat.st_mode & S_ISGID, 0U);
      } else {
        EXPECT_NE(file_stat.st_mode & S_ISGID, 0U);
      }
    }
  });

  EXPECT_TRUE(helper.WaitForChildren());
}

void VerifyNoOpChownAndChmodUpdateCtime(const std::string &path, bool require_minus_one_ctime) {
  fbl::unique_fd fd(open(path.c_str(), O_RDWR | O_CREAT | O_EXCL, 0644));
  ASSERT_TRUE(fd.is_valid()) << "open: " << std::strerror(errno);

  struct stat prev{};
  ASSERT_THAT(fstat(fd.get(), &prev), SyscallSucceeds());

  auto check_ctime = [&](auto op, bool require_advance) {
    ASSERT_TRUE(test_helper::WaitForCtimeTick(prev.st_ctim));
    ASSERT_THAT(op(), SyscallSucceeds());
    struct stat after{};
    ASSERT_THAT(fstat(fd.get(), &after), SyscallSucceeds());
    if (require_advance) {
      EXPECT_GT(std::tie(after.st_ctim.tv_sec, after.st_ctim.tv_nsec),
                std::tie(prev.st_ctim.tv_sec, prev.st_ctim.tv_nsec));
    } else {
      EXPECT_GE(std::tie(after.st_ctim.tv_sec, after.st_ctim.tv_nsec),
                std::tie(prev.st_ctim.tv_sec, prev.st_ctim.tv_nsec));
    }
    prev = after;
  };

  {
    SCOPED_TRACE("fchown(-1, -1)");
    ASSERT_NO_FATAL_FAILURE(check_ctime(
        [&] { return fchown(fd.get(), static_cast<uid_t>(-1), static_cast<gid_t>(-1)); },
        require_minus_one_ctime));
  }

  const std::pair<uid_t, gid_t> noop_chown_cases[] = {
      {prev.st_uid, static_cast<gid_t>(-1)},
      {static_cast<uid_t>(-1), prev.st_gid},
      {prev.st_uid, prev.st_gid},
  };
  for (const auto [uid, gid] : noop_chown_cases) {
    SCOPED_TRACE(fxl::StringPrintf("fchown(%d, %d)", static_cast<int>(uid), static_cast<int>(gid)));
    ASSERT_NO_FATAL_FAILURE(check_ctime([&] { return fchown(fd.get(), uid, gid); }, true));
  }

  SCOPED_TRACE("fchmod(same_mode)");
  ASSERT_NO_FATAL_FAILURE(check_ctime(
      [&] { return fchmod(fd.get(), prev.st_mode & static_cast<mode_t>(07777)); }, true));
}

// Verify that no-op `fchown()` (all combinations of `-1` and current UID/GID) and same-mode
// `fchmod()` advance `st_ctim`.
// Regression test for https://fxbug.dev/591938580.
TEST_P(FsMountTest, NoOpChownAndChmodUpdateCtime) {
  VerifyNoOpChownAndChmodUpdateCtime(files::JoinPath(mount_path_, "noop_ctime_file"),
                                     /*require_minus_one_ctime=*/true);
}

// Verify that POSIX-required no-op `fchown()` (at least one of current UID/GID specified) and
// same-mode `fchmod()` advance `st_ctim` on mutable storage (Fxfs-backed `RemoteFs` on Starnix).
// POSIX permits leaving `st_ctim` unchanged when both owner and group are `-1`.
// Regression test for https://fxbug.dev/591938580.
TEST(FsTest, NoOpChownAndChmodUpdateCtimeOnMutableStorage) {
  const char *dir = getenv("MUTABLE_STORAGE");
  if (test_helper::IsStarnix()) {
    ASSERT_NE(dir, nullptr) << "MUTABLE_STORAGE environment variable is not set.";
  }
  test_helper::ScopedTempDir temp_dir(dir == nullptr ? "/tmp" : dir);
  ASSERT_FALSE(temp_dir.path().empty());
  VerifyNoOpChownAndChmodUpdateCtime(files::JoinPath(temp_dir.path(), "noop_ctime_file"),
                                     /*require_minus_one_ctime=*/false);
}

// Verify that repeating identical explicit timestamps via `utimensat()` still advances `st_ctim`,
// while `[UTIME_OMIT, UTIME_OMIT]` does not.
TEST_P(FsMountTest, UtimensatRepeatedTimestampsUpdateCtime) {
  std::string path = files::JoinPath(mount_path_, "utimensat_ctime_file");
  fbl::unique_fd fd(open(path.c_str(), O_RDWR | O_CREAT | O_EXCL, 0644));
  ASSERT_TRUE(fd.is_valid()) << "open: " << std::strerror(errno);

  const struct timespec explicit_both[2] = {
      {.tv_sec = 2000, .tv_nsec = 0},
      {.tv_sec = 3000, .tv_nsec = 0},
  };
  ASSERT_THAT(utimensat(AT_FDCWD, path.c_str(), explicit_both, 0), SyscallSucceeds());

  struct stat prev{};
  ASSERT_THAT(fstat(fd.get(), &prev), SyscallSucceeds());

  const struct timespec repeated_cases[][2] = {
      {{.tv_sec = 2000, .tv_nsec = 0}, {.tv_sec = 3000, .tv_nsec = 0}},
      {{.tv_sec = 2000, .tv_nsec = 0}, {.tv_sec = 0, .tv_nsec = UTIME_OMIT}},
      {{.tv_sec = 0, .tv_nsec = UTIME_OMIT}, {.tv_sec = 3000, .tv_nsec = 0}},
  };
  for (const auto &times : repeated_cases) {
    ASSERT_TRUE(test_helper::WaitForCtimeTick(prev.st_ctim));
    ASSERT_THAT(utimensat(AT_FDCWD, path.c_str(), times, 0), SyscallSucceeds());
    struct stat after{};
    ASSERT_THAT(fstat(fd.get(), &after), SyscallSucceeds());
    EXPECT_GT(std::tie(after.st_ctim.tv_sec, after.st_ctim.tv_nsec),
              std::tie(prev.st_ctim.tv_sec, prev.st_ctim.tv_nsec));
    prev = after;
  }

  // `[UTIME_OMIT, UTIME_OMIT]` is a no-op and must not advance `st_ctim`.
  const struct timespec omit_both[2] = {
      {.tv_sec = 0, .tv_nsec = UTIME_OMIT},
      {.tv_sec = 0, .tv_nsec = UTIME_OMIT},
  };
  ASSERT_TRUE(test_helper::WaitForCtimeTick(prev.st_ctim));
  ASSERT_THAT(utimensat(AT_FDCWD, path.c_str(), omit_both, 0), SyscallSucceeds());
  struct stat after{};
  ASSERT_THAT(fstat(fd.get(), &after), SyscallSucceeds());
  EXPECT_EQ(std::tie(after.st_ctim.tv_sec, after.st_ctim.tv_nsec),
            std::tie(prev.st_ctim.tv_sec, prev.st_ctim.tv_nsec));
}

TEST_P(FsMountTest, OpenWithTruncAndCreatOnReadOnlyFsReturnsEROFS) {
  std::string lock_file = mount_path_ + "/lock";
  int fd = SAFE_SYSCALL(open(lock_file.c_str(), O_CREAT | O_RDWR, 0600));
  close(fd);

  SAFE_SYSCALL(chown(lock_file.c_str(), kUser1Uid, kUser1Gid));

  // Remount filesystem as read-only.
  SAFE_SYSCALL(
      mount(nullptr, mount_path_.c_str(), "ignored", MS_REMOUNT | MS_BIND | MS_RDONLY, ""));
  auto cleanup = fit::defer([this]() {
    SAFE_SYSCALL(mount(nullptr, mount_path_.c_str(), "ignored", MS_REMOUNT | MS_BIND, ""));
  });

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([lock_file] {
    ASSERT_TRUE(change_ids(kUser1Uid, kUser1Gid));
    test_helper::DropAllCapabilities();

    int fd = open(lock_file.c_str(), O_RDWR | O_CREAT | O_TRUNC, 0666);
    int saved_errno = errno;
    EXPECT_EQ(fd, -1);
    EXPECT_EQ(saved_errno, EROFS) << std::strerror(saved_errno);

    if (fd != -1) {
      SAFE_SYSCALL(close(fd));
    }
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_P(FsMountTest, OpenSpecialFilesOnReadOnlyFs) {
  std::string reg_file = mount_path_ + "/reg";
  std::string fifo_file = mount_path_ + "/fifo";
  std::string dev_file = mount_path_ + "/dev";
  std::string sock_file = mount_path_ + "/sock";

  {
    // Create regular file.
    fbl::unique_fd fd(open(reg_file.c_str(), O_CREAT | O_RDWR, 0600));
    ASSERT_TRUE(fd.is_valid()) << "failed to create reg file: " << strerror(errno);

    // Create a /devnull device node (major 1, minor 3).
    ASSERT_THAT(mkfifo(fifo_file.c_str(), 0600), SyscallSucceeds());

    // Create a FIFO.
    ASSERT_THAT(mknod(dev_file.c_str(), S_IFCHR | 0600, makedev(1, 3)), SyscallSucceeds());

    // Create a Unix-domain socket.
    fbl::unique_fd sock_fd(socket(AF_UNIX, SOCK_STREAM, 0));
    ASSERT_THAT(sock_fd.get(), SyscallSucceeds());
    struct sockaddr_un addr = {.sun_family = AF_UNIX};
    strncpy(addr.sun_path, sock_file.c_str(), sizeof(addr.sun_path) - 1);
    ASSERT_THAT(bind(sock_fd.get(), (struct sockaddr *)&addr, sizeof(addr)), SyscallSucceeds());
  }

  // Remount filesystem as read-only.
  SAFE_SYSCALL(
      mount(nullptr, mount_path_.c_str(), "ignored", MS_REMOUNT | MS_BIND | MS_RDONLY, nullptr));

  // Write access to regular file should fail with EROFS.
  EXPECT_THAT(access(reg_file.c_str(), W_OK), SyscallFailsWithErrno(EROFS));
  fbl::unique_fd reg_fd(open(reg_file.c_str(), O_WRONLY));
  EXPECT_THAT(reg_fd.get(), SyscallFailsWithErrno(EROFS));

  // Write access to FIFOs should not be affected by the filesystem MS_RDONLY flag.
  EXPECT_THAT(access(fifo_file.c_str(), W_OK), SyscallSucceeds());
  fbl::unique_fd fifo_fd(open(fifo_file.c_str(), O_RDWR));
  EXPECT_THAT(fifo_fd.get(), SyscallSucceeds());

  // Write access to devices should not be affected by the filesystem MS_RDONLY flag.
  EXPECT_THAT(access(dev_file.c_str(), W_OK), SyscallSucceeds());
  fbl::unique_fd dev_fd(open(dev_file.c_str(), O_WRONLY));
  EXPECT_THAT(dev_fd.get(), SyscallSucceeds());

  // Write access to sockets should not be affected by the filesystem MS_RDONLY flag, but opening
  // the socket will fail with "no such device" because the listening end has been closed.
  EXPECT_THAT(access(sock_file.c_str(), W_OK), SyscallSucceeds());
  fbl::unique_fd sock_fd(open(sock_file.c_str(), O_WRONLY));
  EXPECT_THAT(sock_fd.get(), SyscallFailsWithErrno(ENXIO));
}

TEST_P(FsMountTest, OpenWithTruncAndCreatWithExistingFileSucceeds) {
  std::string lock_file = mount_path_ + "/lock";
  int fd = SAFE_SYSCALL(open(lock_file.c_str(), O_CREAT | O_RDWR, 0600));
  close(fd);

  SAFE_SYSCALL(chown(lock_file.c_str(), kUser1Uid, kUser1Gid));

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([lock_file] {
    ASSERT_TRUE(change_ids(kUser1Uid, kUser1Gid));
    test_helper::DropAllCapabilities();

    int fd = SAFE_SYSCALL(open(lock_file.c_str(), O_RDWR | O_CREAT | O_TRUNC, 0600));
    SAFE_SYSCALL(close(fd));
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_P(FsMountTest, OpenWithTruncAndCreatWithNoPermsReturnsEACCES) {
  std::string lock_file = mount_path_ + "/lock";
  int fd = SAFE_SYSCALL(open(lock_file.c_str(), O_CREAT | O_RDWR, 0600));
  close(fd);

  SAFE_SYSCALL(chown(lock_file.c_str(), kUser1Uid, kUser1Gid));

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([lock_file] {
    ASSERT_TRUE(change_ids(kUser2Uid, kUser2Gid));
    test_helper::DropAllCapabilities();

    int fd = open(lock_file.c_str(), O_RDWR | O_CREAT | O_TRUNC, 0600);
    int saved_errno = errno;
    EXPECT_EQ(fd, -1);
    EXPECT_EQ(saved_errno, EACCES) << std::strerror(saved_errno);
    if (fd != -1) {
      SAFE_SYSCALL(close(fd));
    }
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_P(FsMountTest, FailedOpenReadOnlyTruncOnWriteOnlyFileDoesNotTruncate) {
  constexpr std::string_view kPayload = "0123456789abcdef";
  std::string path = mount_path_ + "/write_only";
  {
    fbl::unique_fd fd(open(path.c_str(), O_CREAT | O_RDWR, 0600));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
    ASSERT_THAT(write(fd.get(), kPayload.data(), kPayload.size()),
                SyscallSucceedsWithValue(static_cast<ssize_t>(kPayload.size())));
  }
  ASSERT_THAT(chown(path.c_str(), kUser1Uid, kUser1Gid), SyscallSucceeds());
  ASSERT_THAT(chmod(path.c_str(), S_IWUSR), SyscallSucceeds());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([path] {
    ASSERT_TRUE(change_ids(kUser1Uid, kUser1Gid));
    test_helper::DropAllCapabilities();

    EXPECT_THAT(open(path.c_str(), O_RDONLY | O_TRUNC), SyscallFailsWithErrno(EACCES));
  });
  EXPECT_TRUE(helper.WaitForChildren());

  struct stat st{};
  ASSERT_THAT(stat(path.c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_size, static_cast<off_t>(kPayload.size()));
}

TEST_P(FsMountTest, FailedOpenReadOnlyTruncOnReadOnlyFileDoesNotTruncate) {
  constexpr std::string_view kPayload = "0123456789abcdef";
  std::string path = mount_path_ + "/read_only";
  {
    fbl::unique_fd fd(open(path.c_str(), O_CREAT | O_RDWR, 0600));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
    ASSERT_THAT(write(fd.get(), kPayload.data(), kPayload.size()),
                SyscallSucceedsWithValue(static_cast<ssize_t>(kPayload.size())));
  }
  ASSERT_THAT(chown(path.c_str(), kUser1Uid, kUser1Gid), SyscallSucceeds());
  ASSERT_THAT(chmod(path.c_str(), S_IRUSR | S_IRGRP | S_IROTH), SyscallSucceeds());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([path] {
    ASSERT_TRUE(change_ids(kUser1Uid, kUser1Gid));
    test_helper::DropAllCapabilities();

    EXPECT_THAT(open(path.c_str(), O_RDONLY | O_TRUNC), SyscallFailsWithErrno(EACCES));
  });
  EXPECT_TRUE(helper.WaitForChildren());

  struct stat st{};
  ASSERT_THAT(stat(path.c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_size, static_cast<off_t>(kPayload.size()));
}

TEST_P(FsMountTest, FailedOpenNoAtimeTruncByNonOwnerDoesNotTruncateOrClearSuid) {
  constexpr std::string_view kPayload = "0123456789abcdef";
  std::string path = mount_path_ + "/foreign_suid";
  {
    fbl::unique_fd fd(open(path.c_str(), O_CREAT | O_RDWR, 0600));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
    ASSERT_THAT(write(fd.get(), kPayload.data(), kPayload.size()),
                SyscallSucceedsWithValue(static_cast<ssize_t>(kPayload.size())));
  }
  ASSERT_THAT(chown(path.c_str(), kUser1Uid, kUser1Gid), SyscallSucceeds());
  ASSERT_THAT(chmod(path.c_str(), S_ISUID | S_ISGID | 0777), SyscallSucceeds());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([path] {
    ASSERT_TRUE(change_ids(kUser2Uid, kUser2Gid));
    test_helper::DropAllCapabilities();

    EXPECT_THAT(open(path.c_str(), O_WRONLY | O_NOATIME | O_TRUNC), SyscallFailsWithErrno(EPERM));
  });
  EXPECT_TRUE(helper.WaitForChildren());

  struct stat st{};
  ASSERT_THAT(stat(path.c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_size, static_cast<off_t>(kPayload.size()));
  EXPECT_EQ(st.st_mode & static_cast<mode_t>(S_ISUID | S_ISGID),
            static_cast<mode_t>(S_ISUID | S_ISGID));
}

TEST_P(FsMountTest, OpenAccessMode3NoAtimeDeniedForNonOwner) {
  std::string path = mount_path_ + "/accmode3_non_owner";
  {
    fbl::unique_fd fd(open(path.c_str(), O_CREAT | O_RDWR, 0666));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
  }
  ASSERT_THAT(chown(path.c_str(), kUser1Uid, kUser1Gid), SyscallSucceeds());
  ASSERT_THAT(chmod(path.c_str(), 0666), SyscallSucceeds());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([path] {
    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(kUser2Uid, kUser2Gid, /*keep_caps=*/false));
    test_helper::DropAllCapabilities();

    // Access mode 3 (O_ACCMODE) succeeds without O_NOATIME when read and write permissions are
    // granted, returning a descriptor that cannot be read from or written to.
    {
      fbl::unique_fd fd(open(path.c_str(), O_ACCMODE));
      ASSERT_THAT(fd.get(), SyscallSucceeds());
      char byte = 0;
      EXPECT_THAT(read(fd.get(), &byte, 1), SyscallFailsWithErrno(EBADF));
      EXPECT_THAT(write(fd.get(), &byte, 1), SyscallFailsWithErrno(EBADF));
    }

    // O_NOATIME must still be enforced for access mode 3, including with O_CREAT on an existing
    // file.
    {
      fbl::unique_fd fd(open(path.c_str(), O_ACCMODE | O_NOATIME));
      EXPECT_THAT(fd.get(), SyscallFailsWithErrno(EPERM));
    }
    {
      fbl::unique_fd fd(open(path.c_str(), O_ACCMODE | O_CREAT | O_NOATIME, 0600));
      EXPECT_THAT(fd.get(), SyscallFailsWithErrno(EPERM));
    }

    // O_PATH ignores both access mode and O_NOATIME.
    {
      fbl::unique_fd fd(open(path.c_str(), O_ACCMODE | O_PATH | O_NOATIME));
      EXPECT_THAT(fd.get(), SyscallSucceeds());
    }
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_P(FsMountTest, OpenAccessMode3NoAtimeAllowedForOwner) {
  std::string path = mount_path_ + "/accmode3_owner";
  {
    fbl::unique_fd fd(open(path.c_str(), O_CREAT | O_RDWR, 0600));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
  }
  ASSERT_THAT(chown(path.c_str(), kUser1Uid, kUser1Gid), SyscallSucceeds());
  ASSERT_THAT(chmod(path.c_str(), 0600), SyscallSucceeds());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([path] {
    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(kUser1Uid, kUser1Gid, /*keep_caps=*/false));
    test_helper::DropAllCapabilities();

    fbl::unique_fd fd(open(path.c_str(), O_ACCMODE | O_NOATIME));
    ASSERT_THAT(fd.get(), SyscallSucceeds());

    int raw_flags = fcntl(fd.get(), F_GETFL);
    ASSERT_THAT(raw_flags, SyscallSucceeds());
    unsigned int flags = static_cast<unsigned int>(raw_flags);
    EXPECT_EQ(flags & static_cast<unsigned int>(O_ACCMODE), static_cast<unsigned int>(O_ACCMODE));
    EXPECT_EQ(flags & static_cast<unsigned int>(O_NOATIME), static_cast<unsigned int>(O_NOATIME));

    char byte = 0;
    EXPECT_THAT(read(fd.get(), &byte, 1), SyscallFailsWithErrno(EBADF));
    EXPECT_THAT(write(fd.get(), &byte, 1), SyscallFailsWithErrno(EBADF));
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_P(FsMountTest, OpenAccessMode3NoAtimeAllowedWithCapFowner) {
  if (!test_helper::HasCapability(CAP_FOWNER) && !test_helper::IsStarnix()) {
    GTEST_SKIP() << "Not running with CAP_FOWNER, skipping.";
  }

  std::string path = mount_path_ + "/accmode3_cap_fowner";
  {
    fbl::unique_fd fd(open(path.c_str(), O_CREAT | O_RDWR, 0666));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
  }
  ASSERT_THAT(chown(path.c_str(), kUser1Uid, kUser1Gid), SyscallSucceeds());
  ASSERT_THAT(chmod(path.c_str(), 0666), SyscallSucceeds());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([path] {
    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(kUser2Uid, kUser2Gid, /*keep_caps=*/true));
    test_helper::SetCapabilityEffective(CAP_FOWNER);
    ASSERT_TRUE(test_helper::HasCapabilityEffective(CAP_FOWNER));
    ASSERT_FALSE(test_helper::HasCapabilityEffective(CAP_DAC_OVERRIDE));

    fbl::unique_fd fd(open(path.c_str(), O_ACCMODE | O_NOATIME));
    ASSERT_THAT(fd.get(), SyscallSucceeds());

    int raw_flags = fcntl(fd.get(), F_GETFL);
    ASSERT_THAT(raw_flags, SyscallSucceeds());
    unsigned int flags = static_cast<unsigned int>(raw_flags);
    EXPECT_EQ(flags & static_cast<unsigned int>(O_ACCMODE), static_cast<unsigned int>(O_ACCMODE));
    EXPECT_EQ(flags & static_cast<unsigned int>(O_NOATIME), static_cast<unsigned int>(O_NOATIME));
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

TEST_P(FsMountTest, CreateAndRenameDirectory) {
  std::string old_name = mount_path_ + "/old";
  std::string new_name = mount_path_ + "/new";

  ASSERT_THAT(mkdir(old_name.c_str(), 0700), SyscallSucceeds());
  EXPECT_THAT(rename(old_name.c_str(), new_name.c_str()), SyscallSucceeds());
}

TEST(MknodTest, MknodChrZeroDoesNotRequireCapMknod) {
  test_helper::ScopedTempDir temp;
  test_helper::ForkHelper helper;

  helper.RunInForkedProcess([temp = temp.path()] {
    // Verify that zero-Id device nodes can be created while holding CAP_MKNOD.
    std::string chr_dev_file_control = temp + "/zero_chr_dev-control";
    ASSERT_THAT(mknod(chr_dev_file_control.c_str(), S_IFCHR | 0600, 0), SyscallSucceeds());
    std::string blk_dev_file_control = temp + "/zero_blk_dev-control";
    ASSERT_THAT(mknod(blk_dev_file_control.c_str(), S_IFBLK | 0600, 0), SyscallSucceeds());

    test_helper::DropAllCapabilities();

    // Attempting to create a normal character device node will fail without CAP_MKNOD.
    std::string null_file = temp + "/null_dev";
    EXPECT_THAT(mknod(null_file.c_str(), S_IFCHR | 0600, makedev(1, 3)),
                SyscallFailsWithErrno(EPERM));

    // The zero device-Id is never assigned, so userspace can create them without restriction.
    std::string chr_dev_file = temp + "/zero_chr_dev";
    EXPECT_THAT(mknod(chr_dev_file.c_str(), S_IFCHR | 0600, 0), SyscallSucceeds());
    std::string blk_dev_file = temp + "/zero_blk_dev";
    EXPECT_THAT(mknod(blk_dev_file.c_str(), S_IFBLK | 0600, 0), SyscallFailsWithErrno(EPERM));
  });
  EXPECT_TRUE(helper.WaitForChildren());
}

// In Linux UAPI, O_TMPFILE is a compound mask (__O_TMPFILE | O_DIRECTORY).
// Derive the raw tmpfile bit portably because glibc defines __O_TMPFILE with
// O_DIRECTORY already included, unlike Bionic and Linux UAPI headers.
constexpr unsigned int kRawTmpfileBit =
    static_cast<unsigned int>(O_TMPFILE) & ~static_cast<unsigned int>(O_DIRECTORY);
static_assert(kRawTmpfileBit != 0);

class OtmpfileTest : public ::testing::Test {
 protected:
  void SetUp() override {
    char *dir = getenv("MUTABLE_STORAGE");
    test_folder_ = dir == nullptr ? "/tmp/XXXXXX" : std::string(dir) + "/XXXXXX";
    ASSERT_NE(mkdtemp(test_folder_.data()), nullptr)
        << "failed to create test folder: " << std::strerror(errno);

    test_file1_ = test_folder_ + "/testfile1";
    test_file2_ = test_folder_ + "/testfile2";
  }

  void TearDown() override {
    if (tmpfile_fd_ != -1) {
      tmpfile_fd_.reset();
    }
    // These files may have been created, attempt to remove them in case they were.
    remove(test_file1_.c_str());
    remove(test_file2_.c_str());
    if (test_folder_.length() != 0) {
      ASSERT_EQ(rmdir(test_folder_.c_str()), 0);
    }
  }

  fbl::unique_fd tmpfile_fd_;
  std::string test_folder_;
  std::string test_file1_;
  std::string test_file2_;
};

void CheckLinkCount(int fd, unsigned count) {
  uint64_t nlink = 0;
  struct stat s;
  if (fstat(fd, &s) == 0) {
    nlink = s.st_nlink;
  } else {
    ASSERT_EQ(errno, EOVERFLOW);
    struct stat64 s;
    ASSERT_EQ(fstat64(fd, &s), 0);
    nlink = s.st_nlink;
  }
  ASSERT_EQ(nlink, count);
}

TEST_F(OtmpfileTest, TmpFileLinkIntoAfter) {
  // CAP_DAC_READ_SEARCH capability is required to use AT_EMPTY_PATH with linkat
  if (!test_helper::HasCapability(CAP_DAC_READ_SEARCH)) {
    GTEST_SKIP() << "Not running with CAP_DAC_READ_SEARCH capabilities, skipping.";
  }
  tmpfile_fd_ = fbl::unique_fd(open(test_folder_.c_str(), O_RDWR | O_TMPFILE));
  ASSERT_TRUE(tmpfile_fd_.is_valid()) << "open() with O_TMPFILE failed:" << strerror(errno);
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(tmpfile_fd_.get(), 0));

  // Write to file. The contents are used later to verify that linkat worked.
  ASSERT_EQ(write(tmpfile_fd_.get(), "hello", 5), 5)
      << "Write to tmpfile failed:" << strerror(errno);

  // Test that we can link.
  SAFE_SYSCALL(linkat(tmpfile_fd_.get(), "", AT_FDCWD, test_file1_.c_str(), AT_EMPTY_PATH));
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(tmpfile_fd_.get(), 1));

  // Test that we can link again.
  SAFE_SYSCALL(linkat(tmpfile_fd_.get(), "", AT_FDCWD, test_file2_.c_str(), AT_EMPTY_PATH));
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(tmpfile_fd_.get(), 2));

  // Verify contents.
  fbl::unique_fd test_file_fd(open(test_file1_.c_str(), O_RDONLY));
  ASSERT_TRUE(test_file_fd.is_valid()) << "Failed to open file:" << strerror(errno);
  char buffer[10];
  ASSERT_EQ(read(test_file_fd.get(), buffer, 10), 5)
      << "Failed to read from file:" << strerror(errno);
  ASSERT_EQ(strncmp(buffer, "hello", 5), 0)
      << "Contents do not match the contents written to the tmpfile.";

  // If we try to link into a path that is already used, this should fail with EEXIST.
  int result = linkat(tmpfile_fd_.get(), "", AT_FDCWD, test_file1_.c_str(), AT_EMPTY_PATH);
  int saved_errno = errno;
  ASSERT_EQ(result, -1);
  EXPECT_EQ(saved_errno, EEXIST) << "Link to an existing path should fail with EEXIST:"
                                 << std::strerror(saved_errno);
}

TEST_F(OtmpfileTest, TmpFileWithOExclShouldFailLinkInto) {
  // CAP_DAC_READ_SEARCH capability is required to use AT_EMPTY_PATH with linkat
  if (!test_helper::HasCapability(CAP_DAC_READ_SEARCH)) {
    GTEST_SKIP() << "Not running with CAP_DAC_READ_SEARCH capabilities, skipping.";
  }

  tmpfile_fd_ = fbl::unique_fd(open(test_folder_.c_str(), O_RDWR | O_TMPFILE | O_EXCL));
  ASSERT_TRUE(tmpfile_fd_.is_valid()) << "open() with O_TMPFILE failed:" << strerror(errno);

  int result = linkat(tmpfile_fd_.get(), "", AT_FDCWD, test_file1_.c_str(), AT_EMPTY_PATH);
  int saved_errno = errno;
  ASSERT_EQ(result, -1);
  EXPECT_EQ(saved_errno, ENOENT)
      << "linkat() should fail when file was opened with O_TMPFILE | O_EXCL with ENOENT:"
      << std::strerror(saved_errno);
}

TEST_F(OtmpfileTest, TmpFileFailWithRdOnlyAccessMode) {
  tmpfile_fd_ = fbl::unique_fd(open(test_folder_.c_str(), O_RDONLY | O_TMPFILE));
  int saved_errno = errno;
  ASSERT_FALSE(tmpfile_fd_.is_valid());
  EXPECT_EQ(saved_errno, EINVAL)
      << "open() with O_TMPFILE not specified with O_RDWR and O_WRONLY should fail with EINVAL:"
      << std::strerror(saved_errno);
}

TEST_F(OtmpfileTest, TmpFileWithOCreatShouldFail) {
  tmpfile_fd_ = fbl::unique_fd(open(test_folder_.c_str(), O_RDWR | O_CREAT | O_TMPFILE, 0600));
  int saved_errno = errno;
  ASSERT_FALSE(tmpfile_fd_.is_valid());
  EXPECT_EQ(saved_errno, EINVAL)
      << "open() with O_TMPFILE and O_CREAT are not compatible. Should fail with EINVAL:"
      << std::strerror(saved_errno);

  std::string nonexistent = test_folder_ + "/nonexistent";
  fbl::unique_fd nonexistent_fd(open(nonexistent.c_str(), O_RDWR | O_CREAT | O_TMPFILE, 0600));
  EXPECT_THAT(nonexistent_fd.get(), SyscallFailsWithErrno(EINVAL));
}

TEST_F(OtmpfileTest, BareTmpfileBitWithoutDirectoryFailsWithEinval) {
  ASSERT_TRUE(files::WriteFile(test_file1_, "data"));

  {
    fbl::unique_fd fd(open(test_file1_.c_str(),
                           static_cast<int>(kRawTmpfileBit | static_cast<unsigned int>(O_RDONLY))));
    EXPECT_THAT(fd.get(), SyscallFailsWithErrno(EINVAL));
  }
  {
    fbl::unique_fd fd(open(test_file1_.c_str(),
                           static_cast<int>(kRawTmpfileBit | static_cast<unsigned int>(O_RDWR))));
    EXPECT_THAT(fd.get(), SyscallFailsWithErrno(EINVAL));
  }
  {
    fbl::unique_fd fd(
        open(test_file2_.c_str(),
             static_cast<int>(kRawTmpfileBit | static_cast<unsigned int>(O_CREAT | O_RDWR)), 0600));
    EXPECT_THAT(fd.get(), SyscallFailsWithErrno(EINVAL));
  }
  EXPECT_THAT(access(test_file2_.c_str(), F_OK), SyscallFailsWithErrno(ENOENT));
  {
    fbl::unique_fd fd(open(test_folder_.c_str(),
                           static_cast<int>(kRawTmpfileBit | static_cast<unsigned int>(O_RDONLY))));
    EXPECT_THAT(fd.get(), SyscallFailsWithErrno(EINVAL));
  }
  {
    fbl::unique_fd fd(open(test_folder_.c_str(),
                           static_cast<int>(kRawTmpfileBit | static_cast<unsigned int>(O_RDWR))));
    EXPECT_THAT(fd.get(), SyscallFailsWithErrno(EINVAL));
  }
}

TEST_F(OtmpfileTest, TmpfileWithOPathIgnoresTmpfileBit) {
  ASSERT_TRUE(files::WriteFile(test_file1_, "data"));

  {
    fbl::unique_fd fd(open(test_file1_.c_str(),
                           static_cast<int>(kRawTmpfileBit | static_cast<unsigned int>(O_PATH))));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
    int raw_flags = fcntl(fd.get(), F_GETFL);
    ASSERT_THAT(raw_flags, SyscallSucceeds());
    unsigned int flags = static_cast<unsigned int>(raw_flags);
    EXPECT_EQ(flags & static_cast<unsigned int>(O_PATH), static_cast<unsigned int>(O_PATH));
    EXPECT_EQ(flags & kRawTmpfileBit, 0u);
  }
  {
    fbl::unique_fd fd(open(test_folder_.c_str(), O_TMPFILE | O_PATH, 0));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
    int raw_flags = fcntl(fd.get(), F_GETFL);
    ASSERT_THAT(raw_flags, SyscallSucceeds());
    unsigned int flags = static_cast<unsigned int>(raw_flags);
    EXPECT_EQ(flags & static_cast<unsigned int>(O_PATH | O_DIRECTORY),
              static_cast<unsigned int>(O_PATH | O_DIRECTORY));
    EXPECT_EQ(flags & kRawTmpfileBit, 0u);
  }
  {
    fbl::unique_fd fd(open(test_file1_.c_str(), O_TMPFILE | O_PATH, 0));
    EXPECT_THAT(fd.get(), SyscallFailsWithErrno(ENOTDIR));
  }
}

class OtmpfileAccessTest : public ::testing::Test {
 protected:
  static constexpr uid_t kUnprivUid = 1;
  static constexpr gid_t kUnprivGid = 1;
  static constexpr char kPayload[] = "starnix_tmpfile_payload";
  static constexpr size_t kPayloadLen = sizeof(kPayload) - 1;

  void SetUp() override {
    if (!test_helper::IsStarnix() &&
        (!test_helper::HasCapability(CAP_SETUID) || !test_helper::HasCapability(CAP_SETGID) ||
         !test_helper::HasCapability(CAP_CHOWN))) {
      GTEST_SKIP() << "Need CAP_SETUID, CAP_SETGID, and CAP_CHOWN";
    }
    const char *dir = getenv("MUTABLE_STORAGE");
    std::string base = dir == nullptr ? "/tmp" : std::string(dir);
    parent_dir_.emplace(base);
    ASSERT_FALSE(parent_dir_->path().empty());
    // Ensure the unprivileged child can traverse the parent temp directory.
    ASSERT_THAT(chmod(parent_dir_->path().c_str(), 0755), SyscallSucceeds());
  }

  void TearDown() override {
    for (const std::string &dir : subdirs_) {
      chown(dir.c_str(), geteuid(), getegid());
      chmod(dir.c_str(), 0700);
    }
    parent_dir_.reset();
  }

  std::string MakeSubdir(const std::string &name, mode_t mode) {
    std::string path = parent_dir_->path() + "/" + name;
    if (mkdir(path.c_str(), 0700) == 0) {
      subdirs_.push_back(path);
    } else {
      ADD_FAILURE() << "mkdir(" << path << ") failed: " << std::strerror(errno);
      return {};
    }
    EXPECT_THAT(chmod(path.c_str(), mode), SyscallSucceeds());
    EXPECT_THAT(chown(path.c_str(), kUnprivUid, kUnprivGid), SyscallSucceeds());
    return path;
  }

  static void DropToUnprivileged() {
    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(kUnprivUid, kUnprivGid));
    test_helper::DropAllCapabilities();
    ASSERT_FALSE(test_helper::HasCapability(CAP_DAC_OVERRIDE));
    ASSERT_FALSE(test_helper::HasCapability(CAP_DAC_READ_SEARCH));
    ASSERT_FALSE(test_helper::HasCapability(CAP_FOWNER));
  }

  template <typename F>
  static void RunUnprivileged(F &&body) {
    test_helper::ForkHelper helper;
    helper.KillChildrenOnDestroy();
    helper.RunInForkedProcess([body = std::forward<F>(body)] {
      ASSERT_NO_FATAL_FAILURE(DropToUnprivileged());
      umask(0);
      body();
    });
    EXPECT_TRUE(helper.WaitForChildren());
  }

  template <typename F>
  static void RunUnprivilegedWithCap(int keep_cap, int drop_cap, F &&body) {
    test_helper::ForkHelper helper;
    helper.KillChildrenOnDestroy();
    helper.RunInForkedProcess([keep_cap, drop_cap, body = std::forward<F>(body)] {
      ASSERT_TRUE(
          test_helper::SwitchToUnprivilegedUser(kUnprivUid, kUnprivGid, /*keep_caps=*/true));
      test_helper::UnsetCapability(drop_cap);
      test_helper::SetCapabilityEffective(keep_cap);
      ASSERT_FALSE(test_helper::HasCapability(drop_cap));
      ASSERT_TRUE(test_helper::HasCapability(keep_cap));
      umask(0);
      body();
    });
    EXPECT_TRUE(helper.WaitForChildren());
  }

  static void VerifyTmpfileMetadata(int fd, mode_t expected_mode, uid_t expected_uid) {
    struct stat st = {};
    ASSERT_THAT(fstat(fd, &st), SyscallSucceeds());
    EXPECT_TRUE(S_ISREG(st.st_mode));
    EXPECT_EQ(st.st_mode & 0777, expected_mode);
    EXPECT_EQ(st.st_uid, expected_uid);
  }

  static void VerifyReadWriteRoundTrip(int fd) {
    ASSERT_THAT(write(fd, kPayload, kPayloadLen),
                SyscallSucceedsWithValue(static_cast<ssize_t>(kPayloadLen)));
    char buf[sizeof(kPayload)] = {};
    ASSERT_THAT(pread(fd, buf, kPayloadLen, 0),
                SyscallSucceedsWithValue(static_cast<ssize_t>(kPayloadLen)));
    EXPECT_EQ(std::memcmp(buf, kPayload, kPayloadLen), 0);
  }

  std::optional<test_helper::ScopedTempDir> parent_dir_;
  std::vector<std::string> subdirs_;
};

TEST_F(OtmpfileAccessTest, CreateRequiresWriteAndSearch) {
  struct TestCase {
    const char *name;
    mode_t mode;
    int expected_errno;
  };
  constexpr TestCase kCases[] = {
      {"wx", 0300, 0},
      {"rx", 0500, EACCES},
      {"wonly", 0200, EACCES},
  };

  for (const TestCase &tc : kCases) {
    SCOPED_TRACE(tc.name);
    std::string target = MakeSubdir(tc.name, tc.mode);
    ASSERT_FALSE(target.empty());
    RunUnprivileged([&] {
      fbl::unique_fd fd(open(target.c_str(), O_TMPFILE | O_RDWR, 0600));
      if (tc.expected_errno == 0) {
        EXPECT_THAT(fd.get(), SyscallSucceeds());
      } else {
        EXPECT_THAT(fd.get(), SyscallFailsWithErrno(tc.expected_errno));
      }
    });
  }
}

TEST_F(OtmpfileAccessTest, CreateInWriteOnlyDirWithCapDacReadSearchFailsWithEacces) {
  if (!test_helper::IsStarnix() && !test_helper::HasCapability(CAP_DAC_READ_SEARCH)) {
    GTEST_SKIP() << "Need CAP_DAC_READ_SEARCH";
  }
  std::string target = MakeSubdir("wonly_cap_read_search", 0200);
  ASSERT_FALSE(target.empty());
  RunUnprivilegedWithCap(CAP_DAC_READ_SEARCH, CAP_DAC_OVERRIDE, [&] {
    fbl::unique_fd fd(open(target.c_str(), O_TMPFILE | O_RDWR, 0600));
    EXPECT_THAT(fd.get(), SyscallFailsWithErrno(EACCES));
  });
}

TEST_F(OtmpfileAccessTest, CreateInWriteOnlyDirWithCapDacOverrideSucceeds) {
  if (!test_helper::IsStarnix() && !test_helper::HasCapability(CAP_DAC_OVERRIDE)) {
    GTEST_SKIP() << "Need CAP_DAC_OVERRIDE";
  }
  std::string target = MakeSubdir("wonly_cap_override", 0200);
  ASSERT_FALSE(target.empty());
  RunUnprivilegedWithCap(CAP_DAC_OVERRIDE, CAP_DAC_READ_SEARCH, [&] {
    fbl::unique_fd fd(open(target.c_str(), O_TMPFILE | O_RDWR, 0600));
    EXPECT_THAT(fd.get(), SyscallSucceeds());
  });
}

struct OtmpfileCreateModeCase {
  const char *name;
  int flags;
  mode_t mode;
  mode_t mask = 0;
};

class OtmpfileCreateModeTest : public OtmpfileAccessTest,
                               public ::testing::WithParamInterface<OtmpfileCreateModeCase> {};

TEST_P(OtmpfileCreateModeTest, Succeeds) {
  const auto &param = GetParam();
  std::string target = MakeSubdir("rwx", 0700);
  ASSERT_FALSE(target.empty());
  RunUnprivileged([&] {
    umask(param.mask);
    fbl::unique_fd fd(open(target.c_str(), param.flags, param.mode));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
    ASSERT_NO_FATAL_FAILURE(VerifyTmpfileMetadata(fd.get(), param.mode & ~param.mask, kUnprivUid));
    if ((param.flags & O_ACCMODE) == O_WRONLY) {
      EXPECT_THAT(write(fd.get(), kPayload, kPayloadLen),
                  SyscallSucceedsWithValue(static_cast<ssize_t>(kPayloadLen)));
      char byte = 0;
      EXPECT_THAT(pread(fd.get(), &byte, 1, 0), SyscallFailsWithErrno(EBADF));
    } else {
      ASSERT_NO_FATAL_FAILURE(VerifyReadWriteRoundTrip(fd.get()));
    }
  });
}

INSTANTIATE_TEST_SUITE_P(
    OtmpfileCreateModeTests, OtmpfileCreateModeTest,
    ::testing::Values(
        OtmpfileCreateModeCase{"WriteOnlyWithWriteOnlyMode", O_TMPFILE | O_WRONLY, 0200},
        OtmpfileCreateModeCase{"ReadWriteWithReadOnlyMode", O_TMPFILE | O_RDWR, 0400},
        OtmpfileCreateModeCase{"ReadWriteWithWriteOnlyMode", O_TMPFILE | O_RDWR, 0200},
        OtmpfileCreateModeCase{"ReadWriteWithZeroMode", O_TMPFILE | O_RDWR, 0000},
        OtmpfileCreateModeCase{"WriteOnlyWithZeroMode", O_TMPFILE | O_WRONLY, 0000},
        OtmpfileCreateModeCase{"WriteOnlyWithReadOnlyMode", O_TMPFILE | O_WRONLY, 0400},
        OtmpfileCreateModeCase{"ExclReadWriteWithZeroMode", O_TMPFILE | O_RDWR | O_EXCL, 0000},
        OtmpfileCreateModeCase{"AppendReadWriteWithZeroMode", O_TMPFILE | O_RDWR | O_APPEND, 0000},
        OtmpfileCreateModeCase{"TruncReadWriteWithZeroMode", O_TMPFILE | O_RDWR | O_TRUNC, 0000},
        OtmpfileCreateModeCase{"ReadWriteWithUmask0222", O_TMPFILE | O_RDWR, 0600, 0222},
        OtmpfileCreateModeCase{"ReadWriteWithUmask0777", O_TMPFILE | O_RDWR, 0600, 0777}),
    [](const ::testing::TestParamInfo<OtmpfileCreateModeCase> &info) { return info.param.name; });

TEST(LinkTest, FileLinkCount) {
  // Create a temporary directory, store its absolute path and chdir to it.
  char *dir = getenv("MUTABLE_STORAGE");
  std::string test_folder =
      dir == nullptr ? "/tmp/linkcount.XXXXXX" : std::string(dir) + "/linkcount.XXXXXX";
  ASSERT_NE(mkdtemp(test_folder.data()), nullptr)
      << "failed to create test folder: " << std::strerror(errno);

  std::string test_file = test_folder + "/foo";
  fbl::unique_fd foo_fd(creat(test_file.c_str(), S_IRWXU));
  ASSERT_TRUE(foo_fd.is_valid()) << "Failed to open file:" << strerror(errno);
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(foo_fd.get(), 1));

  // Create link to the file. We should see link count increment.
  std::string bar = test_folder + "/bar";
  SAFE_SYSCALL(linkat(AT_FDCWD, test_file.c_str(), AT_FDCWD, bar.c_str(), 0));
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(foo_fd.get(), 2));

  // Unlink should decrement the link count.
  EXPECT_EQ(unlink(bar.c_str()), 0);
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(foo_fd.get(), 1));
  EXPECT_EQ(unlink(test_file.c_str()), 0);
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(foo_fd.get(), 0));

  // Clean up.
  ASSERT_EQ(rmdir(test_folder.c_str()), 0);
}

// Hard links to a file that the caller does not own, and cannot both read and write, are only
// rejected when fs.protected_hardlinks is enabled.
TEST(LinkTest, ProtectedHardlinksSysctl) {
  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Not running with sysadmin capabilities, skipping.";
  }

  constexpr char kProtectedHardlinks[] = "/proc/sys/fs/protected_hardlinks";
  auto restore = test_helper::ScopedSysctl::Create(kProtectedHardlinks);
  ASSERT_THAT(restore, SyscallResultIsOk());

  test_helper::ScopedTempDir dir;
  ASSERT_THAT(chmod(dir.path().c_str(), 0777), SyscallSucceeds());
  const std::string source = dir.path() + "/source";
  ASSERT_TRUE(fbl::unique_fd(open(source.c_str(), O_CREAT | O_WRONLY, 0600)).is_valid());
  const std::string source_symlink = dir.path() + "/source_symlink";
  ASSERT_THAT(symlink(source.c_str(), source_symlink.c_str()), SyscallSucceeds());

  auto link_as_non_owner = [&](const std::string &oldpath, const std::string &name,
                               int expected_errno) {
    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([&] {
      ASSERT_TRUE(change_ids(kUser1Uid, kUser1Gid));
      const std::string target = dir.path() + "/" + name;
      if (expected_errno == 0) {
        EXPECT_THAT(link(oldpath.c_str(), target.c_str()), SyscallSucceeds());
      } else {
        EXPECT_THAT(link(oldpath.c_str(), target.c_str()), SyscallFailsWithErrno(expected_errno));
      }
    });
    EXPECT_TRUE(helper.WaitForChildren());
  };

  auto expect_sysctl_value = [&](const char *expected) {
    std::string value;
    ASSERT_TRUE(files::ReadFileToString(kProtectedHardlinks, &value));
    while (!value.empty() && value.back() == '\n') {
      value.pop_back();
    }
    EXPECT_EQ(value, expected);
  };

  // Like Linux, only 0 and 1 are accepted.
  for (const std::string &invalid : {"-1", "2"}) {
    fbl::unique_fd fd(open(kProtectedHardlinks, O_WRONLY));
    ASSERT_TRUE(fd.is_valid());
    EXPECT_THAT(write(fd.get(), invalid.data(), invalid.size()), SyscallFailsWithErrno(EINVAL))
        << invalid;
  }

  ASSERT_TRUE(files::WriteFile(kProtectedHardlinks, "0"));
  expect_sysctl_value("0");
  link_as_non_owner(source, "unprotected", 0);
  link_as_non_owner(source_symlink, "unprotected_symlink", 0);

  ASSERT_TRUE(files::WriteFile(kProtectedHardlinks, "1"));
  expect_sysctl_value("1");
  link_as_non_owner(source, "protected", EPERM);
  link_as_non_owner(source_symlink, "protected_symlink", EPERM);
}

TEST(FsTest, DeepPathLookup) {
  char *dir = getenv("MUTABLE_STORAGE");
  test_helper::ScopedTempDir test_folder(dir == nullptr ? "/tmp" : dir);
  std::string base_path = test_folder.path();

  std::string deep_path = base_path + "/a/b/c/d/e";

  // Create deep directory structure
  ASSERT_EQ(mkdir((base_path + "/a").c_str(), 0777), 0);
  ASSERT_EQ(mkdir((base_path + "/a/b").c_str(), 0777), 0);
  ASSERT_EQ(mkdir((base_path + "/a/b/c").c_str(), 0777), 0);
  ASSERT_EQ(mkdir((base_path + "/a/b/c/d").c_str(), 0777), 0);
  ASSERT_EQ(mkdir((base_path + "/a/b/c/d/e").c_str(), 0777), 0);

  // Create a symlink
  ASSERT_EQ(symlink("d/e", (base_path + "/a/b/c/symlink_to_e").c_str()), 0);

  // Create a symlink that uses ..
  ASSERT_EQ(symlink("../d/e", (base_path + "/a/b/c/d/symlink_dotdot").c_str()), 0);

  // Create a symlink loop
  ASSERT_EQ(symlink("symlink_loop", (base_path + "/a/b/c/symlink_loop").c_str()), 0);

  // Create a file at the end
  std::string file_path = deep_path + "/f";
  fbl::unique_fd fd(creat(file_path.c_str(), S_IRWXU));
  ASSERT_TRUE(fd.is_valid());
  fd.reset();

  // Test we can open the file via the deep path directly
  fbl::unique_fd fd2(open(file_path.c_str(), O_RDONLY));
  EXPECT_TRUE(fd2.is_valid()) << "Failed to open deep file path: " << strerror(errno);

  // Test opening a directory
  fbl::unique_fd dir_fd(open(deep_path.c_str(), O_RDONLY | O_DIRECTORY));
  EXPECT_TRUE(dir_fd.is_valid()) << "Failed to open deep directory path: " << strerror(errno);

  // Test stat on the deep file
  struct stat st;
  EXPECT_EQ(stat(file_path.c_str(), &st), 0);
  EXPECT_TRUE(S_ISREG(st.st_mode));

  // Test stat on the deep dir
  EXPECT_EQ(stat(deep_path.c_str(), &st), 0);
  EXPECT_TRUE(S_ISDIR(st.st_mode));

  // Test ".."
  std::string dotdot_path = deep_path + "/../e/f";
  fbl::unique_fd fd3(open(dotdot_path.c_str(), O_RDONLY));
  EXPECT_TRUE(fd3.is_valid()) << "Failed to open path with ..: " << strerror(errno);

  // Test symlink
  std::string symlink_path = base_path + "/a/b/c/symlink_to_e/f";
  fbl::unique_fd fd4(open(symlink_path.c_str(), O_RDONLY));
  EXPECT_TRUE(fd4.is_valid()) << "Failed to open path with symlink: " << strerror(errno);

  // Test symlink with ..
  std::string symlink_dotdot_path = base_path + "/a/b/c/d/symlink_dotdot/f";
  fbl::unique_fd fd5(open(symlink_dotdot_path.c_str(), O_RDONLY));
  EXPECT_TRUE(fd5.is_valid()) << "Failed to open path with symlink using ..: " << strerror(errno);

  // Test symlink loop
  std::string symlink_loop_path = base_path + "/a/b/c/symlink_loop/f";
  EXPECT_EQ(open(symlink_loop_path.c_str(), O_RDONLY), -1);
  EXPECT_EQ(errno, ELOOP);

  // Test missing path component
  std::string missing_path = base_path + "/a/b/missing/d/e/f";
  EXPECT_EQ(open(missing_path.c_str(), O_RDONLY), -1);
  EXPECT_EQ(errno, ENOENT);

  // Test path ending in missing component
  std::string missing_end_path = deep_path + "/g";
  EXPECT_EQ(open(missing_end_path.c_str(), O_RDONLY), -1);
  EXPECT_EQ(errno, ENOENT);
}

// Verify that `utimensat(..., AT_SYMLINK_NOFOLLOW)` and `lchown()` update symlink attributes and
// `st_ctim` on mutable storage (Fxfs-backed `RemoteFs` on Starnix).
// Regression test for https://fxbug.dev/591938799.
TEST(FsTest, SymlinkLchownAndUtimensatOnMutableStorage) {
  const char *dir = getenv("MUTABLE_STORAGE");
  if (test_helper::IsStarnix()) {
    ASSERT_NE(dir, nullptr) << "MUTABLE_STORAGE environment variable is not set.";
  }
  test_helper::ScopedTempDir temp_dir(dir == nullptr ? "/tmp" : dir);
  ASSERT_FALSE(temp_dir.path().empty());
  const std::string link_path = files::JoinPath(temp_dir.path(), "test_symlink");
  ASSERT_THAT(symlink("target", link_path.c_str()), SyscallSucceeds());

  auto drop_caches = [] {
    if (test_helper::HasSysAdmin() || test_helper::IsStarnix()) {
      ASSERT_TRUE(files::WriteFile("/proc/sys/vm/drop_caches", "2"));
    }
  };

  struct stat prev{};
  ASSERT_THAT(lstat(link_path.c_str(), &prev), SyscallSucceeds());

  ASSERT_TRUE(test_helper::WaitForCtimeTick(prev.st_ctim));
  const struct timespec times[2] = {
      {.tv_sec = 111, .tv_nsec = 0},
      {.tv_sec = 222, .tv_nsec = 0},
  };
  ASSERT_THAT(utimensat(AT_FDCWD, link_path.c_str(), times, AT_SYMLINK_NOFOLLOW),
              SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(drop_caches());
  struct stat after{};
  ASSERT_THAT(lstat(link_path.c_str(), &after), SyscallSucceeds());
  EXPECT_EQ(after.st_atim.tv_sec, 111);
  EXPECT_EQ(after.st_mtim.tv_sec, 222);
  EXPECT_GT(std::tie(after.st_ctim.tv_sec, after.st_ctim.tv_nsec),
            std::tie(prev.st_ctim.tv_sec, prev.st_ctim.tv_nsec));
  prev = after;

  if (test_helper::HasCapability(CAP_CHOWN) || test_helper::IsStarnix()) {
    ASSERT_TRUE(test_helper::WaitForCtimeTick(prev.st_ctim));
    ASSERT_THAT(lchown(link_path.c_str(), kUser1Uid, kUser1Gid), SyscallSucceeds());
    ASSERT_NO_FATAL_FAILURE(drop_caches());
    ASSERT_THAT(lstat(link_path.c_str(), &after), SyscallSucceeds());
    EXPECT_EQ(after.st_uid, kUser1Uid);
    EXPECT_EQ(after.st_gid, kUser1Gid);
    EXPECT_GT(std::tie(after.st_ctim.tv_sec, after.st_ctim.tv_nsec),
              std::tie(prev.st_ctim.tv_sec, prev.st_ctim.tv_nsec));
    prev = after;
  }

  ASSERT_THAT(lchown(link_path.c_str(), static_cast<uid_t>(-1), static_cast<gid_t>(-1)),
              SyscallSucceeds());
  ASSERT_THAT(lstat(link_path.c_str(), &after), SyscallSucceeds());
  EXPECT_GE(std::tie(after.st_ctim.tv_sec, after.st_ctim.tv_nsec),
            std::tie(prev.st_ctim.tv_sec, prev.st_ctim.tv_nsec));
}

fit::result<int, test_helper::ScopedLoopDevice> CreateLoopDeviceForImage(
    const std::string &img_path, std::string_view fs_type) {
  constexpr size_t kDefaultImageSizeBytes = 64 * 1024 * 1024;

  fbl::unique_fd img_fd(open(img_path.c_str(), O_RDWR | O_CREAT | O_TRUNC, 0666));
  if (!img_fd.is_valid() || ftruncate(img_fd.get(), kDefaultImageSizeBytes) != 0) {
    return fit::error(errno);
  }
  img_fd.reset();

  std::string mkfs_cmd;
  if (fs_type == "ext4") {
    mkfs_cmd =
        "/sbin/mkfs.ext4 -F -O casefold -E encoding=utf8 \"" + img_path + "\" >/dev/null 2>&1";
  } else if (fs_type == "f2fs") {
    mkfs_cmd = "/sbin/mkfs.f2fs \"" + img_path + "\" -O casefold -C utf8 >/dev/null 2>&1";
  } else {
    return fit::error(EINVAL);
  }

  if (system(mkfs_cmd.c_str()) != 0) {
    return fit::error(ENOENT);
  }

  img_fd = fbl::unique_fd(open(img_path.c_str(), O_RDWR));
  if (!img_fd.is_valid()) {
    return fit::error(errno);
  }
  return test_helper::ScopedLoopDevice::Create(img_fd.get());
}

fit::result<int, std::string> CreateCasefoldDir(const std::string &path) {
  if (mkdir(path.c_str(), 0777) != 0) {
    return fit::error(errno);
  }
  auto result = test_helper::SetCasefold(path, true);
  if (result.is_error()) {
    return result.take_error();
  }
  return fit::ok(path);
}

class FsCasefoldTest : public ::testing::TestWithParam<std::string_view> {
 protected:
  void SetUp() override {
    if (!test_helper::HasSysAdmin()) {
      GTEST_SKIP() << "Not running with sysadmin capabilities";
    }

    std::string_view fs_type = GetParam();
    if (fs_type == "fxfs" && !test_helper::IsStarnix()) {
      GTEST_SKIP() << "Fxfs is only available on Starnix";
    }

    temp_dir_.emplace();
    ASSERT_FALSE(temp_dir_->path().empty());
    std::string mount_dir = temp_dir_->path() + "/mount";

    std::string source = "none";
    std::string mount_fs_type(fs_type);
    const char *data = nullptr;
    if (fs_type == "fxfs") {
      // Mount a per-test subdirectory under `/data` rather than bare `/data` so each test stays
      // isolated from bare storage roots and concurrent parallel test batches.
      source = "/data/fs_casefold_" + files::GetBaseName(temp_dir_->path());
      mount_fs_type = "remotefs";
      data = "casefold";
    } else if (fs_type == "tmpfs") {
      data = "casefold";
    } else {
      auto loop = CreateLoopDeviceForImage(temp_dir_->path() + "/fs.img", fs_type);
      if (loop.is_error()) {
        GTEST_SKIP() << "mkfs." << fs_type << " not available";
      }
      loop_device_ = std::move(loop.value());
      source = loop_device_->path();
    }

    auto mount =
        test_helper::ScopedMount::CreateDirAndMount(source, mount_dir, mount_fs_type, 0, data);
    if (mount.is_error()) {
      int err = mount.error_value();
      // Linux kernels prior to 6.10 (or built without CONFIG_UNICODE) reject the tmpfs
      // "casefold" mount option with EINVAL; Starnix always supports it and must not skip.
      bool must_succeed = test_helper::IsStarnix() && (fs_type == "fxfs" || fs_type == "tmpfs");
      if (!must_succeed && (err == EINVAL || err == ENODEV || err == EOPNOTSUPP)) {
        GTEST_SKIP() << "Mount " << fs_type << " failed: " << strerror(err);
      }
      FAIL() << "Mount " << fs_type << " failed: " << strerror(err);
    }
    scoped_mount_ = std::move(mount.value());

    if (fs_type == "fxfs") {
      mount_temp_dir_.emplace(mount_dir);
      ASSERT_FALSE(mount_temp_dir_->path().empty());
      base_dir_ = mount_temp_dir_->path();
    } else {
      base_dir_ = mount_dir;
    }
    auto casefold_dir = CreateCasefoldDir(base_dir_ + "/casefold_dir");
    ASSERT_THAT(casefold_dir, SyscallResultIsOk());
    casefold_dir_ = std::move(casefold_dir.value());
  }

  const std::string &base_dir() const { return base_dir_; }
  const std::string &casefold_dir() const { return casefold_dir_; }

  std::string path(std::string_view relative) const {
    return casefold_dir_ + "/" + std::string(relative);
  }

  std::string foo_lower() const { return path("foo"); }
  std::string foo_upper() const { return path("FOO"); }
  std::string foo_mixed() const { return path("Foo"); }

  std::string bar_lower() const { return path("bar"); }
  std::string bar_upper() const { return path("BAR"); }
  std::string bar_mixed() const { return path("Bar"); }

 private:
  std::optional<test_helper::ScopedTempDir> temp_dir_;
  std::optional<test_helper::ScopedLoopDevice> loop_device_;
  std::optional<test_helper::ScopedMount> scoped_mount_;
  std::optional<test_helper::ScopedTempDir> mount_temp_dir_;
  std::string base_dir_;
  std::string casefold_dir_;
};

INSTANTIATE_TEST_SUITE_P(FsCasefold, FsCasefoldTest,
                         ::testing::Values("fxfs", "tmpfs", "ext4", "f2fs"),
                         [](const testing::TestParamInfo<std::string_view> &info) {
                           return std::string(info.param);
                         });

TEST_P(FsCasefoldTest, LookupMatchesCaseVariants) {
  fbl::unique_fd file_fd(open(foo_mixed().c_str(), O_WRONLY | O_CREAT | O_EXCL, 0666));
  ASSERT_THAT(file_fd.get(), SyscallSucceeds());

  EXPECT_THAT(access(foo_lower().c_str(), F_OK), SyscallSucceeds());
  EXPECT_THAT(access(foo_upper().c_str(), F_OK), SyscallSucceeds());
}

TEST_P(FsCasefoldTest, CreateExclusiveFailsIfCaseVariantExists) {
  fbl::unique_fd file_fd(open(foo_mixed().c_str(), O_WRONLY | O_CREAT | O_EXCL, 0666));
  ASSERT_THAT(file_fd.get(), SyscallSucceeds());

  fbl::unique_fd file_fd2(open(foo_lower().c_str(), O_WRONLY | O_CREAT | O_EXCL, 0666));
  EXPECT_THAT(file_fd2.get(), SyscallFailsWithErrno(EEXIST));
}

TEST_P(FsCasefoldTest, ReaddirPreservesOriginalName) {
  fbl::unique_fd file_fd(open(foo_mixed().c_str(), O_WRONLY | O_CREAT | O_EXCL, 0666));
  ASSERT_THAT(file_fd.get(), SyscallSucceeds());

  std::vector<std::string> entries;
  ASSERT_TRUE(files::ReadDirContents(casefold_dir(), &entries));
  EXPECT_THAT(entries, testing::UnorderedElementsAre(".", "..", "Foo"));
}

TEST_P(FsCasefoldTest, UnlinkInvalidatesAllCaseVariants) {
  fbl::unique_fd fd_create(open(foo_mixed().c_str(), O_WRONLY | O_CREAT | O_EXCL, 0666));
  ASSERT_THAT(fd_create.get(), SyscallSucceeds());
  fd_create.reset();

  // Populate dentry cache with lookups for case variants.
  EXPECT_THAT(access(foo_lower().c_str(), F_OK), SyscallSucceeds());
  EXPECT_THAT(access(foo_upper().c_str(), F_OK), SyscallSucceeds());

  ASSERT_THAT(unlink(foo_lower().c_str()), SyscallSucceeds());

  // After unlinking "foo", all case variants must fail lookup with ENOENT.
  EXPECT_THAT(open(foo_upper().c_str(), O_RDONLY), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(open(foo_mixed().c_str(), O_RDONLY), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(access(foo_upper().c_str(), F_OK), SyscallFailsWithErrno(ENOENT));

  // Creating a new file as "foo" allows opening via any case variant.
  fbl::unique_fd fd_new(open(foo_lower().c_str(), O_WRONLY | O_CREAT | O_EXCL, 0666));
  ASSERT_THAT(fd_new.get(), SyscallSucceeds());

  EXPECT_THAT(access(foo_upper().c_str(), F_OK), SyscallSucceeds());
}

TEST_P(FsCasefoldTest, RenameCaseOnlyUpdatesOnDiskName) {
  std::string apple_lower = path("apple");
  std::string apple_upper = path("APPLE");

  fbl::unique_fd fd_create(open(apple_lower.c_str(), O_WRONLY | O_CREAT | O_EXCL, 0666));
  ASSERT_THAT(fd_create.get(), SyscallSucceeds());

  // Case-only rename.
  ASSERT_THAT(rename(apple_lower.c_str(), apple_upper.c_str()), SyscallSucceeds());

  // Check readdir output to verify updated casing on disk.
  std::vector<std::string> entries;
  ASSERT_TRUE(files::ReadDirContents(casefold_dir(), &entries));
  // Linux ext4 casefold does not guarantee case-only rename updates directory entries.
  EXPECT_THAT(entries, testing::UnorderedElementsAre(".", "..", testing::AnyOf("apple", "APPLE")));
}

TEST_P(FsCasefoldTest, RenameCaseOnlyNonEmptyDirectory) {
  std::string sub_dir = path("SubDir");
  std::string sub_dir_lower = path("subdir");
  std::string sub_dir_upper = path("SUBDIR");

  ASSERT_THAT(mkdir(sub_dir.c_str(), 0777), SyscallSucceeds());

  std::string nested_file = sub_dir + "/file.txt";
  ASSERT_TRUE(files::WriteFile(nested_file, "content"));

  struct stat stat_parent_before = {};
  ASSERT_THAT(stat(casefold_dir().c_str(), &stat_parent_before), SyscallSucceeds());

  // Renaming a non-empty directory to a case variant of itself succeeds.
  EXPECT_THAT(rename(sub_dir_lower.c_str(), sub_dir_upper.c_str()), SyscallSucceeds());

  EXPECT_THAT(access(path("SUBDIR/file.txt").c_str(), F_OK), SyscallSucceeds());
  EXPECT_THAT(access(path("subdir/file.txt").c_str(), F_OK), SyscallSucceeds());

  struct stat stat_parent_after = {};
  ASSERT_THAT(stat(casefold_dir().c_str(), &stat_parent_after), SyscallSucceeds());
  EXPECT_EQ(stat_parent_before.st_nlink, stat_parent_after.st_nlink);

  // Both the child directory and parent directory are non-empty and cannot be removed.
  EXPECT_THAT(rmdir(sub_dir_upper.c_str()), SyscallFailsWithErrno(ENOTEMPTY));
  EXPECT_THAT(rmdir(casefold_dir().c_str()), SyscallFailsWithErrno(ENOTEMPTY));

  // Once the nested file is unlinked, the directory can be removed.
  ASSERT_THAT(unlink(nested_file.c_str()), SyscallSucceeds());
  EXPECT_THAT(rmdir(sub_dir_upper.c_str()), SyscallSucceeds());
}

TEST_P(FsCasefoldTest, NonUtf8NameMatchesExactOpaqueBytes) {
  // Pure non-UTF-8 byte sequence matches exact opaque bytes.
  std::string non_utf8_name = path("\xFF\xFE\xFD");

  fbl::unique_fd fd(open(non_utf8_name.c_str(), O_WRONLY | O_CREAT | O_EXCL, 0666));
  ASSERT_THAT(fd.get(), SyscallSucceeds());

  EXPECT_THAT(access(non_utf8_name.c_str(), F_OK), SyscallSucceeds());
}

TEST_P(FsCasefoldTest, NonUtf8BytesSuppressCasefoldingForName) {
  // Mixed invalid UTF-8 and ASCII: invalid UTF-8 bytes suppress casefolding for the name.
  std::string mixed_name = path("Test_\xFF_File");
  fbl::unique_fd fd_mixed(open(mixed_name.c_str(), O_WRONLY | O_CREAT | O_EXCL, 0666));
  ASSERT_THAT(fd_mixed.get(), SyscallSucceeds());

  EXPECT_THAT(access(mixed_name.c_str(), F_OK), SyscallSucceeds());
  std::string mixed_lower = path("test_\xFF_file");
  EXPECT_THAT(access(mixed_lower.c_str(), F_OK), SyscallFailsWithErrno(ENOENT));
}

TEST_P(FsCasefoldTest, DirectoryChildInheritsCasefoldFlag) {
  std::string child_dir = path("SubDir");
  ASSERT_THAT(mkdir(child_dir.c_str(), 0777), SyscallSucceeds());

  fbl::unique_fd child_fd(open(child_dir.c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(child_fd.get(), SyscallSucceeds());
  int flags = 0;
  ASSERT_THAT(ioctl(child_fd.get(), FS_IOC_GETFLAGS, &flags), SyscallSucceeds());
  EXPECT_TRUE((flags & FS_CASEFOLD_FL) != 0);
}

TEST_P(FsCasefoldTest, DirectoryMultiNamePathResolvesCaseInsensitively) {
  std::string child_dir = path("SubDir");
  ASSERT_THAT(mkdir(child_dir.c_str(), 0777), SyscallSucceeds());

  std::string file_mixed = child_dir + "/NestedFile";
  std::string file_lower = path("subdir/nestedfile");
  std::string file_upper = path("SUBDIR/NESTEDFILE");

  fbl::unique_fd file_fd(open(file_mixed.c_str(), O_WRONLY | O_CREAT | O_EXCL, 0666));
  ASSERT_THAT(file_fd.get(), SyscallSucceeds());

  EXPECT_THAT(access(file_lower.c_str(), F_OK), SyscallSucceeds());
  EXPECT_THAT(access(file_upper.c_str(), F_OK), SyscallSucceeds());
}

TEST_P(FsCasefoldTest, HardLinkCreateFailsIfLinkNameCaseVariantExists) {
  fbl::unique_fd fd(open(foo_mixed().c_str(), O_WRONLY | O_CREAT | O_EXCL, 0666));
  ASSERT_THAT(fd.get(), SyscallSucceeds());

  // Creating a hard link whose link name collides in case with an existing entry must fail with
  // EEXIST.
  EXPECT_THAT(link(foo_mixed().c_str(), foo_lower().c_str()), SyscallFailsWithErrno(EEXIST));
  EXPECT_THAT(link(foo_lower().c_str(), foo_upper().c_str()), SyscallFailsWithErrno(EEXIST));
}

TEST_P(FsCasefoldTest, HardLinkResolvesSourceCaseInsensitively) {
  fbl::unique_fd fd_create(open(foo_mixed().c_str(), O_WRONLY | O_CREAT | O_EXCL, 0666));
  ASSERT_THAT(fd_create.get(), SyscallSucceeds());

  // Create hard link "Bar" pointing to source "FOO" (resolved case-insensitively).
  ASSERT_THAT(link(foo_upper().c_str(), bar_mixed().c_str()), SyscallSucceeds());

  struct stat stat_foo = {};
  struct stat stat_bar = {};
  ASSERT_THAT(stat(foo_upper().c_str(), &stat_foo), SyscallSucceeds());
  ASSERT_THAT(stat(bar_lower().c_str(), &stat_bar), SyscallSucceeds());

  EXPECT_EQ(stat_foo.st_ino, stat_bar.st_ino);
  EXPECT_EQ(stat_foo.st_dev, stat_bar.st_dev);
  EXPECT_EQ(stat_foo.st_nlink, 2u);
  EXPECT_EQ(stat_bar.st_nlink, 2u);
}

TEST_P(FsCasefoldTest, SymlinkCreateFailsIfLinkNameCaseVariantExists) {
  std::string link_mixed = path("LinkA");
  std::string link_lower = path("linka");

  ASSERT_THAT(symlink("target_path", link_mixed.c_str()), SyscallSucceeds());
  EXPECT_THAT(symlink("other_target", link_lower.c_str()), SyscallFailsWithErrno(EEXIST));
}

TEST_P(FsCasefoldTest, SymlinkLookupMatchesCaseVariants) {
  std::string link_mixed = path("LinkA");
  std::string link_upper = path("LINKA");

  ASSERT_THAT(symlink("target_path", link_mixed.c_str()), SyscallSucceeds());

  char buf[64] = {};
  ssize_t len = readlink(link_upper.c_str(), buf, sizeof(buf) - 1);
  ASSERT_THAT(len, SyscallSucceedsWithValue(11));
  EXPECT_EQ(std::string(buf, len), "target_path");
}

TEST_P(FsCasefoldTest, SymlinkTraversalResolvesTargetCaseInsensitively) {
  // Create an on-disk target file "TargetFile".
  std::string target_file = path("TargetFile");
  fbl::unique_fd fd(open(target_file.c_str(), O_WRONLY | O_CREAT | O_EXCL, 0666));
  ASSERT_THAT(fd.get(), SyscallSucceeds());

  // Symlink points to "targetfile" (lowercase).
  std::string symlink_file = path("SymlinkToTarget");
  ASSERT_THAT(symlink("targetfile", symlink_file.c_str()), SyscallSucceeds());

  // Opening the symlink follows it and resolves "targetfile" to "TargetFile" case-insensitively.
  EXPECT_THAT(access(symlink_file.c_str(), F_OK), SyscallSucceeds());
}

TEST_P(FsCasefoldTest, RenameRemovesSourceCaseVariants) {
  std::string src_mixed = path("Source");
  std::string src_lower = path("source");
  std::string src_upper = path("SOURCE");
  std::string dst_mixed = path("Target");
  std::string dst_lower = path("target");

  ASSERT_TRUE(files::WriteFile(src_mixed, "source_data"));

  ASSERT_THAT(rename(src_lower.c_str(), dst_mixed.c_str()), SyscallSucceeds());

  EXPECT_THAT(open(src_mixed.c_str(), O_RDONLY), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(open(src_lower.c_str(), O_RDONLY), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(open(src_upper.c_str(), O_RDONLY), SyscallFailsWithErrno(ENOENT));

  EXPECT_THAT(access(dst_lower.c_str(), F_OK), SyscallSucceeds());
}

TEST_P(FsCasefoldTest, RenameOverwritesDestinationCaseVariant) {
  std::string src_mixed = path("Source");
  std::string src_lower = path("source");
  std::string dst_mixed = path("Target");
  std::string dst_upper = path("TARGET");

  ASSERT_TRUE(files::WriteFile(src_mixed, "source_data"));
  ASSERT_TRUE(files::WriteFile(dst_mixed, "target_data"));

  // Rename source (addressed as lower) over target (addressed as upper).
  ASSERT_THAT(rename(src_lower.c_str(), dst_upper.c_str()), SyscallSucceeds());

  EXPECT_THAT(open(src_mixed.c_str(), O_RDONLY), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(open(src_lower.c_str(), O_RDONLY), SyscallFailsWithErrno(ENOENT));

  EXPECT_THAT(access(dst_mixed.c_str(), F_OK), SyscallSucceeds());

  std::string content;
  ASSERT_TRUE(files::ReadFileToString(dst_mixed, &content));
  EXPECT_EQ(content, "source_data");
}

TEST_P(FsCasefoldTest, RenameNoReplaceFailsIfDestinationCaseVariantExists) {
  ASSERT_TRUE(files::WriteFile(foo_mixed(), "foo_data"));
  ASSERT_TRUE(files::WriteFile(bar_mixed(), "bar_data"));

  // RENAME_NOREPLACE must fail with EEXIST when destination exists as a case variant.
  EXPECT_THAT(
      renameat2(AT_FDCWD, bar_mixed().c_str(), AT_FDCWD, foo_lower().c_str(), RENAME_NOREPLACE),
      SyscallFailsWithErrno(EEXIST));

  EXPECT_THAT(access(foo_mixed().c_str(), F_OK), SyscallSucceeds());
  EXPECT_THAT(access(bar_mixed().c_str(), F_OK), SyscallSucceeds());
}

TEST_P(FsCasefoldTest, RenameExchangeSwapsEntriesAcrossCaseVariants) {
  std::string file1_mixed = path("FileOne");
  std::string file1_lower = path("fileone");
  std::string file2_mixed = path("FileTwo");
  std::string file2_upper = path("FILETWO");

  ASSERT_TRUE(files::WriteFile(file1_mixed, "payload_one"));
  ASSERT_TRUE(files::WriteFile(file2_mixed, "payload_two"));

  // Exchange FileOne (as lower) and FileTwo (as upper).
  ASSERT_THAT(
      renameat2(AT_FDCWD, file1_lower.c_str(), AT_FDCWD, file2_upper.c_str(), RENAME_EXCHANGE),
      SyscallSucceeds());

  EXPECT_THAT(access(file1_mixed.c_str(), F_OK), SyscallSucceeds());
  EXPECT_THAT(access(file2_mixed.c_str(), F_OK), SyscallSucceeds());

  std::string content1;
  ASSERT_TRUE(files::ReadFileToString(file1_mixed, &content1));
  EXPECT_EQ(content1, "payload_two");

  std::string content2;
  ASSERT_TRUE(files::ReadFileToString(file2_mixed, &content2));
  EXPECT_EQ(content2, "payload_one");
}

TEST_P(FsCasefoldTest, RenameExchangeSameEntryCaseVariantsSucceeds) {
  ASSERT_TRUE(files::WriteFile(foo_mixed(), "foo_data"));

  // Exchanging an entry with a case variant of itself is a no-op that succeeds per Linux VFS.
  EXPECT_THAT(
      renameat2(AT_FDCWD, foo_lower().c_str(), AT_FDCWD, foo_upper().c_str(), RENAME_EXCHANGE),
      SyscallSucceeds());

  EXPECT_THAT(access(foo_mixed().c_str(), F_OK), SyscallSucceeds());
  EXPECT_THAT(access(foo_lower().c_str(), F_OK), SyscallSucceeds());
  EXPECT_THAT(access(foo_upper().c_str(), F_OK), SyscallSucceeds());

  // Check readdir output to verify the original creation name is preserved.
  std::vector<std::string> entries;
  ASSERT_TRUE(files::ReadDirContents(casefold_dir(), &entries));
  EXPECT_THAT(entries, testing::UnorderedElementsAre(".", "..", "Foo"));
}

TEST_P(FsCasefoldTest, RenameCrossCasefoldBoundary) {
  std::string normal_dir = base_dir() + "/normal_dir";
  ASSERT_THAT(mkdir(normal_dir.c_str(), 0777), SyscallSucceeds());

  std::string normal_file = normal_dir + "/hello.txt";
  ASSERT_TRUE(files::WriteFile(normal_file, "hello_content"));

  // Move from normal (case-sensitive) directory to casefolded directory as "Hello.Txt".
  std::string moved_mixed = path("Hello.Txt");
  std::string moved_lower = path("hello.txt");
  std::string moved_upper = path("HELLO.TXT");

  ASSERT_THAT(rename(normal_file.c_str(), moved_mixed.c_str()), SyscallSucceeds());

  EXPECT_THAT(access(normal_file.c_str(), F_OK), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(access(moved_lower.c_str(), F_OK), SyscallSucceeds());
  EXPECT_THAT(access(moved_upper.c_str(), F_OK), SyscallSucceeds());

  // Move back from casefolded directory (addressed as uppercase) to normal directory as "back.txt".
  std::string back_file = normal_dir + "/back.txt";
  ASSERT_THAT(rename(moved_upper.c_str(), back_file.c_str()), SyscallSucceeds());

  EXPECT_THAT(access(moved_lower.c_str(), F_OK), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(access(back_file.c_str(), F_OK), SyscallSucceeds());
  std::string back_file_upper = normal_dir + "/BACK.TXT";
  EXPECT_THAT(access(back_file_upper.c_str(), F_OK), SyscallFailsWithErrno(ENOENT));

  std::string content;
  ASSERT_TRUE(files::ReadFileToString(back_file, &content));
  EXPECT_EQ(content, "hello_content");
}

TEST_P(FsCasefoldTest, UnicodeBasicEquivalence) {
  // 1. Latin NFC vs NFD with case variations.
  // Precomposed NFC "café" (4 bytes: 'c', 'a', 'f', U+00E9 "\xC3\xA9")
  std::string cafe_nfc_lower = path("caf\xC3\xA9");
  // Precomposed NFC "CAFÉ" (4 bytes: 'C', 'A', 'F', U+00C9 "\xC3\x89")
  std::string cafe_nfc_upper = path("CAF\xC3\x89");
  // Decomposed NFD "café" (5 bytes: 'c', 'a', 'f', 'e', U+0301 "\xCC\x81")
  std::string cafe_nfd_lower = path("cafe\xCC\x81");
  // Decomposed NFD "CAFÉ" (5 bytes: 'C', 'A', 'F', 'E', U+0301 "\xCC\x81")
  std::string cafe_nfd_upper = path("CAFE\xCC\x81");

  fbl::unique_fd fd(open(cafe_nfc_lower.c_str(), O_WRONLY | O_CREAT | O_EXCL, 0666));
  ASSERT_THAT(fd.get(), SyscallSucceeds());

  // Access checks must succeed across all 4 NFC/NFD case variants.
  EXPECT_THAT(access(cafe_nfc_upper.c_str(), F_OK), SyscallSucceeds());
  EXPECT_THAT(access(cafe_nfd_lower.c_str(), F_OK), SyscallSucceeds());
  EXPECT_THAT(access(cafe_nfd_upper.c_str(), F_OK), SyscallSucceeds());

  // Inode identity must match across NFC and NFD.
  struct stat stat_nfc = {};
  struct stat stat_nfd = {};
  ASSERT_THAT(stat(cafe_nfc_lower.c_str(), &stat_nfc), SyscallSucceeds());
  ASSERT_THAT(stat(cafe_nfd_upper.c_str(), &stat_nfd), SyscallSucceeds());
  EXPECT_EQ(stat_nfc.st_ino, stat_nfd.st_ino);
  EXPECT_EQ(stat_nfc.st_dev, stat_nfd.st_dev);

  // 2. Non-Latin script: Greek uppercase "ΔΟΚΙΜΗ" vs lowercase "δοκιμη".
  std::string greek_upper = path("\xCE\x94\xCE\x9F\xCE\x9A\xCE\x99\xCE\x9C\xCE\x97");
  std::string greek_lower = path("\xCE\xB4\xCE\xBF\xCE\xBA\xCE\xB9\xCE\xBC\xCE\xB7");

  fbl::unique_fd fd_greek(open(greek_upper.c_str(), O_WRONLY | O_CREAT | O_EXCL, 0666));
  ASSERT_THAT(fd_greek.get(), SyscallSucceeds());

  EXPECT_THAT(access(greek_lower.c_str(), F_OK), SyscallSucceeds());
}

TEST_P(FsCasefoldTest, UnicodeCreateExclusiveFailsAcrossCanonicalEquivalence) {
  std::string cafe_nfc_lower = path("caf\xC3\xA9");
  std::string cafe_nfd_lower = path("cafe\xCC\x81");

  fbl::unique_fd fd(open(cafe_nfc_lower.c_str(), O_WRONLY | O_CREAT | O_EXCL, 0666));
  ASSERT_THAT(fd.get(), SyscallSucceeds());

  // Creating with O_EXCL using decomposed form must fail with EEXIST.
  fbl::unique_fd fd_nfd(open(cafe_nfd_lower.c_str(), O_WRONLY | O_CREAT | O_EXCL, 0666));
  EXPECT_THAT(fd_nfd.get(), SyscallFailsWithErrno(EEXIST));
}

TEST_P(FsCasefoldTest, UnicodeUnlinkRemovesAllCanonicalEquivalenceVariants) {
  std::string cafe_nfc_lower = path("caf\xC3\xA9");
  std::string cafe_nfd_lower = path("cafe\xCC\x81");
  std::string cafe_nfd_upper = path("CAFE\xCC\x81");

  ASSERT_TRUE(files::WriteFile(cafe_nfc_lower, "cafe_data"));

  // Unlink using NFD must succeed and remove the entry for all variants.
  ASSERT_THAT(unlink(cafe_nfd_lower.c_str()), SyscallSucceeds());
  EXPECT_THAT(open(cafe_nfc_lower.c_str(), O_RDONLY), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(open(cafe_nfd_upper.c_str(), O_RDONLY), SyscallFailsWithErrno(ENOENT));
}

TEST_P(FsCasefoldTest, UnicodeLookupGivenNameExceedingNameMaxMatchesNormalizedName) {
  // Construct a 200-byte precomposed NFC name (100 repetitions of U+00E9 "\xC3\xA9", 2 bytes each).
  // This is <= NAME_MAX (255 bytes) in NFC form, but expands to 300 bytes in decomposed NFD form
  // (100 repetitions of 'e' + U+0301 "\xCC\x81", 3 bytes each).
  std::string nfc_name;
  std::string nfd_name;
  for (int i = 0; i < 100; ++i) {
    nfc_name += "\xC3\xA9";
    nfd_name += "e\xCC\x81";
  }
  ASSERT_EQ(nfc_name.size(), 200u);
  ASSERT_EQ(nfd_name.size(), 300u);

  std::string nfc_path = path(nfc_name);
  std::string nfd_path = path(nfd_name);

  // Creating via the 200-byte NFC name succeeds (raw length <= NAME_MAX).
  fbl::unique_fd fd(open(nfc_path.c_str(), O_WRONLY | O_CREAT | O_EXCL, 0666));
  ASSERT_THAT(fd.get(), SyscallSucceeds());

  EXPECT_THAT(access(nfc_path.c_str(), F_OK), SyscallSucceeds());

  // Looking up via the 300-byte NFD name succeeds in Linux casefold filesystems because
  // the given name normalizes to the 200-byte NFC name on disk.
  EXPECT_THAT(access(nfd_path.c_str(), F_OK), SyscallSucceeds());
  fbl::unique_fd nfd_fd(open(nfd_path.c_str(), O_RDONLY));
  EXPECT_THAT(nfd_fd.get(), SyscallSucceeds());
  EXPECT_THAT(fbl::unique_fd(open(nfd_path.c_str(), O_WRONLY | O_CREAT | O_EXCL, 0666)).get(),
              SyscallFailsWithErrno(EEXIST));
}

TEST_P(FsCasefoldTest, UnmatchedNameExceedingNameMaxFailsWithEnametoolong) {
  std::string existing_path = foo_mixed();
  fbl::unique_fd fd(open(existing_path.c_str(), O_WRONLY | O_CREAT | O_EXCL, 0666));
  ASSERT_THAT(fd.get(), SyscallSucceeds());

  std::string unmatched_long_path = path(std::string(NAME_MAX + 1, 'a'));
  EXPECT_THAT(access(unmatched_long_path.c_str(), F_OK), SyscallFailsWithErrno(ENAMETOOLONG));
  EXPECT_THAT(fbl::unique_fd(open(unmatched_long_path.c_str(), O_WRONLY | O_CREAT, 0666)).get(),
              SyscallFailsWithErrno(ENAMETOOLONG));
  EXPECT_THAT(rename(existing_path.c_str(), unmatched_long_path.c_str()),
              SyscallFailsWithErrno(ENAMETOOLONG));
}

TEST_P(FsCasefoldTest, SetCasefoldRequiresInodeOwnerOrCapFowner) {
  if (!test_helper::HasCapability(CAP_SETUID) || !test_helper::HasCapability(CAP_SETGID) ||
      !test_helper::HasCapability(CAP_CHOWN) || !test_helper::HasCapability(CAP_FOWNER)) {
    GTEST_SKIP() << "Need CAP_SETUID, CAP_SETGID, CAP_CHOWN, and CAP_FOWNER";
  }

  constexpr uid_t kOwnerUid = 65534;
  constexpr gid_t kOwnerGid = 65534;
  constexpr uid_t kCapFownerUid = 65533;
  constexpr gid_t kCapFownerGid = 65533;
  constexpr uint32_t kCasefoldFlag = FS_CASEFOLD_FL;

  ASSERT_THAT(chmod(base_dir().c_str(), 0755), SyscallSucceeds());
  fbl::unique_fd base_fd(open(base_dir().c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(base_fd.get(), SyscallSucceeds());

  std::string root_dir = base_dir() + "/root_owned_dir";
  std::string user_dir = base_dir() + "/user_owned_dir";
  ASSERT_THAT(mkdir(root_dir.c_str(), 0755), SyscallSucceeds());
  ASSERT_THAT(mkdir(user_dir.c_str(), 0755), SyscallSucceeds());
  ASSERT_THAT(chown(user_dir.c_str(), kOwnerUid, kOwnerGid), SyscallSucceeds());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_THAT(setresgid(kOwnerGid, kOwnerGid, kOwnerGid), SyscallSucceeds());
    ASSERT_THAT(setresuid(kOwnerUid, kOwnerUid, kOwnerUid), SyscallSucceeds());
    test_helper::DropAllCapabilities();

    fbl::unique_fd root_dir_fd(openat(base_fd.get(), "root_owned_dir", O_RDONLY | O_DIRECTORY));
    ASSERT_THAT(root_dir_fd.get(), SyscallSucceeds());
    uint32_t flags = 0;
    ASSERT_THAT(ioctl(root_dir_fd.get(), FS_IOC_GETFLAGS, &flags), SyscallSucceeds());
    // Non-owner without CAP_FOWNER fails with EPERM even when leaving flags unchanged.
    EXPECT_THAT(ioctl(root_dir_fd.get(), FS_IOC_SETFLAGS, &flags), SyscallFailsWithErrno(EPERM));
    uint32_t casefold_flags = flags | kCasefoldFlag;
    EXPECT_THAT(ioctl(root_dir_fd.get(), FS_IOC_SETFLAGS, &casefold_flags),
                SyscallFailsWithErrno(EPERM));

    fbl::unique_fd user_dir_fd(openat(base_fd.get(), "user_owned_dir", O_RDONLY | O_DIRECTORY));
    ASSERT_THAT(user_dir_fd.get(), SyscallSucceeds());
    flags = 0;
    ASSERT_THAT(ioctl(user_dir_fd.get(), FS_IOC_GETFLAGS, &flags), SyscallSucceeds());
    flags |= kCasefoldFlag;
    ASSERT_THAT(ioctl(user_dir_fd.get(), FS_IOC_SETFLAGS, &flags), SyscallSucceeds());
    uint32_t updated_flags = 0;
    ASSERT_THAT(ioctl(user_dir_fd.get(), FS_IOC_GETFLAGS, &updated_flags), SyscallSucceeds());
    EXPECT_NE(updated_flags & kCasefoldFlag, 0u);
  });
  ASSERT_TRUE(helper.WaitForChildren());

  // Non-root process with only CAP_FOWNER in its effective set can clear FS_CASEFOLD_FL on a
  // directory owned by another UID.
  helper.RunInForkedProcess([&] {
    ASSERT_THAT(prctl(PR_SET_KEEPCAPS, 1), SyscallSucceeds());
    ASSERT_THAT(setresgid(kCapFownerGid, kCapFownerGid, kCapFownerGid), SyscallSucceeds());
    ASSERT_THAT(setresuid(kCapFownerUid, kCapFownerUid, kCapFownerUid), SyscallSucceeds());
    test_helper::SetCapabilityEffective(CAP_FOWNER);

    fbl::unique_fd user_dir_fd(openat(base_fd.get(), "user_owned_dir", O_RDONLY | O_DIRECTORY));
    ASSERT_THAT(user_dir_fd.get(), SyscallSucceeds());
    uint32_t flags = 0;
    ASSERT_THAT(ioctl(user_dir_fd.get(), FS_IOC_GETFLAGS, &flags), SyscallSucceeds());
    flags &= ~kCasefoldFlag;
    ASSERT_THAT(ioctl(user_dir_fd.get(), FS_IOC_SETFLAGS, &flags), SyscallSucceeds());
    uint32_t updated_flags = 0;
    ASSERT_THAT(ioctl(user_dir_fd.get(), FS_IOC_GETFLAGS, &updated_flags), SyscallSucceeds());
    EXPECT_EQ(updated_flags & kCasefoldFlag, 0u);
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_P(FsCasefoldTest, SetFlagsOnReadOnlyBindMount) {
  std::string source_dir = base_dir() + "/ro_flags_source";
  ASSERT_THAT(mkdir(source_dir.c_str(), 0755), SyscallSucceeds());

  test_helper::ScopedTempDir ro_parent;
  std::string ro_mount_path = ro_parent.path() + "/mnt";
  auto ro_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMount::CreateDirAndMount(source_dir, ro_mount_path, "", MS_BIND));
  ASSERT_THAT(
      mount(nullptr, ro_mount_path.c_str(), nullptr, MS_BIND | MS_REMOUNT | MS_RDONLY, nullptr),
      SyscallSucceeds());

  fbl::unique_fd dir_fd(open(ro_mount_path.c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(dir_fd.get(), SyscallSucceeds());

  // Reading the userspace argument precedes the read-only mount check.
  EXPECT_THAT(ioctl(dir_fd.get(), FS_IOC_SETFLAGS, nullptr), SyscallFailsWithErrno(EFAULT));

  uint32_t flags = 0;
  ASSERT_THAT(ioctl(dir_fd.get(), FS_IOC_GETFLAGS, &flags), SyscallSucceeds());
  EXPECT_THAT(ioctl(dir_fd.get(), FS_IOC_SETFLAGS, &flags), SyscallFailsWithErrno(EROFS));
  flags |= FS_CASEFOLD_FL;
  EXPECT_THAT(ioctl(dir_fd.get(), FS_IOC_SETFLAGS, &flags), SyscallFailsWithErrno(EROFS));
}

TEST_P(FsCasefoldTest, UnicodeCanonicalEquivalenceWithMultiByteExpansion) {
  // Construct an unexpanded 160-byte name (80 repetitions of Latin Capital Letter I with Dot Above,
  // U+0130, "\xC4\xB0", 2 bytes each).
  // Under Unicode casefolding, each character expands to 3 bytes ('i' + combining dot
  // "\x69\xCC\x87"), resulting in a 240-byte expanded name (still <= NAME_MAX = 255 bytes).
  std::string dotted_i_upper;
  std::string dotted_i_lower;
  for (int i = 0; i < 80; ++i) {
    dotted_i_upper += "\xC4\xB0";
    dotted_i_lower += "\x69\xCC\x87";
  }
  ASSERT_EQ(dotted_i_upper.size(), 160u);
  ASSERT_EQ(dotted_i_lower.size(), 240u);

  std::string dotted_i_upper_path = path(dotted_i_upper);
  std::string dotted_i_lower_path = path(dotted_i_lower);

  // Creating via the 160-byte name succeeds.
  fbl::unique_fd fd(open(dotted_i_upper_path.c_str(), O_WRONLY | O_CREAT | O_EXCL, 0666));
  ASSERT_THAT(fd.get(), SyscallSucceeds());

  // Accessing via the expanded 240-byte casefolded representation succeeds across the length
  // expansion.
  EXPECT_THAT(access(dotted_i_lower_path.c_str(), F_OK), SyscallSucceeds());
}

// An empty directory on a casefold-enabled mount can toggle FS_CASEFOLD_FL on and off, and
// performs case-insensitive lookups only while enabled.
TEST_P(FsCasefoldTest, EmptyDirCanToggleCasefold) {
  const std::string dir = base_dir() + "/empty";
  ASSERT_THAT(mkdir(dir.c_str(), 0755), SyscallSucceeds());

  ASSERT_THAT(test_helper::SetCasefold(dir, true), SyscallResultIsOk());
  {
    const std::string file = dir + "/Foo";
    fbl::unique_fd fd(open(file.c_str(), O_CREAT | O_EXCL | O_RDWR | O_CLOEXEC, 0644));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
    EXPECT_THAT(access((dir + "/foo").c_str(), F_OK), SyscallSucceeds());
    ASSERT_THAT(unlink(file.c_str()), SyscallSucceeds());
  }

  ASSERT_THAT(test_helper::SetCasefold(dir, false), SyscallResultIsOk());
  {
    const std::string file = dir + "/Bar";
    fbl::unique_fd fd(open(file.c_str(), O_CREAT | O_EXCL | O_RDWR | O_CLOEXEC, 0644));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
    EXPECT_THAT(access(file.c_str(), F_OK), SyscallSucceeds());
    EXPECT_THAT(access((dir + "/bar").c_str(), F_OK), SyscallFailsWithErrno(ENOENT));
    ASSERT_THAT(unlink(file.c_str()), SyscallSucceeds());
  }

  EXPECT_THAT(rmdir(dir.c_str()), SyscallSucceeds());
}

// Enabling FS_CASEFOLD_FL on a non-empty directory fails with ENOTEMPTY without flipping the flag,
// losing existing entries, or blocking subsequent unlink and rmdir.
TEST_P(FsCasefoldTest, EnableCasefoldOnNonEmptyDirFailsWithEnotempty) {
  const std::string dir = base_dir() + "/nonempty";
  ASSERT_THAT(mkdir(dir.c_str(), 0755), SyscallSucceeds());

  const std::string file = dir + "/child";
  fbl::unique_fd fd(open(file.c_str(), O_CREAT | O_EXCL | O_RDWR | O_CLOEXEC, 0644));
  ASSERT_THAT(fd.get(), SyscallSucceeds());
  fd.reset();

  EXPECT_THAT(test_helper::SetCasefold(dir, true), SyscallResultIsErrno(ENOTEMPTY));
  {
    fbl::unique_fd dir_fd(open(dir.c_str(), O_RDONLY | O_DIRECTORY | O_CLOEXEC));
    ASSERT_THAT(dir_fd.get(), SyscallSucceeds());
    uint32_t flags = 0;
    ASSERT_THAT(ioctl(dir_fd.get(), FS_IOC_GETFLAGS, &flags), SyscallSucceeds());
    EXPECT_EQ(flags & FS_CASEFOLD_FL, 0u);
  }

  std::vector<std::string> entries;
  ASSERT_TRUE(files::ReadDirContents(dir, &entries));
  EXPECT_THAT(entries, ::testing::Contains("child"));
  EXPECT_THAT(access(file.c_str(), F_OK), SyscallSucceeds());
  EXPECT_THAT(access((dir + "/CHILD").c_str(), F_OK), SyscallFailsWithErrno(ENOENT));

  EXPECT_THAT(unlink(file.c_str()), SyscallSucceeds());
  EXPECT_THAT(rmdir(dir.c_str()), SyscallSucceeds());
}

// Disabling FS_CASEFOLD_FL on a non-empty casefolded directory fails with ENOTEMPTY while keeping
// the entry accessible case-insensitively and removable afterward.
TEST_P(FsCasefoldTest, DisableCasefoldOnNonEmptyDirFailsWithEnotempty) {
  const std::string dir = base_dir() + "/casefold_nonempty";
  ASSERT_THAT(mkdir(dir.c_str(), 0755), SyscallSucceeds());
  ASSERT_THAT(test_helper::SetCasefold(dir, true), SyscallResultIsOk());

  const std::string file = dir + "/Child";
  fbl::unique_fd fd(open(file.c_str(), O_CREAT | O_EXCL | O_RDWR | O_CLOEXEC, 0644));
  ASSERT_THAT(fd.get(), SyscallSucceeds());
  fd.reset();

  EXPECT_THAT(test_helper::SetCasefold(dir, false), SyscallResultIsErrno(ENOTEMPTY));
  {
    fbl::unique_fd dir_fd(open(dir.c_str(), O_RDONLY | O_DIRECTORY | O_CLOEXEC));
    ASSERT_THAT(dir_fd.get(), SyscallSucceeds());
    uint32_t flags = 0;
    ASSERT_THAT(ioctl(dir_fd.get(), FS_IOC_GETFLAGS, &flags), SyscallSucceeds());
    EXPECT_NE(flags & FS_CASEFOLD_FL, 0u);
  }

  std::vector<std::string> entries;
  ASSERT_TRUE(files::ReadDirContents(dir, &entries));
  EXPECT_THAT(entries, ::testing::Contains("Child"));
  EXPECT_THAT(access((dir + "/child").c_str(), F_OK), SyscallSucceeds());

  EXPECT_THAT(unlink(file.c_str()), SyscallSucceeds());
  EXPECT_THAT(rmdir(dir.c_str()), SyscallSucceeds());
}

// Enabling FS_CASEFOLD_FL on a directory containing an open subdirectory fails with ENOTEMPTY,
// preserves the subdirectory entry, rejects duplicate mkdir with EEXIST, and allows cleanup.
TEST_P(FsCasefoldTest, EnableCasefoldWithSubdirPreservesSubdirAndAllowsRmdir) {
  const std::string dir = base_dir() + "/with_subdir";
  const std::string sub = dir + "/sub";
  ASSERT_THAT(mkdir(dir.c_str(), 0755), SyscallSucceeds());
  ASSERT_THAT(mkdir(sub.c_str(), 0755), SyscallSucceeds());

  fbl::unique_fd sub_fd(open(sub.c_str(), O_RDONLY | O_DIRECTORY | O_CLOEXEC));
  ASSERT_THAT(sub_fd.get(), SyscallSucceeds());

  EXPECT_THAT(test_helper::SetCasefold(dir, true), SyscallResultIsErrno(ENOTEMPTY));

  std::vector<std::string> entries;
  ASSERT_TRUE(files::ReadDirContents(dir, &entries));
  EXPECT_THAT(entries, ::testing::Contains("sub"));
  EXPECT_THAT(mkdir(sub.c_str(), 0755), SyscallFailsWithErrno(EEXIST));

  sub_fd.reset();
  EXPECT_THAT(rmdir(sub.c_str()), SyscallSucceeds());
  EXPECT_THAT(rmdir(dir.c_str()), SyscallSucceeds());
}

TEST(FsTest, GetdentsLazyAndUnmappedBuffer) {
  struct linux_dirent64 {
    uint64_t d_ino;
    int64_t d_off;
    uint16_t d_reclen;
    uint8_t d_type;
    char d_name[];
  };

  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  test_helper::ScopedTempDir temp_dir;
  std::string child_file = temp_dir.path() + "/child_file";
  {
    fbl::unique_fd fd(open(child_file.c_str(), O_WRONLY | O_CREAT | O_EXCL, 0666));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
  }

  for (const std::string &dir_path :
       {temp_dir.path(), std::string("/proc"), std::string("/sys"), std::string("/")}) {
    SCOPED_TRACE(dir_path);

    // 1. Fresh un-faulted anonymous mapping exercises lazy mapping materialization inside
    // getdents64.
    auto lazy_buf = test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ | PROT_WRITE,
                                                  MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ASSERT_THAT(lazy_buf, SyscallResultIsOk());

    fbl::unique_fd dir_fd(open(dir_path.c_str(), O_RDONLY | O_DIRECTORY));
    ASSERT_THAT(dir_fd.get(), SyscallSucceeds());
    long nread = syscall(SYS_getdents64, dir_fd.get(), lazy_buf->mapping(), page_size);
    ASSERT_THAT(nread,
                SyscallSucceedsWithValue(::testing::Ge(static_cast<long>(sizeof(linux_dirent64)))));
    ASSERT_LE(static_cast<size_t>(nread), page_size);

    const size_t first_reclen = static_cast<const linux_dirent64 *>(lazy_buf->mapping())->d_reclen;
    ASSERT_GE(first_reclen, sizeof(linux_dirent64));
    ASSERT_LE(first_reclen, static_cast<size_t>(nread));

    // 2. Buffer adjacent to a PROT_NONE guard page exercises partial usercopy faults after the
    // first directory entry has been emitted.
    auto two_pages = test_helper::ScopedMMap::MMap(nullptr, 2 * page_size, PROT_READ | PROT_WRITE,
                                                   MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ASSERT_THAT(two_pages, SyscallResultIsOk());
    auto *bytes = static_cast<uint8_t *>(two_pages->mapping());
    ASSERT_THAT(mprotect(bytes + page_size, page_size, PROT_NONE), SyscallSucceeds());

    ASSERT_THAT(lseek(dir_fd.get(), 0, SEEK_SET), SyscallSucceeds());
    // Place the buffer so that exactly the first entry fits before hitting the PROT_NONE page.
    void *straddling_buf = bytes + page_size - first_reclen;
    EXPECT_THAT(syscall(SYS_getdents64, dir_fd.get(), straddling_buf, page_size),
                SyscallSucceedsWithValue(static_cast<long>(first_reclen)));
  }
}

long Openat2Call(int dfd, const char *path, open_how how) {
  return syscall(SYS_openat2, dfd, path, &how, sizeof(how));
}

TEST(FsTest, Openat2TrailingAbsoluteSymlinkWithResolveBeneathFailsWithExdev) {
  test_helper::ScopedTempDir temp_dir;
  const std::string outside_file = temp_dir.path() + "/outside";
  ASSERT_TRUE(files::WriteFile(outside_file, "outside"));

  const std::string jail_dir = temp_dir.path() + "/jail";
  ASSERT_THAT(mkdir(jail_dir.c_str(), 0700), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(jail_dir + "/outside", "inside"));

  ASSERT_THAT(symlink(outside_file.c_str(), (jail_dir + "/escape_abs").c_str()), SyscallSucceeds());
  ASSERT_THAT(symlink("/outside", (jail_dir + "/confined_abs").c_str()), SyscallSucceeds());

  fbl::unique_fd jail_fd(open(jail_dir.c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(jail_fd.get(), SyscallSucceeds());

  EXPECT_THAT(Openat2Call(jail_fd.get(), "escape_abs",
                          open_how{.flags = O_RDONLY, .resolve = RESOLVE_BENEATH}),
              SyscallFailsWithErrno(EXDEV));
  EXPECT_THAT(Openat2Call(jail_fd.get(), "confined_abs",
                          open_how{.flags = O_RDONLY, .resolve = RESOLVE_BENEATH}),
              SyscallFailsWithErrno(EXDEV));
}

TEST(FsTest, Openat2TrailingAbsoluteSymlinkWithResolveInRootResolvesWithinRoot) {
  test_helper::ScopedTempDir temp_dir;
  const std::string outside_file = temp_dir.path() + "/outside";
  ASSERT_TRUE(files::WriteFile(outside_file, "outside"));

  const std::string jail_dir = temp_dir.path() + "/jail";
  ASSERT_THAT(mkdir(jail_dir.c_str(), 0700), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(jail_dir + "/outside", "inside"));
  ASSERT_THAT(symlink("/outside", (jail_dir + "/confined_abs").c_str()), SyscallSucceeds());

  fbl::unique_fd jail_fd(open(jail_dir.c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(jail_fd.get(), SyscallSucceeds());

  fbl::unique_fd confined_fd(static_cast<int>(Openat2Call(
      jail_fd.get(), "confined_abs", open_how{.flags = O_RDONLY, .resolve = RESOLVE_IN_ROOT})));
  ASSERT_THAT(confined_fd.get(), SyscallSucceeds());
  char buf[16] = {};
  ASSERT_THAT(read(confined_fd.get(), buf, sizeof(buf)), SyscallSucceedsWithValue(6));
  EXPECT_EQ(std::string_view(buf, 6), "inside");
}

TEST(FsTest, Openat2SymlinkWithResolveNoXdevSucceedsOnSameMountAndFailsAcrossMounts) {
  test_helper::ScopedTempDir temp_dir;
  const std::string jail_dir = temp_dir.path() + "/jail";
  ASSERT_THAT(mkdir(jail_dir.c_str(), 0700), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(jail_dir + "/inside", "inside"));
  ASSERT_THAT(symlink("inside", (jail_dir + "/same_mount_link").c_str()), SyscallSucceeds());
  ASSERT_THAT(symlink("/inside", (jail_dir + "/same_mount_abs_link").c_str()), SyscallSucceeds());
  ASSERT_THAT(symlink("/proc/self/stat", (jail_dir + "/proc_link").c_str()), SyscallSucceeds());

  fbl::unique_fd jail_fd(open(jail_dir.c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(jail_fd.get(), SyscallSucceeds());

  // Same-mount relative and RESOLVE_IN_ROOT absolute symlinks succeed under RESOLVE_NO_XDEV.
  fbl::unique_fd rel_fd(static_cast<int>(Openat2Call(
      jail_fd.get(), "same_mount_link", open_how{.flags = O_RDONLY, .resolve = RESOLVE_NO_XDEV})));
  ASSERT_THAT(rel_fd.get(), SyscallSucceeds());

  fbl::unique_fd abs_fd(static_cast<int>(
      Openat2Call(jail_fd.get(), "same_mount_abs_link",
                  open_how{.flags = O_RDONLY, .resolve = RESOLVE_IN_ROOT | RESOLVE_NO_XDEV})));
  ASSERT_THAT(abs_fd.get(), SyscallSucceeds());

  // Cross-mount symlink fails with EXDEV under RESOLVE_NO_XDEV.
  EXPECT_THAT(Openat2Call(jail_fd.get(), "proc_link",
                          open_how{.flags = O_RDONLY, .resolve = RESOLVE_NO_XDEV}),
              SyscallFailsWithErrno(EXDEV));
}

TEST(FsTest, Openat2IntermediateRegularSymlinkEnforcesResolveFlags) {
  test_helper::ScopedTempDir temp_dir;
  const std::string outside_dir = temp_dir.path() + "/outside_dir";
  ASSERT_THAT(mkdir(outside_dir.c_str(), 0700), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(outside_dir + "/file", "outside"));

  const std::string jail_dir = temp_dir.path() + "/jail";
  ASSERT_THAT(mkdir(jail_dir.c_str(), 0700), SyscallSucceeds());
  const std::string target_dir = jail_dir + "/target_dir";
  ASSERT_THAT(mkdir(target_dir.c_str(), 0700), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(target_dir + "/file", "inside"));
  const std::string sub_dir = jail_dir + "/sub";
  ASSERT_THAT(mkdir(sub_dir.c_str(), 0700), SyscallSucceeds());

  ASSERT_THAT(symlink("../target_dir", (sub_dir + "/rel_dir_link").c_str()), SyscallSucceeds());
  ASSERT_THAT(symlink("/target_dir", (sub_dir + "/abs_dir_link").c_str()), SyscallSucceeds());
  ASSERT_THAT(symlink(outside_dir.c_str(), (sub_dir + "/escape_dir_link").c_str()),
              SyscallSucceeds());
  ASSERT_THAT(symlink("/proc/self", (sub_dir + "/proc_dir_link").c_str()), SyscallSucceeds());

  fbl::unique_fd jail_fd(open(jail_dir.c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(jail_fd.get(), SyscallSucceeds());

  // RESOLVE_BENEATH allows confined relative intermediate directory symlinks, but rejects absolute
  // intermediate directory symlinks.
  fbl::unique_fd beneath_ok_fd(
      static_cast<int>(Openat2Call(jail_fd.get(), "sub/rel_dir_link/file",
                                   open_how{.flags = O_RDONLY, .resolve = RESOLVE_BENEATH})));
  ASSERT_THAT(beneath_ok_fd.get(), SyscallSucceeds());
  EXPECT_THAT(Openat2Call(jail_fd.get(), "sub/abs_dir_link/file",
                          open_how{.flags = O_RDONLY, .resolve = RESOLVE_BENEATH}),
              SyscallFailsWithErrno(EXDEV));
  EXPECT_THAT(Openat2Call(jail_fd.get(), "sub/escape_dir_link/file",
                          open_how{.flags = O_RDONLY, .resolve = RESOLVE_BENEATH}),
              SyscallFailsWithErrno(EXDEV));

  // RESOLVE_IN_ROOT anchors intermediate absolute directory symlinks from a subdirectory to
  // jail_fd.
  fbl::unique_fd in_root_fd(
      static_cast<int>(Openat2Call(jail_fd.get(), "sub/abs_dir_link/file",
                                   open_how{.flags = O_RDONLY, .resolve = RESOLVE_IN_ROOT})));
  ASSERT_THAT(in_root_fd.get(), SyscallSucceeds());
  char buf[16] = {};
  ASSERT_THAT(read(in_root_fd.get(), buf, sizeof(buf)), SyscallSucceedsWithValue(6));
  EXPECT_EQ(std::string_view(buf, 6), "inside");

  // RESOLVE_NO_XDEV allows same-mount intermediate directory symlinks and rejects cross-mount ones.
  fbl::unique_fd no_xdev_fd(
      static_cast<int>(Openat2Call(jail_fd.get(), "sub/rel_dir_link/file",
                                   open_how{.flags = O_RDONLY, .resolve = RESOLVE_NO_XDEV})));
  ASSERT_THAT(no_xdev_fd.get(), SyscallSucceeds());
  EXPECT_THAT(Openat2Call(jail_fd.get(), "sub/proc_dir_link/stat",
                          open_how{.flags = O_RDONLY, .resolve = RESOLVE_NO_XDEV}),
              SyscallFailsWithErrno(EXDEV));

  // RESOLVE_NO_SYMLINKS rejects intermediate directory symlinks with ELOOP.
  EXPECT_THAT(Openat2Call(jail_fd.get(), "sub/rel_dir_link/file",
                          open_how{.flags = O_RDONLY, .resolve = RESOLVE_NO_SYMLINKS}),
              SyscallFailsWithErrno(ELOOP));
}

TEST(FsTest, Openat2TrailingMagicLinkEnforcesResolveFlags) {
  test_helper::ScopedTempDir temp_dir;
  const std::string outside_file = temp_dir.path() + "/outside";
  ASSERT_TRUE(files::WriteFile(outside_file, "outside"));

  fbl::unique_fd proc_fd(open("/proc/self", O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(proc_fd.get(), SyscallSucceeds());
  fbl::unique_fd outside_fd(open(outside_file.c_str(), O_RDONLY));
  ASSERT_THAT(outside_fd.get(), SyscallSucceeds());
  const std::string magic_rel = fxl::StringPrintf("fd/%d", outside_fd.get());

  fbl::unique_fd ok_magic_fd(
      static_cast<int>(Openat2Call(proc_fd.get(), magic_rel.c_str(), open_how{.flags = O_RDONLY})));
  ASSERT_THAT(ok_magic_fd.get(), SyscallSucceeds());

  EXPECT_THAT(Openat2Call(proc_fd.get(), magic_rel.c_str(),
                          open_how{.flags = O_RDONLY, .resolve = RESOLVE_NO_MAGICLINKS}),
              SyscallFailsWithErrno(ELOOP));
  EXPECT_THAT(Openat2Call(proc_fd.get(), magic_rel.c_str(),
                          open_how{.flags = O_RDONLY, .resolve = RESOLVE_BENEATH}),
              SyscallFailsWithErrno(EXDEV));
  EXPECT_THAT(Openat2Call(proc_fd.get(), magic_rel.c_str(),
                          open_how{.flags = O_RDONLY, .resolve = RESOLVE_IN_ROOT}),
              SyscallFailsWithErrno(EXDEV));
  EXPECT_THAT(Openat2Call(proc_fd.get(), magic_rel.c_str(),
                          open_how{.flags = O_RDONLY, .resolve = RESOLVE_NO_XDEV}),
              SyscallFailsWithErrno(EXDEV));
  EXPECT_THAT(
      Openat2Call(proc_fd.get(), magic_rel.c_str(), open_how{.flags = O_RDONLY | O_DIRECTORY}),
      SyscallFailsWithErrno(ENOTDIR));
  EXPECT_THAT(Openat2Call(proc_fd.get(), magic_rel.c_str(),
                          open_how{.flags = O_RDWR | O_CREAT | O_EXCL, .mode = 0600}),
              SyscallFailsWithErrno(EEXIST));

  // A magic link targeting a file on the same (procfs) mount succeeds with RESOLVE_NO_XDEV.
  fbl::unique_fd proc_stat_fd(open("/proc/self/stat", O_RDONLY));
  ASSERT_THAT(proc_stat_fd.get(), SyscallSucceeds());
  const std::string same_mount_magic = fxl::StringPrintf("fd/%d", proc_stat_fd.get());
  fbl::unique_fd same_mount_fd(
      static_cast<int>(Openat2Call(proc_fd.get(), same_mount_magic.c_str(),
                                   open_how{.flags = O_RDONLY, .resolve = RESOLVE_NO_XDEV})));
  ASSERT_THAT(same_mount_fd.get(), SyscallSucceeds());
}

TEST(FsTest, Openat2IntermediateMagicLinkEnforcesResolveFlags) {
  test_helper::ScopedTempDir temp_dir;
  const std::string outside_file = temp_dir.path() + "/outside";
  ASSERT_TRUE(files::WriteFile(outside_file, "outside"));

  fbl::unique_fd proc_fd(open("/proc/self", O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(proc_fd.get(), SyscallSucceeds());
  fbl::unique_fd temp_dir_fd(open(temp_dir.path().c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(temp_dir_fd.get(), SyscallSucceeds());
  const std::string intermediate_magic = fxl::StringPrintf("fd/%d/outside", temp_dir_fd.get());

  fbl::unique_fd ok_fd(static_cast<int>(
      Openat2Call(proc_fd.get(), intermediate_magic.c_str(), open_how{.flags = O_RDONLY})));
  ASSERT_THAT(ok_fd.get(), SyscallSucceeds());

  EXPECT_THAT(Openat2Call(proc_fd.get(), intermediate_magic.c_str(),
                          open_how{.flags = O_RDONLY, .resolve = RESOLVE_NO_MAGICLINKS}),
              SyscallFailsWithErrno(ELOOP));
  EXPECT_THAT(Openat2Call(proc_fd.get(), intermediate_magic.c_str(),
                          open_how{.flags = O_RDONLY, .resolve = RESOLVE_BENEATH}),
              SyscallFailsWithErrno(EXDEV));
  EXPECT_THAT(Openat2Call(proc_fd.get(), intermediate_magic.c_str(),
                          open_how{.flags = O_RDONLY, .resolve = RESOLVE_IN_ROOT}),
              SyscallFailsWithErrno(EXDEV));
  EXPECT_THAT(Openat2Call(proc_fd.get(), intermediate_magic.c_str(),
                          open_how{.flags = O_RDONLY, .resolve = RESOLVE_NO_XDEV}),
              SyscallFailsWithErrno(EXDEV));

  // An intermediate magic link targeting a directory on the same (procfs) mount succeeds with
  // RESOLVE_NO_XDEV.
  const std::string same_mount_intermediate = fxl::StringPrintf("fd/%d/stat", proc_fd.get());
  fbl::unique_fd same_mount_fd(
      static_cast<int>(Openat2Call(proc_fd.get(), same_mount_intermediate.c_str(),
                                   open_how{.flags = O_RDONLY, .resolve = RESOLVE_NO_XDEV})));
  ASSERT_THAT(same_mount_fd.get(), SyscallSucceeds());
}

TEST(FsTest, Openat2EmptyPathAndSymlinkTargetFailsWithEnoent) {
  test_helper::ScopedTempDir temp_dir;
  fbl::unique_fd dir_fd(open(temp_dir.path().c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(dir_fd.get(), SyscallSucceeds());

  EXPECT_THAT(symlink("", (temp_dir.path() + "/empty_target").c_str()),
              SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(Openat2Call(dir_fd.get(), "", open_how{.flags = O_RDONLY}),
              SyscallFailsWithErrno(ENOENT));
}

TEST(FsTest, Openat2AbsolutePathIgnoresDirFdAndEnforcesResolveNoXdev) {
  test_helper::ScopedTempDir temp_dir;
  const std::string file_path = temp_dir.path() + "/file";
  ASSERT_TRUE(files::WriteFile(file_path, "data"));

  fbl::unique_fd file_fd(open(file_path.c_str(), O_RDONLY));
  ASSERT_THAT(file_fd.get(), SyscallSucceeds());
  fbl::unique_fd proc_fd(open("/proc/self", O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(proc_fd.get(), SyscallSucceeds());

  // For absolute paths without `RESOLVE_IN_ROOT` or `RESOLVE_BENEATH`, `dir_fd` is ignored (even
  // if it is a non-directory) and `RESOLVE_NO_XDEV` confines resolution to the mount of `/`.
  fbl::unique_fd root_fd(static_cast<int>(
      Openat2Call(file_fd.get(), "/", open_how{.flags = O_RDONLY, .resolve = RESOLVE_NO_XDEV})));
  ASSERT_THAT(root_fd.get(), SyscallSucceeds());
  EXPECT_THAT(Openat2Call(proc_fd.get(), "/proc/self/stat",
                          open_how{.flags = O_RDONLY, .resolve = RESOLVE_NO_XDEV}),
              SyscallFailsWithErrno(EXDEV));
}

TEST(FsTest, Openat2ResolveInRootChecksDirFdForRootPath) {
  test_helper::ScopedTempDir temp_dir;
  const std::string file_path = temp_dir.path() + "/file";
  ASSERT_TRUE(files::WriteFile(file_path, "data"));
  const std::string no_exec_dir = temp_dir.path() + "/no_exec";
  ASSERT_THAT(mkdir(no_exec_dir.c_str(), 0444), SyscallSucceeds());

  fbl::unique_fd dir_fd(open(temp_dir.path().c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(dir_fd.get(), SyscallSucceeds());
  fbl::unique_fd file_fd(open(file_path.c_str(), O_RDONLY));
  ASSERT_THAT(file_fd.get(), SyscallSucceeds());
  fbl::unique_fd no_exec_fd(open(no_exec_dir.c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(no_exec_fd.get(), SyscallSucceeds());

  // Passing `/` or `//` with `RESOLVE_IN_ROOT` on a non-directory `dir_fd` fails with `ENOTDIR`.
  EXPECT_THAT(
      Openat2Call(file_fd.get(), "/", open_how{.flags = O_RDONLY, .resolve = RESOLVE_IN_ROOT}),
      SyscallFailsWithErrno(ENOTDIR));
  EXPECT_THAT(
      Openat2Call(file_fd.get(), "//", open_how{.flags = O_RDONLY, .resolve = RESOLVE_IN_ROOT}),
      SyscallFailsWithErrno(ENOTDIR));

  // Passing `/` or `//` with `RESOLVE_IN_ROOT` on a directory `dir_fd` succeeds.
  fbl::unique_fd root_in_dir_fd(static_cast<int>(Openat2Call(
      dir_fd.get(), "/", open_how{.flags = O_RDONLY | O_DIRECTORY, .resolve = RESOLVE_IN_ROOT})));
  ASSERT_THAT(root_in_dir_fd.get(), SyscallSucceeds());
  fbl::unique_fd double_slash_in_dir_fd(static_cast<int>(Openat2Call(
      dir_fd.get(), "//", open_how{.flags = O_RDONLY | O_DIRECTORY, .resolve = RESOLVE_IN_ROOT})));
  ASSERT_THAT(double_slash_in_dir_fd.get(), SyscallSucceeds());

  // `/` and `//` do not require execute (search) permission on `dir_fd`, whereas `/.` does.
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    test_helper::DropAllCapabilities();

    fbl::unique_fd slash_fd(static_cast<int>(
        Openat2Call(no_exec_fd.get(), "/",
                    open_how{.flags = O_RDONLY | O_DIRECTORY, .resolve = RESOLVE_IN_ROOT})));
    ASSERT_THAT(slash_fd.get(), SyscallSucceeds());
    fbl::unique_fd double_slash_fd(static_cast<int>(
        Openat2Call(no_exec_fd.get(), "//",
                    open_how{.flags = O_RDONLY | O_DIRECTORY, .resolve = RESOLVE_IN_ROOT})));
    ASSERT_THAT(double_slash_fd.get(), SyscallSucceeds());
    EXPECT_THAT(Openat2Call(no_exec_fd.get(), "/.",
                            open_how{.flags = O_RDONLY | O_DIRECTORY, .resolve = RESOLVE_IN_ROOT}),
                SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST(FsTest, Openat2ResolveInRootWithAtFdcwd) {
  test_helper::ScopedTempDir temp_dir;
  ASSERT_TRUE(files::WriteFile(temp_dir.path() + "/inside", "inside"));

  struct stat expected_dir_stat = {};
  ASSERT_THAT(stat(temp_dir.path().c_str(), &expected_dir_stat), SyscallSucceeds());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_THAT(chdir(temp_dir.path().c_str()), SyscallSucceeds());

    fbl::unique_fd cwd_root_fd(static_cast<int>(Openat2Call(
        AT_FDCWD, "/", open_how{.flags = O_RDONLY | O_DIRECTORY, .resolve = RESOLVE_IN_ROOT})));
    ASSERT_THAT(cwd_root_fd.get(), SyscallSucceeds());
    struct stat actual_dir_stat = {};
    ASSERT_THAT(fstat(cwd_root_fd.get(), &actual_dir_stat), SyscallSucceeds());
    EXPECT_EQ(actual_dir_stat.st_dev, expected_dir_stat.st_dev);
    EXPECT_EQ(actual_dir_stat.st_ino, expected_dir_stat.st_ino);

    fbl::unique_fd inside_fd(static_cast<int>(
        Openat2Call(AT_FDCWD, "/inside", open_how{.flags = O_RDONLY, .resolve = RESOLVE_IN_ROOT})));
    ASSERT_THAT(inside_fd.get(), SyscallSucceeds());
    char buf[16] = {};
    ASSERT_THAT(read(inside_fd.get(), buf, sizeof(buf)), SyscallSucceedsWithValue(6));
    EXPECT_EQ(std::string(buf, 6), "inside");
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST(FsTest, Openat2ResolveBeneathAndInRootFailsWithEinval) {
  test_helper::ScopedTempDir temp_dir;
  ASSERT_TRUE(files::WriteFile(temp_dir.path() + "/file", "data"));
  fbl::unique_fd dir_fd(open(temp_dir.path().c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(dir_fd.get(), SyscallSucceeds());

  const open_how how{
      .flags = O_RDONLY,
      .resolve = static_cast<uint64_t>(RESOLVE_BENEATH) | static_cast<uint64_t>(RESOLVE_IN_ROOT)};
  EXPECT_THAT(Openat2Call(dir_fd.get(), "/", how), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(Openat2Call(dir_fd.get(), "file", how), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(Openat2Call(-1, "", how), SyscallFailsWithErrno(EINVAL));
}

TEST(FsTest, Openat2ModeValidationWithTmpfileFlags) {
  test_helper::ScopedTempDir temp_dir;
  ASSERT_FALSE(temp_dir.path().empty());

  {
    fbl::unique_fd fd(static_cast<int>(
        Openat2Call(AT_FDCWD, temp_dir.path().c_str(),
                    open_how{.flags = static_cast<uint64_t>(O_DIRECTORY), .mode = 0600})));
    EXPECT_THAT(fd.get(), SyscallFailsWithErrno(EINVAL));
  }
  {
    fbl::unique_fd fd(static_cast<int>(
        Openat2Call(AT_FDCWD, temp_dir.path().c_str(),
                    open_how{.flags = static_cast<uint64_t>(O_DIRECTORY), .mode = 0})));
    EXPECT_THAT(fd.get(), SyscallSucceeds());
  }
  {
    fbl::unique_fd fd(static_cast<int>(
        Openat2Call(AT_FDCWD, temp_dir.path().c_str(),
                    open_how{.flags = static_cast<uint64_t>(O_TMPFILE | O_RDWR), .mode = 0600})));
    EXPECT_THAT(fd.get(), SyscallSucceeds());
  }
  constexpr uint64_t kBareTmpfileRdwr =
      static_cast<uint64_t>(kRawTmpfileBit) | static_cast<uint64_t>(O_RDWR);
  {
    // Pass an invalid dirfd and empty path to isolate openat2's upfront validation before lookup.
    fbl::unique_fd fd(
        static_cast<int>(Openat2Call(-1, "", open_how{.flags = kBareTmpfileRdwr, .mode = 0600})));
    EXPECT_THAT(fd.get(), SyscallFailsWithErrno(EINVAL));
  }
  {
    fbl::unique_fd fd(static_cast<int>(Openat2Call(
        AT_FDCWD, temp_dir.path().c_str(), open_how{.flags = kBareTmpfileRdwr, .mode = 0})));
    EXPECT_THAT(fd.get(), SyscallFailsWithErrno(EINVAL));
  }
}

TEST(FsTest, OpenatUnterminatedPathAtUnreadableBoundary) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  const size_t readable_size = ((PATH_MAX + page_size - 1) / page_size) * page_size;
  auto pages = test_helper::ScopedMMap::MMap(nullptr, readable_size + page_size,
                                             PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS,
                                             /* fd = */ -1, /* offset = */ 0);
  ASSERT_THAT(pages, SyscallResultIsOk());

  char *base = static_cast<char *>(pages->mapping());
  ASSERT_THAT(mprotect(base + readable_size, page_size, PROT_NONE), SyscallSucceeds());

  char *limit_path = base + readable_size - PATH_MAX;
  std::fill_n(limit_path, PATH_MAX, '/');
  EXPECT_THAT(syscall(SYS_openat, AT_FDCWD, limit_path, O_RDONLY, 0),
              SyscallFailsWithErrno(ENAMETOOLONG));

  char *short_path = base + readable_size - 4;
  EXPECT_THAT(syscall(SYS_openat, AT_FDCWD, short_path, O_RDONLY, 0),
              SyscallFailsWithErrno(EFAULT));
}

// Regression test for https://fxbug.dev/591768365: concurrently overwriting a
// NUL terminator inside an aligned 64-bit word of a path buffer while the
// kernel copies it must not overflow the kernel's path buffer or crash.
TEST(FsTest, FaccessatConcurrentPathNulOverwrite) {
  constexpr size_t kToggleOffsets[] = {3, 7, 23};
  constexpr size_t kIterations = 8192;

  test_helper::ScopedTempDir temp_dir;
  fbl::unique_fd dir_fd(open(temp_dir.path().c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(dir_fd.get(), SyscallSucceeds());

  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  // Map two readable pages (at least 2 * PATH_MAX) filled with `'a'` and no
  // trailing NUL, followed by an unreadable guard page so an unbounded scan
  // past PATH_MAX hits the guard page (producing EFAULT or overflowing) rather
  // than stopping at a sentinel NUL.
  const size_t readable_size = ((PATH_MAX + page_size - 1) / page_size) * page_size * 2;
  auto pages = test_helper::ScopedMMap::MMapAnon(readable_size + page_size);
  ASSERT_THAT(pages, SyscallResultIsOk());
  char *base = pages->as<char>();
  ASSERT_EQ(reinterpret_cast<uintptr_t>(base) % 8, 0u);
  ASSERT_THAT(mprotect(base + readable_size, page_size, PROT_NONE), SyscallSucceeds());

  for (size_t toggle_offset : kToggleOffsets) {
    ASSERT_LT(toggle_offset, static_cast<size_t>(PATH_MAX));
    std::fill_n(base, readable_size, 'a');

    std::atomic<bool> started = false;
    std::atomic<bool> stop = false;
    std::thread writer([&] {
      std::atomic_ref<char> target(base[toggle_offset]);
      started.store(true, std::memory_order_release);
      while (!stop.load(std::memory_order_relaxed)) {
        target.store('\0', std::memory_order_relaxed);
        target.store('a', std::memory_order_relaxed);
      }
    });
    auto stop_and_join = fit::defer([&] {
      stop.store(true, std::memory_order_relaxed);
      if (writer.joinable()) {
        writer.join();
      }
    });

    while (!started.load(std::memory_order_acquire)) {
      std::this_thread::yield();
    }

    for (size_t i = 0; i < kIterations; ++i) {
      ASSERT_THAT(syscall(SYS_faccessat, dir_fd.get(), base, F_OK),
                  SyscallFailsWithErrno(testing::AnyOf(ENOENT, ENAMETOOLONG)))
          << "toggle_offset=" << toggle_offset << ", iteration=" << i;
    }
  }
}

TEST(FsTest, OperationsInRemovedDirFailWithEnoent) {
  test_helper::ScopedTempDir temp_dir;
  const std::string live_path = temp_dir.path() + "/live";
  const std::string dead_path = temp_dir.path() + "/dead";
  ASSERT_THAT(mkdir(live_path.c_str(), 0755), SyscallSucceeds());
  ASSERT_THAT(mkdir(dead_path.c_str(), 0755), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(live_path + "/file", "data"));
  ASSERT_THAT(mkdir((live_path + "/subdir").c_str(), 0755), SyscallSucceeds());

  fbl::unique_fd live_fd(open(live_path.c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(live_fd.get(), SyscallSucceeds());
  fbl::unique_fd dead_fd(open(dead_path.c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(dead_fd.get(), SyscallSucceeds());
  ASSERT_THAT(rmdir(dead_path.c_str()), SyscallSucceeds());

  EXPECT_THAT(openat(dead_fd.get(), "file", O_CREAT | O_RDWR, 0644), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(mkdirat(dead_fd.get(), "sub", 0755), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(mknodat(dead_fd.get(), "fifo", S_IFIFO | 0644, 0), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(symlinkat("target", dead_fd.get(), "sym"), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(linkat(live_fd.get(), "file", dead_fd.get(), "hardlink", 0),
              SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(linkat(live_fd.get(), "subdir", dead_fd.get(), "dirlink", 0),
              SyscallFailsWithErrno(ENOENT));

  EXPECT_THAT(renameat(live_fd.get(), "file", dead_fd.get(), "moved_file"),
              SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(renameat(dead_fd.get(), "a", dead_fd.get(), "a"), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(renameat2(dead_fd.get(), "a", dead_fd.get(), "a", RENAME_NOREPLACE),
              SyscallFailsWithErrno(ENOENT));

  // Dead-directory rejection precedes NAME_MAX validation on that directory, while renaming from a
  // live source directory still validates the source component length first.
  const std::string overlong_name(NAME_MAX + 1, 'a');
  EXPECT_THAT(openat(dead_fd.get(), overlong_name.c_str(), O_CREAT | O_RDWR, 0644),
              SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(renameat(live_fd.get(), "file", dead_fd.get(), overlong_name.c_str()),
              SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(renameat(live_fd.get(), overlong_name.c_str(), dead_fd.get(), "moved"),
              SyscallFailsWithErrno(ENAMETOOLONG));

  // Reserved names and trailing slashes preserve standard error codes.
  EXPECT_THAT(openat(dead_fd.get(), ".", O_CREAT | O_RDWR, 0644), SyscallFailsWithErrno(EISDIR));
  EXPECT_THAT(openat(dead_fd.get(), ".", O_CREAT | O_EXCL | O_RDWR, 0644),
              SyscallFailsWithErrno(EEXIST));
  EXPECT_THAT(openat(dead_fd.get(), "foo/", O_CREAT | O_RDWR, 0644), SyscallFailsWithErrno(EISDIR));
  EXPECT_THAT(mkdirat(dead_fd.get(), ".", 0755), SyscallFailsWithErrno(EEXIST));

  // Creation via /proc/self/fd/<dead_fd> also fails with ENOENT.
  const std::string proc_child = fxl::StringPrintf("/proc/self/fd/%d/file", dead_fd.get());
  EXPECT_THAT(open(proc_child.c_str(), O_CREAT | O_RDWR, 0644), SyscallFailsWithErrno(ENOENT));

  // Relative AF_UNIX socket bind in a removed cwd fails with ENOENT, while `..` still traverses to
  // the live parent.
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_THAT(fchdir(dead_fd.get()), SyscallSucceeds());

    fbl::unique_fd sock_fd(socket(AF_UNIX, SOCK_STREAM, 0));
    ASSERT_THAT(sock_fd.get(), SyscallSucceeds());
    sockaddr_un addr = {.sun_family = AF_UNIX, .sun_path = "sock"};
    EXPECT_THAT(bind(sock_fd.get(), reinterpret_cast<const sockaddr *>(&addr), sizeof(addr)),
                SyscallFailsWithErrno(ENOENT));

    fbl::unique_fd sibling_fd(open("../sibling", O_CREAT | O_RDWR, 0644));
    ASSERT_THAT(sibling_fd.get(), SyscallSucceeds());
    EXPECT_THAT(unlink("../sibling"), SyscallSucceeds());
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST(FsTest, OperationsInRenameOverwrittenDirFailWithEnoent) {
  test_helper::ScopedTempDir temp_dir;
  const std::string src_dir = temp_dir.path() + "/src_dir";
  const std::string dst_dir = temp_dir.path() + "/dst_dir";
  ASSERT_THAT(mkdir(src_dir.c_str(), 0755), SyscallSucceeds());
  ASSERT_THAT(mkdir(dst_dir.c_str(), 0755), SyscallSucceeds());

  fbl::unique_fd dst_fd(open(dst_dir.c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(dst_fd.get(), SyscallSucceeds());

  ASSERT_THAT(rename(src_dir.c_str(), dst_dir.c_str()), SyscallSucceeds());

  EXPECT_THAT(openat(dst_fd.get(), "file", O_CREAT | O_RDWR, 0644), SyscallFailsWithErrno(ENOENT));
}

TEST(FsTest, DeadDirErrorPrecedenceWithPermissions) {
  test_helper::ScopedTempDir temp_dir;
  const std::string live_path = temp_dir.path() + "/live";
  const std::string ro_live_path = temp_dir.path() + "/ro_live";
  const std::string ro_dead_path = temp_dir.path() + "/ro_dead";
  const std::string no_exec_dead_path = temp_dir.path() + "/no_exec_dead";
  ASSERT_THAT(mkdir(live_path.c_str(), 0755), SyscallSucceeds());
  ASSERT_THAT(mkdir(ro_live_path.c_str(), 0755), SyscallSucceeds());
  ASSERT_THAT(mkdir(ro_dead_path.c_str(), 0755), SyscallSucceeds());
  ASSERT_THAT(mkdir(no_exec_dead_path.c_str(), 0755), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(live_path + "/file", "data"));
  ASSERT_TRUE(files::WriteFile(ro_live_path + "/existing", "data"));

  fbl::unique_fd live_fd(open(live_path.c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(live_fd.get(), SyscallSucceeds());
  fbl::unique_fd ro_live_fd(open(ro_live_path.c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(ro_live_fd.get(), SyscallSucceeds());
  fbl::unique_fd ro_dead_fd(open(ro_dead_path.c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(ro_dead_fd.get(), SyscallSucceeds());
  fbl::unique_fd no_exec_dead_fd(open(no_exec_dead_path.c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(no_exec_dead_fd.get(), SyscallSucceeds());

  ASSERT_THAT(fchmod(ro_live_fd.get(), 0555), SyscallSucceeds());
  auto restore_ro_live = fit::defer([&] { fchmod(ro_live_fd.get(), 0755); });
  ASSERT_THAT(fchmod(ro_dead_fd.get(), 0555), SyscallSucceeds());
  ASSERT_THAT(fchmod(no_exec_dead_fd.get(), 0000), SyscallSucceeds());
  ASSERT_THAT(rmdir(ro_dead_path.c_str()), SyscallSucceeds());
  ASSERT_THAT(rmdir(no_exec_dead_path.c_str()), SyscallSucceeds());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    test_helper::DropAllCapabilities();

    // A searchable (0555) dead directory reports ENOENT rather than EACCES.
    EXPECT_THAT(openat(ro_dead_fd.get(), "file", O_CREAT | O_RDWR, 0644),
                SyscallFailsWithErrno(ENOENT));
    EXPECT_THAT(renameat(live_fd.get(), "file", ro_dead_fd.get(), "moved"),
                SyscallFailsWithErrno(ENOENT));
    EXPECT_THAT(renameat(ro_dead_fd.get(), "a", live_fd.get(), "b"), SyscallFailsWithErrno(ENOENT));

    // A non-searchable (0000) dead directory fails search access with EACCES before dead checks
    // (including when the source name does not exist). Address entries via `/proc/self/fd` so
    // lookup reaches `DirEntry` search checks rather than stopping in `resolve_dir_fd`.
    const std::string no_exec_prefix =
        fxl::StringPrintf("/proc/self/fd/%d/", no_exec_dead_fd.get());
    EXPECT_THAT(open((no_exec_prefix + "file").c_str(), O_CREAT | O_RDWR, 0644),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(renameat(live_fd.get(), "missing", AT_FDCWD, (no_exec_prefix + "moved").c_str()),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(renameat(AT_FDCWD, (no_exec_prefix + "a").c_str(), live_fd.get(), "b"),
                SyscallFailsWithErrno(EACCES));

    // A searchable read-only (0555) live directory allows same-name no-op rename of an existing
    // entry, fails with ENOENT when missing, and fails with EACCES for a distinct target.
    EXPECT_THAT(renameat(ro_live_fd.get(), "existing", ro_live_fd.get(), "existing"),
                SyscallSucceeds());
    EXPECT_THAT(
        renameat2(ro_live_fd.get(), "existing", ro_live_fd.get(), "existing", RENAME_NOREPLACE),
        SyscallFailsWithErrno(EEXIST));
    EXPECT_THAT(renameat(ro_live_fd.get(), "missing", ro_live_fd.get(), "missing"),
                SyscallFailsWithErrno(ENOENT));
    EXPECT_THAT(renameat(ro_live_fd.get(), "existing", ro_live_fd.get(), "renamed"),
                SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST(FsTest, MountOntoRemovedDirFailsWithEnoent) {
  if (!test_helper::IsStarnix() && !test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "need CAP_SYS_ADMIN to mount tmpfs";
  }

  test_helper::ScopedTempDir temp_dir;
  const std::string private_root = temp_dir.path() + "/private";
  auto private_mount =
      test_helper::ScopedMount::CreateDirAndMount("none", private_root, "tmpfs", 0, "");
  ASSERT_THAT(private_mount, SyscallResultIsOk());
  ASSERT_THAT(mount(nullptr, private_root.c_str(), nullptr, MS_PRIVATE, nullptr),
              SyscallSucceeds());

  const std::string src_path = private_root + "/src";
  const std::string dead_path = private_root + "/dead";
  const std::string overwritten_path = private_root + "/overwritten";
  const std::string replacer_path = private_root + "/replacer";
  const std::string dead_file_path = private_root + "/dead_file";
  auto src_mount = test_helper::ScopedMount::CreateDirAndMount("none", src_path, "tmpfs", 0, "");
  ASSERT_THAT(src_mount, SyscallResultIsOk());
  ASSERT_THAT(mkdir(dead_path.c_str(), 0755), SyscallSucceeds());
  ASSERT_THAT(mkdir(overwritten_path.c_str(), 0755), SyscallSucceeds());
  ASSERT_THAT(mkdir(replacer_path.c_str(), 0755), SyscallSucceeds());
  const std::string marker_path = src_path + "/marker";
  ASSERT_TRUE(files::WriteFile(marker_path, "present"));

  fbl::unique_fd src_fd(open(src_path.c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(src_fd.get(), SyscallSucceeds());
  fbl::unique_fd dead_fd(open(dead_path.c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(dead_fd.get(), SyscallSucceeds());
  fbl::unique_fd overwritten_fd(open(overwritten_path.c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(overwritten_fd.get(), SyscallSucceeds());
  fbl::unique_fd dead_file_fd(open(dead_file_path.c_str(), O_CREAT | O_RDWR, 0644));
  ASSERT_THAT(dead_file_fd.get(), SyscallSucceeds());

  ASSERT_THAT(rmdir(dead_path.c_str()), SyscallSucceeds());
  ASSERT_THAT(rename(replacer_path.c_str(), overwritten_path.c_str()), SyscallSucceeds());
  ASSERT_THAT(unlink(dead_file_path.c_str()), SyscallSucceeds());

  // Cross-mount hard linking into a removed directory returns ENOENT rather than EXDEV.
  EXPECT_THAT(linkat(src_fd.get(), "marker", dead_fd.get(), "xdev_hl", 0),
              SyscallFailsWithErrno(ENOENT));

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    for (int dir_fd : {dead_fd.get(), overwritten_fd.get()}) {
      ASSERT_THAT(fchdir(dir_fd), SyscallSucceeds());
      EXPECT_THAT(mount("none", ".", "tmpfs", 0, nullptr), SyscallFailsWithErrno(ENOENT));
      EXPECT_THAT(mount(marker_path.c_str(), ".", nullptr, MS_BIND, nullptr),
                  SyscallFailsWithErrno(ENOENT));
      EXPECT_THAT(mount(src_path.c_str(), ".", nullptr, MS_MOVE, nullptr),
                  SyscallFailsWithErrno(ENOENT));
    }
    const std::string dead_file_fd_path = "/proc/self/fd/" + std::to_string(dead_file_fd.get());
    EXPECT_THAT(mount(marker_path.c_str(), dead_file_fd_path.c_str(), nullptr, MS_BIND, nullptr),
                SyscallFailsWithErrno(ENOENT));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  // Failed MS_MOVE onto a removed directory must leave the source mount attached.
  EXPECT_THAT(access(marker_path.c_str(), F_OK), SyscallSucceeds());
}

}  // namespace
