// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <dirent.h>
#include <fcntl.h>
#include <grp.h>
#include <lib/fit/defer.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/file.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/personality.h>
#include <sys/ptrace.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <sys/xattr.h>
#include <unistd.h>

#include <cstddef>
#include <cstdint>
#include <cstring>
#include <filesystem>
#include <fstream>
#include <functional>
#include <initializer_list>
#include <optional>
#include <string_view>
#include <tuple>
#include <utility>

#include <gmock/gmock.h>
#include <gtest/gtest.h>
#include <linux/capability.h>

#include "src/lib/files/file.h"
#include "src/lib/fxl/strings/string_printf.h"
#include "src/starnix/tests/syscalls/cpp/capabilities_helper.h"
#include "src/starnix/tests/syscalls/cpp/posix_acl_helper.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

using testing::AllOf;
using testing::Contains;
using testing::ElementsAre;
using testing::IsEmpty;
using testing::Not;

namespace {

struct DirEntry {
  std::string name;
  uint8_t type;
  ino_t inode_num;
  off_t offset;

  static DirEntry Dir(const std::string& name) {
    return DirEntry{
        .name = name,
        .type = DT_DIR,
    };
  }

  static DirEntry CharDev(const std::string& name) {
    return DirEntry{
        .name = name,
        .type = DT_CHR,
    };
  }

  static DirEntry File(const std::string& name) {
    return DirEntry{
        .name = name,
        .type = DT_REG,
    };
  }

  bool operator<(const DirEntry& rhs) const { return name < rhs.name; }
  bool operator==(const DirEntry& rhs) const { return name == rhs.name && type == rhs.type; }
};

std::ostream& operator<<(std::ostream& stream, DirEntry const& value) {
  return stream << "DirEntry(\"" << value.name << "\", type=" << static_cast<int>(value.type)
                << ")";
}

std::vector<DirEntry> ReadDir(const std::string& path) {
  std::vector<DirEntry> result;

  DIR* dir = opendir(path.c_str());
  if (!dir) {
    ADD_FAILURE() << "opendir() failed for " << path << " errno=" << errno;
    return result;
  }
  struct dirent* de;
  errno = 0;

  bool found_dot = false;
  bool found_dot_dot = false;

  while ((de = readdir(dir)) != nullptr) {
    if (std::string(de->d_name) == ".") {
      EXPECT_FALSE(found_dot);
      EXPECT_EQ(de->d_type, DT_DIR);
      found_dot = true;
    } else if (std::string(de->d_name) == "..") {
      EXPECT_FALSE(found_dot_dot);
      EXPECT_EQ(de->d_type, DT_DIR);
      found_dot_dot = true;
    } else {
      result.push_back(DirEntry{
          .name = de->d_name,
          .type = de->d_type,
          .inode_num = de->d_ino,
          .offset = de->d_off,
      });
    }
  }
  closedir(dir);

  if (errno != 0) {
    ADD_FAILURE() << "readdir() failed with errno=" << errno;
    return result;
  }

  EXPECT_TRUE(found_dot);
  EXPECT_TRUE(found_dot_dot);

  std::sort(result.begin(), result.end());

  return result;
}

std::string ReadFileContent(const std::string& path) {
  std::string content;
  EXPECT_TRUE(files::ReadFileToString(path.c_str(), &content));
  return content;
}

bool IsWhiteout(const std::string& path) {
  struct stat s;
  return stat(path.c_str(), &s) == 0 && (s.st_mode & S_IFMT) == S_IFCHR && s.st_rdev == 0;
}

std::string Readlink(const std::string& path) {
  std::string result;
  result.resize(256);
  ssize_t r = readlink(path.c_str(), result.data(), static_cast<int>(result.size()));
  if (r < 0) {
    ADD_FAILURE() << "readlink(" << path << ") failed with errno=" << errno;
    return "";
  }
  result.resize(r);
  return result;
}

class OverlayFsTest : public ::testing::Test {
 protected:
  void SetUp() override {
    // TODO(https://fxbug.dev/317285180) don't skip on baseline
    if (!test_helper::HasSysAdmin()) {
      GTEST_SKIP() << "Not running with sysadmin capabilities, skipping suite.";
    }

    ASSERT_FALSE(temp_dir_.path().empty());

    overlay_ = temp_dir_.path() + "/overlay";
    ASSERT_THAT(mkdir(overlay_.c_str(), 0700), SyscallSucceeds());

    lower_ = temp_dir_.path() + "/lower";
    ASSERT_THAT(mkdir(lower_.c_str(), 0700), SyscallSucceeds());

    upper_base_ = temp_dir_.path() + "/upper_base";
    ASSERT_THAT(mkdir(upper_base_.c_str(), 0700), SyscallSucceeds());

    ASSERT_NO_FATAL_FAILURE(InitUpperDirs());
  }

  void TearDown() override {
    if (!::testing::Test::IsSkipped()) {
      ASSERT_THAT(umount(overlay_.c_str()), SyscallSucceeds());
    }
  }

  void InitUpperDirs() {
    upper_ = upper_base_ + "/upper";
    ASSERT_THAT(mkdir(upper_.c_str(), 0700), SyscallSucceeds());

    work_ = upper_base_ + "/work";
    ASSERT_THAT(mkdir(work_.c_str(), 0700), SyscallSucceeds());
  }

  void Mount(unsigned long mount_flags = 0) {
    std::string options = fxl::StringPrintf("lowerdir=%s,upperdir=%s,workdir=%s", lower_.c_str(),
                                            upper_.c_str(), work_.c_str());
    ASSERT_THAT(mount(nullptr, overlay_.c_str(), "overlay", mount_flags, options.c_str()),
                SyscallSucceeds());
  }

  std::string ReadOverlayFileContent(const std::string& file) {
    return ReadFileContent(overlay_ + file);
  }

  template <typename Fn>
  void ExpectXattrCtimeUpdate(const std::string& overlay_path, const std::string& upper_path,
                              std::string_view label, bool expect_advance, Fn&& op,
                              bool follow_links = true) {
    SCOPED_TRACE(label);
    auto do_stat = [&](const char* path, struct stat* st) {
      return follow_links ? stat(path, st) : lstat(path, st);
    };
    struct stat before{};
    ASSERT_THAT(do_stat(overlay_path.c_str(), &before), SyscallSucceeds());
    ASSERT_TRUE(test_helper::WaitForCtimeTick(before.st_ctim));
    ASSERT_NO_FATAL_FAILURE(op());
    struct stat after1{};
    struct stat after2{};
    struct stat upper_after{};
    ASSERT_THAT(do_stat(overlay_path.c_str(), &after1), SyscallSucceeds());
    ASSERT_THAT(do_stat(overlay_path.c_str(), &after2), SyscallSucceeds());
    ASSERT_THAT(do_stat(upper_path.c_str(), &upper_after), SyscallSucceeds());
    if (expect_advance) {
      EXPECT_GT(std::tie(after1.st_ctim.tv_sec, after1.st_ctim.tv_nsec),
                std::tie(before.st_ctim.tv_sec, before.st_ctim.tv_nsec));
    } else {
      EXPECT_EQ(std::tie(after1.st_ctim.tv_sec, after1.st_ctim.tv_nsec),
                std::tie(before.st_ctim.tv_sec, before.st_ctim.tv_nsec));
    }
    EXPECT_EQ(std::tie(after2.st_ctim.tv_sec, after2.st_ctim.tv_nsec),
              std::tie(after1.st_ctim.tv_sec, after1.st_ctim.tv_nsec));
    EXPECT_EQ(std::tie(upper_after.st_ctim.tv_sec, upper_after.st_ctim.tv_nsec),
              std::tie(after1.st_ctim.tv_sec, after1.st_ctim.tv_nsec));
    EXPECT_EQ(std::tie(after1.st_mtim.tv_sec, after1.st_mtim.tv_nsec),
              std::tie(before.st_mtim.tv_sec, before.st_mtim.tv_nsec));
    EXPECT_EQ(std::tie(upper_after.st_mtim.tv_sec, upper_after.st_mtim.tv_nsec),
              std::tie(before.st_mtim.tv_sec, before.st_mtim.tv_nsec));
  }

  test_helper::ScopedTempDir temp_dir_;
  std::string lower_;
  std::string upper_;
  std::string upper_base_;
  std::string work_;
  std::string overlay_;
};

TEST_F(OverlayFsTest, ListRoot) {
  ASSERT_TRUE(files::WriteFile(lower_ + "/a", "lower/a"));
  ASSERT_TRUE(files::WriteFile(lower_ + "/c", "lower/c"));
  ASSERT_TRUE(files::WriteFile(upper_ + "/b", "upper/b"));
  ASSERT_TRUE(files::WriteFile(upper_ + "/c", "upper/c"));

  ASSERT_NO_FATAL_FAILURE(Mount());

  std::vector<DirEntry> list = ReadDir(overlay_);
  EXPECT_THAT(list, ElementsAre(DirEntry::File("a"), DirEntry::File("b"), DirEntry::File("c")));

  std::vector<DirEntry> lower_list = ReadDir(lower_);
  std::vector<DirEntry> upper_list = ReadDir(upper_);

  // Inode number copied from the source file systems.
  EXPECT_EQ(list[0].inode_num, lower_list[0].inode_num);
  EXPECT_EQ(list[1].inode_num, upper_list[0].inode_num);
  EXPECT_EQ(list[2].inode_num, upper_list[1].inode_num);
}

TEST_F(OverlayFsTest, RootAttributes) {
  // Use distinct modes for lower and upper roots.
  ASSERT_THAT(chmod(lower_.c_str(), 0755), SyscallSucceeds());
  ASSERT_THAT(chmod(upper_.c_str(), 0711), SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(Mount());

  struct stat lower_stat, upper_stat, overlay_stat;
  ASSERT_THAT(stat(lower_.c_str(), &lower_stat), SyscallSucceeds());
  ASSERT_THAT(stat(upper_.c_str(), &upper_stat), SyscallSucceeds());
  ASSERT_THAT(stat(overlay_.c_str(), &overlay_stat), SyscallSucceeds());
  ASSERT_NE(upper_stat.st_mode, lower_stat.st_mode);

  // Overlay root should have the same mode as the upper root.
  EXPECT_EQ(overlay_stat.st_mode, upper_stat.st_mode);
}

TEST_F(OverlayFsTest, ListSubdir) {
  ASSERT_THAT(mkdir((lower_ + "/sub").c_str(), 0700), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(lower_ + "/sub/a", "a"));

  ASSERT_THAT(mkdir((upper_ + "/sub").c_str(), 0700), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(upper_ + "/sub/b", "b"));

  ASSERT_NO_FATAL_FAILURE(Mount());

  EXPECT_EQ(ReadDir(overlay_ + "/sub"), (std::vector{DirEntry::File("a"), DirEntry::File("b")}));
}

TEST_F(OverlayFsTest, DirAndFile) {
  ASSERT_TRUE(files::WriteFile(lower_ + "/sub", "a"));

  ASSERT_THAT(mkdir((upper_ + "/sub").c_str(), 0700), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(upper_ + "/sub/b", "b"));

  ASSERT_NO_FATAL_FAILURE(Mount());

  EXPECT_EQ(ReadDir(overlay_), (std::vector{DirEntry::Dir("sub")}));
  EXPECT_EQ(ReadDir(overlay_ + "/sub"), (std::vector{DirEntry::File("b")}));

  EXPECT_EQ(ReadOverlayFileContent("/sub/b"), "b");
}

TEST_F(OverlayFsTest, ReadFileLower) {
  ASSERT_TRUE(files::WriteFile(lower_ + "/a", "1"));

  ASSERT_NO_FATAL_FAILURE(Mount());

  EXPECT_EQ(ReadOverlayFileContent("/a"), "1");
}

TEST_F(OverlayFsTest, ReadFileUpper) {
  ASSERT_TRUE(files::WriteFile(upper_ + "/a", "2"));

  ASSERT_NO_FATAL_FAILURE(Mount());

  EXPECT_EQ(ReadOverlayFileContent("/a"), "2");
}

TEST_F(OverlayFsTest, ReadFileBoth) {
  ASSERT_TRUE(files::WriteFile(lower_ + "/a", "1"));
  ASSERT_TRUE(files::WriteFile(upper_ + "/a", "2"));

  ASSERT_NO_FATAL_FAILURE(Mount());

  EXPECT_EQ(ReadOverlayFileContent("/a"), "2");
}

TEST_F(OverlayFsTest, UnmountBase) {
  ASSERT_THAT(mount(nullptr, lower_.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  ASSERT_THAT(mount(nullptr, upper_base_.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(InitUpperDirs());

  ASSERT_TRUE(files::WriteFile(lower_ + "/a", "1"));
  ASSERT_TRUE(files::WriteFile(upper_ + "/b", "2"));

  ASSERT_NO_FATAL_FAILURE(Mount());

  // We should be able to unmount base file systems. Overlay should still be accessible.
  ASSERT_THAT(umount(lower_.c_str()), SyscallSucceeds());
  ASSERT_THAT(umount(upper_base_.c_str()), SyscallSucceeds());

  EXPECT_EQ(ReadOverlayFileContent("/a"), "1");
  EXPECT_EQ(ReadOverlayFileContent("/b"), "2");
}

TEST_F(OverlayFsTest, MountSubdir) {
  ASSERT_THAT(mkdir((lower_ + "/sub").c_str(), 0700), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(lower_ + "/sub/a", "1"));

  ASSERT_THAT(mkdir((upper_ + "/sub").c_str(), 0700), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(upper_ + "/sub/b", "2"));

  // Mount new FS over the subdirs. That shouldn't affect the files visible to overlayfs.
  ASSERT_THAT(mount(nullptr, (lower_ + "/sub").c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  ASSERT_THAT(mount(nullptr, (upper_ + "/sub").c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(upper_ + "/sub/c", "3"));

  ASSERT_NO_FATAL_FAILURE(Mount());

  EXPECT_EQ(ReadOverlayFileContent("/sub/a"), "1");
  EXPECT_EQ(ReadOverlayFileContent("/sub/b"), "2");

  EXPECT_EQ(ReadDir(overlay_ + "/sub"), (std::vector{DirEntry::File("a"), DirEntry::File("b")}));
}

TEST_F(OverlayFsTest, RemovedFiles) {
  // Char device with `type=0` is a removed file marker. It should not be listed in the
  // overlay FS.
  ASSERT_THAT(mknod((lower_ + "/a").c_str(), S_IFCHR, 0), SyscallSucceeds());
  ASSERT_THAT(mknod((lower_ + "/b").c_str(), S_IFCHR, 1), SyscallSucceeds());
  ASSERT_THAT(mknod((upper_ + "/c").c_str(), S_IFCHR, 0), SyscallSucceeds());
  ASSERT_THAT(mknod((upper_ + "/d").c_str(), S_IFCHR, 1), SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(Mount());

  EXPECT_EQ(ReadDir(overlay_), (std::vector{DirEntry::CharDev("b"), DirEntry::CharDev("d")}));
}

TEST_F(OverlayFsTest, MknodZeroDevice) {
  ASSERT_NO_FATAL_FAILURE(Mount());

  // OverlayFS reserves character devices with device ID 0 for whiteouts.
  // Attempts to create one via mknod should fail with EPERM, even if the caller has CAP_MKNOD.
  ASSERT_TRUE(test_helper::HasCapability(CAP_MKNOD));

  EXPECT_THAT(mknod((overlay_ + "/zero_chr_dev").c_str(), S_IFCHR | 0600, 0),
              SyscallFailsWithErrno(EPERM));
  EXPECT_THAT(mknod((overlay_ + "/zero_blk_dev").c_str(), S_IFBLK | 0600, 0), SyscallSucceeds());
}

TEST_F(OverlayFsTest, UnlinkLower) {
  ASSERT_THAT(mkdir((lower_ + "/s").c_str(), 0700), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(lower_ + "/s/a", "a"));

  ASSERT_NO_FATAL_FAILURE(Mount());

  // Remove the file.
  ASSERT_THAT(unlink((overlay_ + "/s/a").c_str()), SyscallSucceeds());
  EXPECT_THAT(ReadDir(overlay_ + "/s"), IsEmpty());
  EXPECT_THAT(open((overlay_ + "/s/a").c_str(), O_RDONLY), SyscallFailsWithErrno(ENOENT));

  // Whiteout should be created in the upper dir.
  EXPECT_TRUE(IsWhiteout(upper_ + "/s/a"));

  // Remove the directory.
  ASSERT_THAT(rmdir((overlay_ + "/s").c_str()), SyscallSucceeds());
  EXPECT_THAT(ReadDir(overlay_), IsEmpty());
  EXPECT_THAT(open((overlay_ + "/s").c_str(), O_RDONLY), SyscallFailsWithErrno(ENOENT));

  // Whiteout should be created in the upper dir.
  EXPECT_TRUE(IsWhiteout(upper_ + "/s"));

  // Lower file should not be touched.
  EXPECT_EQ(ReadFileContent(lower_ + "/s/a"), "a");
}

TEST_F(OverlayFsTest, UnlinkNonEmptyDir) {
  ASSERT_THAT(mkdir((upper_ + "/d").c_str(), 0700), SyscallSucceeds());
  ASSERT_THAT(mkdir((lower_ + "/d").c_str(), 0700), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(lower_ + "/d/a", "a"));

  ASSERT_NO_FATAL_FAILURE(Mount());

  // Try removing non-empty dir. This is expected to fail.
  ASSERT_THAT(rmdir((overlay_ + "/d").c_str()), SyscallFailsWithErrno(ENOTEMPTY));

  // Directory should still exist.
  EXPECT_EQ(ReadDir(overlay_), (std::vector{DirEntry::Dir("d")}));
  EXPECT_EQ(ReadDir(overlay_ + "/d"), (std::vector{DirEntry::File("a")}));

  // No changes to the lower and upper FS.
  EXPECT_THAT(ReadDir(upper_ + "/d"), IsEmpty());
  EXPECT_EQ(ReadDir(lower_ + "/d"), (std::vector{DirEntry::File("a")}));
}

TEST_F(OverlayFsTest, UnlinkUpper) {
  ASSERT_THAT(mkdir((upper_ + "/s").c_str(), 0700), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(upper_ + "/s/a", "a"));

  ASSERT_NO_FATAL_FAILURE(Mount());

  ASSERT_THAT(unlink((overlay_ + "/s/a").c_str()), SyscallSucceeds());

  EXPECT_THAT(ReadDir(overlay_ + "/s"), IsEmpty());
  EXPECT_THAT(open((overlay_ + "/s/a").c_str(), O_RDONLY), SyscallFailsWithErrno(ENOENT));

  EXPECT_THAT(ReadDir(lower_), IsEmpty());
  EXPECT_THAT(ReadDir(upper_ + "/s"), IsEmpty());

  // Remove the directory.
  ASSERT_THAT(rmdir((overlay_ + "/s").c_str()), SyscallSucceeds());
  EXPECT_THAT(open((overlay_ + "/s").c_str(), O_RDONLY), SyscallFailsWithErrno(ENOENT));

  EXPECT_THAT(ReadDir(overlay_), IsEmpty());
  EXPECT_THAT(ReadDir(lower_), IsEmpty());
  EXPECT_THAT(ReadDir(upper_), IsEmpty());
}

TEST_F(OverlayFsTest, UnlinkBoth) {
  ASSERT_THAT(mkdir((lower_ + "/s").c_str(), 0700), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(lower_ + "/s/a", "a"));
  ASSERT_THAT(mkdir((upper_ + "/s").c_str(), 0700), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(upper_ + "/s/a", "a"));

  ASSERT_NO_FATAL_FAILURE(Mount());

  // Remove the file.
  ASSERT_THAT(unlink((overlay_ + "/s/a").c_str()), SyscallSucceeds());
  EXPECT_THAT(ReadDir(overlay_ + "/s"), IsEmpty());
  EXPECT_THAT(open((overlay_ + "/s/a").c_str(), O_RDONLY), SyscallFailsWithErrno(ENOENT));

  // Whiteout should be created in the upper dir.
  EXPECT_TRUE(IsWhiteout(upper_ + "/s/a"));

  // Remove the directory.
  ASSERT_THAT(rmdir((overlay_ + "/s").c_str()), SyscallSucceeds());
  EXPECT_THAT(ReadDir(overlay_), IsEmpty());
  EXPECT_THAT(open((overlay_ + "/s").c_str(), O_RDONLY), SyscallFailsWithErrno(ENOENT));

  // Whiteout should be created in the upper dir.
  EXPECT_TRUE(IsWhiteout(upper_ + "/s"));

  // Lower file should not be touched.
  EXPECT_EQ(ReadFileContent(lower_ + "/s/a"), "a");
}

TEST_F(OverlayFsTest, RecreateDir) {
  ASSERT_THAT(mkdir((lower_ + "/s").c_str(), 0700), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(lower_ + "/s/a", "a"));

  ASSERT_NO_FATAL_FAILURE(Mount());

  // Remove the file.
  ASSERT_THAT(unlink((overlay_ + "/s/a").c_str()), SyscallSucceeds());
  EXPECT_THAT(ReadDir(overlay_ + "/s"), IsEmpty());

  // Whiteout should be created in the upper dir.
  EXPECT_TRUE(IsWhiteout(upper_ + "/s/a"));

  // Remove the directory.
  ASSERT_THAT(rmdir((overlay_ + "/s").c_str()), SyscallSucceeds());
  EXPECT_THAT(ReadDir(overlay_), IsEmpty());

  // Whiteout should be created in the upper dir.
  EXPECT_TRUE(IsWhiteout(upper_ + "/s"));

  // Create the dir again.
  ASSERT_THAT(mkdir((overlay_ + "/s").c_str(), 0700), SyscallSucceeds());

  // The new dir should be empty.
  EXPECT_THAT(ReadDir(overlay_ + "/s"), IsEmpty());
  EXPECT_THAT(open((overlay_ + "/s/a").c_str(), O_RDONLY), SyscallFailsWithErrno(ENOENT));

  // Lower file should not be touched.
  EXPECT_EQ(ReadFileContent(lower_ + "/s/a"), "a");
}

TEST_F(OverlayFsTest, RecreateFile) {
  ASSERT_THAT(mkdir((lower_ + "/s").c_str(), 0700), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(lower_ + "/s/a", "a"));

  ASSERT_NO_FATAL_FAILURE(Mount());

  // Remove the file.
  ASSERT_THAT(unlink((overlay_ + "/s/a").c_str()), SyscallSucceeds());
  EXPECT_THAT(ReadDir(overlay_ + "/s"), IsEmpty());
  EXPECT_THAT(open((overlay_ + "/s/a").c_str(), O_RDONLY), SyscallFailsWithErrno(ENOENT));

  // Try creating the file again
  ASSERT_TRUE(files::WriteFile(overlay_ + "/s/a", "b"));
  EXPECT_EQ(ReadFileContent(overlay_ + "/s/a"), "b");

  // It should be written to the upper dir.
  EXPECT_EQ(ReadFileContent(upper_ + "/s/a"), "b");

  // Lower file should not be touched.
  EXPECT_EQ(ReadFileContent(lower_ + "/s/a"), "a");
}

TEST_F(OverlayFsTest, CreateDir) {
  ASSERT_THAT(mkdir((lower_ + "/d1").c_str(), 0700), SyscallSucceeds());
  ASSERT_THAT(mkdir((lower_ + "/d2").c_str(), 0700), SyscallSucceeds());

  ASSERT_THAT(mkdir((upper_ + "/d1").c_str(), 0700), SyscallSucceeds());
  ASSERT_THAT(mkdir((upper_ + "/d3").c_str(), 0700), SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(Mount());

  // Make new dirs.
  ASSERT_THAT(mkdir((overlay_ + "/d1/1").c_str(), 0700), SyscallSucceeds());
  ASSERT_THAT(mkdir((overlay_ + "/d2/2").c_str(), 0700), SyscallSucceeds());
  ASSERT_THAT(mkdir((overlay_ + "/d3/3").c_str(), 0700), SyscallSucceeds());

  // Verify that the dirs were created.
  EXPECT_EQ(ReadDir(overlay_ + "/d1"), (std::vector{DirEntry::Dir("1")}));
  EXPECT_EQ(ReadDir(overlay_ + "/d2"), (std::vector{DirEntry::Dir("2")}));
  EXPECT_EQ(ReadDir(overlay_ + "/d3"), (std::vector{DirEntry::Dir("3")}));

  // New dirs are empty.
  EXPECT_THAT(ReadDir(overlay_ + "/d1/1"), IsEmpty());
  EXPECT_THAT(ReadDir(overlay_ + "/d2/2"), IsEmpty());
  EXPECT_THAT(ReadDir(overlay_ + "/d3/3"), IsEmpty());

  // Lower FS should not change.
  EXPECT_EQ(ReadDir(lower_), (std::vector{DirEntry::Dir("d1"), DirEntry::Dir("d2")}));
  EXPECT_THAT(ReadDir(lower_ + "/d1"), IsEmpty());
  EXPECT_THAT(ReadDir(lower_ + "/d2"), IsEmpty());

  // New parent dir created in the upper FS.
  EXPECT_EQ(ReadDir(upper_),
            (std::vector{DirEntry::Dir("d1"), DirEntry::Dir("d2"), DirEntry::Dir("d3")}));
}

TEST_F(OverlayFsTest, CreateFile) {
  ASSERT_THAT(mkdir((lower_ + "/d").c_str(), 0700), SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(Mount());

  ASSERT_TRUE(files::WriteFile(overlay_ + "/d/a", "foo"));
  EXPECT_EQ(ReadFileContent(overlay_ + "/d/a"), "foo");

  // New file should be created in the upper dir.
  EXPECT_EQ(ReadDir(upper_), (std::vector{DirEntry::Dir("d")}));
  EXPECT_EQ(ReadFileContent(upper_ + "/d/a"), "foo");

  // Lower FS should not change.
  EXPECT_THAT(ReadDir(lower_ + "/d"), IsEmpty());
}

TEST_F(OverlayFsTest, CreateSymlink) {
  ASSERT_THAT(mkdir((lower_ + "/d").c_str(), 0700), SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(Mount());

  ASSERT_THAT(symlink("symlink_target", (overlay_ + "/d/a").c_str()), SyscallSucceeds());
  EXPECT_EQ(Readlink(overlay_ + "/d/a"), "symlink_target");

  // New file should be created in the upper dir.
  EXPECT_EQ(ReadDir(upper_), (std::vector{DirEntry::Dir("d")}));
  EXPECT_EQ(Readlink(upper_ + "/d/a"), "symlink_target");

  // Lower FS should not change.
  EXPECT_THAT(ReadDir(lower_ + "/d"), IsEmpty());
}

TEST_F(OverlayFsTest, RewriteFile) {
  ASSERT_THAT(mkdir((lower_ + "/d").c_str(), 0700), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(lower_ + "/d/a", "a"));

  ASSERT_NO_FATAL_FAILURE(Mount());

  ASSERT_TRUE(files::WriteFile(overlay_ + "/d/a", "foo"));
  EXPECT_EQ(ReadFileContent(overlay_ + "/d/a"), "foo");

  // New file should be created in the upper dir.
  EXPECT_EQ(ReadDir(upper_), (std::vector{DirEntry::Dir("d")}));
  EXPECT_EQ(ReadFileContent(upper_ + "/d/a"), "foo");

  // Lower FS should not change.
  EXPECT_EQ(ReadFileContent(lower_ + "/d/a"), "a");
}

TEST_F(OverlayFsTest, AppendFile) {
  ASSERT_THAT(mkdir((lower_ + "/d").c_str(), 0700), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(lower_ + "/d/a", "a-"));

  ASSERT_NO_FATAL_FAILURE(Mount());

  {
    std::ofstream stream;
    stream.open(overlay_ + "/d/a", std::ios_base::app);
    stream << "foo";
    ASSERT_FALSE(stream.fail());
  }

  EXPECT_EQ(ReadFileContent(overlay_ + "/d/a"), "a-foo");

  // New file should be created in the upper dir.
  EXPECT_EQ(ReadDir(upper_), (std::vector{DirEntry::Dir("d")}));
  EXPECT_EQ(ReadFileContent(upper_ + "/d/a"), "a-foo");

  // Lower FS should not change.
  EXPECT_EQ(ReadFileContent(lower_ + "/d/a"), "a-");
}

TEST_F(OverlayFsTest, Link) {
  ASSERT_THAT(mkdir((lower_ + "/d").c_str(), 0700), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(lower_ + "/d/a", "a"));

  ASSERT_NO_FATAL_FAILURE(Mount());

  ASSERT_THAT(link((overlay_ + "/d/a").c_str(), (overlay_ + "/d/b").c_str()), SyscallSucceeds());

  // New file should be created in the upper dir.
  auto list = ReadDir(upper_ + "/d");
  EXPECT_EQ(list, (std::vector{DirEntry::File("a"), DirEntry::File("b")}));
  EXPECT_EQ(list[0].inode_num, list[1].inode_num);

  // Write new content. Both files should be updated.
  ASSERT_TRUE(files::WriteFile(overlay_ + "/d/a", "new"));
  EXPECT_EQ(ReadFileContent(upper_ + "/d/a"), "new");
  EXPECT_EQ(ReadFileContent(upper_ + "/d/b"), "new");

  // Lower FS should not change.
  EXPECT_EQ(ReadDir(lower_ + "/d"), (std::vector{DirEntry::File("a")}));
  EXPECT_EQ(ReadFileContent(lower_ + "/d/a"), "a");
}

TEST_F(OverlayFsTest, UpdateAfterOpen) {
  ASSERT_TRUE(files::WriteFile(lower_ + "/a", "a"));

  ASSERT_NO_FATAL_FAILURE(Mount());

  std::ifstream file(overlay_ + "/a", std::ios::in);

  ASSERT_TRUE(files::WriteFile(overlay_ + "/a", "updated"));

  // Start reading from `file`. We should get new content, written after the file was open.
  std::string data;
  file >> data;
  EXPECT_EQ(data, "updated");
}

TEST_F(OverlayFsTest, RenameFile) {
  ASSERT_THAT(mkdir((lower_ + "/d1").c_str(), 0700), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(lower_ + "/d1/a", "a"));

  ASSERT_NO_FATAL_FAILURE(Mount());

  ASSERT_THAT(mkdir((overlay_ + "/d2").c_str(), 0700), SyscallSucceeds());
  ASSERT_THAT(rename((overlay_ + "/d1/a").c_str(), (overlay_ + "/d2/b").c_str()),
              SyscallSucceeds());

  EXPECT_EQ(ReadDir(overlay_), (std::vector{DirEntry::Dir("d1"), DirEntry::Dir("d2")}));
  EXPECT_EQ(ReadFileContent(overlay_ + "/d2/b"), "a");

  // New file should be created in the upper FS.
  EXPECT_EQ(ReadFileContent(upper_ + "/d2/b"), "a");

  // Lower FS should not change.
  EXPECT_EQ(ReadDir(lower_), (std::vector{DirEntry::Dir("d1")}));
  EXPECT_EQ(ReadFileContent(lower_ + "/d1/a"), "a");
}

TEST_F(OverlayFsTest, RenameNonexistent) {
  ASSERT_THAT(mkdir((lower_ + "/d1").c_str(), 0700), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(lower_ + "/d1/a", "a"));

  ASSERT_NO_FATAL_FAILURE(Mount());

  ASSERT_THAT(rename((overlay_ + "/d1/b").c_str(), (overlay_ + "/d1/c").c_str()),
              SyscallFailsWithErrno(ENOENT));
}

TEST_F(OverlayFsTest, RenameDir) {
  ASSERT_THAT(mkdir((lower_ + "/d1").c_str(), 0700), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(lower_ + "/d1/a", "a"));
  ASSERT_THAT(mkdir((upper_ + "/d1").c_str(), 0700), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(upper_ + "/d1/a", "a"));

  ASSERT_NO_FATAL_FAILURE(Mount());

  ASSERT_THAT(rename((overlay_ + "/d1").c_str(), (overlay_ + "/d2").c_str()),
              SyscallFailsWithErrno(EXDEV));

  // Lower FS should not change.
  EXPECT_EQ(ReadDir(lower_), (std::vector{DirEntry::Dir("d1")}));
  EXPECT_EQ(ReadFileContent(lower_ + "/d1/a"), "a");
}

// During `exec()` the old address-space is torn-down, which can result in locks being taken while
// dropping `mmap()`ed resources. Reproduce an example of this situation and validate that it does
// not trigger a lock-dependency panic.
// This is a regression test for https://fxbug.dev/540127035
TEST_F(OverlayFsTest, DropUncachedDirEntryDuringExecPassesLockDep) {
  ASSERT_NO_FATAL_FAILURE(Mount());

  std::string file_path = overlay_ + "/mapped_file";
  ASSERT_TRUE(files::WriteFile(file_path, "test content"));

  const std::string exit_zero_path = test_helper::GetTestResourcePath("exit_zero");

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    // 1. Open the file on OverlayFS and map it into the process address space.
    int fd = open(file_path.c_str(), O_RDONLY);
    ASSERT_THAT(fd, SyscallSucceeds());

    void* addr = mmap(nullptr, sysconf(_SC_PAGESIZE), PROT_READ, MAP_PRIVATE, fd, 0);
    ASSERT_NE(addr, MAP_FAILED);

    // 2. Close the file descriptor before calling execve().
    // This ensures that the FileMapping in MemoryManager holds the sole
    // remaining strong reference to the underlying DirEntry.
    ASSERT_THAT(close(fd), SyscallSucceeds());

    // 3. Calling execve() replaces the MemoryManager, dropping the FileMapping.
    // On uncached filesystems, this drops the last strong reference to DirEntry
    // and triggers child removal from the parent directory while TaskCredsLock
    // is held by execve().
    char* const argv[] = {const_cast<char*>(exit_zero_path.c_str()), nullptr};
    char* const envp[] = {nullptr};
    EXPECT_THAT(execve(exit_zero_path.c_str(), argv, envp), SyscallSucceeds());
  });

  ASSERT_TRUE(helper.WaitForChildren());
}

TEST_F(OverlayFsTest, FallocateUpdatesTimestamps) {
  ASSERT_THAT(mount(nullptr, lower_.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  ASSERT_THAT(mount(nullptr, upper_base_.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(InitUpperDirs());

  ASSERT_TRUE(files::WriteFile(lower_ + "/file", "x"));
  ASSERT_NO_FATAL_FAILURE(Mount());

  std::string path = overlay_ + "/file";
  fbl::unique_fd fd(open(path.c_str(), O_RDWR));
  ASSERT_THAT(fd.get(), SyscallSucceeds());

  const struct timespec old_times[2] = {{.tv_sec = 1, .tv_nsec = 0}, {.tv_sec = 1, .tv_nsec = 0}};
  ASSERT_THAT(futimens(fd.get(), old_times), SyscallSucceeds());

  struct stat before = {};
  ASSERT_THAT(fstat(fd.get(), &before), SyscallSucceeds());
  ASSERT_EQ(before.st_mtim.tv_sec, 1);

  usleep(20'000);
  ASSERT_THAT(fallocate(fd.get(), 0, 0, 4096), SyscallSucceeds());

  struct stat after_fd = {};
  ASSERT_THAT(fstat(fd.get(), &after_fd), SyscallSucceeds());
  EXPECT_EQ(after_fd.st_size, 4096);
  EXPECT_GT(after_fd.st_mtim.tv_sec, 1);
  EXPECT_GT(std::tie(after_fd.st_ctim.tv_sec, after_fd.st_ctim.tv_nsec),
            std::tie(before.st_ctim.tv_sec, before.st_ctim.tv_nsec));

  struct stat after_path = {};
  ASSERT_THAT(stat(path.c_str(), &after_path), SyscallSucceeds());
  EXPECT_EQ(after_path.st_mtim.tv_sec, after_fd.st_mtim.tv_sec);
  EXPECT_EQ(after_path.st_mtim.tv_nsec, after_fd.st_mtim.tv_nsec);
  EXPECT_EQ(after_path.st_ctim.tv_sec, after_fd.st_ctim.tv_sec);
  EXPECT_EQ(after_path.st_ctim.tv_nsec, after_fd.st_ctim.tv_nsec);

  fd.reset();
  ASSERT_THAT(umount(lower_.c_str()), SyscallSucceeds());
  ASSERT_THAT(umount(upper_base_.c_str()), SyscallSucceeds());
}

TEST_F(OverlayFsTest, MaxStackDepth) {
  ASSERT_THAT(mount(nullptr, lower_.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  ASSERT_THAT(mount(nullptr, upper_base_.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(InitUpperDirs());

  // Mount a 1-level overlay at `overlay_`.
  ASSERT_NO_FATAL_FAILURE(Mount());

  // Mounting a 2-level overlay over `overlay_` succeeds.
  std::string overlay2 = temp_dir_.path() + "/overlay2";
  ASSERT_THAT(mkdir(overlay2.c_str(), 0700), SyscallSucceeds());
  std::string upper2 = upper_base_ + "/upper2";
  ASSERT_THAT(mkdir(upper2.c_str(), 0700), SyscallSucceeds());
  std::string work2 = upper_base_ + "/work2";
  ASSERT_THAT(mkdir(work2.c_str(), 0700), SyscallSucceeds());
  std::string options2 = fxl::StringPrintf("lowerdir=%s,upperdir=%s,workdir=%s", overlay_.c_str(),
                                           upper2.c_str(), work2.c_str());
  ASSERT_THAT(mount(nullptr, overlay2.c_str(), "overlay", 0, options2.c_str()), SyscallSucceeds());

  // Mounting a 3-level overlay over `overlay2` exceeds FILESYSTEM_MAX_STACK_DEPTH (2) and fails
  // with EINVAL.
  std::string overlay3 = temp_dir_.path() + "/overlay3";
  ASSERT_THAT(mkdir(overlay3.c_str(), 0700), SyscallSucceeds());
  std::string upper3 = upper_base_ + "/upper3";
  ASSERT_THAT(mkdir(upper3.c_str(), 0700), SyscallSucceeds());
  std::string work3 = upper_base_ + "/work3";
  ASSERT_THAT(mkdir(work3.c_str(), 0700), SyscallSucceeds());
  std::string options3 = fxl::StringPrintf("lowerdir=%s,upperdir=%s,workdir=%s", overlay2.c_str(),
                                           upper3.c_str(), work3.c_str());
  EXPECT_THAT(mount(nullptr, overlay3.c_str(), "overlay", 0, options3.c_str()),
              SyscallFailsWithErrno(EINVAL));

  ASSERT_THAT(umount(overlay2.c_str()), SyscallSucceeds());
  ASSERT_THAT(umount(lower_.c_str()), SyscallSucceeds());
  ASSERT_THAT(umount(upper_base_.c_str()), SyscallSucceeds());
}

class OverlayFsAccessTest : public OverlayFsTest {
 protected:
  void SetUp() override {
    OverlayFsTest::SetUp();
    if (IsSkipped()) {
      return;
    }

    // Allow users other than the mounter to traverse to the overlay directory, and write to it.
    ASSERT_THAT(chmod(temp_dir_.path().c_str(), 0711), SyscallSucceeds());
    ASSERT_THAT(chmod(overlay_.c_str(), 0777), SyscallSucceeds());
  }

  void MountWithReadableAndWritableFiles() {
    ASSERT_TRUE(files::WriteFile(lower_ + "/readable", "readable"));
    ASSERT_THAT(chmod((lower_ + "/readable").c_str(), 0644), SyscallSucceeds());
    ASSERT_TRUE(files::WriteFile(lower_ + "/lower_readable", "lower_readable"));
    ASSERT_THAT(chmod((lower_ + "/lower_readable").c_str(), 0644), SyscallSucceeds());
    ASSERT_TRUE(files::WriteFile(lower_ + "/upper_readable", "upper_readable"));
    ASSERT_THAT(chmod((lower_ + "/upper_readable").c_str(), 0600), SyscallSucceeds());

    ASSERT_TRUE(files::WriteFile(lower_ + "/writable", "writable"));
    ASSERT_THAT(chmod((lower_ + "/writable").c_str(), 0666), SyscallSucceeds());
    ASSERT_TRUE(files::WriteFile(lower_ + "/lower_writable", "lower_writable"));
    ASSERT_THAT(chmod((lower_ + "/lower_writable").c_str(), 0666), SyscallSucceeds());
    ASSERT_TRUE(files::WriteFile(lower_ + "/upper_writable", "upper_writable"));
    ASSERT_THAT(chmod((lower_ + "/upper_writable").c_str(), 0600), SyscallSucceeds());

    ASSERT_NO_FATAL_FAILURE(Mount());

    // Allow all users to read, write and traverse the root of the overlay.
    ASSERT_THAT(chmod(overlay_.c_str(), 0777), SyscallSucceeds());

    ASSERT_THAT(chmod((overlay_ + "/lower_readable").c_str(), 0600), SyscallSucceeds());
    ASSERT_THAT(chmod((overlay_ + "/upper_readable").c_str(), 0644), SyscallSucceeds());
    ASSERT_THAT(chmod((overlay_ + "/lower_writable").c_str(), 0600), SyscallSucceeds());
    ASSERT_THAT(chmod((overlay_ + "/upper_writable").c_str(), 0666), SyscallSucceeds());
  }

  static void StageExecutable(const std::string& src, const std::string& dst, mode_t mode) {
    std::error_code ec;
    ASSERT_TRUE(std::filesystem::copy_file(src, dst, ec)) << ec.message();
    ASSERT_THAT(chown(dst.c_str(), 0, 0), SyscallSucceeds());
    ASSERT_THAT(chmod(dst.c_str(), mode), SyscallSucceeds());
  }

  static void DropToUser(uid_t uid, gid_t gid) {
    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(uid, gid));
  }

  static void DropToOtherUser() { DropToUser(kOtherUid, kOtherGid); }

  static constexpr unsigned int kOtherUid = 65534;
  static constexpr unsigned int kOtherGid = 65534;
};

// A `fallocate()` by a user without `CAP_FSETID` clears `S_ISUID` and `S_ISGID`, both on the
// overlay file and on its upper copy, even though the overlay modifies the upper copy with the
// mounter's credentials.
TEST_F(OverlayFsAccessTest, FallocateClearsSuidAndSgid) {
  ASSERT_THAT(mount(nullptr, lower_.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  ASSERT_THAT(mount(nullptr, upper_base_.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(InitUpperDirs());

  ASSERT_TRUE(files::WriteFile(lower_ + "/file", "x"));
  ASSERT_NO_FATAL_FAILURE(Mount());
  ASSERT_THAT(chmod(overlay_.c_str(), 0777), SyscallSucceeds());

  const std::string path = overlay_ + "/file";
  ASSERT_THAT(chmod(path.c_str(), S_ISUID | S_ISGID | 0777), SyscallSucceeds());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_NO_FATAL_FAILURE(DropToOtherUser());
    fbl::unique_fd fd(open(path.c_str(), O_RDWR));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
    ASSERT_THAT(fallocate(fd.get(), 0, 0, 4096), SyscallSucceeds());
  });
  ASSERT_TRUE(helper.WaitForChildren());

  struct stat overlay_stat = {};
  ASSERT_THAT(stat(path.c_str(), &overlay_stat), SyscallSucceeds());
  EXPECT_EQ(overlay_stat.st_mode & (S_ISUID | S_ISGID), 0u);

  struct stat upper_stat = {};
  ASSERT_THAT(stat((upper_ + "/file").c_str(), &upper_stat), SyscallSucceeds());
  EXPECT_EQ(upper_stat.st_mode & (S_ISUID | S_ISGID), 0u);
  EXPECT_EQ(upper_stat.st_size, 4096);

  ASSERT_THAT(umount(lower_.c_str()), SyscallSucceeds());
  ASSERT_THAT(umount(upper_base_.c_str()), SyscallSucceeds());
}

// Verify that access checks are made against the overlay permissions for the caller, but use the
// mounter credentials to check the underlying filesystems.
TEST_F(OverlayFsAccessTest, MounterAndOtherAccessChecks) {
  ASSERT_NO_FATAL_FAILURE(MountWithReadableAndWritableFiles());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_NO_FATAL_FAILURE(DropToOtherUser());

    // Other UID can read if it has access in the overlay, even if it could not read directly from
    // `lower_`.
    fbl::unique_fd fd(open((overlay_ + "/readable").c_str(), O_RDONLY));
    EXPECT_THAT(fd.get(), SyscallSucceeds());
    EXPECT_THAT(open((overlay_ + "/lower_readable").c_str(), O_RDONLY),
                SyscallFailsWithErrno(EACCES));
    fd.reset(open((overlay_ + "/upper_readable").c_str(), O_RDONLY));
    EXPECT_THAT(fd.get(), SyscallSucceeds());

    // Other UID can write if it has access in the overlay, even if it could not write directly via
    // `lower_`.
    fd.reset(open((overlay_ + "/writable").c_str(), O_WRONLY));
    EXPECT_THAT(fd.get(), SyscallSucceeds());
    EXPECT_THAT(open((overlay_ + "/lower_writable").c_str(), O_WRONLY),
                SyscallFailsWithErrno(EACCES));
    fd.reset(open((overlay_ + "/upper_writable").c_str(), O_WRONLY));
    EXPECT_THAT(fd.get(), SyscallSucceeds());

    // Other UID can create a new file, which should be owned by them.
    fd.reset(open((overlay_ + "/new_file").c_str(), O_WRONLY | O_CREAT, 0666));
    EXPECT_THAT(fd.get(), SyscallSucceeds());
  });
  ASSERT_TRUE(helper.WaitForChildren());

  struct stat stats;
  // The new file should be owned by the other UID.
  ASSERT_THAT(stat((overlay_ + "/new_file").c_str(), &stats), SyscallSucceeds());
  EXPECT_EQ(stats.st_uid, kOtherUid);
  EXPECT_EQ(stats.st_gid, kOtherGid);

  // Existing files that are copied-up should not change ownership.
  ASSERT_THAT(stat((overlay_ + "/writable").c_str(), &stats), SyscallSucceeds());
  EXPECT_EQ(stats.st_uid, 0u);
  EXPECT_EQ(stats.st_gid, 0u);
}

// Verify that the `access()` API correctly reflects caller and mounter access check results.
TEST_F(OverlayFsAccessTest, LockedDownLowerAndWorkdirPermissions) {
  ASSERT_NO_FATAL_FAILURE(MountWithReadableAndWritableFiles());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_NO_FATAL_FAILURE(DropToOtherUser());

    // Other UID can read if it has access in the overlay, even if it could not read directly from
    // `lower_`.
    EXPECT_THAT(access((overlay_ + "/readable").c_str(), R_OK), SyscallSucceeds());
    EXPECT_THAT(access((overlay_ + "/lower_readable").c_str(), R_OK),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(access((overlay_ + "/upper_readable").c_str(), R_OK), SyscallSucceeds());

    // Other UID can write if it has access in the overlay, even if it could not write directly via
    // `lower_`.
    EXPECT_THAT(access((overlay_ + "/writable").c_str(), W_OK), SyscallSucceeds());
    EXPECT_THAT(access((overlay_ + "/lower_writable").c_str(), W_OK),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(access((overlay_ + "/upper_writable").c_str(), W_OK), SyscallSucceeds());
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

// Verify that `access(X_OK)` and `execve()` evaluate caller execute permissions against the
// active overlay node (upper if copied up, otherwise lower) while using mounter credentials
// to access the underlying lower/upper filesystems.
TEST_F(OverlayFsAccessTest, ExecutableAccessChecks) {
  const std::string exit_zero_path = test_helper::GetTestResourcePath("exit_zero");
  // Use `print_uid_gid_exec_child` (which exits `EXIT_FAILURE` when `kOutputFd` is closed) for
  // files whose execution must fail, so an unexpected `execve()` success fails `WaitForChildren()`.
  const std::string fail_if_execed_path =
      test_helper::GetTestResourcePath("print_uid_gid_exec_child");

  ASSERT_NO_FATAL_FAILURE(StageExecutable(exit_zero_path, lower_ + "/executable", 0755));
  ASSERT_NO_FATAL_FAILURE(StageExecutable(fail_if_execed_path, lower_ + "/lower_executable", 0755));
  ASSERT_NO_FATAL_FAILURE(StageExecutable(exit_zero_path, lower_ + "/upper_executable", 0600));
  ASSERT_NO_FATAL_FAILURE(StageExecutable(fail_if_execed_path, lower_ + "/non_executable", 0644));

  ASSERT_NO_FATAL_FAILURE(Mount());
  ASSERT_THAT(chmod(overlay_.c_str(), 0777), SyscallSucceeds());

  // Revoke non-owner execute permission in upper for `lower_executable` (keeping owner execute so
  // the root mounter check still passes), and grant execute in upper for `upper_executable`.
  ASSERT_THAT(chmod((overlay_ + "/lower_executable").c_str(), 0700), SyscallSucceeds());
  ASSERT_THAT(chmod((overlay_ + "/upper_executable").c_str(), 0755), SyscallSucceeds());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_NO_FATAL_FAILURE(DropToOtherUser());

    // Direct access to `lower_` fails because `lower_` has mode 0700 owned by root.
    EXPECT_THAT(access((lower_ + "/executable").c_str(), X_OK), SyscallFailsWithErrno(EACCES));

    EXPECT_THAT(access((overlay_ + "/executable").c_str(), X_OK), SyscallSucceeds());
    EXPECT_THAT(access((overlay_ + "/lower_executable").c_str(), X_OK),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(access((overlay_ + "/upper_executable").c_str(), X_OK), SyscallSucceeds());
    EXPECT_THAT(access((overlay_ + "/non_executable").c_str(), X_OK),
                SyscallFailsWithErrno(EACCES));

    std::string lower_exec_overlay = overlay_ + "/lower_executable";
    char* const lower_argv[] = {const_cast<char*>(lower_exec_overlay.c_str()), nullptr};
    EXPECT_THAT(execve(lower_exec_overlay.c_str(), lower_argv, nullptr),
                SyscallFailsWithErrno(EACCES));

    std::string non_exec_overlay = overlay_ + "/non_executable";
    char* const non_exec_argv[] = {const_cast<char*>(non_exec_overlay.c_str()), nullptr};
    EXPECT_THAT(execve(non_exec_overlay.c_str(), non_exec_argv, nullptr),
                SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  for (const char* name : {"/executable", "/upper_executable"}) {
    std::string target = overlay_ + name;
    helper.RunInForkedProcess([&] {
      ASSERT_NO_FATAL_FAILURE(DropToOtherUser());

      char* const argv[] = {const_cast<char*>(target.c_str()), nullptr};
      ASSERT_THAT(execve(target.c_str(), argv, nullptr), SyscallSucceeds());
    });
    ASSERT_TRUE(helper.WaitForChildren());
  }
}

// Verify SUID/SGID credential elevation and execute permission checks across lower and upper
// overlay layers.
// Regression test for https://fxbug.dev/508531124.
TEST_F(OverlayFsAccessTest, SuidAndSgidExecOnOverlay) {
  constexpr int kOutputFd = 100;
  const std::string creds_binary = test_helper::GetTestResourcePath("print_uid_gid_exec_child");

  // 1. SUID/SGID binary residing only in `lower_` (which is 0700, inaccessible directly to
  // `kOtherUid`).
  ASSERT_NO_FATAL_FAILURE(
      StageExecutable(creds_binary, lower_ + "/lower_suid", S_ISUID | S_ISGID | 0755));

  // 2. Binary that is 0600 in `lower_`, promoted to `S_ISUID | S_ISGID | 0755` in `upper_`.
  ASSERT_NO_FATAL_FAILURE(StageExecutable(creds_binary, lower_ + "/upper_suid", 0600));

  // 3. Binary that is `S_ISUID | S_ISGID | 0755` in `lower_`, but has non-owner execute permission
  // revoked in `upper_` (`S_ISUID | S_ISGID | 0700`).
  ASSERT_NO_FATAL_FAILURE(
      StageExecutable(creds_binary, lower_ + "/revoked_exec_suid", S_ISUID | S_ISGID | 0755));

  // 4. Binary that is `S_ISUID | S_ISGID | 0755` in `lower_`, but has SUID/SGID cleared in
  // `upper_` (`0755`).
  ASSERT_NO_FATAL_FAILURE(
      StageExecutable(creds_binary, lower_ + "/revoked_suid", S_ISUID | S_ISGID | 0755));

  ASSERT_NO_FATAL_FAILURE(Mount());
  ASSERT_THAT(chmod(overlay_.c_str(), 0777), SyscallSucceeds());

  ASSERT_THAT(chmod((overlay_ + "/upper_suid").c_str(), S_ISUID | S_ISGID | 0755),
              SyscallSucceeds());
  ASSERT_THAT(chmod((overlay_ + "/revoked_exec_suid").c_str(), S_ISUID | S_ISGID | 0700),
              SyscallSucceeds());
  ASSERT_THAT(chmod((overlay_ + "/revoked_suid").c_str(), 0755), SyscallSucceeds());

  auto run_and_expect_creds = [&](const std::string& rel_path, uid_t expected_euid,
                                  gid_t expected_egid) {
    SCOPED_TRACE(rel_path);
    fbl::unique_fd fd(SAFE_SYSCALL(test_helper::MemFdCreate("creds", O_RDWR)));
    ASSERT_TRUE(fd.is_valid());

    std::string target = overlay_ + rel_path;
    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([&] {
      ASSERT_THAT(dup2(fd.get(), kOutputFd), SyscallSucceeds());
      ASSERT_NO_FATAL_FAILURE(DropToOtherUser());

      char* const argv[] = {const_cast<char*>(target.c_str()), nullptr};
      ASSERT_THAT(execve(target.c_str(), argv, nullptr), SyscallSucceeds());
    });
    ASSERT_TRUE(helper.WaitForChildren());

    ASSERT_THAT(lseek(fd.get(), 0, SEEK_SET), SyscallSucceeds());
    std::string content;
    ASSERT_TRUE(files::ReadFileDescriptorToString(fd.get(), &content));

    uid_t ruid = 0, euid = 0, suid = 0;
    gid_t rgid = 0, egid = 0, sgid = 0;
    ASSERT_EQ(sscanf(content.c_str(), "ruid: %u euid: %u suid: %u\nrgid: %u egid: %u sgid: %u\n",
                     &ruid, &euid, &suid, &rgid, &egid, &sgid),
              6)
        << "Unexpected credentials output: " << content;
    EXPECT_EQ(ruid, kOtherUid);
    EXPECT_EQ(euid, expected_euid);
    EXPECT_EQ(suid, expected_euid);
    EXPECT_EQ(rgid, kOtherGid);
    EXPECT_EQ(egid, expected_egid);
    EXPECT_EQ(sgid, expected_egid);
  };

  ASSERT_NO_FATAL_FAILURE(run_and_expect_creds("/lower_suid", 0, 0));
  ASSERT_NO_FATAL_FAILURE(run_and_expect_creds("/upper_suid", 0, 0));
  ASSERT_NO_FATAL_FAILURE(run_and_expect_creds("/revoked_suid", kOtherUid, kOtherGid));

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_NO_FATAL_FAILURE(DropToOtherUser());

    std::string revoked_exec = overlay_ + "/revoked_exec_suid";
    char* const argv[] = {const_cast<char*>(revoked_exec.c_str()), nullptr};
    EXPECT_THAT(execve(revoked_exec.c_str(), argv, nullptr), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

// Verify that creating a setgid file or copying up a setgid regular file preserves `S_ISGID` and
// `st_gid` even when the mounter lacks `CAP_FSETID` and is not a member of the file's group.
// Regression test for https://fxbug.dev/584299369.
TEST_F(OverlayFsAccessTest, CreateAndCopyUpPreserveSgidWithoutMounterCapFsetid) {
  std::string lower_path = lower_ + "/copy_up_sgid";
  ASSERT_TRUE(files::WriteFile(lower_path, "initial"));
  ASSERT_THAT(chown(lower_path.c_str(), 0, kOtherGid), SyscallSucceeds());
  ASSERT_THAT(chmod(lower_path.c_str(), S_ISUID | S_ISGID | 0777), SyscallSucceeds());

  // Mount the overlay without `CAP_FSETID` in the mounter's credentials (whose `fsgid` is 0 and
  // whose supplementary group list does not contain `kOtherGid`).
  test_helper::ForkHelper mount_helper;
  mount_helper.RunInForkedProcess([&] {
    ASSERT_THAT(setgroups(0, nullptr), SyscallSucceeds());
    test_helper::UnsetCapabilityEffective(CAP_FSETID);
    ASSERT_NO_FATAL_FAILURE(Mount());
  });
  ASSERT_TRUE(mount_helper.WaitForChildren());
  ASSERT_THAT(chmod(overlay_.c_str(), 0777), SyscallSucceeds());

  // Trigger regular-file copy-up via `utimensat` and verify `S_ISUID`, `S_ISGID`, and `st_gid`
  // are preserved even though the mounter lacks `CAP_FSETID`.
  const struct timespec kTimes[2] = {{.tv_sec = 100, .tv_nsec = 0}, {.tv_sec = 200, .tv_nsec = 0}};
  ASSERT_THAT(utimensat(AT_FDCWD, (overlay_ + "/copy_up_sgid").c_str(), kTimes, 0),
              SyscallSucceeds());

  for (const std::string& base : {overlay_, upper_}) {
    struct stat st{};
    ASSERT_THAT(stat((base + "/copy_up_sgid").c_str(), &st), SyscallSucceeds());
    EXPECT_EQ(st.st_mode & static_cast<mode_t>(S_ISUID | S_ISGID | 0777),
              static_cast<mode_t>(S_ISUID | S_ISGID | 0777));
    EXPECT_EQ(st.st_uid, 0u);
    EXPECT_EQ(st.st_gid, kOtherGid);
  }

  // Create a new executable file with `S_ISGID` as `kOtherUid:kOtherGid` and verify `S_ISGID` is
  // retained because the creating task belongs to `kOtherGid`, even though the mounter does not
  // and lacks `CAP_FSETID`.
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_NO_FATAL_FAILURE(DropToOtherUser());
    umask(0);
    fbl::unique_fd fd(open((overlay_ + "/new_sgid").c_str(), O_CREAT | O_WRONLY, S_ISGID | 0777));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
  });
  ASSERT_TRUE(helper.WaitForChildren());

  for (const std::string& base : {overlay_, upper_}) {
    struct stat st{};
    ASSERT_THAT(stat((base + "/new_sgid").c_str(), &st), SyscallSucceeds());
    EXPECT_EQ(st.st_mode & static_cast<mode_t>(S_ISGID | 0777),
              static_cast<mode_t>(S_ISGID | 0777));
    EXPECT_EQ(st.st_uid, kOtherUid);
    EXPECT_EQ(st.st_gid, kOtherGid);
  }
}

// Verify that an `S_ISGID` or non-empty `workdir` is sanitized into a private subdirectory at mount
// time so new nodes and copy-ups do not inherit `workdir` ownership or `S_ISGID`, while still
// honoring `S_ISGID` on overlay directories themselves.
TEST_F(OverlayFsAccessTest, SetgidWorkdirDoesNotPolluteOverlay) {
  constexpr gid_t kWorkGid = 12345;
  constexpr gid_t kDirGid = 23456;

  // Configure `work_` with `S_ISGID` and a stale `work` subdirectory owned by `kWorkGid`.
  std::string stale_work = work_ + "/work";
  std::string stale_dir = stale_work + "/stale_dir";
  ASSERT_THAT(mkdir(stale_work.c_str(), 0755), SyscallSucceeds());
  ASSERT_THAT(mkdir(stale_dir.c_str(), 0755), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(stale_dir + "/stale_file", "stale"));
  ASSERT_THAT(chown(work_.c_str(), 0, kWorkGid), SyscallSucceeds());
  ASSERT_THAT(chmod(work_.c_str(), S_ISGID | 0700), SyscallSucceeds());
  ASSERT_THAT(chown(stale_work.c_str(), 0, kWorkGid), SyscallSucceeds());
  ASSERT_THAT(chmod(stale_work.c_str(), S_ISGID | 0755), SyscallSucceeds());

  // Stage a lower file for copy-up testing.
  std::string lower_dir = lower_ + "/lower_dir";
  std::string lower_file = lower_dir + "/lower_file";
  ASSERT_THAT(mkdir(lower_dir.c_str(), 0777), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(lower_file, "lower"));
  ASSERT_THAT(chown(lower_file.c_str(), kOtherUid, kOtherGid), SyscallSucceeds());
  ASSERT_THAT(chmod(lower_file.c_str(), 0644), SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(Mount());
  ASSERT_THAT(chmod(overlay_.c_str(), 0777), SyscallSucceeds());

  // Verify the internal `work` subdirectory was cleared and stripped of `S_ISGID`/permissions.
  struct stat stale_st{};
  EXPECT_THAT(stat(stale_dir.c_str(), &stale_st), SyscallFailsWithErrno(ENOENT));
  struct stat internal_work_st{};
  ASSERT_THAT(stat(stale_work.c_str(), &internal_work_st), SyscallSucceeds());
  EXPECT_EQ(internal_work_st.st_mode & static_cast<mode_t>(S_ISUID | S_ISGID | S_ISVTX | 0777), 0u);

  // Create an `S_ISGID` directory in the overlay with a distinct `kDirGid`.
  std::string sgid_dir = overlay_ + "/sgid_dir";
  ASSERT_THAT(mkdir(sgid_dir.c_str(), 0777), SyscallSucceeds());
  ASSERT_THAT(chown(sgid_dir.c_str(), 0, kDirGid), SyscallSucceeds());
  ASSERT_THAT(chmod(sgid_dir.c_str(), S_ISGID | 0777), SyscallSucceeds());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_NO_FATAL_FAILURE(DropToOtherUser());
    umask(0);

    // Non-setgid overlay root: nodes keep `kOtherGid` and do not inherit `kWorkGid` or `S_ISGID`.
    fbl::unique_fd fd(open((overlay_ + "/new_file").c_str(), O_CREAT | O_WRONLY, 0644));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
    ASSERT_THAT(mkdir((overlay_ + "/new_dir").c_str(), 0755), SyscallSucceeds());
    ASSERT_THAT(mkfifo((overlay_ + "/new_fifo").c_str(), 0644), SyscallSucceeds());
    ASSERT_THAT(symlink("/target", (overlay_ + "/new_symlink").c_str()), SyscallSucceeds());

    // Setgid overlay directory: children inherit `kDirGid` (and `S_ISGID` for subdirs).
    fbl::unique_fd sgid_fd(open((sgid_dir + "/child_file").c_str(), O_CREAT | O_WRONLY, 0644));
    ASSERT_THAT(sgid_fd.get(), SyscallSucceeds());
    ASSERT_THAT(mkdir((sgid_dir + "/child_dir").c_str(), 0755), SyscallSucceeds());
    ASSERT_THAT(symlink("/target", (sgid_dir + "/child_symlink").c_str()), SyscallSucceeds());

    // Copy-up via write under the setgid `work_`.
    fbl::unique_fd copy_fd(open((overlay_ + "/lower_dir/lower_file").c_str(), O_WRONLY));
    ASSERT_THAT(copy_fd.get(), SyscallSucceeds());
    ASSERT_THAT(write(copy_fd.get(), "up", 2), SyscallSucceedsWithValue(2));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  for (const std::string& base : {overlay_, upper_}) {
    for (const char* rel : {"/new_file", "/new_dir", "/new_fifo", "/new_symlink"}) {
      struct stat st{};
      ASSERT_THAT(fstatat(AT_FDCWD, (base + rel).c_str(), &st, AT_SYMLINK_NOFOLLOW),
                  SyscallSucceeds())
          << base << rel;
      EXPECT_EQ(st.st_uid, kOtherUid) << base << rel;
      EXPECT_EQ(st.st_gid, kOtherGid) << base << rel;
      EXPECT_EQ(st.st_mode & static_cast<mode_t>(S_ISGID), 0u) << base << rel;
    }

    struct stat child_file_st{};
    ASSERT_THAT(stat((base + "/sgid_dir/child_file").c_str(), &child_file_st), SyscallSucceeds());
    EXPECT_EQ(child_file_st.st_uid, kOtherUid);
    EXPECT_EQ(child_file_st.st_gid, kDirGid);
    EXPECT_EQ(child_file_st.st_mode & static_cast<mode_t>(S_ISGID), 0u);

    struct stat child_dir_st{};
    ASSERT_THAT(stat((base + "/sgid_dir/child_dir").c_str(), &child_dir_st), SyscallSucceeds());
    EXPECT_EQ(child_dir_st.st_uid, kOtherUid);
    EXPECT_EQ(child_dir_st.st_gid, kDirGid);
    EXPECT_EQ(child_dir_st.st_mode & static_cast<mode_t>(S_ISGID), static_cast<mode_t>(S_ISGID));

    struct stat child_symlink_st{};
    ASSERT_THAT(fstatat(AT_FDCWD, (base + "/sgid_dir/child_symlink").c_str(), &child_symlink_st,
                        AT_SYMLINK_NOFOLLOW),
                SyscallSucceeds());
    EXPECT_EQ(child_symlink_st.st_uid, kOtherUid);
    EXPECT_EQ(child_symlink_st.st_gid, kDirGid);

    struct stat copy_st{};
    ASSERT_THAT(stat((base + "/lower_dir/lower_file").c_str(), &copy_st), SyscallSucceeds());
    EXPECT_EQ(copy_st.st_uid, kOtherUid);
    EXPECT_EQ(copy_st.st_gid, kOtherGid);
  }

  // Unmount and remount over the existing `0o000` `workdir/work` containing a stale entry.
  ASSERT_THAT(umount(overlay_.c_str()), SyscallSucceeds());
  ASSERT_THAT(mkdir(stale_dir.c_str(), 0755), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(stale_dir + "/stale_file", "remount_stale"));
  ASSERT_NO_FATAL_FAILURE(Mount());
  EXPECT_THAT(stat(stale_dir.c_str(), &stale_st), SyscallFailsWithErrno(ENOENT));
  ASSERT_THAT(stat(stale_work.c_str(), &internal_work_st), SyscallSucceeds());
  EXPECT_EQ(internal_work_st.st_mode & static_cast<mode_t>(S_ISUID | S_ISGID | S_ISVTX | 0777), 0u);
}

// Verify that overlapping `upperdir` and `workdir` fail to mount with `EINVAL` without deleting
// `upperdir/work` or `workdir/work` contents.
TEST_F(OverlayFsAccessTest, OverlappingUpperAndWorkdirRejected) {
  std::string bad_overlay = temp_dir_.path() + "/bad_overlay";
  ASSERT_THAT(mkdir(bad_overlay.c_str(), 0700), SyscallSucceeds());

  std::string shared_dir = upper_base_ + "/shared";
  std::string shared_work_dir = shared_dir + "/work";
  std::string shared_sentinel = shared_work_dir + "/keep";
  ASSERT_THAT(mkdir(shared_dir.c_str(), 0755), SyscallSucceeds());
  ASSERT_THAT(mkdir(shared_work_dir.c_str(), 0755), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(shared_sentinel, "keep"));

  std::string same_opts = fxl::StringPrintf("lowerdir=%s,upperdir=%s,workdir=%s", lower_.c_str(),
                                            shared_dir.c_str(), shared_dir.c_str());
  EXPECT_THAT(mount(nullptr, bad_overlay.c_str(), "overlay", 0, same_opts.c_str()),
              SyscallFailsWithErrno(EINVAL));
  EXPECT_EQ(ReadFileContent(shared_sentinel), "keep");

  std::string nested_upper = shared_dir + "/nested_upper";
  std::string nested_upper_work = nested_upper + "/work";
  std::string nested_sentinel = nested_upper_work + "/keep";
  ASSERT_THAT(mkdir(nested_upper.c_str(), 0755), SyscallSucceeds());
  ASSERT_THAT(mkdir(nested_upper_work.c_str(), 0755), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(nested_sentinel, "nested"));
  std::string upper_in_work_opts =
      fxl::StringPrintf("lowerdir=%s,upperdir=%s,workdir=%s", lower_.c_str(), nested_upper.c_str(),
                        shared_dir.c_str());
  EXPECT_THAT(mount(nullptr, bad_overlay.c_str(), "overlay", 0, upper_in_work_opts.c_str()),
              SyscallFailsWithErrno(EINVAL));
  EXPECT_EQ(ReadFileContent(shared_sentinel), "keep");

  std::string work_in_upper_opts =
      fxl::StringPrintf("lowerdir=%s,upperdir=%s,workdir=%s", lower_.c_str(), shared_dir.c_str(),
                        nested_upper.c_str());
  EXPECT_THAT(mount(nullptr, bad_overlay.c_str(), "overlay", 0, work_in_upper_opts.c_str()),
              SyscallFailsWithErrno(EINVAL));
  EXPECT_EQ(ReadFileContent(nested_sentinel), "nested");

  ASSERT_NO_FATAL_FAILURE(Mount());
}

// Verify that overlapping `lowerdir` and `workdir` fail to mount with `EINVAL` in either direction
// without mutating or clearing `workdir/work` contents.
TEST_F(OverlayFsAccessTest, LowerAndWorkdirOverlapRejected) {
  ASSERT_NO_FATAL_FAILURE(Mount());

  std::string test_root = temp_dir_.path() + "/overlap_lower_work";
  std::string bad_overlay_a = test_root + "/overlay_a";
  std::string bad_overlay_b = test_root + "/overlay_b";
  std::string test_upper = test_root + "/upper";
  std::string test_work = test_root + "/work";
  std::string lower_in_work = test_work + "/lower_in_work";
  std::string stale_work = test_work + "/work";
  std::string stale_keep = stale_work + "/keep";
  std::string test_lower = test_root + "/lower";
  std::string work_in_lower = test_lower + "/work_in_lower";

  for (const std::string& dir : {test_root, bad_overlay_a, bad_overlay_b, test_upper, test_work,
                                 lower_in_work, stale_work, test_lower, work_in_lower}) {
    ASSERT_THAT(mkdir(dir.c_str(), 0755), SyscallSucceeds()) << dir;
  }
  ASSERT_TRUE(files::WriteFile(stale_keep, "keep"));

  auto cleanup = fit::defer([&] {
    umount(bad_overlay_b.c_str());
    umount(bad_overlay_a.c_str());
  });

  std::string lower_in_work_opts =
      fxl::StringPrintf("lowerdir=%s,upperdir=%s,workdir=%s", lower_in_work.c_str(),
                        test_upper.c_str(), test_work.c_str());
  EXPECT_THAT(mount(nullptr, bad_overlay_a.c_str(), "overlay", 0, lower_in_work_opts.c_str()),
              SyscallFailsWithErrno(EINVAL));
  EXPECT_EQ(ReadFileContent(stale_keep), "keep");

  std::string work_in_lower_opts =
      fxl::StringPrintf("lowerdir=%s,upperdir=%s,workdir=%s", test_lower.c_str(),
                        test_upper.c_str(), work_in_lower.c_str());
  EXPECT_THAT(mount(nullptr, bad_overlay_b.c_str(), "overlay", 0, work_in_lower_opts.c_str()),
              SyscallFailsWithErrno(EINVAL));
  struct stat st{};
  EXPECT_THAT(stat((work_in_lower + "/work").c_str(), &st), SyscallFailsWithErrno(ENOENT));
}

// Verify that `upperdir` and `workdir` on distinct bind mounts of the same filesystem fail to
// mount with `EINVAL` without clearing `workdir/work` contents.
TEST_F(OverlayFsAccessTest, DifferentUpperAndWorkMountsRejected) {
  ASSERT_NO_FATAL_FAILURE(Mount());

  std::string test_root = temp_dir_.path() + "/diff_upper_work_mounts";
  std::string test_lower = test_root + "/lower";
  std::string mnt1 = test_root + "/mnt1";
  std::string mnt2 = test_root + "/mnt2";
  std::string bad_overlay = test_root + "/overlay";
  for (const std::string& dir : {test_root, test_lower, mnt1, mnt2, bad_overlay}) {
    ASSERT_THAT(mkdir(dir.c_str(), 0755), SyscallSucceeds()) << dir;
  }

  ASSERT_THAT(mount(nullptr, mnt1.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
  auto unmount_mnt1 = fit::defer([&] { EXPECT_THAT(umount(mnt1.c_str()), SyscallSucceeds()); });

  std::string mnt1_upper = mnt1 + "/upper";
  std::string mnt1_work = mnt1 + "/work";
  std::string stale_work = mnt1_work + "/work";
  std::string stale_keep = stale_work + "/keep";
  for (const std::string& dir : {mnt1_upper, mnt1_work, stale_work}) {
    ASSERT_THAT(mkdir(dir.c_str(), 0755), SyscallSucceeds()) << dir;
  }
  ASSERT_TRUE(files::WriteFile(stale_keep, "keep"));

  ASSERT_THAT(mount(mnt1.c_str(), mnt2.c_str(), nullptr, MS_BIND, nullptr), SyscallSucceeds());
  auto unmount_mnt2 = fit::defer([&] { EXPECT_THAT(umount(mnt2.c_str()), SyscallSucceeds()); });
  auto cleanup_overlay = fit::defer([&] { umount(bad_overlay.c_str()); });

  std::string opts = fxl::StringPrintf("lowerdir=%s,upperdir=%s/upper,workdir=%s/work",
                                       test_lower.c_str(), mnt1.c_str(), mnt2.c_str());
  EXPECT_THAT(mount(nullptr, bad_overlay.c_str(), "overlay", 0, opts.c_str()),
              SyscallFailsWithErrno(EINVAL));
  EXPECT_EQ(ReadFileContent(stale_keep), "keep");
}

// Verify that mounts (both directory mounts and regular-file bind mounts) anywhere inside a
// stale `workdir/work` reject overlay mounting with `EBUSY` before unlinking sibling entries.
TEST_F(OverlayFsAccessTest, SubmountInWorkdirRejected) {
  ASSERT_NO_FATAL_FAILURE(Mount());

  std::string test_root = temp_dir_.path() + "/submount_in_work";
  std::string test_lower = test_root + "/lower";
  std::string test_upper = test_root + "/upper";
  for (const std::string& dir : {test_root, test_lower, test_upper}) {
    ASSERT_THAT(mkdir(dir.c_str(), 0755), SyscallSucceeds()) << dir;
  }

  {
    std::string test_work = test_root + "/work";
    std::string stale_work = test_work + "/work";
    std::string stale_keep = stale_work + "/keep";
    std::string sub_dir = stale_work + "/sub";
    std::string mounted_dir = sub_dir + "/mounted";
    std::string bad_overlay = test_root + "/overlay_dir";
    for (const std::string& dir : {test_work, stale_work, sub_dir, mounted_dir, bad_overlay}) {
      ASSERT_THAT(mkdir(dir.c_str(), 0755), SyscallSucceeds()) << dir;
    }
    ASSERT_TRUE(files::WriteFile(stale_keep, "keep"));

    ASSERT_THAT(mount(nullptr, mounted_dir.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
    auto unmount_sub =
        fit::defer([&] { EXPECT_THAT(umount(mounted_dir.c_str()), SyscallSucceeds()); });
    auto cleanup_overlay = fit::defer([&] { umount(bad_overlay.c_str()); });

    std::string mounted_file = mounted_dir + "/mounted_file";
    ASSERT_TRUE(files::WriteFile(mounted_file, "mounted"));

    std::string opts = fxl::StringPrintf("lowerdir=%s,upperdir=%s,workdir=%s", test_lower.c_str(),
                                         test_upper.c_str(), test_work.c_str());
    EXPECT_THAT(mount(nullptr, bad_overlay.c_str(), "overlay", 0, opts.c_str()),
                SyscallFailsWithErrno(EBUSY));
    EXPECT_EQ(ReadFileContent(stale_keep), "keep");
    EXPECT_EQ(ReadFileContent(mounted_file), "mounted");
  }

  // Also verify that bind-mounting a regular file inside `workdir/work` rejects mount with `EBUSY`
  // before unlinking sibling entries.
  {
    std::string work_file_submount = test_root + "/work_file_submount";
    std::string stale_file_work = work_file_submount + "/work";
    std::string file_keep = stale_file_work + "/keep";
    std::string mounted_reg = stale_file_work + "/mounted_reg";
    std::string bind_src = test_root + "/bind_src";
    std::string bad_overlay = test_root + "/overlay_file";
    for (const std::string& dir : {work_file_submount, stale_file_work, bad_overlay}) {
      ASSERT_THAT(mkdir(dir.c_str(), 0755), SyscallSucceeds()) << dir;
    }
    ASSERT_TRUE(files::WriteFile(file_keep, "keep"));
    ASSERT_TRUE(files::WriteFile(mounted_reg, ""));
    ASSERT_TRUE(files::WriteFile(bind_src, "src"));

    ASSERT_THAT(mount(bind_src.c_str(), mounted_reg.c_str(), nullptr, MS_BIND, nullptr),
                SyscallSucceeds());
    auto unmount_reg =
        fit::defer([&] { EXPECT_THAT(umount(mounted_reg.c_str()), SyscallSucceeds()); });
    auto cleanup_overlay = fit::defer([&] { umount(bad_overlay.c_str()); });

    std::string opts = fxl::StringPrintf("lowerdir=%s,upperdir=%s,workdir=%s", test_lower.c_str(),
                                         test_upper.c_str(), work_file_submount.c_str());
    EXPECT_THAT(mount(nullptr, bad_overlay.c_str(), "overlay", 0, opts.c_str()),
                SyscallFailsWithErrno(EBUSY));
    EXPECT_EQ(ReadFileContent(file_keep), "keep");
  }
}

// Verify that mounting an overlay without `CAP_DAC_OVERRIDE` fails with `EACCES` when preparing
// the `0o000` `workdir/work` directory, and cleans up the partially created `work` directory.
TEST_F(OverlayFsAccessTest, PrepareWorkdirRequiresDacOverride) {
  if (!test_helper::HasCapabilityEffective(CAP_DAC_OVERRIDE)) {
    GTEST_SKIP() << "Caller lacks CAP_DAC_OVERRIDE, skipping test.";
  }

  ASSERT_NO_FATAL_FAILURE(Mount());

  std::string test_root = temp_dir_.path() + "/dac_override_work";
  std::string bad_overlay = test_root + "/overlay";
  std::string test_lower = test_root + "/lower";
  std::string test_upper = test_root + "/upper";
  std::string test_work = test_root + "/work";
  for (const std::string& dir : {test_root, bad_overlay, test_lower, test_upper, test_work}) {
    ASSERT_THAT(mkdir(dir.c_str(), 0700), SyscallSucceeds()) << dir;
  }

  auto cleanup_overlay = fit::defer([&] { umount(bad_overlay.c_str()); });

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    test_helper::UnsetCapabilityEffective(CAP_DAC_OVERRIDE);
    std::string opts = fxl::StringPrintf("lowerdir=%s,upperdir=%s,workdir=%s", test_lower.c_str(),
                                         test_upper.c_str(), test_work.c_str());
    EXPECT_THAT(mount(nullptr, bad_overlay.c_str(), "overlay", 0, opts.c_str()),
                SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  struct stat st{};
  EXPECT_THAT(stat((test_work + "/work").c_str(), &st), SyscallFailsWithErrno(ENOENT));
}

// Verify that copying up a non-setgid child directory (staged via `work`) under an `S_ISGID`
// parent directory does not inherit the parent's `gid` or `S_ISGID`.
TEST_F(OverlayFsAccessTest, CopyUpDirUnderSetgidParentDoesNotInheritSgid) {
  ASSERT_THAT(mkdir((lower_ + "/sgid_parent").c_str(), 0777), SyscallSucceeds());
  ASSERT_THAT(mkdir((lower_ + "/sgid_parent/child_dir").c_str(), 0755), SyscallSucceeds());
  ASSERT_THAT(chown((lower_ + "/sgid_parent").c_str(), 0, kOtherGid), SyscallSucceeds());
  ASSERT_THAT(chmod((lower_ + "/sgid_parent").c_str(), S_ISGID | 0777), SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(Mount());

  const struct timespec kTimes[2] = {{.tv_sec = 100, .tv_nsec = 0}, {.tv_sec = 200, .tv_nsec = 0}};
  ASSERT_THAT(utimensat(AT_FDCWD, (overlay_ + "/sgid_parent/child_dir").c_str(), kTimes, 0),
              SyscallSucceeds());
  for (const std::string& base : {overlay_, upper_}) {
    struct stat st{};
    ASSERT_THAT(stat((base + "/sgid_parent/child_dir").c_str(), &st), SyscallSucceeds());
    EXPECT_EQ(st.st_mode & static_cast<mode_t>(S_ISGID | 0777), 0755u);
    EXPECT_EQ(st.st_gid, 0u);
  }
}

// Verify that copying up a lower symlink preserves its ownership on the upper layer.
TEST_F(OverlayFsAccessTest, SymlinkCopyUpPreservesOwner) {
  std::string lower_link = lower_ + "/lower_link";
  ASSERT_THAT(symlink("/target/path", lower_link.c_str()), SyscallSucceeds());
  ASSERT_THAT(fchownat(AT_FDCWD, lower_link.c_str(), kOtherUid, kOtherGid, AT_SYMLINK_NOFOLLOW),
              SyscallSucceeds());

  std::string root_gid_link = lower_ + "/root_gid_link";
  ASSERT_THAT(symlink("/other/target", root_gid_link.c_str()), SyscallSucceeds());
  ASSERT_THAT(fchownat(AT_FDCWD, root_gid_link.c_str(), 0, kOtherGid, AT_SYMLINK_NOFOLLOW),
              SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(Mount());

  // Trigger metadata-only copy-up of both symlinks without following them.
  const struct timespec kTimes[2] = {{.tv_sec = 100, .tv_nsec = 0}, {.tv_sec = 200, .tv_nsec = 0}};
  ASSERT_THAT(utimensat(AT_FDCWD, (overlay_ + "/lower_link").c_str(), kTimes, AT_SYMLINK_NOFOLLOW),
              SyscallSucceeds());
  ASSERT_THAT(
      utimensat(AT_FDCWD, (overlay_ + "/root_gid_link").c_str(), kTimes, AT_SYMLINK_NOFOLLOW),
      SyscallSucceeds());

  for (const std::string& base : {overlay_, upper_}) {
    struct stat st{};
    ASSERT_THAT(fstatat(AT_FDCWD, (base + "/lower_link").c_str(), &st, AT_SYMLINK_NOFOLLOW),
                SyscallSucceeds());
    EXPECT_TRUE(S_ISLNK(st.st_mode));
    EXPECT_EQ(st.st_uid, kOtherUid);
    EXPECT_EQ(st.st_gid, kOtherGid);
    EXPECT_EQ(Readlink(base + "/lower_link"), "/target/path");

    struct stat root_st{};
    ASSERT_THAT(fstatat(AT_FDCWD, (base + "/root_gid_link").c_str(), &root_st, AT_SYMLINK_NOFOLLOW),
                SyscallSucceeds());
    EXPECT_TRUE(S_ISLNK(root_st.st_mode));
    EXPECT_EQ(root_st.st_uid, 0u);
    EXPECT_EQ(root_st.st_gid, kOtherGid);
    EXPECT_EQ(Readlink(base + "/root_gid_link"), "/other/target");
  }
}

// Verify sticky-directory unlink restrictions and replacing lower-layer whiteouts by another user.
TEST_F(OverlayFsAccessTest, StickyDirWhiteoutAndOwnership) {
  constexpr uid_t kThirdUid = 65533;
  constexpr gid_t kThirdGid = 65533;

  std::string lower_sticky = lower_ + "/sticky";
  ASSERT_THAT(mkdir(lower_sticky.c_str(), 0777), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(lower_sticky + "/other_file", "other"));
  ASSERT_THAT(chown((lower_sticky + "/other_file").c_str(), kOtherUid, kOtherGid),
              SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(lower_sticky + "/third_file", "third"));
  ASSERT_THAT(chown((lower_sticky + "/third_file").c_str(), kThirdUid, kThirdGid),
              SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(lower_sticky + "/rename_target", "target"));
  ASSERT_THAT(chown((lower_sticky + "/rename_target").c_str(), kOtherUid, kOtherGid),
              SyscallSucceeds());
  ASSERT_THAT(chmod(lower_sticky.c_str(), S_ISVTX | 0777), SyscallSucceeds());

  // Also test with a sticky `workdir`.
  ASSERT_THAT(chmod(work_.c_str(), S_ISVTX | 0700), SyscallSucceeds());

  // Mount with the mounter's default capabilities (including `CAP_FOWNER`): Linux also requires
  // mounter `CAP_FOWNER` when `kThirdUid` replaces a mounter-owned whiteout in `sticky` because
  // whiteout replacement checks sticky permissions against caller `fsuid`/`fsgid` + mounter caps.
  ASSERT_NO_FATAL_FAILURE(Mount());
  ASSERT_THAT(chmod(overlay_.c_str(), 0777), SyscallSucceeds());

  std::string overlay_sticky = overlay_ + "/sticky";

  // Have `kThirdUid` create a file in the sticky dir (copying `sticky` up).
  {
    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([&] {
      ASSERT_NO_FATAL_FAILURE(DropToUser(kThirdUid, kThirdGid));
      fbl::unique_fd fd(open((overlay_sticky + "/user_src").c_str(), O_CREAT | O_WRONLY, 0644));
      ASSERT_THAT(fd.get(), SyscallSucceeds());
    });
    ASSERT_TRUE(helper.WaitForChildren());
  }

  // `kOtherUid` cannot unlink files owned by `kThirdUid`, but can unlink its own lower files
  // (leaving mounter-owned whiteouts in the sticky upper directory).
  {
    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([&] {
      ASSERT_NO_FATAL_FAILURE(DropToOtherUser());
      EXPECT_THAT(unlink((overlay_sticky + "/third_file").c_str()), SyscallFailsWithErrno(EPERM));
      EXPECT_THAT(unlink((overlay_sticky + "/user_src").c_str()), SyscallFailsWithErrno(EPERM));
      EXPECT_THAT(unlink((overlay_sticky + "/other_file").c_str()), SyscallSucceeds());
      EXPECT_THAT(unlink((overlay_sticky + "/rename_target").c_str()), SyscallSucceeds());
    });
    ASSERT_TRUE(helper.WaitForChildren());
  }

  // `kThirdUid` can both create a new file and rename over the whiteouts in the sticky dir.
  {
    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([&] {
      ASSERT_NO_FATAL_FAILURE(DropToUser(kThirdUid, kThirdGid));
      fbl::unique_fd fd(open((overlay_sticky + "/other_file").c_str(), O_CREAT | O_WRONLY, 0644));
      ASSERT_THAT(fd.get(), SyscallSucceeds());
      EXPECT_THAT(rename((overlay_sticky + "/user_src").c_str(),
                         (overlay_sticky + "/rename_target").c_str()),
                  SyscallSucceeds());
    });
    ASSERT_TRUE(helper.WaitForChildren());
  }

  for (const std::string& base : {overlay_ + "/sticky", upper_ + "/sticky"}) {
    SCOPED_TRACE(base);
    for (const char* name : {"/other_file", "/rename_target"}) {
      struct stat st{};
      ASSERT_THAT(stat((base + name).c_str(), &st), SyscallSucceeds()) << name;
      EXPECT_EQ(st.st_uid, kThirdUid) << name;
      EXPECT_EQ(st.st_gid, kThirdGid) << name;
    }
  }
}

// Verify that modifying files in lower or upper overlay layers clears S_ISUID, S_ISGID, and
// security.capability when the caller lacks CAP_FSETID and CAP_SETFCAP, and that non-modifying
// copy-up preserves S_ISUID, S_ISGID, and security.capability.
// Regression test for https://fxbug.dev/584299369.
TEST_F(OverlayFsAccessTest, ClearPrivilegesOnModifyAcrossLayers) {
  const std::vector<std::string> kFileNames = {
      "/lower_write", "/lower_trunc", "/lower_ftrunc", "/lower_open_trunc", "/lower_falloc",
      "/upper_write", "/upper_trunc", "/upper_ftrunc", "/upper_open_trunc",
  };
  for (const auto& name : kFileNames) {
    std::string lower_path = lower_ + name;
    ASSERT_TRUE(files::WriteFile(lower_path, "initial"));
    ASSERT_THAT(chown(lower_path.c_str(), 0, kOtherGid), SyscallSucceeds());
    ASSERT_THAT(chmod(lower_path.c_str(), S_ISUID | S_ISGID | 0777), SyscallSucceeds());
    ASSERT_THAT(test_helper::SetFileCapabilitiesV2(lower_path, 1ULL << CAP_NET_RAW),
                SyscallSucceeds());
  }

  ASSERT_NO_FATAL_FAILURE(Mount());
  ASSERT_THAT(chmod(overlay_.c_str(), 0777), SyscallSucceeds());

  // Promote upper-target test files via metadata-only update (`utimensat`), and verify that
  // copy-up preserves S_ISUID, S_ISGID, gid, and `security.capability`.
  const struct timespec kTimes[2] = {{.tv_sec = 100, .tv_nsec = 0}, {.tv_sec = 200, .tv_nsec = 0}};
  for (const char* name : {"/upper_write", "/upper_trunc", "/upper_ftrunc", "/upper_open_trunc"}) {
    std::string overlay_path = overlay_ + name;
    ASSERT_THAT(utimensat(AT_FDCWD, overlay_path.c_str(), kTimes, 0), SyscallSucceeds());
    struct stat st{};
    ASSERT_THAT(stat(overlay_path.c_str(), &st), SyscallSucceeds());
    EXPECT_EQ(st.st_mode & static_cast<mode_t>(S_ISUID | S_ISGID | 0777),
              static_cast<mode_t>(S_ISUID | S_ISGID | 0777));
    EXPECT_EQ(st.st_gid, kOtherGid);
    EXPECT_THAT(getxattr(overlay_path.c_str(), "security.capability", nullptr, 0),
                SyscallSucceeds());
    EXPECT_THAT(getxattr((upper_ + name).c_str(), "security.capability", nullptr, 0),
                SyscallSucceeds());
  }

  // Modify files as an unprivileged user (lacking CAP_FSETID and CAP_SETFCAP).
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    ASSERT_NO_FATAL_FAILURE(DropToOtherUser());

    for (const char* name : {"/lower_write", "/upper_write"}) {
      fbl::unique_fd fd(open((overlay_ + name).c_str(), O_WRONLY));
      ASSERT_THAT(fd.get(), SyscallSucceeds());
      ASSERT_THAT(write(fd.get(), "x", 1), SyscallSucceedsWithValue(1));
    }

    for (const char* name : {"/lower_trunc", "/upper_trunc"}) {
      ASSERT_THAT(truncate((overlay_ + name).c_str(), 3), SyscallSucceeds());
    }

    for (const char* name : {"/lower_ftrunc", "/upper_ftrunc"}) {
      fbl::unique_fd fd(open((overlay_ + name).c_str(), O_WRONLY));
      ASSERT_THAT(fd.get(), SyscallSucceeds());
      ASSERT_THAT(ftruncate(fd.get(), 3), SyscallSucceeds());
    }

    for (const char* name : {"/lower_open_trunc", "/upper_open_trunc"}) {
      fbl::unique_fd fd(open((overlay_ + name).c_str(), O_WRONLY | O_TRUNC));
      ASSERT_THAT(fd.get(), SyscallSucceeds());
    }

    {
      fbl::unique_fd fd(open((overlay_ + "/lower_falloc").c_str(), O_WRONLY));
      ASSERT_THAT(fd.get(), SyscallSucceeds());
      ASSERT_THAT(fallocate(fd.get(), 0, 0, 16), SyscallSucceeds());
    }
  });
  ASSERT_TRUE(helper.WaitForChildren());

  for (const auto& name : kFileNames) {
    SCOPED_TRACE(name);
    for (const std::string& base : {overlay_, upper_}) {
      std::string path = base + name;
      struct stat st{};
      ASSERT_THAT(stat(path.c_str(), &st), SyscallSucceeds());
      EXPECT_EQ(st.st_mode & static_cast<mode_t>(S_ISUID | S_ISGID), 0u);
      EXPECT_THAT(getxattr(path.c_str(), "security.capability", nullptr, 0),
                  SyscallFailsWithErrno(ENODATA));
    }
  }
}

// Verify that when a caller with CAP_FSETID (and without CAP_SETFCAP) truncates an overlay file,
// S_ISUID and S_ISGID are preserved even if the mounter lacked CAP_FSETID, while
// `security.capability` is still cleared.
// Regression test for https://fxbug.dev/584299369.
TEST_F(OverlayFsAccessTest, TruncateWithCapFsetidPreservesSuidWhenMounterLacksIt) {
  if (!test_helper::HasCapabilityEffective(CAP_FSETID)) {
    GTEST_SKIP() << "Caller lacks CAP_FSETID, skipping test.";
  }

  std::string lower_path = lower_ + "/trunc_fsetid";
  ASSERT_TRUE(files::WriteFile(lower_path, "initial"));
  ASSERT_THAT(chown(lower_path.c_str(), 0, kOtherGid), SyscallSucceeds());
  ASSERT_THAT(chmod(lower_path.c_str(), S_ISUID | S_ISGID | 0777), SyscallSucceeds());
  ASSERT_THAT(test_helper::SetFileCapabilitiesV2(lower_path, 1ULL << CAP_NET_RAW),
              SyscallSucceeds());

  // Mount the overlay without `CAP_FSETID` in the mounter's credentials.
  test_helper::ForkHelper mount_helper;
  mount_helper.RunInForkedProcess([&] {
    test_helper::UnsetCapabilityEffective(CAP_FSETID);
    ASSERT_NO_FATAL_FAILURE(Mount());
  });
  ASSERT_TRUE(mount_helper.WaitForChildren());

  // Caller retains `CAP_FSETID` and drops `CAP_SETFCAP`.
  test_helper::ForkHelper trunc_helper;
  trunc_helper.RunInForkedProcess([&] {
    test_helper::UnsetCapabilityEffective(CAP_SETFCAP);
    ASSERT_THAT(truncate((overlay_ + "/trunc_fsetid").c_str(), 2), SyscallSucceeds());
  });
  ASSERT_TRUE(trunc_helper.WaitForChildren());

  for (const std::string& base : {overlay_, upper_}) {
    std::string path = base + "/trunc_fsetid";
    struct stat st{};
    ASSERT_THAT(stat(path.c_str(), &st), SyscallSucceeds());
    EXPECT_EQ(st.st_mode & static_cast<mode_t>(S_ISUID | S_ISGID),
              static_cast<mode_t>(S_ISUID | S_ISGID));
    EXPECT_EQ(st.st_gid, kOtherGid);
    EXPECT_THAT(getxattr(path.c_str(), "security.capability", nullptr, 0),
                SyscallFailsWithErrno(ENODATA));
  }
}

// Verify that `chown()` clears `S_ISUID`, `S_ISGID`, and `security.capability` across both overlay
// layers even when the caller holds `CAP_FSETID`.
// Regression test for https://fxbug.dev/584299369.
TEST_F(OverlayFsAccessTest, ChownClearsPrivilegesWithCapFsetidAcrossLayers) {
  if (!test_helper::HasCapabilityEffective(CAP_FSETID)) {
    GTEST_SKIP() << "Caller lacks CAP_FSETID, skipping test.";
  }

  const std::vector<std::string> kFileNames = {"/lower_chown", "/upper_chown"};
  for (const auto& name : kFileNames) {
    std::string lower_path = lower_ + name;
    ASSERT_TRUE(files::WriteFile(lower_path, "initial"));
    ASSERT_THAT(chown(lower_path.c_str(), 0, kOtherGid), SyscallSucceeds());
    ASSERT_THAT(chmod(lower_path.c_str(), S_ISUID | S_ISGID | 0777), SyscallSucceeds());
    ASSERT_THAT(test_helper::SetFileCapabilitiesV2(lower_path, 1ULL << CAP_NET_RAW),
                SyscallSucceeds());
  }

  ASSERT_NO_FATAL_FAILURE(Mount());

  const struct timespec kTimes[2] = {{.tv_sec = 100, .tv_nsec = 0}, {.tv_sec = 200, .tv_nsec = 0}};
  ASSERT_THAT(utimensat(AT_FDCWD, (overlay_ + "/upper_chown").c_str(), kTimes, 0),
              SyscallSucceeds());

  for (const auto& name : kFileNames) {
    SCOPED_TRACE(name);
    ASSERT_THAT(chown((overlay_ + name).c_str(), kOtherUid, -1), SyscallSucceeds());
    for (const std::string& base : {overlay_, upper_}) {
      std::string path = base + name;
      struct stat st{};
      ASSERT_THAT(stat(path.c_str(), &st), SyscallSucceeds());
      EXPECT_EQ(st.st_uid, kOtherUid);
      EXPECT_EQ(st.st_mode & static_cast<mode_t>(S_ISUID | S_ISGID), 0u);
      EXPECT_THAT(getxattr(path.c_str(), "security.capability", nullptr, 0),
                  SyscallFailsWithErrno(ENODATA));
    }
  }
}

// Verify that modifying an upper file carrying `security.capability` fails with `EPERM` when the
// mounter lacked `CAP_SETFCAP`, even if the caller holds `CAP_SETFCAP`.
TEST_F(OverlayFsAccessTest, ModifyUpperWithCapsFailsWhenMounterLacksCapSetfcap) {
  if (!test_helper::HasCapabilityEffective(CAP_SETFCAP)) {
    GTEST_SKIP() << "Caller lacks CAP_SETFCAP, skipping test.";
  }

  std::string upper_path = upper_ + "/upper_caps";
  ASSERT_TRUE(files::WriteFile(upper_path, "initial"));
  ASSERT_THAT(chmod(upper_path.c_str(), 0755), SyscallSucceeds());
  ASSERT_THAT(test_helper::SetFileCapabilitiesV2(upper_path, 1ULL << CAP_NET_RAW),
              SyscallSucceeds());

  // Mount the overlay without `CAP_SETFCAP` in the mounter's credentials.
  test_helper::ForkHelper mount_helper;
  mount_helper.RunInForkedProcess([&] {
    test_helper::UnsetCapabilityEffective(CAP_SETFCAP);
    ASSERT_NO_FATAL_FAILURE(Mount());
  });
  ASSERT_TRUE(mount_helper.WaitForChildren());

  EXPECT_THAT(truncate((overlay_ + "/upper_caps").c_str(), 2), SyscallFailsWithErrno(EPERM));

  struct stat st{};
  ASSERT_THAT(stat(upper_path.c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_size, 7);
  EXPECT_THAT(getxattr(upper_path.c_str(), "security.capability", nullptr, 0), SyscallSucceeds());
}

// Verify that `chown()` on an upper file carrying `security.capability` fails with `EPERM` when
// the mounter lacked `CAP_SETFCAP`, leaving ownership and `security.capability` unchanged.
// Regression test for https://fxbug.dev/591938580.
TEST_F(OverlayFsAccessTest, ChownUpperWithCapsFailsWhenMounterLacksCapSetfcap) {
  if (!test_helper::IsStarnix() && (!test_helper::HasCapabilityEffective(CAP_SETFCAP) ||
                                    !test_helper::HasCapabilityEffective(CAP_CHOWN))) {
    GTEST_SKIP() << "Caller lacks CAP_SETFCAP or CAP_CHOWN, skipping test.";
  }

  std::string upper_path = upper_ + "/upper_caps";
  ASSERT_TRUE(files::WriteFile(upper_path, "initial"));
  ASSERT_THAT(chmod(upper_path.c_str(), 0755), SyscallSucceeds());
  ASSERT_THAT(test_helper::SetFileCapabilitiesV2(upper_path, 1ULL << CAP_NET_RAW),
              SyscallSucceeds());

  // Mount the overlay without `CAP_SETFCAP` in the mounter's credentials.
  test_helper::ForkHelper mount_helper;
  mount_helper.RunInForkedProcess([&] {
    test_helper::UnsetCapabilityEffective(CAP_SETFCAP);
    ASSERT_NO_FATAL_FAILURE(Mount());
  });
  ASSERT_TRUE(mount_helper.WaitForChildren());

  const std::pair<uid_t, gid_t> kOwnershipChanges[] = {
      {kOtherUid, kOtherGid},
      {kOtherUid, static_cast<gid_t>(-1)},
      {static_cast<uid_t>(-1), kOtherGid},
  };
  for (const auto [uid, gid] : kOwnershipChanges) {
    EXPECT_THAT(chown((overlay_ + "/upper_caps").c_str(), uid, gid), SyscallFailsWithErrno(EPERM));
  }

  for (const std::string& base : {overlay_, upper_}) {
    std::string path = base + "/upper_caps";
    struct stat st{};
    ASSERT_THAT(stat(path.c_str(), &st), SyscallSucceeds());
    EXPECT_EQ(st.st_uid, 0u);
    EXPECT_EQ(st.st_gid, 0u);
    EXPECT_THAT(getxattr(path.c_str(), "security.capability", nullptr, 0), SyscallSucceeds());
  }
}

// Verify that `fallocate()` on an overlay file clears S_ISUID and S_ISGID when the mounter lacked
// CAP_FSETID even if the caller holds CAP_FSETID (because Linux's overlayfs `fallocate` delegates
// to the upper file under mounter credentials), and clears `security.capability`.
// Regression test for https://fxbug.dev/584299369 and https://fxbug.dev/590727934.
TEST_F(OverlayFsAccessTest, FallocateClearsSuidWhenMounterLacksCapFsetid) {
  if ((!test_helper::HasCapabilityEffective(CAP_FSETID) ||
       !test_helper::HasCapabilityEffective(CAP_SETFCAP) ||
       !test_helper::HasCapabilityEffective(CAP_CHOWN)) &&
      !test_helper::IsStarnix()) {
    GTEST_SKIP() << "Caller lacks CAP_FSETID, CAP_SETFCAP, or CAP_CHOWN, skipping test.";
  }

  std::string lower_path = lower_ + "/falloc_fsetid";
  ASSERT_TRUE(files::WriteFile(lower_path, "initial"));
  ASSERT_THAT(chown(lower_path.c_str(), 0, kOtherGid), SyscallSucceeds());
  ASSERT_THAT(chmod(lower_path.c_str(), S_ISUID | S_ISGID | 0777), SyscallSucceeds());
  ASSERT_THAT(test_helper::SetFileCapabilitiesV2(lower_path, 1ULL << CAP_NET_RAW),
              SyscallSucceeds());

  // Mount the overlay without `CAP_FSETID` in the mounter's credentials.
  test_helper::ForkHelper mount_helper;
  mount_helper.RunInForkedProcess([&] {
    test_helper::UnsetCapabilityEffective(CAP_FSETID);
    ASSERT_NO_FATAL_FAILURE(Mount());
  });
  ASSERT_TRUE(mount_helper.WaitForChildren());

  // Caller retains `CAP_FSETID` and drops `CAP_SETFCAP`.
  test_helper::ForkHelper falloc_helper;
  falloc_helper.RunInForkedProcess([&] {
    test_helper::UnsetCapabilityEffective(CAP_SETFCAP);
    fbl::unique_fd fd(open((overlay_ + "/falloc_fsetid").c_str(), O_RDWR));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
    ASSERT_THAT(fallocate(fd.get(), 0, 0, 16), SyscallSucceeds());
  });
  ASSERT_TRUE(falloc_helper.WaitForChildren());

  for (const std::string& base : {overlay_, upper_}) {
    std::string path = base + "/falloc_fsetid";
    struct stat st{};
    ASSERT_THAT(stat(path.c_str(), &st), SyscallSucceeds());
    EXPECT_EQ(st.st_size, 16);
    EXPECT_EQ(st.st_mode & static_cast<mode_t>(S_ISUID | S_ISGID), 0u);
    EXPECT_EQ(st.st_gid, kOtherGid);
    EXPECT_THAT(getxattr(path.c_str(), "security.capability", nullptr, 0),
                SyscallFailsWithErrno(ENODATA));
  }
}

// Verify that when both the mounter and caller hold CAP_FSETID (while the caller drops
// CAP_SETFCAP), `fallocate()` on an overlay file preserves S_ISUID and S_ISGID while clearing
// `security.capability`.
TEST_F(OverlayFsAccessTest, FallocatePreservesSuidWhenCallerAndMounterHoldCapFsetid) {
  if ((!test_helper::HasCapabilityEffective(CAP_FSETID) ||
       !test_helper::HasCapabilityEffective(CAP_SETFCAP) ||
       !test_helper::HasCapabilityEffective(CAP_CHOWN)) &&
      !test_helper::IsStarnix()) {
    GTEST_SKIP() << "Caller lacks CAP_FSETID, CAP_SETFCAP, or CAP_CHOWN, skipping test.";
  }

  std::string lower_path = lower_ + "/falloc_both_fsetid";
  ASSERT_TRUE(files::WriteFile(lower_path, "initial"));
  ASSERT_THAT(chown(lower_path.c_str(), 0, kOtherGid), SyscallSucceeds());
  ASSERT_THAT(chmod(lower_path.c_str(), S_ISUID | S_ISGID | 0777), SyscallSucceeds());
  ASSERT_THAT(test_helper::SetFileCapabilitiesV2(lower_path, 1ULL << CAP_NET_RAW),
              SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(Mount());

  // Caller retains `CAP_FSETID` and drops `CAP_SETFCAP`.
  test_helper::ForkHelper falloc_helper;
  falloc_helper.RunInForkedProcess([&] {
    test_helper::UnsetCapabilityEffective(CAP_SETFCAP);
    fbl::unique_fd fd(open((overlay_ + "/falloc_both_fsetid").c_str(), O_RDWR));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
    ASSERT_THAT(fallocate(fd.get(), 0, 0, 16), SyscallSucceeds());
  });
  ASSERT_TRUE(falloc_helper.WaitForChildren());

  for (const std::string& base : {overlay_, upper_}) {
    std::string path = base + "/falloc_both_fsetid";
    struct stat st{};
    ASSERT_THAT(stat(path.c_str(), &st), SyscallSucceeds());
    EXPECT_EQ(st.st_size, 16);
    EXPECT_EQ(st.st_mode & static_cast<mode_t>(S_ISUID | S_ISGID),
              static_cast<mode_t>(S_ISUID | S_ISGID));
    EXPECT_EQ(st.st_gid, kOtherGid);
    EXPECT_THAT(getxattr(path.c_str(), "security.capability", nullptr, 0),
                SyscallFailsWithErrno(ENODATA));
  }
}

// Verify that `fallocate()` on an overlay file clears S_ISUID, S_ISGID, and `security.capability`
// before delegating to the upper filesystem, so an upper `RLIMIT_FSIZE` failure still clears
// privileges while returning `EFBIG` and raising `SIGXFSZ`.
TEST_F(OverlayFsAccessTest, FallocateClearsPrivilegesBeforeUpperRlimitFsizeFailure) {
  if (!test_helper::HasCapabilityEffective(CAP_SETFCAP) && !test_helper::IsStarnix()) {
    GTEST_SKIP() << "Caller lacks CAP_SETFCAP, skipping test.";
  }

  std::string lower_path = lower_ + "/falloc_rlimit";
  ASSERT_TRUE(files::WriteFile(lower_path, "initial"));
  ASSERT_THAT(chmod(lower_path.c_str(), S_ISUID | S_ISGID | 0777), SyscallSucceeds());
  ASSERT_THAT(test_helper::SetFileCapabilitiesV2(lower_path, 1ULL << CAP_NET_RAW),
              SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(Mount());

  test_helper::ForkHelper falloc_helper;
  falloc_helper.RunInForkedProcess([&] {
    test_helper::UnsetCapabilityEffective(CAP_FSETID);
    test_helper::UnsetCapabilityEffective(CAP_SETFCAP);

    sigset_t mask;
    sigemptyset(&mask);
    sigaddset(&mask, SIGXFSZ);
    ASSERT_THAT(sigprocmask(SIG_BLOCK, &mask, nullptr), SyscallSucceeds());

    const struct rlimit fsize_limit = {.rlim_cur = 16, .rlim_max = 16};
    ASSERT_THAT(setrlimit(RLIMIT_FSIZE, &fsize_limit), SyscallSucceeds());

    fbl::unique_fd fd(open((overlay_ + "/falloc_rlimit").c_str(), O_RDWR));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
    EXPECT_THAT(fallocate(fd.get(), 0, 0, 64), SyscallFailsWithErrno(EFBIG));

    sigset_t pending;
    sigemptyset(&pending);
    ASSERT_THAT(sigpending(&pending), SyscallSucceeds());
    EXPECT_EQ(sigismember(&pending, SIGXFSZ), 1);
  });
  ASSERT_TRUE(falloc_helper.WaitForChildren());

  for (const std::string& base : {overlay_, upper_}) {
    std::string path = base + "/falloc_rlimit";
    struct stat st{};
    ASSERT_THAT(stat(path.c_str(), &st), SyscallSucceeds());
    EXPECT_EQ(st.st_size, 7);
    EXPECT_EQ(st.st_mode & static_cast<mode_t>(S_ISUID | S_ISGID), 0u);
    EXPECT_THAT(getxattr(path.c_str(), "security.capability", nullptr, 0),
                SyscallFailsWithErrno(ENODATA));
  }
}

// Verify that calling `fallocate()` on an upper file carrying `security.capability` fails with
// `EPERM` when the mounter lacked `CAP_SETFCAP`, even if the caller holds `CAP_SETFCAP`.
TEST_F(OverlayFsAccessTest, FallocateUpperWithCapsFailsWhenMounterLacksCapSetfcap) {
  if (!test_helper::HasCapabilityEffective(CAP_SETFCAP) && !test_helper::IsStarnix()) {
    GTEST_SKIP() << "Caller lacks CAP_SETFCAP, skipping test.";
  }

  std::string upper_path = upper_ + "/upper_falloc_caps";
  ASSERT_TRUE(files::WriteFile(upper_path, "initial"));
  ASSERT_THAT(chmod(upper_path.c_str(), 0755), SyscallSucceeds());
  ASSERT_THAT(test_helper::SetFileCapabilitiesV2(upper_path, 1ULL << CAP_NET_RAW),
              SyscallSucceeds());

  // Mount the overlay without `CAP_SETFCAP` in the mounter's credentials.
  test_helper::ForkHelper mount_helper;
  mount_helper.RunInForkedProcess([&] {
    test_helper::UnsetCapabilityEffective(CAP_SETFCAP);
    ASSERT_NO_FATAL_FAILURE(Mount());
  });
  ASSERT_TRUE(mount_helper.WaitForChildren());

  fbl::unique_fd fd(open((overlay_ + "/upper_falloc_caps").c_str(), O_RDWR));
  ASSERT_THAT(fd.get(), SyscallSucceeds());
  EXPECT_THAT(fallocate(fd.get(), 0, 0, 16), SyscallFailsWithErrno(EPERM));

  struct stat st{};
  ASSERT_THAT(stat(upper_path.c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_size, 7);
  EXPECT_THAT(getxattr(upper_path.c_str(), "security.capability", nullptr, 0), SyscallSucceeds());
}

// Verify that `security.capability` is honored on `execve()` for binaries in `lower_` and
// `upper_`, and that modifying a binary through the overlay revokes `security.capability` on
// subsequent `execve()`.
// Regression test for https://fxbug.dev/584299369.
TEST_F(OverlayFsAccessTest, FileCapabilitiesExecOnOverlay) {
  constexpr uint64_t kCapMask = (1ULL << CAP_NET_RAW);
  const std::string helper_binary = test_helper::GetTestResourcePath("print_helper");

  // 1. Binary in `lower_` with `security.capability` set before mount.
  ASSERT_NO_FATAL_FAILURE(StageExecutable(helper_binary, lower_ + "/lower_caps", 0755));
  ASSERT_THAT(test_helper::SetFileCapabilitiesV2(lower_ + "/lower_caps", kCapMask),
              SyscallSucceeds());

  // 2. Binary in `lower_` without capabilities, given `security.capability` via `overlay_` after
  // mount.
  ASSERT_NO_FATAL_FAILURE(StageExecutable(helper_binary, lower_ + "/upper_caps", 0755));

  // 3. Binary in `lower_` with `security.capability` that is modified (via `truncate` to the same
  // size) by an unprivileged user through `overlay_`.
  ASSERT_NO_FATAL_FAILURE(StageExecutable(helper_binary, lower_ + "/modified_caps", 0777));
  ASSERT_THAT(test_helper::SetFileCapabilitiesV2(lower_ + "/modified_caps", kCapMask),
              SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(Mount());
  ASSERT_THAT(chmod(overlay_.c_str(), 0777), SyscallSucceeds());

  ASSERT_THAT(test_helper::SetFileCapabilitiesV2(overlay_ + "/upper_caps", kCapMask),
              SyscallSucceeds());

  // Modify `/modified_caps` as an unprivileged user (truncating to its existing size so the ELF
  // binary remains valid while clearing file capabilities).
  test_helper::ForkHelper modify_helper;
  modify_helper.RunInForkedProcess([&] {
    ASSERT_NO_FATAL_FAILURE(DropToOtherUser());
    struct stat st{};
    ASSERT_THAT(stat((overlay_ + "/modified_caps").c_str(), &st), SyscallSucceeds());
    ASSERT_THAT(truncate((overlay_ + "/modified_caps").c_str(), st.st_size), SyscallSucceeds());
  });
  ASSERT_TRUE(modify_helper.WaitForChildren());

  auto run_and_expect_cap_net_raw = [&](const std::string& rel_path, bool expected_has_cap) {
    SCOPED_TRACE(rel_path);
    fbl::unique_fd fd(test_helper::MemFdCreate("caps", 0));
    ASSERT_THAT(fd.get(), SyscallSucceeds());

    std::string target = overlay_ + rel_path;
    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([&] {
      ASSERT_THAT(dup2(fd.get(), STDOUT_FILENO), SyscallSucceeds());
      ASSERT_NO_FATAL_FAILURE(DropToOtherUser());

      char* const argv[] = {
          const_cast<char*>(target.c_str()),
          const_cast<char*>("capabilities"),
          nullptr,
      };
      ASSERT_THAT(execve(target.c_str(), argv, nullptr), SyscallSucceeds());
    });
    ASSERT_TRUE(helper.WaitForChildren());

    ASSERT_THAT(lseek(fd.get(), 0, SEEK_SET), SyscallSucceeds());
    std::string content;
    ASSERT_TRUE(files::ReadFileDescriptorToString(fd.get(), &content));

    const int bit = expected_has_cap ? 1 : 0;
    const std::string expected_line = fxl::StringPrintf("\n%d,%d,%d,0,", CAP_NET_RAW, bit, bit);
    EXPECT_NE(content.find(expected_line), std::string::npos)
        << "Expected '" << expected_line << "' in capabilities output:\n"
        << content;
  };

  ASSERT_NO_FATAL_FAILURE(run_and_expect_cap_net_raw("/lower_caps", /* expected_has_cap = */ true));
  ASSERT_NO_FATAL_FAILURE(run_and_expect_cap_net_raw("/upper_caps", /* expected_has_cap = */ true));
  ASSERT_NO_FATAL_FAILURE(
      run_and_expect_cap_net_raw("/modified_caps", /* expected_has_cap = */ false));
}

// Verify that an already-open writable file descriptor on a sibling hardlink clears S_ISUID,
// S_ISGID, and `security.capability` on `write()`, `fallocate()`, and `ftruncate()` even when
// those privileges are added via the other hardlink after the descriptor was opened.
// Regression test for https://fxbug.dev/591937871.
TEST_F(OverlayFsAccessTest, HardlinkModifyClearsPrivilegesOnOpenFd) {
  enum class ModifyOp : uint8_t { Write, Fallocate, Ftruncate };
  struct TestCase {
    const char* name;
    bool in_lower;
    ModifyOp op;
  };
  const std::vector<TestCase> kCases = {
      {.name = "/lower_write", .in_lower = true, .op = ModifyOp::Write},
      {.name = "/lower_falloc", .in_lower = true, .op = ModifyOp::Fallocate},
      {.name = "/lower_ftrunc", .in_lower = true, .op = ModifyOp::Ftruncate},
      {.name = "/upper_write", .in_lower = false, .op = ModifyOp::Write},
  };

  for (const auto& tc : kCases) {
    const std::string path = (tc.in_lower ? lower_ : upper_) + tc.name;
    ASSERT_TRUE(files::WriteFile(path, "initial"));
    ASSERT_THAT(chown(path.c_str(), 0, kOtherGid), SyscallSucceeds());
    ASSERT_THAT(chmod(path.c_str(), 0666), SyscallSucceeds());
  }

  ASSERT_NO_FATAL_FAILURE(Mount());
  ASSERT_THAT(chmod(overlay_.c_str(), 0777), SyscallSucceeds());

  auto fds_opened = test_helper::MakeRendezvous();
  auto privs_applied = test_helper::MakeRendezvous();

  test_helper::ForkHelper helper;
  helper.KillChildrenOnDestroy();
  helper.RunInForkedProcess([&, opened_poker = std::move(fds_opened.poker),
                             privs_holder = std::move(privs_applied.holder)] mutable {
    ASSERT_NO_FATAL_FAILURE(DropToOtherUser());

    std::vector<fbl::unique_fd> fds;
    fds.reserve(kCases.size());
    for (const auto& tc : kCases) {
      const std::string src = overlay_ + tc.name;
      const std::string hardlink = src + "_link";
      ASSERT_THAT(link(src.c_str(), hardlink.c_str()), SyscallSucceeds()) << tc.name;
      fbl::unique_fd fd(open(hardlink.c_str(), O_WRONLY));
      ASSERT_THAT(fd.get(), SyscallSucceeds()) << tc.name;
      // Prime `HAS_NO_PRIVILEGES` / `S_NOSEC` on the sibling hardlink's node before privileges are
      // added via the original path.
      ASSERT_THAT(write(fd.get(), "a", 1), SyscallSucceedsWithValue(1)) << tc.name;
      fds.push_back(std::move(fd));
    }

    opened_poker.poke();
    privs_holder.hold();

    for (size_t i = 0; i < kCases.size(); ++i) {
      const auto& tc = kCases[i];
      const int fd = fds[i].get();
      switch (tc.op) {
        case ModifyOp::Write:
          EXPECT_THAT(write(fd, "b", 1), SyscallSucceedsWithValue(1)) << tc.name;
          break;
        case ModifyOp::Fallocate:
          EXPECT_THAT(fallocate(fd, 0, 0, 16), SyscallSucceeds()) << tc.name;
          break;
        case ModifyOp::Ftruncate:
          EXPECT_THAT(ftruncate(fd, 3), SyscallSucceeds()) << tc.name;
          break;
      }
    }
  });

  {
    auto release_child = fit::defer([&] { privs_applied.poker.poke(); });
    fds_opened.holder.hold();

    for (const auto& tc : kCases) {
      const std::string path = overlay_ + tc.name;
      ASSERT_THAT(chmod(path.c_str(), S_ISUID | S_ISGID | 0777), SyscallSucceeds()) << tc.name;
      ASSERT_THAT(test_helper::SetFileCapabilitiesV2(path, 1ULL << CAP_NET_RAW), SyscallSucceeds())
          << tc.name;
    }
  }

  ASSERT_TRUE(helper.WaitForChildren());

  for (const auto& tc : kCases) {
    SCOPED_TRACE(tc.name);
    for (const std::string& base : {overlay_, upper_}) {
      const std::string path = base + tc.name;
      struct stat st{};
      ASSERT_THAT(stat(path.c_str(), &st), SyscallSucceeds()) << path;
      EXPECT_EQ(st.st_mode & static_cast<mode_t>(S_ISUID | S_ISGID), 0u) << path;
      EXPECT_THAT(getxattr(path.c_str(), "security.capability", nullptr, 0),
                  SyscallFailsWithErrno(ENODATA))
          << path;
    }
  }
}

// Verify that `ETXTBSY` is enforced bidirectionally across overlay hardlinks and on lower-only
// binaries.
// Regression test for https://fxbug.dev/591937871.
TEST_F(OverlayFsAccessTest, HardlinkAndLowerExecEtxtbsy) {
  const std::string exit_zero_path = test_helper::GetTestResourcePath("exit_zero");
  ASSERT_NO_FATAL_FAILURE(StageExecutable(exit_zero_path, lower_ + "/lower_exec", 0755));
  ASSERT_NO_FATAL_FAILURE(StageExecutable(exit_zero_path, lower_ + "/hl_exec_a", 0755));

  ASSERT_NO_FATAL_FAILURE(Mount());

  const std::string hl_a = overlay_ + "/hl_exec_a";
  const std::string hl_b = overlay_ + "/hl_exec_b";
  ASSERT_THAT(link(hl_a.c_str(), hl_b.c_str()), SyscallSucceeds());

  auto exec_and_check_busy = [&](const std::string& exec_path, const std::string& check_path) {
    SCOPED_TRACE(exec_path + " -> " + check_path);
    struct stat st{};
    ASSERT_THAT(stat(check_path.c_str(), &st), SyscallSucceeds());

    test_helper::ForkHelper helper;
    helper.KillChildrenOnDestroy();
    pid_t pid = helper.RunInForkedProcess([&] {
      ASSERT_THAT(ptrace(PTRACE_TRACEME, 0, nullptr, nullptr), SyscallSucceeds());
      char* const argv[] = {const_cast<char*>(exec_path.c_str()), nullptr};
      execve(exec_path.c_str(), argv, nullptr);
      _exit(EXIT_FAILURE);
    });

    int status = 0;
    ASSERT_THAT(HANDLE_EINTR(waitpid(pid, &status, 0)), SyscallSucceedsWithValue(pid));
    ASSERT_TRUE(WIFSTOPPED(status)) << "status=" << status;
    ASSERT_EQ(WSTOPSIG(status), SIGTRAP);

    {
      fbl::unique_fd fd(open(check_path.c_str(), O_WRONLY));
      EXPECT_THAT(fd.get(), SyscallFailsWithErrno(ETXTBSY));
    }
    // Truncate to the existing size so the binary remains intact even if `ETXTBSY` is missed.
    EXPECT_THAT(truncate(check_path.c_str(), st.st_size), SyscallFailsWithErrno(ETXTBSY));

    ASSERT_THAT(ptrace(PTRACE_CONT, pid, nullptr, nullptr), SyscallSucceeds());
    ASSERT_TRUE(helper.WaitForChildren());

    // After the executable exits, opening for write should succeed.
    fbl::unique_fd fd(open(check_path.c_str(), O_WRONLY));
    EXPECT_THAT(fd.get(), SyscallSucceeds());
  };

  // 1. Exec on link A blocks write/truncate on sibling link B.
  ASSERT_NO_FATAL_FAILURE(exec_and_check_busy(hl_a, hl_b));

  // 2. Open for write on link B blocks exec on sibling link A.
  {
    fbl::unique_fd write_fd(open(hl_b.c_str(), O_WRONLY));
    ASSERT_THAT(write_fd.get(), SyscallSucceeds());

    // Use a distinct exit code for the expected `ETXTBSY` failure so an unexpected `execve()`
    // success running `exit_zero` (exit 0) still fails the test.
    constexpr int kExpectedEtxtbsyExitCode = 42;
    test_helper::ForkHelper helper;
    helper.ExpectExitValue(kExpectedEtxtbsyExitCode);
    helper.RunInForkedProcess([&] {
      char* const argv[] = {const_cast<char*>(hl_a.c_str()), nullptr};
      if (execve(hl_a.c_str(), argv, nullptr) == -1 && errno == ETXTBSY) {
        _exit(kExpectedEtxtbsyExitCode);
      }
      _exit(EXIT_FAILURE);
    });
    EXPECT_TRUE(helper.WaitForChildren());
  }
  {
    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([&] {
      char* const argv[] = {const_cast<char*>(hl_a.c_str()), nullptr};
      ASSERT_THAT(execve(hl_a.c_str(), argv, nullptr), SyscallSucceeds());
    });
    ASSERT_TRUE(helper.WaitForChildren());
  }

  // 3. Exec on a lower-only binary blocks write/truncate on the same overlay path.
  const std::string lower_exec = overlay_ + "/lower_exec";
  ASSERT_NO_FATAL_FAILURE(exec_and_check_busy(lower_exec, lower_exec));
}

// Verify that `flock()`, `F_OFD_SETLK`, and POSIX `F_SETLK` locks are shared across overlay
// hardlinks and persist across lower-to-upper copy-up (including when opened before `link()`).
// Regression test for https://fxbug.dev/591937871.
TEST_F(OverlayFsTest, HardlinkAndCopyUpFileLocks) {
  auto set_ofd_lock = [](int fd, int16_t type) {
    struct flock64 fl = {
        .l_type = type,
        .l_whence = SEEK_SET,
        .l_start = 0,
        .l_len = 0,
    };
#ifdef __LP64__
    constexpr int kFcntlSyscall = __NR_fcntl;
#else
    constexpr int kFcntlSyscall = __NR_fcntl64;
#endif
    return static_cast<int>(syscall(kFcntlSyscall, fd, F_OFD_SETLK, &fl));
  };

  ASSERT_TRUE(files::WriteFile(lower_ + "/copyup_lock", "lower"));
  ASSERT_NO_FATAL_FAILURE(Mount());

  // 1. Upper hardlinks share `flock`, `F_OFD_SETLK`, and cross-process POSIX `F_SETLK` locks.
  const std::string lock_a = overlay_ + "/lock_a";
  const std::string lock_b = overlay_ + "/lock_b";
  ASSERT_TRUE(files::WriteFile(lock_a, "upper"));
  ASSERT_THAT(link(lock_a.c_str(), lock_b.c_str()), SyscallSucceeds());

  {
    fbl::unique_fd fd_a(open(lock_a.c_str(), O_RDWR));
    ASSERT_THAT(fd_a.get(), SyscallSucceeds());
    fbl::unique_fd fd_b(open(lock_b.c_str(), O_RDWR));
    ASSERT_THAT(fd_b.get(), SyscallSucceeds());

    ASSERT_THAT(flock(fd_a.get(), LOCK_EX | LOCK_NB), SyscallSucceeds());
    EXPECT_THAT(flock(fd_b.get(), LOCK_EX | LOCK_NB), SyscallFailsWithErrno(EAGAIN));
    ASSERT_THAT(flock(fd_a.get(), LOCK_UN), SyscallSucceeds());
    EXPECT_THAT(flock(fd_b.get(), LOCK_EX | LOCK_NB), SyscallSucceeds());
    ASSERT_THAT(flock(fd_b.get(), LOCK_UN), SyscallSucceeds());

    ASSERT_THAT(set_ofd_lock(fd_a.get(), F_WRLCK), SyscallSucceeds());
    EXPECT_THAT(set_ofd_lock(fd_b.get(), F_WRLCK), SyscallFailsWithErrno(EAGAIN));
    ASSERT_THAT(set_ofd_lock(fd_a.get(), F_UNLCK), SyscallSucceeds());
    EXPECT_THAT(set_ofd_lock(fd_b.get(), F_WRLCK), SyscallSucceeds());
    ASSERT_THAT(set_ofd_lock(fd_b.get(), F_UNLCK), SyscallSucceeds());

    const struct flock kWriteLock = {
        .l_type = F_WRLCK,
        .l_whence = SEEK_SET,
        .l_start = 0,
        .l_len = 0,
    };
    auto locked = test_helper::MakeRendezvous();
    auto release = test_helper::MakeRendezvous();
    test_helper::ForkHelper helper;
    helper.KillChildrenOnDestroy();
    helper.RunInForkedProcess([&, locked_poker = std::move(locked.poker),
                               release_holder = std::move(release.holder)] mutable {
      fbl::unique_fd child_fd(open(lock_a.c_str(), O_RDWR));
      if (!child_fd.is_valid()) {
        _exit(EXIT_FAILURE);
      }
      struct flock fl = kWriteLock;
      if (fcntl(child_fd.get(), F_SETLK, &fl) != 0) {
        _exit(EXIT_FAILURE);
      }
      locked_poker.poke();
      release_holder.hold();
      // Exit explicitly so prior non-fatal parent failures don't mask this child's result.
      _exit(EXIT_SUCCESS);
    });

    {
      auto release_child = fit::defer([&] { release.poker.poke(); });
      locked.holder.hold();

      struct flock fl = kWriteLock;
      EXPECT_THAT(fcntl(fd_b.get(), F_SETLK, &fl), SyscallFailsWithErrno(EAGAIN));
    }
    ASSERT_TRUE(helper.WaitForChildren());

    struct flock fl = kWriteLock;
    EXPECT_THAT(fcntl(fd_b.get(), F_SETLK, &fl), SyscallSucceeds());
  }

  // 2. Locks held on a lower-only file persist across copy-up via `link()` and are visible on both
  // the original path and the new hardlink.
  const std::string copyup_a = overlay_ + "/copyup_lock";
  const std::string copyup_b = overlay_ + "/copyup_lock_link";
  {
    fbl::unique_fd fd_r(open(copyup_a.c_str(), O_RDONLY));
    ASSERT_THAT(fd_r.get(), SyscallSucceeds());
    ASSERT_THAT(flock(fd_r.get(), LOCK_SH | LOCK_NB), SyscallSucceeds());
    ASSERT_THAT(set_ofd_lock(fd_r.get(), F_RDLCK), SyscallSucceeds());

    ASSERT_THAT(link(copyup_a.c_str(), copyup_b.c_str()), SyscallSucceeds());

    fbl::unique_fd fd_w_same(open(copyup_a.c_str(), O_RDWR));
    ASSERT_THAT(fd_w_same.get(), SyscallSucceeds());
    fbl::unique_fd fd_w_link(open(copyup_b.c_str(), O_RDWR));
    ASSERT_THAT(fd_w_link.get(), SyscallSucceeds());

    EXPECT_THAT(flock(fd_w_same.get(), LOCK_EX | LOCK_NB), SyscallFailsWithErrno(EAGAIN));
    EXPECT_THAT(flock(fd_w_link.get(), LOCK_EX | LOCK_NB), SyscallFailsWithErrno(EAGAIN));
    EXPECT_THAT(set_ofd_lock(fd_w_same.get(), F_WRLCK), SyscallFailsWithErrno(EAGAIN));
    EXPECT_THAT(set_ofd_lock(fd_w_link.get(), F_WRLCK), SyscallFailsWithErrno(EAGAIN));

    fd_r.reset();
    EXPECT_THAT(flock(fd_w_link.get(), LOCK_EX | LOCK_NB), SyscallSucceeds());
    EXPECT_THAT(set_ofd_lock(fd_w_link.get(), F_WRLCK), SyscallSucceeds());
  }
}

// Verify Linux default `index=off` semantics: pre-existing lower hardlinks break on copy-up and do
// not share data or overlay inode lock state with their lower sibling.
TEST_F(OverlayFsTest, PreexistingLowerHardlinksBreakOnCopyUp) {
  const std::string lower_a = lower_ + "/lower_hl_a";
  const std::string lower_b = lower_ + "/lower_hl_b";
  ASSERT_TRUE(files::WriteFile(lower_a, "lower"));
  ASSERT_THAT(link(lower_a.c_str(), lower_b.c_str()), SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(Mount());

  fbl::unique_fd fd_b(open((overlay_ + "/lower_hl_b").c_str(), O_RDONLY));
  ASSERT_THAT(fd_b.get(), SyscallSucceeds());
  fbl::unique_fd fd_a(open((overlay_ + "/lower_hl_a").c_str(), O_RDWR | O_TRUNC));
  ASSERT_THAT(fd_a.get(), SyscallSucceeds());
  ASSERT_THAT(write(fd_a.get(), "upper", 5), SyscallSucceedsWithValue(5));
  ASSERT_THAT(flock(fd_a.get(), LOCK_EX | LOCK_NB), SyscallSucceeds());

  EXPECT_EQ(ReadOverlayFileContent("/lower_hl_a"), "upper");
  EXPECT_EQ(ReadOverlayFileContent("/lower_hl_b"), "lower");
  EXPECT_THAT(flock(fd_b.get(), LOCK_EX | LOCK_NB), SyscallSucceeds());
}

// Verify that opening a lower-layer file with `O_RDONLY | O_TRUNC` copies it up and truncates it,
// and that `mmap()` and `pread()` on the returned FD independently observe the upper copy rather
// than the untruncated lower file (plus a smoke check for `fsync()`).
TEST_F(OverlayFsTest, OpenReadOnlyTruncLowerSwitchesToUpper) {
  constexpr std::string_view kLowerContent = "lower_content_12345";
  constexpr std::string_view kUpperContent = "new_upper_data";
  ASSERT_TRUE(files::WriteFile(lower_ + "/file_mmap", kLowerContent));
  ASSERT_TRUE(files::WriteFile(lower_ + "/file_read", kLowerContent));
  ASSERT_TRUE(files::WriteFile(lower_ + "/file_sync", kLowerContent));

  ASSERT_NO_FATAL_FAILURE(Mount());

  // 1. Exercise `get_memory()` before any `read()`, `pread()`, or `fsync()` so `OverlayFile` must
  // switch to the upper copy directly in `get_memory()`.
  fbl::unique_fd mmap_fd(open((overlay_ + "/file_mmap").c_str(), O_RDONLY | O_TRUNC));
  ASSERT_THAT(mmap_fd.get(), SyscallSucceeds());

  struct stat st{};
  ASSERT_THAT(fstat(mmap_fd.get(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_size, 0);
  EXPECT_EQ(ReadFileContent(upper_ + "/file_mmap"), "");
  EXPECT_EQ(ReadFileContent(lower_ + "/file_mmap"), kLowerContent);

  ASSERT_TRUE(files::WriteFile(overlay_ + "/file_mmap", kUpperContent));

  void* mapped = mmap(nullptr, kUpperContent.size(), PROT_READ, MAP_SHARED, mmap_fd.get(), 0);
  ASSERT_NE(mapped, MAP_FAILED) << strerror(errno);
  auto unmap =
      fit::defer([&] { EXPECT_THAT(munmap(mapped, kUpperContent.size()), SyscallSucceeds()); });
  EXPECT_EQ(std::string_view(static_cast<const char*>(mapped), kUpperContent.size()),
            kUpperContent);

  // 2. Exercise `read()` on a separate `O_RDONLY | O_TRUNC` FD before any `mmap()` or `fsync()`.
  fbl::unique_fd read_fd(open((overlay_ + "/file_read").c_str(), O_RDONLY | O_TRUNC));
  ASSERT_THAT(read_fd.get(), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(overlay_ + "/file_read", kUpperContent));

  char buf[32] = {};
  ssize_t n = pread(read_fd.get(), buf, sizeof(buf), 0);
  ASSERT_THAT(n, SyscallSucceedsWithValue(static_cast<ssize_t>(kUpperContent.size())));
  EXPECT_EQ(std::string_view(buf, static_cast<size_t>(n)), kUpperContent);

  // 3. Smoke-check `sync()` on a separate `O_RDONLY | O_TRUNC` FD before any `read()` or `mmap()`.
  fbl::unique_fd sync_fd(open((overlay_ + "/file_sync").c_str(), O_RDONLY | O_TRUNC));
  ASSERT_THAT(sync_fd.get(), SyscallSucceeds());
  EXPECT_THAT(fsync(sync_fd.get()), SyscallSucceeds());
}

// Verify that copying up a lower regular file or symlink via `utimensat(..., UTIME_OMIT, ...)` or
// `chmod()` preserves `lower`'s omitted `atime`/`mtime`, and that nested child copy-ups preserve
// the parent directory's `atime`/`mtime`.
TEST_F(OverlayFsTest, CopyUpPreservesOmittedLowerTimestamps) {
  constexpr struct timespec kLowerAtime = {.tv_sec = 10, .tv_nsec = 123};
  constexpr struct timespec kLowerMtime = {.tv_sec = 20, .tv_nsec = 456};
  const struct timespec kLowerTimes[2] = {kLowerAtime, kLowerMtime};

  std::string lower_utimens = lower_ + "/lower_utimens";
  ASSERT_TRUE(files::WriteFile(lower_utimens, "lower_payload"));
  ASSERT_THAT(utimensat(AT_FDCWD, lower_utimens.c_str(), kLowerTimes, 0), SyscallSucceeds());

  std::string lower_chmod = lower_ + "/lower_chmod";
  ASSERT_TRUE(files::WriteFile(lower_chmod, "lower_payload"));
  ASSERT_THAT(utimensat(AT_FDCWD, lower_chmod.c_str(), kLowerTimes, 0), SyscallSucceeds());

  std::string lower_symlink = lower_ + "/lower_symlink";
  ASSERT_THAT(symlink("symlink_target", lower_symlink.c_str()), SyscallSucceeds());
  ASSERT_THAT(utimensat(AT_FDCWD, lower_symlink.c_str(), kLowerTimes, AT_SYMLINK_NOFOLLOW),
              SyscallSucceeds());

  constexpr struct timespec kParentAtime = {.tv_sec = 50, .tv_nsec = 111};
  constexpr struct timespec kParentMtime = {.tv_sec = 60, .tv_nsec = 222};
  const struct timespec kParentTimes[2] = {kParentAtime, kParentMtime};
  std::string lower_parent = lower_ + "/parent_dir";
  ASSERT_THAT(mkdir(lower_parent.c_str(), 0755), SyscallSucceeds());
  for (const char* child_name : {"child1", "child2"}) {
    std::string lower_child = lower_parent + "/" + child_name;
    ASSERT_TRUE(files::WriteFile(lower_child, "nested_payload"));
    ASSERT_THAT(utimensat(AT_FDCWD, lower_child.c_str(), kLowerTimes, 0), SyscallSucceeds());
  }
  ASSERT_THAT(utimensat(AT_FDCWD, lower_parent.c_str(), kParentTimes, 0), SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(Mount());

  auto expect_times = [](const std::string& path, const struct timespec& expected_atime,
                         const struct timespec& expected_mtime) {
    SCOPED_TRACE(path);
    struct stat st{};
    ASSERT_THAT(lstat(path.c_str(), &st), SyscallSucceeds());
    EXPECT_EQ(std::tie(st.st_atim.tv_sec, st.st_atim.tv_nsec),
              std::tie(expected_atime.tv_sec, expected_atime.tv_nsec));
    EXPECT_EQ(std::tie(st.st_mtim.tv_sec, st.st_mtim.tv_nsec),
              std::tie(expected_mtime.tv_sec, expected_mtime.tv_nsec));
  };

  // 1. `utimensat(UTIME_OMIT, new_mtime)` on a lower regular file preserves `lower`'s `atime`.
  constexpr struct timespec kNewMtime = {.tv_sec = 30, .tv_nsec = 789};
  const struct timespec kOmitAtimeUpdate[2] = {{.tv_sec = 0, .tv_nsec = UTIME_OMIT}, kNewMtime};
  ASSERT_THAT(utimensat(AT_FDCWD, (overlay_ + "/lower_utimens").c_str(), kOmitAtimeUpdate, 0),
              SyscallSucceeds());
  for (const std::string& path : {overlay_ + "/lower_utimens", upper_ + "/lower_utimens"}) {
    expect_times(path, kLowerAtime, kNewMtime);
  }

  // 2. `chmod()` copying up a lower regular file preserves both `lower`'s `atime` and `mtime`.
  ASSERT_THAT(chmod((overlay_ + "/lower_chmod").c_str(), 0600), SyscallSucceeds());
  for (const std::string& path : {overlay_ + "/lower_chmod", upper_ + "/lower_chmod"}) {
    expect_times(path, kLowerAtime, kLowerMtime);
  }

  // 3. `utimensat(..., AT_SYMLINK_NOFOLLOW)` copying up a lower symlink preserves `lower`'s
  // omitted `atime`.
  constexpr struct timespec kNewSymlinkMtime = {.tv_sec = 40, .tv_nsec = 999};
  const struct timespec kOmitSymlinkAtime[2] = {
      {.tv_sec = 0, .tv_nsec = UTIME_OMIT},
      kNewSymlinkMtime,
  };
  ASSERT_THAT(utimensat(AT_FDCWD, (overlay_ + "/lower_symlink").c_str(), kOmitSymlinkAtime,
                        AT_SYMLINK_NOFOLLOW),
              SyscallSucceeds());
  for (const std::string& path : {overlay_ + "/lower_symlink", upper_ + "/lower_symlink"}) {
    expect_times(path, kLowerAtime, kNewSymlinkMtime);
  }

  // 4. Copying up children inside a lower directory preserves both the newly copied-up (`child1`)
  // and already-upper (`child2`) parent directory's `atime`/`mtime`.
  for (const char* child_name : {"child1", "child2"}) {
    SCOPED_TRACE(child_name);
    std::string overlay_child = overlay_ + "/parent_dir/" + child_name;
    ASSERT_THAT(chmod(overlay_child.c_str(), 0600), SyscallSucceeds());
    for (const std::string& path : {overlay_ + "/parent_dir", upper_ + "/parent_dir"}) {
      expect_times(path, kParentAtime, kParentMtime);
    }
    for (const std::string& path : {overlay_child, upper_ + "/parent_dir/" + child_name}) {
      expect_times(path, kLowerAtime, kLowerMtime);
    }
  }
}

// Verify that `read()` on an upper-backed overlay file updates `atime` and preserves it across
// `statx(..., AT_STATX_DONT_SYNC)`, `fallocate()`, syncing `stat()`, and close, while reading a
// lower-only file leaves `atime` unchanged across refresh and copy-up until a post-copy-up
// `pread()` on the already-open FD updates `atime` on both overlay and `upper`.
TEST_F(OverlayFsTest, ReadAtimePreservedAcrossStatxDontSyncAndRefresh) {
  constexpr struct timespec kOldAtime = {.tv_sec = 1, .tv_nsec = 0};
  constexpr struct timespec kOldMtime = {.tv_sec = 2, .tv_nsec = 0};
  const struct timespec kOldTimes[2] = {kOldAtime, kOldMtime};
  auto atime_tuple = [](const auto& ts) {
    return std::pair<int64_t, int64_t>(ts.tv_sec, ts.tv_nsec);
  };

  ASSERT_TRUE(files::WriteFile(upper_ + "/upper_file", "hello"));
  ASSERT_TRUE(files::WriteFile(lower_ + "/lower_file", "world"));
  ASSERT_THAT(utimensat(AT_FDCWD, (lower_ + "/lower_file").c_str(), kOldTimes, 0),
              SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(Mount());

  // 1. Upper-backed overlay file: `read()` updates `atime`, preserved across `AT_STATX_DONT_SYNC`,
  // `fallocate()`, and syncing `stat()` on both the overlay and upper layers.
  std::string upper_overlay_path = overlay_ + "/upper_file";
  ASSERT_THAT(utimensat(AT_FDCWD, upper_overlay_path.c_str(), kOldTimes, 0), SyscallSucceeds());
  {
    fbl::unique_fd fd(open(upper_overlay_path.c_str(), O_RDWR));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);
    char buf[16] = {};
    ASSERT_THAT(read(fd.get(), buf, sizeof(buf)), SyscallSucceedsWithValue(5));

    struct statx stx_dont_sync = {};
    ASSERT_THAT(syscall(SYS_statx, AT_FDCWD, upper_overlay_path.c_str(), AT_STATX_DONT_SYNC,
                        STATX_BASIC_STATS, &stx_dont_sync),
                SyscallSucceeds());
    EXPECT_GT(atime_tuple(stx_dont_sync.stx_atime), atime_tuple(kOldAtime));

    ASSERT_THAT(fallocate(fd.get(), 0, 0, 4096), SyscallSucceeds());

    struct stat after_sync{};
    struct stat upper_after{};
    ASSERT_THAT(stat(upper_overlay_path.c_str(), &after_sync), SyscallSucceeds());
    ASSERT_THAT(stat((upper_ + "/upper_file").c_str(), &upper_after), SyscallSucceeds());
    EXPECT_EQ(after_sync.st_size, 4096);
    EXPECT_EQ(atime_tuple(after_sync.st_atim), atime_tuple(stx_dont_sync.stx_atime));
    EXPECT_EQ(atime_tuple(upper_after.st_atim), atime_tuple(after_sync.st_atim));
  }

  // Closing the only open FD after `read()` (without an intervening `stat()`) leaves the
  // read-updated `atime` visible on `upper`.
  ASSERT_THAT(utimensat(AT_FDCWD, upper_overlay_path.c_str(), kOldTimes, 0), SyscallSucceeds());
  {
    fbl::unique_fd fd(open(upper_overlay_path.c_str(), O_RDONLY));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);
    char buf[16] = {};
    ASSERT_THAT(read(fd.get(), buf, sizeof(buf)),
                SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(buf))));
  }
  struct stat upper_after_close{};
  ASSERT_THAT(stat((upper_ + "/upper_file").c_str(), &upper_after_close), SyscallSucceeds());
  EXPECT_GT(atime_tuple(upper_after_close.st_atim), atime_tuple(kOldAtime));

  // 2. Lower-only overlay file: matching Linux overlayfs, `read()` leaves `atime` unchanged across
  // `AT_STATX_DONT_SYNC`, syncing `stat()`, and `chmod()` copy-up without copying up on read.
  // Once copied up, a subsequent `pread(..., 0)` on the same already-open `O_RDONLY` fd advances
  // `atime` on both the overlay and `upper`.
  std::string lower_overlay_path = overlay_ + "/lower_file";
  {
    fbl::unique_fd fd(open(lower_overlay_path.c_str(), O_RDONLY));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);
    char buf[16] = {};
    ASSERT_THAT(read(fd.get(), buf, sizeof(buf)), SyscallSucceedsWithValue(5));

    struct statx lower_stx_dont_sync = {};
    ASSERT_THAT(syscall(SYS_statx, AT_FDCWD, lower_overlay_path.c_str(), AT_STATX_DONT_SYNC,
                        STATX_BASIC_STATS, &lower_stx_dont_sync),
                SyscallSucceeds());
    EXPECT_EQ(atime_tuple(lower_stx_dont_sync.stx_atime), atime_tuple(kOldAtime));

    struct stat lower_after_sync{};
    ASSERT_THAT(stat(lower_overlay_path.c_str(), &lower_after_sync), SyscallSucceeds());
    EXPECT_EQ(atime_tuple(lower_after_sync.st_atim), atime_tuple(kOldAtime));
    struct stat missing_upper{};
    EXPECT_THAT(stat((upper_ + "/lower_file").c_str(), &missing_upper),
                SyscallFailsWithErrno(ENOENT));

    ASSERT_THAT(chmod(lower_overlay_path.c_str(), 0600), SyscallSucceeds());
    for (const std::string& path : {lower_overlay_path, upper_ + "/lower_file"}) {
      SCOPED_TRACE(path + " after copy-up");
      struct stat st{};
      ASSERT_THAT(stat(path.c_str(), &st), SyscallSucceeds());
      EXPECT_EQ(atime_tuple(st.st_atim), atime_tuple(kOldAtime));
    }

    ASSERT_THAT(pread(fd.get(), buf, sizeof(buf), 0), SyscallSucceedsWithValue(5));
    struct stat overlay_after_pread{};
    struct stat upper_after_pread{};
    ASSERT_THAT(stat(lower_overlay_path.c_str(), &overlay_after_pread), SyscallSucceeds());
    ASSERT_THAT(stat((upper_ + "/lower_file").c_str(), &upper_after_pread), SyscallSucceeds());
    EXPECT_GT(atime_tuple(overlay_after_pread.st_atim), atime_tuple(kOldAtime));
    EXPECT_EQ(atime_tuple(upper_after_pread.st_atim), atime_tuple(overlay_after_pread.st_atim));
  }
}

// Verify that a no-op `chown()` stripping `security.capability` on OverlayFs advances `st_ctim`
// and persists the updated `st_ctim` across subsequent `stat()` refreshes for both existing upper
// files and lower-layer files copied up on removal.
TEST_F(OverlayFsTest, NoOpChownClearingCapsAdvancesCtime) {
  if (!test_helper::IsStarnix() && !test_helper::HasCapabilityEffective(CAP_SETFCAP)) {
    GTEST_SKIP() << "Caller lacks CAP_SETFCAP, skipping test.";
  }

  std::string upper_staged = upper_ + "/upper_caps";
  ASSERT_TRUE(files::WriteFile(upper_staged, "upper"));
  ASSERT_THAT(chmod(upper_staged.c_str(), 0755), SyscallSucceeds());

  std::string lower_staged = lower_ + "/lower_caps";
  ASSERT_TRUE(files::WriteFile(lower_staged, "lower"));
  ASSERT_THAT(chmod(lower_staged.c_str(), 0755), SyscallSucceeds());
  ASSERT_THAT(test_helper::SetFileCapabilitiesV2(lower_staged, 1ULL << CAP_NET_RAW),
              SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(Mount());

  auto verify_noop_chown_clears_caps_and_advances_ctime = [&](const std::string& name) {
    SCOPED_TRACE(name);
    std::string overlay_path = overlay_ + "/" + name;
    std::string upper_path = upper_ + "/" + name;

    struct stat before{};
    ASSERT_THAT(stat(overlay_path.c_str(), &before), SyscallSucceeds());
    ASSERT_TRUE(test_helper::WaitForCtimeTick(before.st_ctim));

    ASSERT_THAT(chown(overlay_path.c_str(), before.st_uid, static_cast<gid_t>(-1)),
                SyscallSucceeds());
    EXPECT_THAT(getxattr(overlay_path.c_str(), "security.capability", nullptr, 0),
                SyscallFailsWithErrno(ENODATA));

    struct stat after1{};
    struct stat after2{};
    struct stat upper_after{};
    ASSERT_THAT(stat(overlay_path.c_str(), &after1), SyscallSucceeds());
    ASSERT_THAT(stat(overlay_path.c_str(), &after2), SyscallSucceeds());
    ASSERT_THAT(stat(upper_path.c_str(), &upper_after), SyscallSucceeds());

    EXPECT_GT(std::tie(after1.st_ctim.tv_sec, after1.st_ctim.tv_nsec),
              std::tie(before.st_ctim.tv_sec, before.st_ctim.tv_nsec));
    EXPECT_EQ(std::tie(after2.st_ctim.tv_sec, after2.st_ctim.tv_nsec),
              std::tie(after1.st_ctim.tv_sec, after1.st_ctim.tv_nsec));
    EXPECT_EQ(std::tie(upper_after.st_ctim.tv_sec, upper_after.st_ctim.tv_nsec),
              std::tie(after1.st_ctim.tv_sec, after1.st_ctim.tv_nsec));
  };

  // 1. Existing upper file carrying `security.capability`.
  ASSERT_THAT(test_helper::SetFileCapabilitiesV2(overlay_ + "/upper_caps", 1ULL << CAP_NET_RAW),
              SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(verify_noop_chown_clears_caps_and_advances_ctime("upper_caps"));

  // 2. Lower-layer file carrying `security.capability` with no upper entry yet.
  struct stat missing_upper{};
  ASSERT_THAT(stat((upper_ + "/lower_caps").c_str(), &missing_upper),
              SyscallFailsWithErrno(ENOENT));
  ASSERT_NO_FATAL_FAILURE(verify_noop_chown_clears_caps_and_advances_ctime("lower_caps"));
  EXPECT_THAT(getxattr(lower_staged.c_str(), "security.capability", nullptr, 0), SyscallSucceeds());
}

// Verify that a failing `fallocate()` exceeding `RLIMIT_FSIZE` on an overlay file carrying
// `security.capability` (without `S_ISUID`/`S_ISGID`) still advances `st_ctim` on both overlay
// and upper (matching across `stat()` refreshes) while leaving `st_mtim` unchanged.
TEST_F(OverlayFsTest, FallocateRlimitFsizeFailureClearingCapsAdvancesCtime) {
  if (!test_helper::IsStarnix() && !test_helper::HasCapabilityEffective(CAP_SETFCAP)) {
    GTEST_SKIP() << "Caller lacks CAP_SETFCAP, skipping test.";
  }

  std::string upper_staged = upper_ + "/falloc_caps";
  ASSERT_TRUE(files::WriteFile(upper_staged, "initial"));
  ASSERT_THAT(chmod(upper_staged.c_str(), 0755), SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(Mount());

  std::string overlay_path = overlay_ + "/falloc_caps";
  std::string upper_path = upper_ + "/falloc_caps";
  ASSERT_THAT(test_helper::SetFileCapabilitiesV2(overlay_path, 1ULL << CAP_NET_RAW),
              SyscallSucceeds());

  struct stat before{};
  ASSERT_THAT(stat(overlay_path.c_str(), &before), SyscallSucceeds());
  ASSERT_TRUE(test_helper::WaitForCtimeTick(before.st_ctim));

  test_helper::ForkHelper falloc_helper;
  falloc_helper.RunInForkedProcess([&] {
    sigset_t mask;
    sigemptyset(&mask);
    sigaddset(&mask, SIGXFSZ);
    ASSERT_THAT(sigprocmask(SIG_BLOCK, &mask, nullptr), SyscallSucceeds());

    const struct rlimit fsize_limit = {.rlim_cur = 16, .rlim_max = 16};
    ASSERT_THAT(setrlimit(RLIMIT_FSIZE, &fsize_limit), SyscallSucceeds());

    fbl::unique_fd fd(open(overlay_path.c_str(), O_RDWR));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
    EXPECT_THAT(fallocate(fd.get(), 0, 0, 64), SyscallFailsWithErrno(EFBIG));

    sigset_t pending;
    sigemptyset(&pending);
    ASSERT_THAT(sigpending(&pending), SyscallSucceeds());
    EXPECT_EQ(sigismember(&pending, SIGXFSZ), 1);
  });
  ASSERT_TRUE(falloc_helper.WaitForChildren());

  EXPECT_THAT(getxattr(overlay_path.c_str(), "security.capability", nullptr, 0),
              SyscallFailsWithErrno(ENODATA));

  struct stat after1{};
  struct stat after2{};
  struct stat upper_after{};
  ASSERT_THAT(stat(overlay_path.c_str(), &after1), SyscallSucceeds());
  ASSERT_THAT(stat(overlay_path.c_str(), &after2), SyscallSucceeds());
  ASSERT_THAT(stat(upper_path.c_str(), &upper_after), SyscallSucceeds());

  EXPECT_EQ(after1.st_size, 7);
  EXPECT_EQ(upper_after.st_size, 7);
  EXPECT_GT(std::tie(after1.st_ctim.tv_sec, after1.st_ctim.tv_nsec),
            std::tie(before.st_ctim.tv_sec, before.st_ctim.tv_nsec));
  EXPECT_EQ(std::tie(after2.st_ctim.tv_sec, after2.st_ctim.tv_nsec),
            std::tie(after1.st_ctim.tv_sec, after1.st_ctim.tv_nsec));
  EXPECT_EQ(std::tie(upper_after.st_ctim.tv_sec, upper_after.st_ctim.tv_nsec),
            std::tie(after1.st_ctim.tv_sec, after1.st_ctim.tv_nsec));
  EXPECT_EQ(std::tie(after1.st_mtim.tv_sec, after1.st_mtim.tv_nsec),
            std::tie(before.st_mtim.tv_sec, before.st_mtim.tv_nsec));
  EXPECT_EQ(std::tie(upper_after.st_mtim.tv_sec, upper_after.st_mtim.tv_nsec),
            std::tie(before.st_mtim.tv_sec, before.st_mtim.tv_nsec));
}

// Verify direct `setxattr`/`fsetxattr`/`lsetxattr` and `removexattr`/`fremovexattr`/`lremovexattr`
// on OverlayFs advance `st_ctim` (persisting across subsequent `stat()` refreshes and matching
// upper) while leaving `st_mtim` unchanged, and leave `st_ctim` unchanged on error.
TEST_F(OverlayFsTest, SetAndRemoveXattrUpdateCtimeNotMtime) {
  ASSERT_TRUE(files::WriteFile(upper_ + "/upper_xattr", "upper"));
  ASSERT_TRUE(files::WriteFile(lower_ + "/lower_xattr", "lower"));
  ASSERT_THAT(symlink("lower_xattr", (lower_ + "/lower_symlink").c_str()), SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(Mount());

  constexpr char kAttr[] = "user.overlay_ctime";
  std::string upper_overlay_path = overlay_ + "/upper_xattr";
  std::string upper_backing_path = upper_ + "/upper_xattr";
  fbl::unique_fd fd(open(upper_overlay_path.c_str(), O_RDWR));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);

  struct XattrSyscallVariant {
    const char* name;
    std::function<int(const char*, const void*, size_t, int)> set_fn;
    std::function<int(const char*)> remove_fn;
  };
  const XattrSyscallVariant variants[] = {
      {
          .name = "setxattr",
          .set_fn = [&](const char* name, const void* value, size_t size, int flags) {
            return setxattr(upper_overlay_path.c_str(), name, value, size, flags);
          },
          .remove_fn = [&](const char* name) {
            return removexattr(upper_overlay_path.c_str(), name);
          },
      },
      {
          .name = "fsetxattr",
          .set_fn = [&](const char* name, const void* value, size_t size, int flags) {
            return fsetxattr(fd.get(), name, value, size, flags);
          },
          .remove_fn = [&](const char* name) { return fremovexattr(fd.get(), name); },
      },
      {
          .name = "lsetxattr",
          .set_fn = [&](const char* name, const void* value, size_t size, int flags) {
            return lsetxattr(upper_overlay_path.c_str(), name, value, size, flags);
          },
          .remove_fn = [&](const char* name) {
            return lremovexattr(upper_overlay_path.c_str(), name);
          },
      },
  };

  for (const auto& variant : variants) {
    ASSERT_NO_FATAL_FAILURE(
        ExpectXattrCtimeUpdate(upper_overlay_path, upper_backing_path,
                               std::string(variant.name) + " XATTR_REPLACE missing", false, [&] {
                                 EXPECT_THAT(variant.set_fn(kAttr, "v1", 2, XATTR_REPLACE),
                                             SyscallFailsWithErrno(ENODATA));
                               }));
    ASSERT_NO_FATAL_FAILURE(ExpectXattrCtimeUpdate(
        upper_overlay_path, upper_backing_path, std::string(variant.name) + " remove missing",
        false, [&] { EXPECT_THAT(variant.remove_fn(kAttr), SyscallFailsWithErrno(ENODATA)); }));
    ASSERT_NO_FATAL_FAILURE(ExpectXattrCtimeUpdate(
        upper_overlay_path, upper_backing_path, std::string(variant.name) + " create", true,
        [&] { ASSERT_THAT(variant.set_fn(kAttr, "v1", 2, XATTR_CREATE), SyscallSucceeds()); }));
    ASSERT_NO_FATAL_FAILURE(ExpectXattrCtimeUpdate(
        upper_overlay_path, upper_backing_path,
        std::string(variant.name) + " XATTR_CREATE existing", false, [&] {
          EXPECT_THAT(variant.set_fn(kAttr, "v2", 2, XATTR_CREATE), SyscallFailsWithErrno(EEXIST));
        }));
    ASSERT_NO_FATAL_FAILURE(ExpectXattrCtimeUpdate(
        upper_overlay_path, upper_backing_path, std::string(variant.name) + " replace", true,
        [&] { ASSERT_THAT(variant.set_fn(kAttr, "v2", 2, XATTR_REPLACE), SyscallSucceeds()); }));
    ASSERT_NO_FATAL_FAILURE(ExpectXattrCtimeUpdate(
        upper_overlay_path, upper_backing_path, std::string(variant.name) + " remove", true,
        [&] { ASSERT_THAT(variant.remove_fn(kAttr), SyscallSucceeds()); }));
  }

  // Direct `setxattr` copying up a lower-layer file advances `st_ctim` (matching upper and
  // persisting across repeat `stat()`) while preserving `st_mtim` on both layers.
  std::string lower_overlay_path = overlay_ + "/lower_xattr";
  std::string lower_upper_path = upper_ + "/lower_xattr";
  ASSERT_NO_FATAL_FAILURE(ExpectXattrCtimeUpdate(
      lower_overlay_path, lower_upper_path, "lower file setxattr copy-up", true, [&] {
        ASSERT_THAT(setxattr(lower_overlay_path.c_str(), kAttr, "v5", 2, XATTR_CREATE),
                    SyscallSucceeds());
      }));

  // `lsetxattr` / `lremovexattr` on a lower-layer symlink copies up the symlink and advances its
  // `st_ctim` on both overlay and upper without changing `st_mtim` or modifying lower.
  constexpr char kSymlinkAttr[] = "trusted.overlay_symlink_ctime";
  std::string lower_symlink_overlay = overlay_ + "/lower_symlink";
  std::string lower_symlink_upper = upper_ + "/lower_symlink";
  struct stat missing_upper_symlink{};
  ASSERT_THAT(lstat(lower_symlink_upper.c_str(), &missing_upper_symlink),
              SyscallFailsWithErrno(ENOENT));
  ASSERT_NO_FATAL_FAILURE(ExpectXattrCtimeUpdate(
      lower_symlink_overlay, lower_symlink_upper, "lower symlink lsetxattr copy-up", true,
      [&] {
        ASSERT_THAT(lsetxattr(lower_symlink_overlay.c_str(), kSymlinkAttr, "sv1", 3, XATTR_CREATE),
                    SyscallSucceeds());
      },
      /*follow_links=*/false));
  ASSERT_NO_FATAL_FAILURE(ExpectXattrCtimeUpdate(
      lower_symlink_overlay, lower_symlink_upper, "lower symlink lremovexattr", true,
      [&] {
        ASSERT_THAT(lremovexattr(lower_symlink_overlay.c_str(), kSymlinkAttr), SyscallSucceeds());
      },
      /*follow_links=*/false));
  EXPECT_THAT(lgetxattr((lower_ + "/lower_symlink").c_str(), kSymlinkAttr, nullptr, 0),
              SyscallFailsWithErrno(ENODATA));
}

TEST_F(OverlayFsTest, ReadImpliesExecAndSmapsNoExec) {
  const size_t page_size = static_cast<size_t>(sysconf(_SC_PAGESIZE));

  auto lower_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMount::Mount("tmpfs", lower_, "tmpfs", MS_NOEXEC));
  auto upper_base_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMount::Mount("tmpfs", upper_base_, "tmpfs"));
  ASSERT_NO_FATAL_FAILURE(InitUpperDirs());

  std::string lower_file = lower_ + "/exec_file";
  {
    fbl::unique_fd rw_fd(open(lower_file.c_str(), O_CREAT | O_RDWR, 0755));
    ASSERT_TRUE(rw_fd.is_valid()) << strerror(errno);
    ASSERT_THAT(ftruncate(rw_fd.get(), static_cast<off_t>(page_size)), SyscallSucceeds());
  }

  // Mount `overlay_` without `MS_NOEXEC` over an `MS_NOEXEC` lowerdir, plus a second overlay
  // mounted with `MS_NOEXEC`.
  ASSERT_NO_FATAL_FAILURE(Mount());

  std::string overlay_noexec = temp_dir_.path() + "/overlay_noexec";
  std::string upper_noexec = upper_base_ + "/upper_noexec";
  ASSERT_THAT(mkdir(upper_noexec.c_str(), 0700), SyscallSucceeds());
  std::string work_noexec = upper_base_ + "/work_noexec";
  ASSERT_THAT(mkdir(work_noexec.c_str(), 0700), SyscallSucceeds());
  std::string noexec_options =
      fxl::StringPrintf("lowerdir=%s,upperdir=%s,workdir=%s", lower_.c_str(), upper_noexec.c_str(),
                        work_noexec.c_str());
  auto overlay_noexec_mount =
      ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMount::CreateDirAndMount(
          "overlay", overlay_noexec, "overlay", MS_NOEXEC, noexec_options.c_str()));

  auto find_smaps = [](void* addr) -> std::optional<test_helper::MemoryMappingExt> {
    std::string smaps;
    if (!files::ReadFileToString("/proc/self/smaps", &smaps)) {
      return std::nullopt;
    }
    return test_helper::find_memory_mapping_ext(reinterpret_cast<uintptr_t>(addr), smaps);
  };

  auto with_read_implies_exec = [] {
    int orig_pers = personality(0xffffffff);
    EXPECT_THAT(orig_pers, SyscallSucceeds());
    if (orig_pers != -1) {
      EXPECT_THAT(personality(static_cast<unsigned long>(orig_pers) | READ_IMPLIES_EXEC),
                  SyscallSucceeds());
    }
    return fit::defer([orig_pers] {
      if (orig_pers != -1) {
        EXPECT_THAT(personality(static_cast<unsigned long>(orig_pers)), SyscallSucceeds());
      }
    });
  };

  // 1. An exec-capable overlay over an `MS_NOEXEC` lowerdir still permits executable mappings and
  // `READ_IMPLIES_EXEC` (`r-xs`, `me`), matching Linux overlayfs semantics.
  {
    fbl::unique_fd fd(open((overlay_ + "/exec_file").c_str(), O_RDONLY));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);

    auto exec_map = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
        nullptr, page_size, PROT_READ | PROT_EXEC, MAP_SHARED, fd.get(), 0));
    auto exec_smaps = find_smaps(exec_map.mapping());
    ASSERT_TRUE(exec_smaps.has_value());
    EXPECT_EQ(exec_smaps->perms, "r-xs");
    EXPECT_TRUE(exec_smaps->ContainsFlag("me"));

    auto restore_pers = with_read_implies_exec();
    auto rie_map = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ, MAP_SHARED, fd.get(), 0));
    auto rie_smaps = find_smaps(rie_map.mapping());
    ASSERT_TRUE(rie_smaps.has_value());
    EXPECT_EQ(rie_smaps->perms, "r-xs");
    EXPECT_TRUE(rie_smaps->ContainsFlag("me"));
  }

  // 2. An `MS_NOEXEC` overlay rejects `PROT_EXEC` with `EPERM`, omits `me` in `/proc/self/smaps`,
  // rejects `mprotect(PROT_READ | PROT_EXEC)` with `EACCES`, and suppresses `READ_IMPLIES_EXEC`.
  {
    fbl::unique_fd fd(open((overlay_noexec + "/exec_file").c_str(), O_RDONLY));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);

    for (int flags : {MAP_SHARED, MAP_PRIVATE}) {
      SCOPED_TRACE(flags == MAP_SHARED ? "MAP_SHARED" : "MAP_PRIVATE");
      EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ | PROT_EXEC, flags,
                                                fd.get(), 0),
                  SyscallResultIsErrno(EPERM));

      auto ro_map = ASSERT_RESULT_SUCCESS_AND_RETURN(
          test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ, flags, fd.get(), 0));
      auto ro_smaps = find_smaps(ro_map.mapping());
      ASSERT_TRUE(ro_smaps.has_value());
      EXPECT_FALSE(ro_smaps->ContainsFlag("me"));
      EXPECT_THAT(mprotect(ro_map.mapping(), page_size, PROT_READ | PROT_EXEC),
                  SyscallFailsWithErrno(EACCES));
    }

    auto restore_pers = with_read_implies_exec();
    auto rie_map = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ, MAP_SHARED, fd.get(), 0));
    auto rie_smaps = find_smaps(rie_map.mapping());
    ASSERT_TRUE(rie_smaps.has_value());
    EXPECT_EQ(rie_smaps->perms, "r--s");
    EXPECT_FALSE(rie_smaps->ContainsFlag("me"));
  }
}

class OverlayFsPosixAclTest : public OverlayFsTest {
 protected:
  void SetUp() override {
    ASSERT_NO_FATAL_FAILURE(OverlayFsTest::SetUp());
    if (IsSkipped()) {
      ASSERT_FALSE(test_helper::IsStarnix()) << "Starnix syscall test must run with CAP_SYS_ADMIN.";
      return;
    }
    ASSERT_THAT(chmod(temp_dir_.path().c_str(), 0711), SyscallSucceeds());
    ASSERT_THAT(mount(nullptr, lower_.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
    lower_mounted_ = true;
    ASSERT_THAT(mount(nullptr, upper_base_.c_str(), "tmpfs", 0, nullptr), SyscallSucceeds());
    upper_mounted_ = true;
    ASSERT_THAT(chmod(upper_base_.c_str(), 0700), SyscallSucceeds());
    ASSERT_NO_FATAL_FAILURE(InitUpperDirs());
    ASSERT_THAT(chmod(lower_.c_str(), 0700), SyscallSucceeds());
    ASSERT_THAT(chmod(upper_.c_str(), 0755), SyscallSucceeds());
  }

  void TearDown() override {
    if (overlay_mounted_) {
      EXPECT_THAT(umount(overlay_.c_str()), SyscallSucceeds());
    }
    if (upper_mounted_) {
      EXPECT_THAT(umount(upper_base_.c_str()), SyscallSucceeds());
    }
    if (lower_mounted_) {
      EXPECT_THAT(umount(lower_.c_str()), SyscallSucceeds());
    }
  }

  void MountOverlay(unsigned long mount_flags = 0) {
    ASSERT_NO_FATAL_FAILURE(Mount(mount_flags));
    overlay_mounted_ = true;
  }

  void UnmountOverlay() {
    if (overlay_mounted_) {
      ASSERT_THAT(umount(overlay_.c_str()), SyscallSucceeds());
      overlay_mounted_ = false;
    }
  }

  template <typename Fn>
  void MountOverlayAsMounter(Fn&& setup_mounter_creds) {
    test_helper::ForkHelper helper;
    ASSERT_GT(helper.RunInForkedProcess([&] {
      ASSERT_NO_FATAL_FAILURE(setup_mounter_creds());
      if (::testing::Test::HasFailure()) {
        return;
      }
      ASSERT_NO_FATAL_FAILURE(Mount());
    }),
              0);
    ASSERT_TRUE(helper.WaitForChildren());
    overlay_mounted_ = true;
  }

  void ExpectOverlayAndUpperMode(const std::string& rel_path, mode_t expected_mode) {
    for (const std::string& base : {overlay_, upper_}) {
      const std::string path = base + rel_path;
      SCOPED_TRACE(path);
      struct stat st{};
      ASSERT_THAT(stat(path.c_str(), &st), SyscallSucceeds());
      EXPECT_EQ(st.st_mode & 07777u, expected_mode);
    }
  }

  void ExpectOverlayAndUpperAccessAcl(
      const std::string& rel_path,
      const std::optional<std::vector<posix_acl_helper::AclEntry>>& expected_acl) {
    for (const std::string& base : {overlay_, upper_}) {
      const std::string path = base + rel_path;
      SCOPED_TRACE(path);
      if (expected_acl.has_value()) {
        EXPECT_THAT(posix_acl_helper::GetAcl(path, posix_acl_helper::kAccessXattr),
                    SyscallResultIsOk(*expected_acl));
      } else {
        EXPECT_THAT(posix_acl_helper::GetAcl(path, posix_acl_helper::kAccessXattr),
                    SyscallResultIsErrno(ENODATA));
      }
    }
  }

  template <typename Fn>
  void RunAsUser(uid_t uid, gid_t gid, Fn&& fn, const std::vector<gid_t>& groups = {}) {
    test_helper::ForkHelper helper;
    ASSERT_GT(helper.RunInForkedProcess([&] {
      ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(uid, gid, /*keep_caps=*/false, groups));
      fn();
    }),
              0);
    ASSERT_TRUE(helper.WaitForChildren());
  }

  static void RequireUidSwitchingAndCapabilities(
      std::initializer_list<std::pair<int, std::string_view>> caps) {
    bool satisfied = test_helper::CanSwitchUids();
    for (const auto& [cap, _] : caps) {
      satisfied = satisfied && test_helper::HasCapabilityEffective(cap);
    }
    if (satisfied) {
      return;
    }
    std::string requirements = "multi-UID switching";
    bool first = true;
    for (const auto& [_, name] : caps) {
      if (first) {
        requirements += " and ";
        first = false;
      } else {
        requirements += '/';
      }
      requirements += name;
    }
    ASSERT_FALSE(test_helper::IsStarnix())
        << "Starnix syscall test must support " << requirements << ".";
    GTEST_SKIP() << "Requires " << requirements << ".";
  }

  static constexpr uid_t kGrantedUid = 65530;
  static constexpr gid_t kGrantedGid = 65530;
  static constexpr uid_t kDeniedUid = 65531;
  static constexpr gid_t kDeniedGid = 65531;
  static constexpr uid_t kOwnerUid = 65532;
  static constexpr gid_t kOwnerGid = 65532;
  static constexpr gid_t kFileGid = 65533;
  static constexpr gid_t kNamedAclGid = 65534;

 private:
  bool lower_mounted_ = false;
  bool upper_mounted_ = false;
  bool overlay_mounted_ = false;
};

TEST_F(OverlayFsPosixAclTest, LowerEnforcementAndCopyUpPreservesAcls) {
  if (!test_helper::CanSwitchUids()) {
    ASSERT_FALSE(test_helper::IsStarnix())
        << "Starnix syscall test must support multi-UID switching.";
    GTEST_SKIP() << "Multi-UID switching unavailable";
  }

  const std::string lower_file = lower_ + "/reg_file";
  ASSERT_TRUE(files::WriteFile(lower_file, "lower"));
  const std::vector<posix_acl_helper::AclEntry> file_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRW),
      posix_acl_helper::User(kGrantedUid, posix_acl_helper::kPermRW),
      posix_acl_helper::User(kDeniedUid, posix_acl_helper::kPermNone),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermNone),
      posix_acl_helper::Mask(posix_acl_helper::kPermRW),
      posix_acl_helper::Other(posix_acl_helper::kPermRead),
  };
  ASSERT_THAT(posix_acl_helper::SetAcl(lower_file, posix_acl_helper::kAccessXattr, file_acl),
              SyscallSucceeds());

  const std::string lower_dir = lower_ + "/dir";
  ASSERT_THAT(mkdir(lower_dir.c_str(), 0700), SyscallSucceeds());
  const std::vector<posix_acl_helper::AclEntry> dir_access_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRWX),
      posix_acl_helper::User(kGrantedUid, posix_acl_helper::kPermRWX),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermRX),
      posix_acl_helper::Mask(posix_acl_helper::kPermRWX),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };
  const std::vector<posix_acl_helper::AclEntry> dir_default_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRWX),
      posix_acl_helper::User(kGrantedUid, posix_acl_helper::kPermRW),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermRX),
      posix_acl_helper::Mask(posix_acl_helper::kPermRWX),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };
  ASSERT_THAT(posix_acl_helper::SetAcl(lower_dir, posix_acl_helper::kAccessXattr, dir_access_acl),
              SyscallSucceeds());
  ASSERT_THAT(posix_acl_helper::SetAcl(lower_dir, posix_acl_helper::kDefaultXattr, dir_default_acl),
              SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(MountOverlay());

  const std::string overlay_file = overlay_ + "/reg_file";
  const std::string upper_file = upper_ + "/reg_file";
  const std::string overlay_dir = overlay_ + "/dir";
  const std::string upper_dir = upper_ + "/dir";

  // Before copy-up, overlay reports lower ACLs and synced mode (0664) via stat/getxattr/listxattr
  // without promoting to upper.
  {
    struct stat file_st{};
    ASSERT_THAT(stat(overlay_file.c_str(), &file_st), SyscallSucceeds());
    EXPECT_EQ(file_st.st_mode & 07777u, 0664u);
  }
  EXPECT_THAT(posix_acl_helper::GetAcl(overlay_file, posix_acl_helper::kAccessXattr),
              SyscallResultIsOk(file_acl));
  EXPECT_THAT(posix_acl_helper::GetAcl(overlay_file, posix_acl_helper::kDefaultXattr),
              SyscallResultIsErrno(ENODATA));
  EXPECT_THAT(test_helper::ListXattrs(overlay_file),
              SyscallResultIsOk(Contains(posix_acl_helper::kAccessXattr)));

  EXPECT_THAT(posix_acl_helper::GetAcl(overlay_dir, posix_acl_helper::kAccessXattr),
              SyscallResultIsOk(dir_access_acl));
  EXPECT_THAT(posix_acl_helper::GetAcl(overlay_dir, posix_acl_helper::kDefaultXattr),
              SyscallResultIsOk(dir_default_acl));

  struct stat st{};
  EXPECT_THAT(lstat(upper_file.c_str(), &st), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(lstat(upper_dir.c_str(), &st), SyscallFailsWithErrno(ENOENT));

  // Denied user cannot read, write, or create children in lower nodes, and denied attempts must
  // not trigger copy-up.
  ASSERT_NO_FATAL_FAILURE(RunAsUser(kDeniedUid, kDeniedGid, [&] {
    EXPECT_THAT(access(overlay_file.c_str(), R_OK), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(open(overlay_file.c_str(), O_RDONLY), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(open(overlay_file.c_str(), O_RDWR), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(access(overlay_dir.c_str(), X_OK), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(open((overlay_dir + "/denied_child").c_str(), O_CREAT | O_RDWR, 0666),
                SyscallFailsWithErrno(EACCES));
  }));
  EXPECT_THAT(lstat(upper_file.c_str(), &st), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(lstat(upper_dir.c_str(), &st), SyscallFailsWithErrno(ENOENT));

  // Granted user can read lower file without triggering copy-up.
  ASSERT_NO_FATAL_FAILURE(RunAsUser(kGrantedUid, kGrantedGid, [&] {
    EXPECT_THAT(access(overlay_file.c_str(), R_OK | W_OK), SyscallSucceeds());
    fbl::unique_fd rd_fd(open(overlay_file.c_str(), O_RDONLY));
    ASSERT_THAT(rd_fd.get(), SyscallSucceeds());
    char buf[16] = {};
    ASSERT_THAT(read(rd_fd.get(), buf, sizeof(buf)), SyscallSucceedsWithValue(5));
    EXPECT_EQ(std::string_view(buf, 5), "lower");
  }));
  EXPECT_THAT(lstat(upper_file.c_str(), &st), SyscallFailsWithErrno(ENOENT));

  // Granted user can write `overlay_file` (triggering copy-up) and create a child in
  // `overlay_dir` (triggering directory copy-up).
  ASSERT_NO_FATAL_FAILURE(RunAsUser(kGrantedUid, kGrantedGid, [&] {
    fbl::unique_fd fd(open(overlay_file.c_str(), O_RDWR | O_TRUNC));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
    ASSERT_THAT(write(fd.get(), "upper", 5), SyscallSucceedsWithValue(5));

    fbl::unique_fd child_fd(open((overlay_dir + "/child").c_str(), O_CREAT | O_RDWR, 0666));
    ASSERT_THAT(child_fd.get(), SyscallSucceeds());
  }));

  // Copy-up preserved both regular file and directory ACLs onto upper while leaving lower intact.
  EXPECT_EQ(ReadFileContent(lower_file), "lower");
  EXPECT_EQ(ReadFileContent(upper_file), "upper");

  for (const std::string& path : {overlay_file, upper_file}) {
    SCOPED_TRACE(path);
    struct stat file_st{};
    ASSERT_THAT(stat(path.c_str(), &file_st), SyscallSucceeds());
    EXPECT_EQ(file_st.st_mode & 07777u, 0664u);
    EXPECT_THAT(posix_acl_helper::GetAcl(path, posix_acl_helper::kAccessXattr),
                SyscallResultIsOk(file_acl));
  }
  for (const std::string& path : {overlay_dir, upper_dir}) {
    SCOPED_TRACE(path);
    EXPECT_THAT(posix_acl_helper::GetAcl(path, posix_acl_helper::kAccessXattr),
                SyscallResultIsOk(dir_access_acl));
    EXPECT_THAT(posix_acl_helper::GetAcl(path, posix_acl_helper::kDefaultXattr),
                SyscallResultIsOk(dir_default_acl));
  }

  // Enforcement continues after copy-up.
  ASSERT_NO_FATAL_FAILURE(RunAsUser(kDeniedUid, kDeniedGid, [&] {
    EXPECT_THAT(open(overlay_file.c_str(), O_RDONLY), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(access(overlay_dir.c_str(), X_OK), SyscallFailsWithErrno(EACCES));
  }));
  ASSERT_NO_FATAL_FAILURE(RunAsUser(kGrantedUid, kGrantedGid, [&] {
    fbl::unique_fd fd(open(overlay_file.c_str(), O_RDWR));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
    EXPECT_THAT(access(overlay_dir.c_str(), X_OK), SyscallSucceeds());
  }));
}

TEST_F(OverlayFsPosixAclTest, XattrSetRemoveListAndModeSync) {
  const uid_t target_uid = test_helper::CanSwitchUids() ? kGrantedUid : geteuid();

  const std::vector<posix_acl_helper::AclEntry> extended_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRW),
      posix_acl_helper::User(target_uid, posix_acl_helper::kPermRW),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermNone),
      posix_acl_helper::Mask(posix_acl_helper::kPermRW),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };
  const std::vector<posix_acl_helper::AclEntry> dir_access_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRWX),
      posix_acl_helper::User(target_uid, posix_acl_helper::kPermRX),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermNone),
      posix_acl_helper::Mask(posix_acl_helper::kPermRX),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };
  const std::vector<posix_acl_helper::AclEntry> dir_default_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRWX),
      posix_acl_helper::User(target_uid, posix_acl_helper::kPermRead),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermRX),
      posix_acl_helper::Mask(posix_acl_helper::kPermRX),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };

  const std::string lower_file = lower_ + "/file";
  ASSERT_TRUE(files::WriteFile(lower_file, "data"));
  ASSERT_THAT(chmod(lower_file.c_str(), 0600), SyscallSucceeds());
  const std::string lower_remove = lower_ + "/lower_remove_access";
  ASSERT_TRUE(files::WriteFile(lower_remove, "remove"));
  ASSERT_THAT(posix_acl_helper::SetAcl(lower_remove, posix_acl_helper::kAccessXattr, extended_acl),
              SyscallSucceeds());
  const std::string lower_unpriv = lower_ + "/lower_unpriv";
  ASSERT_TRUE(files::WriteFile(lower_unpriv, "unpriv"));
  ASSERT_THAT(posix_acl_helper::SetAcl(lower_unpriv, posix_acl_helper::kAccessXattr, extended_acl),
              SyscallSucceeds());
  const std::string lower_symlink = lower_ + "/lower_symlink";
  ASSERT_THAT(symlink("lower_unpriv", lower_symlink.c_str()), SyscallSucceeds());
  const std::string lower_dir = lower_ + "/dir";
  ASSERT_THAT(mkdir(lower_dir.c_str(), 0700), SyscallSucceeds());
  const std::string lower_dir_both = lower_ + "/lower_remove_default_dir";
  ASSERT_THAT(mkdir(lower_dir_both.c_str(), 0700), SyscallSucceeds());
  ASSERT_THAT(
      posix_acl_helper::SetAcl(lower_dir_both, posix_acl_helper::kAccessXattr, dir_access_acl),
      SyscallSucceeds());
  ASSERT_THAT(
      posix_acl_helper::SetAcl(lower_dir_both, posix_acl_helper::kDefaultXattr, dir_default_acl),
      SyscallSucceeds());
  const std::string lower_dir_access_only = lower_ + "/lower_access_only_dir";
  ASSERT_THAT(mkdir(lower_dir_access_only.c_str(), 0700), SyscallSucceeds());
  ASSERT_THAT(posix_acl_helper::SetAcl(lower_dir_access_only, posix_acl_helper::kAccessXattr,
                                       dir_access_acl),
              SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(MountOverlay());

  const std::string overlay_file = overlay_ + "/file";
  const std::string upper_file = upper_ + "/file";
  const std::string overlay_dir = overlay_ + "/dir";
  const std::string upper_dir = upper_ + "/dir";

  EXPECT_THAT(posix_acl_helper::GetAcl(overlay_file, posix_acl_helper::kAccessXattr),
              SyscallResultIsErrno(ENODATA));
  EXPECT_THAT(posix_acl_helper::GetAcl(overlay_file, posix_acl_helper::kDefaultXattr),
              SyscallResultIsErrno(ENODATA));

  // Default ACL on a non-directory and malformed / unsupported-version payloads fail without
  // promoting the lower-only file to `upper_`.
  EXPECT_THAT(posix_acl_helper::SetAcl(overlay_file, posix_acl_helper::kDefaultXattr, extended_acl),
              SyscallFailsWithErrno(EACCES));
  const uint8_t truncated_payload[] = {2, 0, 0};
  EXPECT_THAT(setxattr(overlay_file.c_str(), posix_acl_helper::kAccessXattr, truncated_payload,
                       sizeof(truncated_payload), 0),
              SyscallFailsWithErrno(EINVAL));
  const std::vector<uint8_t> bad_version_payload = posix_acl_helper::EncodeAcl({}, /*version=*/1);
  EXPECT_THAT(setxattr(overlay_file.c_str(), posix_acl_helper::kAccessXattr,
                       bad_version_payload.data(), bad_version_payload.size(), 0),
              SyscallFailsWithErrno(EOPNOTSUPP));
  const std::vector<posix_acl_helper::AclEntry> missing_mask_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRW),
      posix_acl_helper::User(target_uid, posix_acl_helper::kPermRW),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermNone),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };
  EXPECT_THAT(
      posix_acl_helper::SetAcl(overlay_file, posix_acl_helper::kAccessXattr, missing_mask_acl),
      SyscallFailsWithErrno(EINVAL));

  // Removing or clearing an absent ACL on a lower-only node fails with ENODATA (or succeeds as a
  // no-op for default ACLs on a non-directory) without promoting the node to `upper_`.
  const std::vector<uint8_t> header_only_payload = posix_acl_helper::EncodeAcl({});
  auto expect_clear_acl = [&](const std::string& path, const char* xattr, int expected_errno) {
    SCOPED_TRACE(path + " " + xattr);
    const auto matcher = SyscallSucceedsOrFailsWithErrno(expected_errno == 0, expected_errno);
    EXPECT_THAT(removexattr(path.c_str(), xattr), matcher);
    EXPECT_THAT(setxattr(path.c_str(), xattr, "", 0, 0), matcher);
    EXPECT_THAT(
        setxattr(path.c_str(), xattr, header_only_payload.data(), header_only_payload.size(), 0),
        matcher);
  };
  expect_clear_acl(overlay_file, posix_acl_helper::kAccessXattr, ENODATA);
  expect_clear_acl(overlay_file, posix_acl_helper::kDefaultXattr, 0);
  expect_clear_acl(overlay_dir, posix_acl_helper::kAccessXattr, ENODATA);
  expect_clear_acl(overlay_dir, posix_acl_helper::kDefaultXattr, ENODATA);
  {
    struct stat upper_st{};
    EXPECT_THAT(lstat(upper_file.c_str(), &upper_st), SyscallFailsWithErrno(ENOENT));
    EXPECT_THAT(lstat(upper_dir.c_str(), &upper_st), SyscallFailsWithErrno(ENOENT));
  }

  auto expect_acl_state = [](const std::string& overlay_path, const std::string& upper_path,
                             const char* xattr, mode_t expected_mode,
                             const std::vector<posix_acl_helper::AclEntry>* expected_acl) {
    for (const std::string& path : {overlay_path, upper_path}) {
      SCOPED_TRACE(path + " " + xattr);
      struct stat st{};
      ASSERT_THAT(stat(path.c_str(), &st), SyscallSucceeds());
      EXPECT_EQ(st.st_mode & 07777u, expected_mode);
      if (expected_acl != nullptr) {
        EXPECT_THAT(posix_acl_helper::GetAcl(path, xattr), SyscallResultIsOk(*expected_acl));
        EXPECT_THAT(test_helper::ListXattrs(path), SyscallResultIsOk(Contains(xattr)));
      } else {
        EXPECT_THAT(posix_acl_helper::GetAcl(path, xattr), SyscallResultIsErrno(ENODATA));
        EXPECT_THAT(test_helper::ListXattrs(path), SyscallResultIsOk(Not(Contains(xattr))));
      }
    }
  };

  // Setting an extended access ACL promotes to upper, syncs mode, and advances ctime without
  // modifying mtime on both overlay and upper.
  ASSERT_NO_FATAL_FAILURE(ExpectXattrCtimeUpdate(
      overlay_file, upper_file, "set extended access", /*expect_advance=*/true, [&] {
        ASSERT_THAT(
            posix_acl_helper::SetAcl(overlay_file, posix_acl_helper::kAccessXattr, extended_acl),
            SyscallSucceeds());
      }));
  ASSERT_NO_FATAL_FAILURE(expect_acl_state(overlay_file, upper_file, posix_acl_helper::kAccessXattr,
                                           0660u, &extended_acl));

  // Setting a minimal access ACL removes the stored ACL and syncs mode.
  const std::vector<posix_acl_helper::AclEntry> minimal_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRW),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermRead),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };
  ASSERT_NO_FATAL_FAILURE(ExpectXattrCtimeUpdate(
      overlay_file, upper_file, "set minimal access", /*expect_advance=*/true, [&] {
        ASSERT_THAT(
            posix_acl_helper::SetAcl(overlay_file, posix_acl_helper::kAccessXattr, minimal_acl),
            SyscallSucceeds());
      }));
  ASSERT_NO_FATAL_FAILURE(
      expect_acl_state(overlay_file, upper_file, posix_acl_helper::kAccessXattr, 0640u, nullptr));
  // Once promoted to `upper_`, removing or clearing an already-absent access ACL succeeds
  // idempotently.
  expect_clear_acl(overlay_file, posix_acl_helper::kAccessXattr, 0);

  // `removexattr(system.posix_acl_access)` on a lower-only file copies up, removes the access ACL
  // on both overlay and upper while preserving mode bits and advancing ctime without changing
  // mtime, and leaves the lower file intact.
  const std::string overlay_remove = overlay_ + "/lower_remove_access";
  const std::string upper_remove = upper_ + "/lower_remove_access";
  ASSERT_NO_FATAL_FAILURE(ExpectXattrCtimeUpdate(
      overlay_remove, upper_remove, "remove lower access", /*expect_advance=*/true, [&] {
        ASSERT_THAT(removexattr(overlay_remove.c_str(), posix_acl_helper::kAccessXattr),
                    SyscallSucceeds());
      }));
  ASSERT_NO_FATAL_FAILURE(expect_acl_state(overlay_remove, upper_remove,
                                           posix_acl_helper::kAccessXattr, 0660u, nullptr));
  EXPECT_THAT(posix_acl_helper::GetAcl(lower_remove, posix_acl_helper::kAccessXattr),
              SyscallResultIsOk(extended_acl));

  // Default ACL set, list, and idempotent removal on an overlay directory preserve directory
  // mode bits.
  ASSERT_NO_FATAL_FAILURE(ExpectXattrCtimeUpdate(
      overlay_dir, upper_dir, "set default acl", /*expect_advance=*/true, [&] {
        ASSERT_THAT(
            posix_acl_helper::SetAcl(overlay_dir, posix_acl_helper::kDefaultXattr, extended_acl),
            SyscallSucceeds());
      }));
  ASSERT_NO_FATAL_FAILURE(expect_acl_state(overlay_dir, upper_dir, posix_acl_helper::kDefaultXattr,
                                           0700u, &extended_acl));
  ASSERT_NO_FATAL_FAILURE(ExpectXattrCtimeUpdate(
      overlay_dir, upper_dir, "remove default acl", /*expect_advance=*/true, [&] {
        ASSERT_THAT(removexattr(overlay_dir.c_str(), posix_acl_helper::kDefaultXattr),
                    SyscallSucceeds());
      }));
  ASSERT_NO_FATAL_FAILURE(
      expect_acl_state(overlay_dir, upper_dir, posix_acl_helper::kDefaultXattr, 0700u, nullptr));
  expect_clear_acl(overlay_dir, posix_acl_helper::kDefaultXattr, 0);

  // Removing a present default ACL on an unpromoted lower-only directory copies up, advances
  // ctime, preserves its access ACL and mode on overlay and upper, and leaves lower intact.
  const std::string overlay_dir_both = overlay_ + "/lower_remove_default_dir";
  const std::string upper_dir_both = upper_ + "/lower_remove_default_dir";
  ASSERT_NO_FATAL_FAILURE(ExpectXattrCtimeUpdate(
      overlay_dir_both, upper_dir_both, "remove lower default", /*expect_advance=*/true, [&] {
        ASSERT_THAT(removexattr(overlay_dir_both.c_str(), posix_acl_helper::kDefaultXattr),
                    SyscallSucceeds());
      }));
  ASSERT_NO_FATAL_FAILURE(expect_acl_state(overlay_dir_both, upper_dir_both,
                                           posix_acl_helper::kDefaultXattr, 0750u, nullptr));
  ASSERT_NO_FATAL_FAILURE(expect_acl_state(overlay_dir_both, upper_dir_both,
                                           posix_acl_helper::kAccessXattr, 0750u, &dir_access_acl));
  EXPECT_THAT(posix_acl_helper::GetAcl(lower_dir_both, posix_acl_helper::kAccessXattr),
              SyscallResultIsOk(dir_access_acl));
  EXPECT_THAT(posix_acl_helper::GetAcl(lower_dir_both, posix_acl_helper::kDefaultXattr),
              SyscallResultIsOk(dir_default_acl));

  // Clearing an absent default ACL on a lower-only directory carrying only an access ACL returns
  // ENODATA without promoting it to `upper_`.
  const std::string overlay_dir_access_only = overlay_ + "/lower_access_only_dir";
  const std::string upper_dir_access_only = upper_ + "/lower_access_only_dir";
  expect_clear_acl(overlay_dir_access_only, posix_acl_helper::kDefaultXattr, ENODATA);
  {
    struct stat upper_st{};
    EXPECT_THAT(lstat(upper_dir_access_only.c_str(), &upper_st), SyscallFailsWithErrno(ENOENT));
  }
  EXPECT_THAT(posix_acl_helper::GetAcl(overlay_dir_access_only, posix_acl_helper::kAccessXattr),
              SyscallResultIsOk(dir_access_acl));
  EXPECT_THAT(posix_acl_helper::GetAcl(lower_dir_access_only, posix_acl_helper::kAccessXattr),
              SyscallResultIsOk(dir_access_acl));

  // Denied mutations and symlink ACL reads on lower-only nodes must fail without dereferencing
  // the symlink target or promoting them to `upper_`.
  const std::string overlay_unpriv = overlay_ + "/lower_unpriv";
  const std::string overlay_symlink = overlay_ + "/lower_symlink";
  const std::vector<uint8_t> encoded_acl = posix_acl_helper::EncodeAcl(extended_acl);

  for (const char* xattr : {posix_acl_helper::kAccessXattr, posix_acl_helper::kDefaultXattr}) {
    SCOPED_TRACE(xattr);
    EXPECT_THAT(lgetxattr(overlay_symlink.c_str(), xattr, nullptr, 0),
                SyscallFailsWithErrno(EOPNOTSUPP));
    EXPECT_THAT(test_helper::LListXattrs(overlay_symlink), SyscallResultIsOk(Not(Contains(xattr))));
    EXPECT_THAT(
        lsetxattr(overlay_symlink.c_str(), xattr, encoded_acl.data(), encoded_acl.size(), 0),
        SyscallFailsWithErrno(EOPNOTSUPP));
    EXPECT_THAT(lremovexattr(overlay_symlink.c_str(), xattr), SyscallFailsWithErrno(EOPNOTSUPP));
  }

  if (test_helper::CanSwitchUids()) {
    ASSERT_NO_FATAL_FAILURE(RunAsUser(kDeniedUid, kDeniedGid, [&] {
      EXPECT_THAT(
          posix_acl_helper::SetAcl(overlay_unpriv, posix_acl_helper::kAccessXattr, extended_acl),
          SyscallFailsWithErrno(EPERM));
      EXPECT_THAT(removexattr(overlay_unpriv.c_str(), posix_acl_helper::kAccessXattr),
                  SyscallFailsWithErrno(EPERM));
      for (const char* xattr : {posix_acl_helper::kAccessXattr, posix_acl_helper::kDefaultXattr}) {
        SCOPED_TRACE(xattr);
        EXPECT_THAT(
            lsetxattr(overlay_symlink.c_str(), xattr, encoded_acl.data(), encoded_acl.size(), 0),
            SyscallFailsWithErrno(EOPNOTSUPP));
        EXPECT_THAT(lremovexattr(overlay_symlink.c_str(), xattr),
                    SyscallFailsWithErrno(EOPNOTSUPP));
      }
    }));
  } else {
    ASSERT_FALSE(test_helper::IsStarnix())
        << "Starnix syscall test must support multi-UID switching.";
  }

  struct stat st{};
  EXPECT_THAT(lstat((upper_ + "/lower_unpriv").c_str(), &st), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(lstat((upper_ + "/lower_symlink").c_str(), &st), SyscallFailsWithErrno(ENOENT));
}

TEST_F(OverlayFsPosixAclTest, FdXattrOperationsCopyUpLowerFile) {
  const uid_t target_uid = test_helper::CanSwitchUids() ? kGrantedUid : geteuid();
  const std::vector<posix_acl_helper::AclEntry> extended_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRW),
      posix_acl_helper::User(target_uid, posix_acl_helper::kPermRW),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermNone),
      posix_acl_helper::Mask(posix_acl_helper::kPermRW),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };

  const std::string lower_fd_file = lower_ + "/lower_fd_file";
  ASSERT_TRUE(files::WriteFile(lower_fd_file, "fd_data"));
  ASSERT_THAT(chmod(lower_fd_file.c_str(), 0600), SyscallSucceeds());
  const std::string lower_fd_remove = lower_ + "/lower_fd_remove";
  ASSERT_TRUE(files::WriteFile(lower_fd_remove, "fd_remove"));
  ASSERT_THAT(
      posix_acl_helper::SetAcl(lower_fd_remove, posix_acl_helper::kAccessXattr, extended_acl),
      SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(MountOverlay());

  // `fsetxattr` on an `O_RDONLY` fd opened while lower-only copies up to `upper_` and subsequent
  // `fgetxattr` / `flistxattr` / `fremovexattr` calls on the same fd observe and mutate upper.
  {
    const std::string overlay_fd_file = overlay_ + "/lower_fd_file";
    const std::string upper_fd_file = upper_ + "/lower_fd_file";
    fbl::unique_fd fd(open(overlay_fd_file.c_str(), O_RDONLY));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
    struct stat fd_st{};
    ASSERT_THAT(fstat(fd.get(), &fd_st), SyscallSucceeds());
    EXPECT_EQ(fd_st.st_mode & 07777u, 0600u);
    EXPECT_THAT(posix_acl_helper::FGetAcl(fd.get(), posix_acl_helper::kAccessXattr),
                SyscallResultIsErrno(ENODATA));
    EXPECT_THAT(test_helper::FListXattrs(fd.get()),
                SyscallResultIsOk(Not(Contains(posix_acl_helper::kAccessXattr))));
    EXPECT_THAT(fremovexattr(fd.get(), posix_acl_helper::kAccessXattr),
                SyscallFailsWithErrno(ENODATA));
    struct stat missing_upper{};
    EXPECT_THAT(lstat(upper_fd_file.c_str(), &missing_upper), SyscallFailsWithErrno(ENOENT));

    ASSERT_NO_FATAL_FAILURE(ExpectXattrCtimeUpdate(
        overlay_fd_file, upper_fd_file, "fsetxattr lower access", /*expect_advance=*/true, [&] {
          ASSERT_THAT(
              posix_acl_helper::FSetAcl(fd.get(), posix_acl_helper::kAccessXattr, extended_acl),
              SyscallSucceeds());
        }));
    ASSERT_THAT(fstat(fd.get(), &fd_st), SyscallSucceeds());
    EXPECT_EQ(fd_st.st_mode & 07777u, 0660u);
    EXPECT_THAT(posix_acl_helper::FGetAcl(fd.get(), posix_acl_helper::kAccessXattr),
                SyscallResultIsOk(extended_acl));
    EXPECT_THAT(posix_acl_helper::GetAcl(upper_fd_file, posix_acl_helper::kAccessXattr),
                SyscallResultIsOk(extended_acl));
    EXPECT_THAT(test_helper::FListXattrs(fd.get()),
                SyscallResultIsOk(Contains(posix_acl_helper::kAccessXattr)));
    EXPECT_THAT(posix_acl_helper::GetAcl(lower_fd_file, posix_acl_helper::kAccessXattr),
                SyscallResultIsErrno(ENODATA));

    ASSERT_NO_FATAL_FAILURE(ExpectXattrCtimeUpdate(
        overlay_fd_file, upper_fd_file, "fremovexattr upper access", /*expect_advance=*/true, [&] {
          ASSERT_THAT(fremovexattr(fd.get(), posix_acl_helper::kAccessXattr), SyscallSucceeds());
        }));
    ASSERT_THAT(fstat(fd.get(), &fd_st), SyscallSucceeds());
    EXPECT_EQ(fd_st.st_mode & 07777u, 0660u);
    EXPECT_THAT(posix_acl_helper::FGetAcl(fd.get(), posix_acl_helper::kAccessXattr),
                SyscallResultIsErrno(ENODATA));
    EXPECT_THAT(posix_acl_helper::GetAcl(upper_fd_file, posix_acl_helper::kAccessXattr),
                SyscallResultIsErrno(ENODATA));
    EXPECT_THAT(test_helper::FListXattrs(fd.get()),
                SyscallResultIsOk(Not(Contains(posix_acl_helper::kAccessXattr))));
  }

  // `fremovexattr` on an `O_RDONLY` fd opened while lower-only copies up and clears the ACL on
  // upper while leaving lower intact.
  {
    const std::string overlay_fd_remove = overlay_ + "/lower_fd_remove";
    const std::string upper_fd_remove = upper_ + "/lower_fd_remove";
    fbl::unique_fd fd(open(overlay_fd_remove.c_str(), O_RDONLY));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
    struct stat fd_st{};
    ASSERT_THAT(fstat(fd.get(), &fd_st), SyscallSucceeds());
    EXPECT_EQ(fd_st.st_mode & 07777u, 0660u);
    EXPECT_THAT(posix_acl_helper::FGetAcl(fd.get(), posix_acl_helper::kAccessXattr),
                SyscallResultIsOk(extended_acl));
    EXPECT_THAT(test_helper::FListXattrs(fd.get()),
                SyscallResultIsOk(Contains(posix_acl_helper::kAccessXattr)));
    struct stat missing_upper{};
    EXPECT_THAT(lstat(upper_fd_remove.c_str(), &missing_upper), SyscallFailsWithErrno(ENOENT));

    ASSERT_NO_FATAL_FAILURE(ExpectXattrCtimeUpdate(
        overlay_fd_remove, upper_fd_remove, "fremovexattr lower access", /*expect_advance=*/true,
        [&] {
          ASSERT_THAT(fremovexattr(fd.get(), posix_acl_helper::kAccessXattr), SyscallSucceeds());
        }));
    ASSERT_THAT(fstat(fd.get(), &fd_st), SyscallSucceeds());
    EXPECT_EQ(fd_st.st_mode & 07777u, 0660u);
    EXPECT_THAT(posix_acl_helper::FGetAcl(fd.get(), posix_acl_helper::kAccessXattr),
                SyscallResultIsErrno(ENODATA));
    EXPECT_THAT(posix_acl_helper::GetAcl(upper_fd_remove, posix_acl_helper::kAccessXattr),
                SyscallResultIsErrno(ENODATA));
    EXPECT_THAT(test_helper::FListXattrs(fd.get()),
                SyscallResultIsOk(Not(Contains(posix_acl_helper::kAccessXattr))));
    EXPECT_THAT(posix_acl_helper::GetAcl(lower_fd_remove, posix_acl_helper::kAccessXattr),
                SyscallResultIsOk(extended_acl));
  }
}

TEST_F(OverlayFsPosixAclTest, ReadOnlyMountRejectsAclMutationsWithoutCopyUp) {
  const uid_t target_uid = test_helper::CanSwitchUids() ? kGrantedUid : geteuid();
  const std::vector<posix_acl_helper::AclEntry> file_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRW),
      posix_acl_helper::User(target_uid, posix_acl_helper::kPermRead),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermNone),
      posix_acl_helper::Mask(posix_acl_helper::kPermRead),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };
  const std::vector<posix_acl_helper::AclEntry> dir_access_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRWX),
      posix_acl_helper::User(target_uid, posix_acl_helper::kPermRX),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermNone),
      posix_acl_helper::Mask(posix_acl_helper::kPermRX),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };
  const std::vector<posix_acl_helper::AclEntry> dir_default_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRWX),
      posix_acl_helper::User(target_uid, posix_acl_helper::kPermRead),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermRX),
      posix_acl_helper::Mask(posix_acl_helper::kPermRX),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };

  const std::string lower_file = lower_ + "/ro_file";
  ASSERT_TRUE(files::WriteFile(lower_file, "readonly"));
  ASSERT_THAT(posix_acl_helper::SetAcl(lower_file, posix_acl_helper::kAccessXattr, file_acl),
              SyscallSucceeds());

  const std::string lower_dir = lower_ + "/ro_dir";
  ASSERT_THAT(mkdir(lower_dir.c_str(), 0700), SyscallSucceeds());
  ASSERT_THAT(posix_acl_helper::SetAcl(lower_dir, posix_acl_helper::kAccessXattr, dir_access_acl),
              SyscallSucceeds());
  ASSERT_THAT(posix_acl_helper::SetAcl(lower_dir, posix_acl_helper::kDefaultXattr, dir_default_acl),
              SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(MountOverlay(MS_RDONLY));

  const std::string overlay_file = overlay_ + "/ro_file";
  const std::string overlay_dir = overlay_ + "/ro_dir";
  fbl::unique_fd ro_fd(open(overlay_file.c_str(), O_RDONLY));
  ASSERT_THAT(ro_fd.get(), SyscallSucceeds());

  // Reading and listing ACLs on a read-only overlay mount succeed (via path and fd).
  EXPECT_THAT(posix_acl_helper::GetAcl(overlay_file, posix_acl_helper::kAccessXattr),
              SyscallResultIsOk(file_acl));
  EXPECT_THAT(test_helper::ListXattrs(overlay_file),
              SyscallResultIsOk(Contains(posix_acl_helper::kAccessXattr)));
  EXPECT_THAT(posix_acl_helper::FGetAcl(ro_fd.get(), posix_acl_helper::kAccessXattr),
              SyscallResultIsOk(file_acl));
  EXPECT_THAT(test_helper::FListXattrs(ro_fd.get()),
              SyscallResultIsOk(Contains(posix_acl_helper::kAccessXattr)));

  EXPECT_THAT(posix_acl_helper::GetAcl(overlay_dir, posix_acl_helper::kAccessXattr),
              SyscallResultIsOk(dir_access_acl));
  EXPECT_THAT(posix_acl_helper::GetAcl(overlay_dir, posix_acl_helper::kDefaultXattr),
              SyscallResultIsOk(dir_default_acl));
  EXPECT_THAT(test_helper::ListXattrs(overlay_dir),
              SyscallResultIsOk(AllOf(Contains(posix_acl_helper::kAccessXattr),
                                      Contains(posix_acl_helper::kDefaultXattr))));

  auto expect_erofs = [&] {
    for (const char* xattr : {posix_acl_helper::kAccessXattr, posix_acl_helper::kDefaultXattr}) {
      SCOPED_TRACE(xattr);
      EXPECT_THAT(posix_acl_helper::SetAcl(overlay_file, xattr, file_acl),
                  SyscallFailsWithErrno(EROFS));
      EXPECT_THAT(removexattr(overlay_file.c_str(), xattr), SyscallFailsWithErrno(EROFS));
      EXPECT_THAT(posix_acl_helper::FSetAcl(ro_fd.get(), xattr, file_acl),
                  SyscallFailsWithErrno(EROFS));
      EXPECT_THAT(fremovexattr(ro_fd.get(), xattr), SyscallFailsWithErrno(EROFS));
      EXPECT_THAT(posix_acl_helper::SetAcl(overlay_dir, xattr, dir_access_acl),
                  SyscallFailsWithErrno(EROFS));
      EXPECT_THAT(removexattr(overlay_dir.c_str(), xattr), SyscallFailsWithErrno(EROFS));
    }
  };

  // Privileged ACL set/remove mutations fail with EROFS.
  expect_erofs();

  // ACL enforcement and EROFS-before-EPERM precedence for non-owners.
  if (test_helper::CanSwitchUids()) {
    ASSERT_NO_FATAL_FAILURE(RunAsUser(kGrantedUid, kGrantedGid, [&] {
      fbl::unique_fd fd(open(overlay_file.c_str(), O_RDONLY));
      EXPECT_THAT(fd.get(), SyscallSucceeds());
      EXPECT_THAT(access(overlay_dir.c_str(), X_OK), SyscallSucceeds());
    }));
    ASSERT_NO_FATAL_FAILURE(RunAsUser(kDeniedUid, kDeniedGid, [&] {
      EXPECT_THAT(open(overlay_file.c_str(), O_RDONLY), SyscallFailsWithErrno(EACCES));
      EXPECT_THAT(access(overlay_dir.c_str(), X_OK), SyscallFailsWithErrno(EACCES));
      expect_erofs();
    }));
  } else {
    ASSERT_FALSE(test_helper::IsStarnix())
        << "Starnix syscall test must support multi-UID switching.";
  }

  // Neither node was promoted to `upper_` and their lower ACLs remain intact.
  struct stat st{};
  EXPECT_THAT(lstat((upper_ + "/ro_file").c_str(), &st), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(lstat((upper_ + "/ro_dir").c_str(), &st), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(posix_acl_helper::GetAcl(overlay_file, posix_acl_helper::kAccessXattr),
              SyscallResultIsOk(file_acl));
  EXPECT_THAT(posix_acl_helper::GetAcl(overlay_dir, posix_acl_helper::kAccessXattr),
              SyscallResultIsOk(dir_access_acl));
  EXPECT_THAT(posix_acl_helper::GetAcl(overlay_dir, posix_acl_helper::kDefaultXattr),
              SyscallResultIsOk(dir_default_acl));
}

TEST_F(OverlayFsPosixAclTest, ReadOnlyUpperMountRejectsAclMutationsWithoutCopyUp) {
  const uid_t target_uid = test_helper::CanSwitchUids() ? kGrantedUid : geteuid();
  const std::vector<posix_acl_helper::AclEntry> file_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRW),
      posix_acl_helper::User(target_uid, posix_acl_helper::kPermRead),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermNone),
      posix_acl_helper::Mask(posix_acl_helper::kPermRead),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };
  const std::vector<posix_acl_helper::AclEntry> updated_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRW),
      posix_acl_helper::User(target_uid, posix_acl_helper::kPermRW),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermNone),
      posix_acl_helper::Mask(posix_acl_helper::kPermRW),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };
  const std::vector<posix_acl_helper::AclEntry> dir_access_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRWX),
      posix_acl_helper::User(target_uid, posix_acl_helper::kPermRX),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermNone),
      posix_acl_helper::Mask(posix_acl_helper::kPermRX),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };
  const std::vector<posix_acl_helper::AclEntry> dir_default_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRWX),
      posix_acl_helper::User(target_uid, posix_acl_helper::kPermRead),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermRX),
      posix_acl_helper::Mask(posix_acl_helper::kPermRX),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };

  const std::string lower_only = lower_ + "/ro_upper_lower_only";
  ASSERT_TRUE(files::WriteFile(lower_only, "lower_only"));
  ASSERT_THAT(chmod(lower_only.c_str(), 0600), SyscallSucceeds());

  const std::string lower_with_acl = lower_ + "/ro_upper_lower_acl";
  ASSERT_TRUE(files::WriteFile(lower_with_acl, "lower_acl"));
  ASSERT_THAT(posix_acl_helper::SetAcl(lower_with_acl, posix_acl_helper::kAccessXattr, file_acl),
              SyscallSucceeds());

  const std::string lower_dir = lower_ + "/ro_upper_lower_dir";
  ASSERT_THAT(mkdir(lower_dir.c_str(), 0700), SyscallSucceeds());
  ASSERT_THAT(posix_acl_helper::SetAcl(lower_dir, posix_acl_helper::kAccessXattr, dir_access_acl),
              SyscallSucceeds());
  ASSERT_THAT(posix_acl_helper::SetAcl(lower_dir, posix_acl_helper::kDefaultXattr, dir_default_acl),
              SyscallSucceeds());

  const std::string upper_with_acl = upper_ + "/ro_upper_file";
  ASSERT_TRUE(files::WriteFile(upper_with_acl, "upper_acl"));
  ASSERT_THAT(posix_acl_helper::SetAcl(upper_with_acl, posix_acl_helper::kAccessXattr, file_acl),
              SyscallSucceeds());

  const std::string upper_no_acl = upper_ + "/ro_upper_no_acl";
  ASSERT_TRUE(files::WriteFile(upper_no_acl, "upper_no_acl"));
  ASSERT_THAT(chmod(upper_no_acl.c_str(), 0600), SyscallSucceeds());

  // Mount `overlay_` read-write, then remount the backing `upper_base_` read-only so ACL mutations
  // pass VFS's overlay mount check and hit OverlayFS's read-only upper check.
  ASSERT_NO_FATAL_FAILURE(MountOverlay());
  ASSERT_THAT(mount(nullptr, upper_base_.c_str(), nullptr, MS_REMOUNT | MS_RDONLY, nullptr),
              SyscallSucceeds());

  const std::string overlay_lower_only = overlay_ + "/ro_upper_lower_only";
  const std::string overlay_lower_acl = overlay_ + "/ro_upper_lower_acl";
  const std::string overlay_lower_dir = overlay_ + "/ro_upper_lower_dir";
  const std::string overlay_upper_acl = overlay_ + "/ro_upper_file";
  const std::string overlay_upper_no_acl = overlay_ + "/ro_upper_no_acl";
  const std::vector<uint8_t> header_only_payload = posix_acl_helper::EncodeAcl({});

  fbl::unique_fd lower_acl_fd(open(overlay_lower_acl.c_str(), O_RDONLY));
  ASSERT_THAT(lower_acl_fd.get(), SyscallSucceeds());
  fbl::unique_fd upper_acl_fd(open(overlay_upper_acl.c_str(), O_RDONLY));
  ASSERT_THAT(upper_acl_fd.get(), SyscallSucceeds());

  // Reads remain permitted across lower-only and upper nodes.
  EXPECT_THAT(posix_acl_helper::GetAcl(overlay_lower_acl, posix_acl_helper::kAccessXattr),
              SyscallResultIsOk(file_acl));
  EXPECT_THAT(posix_acl_helper::GetAcl(overlay_lower_dir, posix_acl_helper::kAccessXattr),
              SyscallResultIsOk(dir_access_acl));
  EXPECT_THAT(posix_acl_helper::GetAcl(overlay_lower_dir, posix_acl_helper::kDefaultXattr),
              SyscallResultIsOk(dir_default_acl));
  EXPECT_THAT(posix_acl_helper::GetAcl(overlay_upper_acl, posix_acl_helper::kAccessXattr),
              SyscallResultIsOk(file_acl));
  EXPECT_THAT(posix_acl_helper::GetAcl(overlay_upper_no_acl, posix_acl_helper::kAccessXattr),
              SyscallResultIsErrno(ENODATA));

  // VFS checks precede OverlayFS's read-only upper check: setting a default ACL on a regular file
  // fails with EACCES, removing a default ACL on a regular file succeeds without copy-up, and an
  // unprivileged caller gets EPERM before EROFS.
  EXPECT_THAT(
      posix_acl_helper::SetAcl(overlay_lower_only, posix_acl_helper::kDefaultXattr, updated_acl),
      SyscallFailsWithErrno(EACCES));
  EXPECT_THAT(removexattr(overlay_lower_only.c_str(), posix_acl_helper::kDefaultXattr),
              SyscallSucceeds());
  if (test_helper::CanSwitchUids()) {
    ASSERT_NO_FATAL_FAILURE(RunAsUser(kDeniedUid, kDeniedGid, [&] {
      EXPECT_THAT(
          posix_acl_helper::SetAcl(overlay_lower_acl, posix_acl_helper::kAccessXattr, updated_acl),
          SyscallFailsWithErrno(EPERM));
      EXPECT_THAT(removexattr(overlay_lower_acl.c_str(), posix_acl_helper::kAccessXattr),
                  SyscallFailsWithErrno(EPERM));
      EXPECT_THAT(
          posix_acl_helper::SetAcl(overlay_upper_acl, posix_acl_helper::kAccessXattr, updated_acl),
          SyscallFailsWithErrno(EPERM));
      EXPECT_THAT(removexattr(overlay_upper_acl.c_str(), posix_acl_helper::kAccessXattr),
                  SyscallFailsWithErrno(EPERM));
    }));
  } else {
    ASSERT_FALSE(test_helper::IsStarnix())
        << "Starnix syscall test must support multi-UID switching.";
  }

  // Clearing an absent access ACL on a lower-only node under a read-only upper mount returns EROFS
  // on Linux < 6.7 (including Starnix 6.6.30, where `ovl_set_or_remove_acl` checks upper write
  // access before checking lower ACLs) and ENODATA on Linux >= 6.7 (ahead of EROFS, without
  // copy-up). Clearing an ACL-less upper node always returns EROFS.
  const int absent_lower_acl_errno = test_helper::IsKernelVersionAtLeast(6, 7) ? ENODATA : EROFS;
  EXPECT_THAT(removexattr(overlay_lower_only.c_str(), posix_acl_helper::kAccessXattr),
              SyscallFailsWithErrno(absent_lower_acl_errno));
  EXPECT_THAT(setxattr(overlay_lower_only.c_str(), posix_acl_helper::kAccessXattr, "", 0, 0),
              SyscallFailsWithErrno(absent_lower_acl_errno));
  EXPECT_THAT(setxattr(overlay_lower_only.c_str(), posix_acl_helper::kAccessXattr,
                       header_only_payload.data(), header_only_payload.size(), 0),
              SyscallFailsWithErrno(absent_lower_acl_errno));

  EXPECT_THAT(removexattr(overlay_upper_no_acl.c_str(), posix_acl_helper::kAccessXattr),
              SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(setxattr(overlay_upper_no_acl.c_str(), posix_acl_helper::kAccessXattr, "", 0, 0),
              SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(setxattr(overlay_upper_no_acl.c_str(), posix_acl_helper::kAccessXattr,
                       header_only_payload.data(), header_only_payload.size(), 0),
              SyscallFailsWithErrno(EROFS));

  // ACL writes on lower-only and upper nodes and removals of present ACLs fail with EROFS.
  EXPECT_THAT(
      posix_acl_helper::SetAcl(overlay_lower_only, posix_acl_helper::kAccessXattr, updated_acl),
      SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(
      posix_acl_helper::SetAcl(overlay_lower_acl, posix_acl_helper::kAccessXattr, updated_acl),
      SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(
      posix_acl_helper::FSetAcl(lower_acl_fd.get(), posix_acl_helper::kAccessXattr, updated_acl),
      SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(removexattr(overlay_lower_acl.c_str(), posix_acl_helper::kAccessXattr),
              SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(fremovexattr(lower_acl_fd.get(), posix_acl_helper::kAccessXattr),
              SyscallFailsWithErrno(EROFS));

  EXPECT_THAT(
      posix_acl_helper::SetAcl(overlay_lower_dir, posix_acl_helper::kAccessXattr, dir_access_acl),
      SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(
      posix_acl_helper::SetAcl(overlay_lower_dir, posix_acl_helper::kDefaultXattr, dir_default_acl),
      SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(removexattr(overlay_lower_dir.c_str(), posix_acl_helper::kAccessXattr),
              SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(removexattr(overlay_lower_dir.c_str(), posix_acl_helper::kDefaultXattr),
              SyscallFailsWithErrno(EROFS));

  EXPECT_THAT(
      posix_acl_helper::SetAcl(overlay_upper_acl, posix_acl_helper::kAccessXattr, updated_acl),
      SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(
      posix_acl_helper::FSetAcl(upper_acl_fd.get(), posix_acl_helper::kAccessXattr, updated_acl),
      SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(removexattr(overlay_upper_acl.c_str(), posix_acl_helper::kAccessXattr),
              SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(fremovexattr(upper_acl_fd.get(), posix_acl_helper::kAccessXattr),
              SyscallFailsWithErrno(EROFS));

  // Lower-only nodes were not promoted to `upper_` and existing ACLs remain intact.
  struct stat st{};
  EXPECT_THAT(lstat((upper_ + "/ro_upper_lower_only").c_str(), &st), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(lstat((upper_ + "/ro_upper_lower_acl").c_str(), &st), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(lstat((upper_ + "/ro_upper_lower_dir").c_str(), &st), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(posix_acl_helper::GetAcl(overlay_lower_only, posix_acl_helper::kAccessXattr),
              SyscallResultIsErrno(ENODATA));
  EXPECT_THAT(posix_acl_helper::GetAcl(overlay_lower_acl, posix_acl_helper::kAccessXattr),
              SyscallResultIsOk(file_acl));
  EXPECT_THAT(posix_acl_helper::GetAcl(overlay_lower_dir, posix_acl_helper::kAccessXattr),
              SyscallResultIsOk(dir_access_acl));
  EXPECT_THAT(posix_acl_helper::GetAcl(overlay_lower_dir, posix_acl_helper::kDefaultXattr),
              SyscallResultIsOk(dir_default_acl));
  EXPECT_THAT(posix_acl_helper::GetAcl(overlay_upper_acl, posix_acl_helper::kAccessXattr),
              SyscallResultIsOk(file_acl));
}

TEST_F(OverlayFsPosixAclTest, ChmodMaskSyncAndChownAcrossLayers) {
  ASSERT_NO_FATAL_FAILURE(RequireUidSwitchingAndCapabilities({
      {CAP_CHOWN, "CAP_CHOWN"},
      {CAP_DAC_OVERRIDE, "CAP_DAC_OVERRIDE"},
      {CAP_FOWNER, "CAP_FOWNER"},
  }));
  if (IsSkipped()) {
    return;
  }

  const std::string lower_chmod = lower_ + "/lower_chmod";
  ASSERT_TRUE(files::WriteFile(lower_chmod, "chmod"));
  const std::vector<posix_acl_helper::AclEntry> rw_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRW),
      posix_acl_helper::User(kGrantedUid, posix_acl_helper::kPermRW),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermNone),
      posix_acl_helper::Mask(posix_acl_helper::kPermRW),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };
  ASSERT_THAT(posix_acl_helper::SetAcl(lower_chmod, posix_acl_helper::kAccessXattr, rw_acl),
              SyscallSucceeds());

  const std::string lower_chown = lower_ + "/lower_chown";
  ASSERT_TRUE(files::WriteFile(lower_chown, "chown"));
  const std::vector<posix_acl_helper::AclEntry> ro_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRW),
      posix_acl_helper::User(kGrantedUid, posix_acl_helper::kPermRead),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermRead),
      posix_acl_helper::Mask(posix_acl_helper::kPermRead),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };
  ASSERT_THAT(posix_acl_helper::SetAcl(lower_chown, posix_acl_helper::kAccessXattr, ro_acl),
              SyscallSucceeds());
  ASSERT_THAT(chown(lower_chown.c_str(), kOwnerUid, kOwnerGid), SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(MountOverlay());

  const std::string overlay_chmod = overlay_ + "/lower_chmod";

  // `chmod(0600)` on a lower-only file copies up and masks out `kGrantedUid`, leaving lower intact.
  ASSERT_THAT(chmod(overlay_chmod.c_str(), 0600), SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(ExpectOverlayAndUpperMode("/lower_chmod", 0600u));
  const std::vector<posix_acl_helper::AclEntry> masked_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRW),
      posix_acl_helper::User(kGrantedUid, posix_acl_helper::kPermRW),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermNone),
      posix_acl_helper::Mask(posix_acl_helper::kPermNone),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };
  ExpectOverlayAndUpperAccessAcl("/lower_chmod", masked_acl);
  EXPECT_THAT(posix_acl_helper::GetAcl(lower_chmod, posix_acl_helper::kAccessXattr),
              SyscallResultIsOk(rw_acl));

  ASSERT_NO_FATAL_FAILURE(RunAsUser(kGrantedUid, kGrantedGid, [&] {
    EXPECT_THAT(open(overlay_chmod.c_str(), O_RDONLY), SyscallFailsWithErrno(EACCES));
  }));

  // `chmod(0404)` updates `ACL_USER_OBJ` (read-only) and `ACL_OTHER` (read-only) alongside
  // `ACL_MASK` (none) across both `overlay_` and `upper_`, while leaving lower intact. Because
  // `S_IRWXG` (`ACL_MASK`) is zero, Linux skips ACL evaluation and falls back to `Other` (`04`),
  // so `kGrantedUid` also opens `O_RDONLY` cleanly and fails `O_WRONLY` with `EACCES`.
  ASSERT_THAT(chmod(overlay_chmod.c_str(), 0404), SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(ExpectOverlayAndUpperMode("/lower_chmod", 0404u));
  const std::vector<posix_acl_helper::AclEntry> owner_other_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRead),
      posix_acl_helper::User(kGrantedUid, posix_acl_helper::kPermRW),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermNone),
      posix_acl_helper::Mask(posix_acl_helper::kPermNone),
      posix_acl_helper::Other(posix_acl_helper::kPermRead),
  };
  ExpectOverlayAndUpperAccessAcl("/lower_chmod", owner_other_acl);
  EXPECT_THAT(posix_acl_helper::GetAcl(lower_chmod, posix_acl_helper::kAccessXattr),
              SyscallResultIsOk(rw_acl));
  for (const auto& [uid, gid] : std::array<std::pair<uid_t, gid_t>, 2>{
           {{kDeniedUid, kDeniedGid}, {kGrantedUid, kGrantedGid}},
       }) {
    ASSERT_NO_FATAL_FAILURE(RunAsUser(uid, gid, [&] {
      fbl::unique_fd rfd(open(overlay_chmod.c_str(), O_RDONLY));
      EXPECT_THAT(rfd.get(), SyscallSucceeds());
      EXPECT_THAT(open(overlay_chmod.c_str(), O_WRONLY), SyscallFailsWithErrno(EACCES));
    }));
  }

  // `chmod(0660)` restores `ACL_USER_OBJ`, `ACL_MASK`, and `ACL_OTHER` so `kGrantedUid` regains
  // read/write access and `kDeniedUid` loses read access.
  ASSERT_THAT(chmod(overlay_chmod.c_str(), 0660), SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(ExpectOverlayAndUpperMode("/lower_chmod", 0660u));
  ExpectOverlayAndUpperAccessAcl("/lower_chmod", rw_acl);
  ASSERT_NO_FATAL_FAILURE(RunAsUser(kGrantedUid, kGrantedGid, [&] {
    fbl::unique_fd fd(open(overlay_chmod.c_str(), O_RDWR));
    EXPECT_THAT(fd.get(), SyscallSucceeds());
  }));
  ASSERT_NO_FATAL_FAILURE(RunAsUser(kDeniedUid, kDeniedGid, [&] {
    EXPECT_THAT(open(overlay_chmod.c_str(), O_RDONLY), SyscallFailsWithErrno(EACCES));
  }));

  // `chown` on a lower-only file copies up and re-binds `ACL_USER_OBJ` and `ACL_GROUP_OBJ` to
  // the new owner and group while preserving the named user's ACL entry and leaving lower intact.
  const std::string overlay_chown = overlay_ + "/lower_chown";
  const std::string upper_chown = upper_ + "/lower_chown";
  ASSERT_THAT(chown(overlay_chown.c_str(), kDeniedUid, kFileGid), SyscallSucceeds());
  for (const std::string& path : {overlay_chown, upper_chown}) {
    SCOPED_TRACE(path);
    struct stat st{};
    ASSERT_THAT(stat(path.c_str(), &st), SyscallSucceeds());
    EXPECT_EQ(st.st_mode & 07777u, 0640u);
    EXPECT_EQ(st.st_uid, kDeniedUid);
    EXPECT_EQ(st.st_gid, kFileGid);
    EXPECT_THAT(posix_acl_helper::GetAcl(path, posix_acl_helper::kAccessXattr),
                SyscallResultIsOk(ro_acl));
  }
  {
    struct stat lower_st{};
    ASSERT_THAT(stat(lower_chown.c_str(), &lower_st), SyscallSucceeds());
    EXPECT_EQ(lower_st.st_mode & 07777u, 0640u);
    EXPECT_EQ(lower_st.st_uid, kOwnerUid);
    EXPECT_EQ(lower_st.st_gid, kOwnerGid);
    EXPECT_THAT(posix_acl_helper::GetAcl(lower_chown, posix_acl_helper::kAccessXattr),
                SyscallResultIsOk(ro_acl));
  }
  ASSERT_NO_FATAL_FAILURE(RunAsUser(kDeniedUid, kDeniedGid, [&] {
    fbl::unique_fd fd(open(overlay_chown.c_str(), O_RDWR));
    EXPECT_THAT(fd.get(), SyscallSucceeds());
  }));
  ASSERT_NO_FATAL_FAILURE(RunAsUser(kOwnerUid, kOwnerGid, [&] {
    EXPECT_THAT(open(overlay_chown.c_str(), O_RDONLY), SyscallFailsWithErrno(EACCES));
  }));
  ASSERT_NO_FATAL_FAILURE(RunAsUser(kOwnerUid, kFileGid, [&] {
    fbl::unique_fd rfd(open(overlay_chown.c_str(), O_RDONLY));
    EXPECT_THAT(rfd.get(), SyscallSucceeds());
    EXPECT_THAT(open(overlay_chown.c_str(), O_WRONLY), SyscallFailsWithErrno(EACCES));
  }));
  ASSERT_NO_FATAL_FAILURE(RunAsUser(kGrantedUid, kGrantedGid, [&] {
    fbl::unique_fd rfd(open(overlay_chown.c_str(), O_RDONLY));
    EXPECT_THAT(rfd.get(), SyscallSucceeds());
    EXPECT_THAT(open(overlay_chown.c_str(), O_WRONLY), SyscallFailsWithErrno(EACCES));
  }));
}

TEST_F(OverlayFsPosixAclTest, SetAclSgidClearingChecksCallerCreds) {
  ASSERT_NO_FATAL_FAILURE(RequireUidSwitchingAndCapabilities({
      {CAP_CHOWN, "CAP_CHOWN"},
      {CAP_DAC_OVERRIDE, "CAP_DAC_OVERRIDE"},
      {CAP_FOWNER, "CAP_FOWNER"},
      {CAP_FSETID, "CAP_FSETID"},
  }));
  if (IsSkipped()) {
    return;
  }

  const std::string lower_clear = lower_ + "/clear_sgid";
  const std::string lower_clear_minimal = lower_ + "/clear_sgid_minimal";
  const std::string lower_keep = lower_ + "/keep_sgid";
  for (const std::string& path : {lower_clear, lower_clear_minimal, lower_keep}) {
    ASSERT_TRUE(files::WriteFile(path, "sgid"));
    ASSERT_THAT(chown(path.c_str(), kOwnerUid, kFileGid), SyscallSucceeds());
    ASSERT_THAT(chmod(path.c_str(), S_ISGID | 0610), SyscallSucceeds());
  }

  ASSERT_NO_FATAL_FAILURE(MountOverlay());

  const std::vector<posix_acl_helper::AclEntry> new_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRW),
      posix_acl_helper::User(kGrantedUid, posix_acl_helper::kPermRead),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermRX),
      posix_acl_helper::Mask(posix_acl_helper::kPermRX),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };

  // Case 1: Root mounter holds CAP_FSETID, but unprivileged owner is not in `kFileGid` and lacks
  // CAP_FSETID -> `SetAcl` updates permission bits (`02610 -> 0650`) and clears S_ISGID on both
  // overlay and upper.
  ASSERT_NO_FATAL_FAILURE(RunAsUser(kOwnerUid, kOwnerGid, [&] {
    ASSERT_THAT(
        posix_acl_helper::SetAcl(overlay_ + "/clear_sgid", posix_acl_helper::kAccessXattr, new_acl),
        SyscallSucceeds());
  }));
  ASSERT_NO_FATAL_FAILURE(ExpectOverlayAndUpperMode("/clear_sgid", 0650u));
  ExpectOverlayAndUpperAccessAcl("/clear_sgid", new_acl);

  // Case 2: Both caller (unprivileged owner in `kFileGid`) and mounter (holds CAP_FSETID) satisfy
  // the check -> `SetAcl` updates permission bits (`02610 -> 02650`) while preserving S_ISGID on
  // both overlay and upper.
  ASSERT_NO_FATAL_FAILURE(RunAsUser(kOwnerUid, kFileGid, [&] {
    ASSERT_THAT(
        posix_acl_helper::SetAcl(overlay_ + "/keep_sgid", posix_acl_helper::kAccessXattr, new_acl),
        SyscallSucceeds());
  }));
  ASSERT_NO_FATAL_FAILURE(
      ExpectOverlayAndUpperMode("/keep_sgid", static_cast<mode_t>(S_ISGID | 0650)));
  ExpectOverlayAndUpperAccessAcl("/keep_sgid", new_acl);

  // Case 3: Setting a minimal 3-entry access ACL as an unprivileged owner outside `kFileGid`
  // still copies up the lower-only file, clears S_ISGID (`02610 -> 0650`) on both overlay and
  // upper, and leaves `system.posix_acl_access` absent (`ENODATA`).
  const std::vector<posix_acl_helper::AclEntry> minimal_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRW),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermRX),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };
  ASSERT_NO_FATAL_FAILURE(RunAsUser(kOwnerUid, kOwnerGid, [&] {
    ASSERT_THAT(posix_acl_helper::SetAcl(overlay_ + "/clear_sgid_minimal",
                                         posix_acl_helper::kAccessXattr, minimal_acl),
                SyscallSucceeds());
  }));
  ASSERT_NO_FATAL_FAILURE(ExpectOverlayAndUpperMode("/clear_sgid_minimal", 0650u));
  ExpectOverlayAndUpperAccessAcl("/clear_sgid_minimal", std::nullopt);
}

TEST_F(OverlayFsPosixAclTest, SetAclSgidClearingWhenMounterLacksCapFsetid) {
  ASSERT_NO_FATAL_FAILURE(RequireUidSwitchingAndCapabilities({
      {CAP_CHOWN, "CAP_CHOWN"},
      {CAP_DAC_OVERRIDE, "CAP_DAC_OVERRIDE"},
      {CAP_FSETID, "CAP_FSETID"},
  }));
  if (IsSkipped()) {
    return;
  }

  // Case 1: Mounter lacks CAP_FSETID and is not in `kFileGid`, while caller holds CAP_FSETID ->
  // S_ISGID must be cleared on both overlay and upper.
  const std::string lower_clear = lower_ + "/mounter_no_fsetid_clear";
  ASSERT_TRUE(files::WriteFile(lower_clear, "sgid"));
  ASSERT_THAT(chown(lower_clear.c_str(), geteuid(), kFileGid), SyscallSucceeds());
  ASSERT_THAT(chmod(lower_clear.c_str(), S_ISGID | 0610), SyscallSucceeds());

  // Case 2: Mounter lacks CAP_FSETID but belongs to `kGrantedGid` via supplementary groups, and
  // caller holds CAP_FSETID -> `SetAcl` updates permission bits (`02610 -> 02650`) while
  // preserving S_ISGID on both overlay and upper.
  const std::string lower_keep = lower_ + "/mounter_no_fsetid_keep_supp_group";
  ASSERT_TRUE(files::WriteFile(lower_keep, "sgid"));
  ASSERT_THAT(chown(lower_keep.c_str(), geteuid(), kGrantedGid), SyscallSucceeds());
  ASSERT_THAT(chmod(lower_keep.c_str(), S_ISGID | 0610), SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(MountOverlayAsMounter([&] {
    const gid_t mounter_group = kGrantedGid;
    ASSERT_THAT(setgroups(1, &mounter_group), SyscallSucceeds());
    test_helper::UnsetCapabilityEffective(CAP_FSETID);
  }));

  const std::vector<posix_acl_helper::AclEntry> new_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRW),
      posix_acl_helper::User(kGrantedUid, posix_acl_helper::kPermRead),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermRX),
      posix_acl_helper::Mask(posix_acl_helper::kPermRX),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };
  ASSERT_THAT(posix_acl_helper::SetAcl(overlay_ + "/mounter_no_fsetid_clear",
                                       posix_acl_helper::kAccessXattr, new_acl),
              SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(ExpectOverlayAndUpperMode("/mounter_no_fsetid_clear", 0650u));
  ExpectOverlayAndUpperAccessAcl("/mounter_no_fsetid_clear", new_acl);

  ASSERT_THAT(posix_acl_helper::SetAcl(overlay_ + "/mounter_no_fsetid_keep_supp_group",
                                       posix_acl_helper::kAccessXattr, new_acl),
              SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(ExpectOverlayAndUpperMode("/mounter_no_fsetid_keep_supp_group",
                                                    static_cast<mode_t>(S_ISGID | 0650)));
  ExpectOverlayAndUpperAccessAcl("/mounter_no_fsetid_keep_supp_group", new_acl);
}

TEST_F(OverlayFsPosixAclTest, MounterWithoutCapFownerDeniesAclMutation) {
  ASSERT_NO_FATAL_FAILURE(RequireUidSwitchingAndCapabilities({
      {CAP_CHOWN, "CAP_CHOWN"},
      {CAP_DAC_OVERRIDE, "CAP_DAC_OVERRIDE"},
      {CAP_FOWNER, "CAP_FOWNER"},
  }));
  if (IsSkipped()) {
    return;
  }

  // Mounter without CAP_FOWNER: SetAcl and removexattr on upper-backed and unpromoted lower-only
  // files owned by an unprivileged user fail with EPERM even when the caller is the file owner or
  // holds CAP_FOWNER (matching Linux `ovl_set_or_remove_acl`, copy-up promotes lower-only files
  // with their existing owner, mode, and ACL preserved before the mounter ownership/CAP_FOWNER
  // check rejects the mutation, while removing an absent ACL on a lower-only file returns ENODATA
  // without copy-up). A mounter-owned file still succeeds as a positive control.
  const std::vector<posix_acl_helper::AclEntry> initial_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRW),
      posix_acl_helper::User(kGrantedUid, posix_acl_helper::kPermRead),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermNone),
      posix_acl_helper::Mask(posix_acl_helper::kPermRead),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };
  const std::vector<posix_acl_helper::AclEntry> updated_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRW),
      posix_acl_helper::User(kGrantedUid, posix_acl_helper::kPermRW),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermNone),
      posix_acl_helper::Mask(posix_acl_helper::kPermRW),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };

  auto stage_file = [&](const std::string& path, const std::string& contents,
                        const std::optional<std::vector<posix_acl_helper::AclEntry>>& acl,
                        uid_t uid, gid_t gid) {
    ASSERT_TRUE(files::WriteFile(path, contents));
    if (acl.has_value()) {
      ASSERT_THAT(posix_acl_helper::SetAcl(path, posix_acl_helper::kAccessXattr, *acl),
                  SyscallSucceeds());
    }
    ASSERT_THAT(chown(path.c_str(), uid, gid), SyscallSucceeds());
  };

  const std::string upper_file = upper_ + "/owned_file";
  ASSERT_NO_FATAL_FAILURE(stage_file(upper_file, "upper", initial_acl, kOwnerUid, kOwnerGid));

  const std::string lower_owned_file = lower_ + "/lower_owned_file";
  ASSERT_NO_FATAL_FAILURE(stage_file(lower_owned_file, "lower", initial_acl, kOwnerUid, kOwnerGid));

  const std::string lower_owned_remove_file = lower_ + "/lower_owned_remove_file";
  ASSERT_NO_FATAL_FAILURE(
      stage_file(lower_owned_remove_file, "lower_remove", initial_acl, kOwnerUid, kOwnerGid));

  const std::string lower_owned_no_acl_file = lower_ + "/lower_owned_no_acl_file";
  ASSERT_NO_FATAL_FAILURE(
      stage_file(lower_owned_no_acl_file, "lower_no_acl", std::nullopt, kOwnerUid, kOwnerGid));

  const std::string lower_mounter_file = lower_ + "/mounter_owned_file";
  ASSERT_NO_FATAL_FAILURE(
      stage_file(lower_mounter_file, "mounter", initial_acl, geteuid(), getegid()));

  ASSERT_NO_FATAL_FAILURE(
      MountOverlayAsMounter([&] { test_helper::UnsetCapabilityEffective(CAP_FOWNER); }));

  const std::string overlay_file = overlay_ + "/owned_file";
  const std::string overlay_lower_owned = overlay_ + "/lower_owned_file";
  const std::string upper_lower_owned = upper_ + "/lower_owned_file";
  for (const std::string& path : {overlay_file, overlay_lower_owned}) {
    SCOPED_TRACE(path);
    EXPECT_THAT(posix_acl_helper::SetAcl(path, posix_acl_helper::kAccessXattr, updated_acl),
                SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(removexattr(path.c_str(), posix_acl_helper::kAccessXattr),
                SyscallFailsWithErrno(EPERM));
    ASSERT_NO_FATAL_FAILURE(RunAsUser(kOwnerUid, kOwnerGid, [&] {
      EXPECT_THAT(posix_acl_helper::SetAcl(path, posix_acl_helper::kAccessXattr, updated_acl),
                  SyscallFailsWithErrno(EPERM));
      EXPECT_THAT(removexattr(path.c_str(), posix_acl_helper::kAccessXattr),
                  SyscallFailsWithErrno(EPERM));
    }));
  }

  // Test `removexattr` first on an unpromoted lower-only file carrying `initial_acl` so
  // `removexattr` itself exercises copy-up before mounter `EPERM`.
  const std::string overlay_lower_owned_remove = overlay_ + "/lower_owned_remove_file";
  const std::string upper_lower_owned_remove = upper_ + "/lower_owned_remove_file";
  EXPECT_THAT(removexattr(overlay_lower_owned_remove.c_str(), posix_acl_helper::kAccessXattr),
              SyscallFailsWithErrno(EPERM));
  ASSERT_NO_FATAL_FAILURE(RunAsUser(kOwnerUid, kOwnerGid, [&] {
    EXPECT_THAT(removexattr(overlay_lower_owned_remove.c_str(), posix_acl_helper::kAccessXattr),
                SyscallFailsWithErrno(EPERM));
  }));

  for (const std::string& upper_path : {upper_lower_owned, upper_lower_owned_remove}) {
    SCOPED_TRACE(upper_path);
    struct stat st{};
    ASSERT_THAT(lstat(upper_path.c_str(), &st), SyscallSucceeds());
    EXPECT_EQ(st.st_uid, kOwnerUid);
    EXPECT_EQ(st.st_gid, kOwnerGid);
    EXPECT_EQ(st.st_mode & 07777u, 0640u);
  }
  for (const std::string& path : {
           overlay_file,
           upper_file,
           overlay_lower_owned,
           upper_lower_owned,
           lower_owned_file,
           overlay_lower_owned_remove,
           upper_lower_owned_remove,
           lower_owned_remove_file,
       }) {
    SCOPED_TRACE(path);
    EXPECT_THAT(posix_acl_helper::GetAcl(path, posix_acl_helper::kAccessXattr),
                SyscallResultIsOk(initial_acl));
  }

  // Removing an absent ACL on an unpromoted lower-only file returns ENODATA without copy-up even
  // when the mounter lacks CAP_FOWNER.
  const std::string overlay_lower_owned_no_acl = overlay_ + "/lower_owned_no_acl_file";
  const std::string upper_lower_owned_no_acl = upper_ + "/lower_owned_no_acl_file";
  EXPECT_THAT(removexattr(overlay_lower_owned_no_acl.c_str(), posix_acl_helper::kAccessXattr),
              SyscallFailsWithErrno(ENODATA));
  ASSERT_NO_FATAL_FAILURE(RunAsUser(kOwnerUid, kOwnerGid, [&] {
    EXPECT_THAT(removexattr(overlay_lower_owned_no_acl.c_str(), posix_acl_helper::kAccessXattr),
                SyscallFailsWithErrno(ENODATA));
  }));
  {
    struct stat st{};
    EXPECT_THAT(lstat(upper_lower_owned_no_acl.c_str(), &st), SyscallFailsWithErrno(ENOENT));
  }
  for (const std::string& path : {overlay_lower_owned_no_acl, lower_owned_no_acl_file}) {
    SCOPED_TRACE(path);
    EXPECT_THAT(posix_acl_helper::GetAcl(path, posix_acl_helper::kAccessXattr),
                SyscallResultIsErrno(ENODATA));
  }

  // Positive control: mounter owns `mounter_owned_file`, so `SetAcl` (copying up) and
  // `removexattr` succeed without CAP_FOWNER.
  const std::string overlay_mounter_file = overlay_ + "/mounter_owned_file";
  ASSERT_THAT(
      posix_acl_helper::SetAcl(overlay_mounter_file, posix_acl_helper::kAccessXattr, updated_acl),
      SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(ExpectOverlayAndUpperMode("/mounter_owned_file", 0660u));
  ExpectOverlayAndUpperAccessAcl("/mounter_owned_file", updated_acl);
  ASSERT_THAT(removexattr(overlay_mounter_file.c_str(), posix_acl_helper::kAccessXattr),
              SyscallSucceeds());
  ExpectOverlayAndUpperAccessAcl("/mounter_owned_file", std::nullopt);
  EXPECT_THAT(posix_acl_helper::GetAcl(lower_mounter_file, posix_acl_helper::kAccessXattr),
              SyscallResultIsOk(initial_acl));
}

TEST_F(OverlayFsPosixAclTest, GroupAclEnforcementAndMaskSyncAcrossCopyUp) {
  ASSERT_NO_FATAL_FAILURE(RequireUidSwitchingAndCapabilities({
      {CAP_CHOWN, "CAP_CHOWN"},
      {CAP_DAC_OVERRIDE, "CAP_DAC_OVERRIDE"},
      {CAP_FOWNER, "CAP_FOWNER"},
  }));
  if (IsSkipped()) {
    return;
  }

  // GroupObj / named Group ACL enforcement across copy-up (including supplementary groups).
  const std::vector<posix_acl_helper::AclEntry> group_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRW),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermRead),
      posix_acl_helper::Group(kNamedAclGid, posix_acl_helper::kPermRW),
      posix_acl_helper::Mask(posix_acl_helper::kPermRW),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };
  const std::string lower_group_file = lower_ + "/group_acl_file";
  ASSERT_TRUE(files::WriteFile(lower_group_file, "lower"));
  ASSERT_THAT(posix_acl_helper::SetAcl(lower_group_file, posix_acl_helper::kAccessXattr, group_acl),
              SyscallSucceeds());
  ASSERT_THAT(chown(lower_group_file.c_str(), kOwnerUid, kFileGid), SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(MountOverlay());

  const std::string overlay_group_file = overlay_ + "/group_acl_file";
  const std::string upper_group_file = upper_ + "/group_acl_file";

  auto verify_group_enforcement = [&](bool expect_group_read, bool expect_rw_via_named_group,
                                      bool test_open_rdwr) {
    // Primary GID matching GroupObj grants read-only access when unmasked (always denies write).
    ASSERT_NO_FATAL_FAILURE(RunAsUser(kDeniedUid, kFileGid, [&] {
      if (expect_group_read) {
        fbl::unique_fd rfd(open(overlay_group_file.c_str(), O_RDONLY));
        EXPECT_THAT(rfd.get(), SyscallSucceeds());
      } else {
        EXPECT_THAT(access(overlay_group_file.c_str(), R_OK), SyscallFailsWithErrno(EACCES));
        EXPECT_THAT(open(overlay_group_file.c_str(), O_RDONLY), SyscallFailsWithErrno(EACCES));
      }
      EXPECT_THAT(open(overlay_group_file.c_str(), O_RDWR), SyscallFailsWithErrno(EACCES));
    }));

    // Supplementary GID matching named Group grants read (and write when unmasked).
    ASSERT_NO_FATAL_FAILURE(RunAsUser(
        kDeniedUid, kDeniedGid,
        [&] {
          if (expect_group_read) {
            fbl::unique_fd rfd(open(overlay_group_file.c_str(), O_RDONLY));
            EXPECT_THAT(rfd.get(), SyscallSucceeds());
          } else {
            EXPECT_THAT(open(overlay_group_file.c_str(), O_RDONLY), SyscallFailsWithErrno(EACCES));
          }
          if (!expect_rw_via_named_group) {
            EXPECT_THAT(access(overlay_group_file.c_str(), R_OK | W_OK),
                        SyscallFailsWithErrno(EACCES));
            EXPECT_THAT(open(overlay_group_file.c_str(), O_RDWR), SyscallFailsWithErrno(EACCES));
          } else {
            EXPECT_THAT(access(overlay_group_file.c_str(), R_OK | W_OK), SyscallSucceeds());
            if (test_open_rdwr) {
              fbl::unique_fd rwfd(open(overlay_group_file.c_str(), O_RDWR));
              EXPECT_THAT(rwfd.get(), SyscallSucceeds());
            }
          }
        },
        {kNamedAclGid}));

    // Unrelated GID hits Other(None) and is denied.
    ASSERT_NO_FATAL_FAILURE(RunAsUser(kDeniedUid, kDeniedGid, [&] {
      EXPECT_THAT(open(overlay_group_file.c_str(), O_RDONLY), SyscallFailsWithErrno(EACCES));
    }));
  };

  // Pre-copy-up enforcement leaves the file unpromoted in `upper_`.
  ASSERT_NO_FATAL_FAILURE(verify_group_enforcement(
      /*expect_group_read=*/true, /*expect_rw_via_named_group=*/true, /*test_open_rdwr=*/false));
  {
    struct stat st{};
    EXPECT_THAT(lstat(upper_group_file.c_str(), &st), SyscallFailsWithErrno(ENOENT));
  }

  // Caller in both GroupObj (R) and supplementary named Group (RW) triggers copy-up on O_RDWR.
  ASSERT_NO_FATAL_FAILURE(
      RunAsUser(kDeniedUid, kDeniedGid,
                [&] {
                  fbl::unique_fd fd(open(overlay_group_file.c_str(), O_RDWR | O_TRUNC));
                  ASSERT_THAT(fd.get(), SyscallSucceeds());
                  ASSERT_THAT(write(fd.get(), "upper", 5), SyscallSucceedsWithValue(5));
                },
                {kFileGid, kNamedAclGid}));

  EXPECT_EQ(ReadFileContent(lower_group_file), "lower");
  EXPECT_EQ(ReadFileContent(upper_group_file), "upper");
  ASSERT_NO_FATAL_FAILURE(ExpectOverlayAndUpperMode("/group_acl_file", 0660u));
  ExpectOverlayAndUpperAccessAcl("/group_acl_file", group_acl);

  // Post-copy-up enforcement preserves GroupObj, named Group, and Other semantics.
  ASSERT_NO_FATAL_FAILURE(verify_group_enforcement(
      /*expect_group_read=*/true, /*expect_rw_via_named_group=*/true, /*test_open_rdwr=*/true));

  // `chmod(0640)` by the owner restricts the ACL mask to read-only, revoking write for the named
  // Group while preserving its entry and keeping GroupObj read access intact.
  ASSERT_NO_FATAL_FAILURE(RunAsUser(kOwnerUid, kOwnerGid, [&] {
    ASSERT_THAT(chmod(overlay_group_file.c_str(), 0640), SyscallSucceeds());
  }));
  ASSERT_NO_FATAL_FAILURE(ExpectOverlayAndUpperMode("/group_acl_file", 0640u));
  const std::vector<posix_acl_helper::AclEntry> masked_read_group_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRW),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermRead),
      posix_acl_helper::Group(kNamedAclGid, posix_acl_helper::kPermRW),
      posix_acl_helper::Mask(posix_acl_helper::kPermRead),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };
  ExpectOverlayAndUpperAccessAcl("/group_acl_file", masked_read_group_acl);
  ASSERT_NO_FATAL_FAILURE(verify_group_enforcement(
      /*expect_group_read=*/true, /*expect_rw_via_named_group=*/false, /*test_open_rdwr=*/false));

  // `chmod(0600)` lowers `ACL_MASK` to none, restricting both `ACL_GROUP_OBJ` and named `ACL_GROUP`
  // read/write access while preserving their entries.
  ASSERT_NO_FATAL_FAILURE(RunAsUser(kOwnerUid, kOwnerGid, [&] {
    ASSERT_THAT(chmod(overlay_group_file.c_str(), 0600), SyscallSucceeds());
  }));
  ASSERT_NO_FATAL_FAILURE(ExpectOverlayAndUpperMode("/group_acl_file", 0600u));
  const std::vector<posix_acl_helper::AclEntry> masked_none_group_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRW),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermRead),
      posix_acl_helper::Group(kNamedAclGid, posix_acl_helper::kPermRW),
      posix_acl_helper::Mask(posix_acl_helper::kPermNone),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };
  ExpectOverlayAndUpperAccessAcl("/group_acl_file", masked_none_group_acl);
  ASSERT_NO_FATAL_FAILURE(verify_group_enforcement(
      /*expect_group_read=*/false, /*expect_rw_via_named_group=*/false, /*test_open_rdwr=*/false));

  // Re-widening via `chmod(0660)` restores `ACL_MASK` to RW and restores GroupObj read and named
  // Group write access.
  ASSERT_NO_FATAL_FAILURE(RunAsUser(kOwnerUid, kOwnerGid, [&] {
    ASSERT_THAT(chmod(overlay_group_file.c_str(), 0660), SyscallSucceeds());
  }));
  ASSERT_NO_FATAL_FAILURE(ExpectOverlayAndUpperMode("/group_acl_file", 0660u));
  ExpectOverlayAndUpperAccessAcl("/group_acl_file", group_acl);
  ASSERT_NO_FATAL_FAILURE(verify_group_enforcement(
      /*expect_group_read=*/true, /*expect_rw_via_named_group=*/true, /*test_open_rdwr=*/true));
}

TEST_F(OverlayFsPosixAclTest, DefaultAclInheritanceAcrossLayersAndBind) {
  if (!test_helper::CanSwitchUids()) {
    ASSERT_FALSE(test_helper::IsStarnix())
        << "Starnix syscall test must support multi-UID switching.";
    GTEST_SKIP() << "Multi-UID switching unavailable";
  }

  // Give `default_acl` `Other(kPermExec)` so created regular files (`0666`) and sockets (`0700`)
  // still inherit `Other(kPermNone)` while subdirectories (`0777`) inherit mode `0771`, allowing
  // `kDeniedUid` to traverse `sub` and exercise `grandchild`'s own inherited ACL directly.
  const std::vector<posix_acl_helper::AclEntry> default_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRWX),
      posix_acl_helper::User(kGrantedUid, posix_acl_helper::kPermRWX),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermRX),
      posix_acl_helper::Mask(posix_acl_helper::kPermRWX),
      posix_acl_helper::Other(posix_acl_helper::kPermExec),
  };
  const std::vector<posix_acl_helper::AclEntry> minimal_default_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRWX),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermRWX),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };
  const std::vector<std::string> lower_dir_names = {
      "lower_dir_reg", "lower_dir_link", "lower_dir_sub", "lower_dir_fifo", "lower_dir_sock",
  };
  auto create_default_acl_dir = [&](const std::string& path,
                                    const std::vector<posix_acl_helper::AclEntry>& acl) {
    SCOPED_TRACE(path);
    ASSERT_THAT(mkdir(path.c_str(), 0755), SyscallSucceeds());
    ASSERT_THAT(chmod(path.c_str(), 0755), SyscallSucceeds());
    ASSERT_THAT(posix_acl_helper::SetAcl(path, posix_acl_helper::kDefaultXattr, acl),
                SyscallSucceeds());
  };
  for (const std::string& name : lower_dir_names) {
    ASSERT_NO_FATAL_FAILURE(create_default_acl_dir(lower_ + "/" + name, default_acl));
  }
  const std::string lower_dir_minimal_name = "lower_dir_minimal";
  ASSERT_NO_FATAL_FAILURE(
      create_default_acl_dir(lower_ + "/" + lower_dir_minimal_name, minimal_default_acl));

  ASSERT_NO_FATAL_FAILURE(MountOverlay());

  const std::string upper_dir_name = "upper_dir";
  ASSERT_NO_FATAL_FAILURE(create_default_acl_dir(overlay_ + "/" + upper_dir_name, default_acl));

  const std::vector<posix_acl_helper::AclEntry> expected_file_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRW),
      posix_acl_helper::User(kGrantedUid, posix_acl_helper::kPermRWX),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermRX),
      posix_acl_helper::Mask(posix_acl_helper::kPermRW),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };
  const std::vector<posix_acl_helper::AclEntry> expected_dir_access_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRWX),
      posix_acl_helper::User(kGrantedUid, posix_acl_helper::kPermRWX),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermRX),
      posix_acl_helper::Mask(posix_acl_helper::kPermRWX),
      posix_acl_helper::Other(posix_acl_helper::kPermExec),
  };
  const std::vector<posix_acl_helper::AclEntry> expected_sock_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRWX),
      posix_acl_helper::User(kGrantedUid, posix_acl_helper::kPermRWX),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermRX),
      posix_acl_helper::Mask(posix_acl_helper::kPermNone),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };

  auto expect_inheritance =
      [&](const std::string& rel_path, mode_t expected_mode,
          const std::optional<std::vector<posix_acl_helper::AclEntry>>& expected_access,
          const std::optional<std::vector<posix_acl_helper::AclEntry>>& expected_default) {
        for (const std::string& path : {overlay_ + "/" + rel_path, upper_ + "/" + rel_path}) {
          SCOPED_TRACE(path);
          struct stat st{};
          ASSERT_THAT(stat(path.c_str(), &st), SyscallSucceeds());
          EXPECT_EQ(st.st_mode & 07777u, expected_mode);
          if (expected_access.has_value()) {
            EXPECT_THAT(posix_acl_helper::GetAcl(path, posix_acl_helper::kAccessXattr),
                        SyscallResultIsOk(expected_access.value()));
          } else {
            EXPECT_THAT(posix_acl_helper::GetAcl(path, posix_acl_helper::kAccessXattr),
                        SyscallResultIsErrno(ENODATA));
          }
          if (expected_default.has_value()) {
            EXPECT_THAT(posix_acl_helper::GetAcl(path, posix_acl_helper::kDefaultXattr),
                        SyscallResultIsOk(expected_default.value()));
          } else {
            EXPECT_THAT(posix_acl_helper::GetAcl(path, posix_acl_helper::kDefaultXattr),
                        SyscallResultIsErrno(ENODATA));
          }
        }
      };

  auto expect_symlink_no_acl = [&](const std::string& rel_path) {
    for (const std::string& path : {overlay_ + "/" + rel_path, upper_ + "/" + rel_path}) {
      SCOPED_TRACE(path);
      struct stat st{};
      ASSERT_THAT(lstat(path.c_str(), &st), SyscallSucceeds());
      EXPECT_TRUE(S_ISLNK(st.st_mode));
      EXPECT_EQ(st.st_mode & 07777u, 0777u);
      EXPECT_THAT(lgetxattr(path.c_str(), posix_acl_helper::kAccessXattr, nullptr, 0),
                  SyscallFailsWithErrno(EOPNOTSUPP));
      EXPECT_THAT(lgetxattr(path.c_str(), posix_acl_helper::kDefaultXattr, nullptr, 0),
                  SyscallFailsWithErrno(EOPNOTSUPP));
      EXPECT_THAT(test_helper::LListXattrs(path),
                  SyscallResultIsOk(AllOf(Not(Contains(posix_acl_helper::kAccessXattr)),
                                          Not(Contains(posix_acl_helper::kDefaultXattr)))));
    }
  };

  auto verify_children = [&](const std::string& reg_parent, const std::string& link_parent,
                             const std::string& sub_parent, const std::string& fifo_parent,
                             const std::string& sock_parent, bool expect_initially_unpromoted) {
    if (expect_initially_unpromoted) {
      for (const std::string& dir_name :
           {reg_parent, link_parent, sub_parent, fifo_parent, sock_parent}) {
        struct stat st{};
        EXPECT_THAT(lstat((upper_ + "/" + dir_name).c_str(), &st), SyscallFailsWithErrno(ENOENT))
            << dir_name;
      }
    }

    const std::string reg_rel = reg_parent + "/reg";
    const std::string link_rel = link_parent + "/link";
    const std::string sub_rel = sub_parent + "/sub";
    const std::string grandchild_rel = sub_rel + "/grandchild";
    const std::string fifo_rel = fifo_parent + "/fifo";
    const std::string sock_rel = sock_parent + "/sock";

    {
      test_helper::ScopedUmask umask_guard(0077);
      {
        fbl::unique_fd fd(open((overlay_ + "/" + reg_rel).c_str(), O_CREAT | O_RDWR, 0666));
        ASSERT_THAT(fd.get(), SyscallSucceeds());
      }
      ASSERT_THAT(symlink("reg", (overlay_ + "/" + link_rel).c_str()), SyscallSucceeds());
      ASSERT_THAT(mkdir((overlay_ + "/" + sub_rel).c_str(), 0777), SyscallSucceeds());
      {
        fbl::unique_fd gc_fd(
            open((overlay_ + "/" + grandchild_rel).c_str(), O_CREAT | O_RDWR, 0666));
        ASSERT_THAT(gc_fd.get(), SyscallSucceeds());
      }
      ASSERT_THAT(mkfifo((overlay_ + "/" + fifo_rel).c_str(), 0666), SyscallSucceeds());

      // Isolate `chdir` for relative `bind(AF_UNIX)` in a forked child (inheriting umask 0077).
      test_helper::ForkHelper bind_helper;
      bind_helper.RunInForkedProcess([&] {
        ASSERT_THAT(chdir((overlay_ + "/" + sock_parent).c_str()), SyscallSucceeds());
        fbl::unique_fd sock(socket(AF_UNIX, SOCK_STREAM, 0));
        ASSERT_THAT(sock.get(), SyscallSucceeds());
        struct sockaddr_un addr{};
        addr.sun_family = AF_UNIX;
        constexpr char kSockName[] = "sock";
        static_assert(sizeof(kSockName) <= sizeof(addr.sun_path));
        std::memcpy(addr.sun_path, kSockName, sizeof(kSockName));
        ASSERT_THAT(bind(sock.get(), reinterpret_cast<struct sockaddr*>(&addr), sizeof(addr)),
                    SyscallSucceeds());
      });
      ASSERT_TRUE(bind_helper.WaitForChildren());
    }

    // Verify copied-up / upper parent directories persisted their default ACL on `upper_`.
    for (const std::string& dir_name :
         {reg_parent, link_parent, sub_parent, fifo_parent, sock_parent}) {
      SCOPED_TRACE(dir_name);
      EXPECT_THAT(
          posix_acl_helper::GetAcl(upper_ + "/" + dir_name, posix_acl_helper::kDefaultXattr),
          SyscallResultIsOk(default_acl));
    }

    // Regular file, FIFO, and grandchild suppress umask and inherit access ACL (no default ACL)
    // on both `overlay_` and `upper_`.
    ASSERT_NO_FATAL_FAILURE(expect_inheritance(reg_rel, 0660u, expected_file_acl, std::nullopt));
    ASSERT_NO_FATAL_FAILURE(expect_inheritance(fifo_rel, 0660u, expected_file_acl, std::nullopt));
    ASSERT_NO_FATAL_FAILURE(
        expect_inheritance(grandchild_rel, 0660u, expected_file_acl, std::nullopt));

    // Symlinks created in a default-ACL directory do not inherit ACLs.
    ASSERT_NO_FATAL_FAILURE(expect_symlink_no_acl(link_rel));

    // Subdirectory suppresses umask and inherits both access (`0771`, `Other(Exec)`) and default
    // ACLs on `overlay_` and `upper_`.
    ASSERT_NO_FATAL_FAILURE(
        expect_inheritance(sub_rel, 0771u, expected_dir_access_acl, default_acl));

    // `bind(AF_UNIX)` applies umask (0077) first, then intersects with default ACL on both
    // `overlay_` and `upper_`.
    ASSERT_NO_FATAL_FAILURE(expect_inheritance(sock_rel, 0700u, expected_sock_acl, std::nullopt));

    // Verify `kDeniedUid` can traverse `sub` (`Other(Exec)`) but cannot read it (`EACCES`).
    ASSERT_NO_FATAL_FAILURE(RunAsUser(kDeniedUid, kDeniedGid, [&] {
      const std::string sub_path = overlay_ + "/" + sub_rel;
      EXPECT_THAT(access(sub_path.c_str(), X_OK), SyscallSucceeds());
      EXPECT_THAT(access(sub_path.c_str(), R_OK), SyscallFailsWithErrno(EACCES));
    }));

    // Verify enforcement on both the newly inherited regular file and grandchild (reaching
    // `grandchild`'s own inherited `Other(kPermNone)` ACL through traversable `sub`).
    for (const std::string& rel : {reg_rel, grandchild_rel}) {
      const std::string path = overlay_ + "/" + rel;
      SCOPED_TRACE(path);
      ASSERT_NO_FATAL_FAILURE(RunAsUser(kGrantedUid, kGrantedGid, [&] {
        fbl::unique_fd fd(open(path.c_str(), O_RDWR));
        EXPECT_THAT(fd.get(), SyscallSucceeds());
      }));
      ASSERT_NO_FATAL_FAILURE(RunAsUser(kDeniedUid, kDeniedGid, [&] {
        EXPECT_THAT(open(path.c_str(), O_RDONLY), SyscallFailsWithErrno(EACCES));
      }));
    }
  };

  // Exercise each creation path (`open`, `symlink`, `mkdir`, `mkfifo`, `bind`) against its own
  // unpromoted lower directory so every operation covers directory copy-up + default ACL
  // inheritance.
  ASSERT_NO_FATAL_FAILURE(verify_children("lower_dir_reg", "lower_dir_link", "lower_dir_sub",
                                          "lower_dir_fifo", "lower_dir_sock",
                                          /*expect_initially_unpromoted=*/true));

  // Exercise the same creation paths in an already-upper directory.
  ASSERT_NO_FATAL_FAILURE(verify_children(upper_dir_name, upper_dir_name, upper_dir_name,
                                          upper_dir_name, upper_dir_name,
                                          /*expect_initially_unpromoted=*/false));

  // Minimal (3-entry) default ACL under `umask(0077)`: files inherit mode bits (`0660`,
  // suppressing `umask`) without storing `system.posix_acl_access` (`ENODATA`), subdirectories
  // get `0770` with no access ACL while inheriting the minimal 3-entry default ACL, and symlinks
  // do not inherit ACLs.
  {
    struct stat st{};
    EXPECT_THAT(lstat((upper_ + "/" + lower_dir_minimal_name).c_str(), &st),
                SyscallFailsWithErrno(ENOENT));
  }
  const std::string min_reg_rel = lower_dir_minimal_name + "/reg";
  const std::string min_sub_rel = lower_dir_minimal_name + "/sub";
  const std::string min_link_rel = lower_dir_minimal_name + "/link";
  {
    test_helper::ScopedUmask umask_guard(0077);
    {
      fbl::unique_fd fd(open((overlay_ + "/" + min_reg_rel).c_str(), O_CREAT | O_RDWR, 0666));
      ASSERT_THAT(fd.get(), SyscallSucceeds());
    }
    ASSERT_THAT(mkdir((overlay_ + "/" + min_sub_rel).c_str(), 0777), SyscallSucceeds());
    ASSERT_THAT(symlink("reg", (overlay_ + "/" + min_link_rel).c_str()), SyscallSucceeds());
  }
  EXPECT_THAT(posix_acl_helper::GetAcl(upper_ + "/" + lower_dir_minimal_name,
                                       posix_acl_helper::kDefaultXattr),
              SyscallResultIsOk(minimal_default_acl));
  ASSERT_NO_FATAL_FAILURE(expect_inheritance(min_reg_rel, 0660u, std::nullopt, std::nullopt));
  ASSERT_NO_FATAL_FAILURE(
      expect_inheritance(min_sub_rel, 0770u, std::nullopt, minimal_default_acl));
  ASSERT_NO_FATAL_FAILURE(expect_symlink_no_acl(min_link_rel));
}

TEST_F(OverlayFsPosixAclTest, UpperShadowingAcls) {
  if (!test_helper::CanSwitchUids()) {
    ASSERT_FALSE(test_helper::IsStarnix())
        << "Starnix syscall test must support multi-UID switching.";
    GTEST_SKIP() << "Multi-UID switching unavailable";
  }

  // Upper-layer entries shadow lower-layer ACLs on the same path (both when upper has a distinct
  // ACL and when upper has no ACL), including merged directories.
  const std::vector<posix_acl_helper::AclEntry> lower_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRW),
      posix_acl_helper::User(kDeniedUid, posix_acl_helper::kPermRW),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermNone),
      posix_acl_helper::Mask(posix_acl_helper::kPermRW),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };
  const std::vector<posix_acl_helper::AclEntry> upper_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRW),
      posix_acl_helper::User(kGrantedUid, posix_acl_helper::kPermRW),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermNone),
      posix_acl_helper::Mask(posix_acl_helper::kPermRW),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };
  const std::vector<posix_acl_helper::AclEntry> lower_dir_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRWX),
      posix_acl_helper::User(kGrantedUid, posix_acl_helper::kPermRWX),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermNone),
      posix_acl_helper::Mask(posix_acl_helper::kPermRWX),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };
  ASSERT_TRUE(files::WriteFile(lower_ + "/shadowed", "lower"));
  ASSERT_THAT(
      posix_acl_helper::SetAcl(lower_ + "/shadowed", posix_acl_helper::kAccessXattr, lower_acl),
      SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(upper_ + "/shadowed", "upper"));
  ASSERT_THAT(
      posix_acl_helper::SetAcl(upper_ + "/shadowed", posix_acl_helper::kAccessXattr, upper_acl),
      SyscallSucceeds());

  ASSERT_TRUE(files::WriteFile(lower_ + "/shadowed_no_acl", "lower"));
  ASSERT_THAT(posix_acl_helper::SetAcl(lower_ + "/shadowed_no_acl", posix_acl_helper::kAccessXattr,
                                       lower_acl),
              SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(upper_ + "/shadowed_no_acl", "upper"));
  // Use non-zero group bits (`0640`) so permission checks for non-owner, non-group users still
  // exercise `get_posix_acl` rather than bypassing it on an empty `IRWXG | IRWXO` fast path.
  ASSERT_THAT(chmod((upper_ + "/shadowed_no_acl").c_str(), 0640), SyscallSucceeds());

  // Pre-create a merged directory with access and default ACLs in `lower_` and mode `0750` with
  // no ACLs in `upper_` so both `lower` and `upper` are attached to the `OverlayNode` while
  // non-zero group bits force the permission-check `get_posix_acl` path.
  const std::string lower_merged = lower_ + "/merged_dir";
  const std::string upper_merged = upper_ + "/merged_dir";
  ASSERT_THAT(mkdir(lower_merged.c_str(), 0700), SyscallSucceeds());
  ASSERT_THAT(posix_acl_helper::SetAcl(lower_merged, posix_acl_helper::kAccessXattr, lower_dir_acl),
              SyscallSucceeds());
  ASSERT_THAT(
      posix_acl_helper::SetAcl(lower_merged, posix_acl_helper::kDefaultXattr, lower_dir_acl),
      SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(lower_merged + "/lower_child", "lower"));
  ASSERT_THAT(mkdir(upper_merged.c_str(), 0750), SyscallSucceeds());
  ASSERT_THAT(chmod(upper_merged.c_str(), 0750), SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(MountOverlay());

  // Verify upper entries shadow lower ACLs for `getxattr`, `listxattr`, and permission checks.
  const std::string shadowed = overlay_ + "/shadowed";
  const std::string shadowed_no_acl = overlay_ + "/shadowed_no_acl";
  EXPECT_THAT(posix_acl_helper::GetAcl(shadowed, posix_acl_helper::kAccessXattr),
              SyscallResultIsOk(upper_acl));
  EXPECT_THAT(posix_acl_helper::GetAcl(shadowed_no_acl, posix_acl_helper::kAccessXattr),
              SyscallResultIsErrno(ENODATA));
  EXPECT_THAT(test_helper::ListXattrs(shadowed_no_acl),
              SyscallResultIsOk(AllOf(Not(Contains(posix_acl_helper::kAccessXattr)),
                                      Not(Contains(posix_acl_helper::kDefaultXattr)))));
  ASSERT_NO_FATAL_FAILURE(RunAsUser(kGrantedUid, kGrantedGid, [&] {
    fbl::unique_fd fd(open(shadowed.c_str(), O_RDWR));
    EXPECT_THAT(fd.get(), SyscallSucceeds());
  }));
  ASSERT_NO_FATAL_FAILURE(RunAsUser(kDeniedUid, kDeniedGid, [&] {
    EXPECT_THAT(open(shadowed.c_str(), O_RDONLY), SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(open(shadowed_no_acl.c_str(), O_RDONLY), SyscallFailsWithErrno(EACCES));
  }));

  // Verify a merged directory shadows lower access and default ACLs while still exposing lower
  // directory entries.
  const std::string merged_dir = overlay_ + "/merged_dir";
  {
    struct stat merged_st{};
    ASSERT_THAT(stat(merged_dir.c_str(), &merged_st), SyscallSucceeds());
    EXPECT_EQ(merged_st.st_mode & 07777u, 0750u);
  }
  EXPECT_THAT(access((merged_dir + "/lower_child").c_str(), F_OK), SyscallSucceeds());
  EXPECT_THAT(posix_acl_helper::GetAcl(merged_dir, posix_acl_helper::kAccessXattr),
              SyscallResultIsErrno(ENODATA));
  EXPECT_THAT(posix_acl_helper::GetAcl(merged_dir, posix_acl_helper::kDefaultXattr),
              SyscallResultIsErrno(ENODATA));
  EXPECT_THAT(test_helper::ListXattrs(merged_dir),
              SyscallResultIsOk(AllOf(Not(Contains(posix_acl_helper::kAccessXattr)),
                                      Not(Contains(posix_acl_helper::kDefaultXattr)))));
  ASSERT_NO_FATAL_FAILURE(RunAsUser(kGrantedUid, kGrantedGid, [&] {
    EXPECT_THAT(access(merged_dir.c_str(), X_OK), SyscallFailsWithErrno(EACCES));
  }));
  {
    test_helper::ScopedUmask umask_guard(0077);
    fbl::unique_fd child_fd(open((merged_dir + "/upper_child").c_str(), O_CREAT | O_RDWR, 0666));
    ASSERT_THAT(child_fd.get(), SyscallSucceeds());
    struct stat child_st{};
    ASSERT_THAT(fstat(child_fd.get(), &child_st), SyscallSucceeds());
    EXPECT_EQ(child_st.st_mode & 07777u, 0600u);
  }
  EXPECT_THAT(posix_acl_helper::GetAcl(merged_dir + "/upper_child", posix_acl_helper::kAccessXattr),
              SyscallResultIsErrno(ENODATA));
}

TEST_F(OverlayFsPosixAclTest, HardlinkCopyUpSharesAcls) {
  if (!test_helper::CanSwitchUids()) {
    ASSERT_FALSE(test_helper::IsStarnix())
        << "Starnix syscall test must support multi-UID switching.";
    GTEST_SKIP() << "Multi-UID switching unavailable";
  }

  const std::vector<posix_acl_helper::AclEntry> initial_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRW),
      posix_acl_helper::User(kGrantedUid, posix_acl_helper::kPermRW),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermNone),
      posix_acl_helper::Mask(posix_acl_helper::kPermRW),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };
  ASSERT_TRUE(files::WriteFile(lower_ + "/hl_src", "hl"));
  ASSERT_THAT(
      posix_acl_helper::SetAcl(lower_ + "/hl_src", posix_acl_helper::kAccessXattr, initial_acl),
      SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(MountOverlay());

  // Verify `link(2)` copies up the lower ACL and shares subsequent ACL/mode updates across links.
  const std::string hl_a = overlay_ + "/hl_src";
  const std::string hl_b = overlay_ + "/hl_dst";
  ASSERT_THAT(link(hl_a.c_str(), hl_b.c_str()), SyscallSucceeds());
  for (const std::string& path : {hl_a, hl_b, upper_ + "/hl_src"}) {
    SCOPED_TRACE(path);
    EXPECT_THAT(posix_acl_helper::GetAcl(path, posix_acl_helper::kAccessXattr),
                SyscallResultIsOk(initial_acl));
  }
  ASSERT_NO_FATAL_FAILURE(RunAsUser(kGrantedUid, kGrantedGid, [&] {
    fbl::unique_fd fd(open(hl_b.c_str(), O_RDONLY));
    EXPECT_THAT(fd.get(), SyscallSucceeds());
  }));

  // `chmod(0600)` on `hl_a` revokes `kGrantedUid` access through sibling `hl_b`; verify cold
  // enforcement and `OverlayNodeCache` deduplication across both links after remount BEFORE
  // calling `stat()` or `GetAcl()`.
  ASSERT_THAT(chmod(hl_a.c_str(), 0600), SyscallSucceeds());
  ASSERT_NO_FATAL_FAILURE(UnmountOverlay());
  ASSERT_NO_FATAL_FAILURE(MountOverlay());
  const std::vector<posix_acl_helper::AclEntry> updated_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRW),
      posix_acl_helper::User(kGrantedUid, posix_acl_helper::kPermRead),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermNone),
      posix_acl_helper::Mask(posix_acl_helper::kPermRead),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };
  {
    // Pin `hl_a` and `hl_b` with `O_PATH` descriptors so both stay concurrently resident in
    // `OverlayNodeCache` under `CacheMode::Uncached` across the `SetAcl(hl_b)` -> `open(hl_a)`
    // live propagation check, closing them before `UnmountOverlay()`.
    fbl::unique_fd hl_a_pin(open(hl_a.c_str(), O_PATH));
    ASSERT_THAT(hl_a_pin.get(), SyscallSucceeds());
    fbl::unique_fd hl_b_pin(open(hl_b.c_str(), O_PATH));
    ASSERT_THAT(hl_b_pin.get(), SyscallSucceeds());

    ASSERT_NO_FATAL_FAILURE(RunAsUser(kGrantedUid, kGrantedGid, [&] {
      EXPECT_THAT(open(hl_b.c_str(), O_RDONLY), SyscallFailsWithErrno(EACCES));
      EXPECT_THAT(open(hl_a.c_str(), O_RDONLY), SyscallFailsWithErrno(EACCES));
    }));
    ASSERT_NO_FATAL_FAILURE(ExpectOverlayAndUpperMode("/hl_dst", 0600u));
    const std::vector<posix_acl_helper::AclEntry> masked_acl = {
        posix_acl_helper::UserObj(posix_acl_helper::kPermRW),
        posix_acl_helper::User(kGrantedUid, posix_acl_helper::kPermRW),
        posix_acl_helper::GroupObj(posix_acl_helper::kPermNone),
        posix_acl_helper::Mask(posix_acl_helper::kPermNone),
        posix_acl_helper::Other(posix_acl_helper::kPermNone),
    };
    ExpectOverlayAndUpperAccessAcl("/hl_dst", masked_acl);
    EXPECT_THAT(posix_acl_helper::GetAcl(lower_ + "/hl_src", posix_acl_helper::kAccessXattr),
                SyscallResultIsOk(initial_acl));

    // `SetAcl` on `hl_b` updates `kGrantedUid` access live through cached sibling `hl_a` BEFORE
    // calling `stat(hl_a)` or remounting, and persists across a subsequent cold remount while
    // leaving `lower_` untouched.
    ASSERT_THAT(posix_acl_helper::SetAcl(hl_b, posix_acl_helper::kAccessXattr, updated_acl),
                SyscallSucceeds());
    ASSERT_NO_FATAL_FAILURE(RunAsUser(kGrantedUid, kGrantedGid, [&] {
      fbl::unique_fd fd(open(hl_a.c_str(), O_RDONLY));
      EXPECT_THAT(fd.get(), SyscallSucceeds());
      EXPECT_THAT(open(hl_a.c_str(), O_RDWR), SyscallFailsWithErrno(EACCES));
    }));
    ASSERT_NO_FATAL_FAILURE(ExpectOverlayAndUpperMode("/hl_src", 0640u));
    ExpectOverlayAndUpperAccessAcl("/hl_src", updated_acl);
  }

  ASSERT_NO_FATAL_FAILURE(UnmountOverlay());
  ASSERT_NO_FATAL_FAILURE(MountOverlay());
  ASSERT_NO_FATAL_FAILURE(RunAsUser(kGrantedUid, kGrantedGid, [&] {
    fbl::unique_fd fd(open(hl_a.c_str(), O_RDONLY));
    EXPECT_THAT(fd.get(), SyscallSucceeds());
    EXPECT_THAT(open(hl_a.c_str(), O_RDWR), SyscallFailsWithErrno(EACCES));
  }));
  EXPECT_THAT(posix_acl_helper::GetAcl(hl_a, posix_acl_helper::kAccessXattr),
              SyscallResultIsOk(updated_acl));
  EXPECT_THAT(posix_acl_helper::GetAcl(lower_ + "/hl_src", posix_acl_helper::kAccessXattr),
              SyscallResultIsOk(initial_acl));
}

TEST_F(OverlayFsPosixAclTest, OpaqueDirReplacesLowerAcls) {
  if (!test_helper::CanSwitchUids()) {
    ASSERT_FALSE(test_helper::IsStarnix())
        << "Starnix syscall test must support multi-UID switching.";
    GTEST_SKIP() << "Multi-UID switching unavailable";
  }

  // Lower-layer directory with a child entry and both access and default ACLs to be removed and
  // replaced by an opaque upper dir.
  const std::vector<posix_acl_helper::AclEntry> lower_dir_acl = {
      posix_acl_helper::UserObj(posix_acl_helper::kPermRWX),
      posix_acl_helper::User(kGrantedUid, posix_acl_helper::kPermRWX),
      posix_acl_helper::GroupObj(posix_acl_helper::kPermNone),
      posix_acl_helper::Mask(posix_acl_helper::kPermRWX),
      posix_acl_helper::Other(posix_acl_helper::kPermNone),
  };
  const std::string lower_opaque = lower_ + "/opaque_dir";
  ASSERT_THAT(mkdir(lower_opaque.c_str(), 0777), SyscallSucceeds());
  ASSERT_TRUE(files::WriteFile(lower_opaque + "/lower_child", "lower"));
  ASSERT_THAT(posix_acl_helper::SetAcl(lower_opaque, posix_acl_helper::kAccessXattr, lower_dir_acl),
              SyscallSucceeds());
  ASSERT_THAT(
      posix_acl_helper::SetAcl(lower_opaque, posix_acl_helper::kDefaultXattr, lower_dir_acl),
      SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(MountOverlay());

  // Verify removing and recreating a lower dir yields an opaque upper dir that hides lower
  // children and drops the old access and default ACLs (using `0750` so non-zero group bits force
  // permission-check `get_posix_acl` lookups).
  const std::string overlay_opaque = overlay_ + "/opaque_dir";
  ASSERT_THAT(unlink((overlay_opaque + "/lower_child").c_str()), SyscallSucceeds());
  ASSERT_THAT(rmdir(overlay_opaque.c_str()), SyscallSucceeds());
  ASSERT_THAT(mkdir(overlay_opaque.c_str(), 0750), SyscallSucceeds());
  ASSERT_THAT(chmod(overlay_opaque.c_str(), 0750), SyscallSucceeds());
  // Unmount and remount `overlay_` so subsequent lookups go through `OverlayNodeOps::lookup` and
  // honor `trusted.overlay.opaque` rather than hitting the `DirEntry` cached by `mkdir`.
  ASSERT_NO_FATAL_FAILURE(UnmountOverlay());
  ASSERT_NO_FATAL_FAILURE(MountOverlay());
  {
    struct stat opaque_st{};
    ASSERT_THAT(stat(overlay_opaque.c_str(), &opaque_st), SyscallSucceeds());
    EXPECT_EQ(opaque_st.st_mode & 07777u, 0750u);
  }
  EXPECT_THAT(access((overlay_opaque + "/lower_child").c_str(), F_OK),
              SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(posix_acl_helper::GetAcl(overlay_opaque, posix_acl_helper::kAccessXattr),
              SyscallResultIsErrno(ENODATA));
  EXPECT_THAT(posix_acl_helper::GetAcl(overlay_opaque, posix_acl_helper::kDefaultXattr),
              SyscallResultIsErrno(ENODATA));
  EXPECT_THAT(test_helper::ListXattrs(overlay_opaque),
              SyscallResultIsOk(AllOf(Not(Contains(posix_acl_helper::kAccessXattr)),
                                      Not(Contains(posix_acl_helper::kDefaultXattr)))));
  ASSERT_NO_FATAL_FAILURE(RunAsUser(kGrantedUid, kGrantedGid, [&] {
    EXPECT_THAT(access(overlay_opaque.c_str(), X_OK), SyscallFailsWithErrno(EACCES));
  }));
  {
    test_helper::ScopedUmask umask_guard(0077);
    fbl::unique_fd child_fd(open((overlay_opaque + "/child").c_str(), O_CREAT | O_RDWR, 0666));
    ASSERT_THAT(child_fd.get(), SyscallSucceeds());
    struct stat child_st{};
    ASSERT_THAT(fstat(child_fd.get(), &child_st), SyscallSucceeds());
    EXPECT_EQ(child_st.st_mode & 07777u, 0600u);
  }
  EXPECT_THAT(posix_acl_helper::GetAcl(overlay_opaque + "/child", posix_acl_helper::kAccessXattr),
              SyscallResultIsErrno(ENODATA));
}

TEST_F(OverlayFsTest, UnixSocketBindAndConnect) {
  ASSERT_NO_FATAL_FAILURE(Mount());

  auto make_unix_addr = [](const std::string& path, struct sockaddr_un* addr, socklen_t* addr_len) {
    ASSERT_LT(path.size(), sizeof(addr->sun_path));
    std::memset(addr, 0, sizeof(*addr));
    addr->sun_family = AF_UNIX;
    std::memcpy(addr->sun_path, path.c_str(), path.size() + 1);
    *addr_len = static_cast<socklen_t>(offsetof(struct sockaddr_un, sun_path) + path.size() + 1);
  };

  const std::string overlay_sock = overlay_ + "/unix_sock";
  const std::string upper_sock = upper_ + "/unix_sock";
  const std::string lower_sock = lower_ + "/unix_sock";
  const std::string rebind_sock = overlay_ + "/rebind_sock";

  struct sockaddr_un sock_addr = {};
  socklen_t sock_len = 0;
  ASSERT_NO_FATAL_FAILURE(make_unix_addr(overlay_sock, &sock_addr, &sock_len));

  struct sockaddr_un rebind_addr = {};
  socklen_t rebind_len = 0;
  ASSERT_NO_FATAL_FAILURE(make_unix_addr(rebind_sock, &rebind_addr, &rebind_len));

  fbl::unique_fd server(socket(AF_UNIX, SOCK_STREAM, 0));
  ASSERT_TRUE(server.is_valid()) << strerror(errno);
  ASSERT_THAT(bind(server.get(), reinterpret_cast<const struct sockaddr*>(&sock_addr), sock_len),
              SyscallSucceeds());
  ASSERT_THAT(listen(server.get(), 1), SyscallSucceeds());

  struct stat st = {};
  ASSERT_THAT(lstat(overlay_sock.c_str(), &st), SyscallSucceeds());
  EXPECT_TRUE(S_ISSOCK(st.st_mode));
  ASSERT_THAT(lstat(upper_sock.c_str(), &st), SyscallSucceeds());
  EXPECT_TRUE(S_ISSOCK(st.st_mode));
  EXPECT_THAT(lstat(lower_sock.c_str(), &st), SyscallFailsWithErrno(ENOENT));

  // Rebinding an already-bound socket on OverlayFS fails with EINVAL without creating a node.
  EXPECT_THAT(
      bind(server.get(), reinterpret_cast<const struct sockaddr*>(&rebind_addr), rebind_len),
      SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(lstat(rebind_sock.c_str(), &st), SyscallFailsWithErrno(ENOENT));

  // Binding another socket to the existing socket path fails with EADDRINUSE.
  fbl::unique_fd other(socket(AF_UNIX, SOCK_STREAM, 0));
  ASSERT_TRUE(other.is_valid()) << strerror(errno);
  EXPECT_THAT(bind(other.get(), reinterpret_cast<const struct sockaddr*>(&sock_addr), sock_len),
              SyscallFailsWithErrno(EADDRINUSE));

  fbl::unique_fd client(socket(AF_UNIX, SOCK_STREAM, 0));
  ASSERT_TRUE(client.is_valid()) << strerror(errno);
  ASSERT_THAT(connect(client.get(), reinterpret_cast<const struct sockaddr*>(&sock_addr), sock_len),
              SyscallSucceeds());

  fbl::unique_fd accepted(accept(server.get(), nullptr, nullptr));
  ASSERT_TRUE(accepted.is_valid()) << strerror(errno);

  const char kPayload[] = "ping";
  ASSERT_THAT(send(client.get(), kPayload, sizeof(kPayload), 0),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(kPayload))));
  char buf[sizeof(kPayload)] = {};
  ASSERT_THAT(recv(accepted.get(), buf, sizeof(buf), 0),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(kPayload))));
  EXPECT_STREQ(buf, kPayload);
}

}  // namespace
